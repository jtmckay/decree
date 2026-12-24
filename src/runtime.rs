//! Runtime: running scripts (docs/reference/scripts.md, Execution). `resolve` finds the file
//! a script name stands for; `Executor` runs scripts for one run: environment, log, process
//! group, timeout, attempts, the event file, and one `script` event in `events.jsonl` per
//! execution (docs/reference/runs.md).

pub(crate) mod resolve;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use crate::events::{timestamp, EventLog, EVENTS_FILE};
use crate::layout::MESSAGE_FILE;
use crate::machine::{is_reserved_event, Attempts, DataSpec, LoadedMachine, ScriptInvoke};
use crate::trace::{self, TraceParent, TRACEPARENT_ENV, TRACESTATE_ENV};
use resolve::{resolve_script, ScriptError};

/// `DECREE_STATE`, and the state in log names, for root `onentry` and `onexit` scripts.
pub const ROOT_STATE: &str = "_root";

/// How long a stopped script's process group gets between SIGTERM and SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(10);

/// How often a running script is checked for exit, timeout and signals.
const POLL: Duration = Duration::from_millis(10);

/// Prefix of stderr lines in a script log, with one trailing space.
/// This attempt's `attempts` entry, set only when the invoke lists its attempts.
const ATTEMPT_VALUE_ENV: &str = "DECREE_ATTEMPT_VALUE";

/// The whole `attempts` list, space-separated, set only when the invoke lists its attempts.
const ATTEMPT_VALUES_ENV: &str = "DECREE_ATTEMPT_VALUES";

/// The running decree, as Make's `MAKE` and Cargo's `CARGO`, so a script calls the decree
/// that runs it whether or not that one is on `PATH`.
const DECREE_ENV: &str = "DECREE";

/// When a script runs: SCXML `<onentry>`, `<invoke>` or `<onexit>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    OnEntry,
    Invoke,
    OnExit,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::OnEntry => "onentry",
            Phase::Invoke => "invoke",
            Phase::OnExit => "onexit",
        }
    }
}

/// Why a script could not be run to completion.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Script(#[from] ScriptError),

    #[error("script `{script}`: cannot run {}: {source}", path.display())]
    Spawn {
        script: String,
        path: PathBuf,
        source: io::Error,
    },

    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },

    /// SIGINT or SIGTERM arrived while the script ran. It was stopped and has no `script`
    /// event; the caller interrupts the run (docs/reference/messages.md, Stopping).
    #[error("interrupted by a signal while script `{script}` was running")]
    Interrupted { script: String },
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> RuntimeError + '_ {
    move |source| RuntimeError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Set `flag` on SIGINT and SIGTERM instead of terminating (docs/reference/scripts.md, Signals). The
/// executor polls the flag and stops the running script's process group.
pub fn register_signals(flag: &Arc<AtomicBool>) -> io::Result<()> {
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(flag))?;
    }
    Ok(())
}

/// `DECREE_DATA_<NAME>` for each `data` entry: the message's `params` value, else the
/// default. Ints as decimal, numbers in their shortest round-trip form (`0.5`, `2`), bools
/// as `true` or `false` (docs/reference/scripts.md, Environment).
pub fn data_env(
    data: &BTreeMap<String, DataSpec>,
    params: &serde_norway::Mapping,
) -> Vec<(String, String)> {
    data.iter()
        .map(|(name, spec)| {
            let value = params.get(name.as_str()).unwrap_or(&spec.default);
            let text = match value {
                serde_norway::Value::String(s) => s.clone(),
                serde_norway::Value::Bool(b) => b.to_string(),
                serde_norway::Value::Number(n) => match (n.as_i64(), n.as_f64()) {
                    (Some(i), _) => i.to_string(),
                    // `{}` on an f64 is its shortest round-trip form, without `.0`.
                    (None, Some(x)) => x.to_string(),
                    (None, None) => n.to_string(),
                },
                other => serde_norway::to_string(other)
                    .unwrap_or_default()
                    .trim_end()
                    .to_string(),
            };
            (format!("DECREE_DATA_{}", name.to_uppercase()), text)
        })
        .collect()
}

/// Each script log is capped at 2 MiB (docs/reference/scripts.md, Execution).
pub(crate) const MAX_LOG_SIZE: u64 = 2_097_152;

/// The run an `Executor` runs scripts for.
#[derive(Debug, Clone)]
pub struct RunInfo {
    /// Absolute path of the directory containing `.decree/`.
    pub project_root: PathBuf,
    /// Absolute path of `runs/<id>/`, which must exist.
    pub run_dir: PathBuf,
    pub run_id: String,
    pub machine: String,
    pub trigger: String,
    /// `DECREE_DATA_*` variables, from `data_env`.
    pub data: Vec<(String, String)>,
    /// `DECREE_PARENT`: in a child run, the parent run's id.
    pub parent: Option<String>,
    /// `DECREE_PARENT_RUN_DIR`: in a child run, the absolute path of the parent's folder.
    pub parent_run_dir: Option<PathBuf>,
    /// `DECREE_ROOT_RUN_DIR`: the folder of the root run, the run that started this piece
    /// of work (`Context::root_run`); `run_dir` itself in a run that started its own.
    pub root_run_dir: PathBuf,
    /// `DECREE_RUN_ATTEMPT`: 1, plus one for each `decree retry` of the run.
    pub run_attempt: u32,
    /// `DECREE_REQUEST` and `DECREE_REPLY`: in a router run, the request decree wrote and
    /// where the reply must go (docs/reference/runs.md, Model).
    pub router: Option<RouterFiles>,
    /// `DECREE_MAX_DEPTH`: the project's `max_depth`, which `decree emit` in the script
    /// checks against.
    pub max_depth: u32,
    /// From `.decree/.env`, without the variables decree's own environment sets, then from
    /// the machine's `env_file`, which wins over that environment.
    pub env: Vec<(String, String)>,
}

/// The two files of a router run, both in its run folder.
#[derive(Debug, Clone)]
pub struct RouterFiles {
    pub request: PathBuf,
    pub reply: PathBuf,
}

/// One script execution: what to run and the per-execution `DECREE_*` values.
#[derive(Debug, Clone)]
pub struct ScriptRun<'a> {
    pub script: &'a str,
    /// The state the script runs for, or `ROOT_STATE`.
    pub state: &'a str,
    pub phase: Phase,
    pub visits: u32,
    pub attempt: u32,
    /// `DECREE_MAX_ATTEMPTS`: the number of attempts in a visit.
    pub attempt_count: u32,
    /// `DECREE_ATTEMPT_VALUE`: this attempt's `attempts` entry. Unset with the integer form,
    /// and for `onentry` and `onexit` scripts.
    pub attempt_value: Option<&'a str>,
    /// `DECREE_ATTEMPT_VALUES`: the whole `attempts` list. Unset with the integer form.
    pub attempt_values: Option<&'a [String]>,
    /// `DECREE_EVENTS`: what the state accepts, from `LoadedMachine::accepted_events`.
    pub events: &'a [String],
    /// `DECREE_WAIT_ID`, `DECREE_QUESTION` and `DECREE_CHOICES`: set for the `notify` script of
    /// a `reply` state, empty otherwise.
    pub wait_id: &'a str,
    pub question: &'a str,
    pub choices: &'a Path,
    pub timeout: Option<Duration>,
    /// A script invoke, whose event decree reads: it gets a fresh `.event` file as
    /// `DECREE_EVENT_FILE`. Other scripts get an empty `DECREE_EVENT_FILE`.
    pub names_event: bool,
}

impl<'a> ScriptRun<'a> {
    /// `script` for `state` in `phase`: attempt 1 of 1, no visits, no wait, no timeout.
    pub fn new(script: &'a str, state: &'a str, phase: Phase) -> Self {
        ScriptRun {
            script,
            state,
            phase,
            visits: 0,
            attempt: 1,
            attempt_count: 1,
            attempt_value: None,
            attempt_values: None,
            events: &[],
            wait_id: "",
            question: "",
            choices: Path::new(""),
            timeout: None,
            names_event: false,
        }
    }
}

/// A finished script execution.
#[derive(Debug, Clone)]
pub struct Execution {
    /// `None` if the script was killed by a signal.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// The trimmed contents of `DECREE_EVENT_FILE`, if the script names its event, exited
    /// 0 and wrote a name to it.
    pub event: Option<String>,
    /// Log filename in the run folder.
    pub log: String,
    /// The file that ran.
    pub path: PathBuf,
}

impl Execution {
    /// Exited 0 within its timeout. A timed-out script counts as a non-zero exit.
    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out
    }
}

/// The event an invoke raises (docs/reference/scripts.md, Events from an invoke).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvokeEvent {
    /// From the exit code: `done` (exit 0, no event named) or `error`.
    ExitCode(&'static str),
    /// Named in `DECREE_EVENT_FILE` by an invoke that exited 0.
    Script(String),
    /// Named, but reserved or matching no transition of the state or its ancestors:
    /// the event is `error`, and the `transition` event records `invalid_event`.
    Invalid(String),
}

/// What `Executor::run_invoke` led to.
#[derive(Debug)]
pub enum Invoked {
    Ran(InvokeOutcome),
    /// An attempt failed and the invoke's `backoff` puts attempt `attempt` off until `at`.
    Later {
        attempt: u32,
        at: DateTime<Utc>,
    },
}

#[cfg(test)]
impl Invoked {
    /// The outcome of an invoke that has no `backoff`.
    fn ran(self) -> InvokeOutcome {
        match self {
            Invoked::Ran(outcome) => outcome,
            later => panic!("{later:?}"),
        }
    }
}

/// The result of a state's invoke, after its attempts.
#[derive(Debug, Clone)]
pub struct InvokeOutcome {
    pub event: InvokeEvent,
    /// The last attempt's execution.
    pub execution: Execution,
}

/// `runs/<id>/.event`: where a script invoke names its event, `DECREE_EVENT_FILE`
/// (docs/reference/scripts.md, Events from an invoke).
pub const EVENT_FILE: &str = ".event";

/// `runs/<id>/.running`: the script running now (docs/reference/scripts.md, Execution).
pub const RUNNING_FILE: &str = ".running";

/// The contents of `.running`. `decree status` and `decree tail` read it; it is not part
/// of the record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Running {
    pub pid: u32,
    pub state: String,
    pub phase: String,
    pub script: String,
    /// RFC 3339 UTC with milliseconds.
    pub started_at: String,
    /// Log filename in the run folder.
    pub log: String,
}

impl Running {
    /// The `.running` in `run_dir`, or `None` if no script is running. A file that does
    /// not parse (being replaced right now) also reads as `None`.
    pub fn read(run_dir: &Path) -> io::Result<Option<Running>> {
        match fs::read(run_dir.join(RUNNING_FILE)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write it to `run_dir` through a temp file and a rename.
    fn write(&self, run_dir: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        crate::message::write_replace(&run_dir.join(RUNNING_FILE), &bytes).map_err(|(_, e)| e)
    }

    /// Delete `run_dir`'s `.running`; a missing one is fine.
    pub fn remove(run_dir: &Path) -> io::Result<()> {
        match fs::remove_file(run_dir.join(RUNNING_FILE)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Runs the scripts of one run (docs/reference/scripts.md, Execution) and appends their `script` events.
#[derive(Debug)]
pub struct Executor {
    info: RunInfo,
    events: EventLog,
    shutdown: Arc<AtomicBool>,
    next_log: u32,
    /// `DECREE_RECEIVED`: the last reply this run received.
    pub received: Option<PathBuf>,
}

impl Executor {
    /// Open the run's event log. Log numbers continue after the logs already in the run
    /// folder. A set `shutdown` flag (see `register_signals`) stops the running script.
    pub fn open(info: RunInfo, shutdown: Arc<AtomicBool>) -> Result<Self, RuntimeError> {
        let events = EventLog::open(&info.run_dir, &info.run_id, &info.machine, &info.trigger)
            .map_err(io_err(&info.run_dir.join(EVENTS_FILE)))?;
        let next_log = next_log_number(&info.run_dir).map_err(io_err(&info.run_dir))?;
        Ok(Executor {
            info,
            events,
            shutdown,
            next_log,
            received: None,
        })
    }

    pub fn info(&self) -> &RunInfo {
        &self.info
    }

    /// The run's event log, for the events the interpreter appends.
    pub fn events(&mut self) -> &mut EventLog {
        &mut self.events
    }

    /// Run `script`, the invoke of `state`, from attempt `attempt` (1 but after a `backoff`),
    /// re-running it in place while it fails and attempts remain, each with its `attempts`
    /// entry, and pick its event. Each failed attempt but the last appends a `transition`
    /// event with `source: "attempt"`; with a `backoff`, the next is then left for later.
    pub fn run_invoke(
        &mut self,
        machine: &LoadedMachine,
        state: usize,
        script: &ScriptInvoke,
        visits: u32,
        mut attempt: u32,
    ) -> Result<Invoked, RuntimeError> {
        let node = &machine.nodes[state];
        let attempt_count = machine.attempt_count(state);
        let attempt_values = machine.attempts(state).and_then(Attempts::values);
        let events = machine.accepted_events(state);
        let execution = loop {
            let execution = self.run_script(&ScriptRun {
                visits,
                attempt,
                attempt_count,
                attempt_value: machine.attempt_value(state, attempt),
                attempt_values,
                events: &events,
                timeout: script.timeout,
                names_event: true,
                ..ScriptRun::new(&script.name, &node.id, Phase::Invoke)
            })?;
            if execution.succeeded() || attempt >= attempt_count {
                break execution;
            }
            attempt += 1;
            let next_value = machine.attempt_value(state, attempt);
            self.append_attempt(&node.id, execution.exit_code, next_value)?;
            if let Some(backoff) = &script.backoff {
                let at = chrono::TimeDelta::from_std(backoff.delay(attempt - 1))
                    .ok()
                    .and_then(|d| Utc::now().checked_add_signed(d))
                    .unwrap_or(DateTime::<Utc>::MAX_UTC);
                return Ok(Invoked::Later { attempt, at });
            }
        };
        let event = if !execution.succeeded() {
            InvokeEvent::ExitCode("error")
        } else {
            match execution.event.clone() {
                // Naming `done` is the same as naming nothing.
                Some(e) if e == "done" => InvokeEvent::ExitCode("done"),
                Some(e) if is_reserved_event(&e) || !machine.handles(state, &e) => {
                    InvokeEvent::Invalid(e)
                }
                Some(e) => InvokeEvent::Script(e),
                None => InvokeEvent::ExitCode("done"),
            }
        };
        Ok(Invoked::Ran(InvokeOutcome { event, execution }))
    }

    /// A failed attempt that will be re-run: `error`, with `from` and `to` equal, and the
    /// `attempt_value` of the attempt about to run, if it has one.
    fn append_attempt(
        &mut self,
        state: &str,
        exit_code: Option<i32>,
        attempt_value: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let mut fields = json!({
            "from": state,
            "event": "error",
            "to": state,
            "source": "attempt",
            "exit_code": exit_code,
        });
        if let Some(value) = attempt_value {
            fields["attempt_value"] = json!(value);
        }
        self.append("transition", fields)
    }

    fn append(&mut self, kind: &str, fields: Value) -> Result<(), RuntimeError> {
        let path = self.info.run_dir.join(EVENTS_FILE);
        self.events
            .append(kind, fields)
            .map(drop)
            .map_err(io_err(&path))
    }

    /// The next `NNNN-<state>-<name>.log` filename in the run folder, `NNNN-<state>.log`
    /// when the script is named as its state.
    fn reserve_log(&mut self, state: &str, name: &str) -> String {
        let log = if state == name {
            format!("{:04}-{state}.log", self.next_log)
        } else {
            format!("{:04}-{state}-{name}.log", self.next_log)
        };
        self.next_log += 1;
        log
    }

    /// Resolve and run one script, log its output, and append its `script` event. On
    /// SIGINT or SIGTERM the script's process group is stopped, no event is written, and
    /// the result is `RuntimeError::Interrupted`.
    pub fn run_script(&mut self, run: &ScriptRun) -> Result<Execution, RuntimeError> {
        let decree_dir = self.info.project_root.join(crate::layout::DECREE_DIR);
        let path = resolve_script(&decree_dir, &self.info.machine, run.script)?;
        let interrupted = || RuntimeError::Interrupted {
            script: run.script.to_string(),
        };
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(interrupted());
        }

        // The machine's state folder, created before its first script runs
        // (docs/reference/scripts.md, State).
        let state = crate::layout::state_dir(&self.info.project_root, &self.info.machine);
        fs::create_dir_all(&state).map_err(io_err(&state))?;

        let log = self.reserve_log(run.state, run.script);
        let log_path = self.info.run_dir.join(&log);
        let log_file = File::create(&log_path).map_err(io_err(&log_path))?;
        // A fresh, empty event file for every execution, so an earlier attempt's event
        // never carries over.
        let event_path = run.names_event.then(|| self.info.run_dir.join(EVENT_FILE));
        if let Some(event_path) = &event_path {
            File::create(event_path).map_err(io_err(event_path))?;
        }

        // The script's span, named in its `TRACEPARENT` before it starts.
        let span_id = trace::new_span_id();
        let mut cmd = Command::new(&path);
        cmd.current_dir(&self.info.project_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // An inherited `TRACESTATE` belongs to another trace.
            .env_remove(TRACESTATE_ENV)
            // Its own process group, so a stop reaches the whole tree.
            .process_group(0);
        // A decree started inside another decree run (a test suite run by a gate script, say)
        // must not hand the outer run's variables to its scripts: it sets every `DECREE_*`
        // variable a script gets (docs/reference/scripts.md, Environment) itself.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("DECREE_") {
                cmd.env_remove(&name);
            }
        }
        cmd.envs(self.env(run, event_path.as_deref(), &span_id));
        // The background group must not be stopped for touching the TTY.
        // SAFETY: signal(2) is async-signal-safe, and the closure allocates nothing.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGTTIN, libc::SIG_IGN);
                libc::signal(libc::SIGTTOU, libc::SIG_IGN);
                Ok(())
            });
        }

        let started_at = Utc::now();
        let start = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(source) => {
                remove_event_file(event_path.as_deref())?;
                return Err(RuntimeError::Spawn {
                    script: run.script.to_string(),
                    path: path.clone(),
                    source,
                });
            }
        };
        let running = Running {
            pid: child.id(),
            state: run.state.to_string(),
            phase: run.phase.as_str().to_string(),
            script: run.script.to_string(),
            started_at: timestamp(started_at),
            log: log.clone(),
        };
        let running_path = self.info.run_dir.join(RUNNING_FILE);
        if let Err(e) = running.write(&self.info.run_dir) {
            // The script runs on without its `.running`; stop it rather than leak it.
            stop_group(&mut child, KILL_GRACE).map_err(io_err(&path))?;
            remove_event_file(event_path.as_deref())?;
            return Err(io_err(&running_path)(e));
        }
        let log_file = Arc::new(Mutex::new(log_file));
        let stdout = child
            .stdout
            .take()
            .map(|out| spawn_reader(out, Arc::clone(&log_file)));
        let stderr = child
            .stderr
            .take()
            .map(|err| spawn_reader(err, Arc::clone(&log_file)));

        let deadline = run.timeout.map(|t| start + t);
        let (status, stop) =
            wait_child(&mut child, deadline, &self.shutdown).map_err(io_err(&path))?;
        // The readers end once every process holding the pipes has exited.
        join_reader(stdout).map_err(io_err(&log_path))?;
        join_reader(stderr).map_err(io_err(&log_path))?;
        let duration = start.elapsed();
        let exited_zero = stop == Stop::Exited && status.code() == Some(0);
        // Read only after exit 0; deleted either way.
        let event = match &event_path {
            Some(p) if exited_zero => read_event_file(p)?,
            _ => None,
        };
        remove_event_file(event_path.as_deref())?;
        truncate_log_if_needed(&log_path, MAX_LOG_SIZE).map_err(io_err(&log_path))?;
        if stop == Stop::Signal {
            // No `script` event; the script is no longer running.
            Running::remove(&self.info.run_dir).map_err(io_err(&running_path))?;
            return Err(interrupted());
        }

        let execution = Execution {
            exit_code: status.code(),
            timed_out: stop == Stop::Timeout,
            event,
            log,
            path,
        };
        let mut fields = Map::new();
        fields.insert("state".into(), json!(run.state));
        fields.insert("phase".into(), json!(run.phase.as_str()));
        fields.insert("script".into(), json!(run.script));
        fields.insert("path".into(), json!(self.display_path(&execution.path)));
        fields.insert("attempt".into(), json!(run.attempt));
        if let Some(value) = run.attempt_value {
            fields.insert("attempt_value".into(), json!(value));
        }
        fields.insert("started_at".into(), json!(timestamp(started_at)));
        fields.insert("duration_ms".into(), json!(duration.as_millis() as u64));
        fields.insert("exit_code".into(), json!(execution.exit_code));
        if execution.timed_out {
            fields.insert("timed_out".into(), json!(true));
        }
        fields.insert("log".into(), json!(execution.log));
        fields.insert("span_id".into(), json!(span_id));
        self.append("script", Value::Object(fields))?;
        Running::remove(&self.info.run_dir).map_err(io_err(&running_path))?;
        Ok(execution)
    }

    /// The environment for `run` (docs/reference/scripts.md, Environment), added to the
    /// inherited one, in precedence order: `.decree/env`, the invoke's `env`, then decree's
    /// own variables.
    /// `event_file` is `DECREE_EVENT_FILE`, if the script names its event. `span_id` is the
    /// script's span, which `TRACEPARENT` names in the run's trace (W3C Trace Context through
    /// OpenTelemetry's environment variable carrier), with the message's `TRACESTATE`.
    fn env(
        &self,
        run: &ScriptRun,
        event_file: Option<&Path>,
        span_id: &str,
    ) -> Vec<(String, std::ffi::OsString)> {
        let info = &self.info;
        let mut events = run.events.to_vec();
        events.sort();
        let received = self.received.as_deref().unwrap_or(Path::new(""));
        let (request, reply) = match &info.router {
            Some(r) => (r.request.as_path(), r.reply.as_path()),
            None => (Path::new(""), Path::new("")),
        };
        let mut vars: Vec<(String, std::ffi::OsString)> = [
            ("PROJECT_ROOT", info.project_root.as_os_str().into()),
            ("MESSAGE", info.run_dir.join(MESSAGE_FILE).into()),
            ("MESSAGE_ID", info.run_id.clone().into()),
            ("MACHINE", info.machine.clone().into()),
            ("STATE", run.state.into()),
            ("PHASE", run.phase.as_str().into()),
            ("VISITS", run.visits.to_string().into()),
            ("RUN_ATTEMPT", info.run_attempt.to_string().into()),
            ("MAX_DEPTH", info.max_depth.to_string().into()),
            ("RUN_DIR", info.run_dir.as_os_str().into()),
            (
                "STATE_DIR",
                crate::layout::state_dir(&info.project_root, &info.machine).into(),
            ),
            ("ATTEMPT", run.attempt.to_string().into()),
            ("MAX_ATTEMPTS", run.attempt_count.to_string().into()),
            (
                "FINAL_ATTEMPT",
                (run.attempt == run.attempt_count).to_string().into(),
            ),
            ("TRIGGER", info.trigger.clone().into()),
            ("EVENTS", events.join(" ").into()),
            (
                "EVENT_FILE",
                event_file.unwrap_or(Path::new("")).as_os_str().into(),
            ),
            ("PARENT", info.parent.clone().unwrap_or_default().into()),
            (
                "PARENT_RUN_DIR",
                info.parent_run_dir.clone().unwrap_or_default().into(),
            ),
            ("ROOT_RUN_DIR", info.root_run_dir.as_os_str().into()),
            ("REQUEST", request.as_os_str().into()),
            ("REPLY", reply.as_os_str().into()),
            ("WAIT_ID", run.wait_id.into()),
            ("QUESTION", run.question.into()),
            ("CHOICES", run.choices.as_os_str().into()),
            ("RECEIVED", received.as_os_str().into()),
        ]
        .into_iter()
        .map(|(name, value)| (format!("DECREE_{name}"), value))
        .collect();
        let exe = std::env::current_exe().unwrap_or_else(|_| "decree".into());
        vars.push((DECREE_ENV.to_string(), exe.into()));
        if let Some(value) = run.attempt_value {
            vars.push((ATTEMPT_VALUE_ENV.to_string(), value.into()));
        }
        if let Some(values) = run.attempt_values {
            vars.push((ATTEMPT_VALUES_ENV.to_string(), values.join(" ").into()));
        }
        vars.extend(
            info.data
                .iter()
                .map(|(name, value)| (name.clone(), value.into())),
        );
        // `DECREE_NEED_<NEED>`: the plugin that meets each need of the machine's plugin.
        let decree_dir = info.project_root.join(crate::layout::DECREE_DIR);
        vars.extend(
            crate::plugin::need_env(&decree_dir, &info.machine)
                .into_iter()
                .map(|(name, value)| (name, value.into())),
        );
        let traceparent = TraceParent::format(self.events.trace_id(), span_id);
        vars.push((TRACEPARENT_ENV.to_string(), traceparent.into()));
        if let Some(tracestate) = self.events.tracestate() {
            vars.push((TRACESTATE_ENV.to_string(), tracestate.into()));
        }
        // Later entries win, and all win over the inherited environment: the `.env` files,
        // then decree's own variables.
        let mut all: Vec<(String, std::ffi::OsString)> = info
            .env
            .iter()
            .map(|(name, value)| (name.clone(), value.into()))
            .collect();
        all.extend(vars);
        all
    }

    /// A script path as the `script` event records it: relative to the project root.
    fn display_path(&self, path: &Path) -> String {
        let decree_dir = self.info.project_root.join(crate::layout::DECREE_DIR);
        if path.starts_with(&decree_dir) {
            if let Ok(rel) = path.strip_prefix(&self.info.project_root) {
                return rel.display().to_string();
            }
        }
        path.display().to_string()
    }
}

/// One more than the highest `NNNN-` prefix of a `.log` file in `run_dir`.
pub(crate) fn next_log_number(run_dir: &Path) -> io::Result<u32> {
    let mut highest = 0;
    for entry in fs::read_dir(run_dir)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str().filter(|n| n.ends_with(".log")) else {
            continue;
        };
        let number = name
            .split_once('-')
            .map(|(n, _)| n)
            .filter(|n| n.len() >= 4 && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<u32>().ok());
        highest = highest.max(number.unwrap_or(0));
    }
    Ok(highest + 1)
}

/// The event a script named in `path` (docs/reference/scripts.md, Events from an invoke):
/// the contents with surrounding whitespace trimmed, or `None` if that leaves nothing or
/// the file is gone.
fn read_event_file(path: &Path) -> Result<Option<String>, RuntimeError> {
    match fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let name = text.trim();
            Ok((!name.is_empty()).then(|| name.to_string()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err(path)(e)),
    }
}

/// Delete the event file at `path`, if any; a missing one is fine.
fn remove_event_file(path: Option<&Path>) -> Result<(), RuntimeError> {
    let Some(path) = path else { return Ok(()) };
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io_err(path)(e)),
        _ => Ok(()),
    }
}

/// Copy `source` into `log` line by line, unmarked, so stdout and stderr interleave as a
/// terminal shows them (as CI runners and `docker logs` do). They are only logs: nothing in
/// them is parsed.
fn spawn_reader<R: Read + Send + 'static>(
    source: R,
    log: Arc<Mutex<File>>,
) -> thread::JoinHandle<io::Result<()>> {
    thread::spawn(move || {
        let mut reader = BufReader::new(source);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 {
                return Ok(());
            }
            if !buf.ends_with(b"\n") {
                buf.push(b'\n');
            }
            log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write_all(&buf)?;
        }
    })
}

fn join_reader(handle: Option<thread::JoinHandle<io::Result<()>>>) -> io::Result<()> {
    match handle {
        Some(handle) => handle
            .join()
            .map_err(|_| io::Error::other("log reader panicked"))?,
        None => Ok(()),
    }
}

/// Why a script stopped running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Exited,
    Timeout,
    Signal,
}

/// Wait for `child`, stopping its group at `deadline` or when `shutdown` is set.
fn wait_child(
    child: &mut Child,
    deadline: Option<Instant>,
    shutdown: &AtomicBool,
) -> io::Result<(ExitStatus, Stop)> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, Stop::Exited));
        }
        let stop = if shutdown.load(Ordering::SeqCst) {
            Stop::Signal
        } else if deadline.is_some_and(|d| Instant::now() >= d) {
            Stop::Timeout
        } else {
            thread::sleep(POLL);
            continue;
        };
        return Ok((stop_group(child, KILL_GRACE)?, stop));
    }
}

/// Send SIGTERM to the process group `child` leads, wait up to `grace` (`KILL_GRACE`) for
/// every process in it to exit, then send SIGKILL (docs/reference/scripts.md, Execution;
/// docs/decisions.md, D20).
fn stop_group(child: &mut Child, grace: Duration) -> io::Result<ExitStatus> {
    let pgid = child.id() as libc::pid_t;
    // SAFETY: kill(2) only sends a signal; a negative pid addresses the child's group.
    unsafe { libc::kill(-pgid, libc::SIGTERM) };
    let deadline = Instant::now() + grace;
    let mut status = None;
    while Instant::now() < deadline {
        if status.is_none() {
            status = child.try_wait()?;
        }
        // SAFETY: signal 0 only checks whether any process in the group exists.
        if status.is_some() && unsafe { libc::kill(-pgid, 0) } != 0 {
            break;
        }
        thread::sleep(POLL);
    }
    // SAFETY: as above. Harmless if the group is already gone.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    match status {
        Some(status) => Ok(status),
        None => child.wait(),
    }
}

/// Keep only the last `max_size` bytes of the log at `path`, behind a marker line
/// (docs/reference/scripts.md, Execution, Logs).
pub(crate) fn truncate_log_if_needed(path: &Path, max_size: u64) -> io::Result<()> {
    let metadata = fs::metadata(path)?;
    if metadata.len() <= max_size {
        return Ok(());
    }

    let content = fs::read(path)?;
    let skip = content.len() - max_size as usize;
    let truncated = &content[skip..];

    let marker = format!(
        "[log truncated — showing last {} of output]\n",
        format_bytes(max_size)
    );
    let mut new_content = marker.into_bytes();
    new_content.extend_from_slice(truncated);

    fs::write(path, &new_content)
}

/// Format a byte count as human-readable.
fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{}MB", bytes / 1_048_576)
    } else if bytes >= 1024 {
        format!("{}KB", bytes / 1024)
    } else {
        format!("{bytes}B")
    }
}

#[cfg(test)]
pub(crate) mod executor_tests {
    use super::*;
    use crate::machine::load_machine_text;
    use tempfile::TempDir;

    /// Copy executable fixture `from` to `to` in a `cp` child process, which keeps its mode.
    /// A test thread that wrote the copy itself would hold a write handle that a process
    /// another thread forks at that moment inherits until it execs; running the copy then
    /// fails with ETXTBSY ("Text file busy"), a race of multithreaded test binaries only.
    pub(crate) fn install(from: &Path, to: &Path) {
        let status = std::process::Command::new("cp")
            .arg(from)
            .arg(to)
            .status()
            .unwrap();
        assert!(status.success(), "cp {} {}", from.display(), to.display());
    }

    const RUN_ID: &str = "20261001T143005Z-3fa9c1";

    /// A temp project whose `.decree/machines/m/scripts/` holds copies of `tests/fixtures/scripts/`
    /// fixtures, with one run folder, `.decree/runs/<RUN_ID>/`.
    struct Project {
        tmp: TempDir,
        shutdown: Arc<AtomicBool>,
    }

    impl Project {
        fn new(scripts: &[&str]) -> Self {
            let tmp = TempDir::new().unwrap();
            let project = Project {
                tmp,
                shutdown: Arc::new(AtomicBool::new(false)),
            };
            fs::create_dir_all(project.run_dir()).unwrap();
            let dir = project.root().join(".decree/machines/m/scripts");
            fs::create_dir_all(&dir).unwrap();
            let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scripts");
            for name in scripts {
                let file = format!("{name}.sh");
                install(&fixtures.join(&file), &dir.join(&file));
            }
            project
        }

        fn root(&self) -> PathBuf {
            self.tmp.path().to_path_buf()
        }

        fn run_dir(&self) -> PathBuf {
            self.root().join(".decree/runs").join(RUN_ID)
        }

        fn info(&self) -> RunInfo {
            RunInfo {
                project_root: self.root(),
                run_dir: self.run_dir(),
                run_id: RUN_ID.to_string(),
                machine: "m".to_string(),
                trigger: "inbox".to_string(),
                data: Vec::new(),
                parent: None,
                parent_run_dir: None,
                root_run_dir: self.run_dir(),
                run_attempt: 1,
                router: None,
                max_depth: 10,
                env: Vec::new(),
            }
        }

        fn executor(&self) -> Executor {
            Executor::open(self.info(), Arc::clone(&self.shutdown)).unwrap()
        }

        fn events(&self) -> Vec<Map<String, Value>> {
            let text = fs::read_to_string(self.run_dir().join(EVENTS_FILE)).unwrap_or_default();
            text.lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .map(|v| v.as_object().unwrap().clone())
                .collect()
        }

        fn events_of(&self, kind: &str) -> Vec<Map<String, Value>> {
            self.events()
                .into_iter()
                .filter(|e| e["type"] == kind)
                .collect()
        }

        fn log(&self, name: &str) -> String {
            fs::read_to_string(self.run_dir().join(name)).unwrap()
        }

        /// The pid the `sleep_long` and `ignore_term` fixtures record.
        fn child_pid(&self) -> Option<libc::pid_t> {
            fs::read_to_string(self.run_dir().join("child.pid"))
                .ok()?
                .trim()
                .parse()
                .ok()
        }
    }

    /// Machine `m` whose state `s` is `state` (YAML flow mapping), plus `done` and `failed`.
    fn machine(state: &str) -> LoadedMachine {
        let text = format!(
            "name: m\ndescription: Test.\ninitial: s\nstates:\n  s: {state}\n  \
             done: {{ final: true }}\n  failed: {{ final: true }}\n"
        );
        load_machine_text("m", &text).unwrap()
    }

    /// The script state `s` of `m` invokes.
    fn script_of(m: &LoadedMachine) -> &ScriptInvoke {
        let s = m.find("s").unwrap();
        m.nodes[s].invoke.as_ref().and_then(|i| i.script()).unwrap()
    }

    fn run_dir_choices(project: &Project) -> PathBuf {
        project.run_dir().join("choices.json")
    }

    fn invoke(project: &Project, state: &str) -> InvokeOutcome {
        let m = machine(state);
        let s = m.find("s").unwrap();
        project
            .executor()
            .run_invoke(&m, s, script_of(&m), 1, 1)
            .unwrap()
            .ran()
    }

    /// Whether `pid` is a live process: it exists and is not a zombie.
    fn alive(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat.rsplit_once(") ").map(|(_, rest)| rest.chars().next());
        state != Some(Some('Z'))
    }

    fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        done()
    }

    #[test]
    fn exit_zero_gives_done() {
        let p = Project::new(&["exit_zero"]);
        let out = invoke(&p, "{ invoke: exit_zero, transitions: { done: done } }");
        assert_eq!(out.event, InvokeEvent::ExitCode("done"));
        assert_eq!(out.execution.exit_code, Some(0));
        assert_eq!(p.events_of("script").len(), 1);
    }

    #[test]
    fn exit_three_gives_error_when_attempts_run_out() {
        let p = Project::new(&["exit_three"]);
        let out = invoke(
            &p,
            "{ invoke: { script: { name: exit_three, attempts: 2 } }, transitions: { done: done } }",
        );
        assert_eq!(out.event, InvokeEvent::ExitCode("error"));
        assert_eq!(out.execution.exit_code, Some(3));
        let scripts = p.events_of("script");
        assert_eq!(scripts.len(), 2);
        assert!(scripts.iter().all(|e| e["exit_code"] == 3));
        // One attempt line between the two executions, none after the last.
        let attempts = p.events_of("transition");
        assert_eq!(attempts.len(), 1);
        let a = &attempts[0];
        assert_eq!(
            (
                &a["from"],
                &a["event"],
                &a["to"],
                &a["source"],
                &a["exit_code"]
            ),
            (
                &json!("s"),
                &json!("error"),
                &json!("s"),
                &json!("attempt"),
                &json!(3)
            )
        );
        let types: Vec<_> = p.events().iter().map(|e| e["type"].clone()).collect();
        assert_eq!(
            types,
            [json!("script"), json!("transition"), json!("script")]
        );
    }

    #[test]
    fn event_file_gives_its_event() {
        let p = Project::new(&["name_pass"]);
        let out = invoke(
            &p,
            "{ invoke: name_pass, transitions: { done: done, pass: done } }",
        );
        assert_eq!(out.event, InvokeEvent::Script("pass".to_string()));
        // Read, then deleted.
        assert!(!p.run_dir().join(EVENT_FILE).exists());
    }

    #[test]
    fn event_on_stdout_is_only_a_log_line() {
        let p = Project::new(&["print_event_json"]);
        let out = invoke(
            &p,
            "{ invoke: print_event_json, transitions: { done: done, pass: done } }",
        );
        assert_eq!(out.event, InvokeEvent::ExitCode("done"));
        assert!(p
            .log(&out.execution.log)
            .ends_with("{\"event\":\"pass\"}\n"));
    }

    #[test]
    fn event_file_whitespace_is_trimmed() {
        let p = Project::new(&["name_pass_padded"]);
        let out = invoke(
            &p,
            "{ invoke: name_pass_padded, transitions: { done: done, pass: done } }",
        );
        assert_eq!(out.event, InvokeEvent::Script("pass".to_string()));
    }

    #[test]
    fn each_attempt_gets_a_fresh_empty_event_file() {
        let p = Project::new(&["name_pass_until_final"]);
        let out = invoke(
            &p,
            "{ invoke: { script: { name: name_pass_until_final, attempts: 3 } }, \
             transitions: { done: done, pass: done } }",
        );
        assert_eq!(out.event, InvokeEvent::Script("pass".to_string()));
        for n in 1..=3 {
            let log = p.log(&format!("{n:04}-s-name_pass_until_final.log"));
            assert_eq!(log, format!("attempt {n}, event file holds []\n"));
        }
        assert!(!p.run_dir().join(EVENT_FILE).exists());
    }

    #[test]
    fn event_file_then_exit_one_gives_error() {
        let p = Project::new(&["name_pass_exit_one"]);
        let out = invoke(
            &p,
            "{ invoke: name_pass_exit_one, transitions: { done: done, pass: done } }",
        );
        assert_eq!(out.event, InvokeEvent::ExitCode("error"));
        assert_eq!(out.execution.exit_code, Some(1));
        assert_eq!(out.execution.event, None);
        assert!(!p.run_dir().join(EVENT_FILE).exists());
    }

    #[test]
    fn undeclared_named_event_becomes_error() {
        let p = Project::new(&["name_undeclared"]);
        let out = invoke(
            &p,
            "{ invoke: name_undeclared, transitions: { done: done } }",
        );
        assert_eq!(out.event, InvokeEvent::Invalid("nope".to_string()));
    }

    #[test]
    fn reserved_named_event_becomes_error() {
        let p = Project::new(&["name_reserved"]);
        let out = invoke(
            &p,
            "{ invoke: name_reserved, transitions: { done: done, error.custom: failed } }",
        );
        assert_eq!(out.event, InvokeEvent::Invalid("error.custom".to_string()));
        for event in ["done", "error", "done.state.x", "error.custom"] {
            assert!(is_reserved_event(event), "{event}");
        }
        for event in ["pass", "doner", "errors", "pass.done"] {
            assert!(!is_reserved_event(event), "{event}");
        }
    }

    #[test]
    fn named_event_handled_by_an_ancestor_is_valid() {
        let p = Project::new(&["name_pass"]);
        let text = "name: m\ndescription: Test.\ninitial: w\nstates:\n  w:\n    initial: s\n    \
                    transitions: { pass: done }\n    states:\n      \
                    s: { invoke: name_pass, transitions: { done: done } }\n  \
                    done: { final: true }\n  failed: { final: true }\n";
        let m = load_machine_text("m", text).unwrap();
        let out = p
            .executor()
            .run_invoke(&m, m.find("s").unwrap(), script_of(&m), 1, 1)
            .unwrap()
            .ran();
        assert_eq!(out.event, InvokeEvent::Script("pass".to_string()));
    }

    #[test]
    fn named_done_is_done() {
        let p = Project::new(&["name_done"]);
        let out = invoke(&p, "{ invoke: name_done, transitions: { done: done } }");
        assert_eq!(out.event, InvokeEvent::ExitCode("done"));
    }

    #[test]
    fn named_unsure_is_reserved() {
        let p = Project::new(&["name_unsure"]);
        let out = invoke(
            &p,
            "{ invoke: name_unsure, transitions: { done: done, unsure: done } }",
        );
        assert_eq!(out.event, InvokeEvent::Invalid("unsure".to_string()));
    }

    #[test]
    fn attempts_rerun_the_invoke_in_place_until_it_succeeds() {
        let p = Project::new(&["fail_until_final"]);
        let out = invoke(
            &p,
            "{ invoke: { script: { name: fail_until_final, attempts: 3 } }, transitions: { done: done } }",
        );
        assert_eq!(out.event, InvokeEvent::ExitCode("done"));
        let scripts = p.events_of("script");
        let attempts: Vec<_> = scripts.iter().map(|e| e["attempt"].clone()).collect();
        assert_eq!(attempts, [json!(1), json!(2), json!(3)]);
        let logs: Vec<_> = scripts.iter().map(|e| e["log"].clone()).collect();
        assert_eq!(
            logs,
            [
                json!("0001-s-fail_until_final.log"),
                json!("0002-s-fail_until_final.log"),
                json!("0003-s-fail_until_final.log")
            ]
        );
        assert_eq!(p.events_of("transition").len(), 2);
        assert_eq!(p.log("0003-s-fail_until_final.log"), "attempt 3 of 3\n");
    }

    #[test]
    fn attempt_list_runs_each_value_in_order_until_one_succeeds() {
        let p = Project::new(&["fail_unless_claude"]);
        let out = invoke(
            &p,
            "{ invoke: { script: { name: fail_unless_claude, attempts: [local, local, claude, local] } }, \
             transitions: { done: done } }",
        );
        assert_eq!(out.event, InvokeEvent::ExitCode("done"));
        let scripts = p.events_of("script");
        let values: Vec<_> = scripts
            .iter()
            .map(|e| (e["attempt"].clone(), e["attempt_value"].clone()))
            .collect();
        assert_eq!(
            values,
            [
                (json!(1), json!("local")),
                (json!(2), json!("local")),
                (json!(3), json!("claude")),
            ]
        );
        // Each `source: "attempt"` transition names the value of the attempt it starts.
        let next: Vec<_> = p
            .events_of("transition")
            .iter()
            .map(|e| (e["source"].clone(), e["attempt_value"].clone()))
            .collect();
        assert_eq!(
            next,
            [
                (json!("attempt"), json!("local")),
                (json!("attempt"), json!("claude")),
            ]
        );
        assert_eq!(
            p.log("0001-s-fail_unless_claude.log"),
            "attempt 1 of 4: local in local local claude local\n"
        );
        assert_eq!(
            p.log("0003-s-fail_unless_claude.log"),
            "attempt 3 of 4: claude in local local claude local\n"
        );
    }

    #[test]
    fn attempt_list_that_always_fails_gives_error_after_every_value() {
        let p = Project::new(&["exit_three"]);
        let out = invoke(
            &p,
            "{ invoke: { script: { name: exit_three, attempts: [local, local, claude, local] } }, \
             transitions: { done: done } }",
        );
        assert_eq!(out.event, InvokeEvent::ExitCode("error"));
        let values: Vec<_> = p
            .events_of("script")
            .iter()
            .map(|e| e["attempt_value"].clone())
            .collect();
        assert_eq!(
            values,
            [
                json!("local"),
                json!("local"),
                json!("claude"),
                json!("local")
            ]
        );
        assert_eq!(p.events_of("transition").len(), 3);
    }

    #[test]
    fn named_event_on_the_first_attempt_ends_the_list() {
        let p = Project::new(&["name_pass"]);
        let out = invoke(
            &p,
            "{ invoke: { script: { name: name_pass, attempts: [local, claude] } }, \
             transitions: { done: done, pass: done } }",
        );
        assert_eq!(out.event, InvokeEvent::Script("pass".to_string()));
        let scripts = p.events_of("script");
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0]["attempt_value"], json!("local"));
        assert!(p.events_of("transition").is_empty());
    }

    #[test]
    fn attempt_count_leaves_the_values_unset() {
        let p = Project::new(&["fail_unless_claude"]);
        let out = invoke(
            &p,
            "{ invoke: { script: { name: fail_unless_claude, attempts: 3 } }, transitions: { done: done } }",
        );
        assert_eq!(out.event, InvokeEvent::ExitCode("error"));
        for n in 1..=3 {
            assert_eq!(
                p.log(&format!("{n:04}-s-fail_unless_claude.log")),
                format!("attempt {n} of 3: unset in unset\n")
            );
        }
        let scripts = p.events_of("script");
        assert!(scripts.iter().all(|e| !e.contains_key("attempt_value")));
        let transitions = p.events_of("transition");
        assert!(transitions.iter().all(|e| !e.contains_key("attempt_value")));
    }

    #[test]
    fn hook_scripts_get_the_values_but_no_value_of_their_own() {
        let p = Project::new(&["print_env"]);
        let out = p
            .executor()
            .run_script(&ScriptRun {
                attempt_count: 2,
                attempt_values: Some(&["local".to_string(), "claude".to_string()]),
                ..ScriptRun::new("print_env", "s", Phase::OnEntry)
            })
            .unwrap();
        let log = p.log(&out.log);
        assert!(
            log.lines()
                .any(|l| l == "DECREE_ATTEMPT_VALUES=local claude"),
            "{log}"
        );
        assert!(!log.contains("DECREE_ATTEMPT_VALUE="), "{log}");
        assert!(!p.events_of("script")[0].contains_key("attempt_value"));
    }

    #[test]
    fn attempts_default_to_one() {
        let p = Project::new(&["exit_three"]);
        invoke(&p, "{ invoke: exit_three, transitions: { done: done } }");
        assert_eq!(p.events_of("script").len(), 1);
    }

    #[test]
    fn stderr_lines_are_logged_unmarked() {
        let p = Project::new(&["stderr"]);
        let out = p
            .executor()
            .run_script(&ScriptRun::new("stderr", "s", Phase::OnEntry))
            .unwrap();
        let log = p.log(&out.log);
        assert!(log.contains("to stdout\n"), "{log}");
        assert!(log.contains("to stderr\n"), "{log}");
        assert!(!log.contains("[stderr]"), "{log}");
    }

    #[test]
    fn every_environment_variable_is_set() {
        let p = Project::new(&["print_env"]);
        let mut info = p.info();
        let m = load_machine_text(
            "m",
            "name: m\ndescription: T.\ndata:\n  max_rounds: { type: int, default: 2 }\n  \
             strict: { type: bool, default: false }\n  label: { type: string, default: x }\n\
             initial: s\nstates:\n  s: { transitions: { done: done } }\n  done: { final: true }\n",
        )
        .unwrap();
        let params: serde_norway::Mapping =
            serde_norway::from_str("label: release\nmax_rounds: 5").unwrap();
        info.data = data_env(&m.data, &params);
        info.parent = Some("20261001T120000Z-0b12aa".to_string());
        let parent_dir = p.root().join(".decree/runs/20261001T120000Z-0b12aa");
        info.parent_run_dir = Some(parent_dir.clone());
        info.root_run_dir = parent_dir.clone();
        info.run_attempt = 2;
        let (request, reply) = (
            p.run_dir().join("request.json"),
            p.run_dir().join("reply.json"),
        );
        info.router = Some(RouterFiles {
            request: request.clone(),
            reply: reply.clone(),
        });
        let mut exec = Executor::open(info, Arc::clone(&p.shutdown)).unwrap();
        let received = p.run_dir().join("received/reply.md");
        exec.received = Some(received.clone());
        let events = ["retry".to_string(), "approve".to_string()];
        let choices = run_dir_choices(&p);
        let out = exec
            .run_script(&ScriptRun {
                visits: 2,
                attempt: 1,
                attempt_count: 1,
                events: &events,
                wait_id: "w-id",
                question: "Tests still fail. What next?",
                choices: &choices,
                ..ScriptRun::new("print_env", "review", Phase::Invoke)
            })
            .unwrap();
        let log = p.log(&out.log);
        let vars: BTreeMap<&str, &str> = log
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        let root = p.root();
        let run_dir = p.run_dir();
        let expected = [
            (
                "DECREE",
                std::env::current_exe()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string(),
            ),
            ("DECREE_PROJECT_ROOT", root.to_str().unwrap().to_string()),
            (
                "DECREE_MESSAGE",
                run_dir.join("message.md").to_str().unwrap().to_string(),
            ),
            ("DECREE_MESSAGE_ID", RUN_ID.to_string()),
            ("DECREE_MACHINE", "m".to_string()),
            ("DECREE_STATE", "review".to_string()),
            ("DECREE_PHASE", "invoke".to_string()),
            ("DECREE_VISITS", "2".to_string()),
            ("DECREE_RUN_ATTEMPT", "2".to_string()),
            ("DECREE_MAX_DEPTH", "10".to_string()),
            ("DECREE_RUN_DIR", run_dir.to_str().unwrap().to_string()),
            (
                "DECREE_STATE_DIR",
                root.join(".decree/machines/m/state")
                    .to_str()
                    .unwrap()
                    .to_string(),
            ),
            ("DECREE_ATTEMPT", "1".to_string()),
            ("DECREE_MAX_ATTEMPTS", "1".to_string()),
            ("DECREE_FINAL_ATTEMPT", "true".to_string()),
            ("DECREE_TRIGGER", "inbox".to_string()),
            ("DECREE_EVENTS", "approve retry".to_string()),
            ("DECREE_EVENT_FILE", String::new()),
            ("DECREE_PARENT", "20261001T120000Z-0b12aa".to_string()),
            (
                "DECREE_PARENT_RUN_DIR",
                parent_dir.to_str().unwrap().to_string(),
            ),
            (
                "DECREE_ROOT_RUN_DIR",
                parent_dir.to_str().unwrap().to_string(),
            ),
            ("DECREE_REQUEST", request.to_str().unwrap().to_string()),
            ("DECREE_REPLY", reply.to_str().unwrap().to_string()),
            ("DECREE_WAIT_ID", "w-id".to_string()),
            (
                "DECREE_QUESTION",
                "Tests still fail. What next?".to_string(),
            ),
            ("DECREE_CHOICES", choices.to_str().unwrap().to_string()),
            ("DECREE_RECEIVED", received.to_str().unwrap().to_string()),
            ("DECREE_DATA_MAX_ROUNDS", "5".to_string()),
            ("DECREE_DATA_STRICT", "false".to_string()),
            ("DECREE_DATA_LABEL", "release".to_string()),
        ];
        for (name, value) in &expected {
            assert_eq!(vars.get(name), Some(&value.as_str()), "{name}\n{log}");
        }
        // decree defines no `DECREE_LIB`: a machine's files sit beside its scripts (D77).
        assert!(!vars.contains_key("DECREE_LIB"), "{log}");
        assert!(
            root.join(".decree/machines/m/state").is_dir(),
            "state folder created"
        );
    }

    /// The run's `.env` variables reach every script; `DECREE_*` stays decree's.
    #[test]
    fn the_runs_env_variables_reach_every_script() {
        let p = Project::new(&["print_vars"]);
        let m = machine("{ invoke: print_vars, transitions: { done: done } }");
        let mut exec = Executor::open(
            RunInfo {
                env: vec![
                    ("METHOD".to_string(), "file".to_string()),
                    ("OTHER".to_string(), "kept".to_string()),
                ],
                ..p.info()
            },
            Arc::clone(&p.shutdown),
        )
        .unwrap();
        let out = exec
            .run_invoke(&m, m.find("s").unwrap(), script_of(&m), 1, 1)
            .unwrap()
            .ran();
        assert_eq!(p.log(&out.execution.log), "METHOD=file OTHER=kept STEPS=\n");
        let out = exec
            .run_script(&ScriptRun::new("print_vars", "s", Phase::OnEntry))
            .unwrap();
        assert_eq!(p.log(&out.log), "METHOD=file OTHER=kept STEPS=\n");
    }

    #[test]
    fn invoke_sees_the_events_its_state_accepts() {
        let p = Project::new(&["print_env"]);
        let m = machine("{ invoke: print_env, transitions: { pass: done, fail: s, done: done } }");
        let out = p
            .executor()
            .run_invoke(&m, m.find("s").unwrap(), script_of(&m), 1, 1)
            .unwrap()
            .ran();
        let log = p.log(&out.execution.log);
        assert!(log.lines().any(|l| l == "DECREE_EVENTS=fail pass"), "{log}");
    }

    #[test]
    fn root_and_invoke_variables_have_their_defaults() {
        let p = Project::new(&["print_env"]);
        let m = machine(
            "{ invoke: { script: { name: print_env, attempts: 2 } }, transitions: { done: done } }",
        );
        let mut exec = p.executor();
        let out = exec
            .run_invoke(&m, m.find("s").unwrap(), script_of(&m), 4, 1)
            .unwrap()
            .ran();
        let log = p.log(&out.execution.log);
        for line in [
            "DECREE_PHASE=invoke",
            "DECREE_VISITS=4",
            "DECREE_ATTEMPT=1",
            "DECREE_MAX_ATTEMPTS=2",
            "DECREE_FINAL_ATTEMPT=false",
            "DECREE_EVENTS=",
            "DECREE_PARENT=",
            "DECREE_PARENT_RUN_DIR=",
            "DECREE_REQUEST=",
            "DECREE_REPLY=",
            "DECREE_WAIT_ID=",
            "DECREE_QUESTION=",
            "DECREE_CHOICES=",
            "DECREE_RECEIVED=",
        ] {
            assert!(log.lines().any(|l| l == line), "{line}\n{log}");
        }
        let event_file = p.run_dir().join(EVENT_FILE);
        let line = format!("DECREE_EVENT_FILE={}", event_file.display());
        assert!(log.lines().any(|l| l == line), "{line}\n{log}");
        // A top-level run is its own root.
        let line = format!("DECREE_ROOT_RUN_DIR={}", p.run_dir().display());
        assert!(log.lines().any(|l| l == line), "{line}\n{log}");
        let out = exec
            .run_script(&ScriptRun::new("print_env", ROOT_STATE, Phase::OnExit))
            .unwrap();
        assert_eq!(out.log, "0002-_root-print_env.log");
        let log = p.log(&out.log);
        assert!(log.lines().any(|l| l == "DECREE_STATE=_root"), "{log}");
        assert!(log.lines().any(|l| l == "DECREE_VISITS=0"), "{log}");
        assert!(log.lines().any(|l| l == "DECREE_EVENT_FILE="), "{log}");
    }

    /// `onentry` and `onexit` scripts produce no events, so they get no event file.
    #[test]
    fn entry_and_exit_scripts_see_an_empty_event_file() {
        let p = Project::new(&["print_env"]);
        let mut exec = p.executor();
        for phase in [Phase::OnEntry, Phase::OnExit] {
            let out = exec
                .run_script(&ScriptRun::new("print_env", "s", phase))
                .unwrap();
            let log = p.log(&out.log);
            assert!(log.lines().any(|l| l == "DECREE_EVENT_FILE="), "{log}");
        }
        assert!(!p.run_dir().join(EVENT_FILE).exists());
    }

    #[test]
    fn script_event_has_every_reference_field() {
        let p = Project::new(&["sleep_one"]);
        let out = invoke(&p, "{ invoke: sleep_one, transitions: { done: done } }");
        assert_eq!(out.event, InvokeEvent::ExitCode("done"));
        let events = p.events();
        assert_eq!(events.len(), 1);
        let e = &events[0];
        for field in [
            "v",
            "seq",
            "ts",
            "type",
            "run_id",
            "machine",
            "trigger",
            "state",
            "phase",
            "script",
            "path",
            "attempt",
            "started_at",
            "duration_ms",
            "exit_code",
            "log",
        ] {
            assert!(e.contains_key(field), "missing {field}: {e:?}");
        }
        assert_eq!(e["v"], 1);
        assert_eq!(e["seq"], 1);
        assert_eq!(e["type"], "script");
        assert_eq!(e["run_id"], RUN_ID);
        assert_eq!(e["machine"], "m");
        assert_eq!(e["trigger"], "inbox");
        assert_eq!(e["state"], "s");
        assert_eq!(e["phase"], "invoke");
        assert_eq!(e["script"], "sleep_one");
        assert_eq!(e["path"], ".decree/machines/m/scripts/sleep_one.sh");
        assert_eq!(e["attempt"], 1);
        assert_eq!(e["exit_code"], 0);
        assert_eq!(e["log"], "0001-s-sleep_one.log");
        // `timed_out` appears only when true.
        assert!(!e.contains_key("timed_out"));
        for field in ["ts", "started_at"] {
            let ts = e[field].as_str().unwrap();
            assert!(
                chrono::DateTime::parse_from_rfc3339(ts).is_ok() && ts.ends_with('Z'),
                "{field}: {ts}"
            );
            // Milliseconds: `.mmm` before the `Z`.
            assert_eq!(ts.len(), "2026-10-01T14:30:05.123Z".len(), "{ts}");
        }
        let ms = e["duration_ms"].as_u64().unwrap();
        assert!((1000..=2000).contains(&ms), "duration_ms {ms}");
    }

    #[test]
    fn missing_script_is_a_resolution_error() {
        let p = Project::new(&[]);
        let err = p
            .executor()
            .run_script(&ScriptRun::new("absent", "s", Phase::OnEntry))
            .unwrap_err();
        assert!(matches!(
            err,
            RuntimeError::Script(ScriptError::Missing { .. })
        ));
        assert!(p.events().is_empty());
    }

    #[test]
    fn timeout_kills_the_invoke_with_error_and_timed_out() {
        let p = Project::new(&["sleep_long"]);
        let start = Instant::now();
        let out = invoke(
            &p,
            "{ invoke: { script: { name: sleep_long, timeout: 1s } }, transitions: { done: done } }",
        );
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(12), "took {elapsed:?}");
        assert_eq!(out.event, InvokeEvent::ExitCode("error"));
        assert!(out.execution.timed_out);
        let scripts = p.events_of("script");
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0]["timed_out"], true);
        // Killed by SIGTERM, so no exit code.
        assert_eq!(scripts[0]["exit_code"], Value::Null);
        let child = p.child_pid().unwrap();
        assert!(wait_until(Duration::from_secs(2), || !alive(child)));
    }

    #[test]
    fn stop_escalates_to_sigkill_after_the_grace_period() {
        let p = Project::new(&["ignore_term"]);
        let script = p.root().join(".decree/machines/m/scripts/ignore_term.sh");
        let mut child = Command::new(&script)
            .env("DECREE_RUN_DIR", p.run_dir())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid_file = p.run_dir().join("child.pid");
        assert!(wait_until(Duration::from_secs(10), || pid_file.exists()));
        let grace = Duration::from_millis(300);
        let start = Instant::now();
        let status = stop_group(&mut child, grace).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed >= grace, "took {elapsed:?}");
        assert!(elapsed < grace + Duration::from_secs(3), "took {elapsed:?}");
        assert!(status.code().is_none(), "{status:?}");
        let sleeper = p.child_pid().unwrap();
        assert!(wait_until(Duration::from_secs(2), || !alive(sleeper)));
    }

    #[test]
    fn the_grace_period_is_ten_seconds() {
        assert_eq!(KILL_GRACE, Duration::from_secs(10));
    }

    /// The only test that signals the test process. `register_signals` replaces SIGTERM's
    /// default action for the whole process, so the signal sets this test's flag only.
    #[test]
    fn sigterm_stops_the_child_and_writes_no_script_event() {
        let p = Project::new(&["sleep_long"]);
        register_signals(&p.shutdown).unwrap();
        let pid_file = p.run_dir().join("child.pid");
        let signaller = thread::spawn(move || {
            assert!(wait_until(Duration::from_secs(10), || pid_file.exists()));
            // SAFETY: sends SIGTERM to this process, whose handler only sets a flag.
            unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
            Instant::now()
        });
        let m = machine("{ invoke: sleep_long, transitions: { done: done } }");
        let err = p
            .executor()
            .run_invoke(&m, m.find("s").unwrap(), script_of(&m), 1, 1)
            .unwrap_err();
        let signalled = signaller.join().unwrap();
        assert!(
            matches!(&err, RuntimeError::Interrupted { script } if script == "sleep_long"),
            "{err:?}"
        );
        let child = p.child_pid().unwrap();
        assert!(wait_until(Duration::from_secs(10), || !alive(child)));
        assert!(signalled.elapsed() < Duration::from_secs(10));
        assert!(p.events_of("script").is_empty(), "{:?}", p.events());
        assert!(p.events().is_empty());
        assert!(!p.run_dir().join(RUNNING_FILE).exists());
        // The log is kept, so the interrupted output can be read.
        assert!(p.run_dir().join("0001-s-sleep_long.log").exists());
    }

    /// `.running` names the script while it runs, and is gone once its `script` event is
    /// written (docs/reference/scripts.md, Execution).
    #[test]
    fn running_file_exists_while_the_script_runs() {
        let p = Project::new(&["copy_running"]);
        let out = p
            .executor()
            .run_script(&ScriptRun::new("copy_running", "s", Phase::Invoke))
            .unwrap();
        assert!(out.succeeded());
        let copy = fs::read(p.run_dir().join("running.copy")).unwrap();
        let running: Running = serde_json::from_slice(&copy).unwrap();
        let pid: u32 = fs::read_to_string(p.run_dir().join("self.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let script = &p.events_of("script")[0];
        assert_eq!(
            running,
            Running {
                pid,
                state: "s".into(),
                phase: "invoke".into(),
                script: "copy_running".into(),
                started_at: script["started_at"].as_str().unwrap().into(),
                log: "0001-s-copy_running.log".into(),
            }
        );
        assert!(!p.run_dir().join(RUNNING_FILE).exists());
        assert!(!p.run_dir().join("..running.tmp").exists());
        assert_eq!(Running::read(&p.run_dir()).unwrap(), None);
    }

    #[test]
    fn set_shutdown_flag_runs_nothing() {
        let p = Project::new(&["exit_zero"]);
        p.shutdown.store(true, Ordering::SeqCst);
        let err = p
            .executor()
            .run_script(&ScriptRun::new("exit_zero", "s", Phase::OnEntry))
            .unwrap_err();
        assert!(matches!(err, RuntimeError::Interrupted { .. }));
        assert!(p.events().is_empty());
    }

    #[test]
    fn log_is_truncated_at_max_log_size() {
        assert_eq!(MAX_LOG_SIZE, 2_097_152);
        let p = Project::new(&["print_lines"]);
        let out = p
            .executor()
            .run_script(&ScriptRun::new("print_lines", "s", Phase::Invoke))
            .unwrap();
        let path = p.run_dir().join(&out.log);
        // Under the cap, the log is untouched.
        assert!(p.log(&out.log).starts_with("line 1\n"));
        truncate_log_if_needed(&path, 100).unwrap();
        let log = p.log(&out.log);
        assert!(log.starts_with("[log truncated"), "{log}");
        assert!(log.ends_with("line 60\n\n\n"), "{log}");
    }

    #[test]
    fn numbering_continues_after_existing_logs_and_events() {
        let p = Project::new(&["exit_zero"]);
        p.executor()
            .run_script(&ScriptRun::new("exit_zero", "s", Phase::OnEntry))
            .unwrap();
        // An interrupted execution leaves a log without an event.
        fs::write(p.run_dir().join("0007-s-exit_zero.log"), "").unwrap();
        let out = p
            .executor()
            .run_script(&ScriptRun::new("exit_zero", "t", Phase::OnExit))
            .unwrap();
        assert_eq!(out.log, "0008-t-exit_zero.log");
        let seqs: Vec<_> = p.events().iter().map(|e| e["seq"].clone()).collect();
        assert_eq!(seqs, [json!(1), json!(2)]);
    }

    #[test]
    fn data_env_formats_values() {
        let m = load_machine_text(
            "m",
            "name: m\ndescription: T.\ndata:\n  n: { type: int, default: 2 }\n  \
             b: { type: bool, default: true }\n  s: { type: string, default: hi }\n\
             initial: x\nstates:\n  x: { final: true }\n",
        )
        .unwrap();
        let none = serde_norway::Mapping::new();
        assert_eq!(
            data_env(&m.data, &none),
            [
                ("DECREE_DATA_B".to_string(), "true".to_string()),
                ("DECREE_DATA_N".to_string(), "2".to_string()),
                ("DECREE_DATA_S".to_string(), "hi".to_string()),
            ]
        );
        let params: serde_norway::Mapping = serde_norway::from_str("n: -7\nb: false").unwrap();
        let env = data_env(&m.data, &params);
        assert_eq!(env[0].1, "false");
        assert_eq!(env[1].1, "-7");
    }

    #[test]
    fn data_env_gives_a_number_in_its_shortest_form() {
        let m = load_machine_text(
            "m",
            "name: m\ndescription: T.\ndata:\n  x: { type: number, default: 1.0 }\n\
             initial: x\nstates:\n  x: { final: true }\n",
        )
        .unwrap();
        for (yaml, want) in [
            ("{}", "1"),
            ("x: 0.5", "0.5"),
            ("x: 2", "2"),
            ("x: 1.5e-7", "0.00000015"),
        ] {
            let params: serde_norway::Mapping = serde_norway::from_str(yaml).unwrap();
            assert_eq!(
                data_env(&m.data, &params),
                [("DECREE_DATA_X".to_string(), want.to_string())],
                "{yaml}"
            );
        }
    }

    #[test]
    fn format_bytes_units() {
        assert_eq!(format_bytes(500), "500B");
        assert_eq!(format_bytes(2048), "2KB");
        assert_eq!(format_bytes(2_097_152), "2MB");
    }

    #[test]
    fn truncate_log_under_limit() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("test.log");
        fs::write(&log, "small log").unwrap();
        truncate_log_if_needed(&log, 1000).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), "small log");
    }

    #[test]
    fn truncate_log_over_limit() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("test.log");
        fs::write(&log, "x".repeat(200)).unwrap();
        truncate_log_if_needed(&log, 100).unwrap();
        let result = fs::read_to_string(&log).unwrap();
        assert!(result.starts_with("[log truncated"));
        assert!(result.contains("100B"));
        assert!(result.ends_with(&"x".repeat(100)));
    }
}
