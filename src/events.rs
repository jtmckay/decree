//! `events.jsonl` (docs/reference/runs.md): the run's record. `EventLog` appends to it; the
//! functions below read it back and derive what the reference derives from it: the run's
//! state, visits and decision confidences.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

use crate::layout::MESSAGE_FILE;
use crate::message::Message;
use crate::trace::{self, Attr, Span};

/// One line of `events.jsonl`.
pub type Event = Map<String, Value>;

/// The run's event log, in the run directory (docs/reference/runs.md).
pub const EVENTS_FILE: &str = "events.jsonl";

/// `events.jsonl` schema version (docs/reference/runs.md).
const EVENTS_VERSION: u64 = 1;

/// The running decree's version, recorded as `decree_version` on the claim and `retry`
/// events (docs/reference/runs.md).
pub const DECREE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// RFC 3339 UTC with milliseconds, as every timestamp in `events.jsonl` is written.
pub fn timestamp(t: chrono::DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `runs/<id>/events.jsonl`: one JSON object per line, each appended with a single write
/// to a file opened with `O_APPEND` (docs/reference/runs.md). Every event carries the run's
/// `trace_id`, and each event that ends a span also appends the span to `traces.jsonl`
/// (docs/reference/observability.md, Traces), so every writer of the log writes the trace.
#[derive(Debug)]
pub struct EventLog {
    file: File,
    run_dir: PathBuf,
    /// The project's `.decree/`, whose `open/.cursor` holds the stream's mark.
    decree_dir: PathBuf,
    next_seq: u64,
    run_id: String,
    machine: String,
    trigger: String,
    trace: RunTrace,
}

impl EventLog {
    /// Open or create the log in `run_dir`. `seq` continues after the lines already in it,
    /// and the trace after their ids. A run with no events yet takes its trace id from its
    /// `message.md`'s `traceparent` if valid, else a new random one. A last line a crash or a
    /// power loss left unfinished is ended or cut first (`end_torn_line`), so the next event
    /// is a line of its own. The caller holds the run's lock.
    pub fn open(run_dir: &Path, run_id: &str, machine: &str, trigger: &str) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(run_dir.join(EVENTS_FILE))?;
        let mut existing = Vec::new();
        file.read_to_end(&mut existing)?;
        end_torn_line(&mut file, &mut existing)?;
        if existing.is_empty() {
            // The file is new: its name must outlive a power loss too.
            sync(&File::open(run_dir)?)?;
        }
        let lines: Vec<&[u8]> = existing
            .split(|&b| b == b'\n')
            .filter(|line| !line.trim_ascii().is_empty())
            .collect();
        let events: Vec<Event> = lines
            .iter()
            .filter_map(|line| parse_event(line).ok())
            .collect();
        Ok(EventLog {
            file,
            run_dir: run_dir.to_path_buf(),
            decree_dir: run_dir
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_default(),
            next_seq: lines.len() as u64 + 1,
            run_id: run_id.to_string(),
            machine: machine.to_string(),
            trigger: trigger.to_string(),
            trace: RunTrace::new(run_dir, &events),
        })
    }

    /// The run's trace id.
    pub fn trace_id(&self) -> &str {
        &self.trace.trace_id
    }

    /// The `tracestate` the run's message carried beside a valid `traceparent`.
    pub fn tracestate(&self) -> Option<&str> {
        self.trace.tracestate.as_deref()
    }

    /// Append one event of type `kind`: the fields every event carries, plus those of
    /// `fields`, a JSON object. Returns its `seq`. A `script`, `decision` or `received`
    /// event without a `span_id` gets a new one; the claim `transition` (`from: null`)
    /// gets the run span's `span_id` and its `parent_span_id`, and a `retry` transition
    /// a new run span's `span_id`. Both also get `decree_version`, the version of the
    /// decree that started or retried the run. An event that changes the run's state or
    /// status is on disk when this returns (`durable`). A span the event ends is then
    /// appended to `traces.jsonl`.
    pub fn append(&mut self, kind: &str, fields: Value) -> io::Result<u64> {
        let Value::Object(mut fields) = fields else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "event fields are not a JSON object",
            ));
        };
        let starts_run = kind == "transition"
            && (fields.get("from") == Some(&Value::Null)
                || fields.get("source") == Some(&json!("retry")));
        if starts_run {
            fields.insert("decree_version".into(), json!(DECREE_VERSION));
        }
        if starts_run || matches!(kind, "script" | "decision" | "received") {
            fields
                .entry("span_id")
                .or_insert_with(|| json!(trace::new_span_id()));
        }
        if starts_run && fields.get("from") == Some(&Value::Null) {
            if let Some(parent) = &self.trace.parent {
                fields.insert("parent_span_id".into(), json!(parent));
            }
        }
        let seq = self.next_seq;
        let mut event = Map::new();
        event.insert("v".into(), json!(EVENTS_VERSION));
        event.insert("seq".into(), json!(seq));
        event.insert("type".into(), json!(kind));
        event.insert("run_id".into(), json!(self.run_id));
        event.insert("machine".into(), json!(self.machine));
        event.insert("trigger".into(), json!(self.trigger));
        event.insert("trace_id".into(), json!(self.trace.trace_id));
        event.extend(fields);
        // The time last, immediately before the write: the later of the clock and the event
        // stream's mark, so no event written after a cursor was issued is stamped before it
        // (`stream::stamp`). Nothing between it and the write waits on anything.
        event.insert(
            "ts".into(),
            json!(timestamp(crate::stream::stamp(&self.decree_dir))),
        );
        let mut line = serde_json::to_vec(&event).map_err(io::Error::other)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        if durable(kind) {
            sync(&self.file)?;
        }
        self.next_seq += 1;
        // The daemon's event stream sends the line to its subscribers (`stream`).
        crate::stream::appended(&self.run_dir);
        if let Some(span) = self.trace.span_of(&event) {
            trace::append_span(&self.run_dir, &span)?;
        }
        self.trace.observe(&event);
        Ok(seq)
    }
}

/// Whether an event of type `kind` changes the run's state or status, so it is `fsync`ed: a
/// power loss after it never takes the run back. `script` and `decision` events are not:
/// the `transition` after them puts them on disk too.
fn durable(kind: &str) -> bool {
    matches!(
        kind,
        "transition" | "waiting" | "received" | "interrupted" | "run_finished"
    )
}

/// `fsync` `file`. Under test, counted on this thread (`SYNCS`).
fn sync(file: &File) -> io::Result<()> {
    #[cfg(test)]
    SYNCS.with(|n| n.set(n.get() + 1));
    file.sync_all()
}

#[cfg(test)]
thread_local! {
    static SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// End the last line of `file`, whose bytes are `existing`, when a writer that died left it
/// without its `\n`: a whole event gets the `\n`; anything else (half an event, the NULs a
/// power loss leaves) was never an event to a reader (`parse_line`), and is cut. Appending
/// to it instead would make one whole line of the two, which nothing can read.
fn end_torn_line(file: &mut File, existing: &mut Vec<u8>) -> io::Result<()> {
    let start = existing
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |newline| newline + 1);
    let torn = existing[start..].trim_ascii();
    if torn.is_empty() {
        return Ok(());
    }
    if parse_event(torn).is_ok() {
        file.write_all(b"\n")?;
        existing.push(b'\n');
    } else {
        file.set_len(start as u64)?;
        existing.truncate(start);
    }
    Ok(())
}

/// What the spans of one run need from its events so far (docs/reference/observability.md,
/// Traces).
#[derive(Debug, Default)]
struct RunTrace {
    trace_id: String,
    /// The run span's parent: the span named by the message's `traceparent`.
    parent: Option<String>,
    tracestate: Option<String>,
    /// The open run span: its id and the `ts` of the claim or `retry` event that started it.
    run_span: Option<(String, String)>,
    /// The run span before a `retry`, which the new one links to.
    previous_run_span: Option<String>,
    /// The run span an `interrupted` event ended, until a `retry` starts the next.
    closed_run_span: Option<String>,
    /// The last `waiting` event, which a `received` event or a router's `decision` ends.
    waiting: Option<Event>,
}

impl RunTrace {
    /// The trace of the run in `run_dir`, whose log holds `events`. The record decides the
    /// trace id once there is one; before that, the message's `traceparent`.
    fn new(run_dir: &Path, events: &[Event]) -> RunTrace {
        let incoming = Message::read(&run_dir.join(MESSAGE_FILE))
            .map(|m| {
                trace::Incoming::new(
                    m.text(trace::TRACEPARENT_KEY),
                    m.text(trace::TRACESTATE_KEY),
                )
            })
            .unwrap_or_default();
        let recorded = events.iter().find_map(|e| text(e, "trace_id"));
        let trace_id = match (recorded, &incoming.parent) {
            (Some(id), _) => id.to_string(),
            (None, Some(parent)) => parent.trace_id.clone(),
            (None, None) => trace::new_trace_id(),
        };
        let same_trace = incoming
            .parent
            .as_ref()
            .is_some_and(|p| p.trace_id == trace_id);
        let mut run = RunTrace {
            parent: incoming
                .parent
                .filter(|_| events.is_empty())
                .map(|p| p.parent_id),
            tracestate: incoming.tracestate.filter(|_| same_trace),
            trace_id,
            ..RunTrace::default()
        };
        for event in events {
            run.observe(event);
        }
        run
    }

    /// Follow the run span and the open wait through `event`.
    fn observe(&mut self, event: &Event) {
        let span = || text(event, "span_id").map(String::from);
        let ts = || text(event, "ts").unwrap_or_default().to_string();
        if is_transition(event) && event.get("from") == Some(&Value::Null) {
            self.parent = text(event, "parent_span_id").map(String::from);
            self.run_span = span().map(|id| (id, ts()));
        } else if is_transition(event) && text(event, "source") == Some("retry") {
            self.previous_run_span = self
                .run_span
                .take()
                .map(|(id, _)| id)
                .or(self.closed_run_span.take());
            self.run_span = span().map(|id| (id, ts()));
        } else if is_type(event, "waiting") {
            self.waiting = Some(event.clone());
        } else if is_type(event, "interrupted") {
            // The run span ended here: nothing after it ends it again (a `run_finished` that
            // `decree cancel` appends), and a `retry` links to it.
            self.closed_run_span = self.run_span.take().map(|(id, _)| id);
        }
    }

    /// The span `event`, just written, ends, if any: a script, a decision, a wait (ended by
    /// `received`) or the run (ended by `run_finished` or `interrupted`). Its times are the
    /// events' own, so the trace and the log agree.
    fn span_of(&self, event: &Event) -> Option<Span> {
        let (run_span, run_start) = self.run_span.as_ref()?;
        let kind = text(event, "type")?;
        let ts = parse_ts(text(event, "ts")?)?;
        let field = |key: &str| text(event, key).unwrap_or_default();
        let mut attributes = vec![
            ("decree.run_id", Attr::Str(field("run_id").into())),
            ("decree.machine", Attr::Str(field("machine").into())),
            ("decree.state", Attr::Str(field("state").into())),
        ];
        let span_id = text(event, "span_id").map(String::from);
        let waited = || {
            let waiting = self.waiting.as_ref()?;
            Some((parse_ts(text(waiting, "ts")?)?, text(waiting, "state")?))
        };
        let mut span = Span {
            trace_id: self.trace_id.clone(),
            span_id: span_id.clone().unwrap_or_default(),
            parent_span_id: Some(run_span.clone()),
            name: String::new(),
            start: ts,
            end: ts,
            attributes: Vec::new(),
            links: Vec::new(),
            error: None,
        };
        match kind {
            "script" => {
                span.start = parse_ts(text(event, "started_at")?)?;
                let ms = event.get("duration_ms").and_then(Value::as_i64)?;
                span.end = span.start + chrono::TimeDelta::milliseconds(ms);
                span.name = format!("script {}/{}", field("state"), field("script"));
                let attempt = event.get("attempt").and_then(Value::as_i64).unwrap_or(1);
                attributes.push(("decree.attempt", Attr::Int(attempt)));
                if let Some(value) = text(event, "attempt_value") {
                    attributes.push(("decree.attempt_value", Attr::Str(value.to_string())));
                }
                let exit_code = event.get("exit_code").and_then(Value::as_i64);
                if let Some(code) = exit_code {
                    attributes.push(("process.exit.code", Attr::Int(code)));
                }
                span.error = if event.get("timed_out") == Some(&json!(true)) {
                    Some("timed out".to_string())
                } else {
                    match exit_code {
                        Some(0) => None,
                        Some(code) => Some(format!("exit code {code}")),
                        None => Some("killed by a signal".to_string()),
                    }
                };
            }
            "decision" => {
                let child = text(event, "child_run");
                let router_wait = self
                    .waiting
                    .as_ref()
                    .filter(|w| child.is_some() && text(w, "child") == child);
                if router_wait.is_some() {
                    span.start = waited()?.0;
                }
                span.name = format!("decision {} {}", field("kind"), field("state"));
                attributes.push(("decree.event", Attr::Str(field("event").into())));
                span.error = text(event, "router_error").map(String::from);
            }
            "received" => {
                let (start, state) = waited()?;
                span.start = start;
                span.name = format!("wait {state}");
                attributes[2] = ("decree.state", Attr::Str(state.into()));
                attributes.push(("decree.event", Attr::Str(field("event").into())));
            }
            "run_finished" | "interrupted" => {
                span.span_id = run_span.clone();
                span.parent_span_id = self.parent.clone();
                span.start = parse_ts(run_start)?;
                span.name = format!("run {}", field("machine")).trim_end().to_string();
                span.links = self.previous_run_span.iter().cloned().collect();
                span.error = match (kind, field("state")) {
                    ("interrupted", _) => Some(format!("interrupted ({})", field("cause"))),
                    (_, FAILED_STATE) => Some(format!("the run ended in `{FAILED_STATE}`")),
                    _ => None,
                };
            }
            _ => return None,
        }
        if span.span_id.is_empty() {
            return None;
        }
        span.attributes = attributes;
        Some(span)
    }
}

/// The root final state a failed run ends in (docs/reference/machines.md).
const FAILED_STATE: &str = crate::machine::FAILED;

/// An event timestamp, RFC 3339.
fn parse_ts(ts: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Every event in `runs/<id>/events.jsonl`, in order. A missing file holds no events, and a
/// last line still being written is none yet (`parse_line`).
pub fn read_events(run_dir: &Path) -> io::Result<Vec<Event>> {
    let bytes = match fs::read(run_dir.join(EVENTS_FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    // `whole` ends with the last `\n`; `rest` is the line after it, if any.
    let (whole, rest) = match bytes.iter().rposition(|&b| b == b'\n') {
        Some(newline) => bytes.split_at(newline + 1),
        None => (&[][..], &bytes[..]),
    };
    let mut events = whole
        .split(|&b| b == b'\n')
        .enumerate()
        .map(|(n, line)| (n + 1, line.trim_ascii()))
        .filter(|(_, line)| !line.is_empty())
        .map(|(n, line)| {
            parse_event(line)
                .map_err(|e| io::Error::new(e.kind(), format!("line {n} is not an event: {e}")))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let rest = rest.trim_ascii();
    if !rest.is_empty() {
        events.extend(parse_line(rest, false)?);
    }
    Ok(events)
}

/// How many bytes `last_event` reads at a time, from the end.
const BLOCK: u64 = 4096;

/// The last event in `runs/<id>/events.jsonl`, read backwards from the end of the file a
/// block at a time until a whole line is found, so a long log costs one small read. A
/// missing or empty file holds none; a last line still being written is skipped
/// (`parse_line`).
pub fn last_event(run_dir: &Path) -> io::Result<Option<Event>> {
    let file = match File::open(run_dir.join(EVENTS_FILE)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // `tail` holds the bytes from `start` to the end of the file.
    let mut start = file.metadata()?.len();
    let mut tail: Vec<u8> = Vec::new();
    loop {
        // The last line with anything but whitespace in it, once its start is read.
        if let Some(end) = tail.iter().rposition(|b| !b.is_ascii_whitespace()) {
            let line_start = match tail[..end].iter().rposition(|&b| b == b'\n') {
                Some(newline) => Some(newline + 1),
                None if start == 0 => Some(0),
                None => None,
            };
            if let Some(line_start) = line_start {
                let terminated = tail[end..].contains(&b'\n');
                match parse_line(&tail[line_start..=end], terminated)? {
                    Some(event) => return Ok(Some(event)),
                    // Still being written: the last event is the line before it.
                    None => {
                        tail.truncate(line_start);
                        continue;
                    }
                }
            }
        } else if start == 0 {
            return Ok(None);
        }
        let from = start.saturating_sub(BLOCK);
        let mut block = vec![0; (start - from) as usize];
        file.read_exact_at(&mut block, from)?;
        block.extend_from_slice(&tail);
        tail = block;
        start = from;
    }
}

/// The first event in `runs/<id>/events.jsonl`: its first line with anything but whitespace
/// in it, read a block at a time from the start, so a long log costs one small read. A
/// missing or empty file holds none, nor does one whose only line is still being written.
pub fn first_event(run_dir: &Path) -> io::Result<Option<Event>> {
    let file = match File::open(run_dir.join(EVENTS_FILE)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    let mut head: Vec<u8> = Vec::new();
    loop {
        // The first line with anything but whitespace in it, once its end is read.
        let read = head.len() as u64;
        if let Some(start) = head.iter().position(|b| !b.is_ascii_whitespace()) {
            match head[start..].iter().position(|&b| b == b'\n') {
                Some(newline) => return parse_event(&head[start..start + newline]).map(Some),
                None if read == len => return parse_line(&head[start..], false),
                None => {}
            }
        } else if read == len {
            return Ok(None);
        }
        let mut block = vec![0; BLOCK.min(len - read) as usize];
        file.read_exact_at(&mut block, read)?;
        head.extend_from_slice(&block);
    }
}

/// One line of `events.jsonl`, `terminated` if its `\n` is on disk. `EventLog::append`
/// writes a line and its `\n` in one write, but a reader of a run that is writing can see a
/// prefix of it: a last line without its `\n` that is not yet a JSON object is still being
/// written, and is no event yet. A whole line that is not one is an error.
fn parse_line(line: &[u8], terminated: bool) -> io::Result<Option<Event>> {
    match parse_event(line) {
        Ok(event) => Ok(Some(event)),
        Err(_) if !terminated => Ok(None),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("the last line is not an event: {e}"),
        )),
    }
}

/// One line of `events.jsonl`: a JSON object.
fn parse_event(line: &[u8]) -> io::Result<Event> {
    match serde_json::from_slice(line) {
        Ok(Value::Object(event)) => Ok(event),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "event is not a JSON object",
        )),
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

/// String field `key` of `event`, if it is one.
pub fn text<'e>(event: &'e Event, key: &str) -> Option<&'e str> {
    event.get(key).and_then(Value::as_str)
}

/// Whether `event` is of type `kind`.
pub fn is_type(event: &Event, kind: &str) -> bool {
    text(event, "type") == Some(kind)
}

/// The strings in list field `key` of `event`, such as a wait's `options`.
pub fn strings<'e>(event: &'e Event, key: &str) -> Vec<&'e str> {
    event
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The run's attempt (docs/reference/runs.md, Run attempts): 1, plus one for each `retry`
/// event.
pub fn run_attempt(events: &[Event]) -> u32 {
    1 + events
        .iter()
        .filter(|e| is_transition(e) && text(e, "source") == Some("retry"))
        .count() as u32
}

pub fn is_transition(event: &Event) -> bool {
    is_type(event, "transition")
}

/// `visits.<state>` (docs/reference/runs.md, Visits): the `transition` events whose `to` is that state,
/// except `source: "attempt"`, since the run's last `retry` event (which counts).
pub fn visits(events: &[Event]) -> BTreeMap<String, u32> {
    let mut visits = BTreeMap::new();
    for event in events.iter().filter(|e| is_transition(e)) {
        match text(event, "source") {
            Some("attempt") => continue,
            Some("retry") => visits.clear(),
            _ => {}
        }
        if let Some(to) = text(event, "to") {
            *visits.entry(to.to_string()).or_insert(0) += 1;
        }
    }
    visits
}

/// Each state's confidence from its latest `decision` event, 0 when that event has none
/// (docs/reference/machines.md, Conditions). A state with no `decision` event is missing.
pub fn confidences(events: &[Event]) -> BTreeMap<String, f64> {
    let mut confidences = BTreeMap::new();
    for event in events.iter().filter(|e| is_type(e, "decision")) {
        if let Some(state) = text(event, "state") {
            let confidence = event
                .get("confidence")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            confidences.insert(state.to_string(), confidence);
        }
    }
    confidences
}

/// The run's state: the `to` of the last `transition` event (docs/reference/messages.md, Source of truth).
pub fn current_state(events: &[Event]) -> Option<&str> {
    events
        .iter()
        .rev()
        .find(|e| is_transition(e))
        .and_then(|e| text(e, "to"))
}

/// The child run a run waits for: the `child` of its last event, if that is `waiting`.
pub fn waiting_child(events: &[Event]) -> Option<&str> {
    events
        .last()
        .filter(|e| is_type(e, "waiting"))
        .and_then(|e| text(e, "child"))
}

/// The attempt a run waits to make, and when, if its last event is the `waiting` of a
/// `backoff` (docs/reference/machines.md, Two kinds of retry).
pub fn waiting_attempt(events: &[Event]) -> Option<(u32, DateTime<Utc>)> {
    let last = events.last().filter(|e| is_type(e, "waiting"))?;
    let attempt = last.get("attempt")?.as_u64()?;
    let at = DateTime::parse_from_rfc3339(text(last, "retry_at")?).ok()?;
    Some((u32::try_from(attempt).ok()?, at.with_timezone(&Utc)))
}

/// Whether `event`, a run's `run_finished`, says `decree cancel` ended the run.
pub fn cancelled(event: &Event) -> bool {
    is_type(event, "run_finished") && event.get("cancelled") == Some(&Value::Bool(true))
}

/// The claim event: the first `transition`, with `source: "claim"`.
pub fn claim_event(events: &[Event]) -> Option<&Event> {
    events
        .iter()
        .find(|e| is_transition(e) && text(e, "source") == Some("claim"))
}

/// String field `key` of a run's first event, which names its `machine` and `trigger`.
pub fn first_text<'e>(events: &'e [Event], key: &str) -> Option<&'e str> {
    events.first().and_then(|e| text(e, key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// `last_event` of an `events.jsonl` holding `text`.
    fn last_of(text: &[u8]) -> io::Result<Option<Event>> {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(EVENTS_FILE), text).unwrap();
        last_event(dir.path())
    }

    fn seq(event: Option<Event>) -> Option<u64> {
        event.and_then(|e| e.get("seq").and_then(Value::as_u64))
    }

    #[test]
    fn test_last_event_of_one_line() {
        assert_eq!(seq(last_of(b"{\"seq\":1}\n").unwrap()), Some(1));
    }

    #[test]
    fn test_last_event_of_many_lines_across_blocks() {
        let text: String = (1..=1000).map(|n| format!("{{\"seq\":{n}}}\n")).collect();
        assert!(text.len() as u64 > 2 * BLOCK);
        assert_eq!(seq(last_of(text.as_bytes()).unwrap()), Some(1000));
    }

    #[test]
    fn test_last_event_without_a_final_newline() {
        assert_eq!(seq(last_of(b"{\"seq\":1}\n{\"seq\":2}").unwrap()), Some(2));
        // Blank lines and `\r\n` endings at the end are not events.
        assert_eq!(
            seq(last_of(b"{\"seq\":1}\r\n{\"seq\":2}\r\n\n  \n").unwrap()),
            Some(2)
        );
    }

    #[test]
    fn test_last_event_longer_than_a_block() {
        let long = "x".repeat(3 * BLOCK as usize);
        let text = format!("{{\"seq\":1}}\n{{\"seq\":2,\"log\":\"{long}\"}}\n");
        let last = last_of(text.as_bytes()).unwrap().unwrap();
        assert_eq!(last["log"], json!(long));
        assert_eq!(seq(Some(last)), Some(2));
        // The only line, longer than a block.
        let only = format!("{{\"seq\":1,\"log\":\"{long}\"}}");
        assert_eq!(seq(last_of(only.as_bytes()).unwrap()), Some(1));
    }

    #[test]
    fn test_last_event_of_an_empty_or_missing_file() {
        assert_eq!(last_of(b"").unwrap(), None);
        assert_eq!(last_of(b"\n \n").unwrap(), None);
        let dir = TempDir::new().unwrap();
        assert_eq!(last_event(dir.path()).unwrap(), None);
    }

    /// `first_event` of an `events.jsonl` holding `text`.
    fn first_of(text: &[u8]) -> io::Result<Option<Event>> {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(EVENTS_FILE), text).unwrap();
        first_event(dir.path())
    }

    #[test]
    fn test_first_event_reads_only_the_first_line() {
        assert_eq!(seq(first_of(b"{\"seq\":1}\nnot json\n").unwrap()), Some(1));
        assert_eq!(seq(first_of(b"\n  \n{\"seq\":2}\r\n").unwrap()), Some(2));
        assert_eq!(seq(first_of(b"{\"seq\":3}").unwrap()), Some(3));
        let long = "x".repeat(3 * BLOCK as usize);
        let text = format!("{{\"seq\":1,\"log\":\"{long}\"}}\n{{\"seq\":2}}\n");
        assert_eq!(seq(first_of(text.as_bytes()).unwrap()), Some(1));
        assert_eq!(first_of(b"").unwrap(), None);
        assert_eq!(first_of(b" \n\n").unwrap(), None);
        let err = first_of(b"not json\n{\"seq\":2}\n").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let dir = TempDir::new().unwrap();
        assert_eq!(first_event(dir.path()).unwrap(), None);
    }

    /// A writer appends `line + "\n"` in one `write_all`, but a reader of another run's log
    /// can see a prefix of it: a torn last line, cut anywhere, even inside a UTF-8 character.
    #[test]
    fn test_readers_ignore_a_torn_last_line() {
        let whole = "{\"seq\":1,\"log\":\"caf\u{e9}\"}\n";
        let torn_line = "{\"seq\":2,\"log\":\"na\u{ef}ve\"}";
        for cut in 1..torn_line.len() {
            let mut text = whole.as_bytes().to_vec();
            text.extend_from_slice(&torn_line.as_bytes()[..cut]);
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join(EVENTS_FILE), &text).unwrap();
            let events = read_events(dir.path()).unwrap_or_else(|e| panic!("cut {cut}: {e}"));
            assert_eq!(events.len(), 1, "cut {cut}");
            assert_eq!(seq(last_event(dir.path()).unwrap()), Some(1), "cut {cut}");
            assert_eq!(seq(first_event(dir.path()).unwrap()), Some(1), "cut {cut}");
            // The torn line is the only one: the run has no events yet.
            let only = &torn_line.as_bytes()[..cut];
            fs::write(dir.path().join(EVENTS_FILE), only).unwrap();
            assert!(read_events(dir.path()).unwrap().is_empty(), "cut {cut}");
            assert_eq!(last_event(dir.path()).unwrap(), None, "cut {cut}");
            assert_eq!(first_event(dir.path()).unwrap(), None, "cut {cut}");
        }
        // A last line longer than a block, torn.
        let long = "x".repeat(3 * BLOCK as usize);
        let text = format!("{{\"seq\":1}}\n{{\"seq\":2,\"log\":\"{long}");
        assert_eq!(seq(last_of(text.as_bytes()).unwrap()), Some(1));
        // A whole line that is not an event is still an error, even before a torn one.
        let err = last_of(b"{\"seq\":1}\nnot json\n{\"seq\":3").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// What `open` and an `append` make of a log whose writer died mid-line: the torn line
    /// goes, a whole one missing its `\n` stays, and the next event is a line of its own.
    #[test]
    fn test_open_ends_a_torn_last_line() {
        let nuls = [0u8; 1976];
        let half = b"{\"v\":1,\"seq\":2,\"ty";
        let whole = b"{\"seq\":2}";
        for (torn, seqs) in [
            (&nuls[..], vec![1, 2]),
            (&half[..], vec![1, 2]),
            (&whole[..], vec![1, 2, 3]),
            (&b""[..], vec![1, 2]),
        ] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join(EVENTS_FILE);
            let mut text = b"{\"seq\":1}\n".to_vec();
            text.extend_from_slice(torn);
            fs::write(&path, &text).unwrap();
            let mut log = EventLog::open(dir.path(), "r", "m", "emit").unwrap();
            log.append("interrupted", json!({ "cause": "crash" }))
                .unwrap();
            let events = read_events(dir.path()).unwrap();
            let got: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
            assert_eq!(got, seqs, "{torn:?}");
            assert!(is_type(events.last().unwrap(), "interrupted"));
            assert!(!fs::read(&path).unwrap().contains(&0));
        }
    }

    #[test]
    fn test_events_that_change_a_run_are_synced() {
        let dir = TempDir::new().unwrap();
        let mut log = EventLog::open(dir.path(), "r", "m", "emit").unwrap();
        SYNCS.set(0);
        for (kind, synced) in [
            ("transition", 1),
            ("script", 0),
            ("decision", 0),
            ("waiting", 1),
            ("received", 1),
            ("interrupted", 1),
            ("run_finished", 1),
        ] {
            log.append(kind, json!({})).unwrap();
            assert_eq!(SYNCS.replace(0), synced, "{kind}");
        }
    }

    #[test]
    fn test_a_bad_line_is_named_by_its_number() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(EVENTS_FILE), b"{\"seq\":1}\nnot json\n").unwrap();
        let err = read_events(dir.path()).unwrap_err().to_string();
        assert!(err.starts_with("line 2 is not an event: "), "{err}");
    }

    #[test]
    fn test_last_event_reads_only_the_last_line() {
        assert_eq!(
            seq(last_of(b"{\"seq\":1}\nnot json\n{\"seq\":3}\n").unwrap()),
            Some(3)
        );
        let err = last_of(b"{\"seq\":1}\nnot json\n").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
