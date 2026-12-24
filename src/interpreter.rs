//! The step loop (docs/reference/runs.md): moves one run through one machine with SCXML's exit
//! and entry order, runs each state's invoke, and appends every step to the run's
//! `events.jsonl`. State, status and visits are derived from that log (docs/reference/messages.md, Source
//! of truth).
//!
//! Interpreted here: the whole SCXML subset (docs/reference/machines.md). Transitions on compound states, with
//! events bubbling from the atomic state outward; `type: internal`; final states at any
//! level, a nested one raising `done.state.<parent>`; `reply`, which runs its
//! `notify` script, appends `waiting` and stops until a `received` event continues the run;
//! and child runs (docs/reference/runs.md, Sub-machines): a `machine` invoke, and the router machine of
//! a `model` invoke. Replies and timeouts are delivered by `reply`.
//!
//! Each run is stepped under its run lock (docs/reference/messages.md, Run lock). `recover` is what
//! `process` and `daemon` do first: it marks runs a crash left behind `interrupted` and
//! lists the `pending` runs to continue. Only `decree retry` makes an interrupted run
//! `pending` again; `continue_run` then re-runs its `onentry` scripts (docs/reference/runs.md, step 1).

pub(crate) mod child;
pub(crate) mod decide;
pub(crate) mod recover;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::cond::{self, CondError};
use crate::events::{
    claim_event, current_state, is_transition, is_type, read_events, run_attempt, text, timestamp,
    visits, waiting_attempt, Event, EVENTS_FILE,
};
use crate::layout::MESSAGE_FILE;
use crate::layout::{DECREE_DIR, RUNS_DIR};
use crate::machine::{
    event_matches, Attempts, DataType, Invoke, LoadedMachine, ScriptInvoke, FAILED,
};
use crate::message::{Message, MessageError, RunLock, LOCK_FILE};
use crate::runtime::{
    self, data_env, Executor, InvokeEvent, Phase, RouterFiles, RunInfo, RuntimeError, ScriptRun,
    ROOT_STATE,
};
use decide::{REPLY_FILE, REQUEST_FILE};
use recover::{mirror_state, repair_mirror};

#[derive(Debug, thiserror::Error)]
pub enum InterpreterError {
    #[error(transparent)]
    Runtime(#[from] RuntimeError),

    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },

    /// `message.md` could not be read or written back with the mirrored `state`.
    #[error(transparent)]
    MessageFile(#[from] MessageError),

    /// `message.md` parses but cannot start or continue a run.
    #[error("{}: {message}", path.display())]
    Message { path: PathBuf, message: String },

    /// The machine breaks a rule `decree check` enforces.
    #[error("machine `{machine}`: {message}")]
    Invalid { machine: String, message: String },

    /// `resume` was called on a run that is not `pending`.
    #[error("cannot continue the run: {0}")]
    NotReceived(String),

    /// Another live process holds the run's lock: the run is `active` (docs/reference/messages.md, Run lock).
    #[error("run `{0}` is active: another process holds its lock")]
    Active(String),

    /// A `check` could not be evaluated.
    #[error("machine `{machine}`: {at}: check: {source}")]
    Check {
        machine: String,
        at: String,
        source: CondError,
    },
}

pub(crate) fn io_err(path: &Path) -> impl FnOnce(io::Error) -> InterpreterError + '_ {
    move |source| InterpreterError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// What the interpreter needs from the claimed message.
#[derive(Debug, Clone, Default)]
pub struct RunInput {
    /// Frontmatter `params`, already validated against the machine's `data`.
    pub params: serde_norway::Mapping,
    /// The message body, for a model's request and for child runs.
    pub message_body: String,
    /// Original inbox filename, recorded on the claim event; `None` for a child run.
    pub file: Option<String>,
    /// Frontmatter `depth`: 0 unless the message was emitted or is a child run.
    pub depth: u32,
}

impl RunInput {
    /// The input of the run of `message`, claimed from `file`.
    pub fn new(message: &Message, file: Option<String>) -> Self {
        RunInput {
            params: message.params(),
            message_body: message.body.clone(),
            file,
            depth: message.depth(),
        }
    }
}

/// Everything stepping a run needs beyond the run itself: the project's machines, and the
/// settings each run's executor and its child runs use (docs/reference/runs.md, Sub-machines).
/// Each worker thread steps its run in its own clone.
#[derive(Clone)]
pub struct Context {
    /// The directory containing `.decree/`.
    pub project_root: PathBuf,
    /// Every machine, by name: the children a run may start.
    pub machines: Arc<BTreeMap<String, LoadedMachine>>,
    /// Set on SIGINT or SIGTERM; stops the running script (docs/reference/messages.md, Stopping).
    pub shutdown: Arc<AtomicBool>,
    /// The variables scripts get from the `.env` files (docs/reference/scripts.md,
    /// Environment).
    pub env: crate::dotenv::ProjectEnv,
    /// Each machine's `concurrency` slots: a run executes holding one of its machine's.
    pub slots: crate::slots::Slots,
}

/// How a call to the step loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The run entered this root-level final state, root `onexit` ran, and `run_finished`
    /// was appended.
    Finished(String),
    /// SIGINT or SIGTERM stopped a script in this state; an `interrupted` event was
    /// appended (docs/reference/messages.md, Stopping).
    Interrupted(String),
    /// The run entered this `reply` state, its `notify` script ran, and a `waiting`
    /// event was appended. A reply must name `wait_id` (docs/reference/messages.md, Replies).
    Waiting { state: String, wait_id: String },
    /// An attempt of this state's script failed, and its `backoff` puts the next off until
    /// `at`: a `waiting` event was appended. The run continues by itself then.
    Backoff { state: String, at: DateTime<Utc> },
    /// The run waits in this `machine` or `model` state for child run `child`, which
    /// stopped with `outcome` before finishing: it waits for a reply itself, or was
    /// interrupted. The run continues when the child finishes (docs/reference/runs.md, Sub-machines).
    Child {
        state: String,
        child: String,
        outcome: Box<Outcome>,
    },
}

/// What a state's invoke led to (steps 2 and 3).
enum Invoked {
    Event(Decision),
    /// The run pauses: for a reply, a child run, or a script's next attempt.
    Wait(Outcome),
}

/// What happens after a state is entered (step 8).
enum Next {
    Stop(Outcome),
    /// Step again from the entered state, with an event already chosen (an `onentry`
    /// failure, or `done.state.<id>`) or not.
    Step(Option<Decision>),
}

/// The event chosen for the current state (step 3), and where it came from.
#[derive(Debug, Clone)]
struct Decision {
    event: String,
    source: &'static str,
    exit_code: Option<i32>,
    invalid_event: Option<String>,
    /// Why a `machine` invoke started no child: the `transition` event's `error`.
    error: Option<String>,
}

impl Decision {
    fn new(event: &str, source: &'static str, exit_code: Option<i32>) -> Self {
        Decision {
            event: event.to_string(),
            source,
            exit_code,
            invalid_event: None,
            error: None,
        }
    }

    /// `error` from a failed `onentry` script: there was no invoke, so no exit code.
    fn entry_error() -> Self {
        Decision::new("error", "exit_code", None)
    }
}

/// Steps one run. Scripts run through `executor`, which owns the run's event log.
pub struct Interpreter<'a> {
    ctx: &'a Context,
    machine: &'a LoadedMachine,
    executor: Executor,
    data: BTreeMap<String, cond::Value>,
    message_body: String,
    file: Option<String>,
    depth: u32,
    /// The atomic state the run is in, for the `interrupted` event.
    current: usize,
    /// `seq` of the last `transition` event, which names the wait id of a waiting state.
    entered_seq: u64,
}

impl<'a> Interpreter<'a> {
    pub fn new(
        ctx: &'a Context,
        machine: &'a LoadedMachine,
        executor: Executor,
        input: RunInput,
    ) -> Result<Self, InterpreterError> {
        Ok(Interpreter {
            ctx,
            machine,
            data: data_values(machine, &input.params)?,
            executor,
            message_body: input.message_body,
            file: input.file,
            depth: input.depth,
            current: 0,
            entered_seq: 0,
        })
    }

    /// Start a new run (step 1) and step it until it finishes, waits or is interrupted.
    /// The run lock is held throughout.
    pub fn start(&mut self) -> Result<Outcome, InterpreterError> {
        self.start_holding(None)
    }

    /// `start`, with the run lock already taken by the caller (the dispatcher takes it at the
    /// claim, so the run is `active` before its worker starts), or taken here when `None`.
    pub fn start_holding(&mut self, lock: Option<RunLock>) -> Result<Outcome, InterpreterError> {
        let _lock = match lock {
            Some(lock) => lock,
            None => self.lock()?,
        };
        let result = self.claim_and_run();
        let outcome = self.interrupt_on_signal(result)?;
        self.record_attention()?;
        Ok(outcome)
    }

    /// Continue a `pending` run (step 1), under its run lock. After `decree retry` (the
    /// last event is a `transition` with `source: "retry"`), root `onentry` and the
    /// `onentry` of every ancestor of the state and of the state itself run again, then
    /// its invoke. Otherwise the last event is `received`, or `waiting` for a child run
    /// that has finished: take the event's transition at step 4, with `source: "reply"`
    /// after a `decision` event for a reply, `source: "timeout"`, or `source: "machine"` for
    /// a child's final state; a finished router run is validated as docs/reference/runs.md, Choose:
    /// model says. Nothing is re-run then, because the run only paused.
    fn resume(&mut self) -> Result<Outcome, InterpreterError> {
        let _lock = self.lock()?;
        crate::attention::remove(&self.ctx.project_root, &self.executor.info().run_id)?;
        let result = self.continue_pending();
        let outcome = self.interrupt_on_signal(result)?;
        self.record_attention()?;
        Ok(outcome)
    }

    /// Write or delete the run's attention file for the status it stopped in, while the
    /// lock is still held (docs/reference/cli.md, Attention).
    fn record_attention(&self) -> Result<(), InterpreterError> {
        crate::attention::record(self.ctx, &self.executor.info().run_id)
    }

    /// Take the run lock, which is deleted when the returned guard drops: when the run
    /// finishes, waits, is interrupted by a signal, or stepping fails.
    fn lock(&self) -> Result<RunLock, InterpreterError> {
        let info = self.executor.info();
        RunLock::acquire(&info.run_dir)
            .map_err(io_err(&info.run_dir.join(LOCK_FILE)))?
            .ok_or_else(|| InterpreterError::Active(info.run_id.clone()))
    }

    /// Turns a script stopped by SIGINT or SIGTERM into an `interrupted` event.
    fn interrupt_on_signal(
        &mut self,
        result: Result<Outcome, InterpreterError>,
    ) -> Result<Outcome, InterpreterError> {
        match result {
            Err(InterpreterError::Runtime(RuntimeError::Interrupted { script })) => {
                let state = self.machine.nodes[self.current].id.clone();
                self.append(
                    "interrupted",
                    json!({ "state": state, "cause": "signal", "script": script }),
                )?;
                Ok(Outcome::Interrupted(state))
            }
            other => other,
        }
    }

    fn claim_and_run(&mut self) -> Result<Outcome, InterpreterError> {
        let m = self.machine;
        let s = m.start().ok_or_else(|| {
            let initial = m.root().initial.as_deref().unwrap_or_default();
            self.invalid(format!("initial `{initial}` is not a root state"))
        })?;
        let fields = claimed(&m.nodes[s].id, self.file.as_deref());
        self.entered_seq = self.append("transition", fields)?;
        self.current = s;
        self.mirror(s)?;
        self.enter_from_root(s)
    }

    /// Step 1's entry: run root `onentry`, then the `onentry` of each state from the root
    /// down to atomic state `s`, outermost first, then step from `s`.
    fn enter_from_root(&mut self, s: usize) -> Result<Outcome, InterpreterError> {
        let mut entering = vec![0];
        entering.extend(path_below(self.machine, 0, s));
        let entry_failed = self.run_entry(&entering)?;
        match self.after_entry(s, entry_failed)? {
            Next::Stop(outcome) => Ok(outcome),
            Next::Step(pending) => self.step_from(s, pending),
        }
    }

    fn continue_pending(&mut self) -> Result<Outcome, InterpreterError> {
        let m = self.machine;
        let events = self.read_events()?;
        let not_received = |message: &str| InterpreterError::NotReceived(message.to_string());
        let last = events
            .last()
            .ok_or_else(|| not_received("it has no events"))?;
        let last_type = text(last, "type");
        let child = text(last, "child").map(String::from);
        let s = current_state(&events)
            .and_then(|id| m.find(id))
            .ok_or_else(|| not_received("its current state is not in the machine"))?;
        let invoke = m.nodes[s].invoke.as_ref();
        self.entered_seq = events
            .iter()
            .rev()
            .find(|e| is_transition(e))
            .and_then(|e| e.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.current = s;
        repair_mirror(&self.executor.info().run_dir, &events)?;

        // After `decree retry`: enter the state again, from the root.
        if last_type == Some("transition") && text(last, "source") == Some("retry") {
            return self.enter_from_root(s);
        }

        // A `backoff` has passed: run the script's next attempt.
        if let Some((attempt, _)) = waiting_attempt(&events) {
            let Some(Invoke::Script(script)) = invoke else {
                return Err(not_received("its current state does not run a script"));
            };
            // The wait is over: without this, a crash in the attempt would leave the log
            // saying it still waits, and the attempt would run again.
            self.append(
                "received",
                json!({ "event": "attempt", "attempt": attempt }),
            )?;
            return match self.run_script_invoke(s, script, attempt)? {
                Invoked::Event(decision) => self.step_from(s, Some(decision)),
                Invoked::Wait(outcome) => Ok(outcome),
            };
        }

        // Waiting for a child run that has finished: take its result now.
        if last_type == Some("waiting") {
            let child = child.ok_or_else(|| not_received("its last event is not `received`"))?;
            let finished = self.ctx.final_state(&child)?.ok_or_else(|| {
                InterpreterError::NotReceived(format!("child run `{child}` has not finished"))
            })?;
            let decision = match invoke {
                Some(Invoke::Machine(mi)) => {
                    self.machine_finished(&child, &finished, mi.message.is_some())?
                }
                Some(Invoke::Model(c)) => {
                    let duration_ms = self.child_duration(&child)?;
                    self.model_finished(s, c, &child, &finished, duration_ms)?
                }
                _ => return Err(not_received("its current state does not start child runs")),
            };
            return self.step_from(s, Some(decision));
        }
        if last_type != Some("received") {
            return Err(not_received("its last event is not `received`"));
        }
        let event = text(last, "event")
            .ok_or_else(|| not_received("the `received` event has no `event`"))?
            .to_string();
        if child.is_some() {
            if !matches!(invoke, Some(Invoke::Machine(_))) {
                return Err(not_received("its current state is not a `machine` state"));
            }
            return self.step_from(s, Some(Decision::new(&event, "machine", None)));
        }
        if !matches!(invoke, Some(Invoke::Reply(_))) {
            return Err(not_received("its current state is not a `reply` state"));
        }
        let decision = self.reply_received(s, &events, &event)?;
        self.step_from(s, Some(decision))
    }

    /// Steps 2–8, from state `s`. `pending` is an event already chosen for `s` (an
    /// `onentry` failure, `done.state.<id>` or a received event), which skips the invoke.
    fn step_from(
        &mut self,
        mut s: usize,
        mut pending: Option<Decision>,
    ) -> Result<Outcome, InterpreterError> {
        let m = self.machine;
        loop {
            // 2–3. Invoke, pick the event.
            let mut decision = match pending.take() {
                Some(d) => d,
                None => match self.invoke(s)? {
                    Invoked::Event(d) => d,
                    Invoked::Wait(outcome) => return Ok(outcome),
                },
            };
            // 4. Find the target.
            let (source, target, internal) = self.select(s, &mut decision)?;
            let domain = m.transition_domain(source, target, internal);
            let t = m.enter(target).ok_or_else(|| {
                self.invalid(format!("`{}` has no valid initial", m.nodes[target].id))
            })?;
            // 5. Exit.
            let exit_failures = self.run_exit(s, domain)?;
            // 6. Record.
            let mut fields = json!({
                "from": m.nodes[s].id,
                "event": decision.event,
                "to": m.nodes[t].id,
                "source": decision.source,
                "exit_code": decision.exit_code,
            });
            if let Some(invalid) = &decision.invalid_event {
                fields["invalid_event"] = json!(invalid);
            }
            if let Some(error) = &decision.error {
                fields["error"] = json!(error);
            }
            if !exit_failures.is_empty() {
                fields["exit_failures"] = json!(exit_failures);
            }
            self.entered_seq = self.append("transition", fields)?;
            self.current = t;
            self.mirror(t)?;
            // 7. Enter.
            let entry_failed = self.run_entry(&path_below(m, domain, t))?;
            // 8. Finish or loop.
            match self.after_entry(t, entry_failed)? {
                Next::Stop(outcome) => return Ok(outcome),
                Next::Step(next) => pending = next,
            }
            s = t;
        }
    }

    /// Step 8, once `t` and the states above it have been entered. `entry_failed` is true
    /// if an `onentry` script of any of them (the root included) exited non-zero.
    fn after_entry(&mut self, t: usize, entry_failed: bool) -> Result<Next, InterpreterError> {
        let m = self.machine;
        let node = &m.nodes[t];
        // A root-level final state ends the run.
        if m.is_root_final(t) {
            return self.finish(t, entry_failed).map(Next::Stop);
        }
        // An `onentry` failure is `error`, selected from the atomic state entered like any
        // other event (SCXML `error.execution`), before `done.state.<id>` or the invoke.
        if entry_failed {
            return Ok(Next::Step(Some(Decision::entry_error())));
        }
        // A nested final state raises `done.state.<parent>`, handled before anything else.
        if let Some(p) = node.parent.filter(|_| node.is_final) {
            let event = format!("done.state.{}", m.nodes[p].id);
            return Ok(Next::Step(Some(Decision::new(&event, "internal", None))));
        }
        Ok(Next::Step(None))
    }

    /// Steps 2 and 3 for atomic state `s`: run its function (docs/reference/machines.md, Invoke) and take
    /// its event. A state with no invoke produces `done`.
    fn invoke(&mut self, s: usize) -> Result<Invoked, InterpreterError> {
        let m = self.machine;
        let node = &m.nodes[s];
        match &node.invoke {
            None => Ok(Invoked::Event(Decision::new("done", "exit_code", None))),
            Some(Invoke::Script(script)) => self.run_script_invoke(s, script, 1),
            Some(Invoke::Check(check)) => self.check(s, check).map(Invoked::Event),
            Some(Invoke::Model(c)) => self.ask_model(s, c),
            Some(Invoke::Reply(c)) => self.notify(s, c),
            Some(Invoke::Machine(invoke)) => self.invoke_machine(s, invoke),
        }
    }

    /// Run state `s`'s script from attempt `attempt`: its event, or, when its `backoff` puts
    /// the next attempt off, the wait for it.
    fn run_script_invoke(
        &mut self,
        s: usize,
        script: &ScriptInvoke,
        attempt: u32,
    ) -> Result<Invoked, InterpreterError> {
        let m = self.machine;
        let visits = self.visits_of(s)?;
        let out = match self.executor.run_invoke(m, s, script, visits, attempt)? {
            runtime::Invoked::Ran(out) => out,
            runtime::Invoked::Later { attempt, at } => {
                let state = m.nodes[s].id.clone();
                self.append(
                    "waiting",
                    json!({ "state": state, "attempt": attempt, "retry_at": timestamp(at) }),
                )?;
                return Ok(Invoked::Wait(Outcome::Backoff { state, at }));
            }
        };
        let exit_code = out.execution.exit_code;
        Ok(Invoked::Event(match out.event {
            InvokeEvent::ExitCode(e) => Decision::new(e, "exit_code", exit_code),
            InvokeEvent::Script(e) => Decision::new(&e, "script", exit_code),
            InvokeEvent::Invalid(e) => Decision {
                invalid_event: Some(e),
                ..Decision::new("error", "script", exit_code)
            },
        }))
    }

    /// Step 4: the state declaring the transition for the event, its target, and whether
    /// it is `type: internal`. The state's own transitions come first, then each
    /// ancestor's. An `error` that matches nothing targets `failed`; any other event that
    /// matches nothing becomes `error`.
    fn select(
        &self,
        s: usize,
        decision: &mut Decision,
    ) -> Result<(usize, usize, bool), InterpreterError> {
        let m = self.machine;
        for n in m.chain(s) {
            let edge = m.nodes[n]
                .transitions
                .iter()
                .find(|e| event_matches(&e.event, &decision.event));
            if let Some(edge) = edge {
                let target = m.find(&edge.target).ok_or_else(|| {
                    self.invalid(format!(
                        "{}: target `{}` does not exist",
                        m.state_path(n),
                        edge.target
                    ))
                })?;
                return Ok((n, target, edge.internal));
            }
        }
        if decision.event != "error" {
            decision.event = "error".to_string();
            return self.select(s, decision);
        }
        let failed = m
            .failed_state()
            .ok_or_else(|| self.invalid(format!("no root-level final state `{FAILED}`")))?;
        Ok((s, failed, false))
    }

    /// Step 8 for root-level final state `t`, after its `onentry` scripts ran. If one of
    /// them failed (and `t` is not `failed`), the run moves to `failed` first.
    fn finish(&mut self, t: usize, entry_failed: bool) -> Result<Outcome, InterpreterError> {
        let m = self.machine;
        let mut last = t;
        if entry_failed && m.nodes[t].id != FAILED {
            let failed = m
                .failed_state()
                .ok_or_else(|| self.invalid(format!("no root-level final state `{FAILED}`")))?;
            self.append(
                "transition",
                json!({
                    "from": m.nodes[t].id,
                    "event": "error",
                    "to": FAILED,
                    "source": "exit_code",
                    "exit_code": null,
                }),
            )?;
            self.current = failed;
            self.mirror(failed)?;
            // A failing `onentry` script on `failed` itself is only logged.
            self.run_entry(&[failed])?;
            last = failed;
        }
        self.run_exit_scripts(0)?;
        let duration_ms = self
            .claimed_at()?
            .map_or(0, |at| (Utc::now() - at).num_milliseconds().max(0) as u64);
        self.append(
            "run_finished",
            json!({ "state": m.nodes[last].id, "duration_ms": duration_ms }),
        )?;
        crate::open::release(
            &self.ctx.project_root.join(DECREE_DIR),
            &self.executor.info().run_id,
        )?;
        Ok(Outcome::Finished(m.nodes[last].id.clone()))
    }

    /// Run the `onentry` scripts of `states`, outermost first (index 0 is the root). A
    /// script that exits non-zero skips the rest of its own state's scripts only, as SCXML
    /// stops the failing `<onentry>` block; the other states still run theirs. Returns
    /// whether any script failed.
    fn run_entry(&mut self, states: &[usize]) -> Result<bool, InterpreterError> {
        let m = self.machine;
        let mut failed = false;
        for &n in states {
            let (name, visits) = self.script_state(n)?;
            let attempt_count = m.attempt_count(n);
            let attempt_values = m.attempts(n).and_then(Attempts::values);
            let events = m.accepted_events(n);
            for script in &m.nodes[n].onentry {
                let execution = self.executor.run_script(&ScriptRun {
                    visits,
                    attempt_count,
                    attempt_values,
                    events: &events,
                    ..ScriptRun::new(script, name, Phase::OnEntry)
                })?;
                if !execution.succeeded() {
                    failed = true;
                    break;
                }
            }
        }
        Ok(failed)
    }

    /// Step 5: the `onexit` scripts of `s` and its ancestors, innermost first, stopping
    /// below `domain`. Returns the names of those that exited non-zero.
    fn run_exit(&mut self, s: usize, domain: usize) -> Result<Vec<String>, InterpreterError> {
        let m = self.machine;
        let mut failures = Vec::new();
        for n in m.chain(s).take_while(|&n| n != domain) {
            failures.extend(self.run_exit_scripts(n)?);
        }
        Ok(failures)
    }

    /// The `onexit` scripts of state `n` (0 is the root). Every one runs; returns the
    /// names of those that exited non-zero.
    fn run_exit_scripts(&mut self, n: usize) -> Result<Vec<String>, InterpreterError> {
        let m = self.machine;
        let (name, visits) = self.script_state(n)?;
        let attempt_count = m.attempt_count(n);
        let attempt_values = m.attempts(n).and_then(Attempts::values);
        let events = m.accepted_events(n);
        let mut failures = Vec::new();
        for script in &m.nodes[n].onexit {
            let execution = self.executor.run_script(&ScriptRun {
                visits,
                attempt_count,
                attempt_values,
                events: &events,
                ..ScriptRun::new(script, name, Phase::OnExit)
            })?;
            if !execution.succeeded() {
                failures.push(script.clone());
            }
        }
        Ok(failures)
    }

    /// `DECREE_STATE` and `DECREE_VISITS` for scripts of state `n`.
    fn script_state(&self, n: usize) -> Result<(&'a str, u32), InterpreterError> {
        if n == 0 {
            return Ok((ROOT_STATE, 0));
        }
        Ok((self.machine.nodes[n].id.as_str(), self.visits_of(n)?))
    }

    fn visits_of(&self, n: usize) -> Result<u32, InterpreterError> {
        let events = self.read_events()?;
        Ok(visits(&events)
            .get(&self.machine.nodes[n].id)
            .copied()
            .unwrap_or(0))
    }

    fn read_events(&self) -> Result<Vec<Event>, InterpreterError> {
        let run_dir = &self.executor.info().run_dir;
        read_events(run_dir).map_err(io_err(&run_dir.join(EVENTS_FILE)))
    }

    /// When the claim event was written.
    fn claimed_at(&self) -> Result<Option<DateTime<Utc>>, InterpreterError> {
        Ok(claim_event(&self.read_events()?)
            .and_then(|e| text(e, "ts"))
            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
            .map(|ts| ts.with_timezone(&Utc)))
    }

    /// Append an event and return its `seq`.
    fn append(&mut self, kind: &str, fields: Value) -> Result<u64, InterpreterError> {
        let path = self.executor.info().run_dir.join(EVENTS_FILE);
        self.executor
            .events()
            .append(kind, fields)
            .map_err(io_err(&path))
    }

    /// Mirror `state` into the run's `message.md`.
    fn mirror(&self, state: usize) -> Result<(), InterpreterError> {
        let path = self.executor.info().run_dir.join(MESSAGE_FILE);
        mirror_state(&path, &self.machine.nodes[state].id)
    }

    fn invalid(&self, message: String) -> InterpreterError {
        InterpreterError::Invalid {
            machine: self.machine.id.clone(),
            message,
        }
    }
}

impl Context {
    /// `.decree/runs/`.
    pub fn runs_dir(&self) -> PathBuf {
        self.project_root.join(DECREE_DIR).join(RUNS_DIR)
    }

    /// The executor for run `run_id` of machine `m`, whose folder exists. A run whose
    /// folder holds `request.json` is a router run: its scripts get `DECREE_REQUEST` and
    /// `DECREE_REPLY`.
    pub fn executor(
        &self,
        m: &LoadedMachine,
        run_id: &str,
        trigger: &str,
        params: &serde_norway::Mapping,
        parent: Option<&str>,
    ) -> Result<Executor, InterpreterError> {
        let run_dir = self.runs_dir().join(run_id);
        let router = run_dir.join(REQUEST_FILE).is_file().then(|| RouterFiles {
            request: run_dir.join(REQUEST_FILE),
            reply: run_dir.join(REPLY_FILE),
        });
        let events_file = run_dir.join(EVENTS_FILE);
        let run_attempt = if events_file.is_file() {
            run_attempt(&read_events(&run_dir).map_err(io_err(&events_file))?)
        } else {
            1
        };
        let info = RunInfo {
            project_root: self.project_root.clone(),
            run_attempt,
            run_dir,
            run_id: run_id.to_string(),
            machine: m.id.clone(),
            trigger: trigger.to_string(),
            data: data_env(&m.data, params),
            parent_run_dir: parent.map(|p| self.runs_dir().join(p)),
            root_run_dir: self
                .runs_dir()
                .join(self.root_run(run_id, trigger, parent)?),
            parent: parent.map(String::from),
            router,
            max_depth: self.env.max_depth,
            env: self.env.for_machine(&m.id),
        };
        Ok(Executor::open(info, Arc::clone(&self.shutdown))?)
    }
}

impl Context {
    /// The root run of run `run_id`, whose `trigger` and `parent` are given (`root_run`).
    fn root_run(
        &self,
        run_id: &str,
        trigger: &str,
        parent: Option<&str>,
    ) -> Result<String, InterpreterError> {
        root_run(&self.runs_dir(), run_id, trigger, parent, |id| {
            self.events(id)
        })
    }
}

/// The root run of run `run_id` in `runs_dir`, whose `trigger` and `parent` are given: the run
/// whose folder is its `DECREE_ROOT_RUN_DIR` (docs/reference/scripts.md, Environment). Each
/// run's `parent` is followed while the run is a child run helping its parent's work,
/// `trigger: invoke` from a `machine` or `model` invoke. It stops at a run that started
/// work of its own: one queued as a message (`emit`, `cron`, `inbox`), and the child of a
/// `machine: { message }` invoke, whose parent's `waiting` event names the file it ran.
/// A parent whose folder is gone (pruned) ends the chain. `events` reads a run's log.
pub(crate) fn root_run(
    runs_dir: &Path,
    run_id: &str,
    trigger: &str,
    parent: Option<&str>,
    events: impl Fn(&str) -> Result<Vec<Event>, InterpreterError>,
) -> Result<String, InterpreterError> {
    let mut root = run_id.to_string();
    let mut trigger = trigger.to_string();
    let mut next = parent.map(String::from);
    // A run met twice is a loop. No depth bounds the walk: a run recorded under a higher
    // `max_depth` than today's still finds its root.
    let mut seen = std::collections::HashSet::from([root.clone()]);
    while let Some(id) = next {
        if trigger != "invoke" || ran_as_message(runs_dir, &id, &root, &events)? {
            break;
        }
        if !seen.insert(id.clone()) {
            return Err(InterpreterError::Message {
                path: runs_dir.join(run_id).join(MESSAGE_FILE),
                message: format!("its chain of `parent` runs loops at {id}"),
            });
        }
        let path = runs_dir.join(&id).join(MESSAGE_FILE);
        (trigger, next) = if path.is_file() {
            let message = Message::read(&path)?;
            (
                message.text("trigger").unwrap_or("inbox").to_string(),
                message.text("parent").map(String::from),
            )
        } else {
            (String::new(), None)
        };
        root = id;
    }
    Ok(root)
}

/// Whether run `parent` started child run `child` from a message file (`machine: {
/// message }`): its `waiting` event for the child names the file.
fn ran_as_message(
    runs_dir: &Path,
    parent: &str,
    child: &str,
    events: impl Fn(&str) -> Result<Vec<Event>, InterpreterError>,
) -> Result<bool, InterpreterError> {
    if !runs_dir.join(parent).join(EVENTS_FILE).is_file() {
        return Ok(false);
    }
    Ok(events(parent)?.iter().any(|e| {
        is_type(e, "waiting") && text(e, "child") == Some(child) && text(e, "message").is_some()
    }))
}

/// The run's `data`: each `params` value, else the default (docs/reference/machines.md, Keys).
fn data_values(
    m: &LoadedMachine,
    params: &serde_norway::Mapping,
) -> Result<BTreeMap<String, cond::Value>, InterpreterError> {
    let mut data = BTreeMap::new();
    for (name, spec) in &m.data {
        let value = params.get(name.as_str()).unwrap_or(&spec.default);
        let value = match (value, value.as_i64(), value.as_f64()) {
            (serde_norway::Value::String(s), _, _) => cond::Value::Str(s.clone()),
            (serde_norway::Value::Bool(b), _, _) => cond::Value::Bool(*b),
            (_, _, Some(x)) if spec.kind == DataType::Number => cond::Value::Number(x),
            (_, Some(n), _) => cond::Value::Int(n),
            _ => {
                return Err(InterpreterError::Invalid {
                    machine: m.id.clone(),
                    message: format!("data `{name}` is not a string, int, number or bool"),
                })
            }
        };
        data.insert(name.clone(), value);
    }
    Ok(data)
}

/// The states from just below `domain` down to `t`, outermost first: the states a
/// transition with that domain enters.
fn path_below(m: &LoadedMachine, domain: usize, t: usize) -> Vec<usize> {
    let mut path: Vec<usize> = m.chain(t).take_while(|&n| n != domain).collect();
    path.reverse();
    path
}

/// The fields of a run's first event, its claim into `state`: `file` is the inbox file it
/// came from; a child run was never one, so it has none.
pub(crate) fn claimed(state: &str, file: Option<&str>) -> serde_json::Value {
    let mut fields = json!({
        "from": null,
        "event": "claimed",
        "to": state,
        "source": "claim",
        "exit_code": null,
    });
    if let Some(file) = file {
        fields["file"] = json!(file);
    }
    fields
}

/// Write `.<name>.tmp` in the same directory, then rename it over `path`.
fn write_replace(path: &Path, bytes: &[u8]) -> Result<(), InterpreterError> {
    crate::message::write_replace(path, bytes)
        .map_err(|(path, source)| InterpreterError::Io { path, source })
}

#[cfg(test)]
mod tests;
