use super::*;
use crate::events::EventLog;
use crate::layout::DECREE_DIR;
use std::io::Write;
use tempfile::TempDir;

/// A project folder with `.decree/runs/` and its feed.
struct Project {
    _tmp: TempDir,
    decree: PathBuf,
    feed: Arc<Feed>,
}

impl Project {
    fn new() -> Project {
        let tmp = TempDir::new().unwrap();
        let decree = tmp.path().join(DECREE_DIR);
        std::fs::create_dir_all(decree.join(RUNS_DIR)).unwrap();
        let feed = Feed::new(&decree);
        Project {
            _tmp: tmp,
            decree,
            feed,
        }
    }

    fn dir(&self, id: &str) -> PathBuf {
        self.decree.join(RUNS_DIR).join(id)
    }

    /// Make run `id` of `machine`, open, its message naming `parent` as an `invoke` child.
    fn run(&self, id: &str, machine: &str, parent: Option<&str>) {
        let dir = self.dir(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut front = format!("id: {id}\nmachine: {machine}\n");
        if let Some(parent) = parent {
            front.push_str(&format!("trigger: invoke\nparent: {parent}\n"));
        }
        std::fs::write(dir.join(MESSAGE_FILE), format!("---\n{front}---\nBody.\n")).unwrap();
        crate::open::add(&self.decree, id).unwrap();
    }

    /// Append an event to run `id` in this process, through `EventLog`.
    fn append(&self, id: &str, machine: &str, kind: &str) {
        let mut log = EventLog::open(&self.dir(id), id, machine, "inbox").unwrap();
        log.append(kind, json!({ "state": "a" })).unwrap();
    }

    /// Append a line to run `id`'s log as another process would, with `seq` and `ts`.
    fn write(&self, id: &str, seq: u64, ts: &str, kind: &str) {
        let line = json!({
            "v": 1, "seq": seq, "ts": ts, "type": kind, "run_id": id, "machine": "m",
            "trigger": "inbox", "trace_id": "0".repeat(32),
        });
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir(id).join(EVENTS_FILE))
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    fn followed(&self) -> Vec<String> {
        let inner = lock(&self.feed.inner);
        inner
            .following
            .as_ref()
            .map(|f| f.runs.keys().cloned().collect())
            .unwrap_or_default()
    }
}

/// Every note waiting in `subscription`, as `(run, seq, machine)`.
fn drain(subscription: &Subscription) -> Vec<(String, u64, String)> {
    let mut out = Vec::new();
    while let Next::Send(note) = subscription.next(Duration::ZERO) {
        out.push(seq_of(&note));
    }
    out
}

fn seq_of(note: &Note) -> (String, u64, String) {
    let event: Value = serde_json::from_str(&note.line).unwrap();
    (
        note.run.to_string(),
        event["seq"].as_u64().unwrap(),
        note.machine.to_string(),
    )
}

fn notes(of: &[(&str, u64, &str)]) -> Vec<(String, u64, String)> {
    of.iter()
        .map(|(r, s, m)| (r.to_string(), *s, m.to_string()))
        .collect()
}

#[test]
fn live_events_from_this_process_and_others_are_sent_once_in_order() {
    let p = Project::new();
    p.run("r1", "m", None);
    p.append("r1", "m", "transition");
    let (sub, start) = p.feed.subscribe(None, None).unwrap();
    assert!(start.replay.is_empty() && !start.truncated);
    // What was written before the subscribe is not sent.
    assert_eq!(drain(&sub), notes(&[]));

    p.append("r1", "m", "script");
    p.append("r1", "m", "decision");
    assert_eq!(drain(&sub), notes(&[("r1", 2, "m"), ("r1", 3, "m")]));

    // Another process's line waits for a look, and is sent once.
    p.write("r1", 4, "2026-01-01T00:00:00.000Z", "waiting");
    assert_eq!(drain(&sub), notes(&[]));
    p.feed.look_now().unwrap();
    assert_eq!(drain(&sub), notes(&[("r1", 4, "m")]));
    p.feed.look_now().unwrap();
    p.append("r1", "m", "received");
    assert_eq!(drain(&sub), notes(&[("r1", 5, "m")]));

    // A half-written line is left until its newline lands.
    let path = p.dir("r1").join(EVENTS_FILE);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"{\"seq\":6,").unwrap();
    p.feed.look_now().unwrap();
    assert_eq!(drain(&sub), notes(&[]));
    file.write_all(b"\"ts\":\"2026-01-01T00:00:00.000Z\",\"machine\":\"m\"}\n")
        .unwrap();
    p.feed.look_now().unwrap();
    assert_eq!(drain(&sub), notes(&[("r1", 6, "m")]));
}

#[test]
fn a_run_another_process_made_and_finished_between_looks_is_sent_and_forgotten() {
    let p = Project::new();
    let (sub, _) = p.feed.subscribe(None, None).unwrap();
    // Made, run and finished by another daemon: its `open/` file came and went.
    std::fs::create_dir_all(p.dir("r2")).unwrap();
    p.write("r2", 1, "2026-01-01T00:00:00.000Z", "transition");
    p.write("r2", 2, "2026-01-01T00:00:00.001Z", "run_finished");
    p.feed.look_now().unwrap();
    assert_eq!(drain(&sub), notes(&[("r2", 1, "m"), ("r2", 2, "m")]));
    assert!(p.followed().is_empty(), "{:?}", p.followed());

    // `decree retry` appends to it and writes its `open/` file: only the new line is sent.
    p.write("r2", 3, "2026-01-01T00:00:01.000Z", "transition");
    crate::open::add(&p.decree, "r2").unwrap();
    p.feed.look_now().unwrap();
    assert_eq!(drain(&sub), notes(&[("r2", 3, "m")]));
    assert_eq!(p.followed(), ["r2"]);

    // It finishes and leaves `open/`: forgotten after its last line is sent.
    p.write("r2", 4, "2026-01-01T00:00:02.000Z", "run_finished");
    crate::open::remove(&p.decree, "r2").unwrap();
    p.feed.look_now().unwrap();
    assert_eq!(drain(&sub), notes(&[("r2", 4, "m")]));
    assert!(p.followed().is_empty());

    // A pruned run is forgotten too.
    p.run("r3", "m", None);
    p.append("r3", "m", "transition");
    assert_eq!(drain(&sub), notes(&[("r3", 1, "m")]));
    std::fs::remove_dir_all(p.dir("r3")).unwrap();
    crate::open::remove(&p.decree, "r3").unwrap();
    p.feed.look_now().unwrap();
    assert!(p.followed().is_empty());
}

#[test]
fn machines_selects_runs_by_their_root_runs_machine() {
    let p = Project::new();
    p.run("a1", "a", None);
    p.run("b1", "b", None);
    p.run("c1", "b", Some("a1"));
    p.append("a1", "a", "transition");
    let (sub, _) = p
        .feed
        .subscribe(None, Some(BTreeSet::from(["a".to_string()])))
        .unwrap();
    p.append("a1", "a", "waiting");
    p.append("b1", "b", "transition");
    p.append("c1", "b", "transition");
    assert_eq!(drain(&sub), notes(&[("a1", 2, "a"), ("c1", 1, "a")]));
    // Without a filter, the child is still named by its root's machine.
    let (all, _) = p.feed.subscribe(None, None).unwrap();
    p.append("c1", "b", "script");
    p.append("b1", "b", "script");
    assert_eq!(drain(&all), notes(&[("c1", 2, "a"), ("b1", 2, "b")]));
}

#[test]
fn a_subscriber_that_falls_behind_overflows_and_never_holds_up_a_writer() {
    let p = Project::new();
    p.run("r", "m", None);
    let (slow, _) = p.feed.subscribe(None, None).unwrap();
    let (fast, _) = p.feed.subscribe(None, None).unwrap();
    let mut log = EventLog::open(&p.dir("r"), "r", "m", "inbox").unwrap();
    let mut heard = 0;
    for _ in 0..BUFFER + 10 {
        log.append("script", json!({})).unwrap();
        heard += drain(&fast).len();
    }
    assert_eq!(heard, BUFFER + 10, "a reading subscriber hears every event");
    let mut sent = 0;
    loop {
        match slow.next(Duration::ZERO) {
            Next::Send(_) => sent += 1,
            Next::Overflow => break,
            Next::Ended | Next::Idle => panic!("no overflow after {sent}"),
        }
    }
    assert_eq!(sent, BUFFER);
    // The overflowed subscription is no longer fed.
    assert_eq!(lock(&p.feed.inner).subscriptions.len(), 1);
    p.feed.unsubscribe(&fast);
    assert!(lock(&p.feed.inner).following.is_none());
}

#[test]
fn replay_sends_every_event_from_the_cursor_in_run_order_with_safe_cursors() {
    let p = Project::new();
    // `old` finished before the cursor; `late` finished after it; `open` is still open.
    std::fs::create_dir_all(p.dir("old")).unwrap();
    p.write("old", 1, "2026-01-01T00:00:00.000Z", "transition");
    p.write("old", 2, "2026-01-01T00:00:01.000Z", "run_finished");
    std::fs::create_dir_all(p.dir("late")).unwrap();
    p.write("late", 1, "2026-01-01T00:00:05.000Z", "transition");
    p.write("late", 2, "2026-01-01T00:00:20.000Z", "script");
    p.write("late", 3, "2026-01-01T00:00:30.000Z", "run_finished");
    p.run("open", "m", None);
    p.write("open", 1, "2026-01-01T00:00:02.000Z", "transition");
    // A second writer stamped this one earlier than the line before it.
    p.write("open", 2, "2026-01-01T00:00:25.000Z", "waiting");
    p.write("open", 3, "2026-01-01T00:00:24.000Z", "run_finished");

    let after = parse_cursor("2026-01-01T00:00:10Z").unwrap();
    let (sub, start) = p.feed.subscribe(Some(after), None).unwrap();
    assert!(!start.truncated);
    assert_eq!(start.cursor, after);
    let got: Vec<_> = start.replay.iter().map(seq_of).collect();
    assert_eq!(
        got,
        notes(&[
            ("late", 2, "m"),
            ("open", 2, "m"),
            ("open", 3, "m"),
            ("late", 3, "m")
        ])
    );
    // Each cursor promises that every event before it was sent: none still to come is
    // earlier, and none is past the cursor at registering.
    for (i, note) in start.replay.iter().enumerate() {
        for later in &start.replay[i + 1..] {
            assert!(later.ts.unwrap() >= note.cursor, "{note:?} then {later:?}");
        }
        assert!(note.cursor >= after);
    }
    let cursors: Vec<_> = start.replay.iter().map(|n| n.cursor).collect();
    assert!(cursors.windows(2).all(|w| w[0] <= w[1]), "{cursors:?}");
    // A live line already replayed is not sent again.
    p.feed.look_now().unwrap();
    while let Next::Send(note) = sub.next(Duration::ZERO) {
        assert!(note.replayed_in(&start.replayed), "{note:?}");
    }

    // A cursor before every run on disk: runs may have been pruned.
    let early = parse_cursor("2025-12-31T00:00:00Z").unwrap();
    let (_, start) = p.feed.subscribe(Some(early), None).unwrap();
    assert!(start.truncated);
    assert_eq!(start.replay.len(), 8);
}

#[test]
fn an_event_notification_carries_the_line_as_written() {
    let note = Note {
        run: Arc::from("r"),
        machine: Arc::from("a"),
        offset: 0,
        line: Arc::from(r#"{"v":1,"seq":1,"ts":"2026-01-01T00:00:00.000Z","type":"transition"}"#),
        ts: None,
        cursor: parse_cursor("2026-01-01T00:00:00.5Z").unwrap(),
    };
    let line = String::from_utf8(note.to_line()).unwrap();
    assert!(line.ends_with("}}}\n") && line.matches('\n').count() == 1);
    assert!(line.contains(r#""event":{"v":1,"seq":1,"ts":"2026-01-01T00:00:00.000Z","type":"#));
    let value: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["params"]["cursor"], "2026-01-01T00:00:00.500000Z");
    assert_eq!(value["params"]["run"], "r");
    assert_eq!(value["params"]["machine"], "a");
    let overflow: Value = serde_json::from_slice(&overflow_line(
        parse_cursor("2026-01-01T00:00:00Z").unwrap(),
    ))
    .unwrap();
    assert_eq!(overflow["method"], "events.overflow");
    assert_eq!(overflow["params"]["cursor"], "2026-01-01T00:00:00.000000Z");
    assert!(parse_cursor("yesterday").is_err());
}

/// AC: a client given cursor `C`, then a clock that steps back a minute: every event written
/// after `C` was issued is replayed from `C`, none has a `ts` before `C`, and the feed said
/// once that the clock is behind.
#[test]
fn a_clock_that_steps_back_never_stamps_an_event_before_an_issued_cursor() {
    let p = Project::new();
    p.run("r", "m", None);
    p.append("r", "m", "transition");
    let (sub, start) = p.feed.subscribe(None, None).unwrap();
    let c = start.cursor;
    // The mark was written before the cursor was handed out.
    assert_eq!(mark(&p.decree), Some(c));
    assert!(
        crate::open::listed(&p.decree).unwrap() == ["r"],
        "readers of open/ skip the mark"
    );
    p.feed.unsubscribe(&sub);

    step_clock(&p.decree, TimeDelta::minutes(-1));
    let first_new = p.dir("r").join(EVENTS_FILE);
    let before = std::fs::read_to_string(&first_new).unwrap().lines().count();
    for kind in ["script", "decision", "waiting"] {
        p.append("r", "m", kind);
        // Looks while the clock is behind: the cursor holds, and the notice is printed once.
        p.feed.look_now().unwrap();
    }
    let (sub2, _) = p.feed.subscribe(None, None).unwrap();
    p.append("r", "m", "run_finished");
    p.feed.look_now().unwrap();
    assert_eq!(p.feed.clock_notices(), 1);
    assert_eq!(mark(&p.decree), Some(c), "the cursor never goes back");
    p.feed.unsubscribe(&sub2);

    let written: Vec<Value> = std::fs::read_to_string(&first_new)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let after_c: Vec<u64> = written[before..]
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(after_c, [2, 3, 4, 5]);
    for event in &written[before..] {
        let ts = parse_cursor(event["ts"].as_str().unwrap()).unwrap();
        assert!(ts >= c, "{event} is stamped before the cursor {c}");
    }
    let (_, start) = p.feed.subscribe(Some(c), None).unwrap();
    let replayed: Vec<u64> = start
        .replay
        .iter()
        .map(|n| seq_of(n).1)
        .filter(|seq| *seq >= 2)
        .collect();
    assert_eq!(replayed, after_c);

    // The clock catches up, and passes where it was (a whole second on: the test may run
    // within one millisecond): the notice may come again at the next step back, not before.
    step_clock(&p.decree, TimeDelta::minutes(1) + TimeDelta::seconds(1));
    let (sub3, _) = p.feed.subscribe(None, None).unwrap();
    assert!(mark(&p.decree).unwrap() > c);
    p.feed.unsubscribe(&sub3);
    assert_eq!(p.feed.clock_notices(), 1);
}

#[test]
fn a_cursor_and_a_held_ts_are_whole_milliseconds() {
    let t = parse_cursor("2026-01-01T00:00:00.123456Z").unwrap();
    assert_eq!(cursor_text(floor_ms(t)), "2026-01-01T00:00:00.123000Z");
    // A `ts` written at the mark is not below it.
    let p = Project::new();
    write_mark(&p.decree, floor_ms(t)).unwrap();
    step_clock(&p.decree, TimeDelta::days(-3650));
    assert_eq!(
        crate::events::timestamp(stamp(&p.decree)),
        "2026-01-01T00:00:00.123Z"
    );
}
