//! The pipeline `decree daemon` runs (docs/reference/cli.md): validate the machines, mark runs
//! a crash left behind `interrupted` and continue `pending` runs, then repeat until nothing is
//! left: deliver replies and timeouts, and claim the next `inbox/` message and run it through
//! its machine. Never continues an `interrupted` run. A run that ends in `failed` is reported
//! and the pass goes on. `daemon --once` ends by printing every waiting run, then every run
//! that failed, and exits 1 if there was one.
//!
//! A queued message with `to:` is a reply: it is delivered to its waiting run instead,
//! or, failing a check, becomes a failed `invalid_message` run (docs/reference/messages.md,
//! Replies).
//!
//! Before each run it reports plugins that are not installed as their files say, installing
//! nothing (docs/reference/plugins.md), and reads the machines and `.env` files again
//! (`Pipeline::refresh`), so an edit applies to the next run without a restart.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use crate::attention;
use crate::commands::check::{self, md_files, Project};
use crate::commands::report::{self, Reporter, RunNotes};
use crate::error::DecreeError;
use crate::events::{is_type, strings, text, EventLog};
use crate::filter::{self, MachineFilter, Select};
use crate::interpreter::child::{self, continue_holding};
use crate::interpreter::recover::{self, RunStatus};
use crate::interpreter::{Context, Interpreter, InterpreterError, Outcome, RunInput};
use crate::layout::MESSAGE_FILE;
use crate::layout::{ATTENTION_DIR, DECREE_DIR, INBOX_DIR};
use crate::machine::{LoadedMachine, FAILED};
use crate::message::{self, Claim, Message, RunLock, ARRIVED_AS};
use crate::open;
use crate::reply::{self, Delivery};
use crate::runtime::{self};
use crate::slots::SlotGuard;

/// Run `decree daemon --once [--quiet]
/// [--machine <m> | --exclude-machine <m>]`: a daemon start, which fires the `@reboot` cron
/// files, then works until only a person or a program can move a run on. Unless `quiet`,
/// each run's output is printed as it goes (`commands::report`).
pub fn run(project_root: &Path, quiet: bool, select: &Select) -> Result<(), DecreeError> {
    crate::filesystem::start_notice(project_root);
    let mut plugin_notes = BTreeSet::new();
    plugin_notices(project_root, &mut plugin_notes, "");
    let project = Project::load(project_root)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    runtime::register_signals(&shutdown)?;
    let observer_ctx = context(project_root, &project, Arc::clone(&shutdown));
    let mut pipeline = Pipeline::new(project_root, project, shutdown, "", select)?;
    pipeline.plugin_notes = plugin_notes;
    // Held until this daemon ends; refused if another runs any of its machines.
    let _registered = crate::daemons::register(project_root, pipeline.filter())?;
    // Listen while it works, so a client can queue and wake; only a reason not to is shown.
    let listening = crate::socket::listen(project_root, pipeline.project(), pipeline.waker());
    if listening.server.is_none() {
        report::notice(format!("decree daemon: {}", listening.line));
    }
    let _listening = listening;
    let result = reporting(&mut pipeline, &observer_ctx, quiet, |pipeline| {
        pipeline.recover()?;
        crate::commands::daemon::fire_cron_jobs(
            project_root,
            pipeline.filter(),
            pipeline.machines(),
            "cron fired at daemon start",
            |cf| matches!(cf.when, crate::cron::When::DaemonStart),
        );
        pipeline.drain_with_timers()
    });
    pipeline.print_waiting()?;
    let failed = pipeline.take_failed();
    let errored = pipeline.take_errored();
    print_failed(&failed);
    print_attention(project_root)?;
    result.map_err(Stop::into_error)?;
    let held = pipeline.held_note().map(|_| {
        DecreeError::Other(format!(
            "runs wait while a file in {DECREE_DIR}/{ATTENTION_DIR}/ holds them (above)"
        ))
    });
    match (failed.len(), errored.len()) {
        (0, 0) => held.map_or(Ok(()), Err),
        (n, 0) => Err(DecreeError::Other(format!(
            "{n} run(s) ended in `{FAILED}`"
        ))),
        (0, e) => Err(DecreeError::Other(format!(
            "{e} run(s) stopped with an error"
        ))),
        (n, e) => Err(DecreeError::Other(format!(
            "{n} run(s) ended in `{FAILED}`, and {e} stopped with an error"
        ))),
    }
}

/// Run `body` with a thread printing each run as it goes (to `.decree/process.log` only, if
/// `quiet`); returns once the thread has printed everything.
pub(crate) fn reporting<R>(
    pipeline: &mut Pipeline,
    observer_ctx: &Context,
    quiet: bool,
    body: impl FnOnce(&mut Pipeline) -> R,
) -> R {
    std::thread::scope(|s| {
        let (reporter, rx) = Reporter::new();
        pipeline.report = Some(reporter);
        let observer = s.spawn(move || report::observe(observer_ctx, rx, quiet));
        let result = body(pipeline);
        // Dropping the reporter closes the channel: the thread prints the rest and ends.
        pipeline.report = None;
        let _ = observer.join();
        result
    })
}

/// Why a pass of the pipeline stopped short.
#[derive(Debug)]
pub(crate) enum Stop {
    /// SIGINT or SIGTERM: the current run is `interrupted`.
    Interrupted,
    /// A file in `.decree/attention/` holds the queue: nothing runs until it is gone. Holds
    /// what to print.
    Held(String),
    /// Anything else: an I/O error, or a run that cannot be stepped.
    Error(DecreeError),
}

impl Stop {
    pub(crate) fn into_error(self) -> DecreeError {
        match self {
            Stop::Held(message) => DecreeError::Other(message),
            Stop::Interrupted => DecreeError::Interrupted,
            Stop::Error(e) => e,
        }
    }
}

impl<E: Into<DecreeError>> From<E> for Stop {
    fn from(e: E) -> Self {
        Stop::Error(e.into())
    }
}

/// The steps `daemon` and `daemon --once` share (docs/reference/cli.md): one pipeline. Each
/// step runs to the end of one run before it returns.
pub(crate) struct Pipeline {
    ctx: Context,
    project: Arc<Project>,
    /// Inbox files another process claimed first, or is claiming now.
    lost: HashSet<String>,
    /// The machines this process runs (`--machine`, `--exclude-machine`).
    filter: MachineFilter,
    /// The one message, and the run it becomes, this process works on (`hold_to`).
    only: Option<String>,
    /// Put before each failed run's report: `daemon --once` prints none, `daemon` its name.
    prefix: &'static str,
    /// Runs that ended in `failed` since the last `take_failed`.
    failed: Vec<String>,
    /// Runs whose worker stopped with an error (an I/O error, a bug) since the last
    /// `take_failed`: not `failed` runs, but each in whatever state it stopped.
    errored: Vec<String>,
    /// Told when each run starts and stops, unless `--quiet`.
    pub(crate) report: Option<Reporter>,
    /// The last machine or `.env` problem `refresh` printed, so each is printed once.
    machine_error: Option<String>,
    env_error: Option<String>,
    /// The plugin problems last printed (`plugin_notices`), so each is printed once.
    pub(crate) plugin_notes: BTreeSet<String>,
    /// The open runs that cannot be read, each reported once, until it can be.
    unreadable: HashSet<String>,
    /// The runs executing in a worker thread now, each holding a slot of its machine.
    in_flight: HashSet<String>,
    /// The slot keys whose runs a file in `.decree/attention/` holds, as of the last pass.
    held: HashSet<String>,
    /// What the last pass printed about those files, so it is printed once, until it changes.
    held_note: Option<String>,
    /// The runs whose `hold` the next pass checks for a deleted attention file: those whose
    /// file was there at the last pass. `None` until the first pass, which checks every run.
    held_runs: Option<BTreeSet<String>>,
    workers: Vec<std::thread::JoinHandle<()>>,
    /// One channel for both "a run stopped" and "wake" (`Waker`): what the daemon's sleep
    /// and `--once`'s waits wait on.
    signal_tx: Sender<Signal>,
    signal_rx: Receiver<Signal>,
    /// A `wake` arrived since a wait last returned on one.
    woken: bool,
}

/// What the pipeline's waits wake for.
enum Signal {
    /// A run stopped.
    Done(Done),
    /// Something may have arrived: a socket request queued it, or a `wake` notification
    /// said so (docs/reference/socket.md).
    Wake,
}

/// Wakes the pipeline's wait from another thread: the socket's, when a request queued
/// something or a `wake` notification arrived.
#[derive(Clone)]
pub(crate) struct Waker(Sender<Signal>);

impl Waker {
    /// Wake the pipeline. Nothing happens if it has ended.
    pub(crate) fn wake(&self) {
        let _ = self.0.send(Signal::Wake);
    }
}

/// Print, once each, every plugin `decree install` would install, remove or archive, and
/// every plugin file that fails its schema, which would stop one: `daemon`
/// installs nothing (docs/reference/plugins.md, Installing). `printed` holds the
/// lines already printed, and keeps those still there.
pub(crate) fn plugin_notices(project_root: &Path, printed: &mut BTreeSet<String>, prefix: &str) {
    let now: BTreeSet<String> = match crate::plugin::status(&project_root.join(DECREE_DIR)) {
        Ok(synced) => synced.notices().into_iter().collect(),
        Err(e) => BTreeSet::from([format!("cannot read plugins: {e}")]),
    };
    for note in now.difference(printed) {
        report::notice(format!("{prefix}{note}"));
    }
    *printed = now;
}

impl Pipeline {
    /// Validate every machine, and set up the context runs are stepped in, and the machines `select` runs. Nothing runs if
    /// anything is invalid.
    pub(crate) fn new(
        project_root: &Path,
        project: Project,
        shutdown: Arc<AtomicBool>,
        prefix: &'static str,
        select: &Select,
    ) -> Result<Self, DecreeError> {
        if !project.problems.is_empty() {
            for problem in &project.problems {
                eprintln!("{problem}");
            }
            return Err(DecreeError::Other(format!(
                "{} machine error(s); nothing was processed. Run `decree check`.",
                project.problems.len()
            )));
        }
        let mut ctx = context(project_root, &project, shutdown);
        ctx.env = check::load_env(&project)?;
        let filter = select.filter(&ctx.env.decree, |m| project.machine_ids.contains(m))?;
        let (signal_tx, signal_rx) = mpsc::channel();
        Ok(Pipeline {
            ctx,
            project: Arc::new(project),
            lost: HashSet::new(),
            filter,
            only: None,
            prefix,
            failed: Vec::new(),
            errored: Vec::new(),
            report: None,
            machine_error: None,
            env_error: None,
            plugin_notes: BTreeSet::new(),
            unreadable: HashSet::new(),
            in_flight: HashSet::new(),
            held: HashSet::new(),
            held_note: None,
            held_runs: None,
            workers: Vec::new(),
            signal_tx,
            signal_rx,
            woken: false,
        })
    }

    /// What wakes this pipeline's waits from another thread.
    pub(crate) fn waker(&self) -> Waker {
        Waker(self.signal_tx.clone())
    }

    /// The project as last loaded.
    pub(crate) fn project(&self) -> Arc<Project> {
        Arc::clone(&self.project)
    }

    /// The machines this process runs.
    pub(crate) fn filter(&self) -> &MachineFilter {
        &self.filter
    }

    /// The machines as last loaded (`refresh`).
    pub(crate) fn machines(&self) -> &BTreeMap<String, LoadedMachine> {
        &self.ctx.machines
    }

    /// Work on message `id` alone, with its run, its child runs and the replies to them
    /// (`decree run`): everything else is left for a daemon.
    pub(crate) fn hold_to(&mut self, id: &str) {
        self.only = Some(id.to_string());
    }

    /// Whether this process runs run `id`: its root run's machine is one it runs, and its root
    /// run the one it is held to, if it is.
    fn owns(&self, id: &str) -> bool {
        match &self.only {
            None => owns(&self.ctx, &self.filter, id),
            Some(only) => self.is_only(only, id),
        }
    }

    fn is_only(&self, only: &str, id: &str) -> bool {
        filter::root(&self.ctx.runs_dir(), id).is_some_and(|(root, _)| root == only)
    }

    /// Whether `inbox/<file>` is this process's to take.
    fn takes(&self, inbox: &Path, file: &str) -> bool {
        let runs_dir = self.ctx.runs_dir();
        match &self.only {
            None if self.filter.is_all() => true,
            None => self
                .filter
                .runs(inbox_machine(&runs_dir, inbox, file).as_deref()),
            Some(only) if file.strip_suffix(".md") == Some(only) => true,
            Some(only) => Message::read(&inbox.join(file))
                .ok()
                .and_then(|m| reply::target_run(&runs_dir, m.text("to")?))
                .is_some_and(|run| self.is_only(only, &run)),
        }
    }

    /// Print every run of this process's that waits for a reply, with the commands that answer
    /// it.
    pub(crate) fn print_waiting(&self) -> Result<(), DecreeError> {
        print_waiting(&self.ctx, |id| self.owns(id))
    }

    /// Whether this process may step run `id` now: it runs it, and no file in
    /// `.decree/attention/` holds its machine's slot key.
    fn may_step(&self, id: &str) -> bool {
        self.owns(id)
            && run_machine(&self.ctx, id)
                .is_none_or(|m| !self.held.contains(&child::slot_of(&self.ctx, &m).0))
    }

    /// Whether a run of machine `name` may start now: no file holds its slot key.
    fn held_machine(&self, name: &str) -> bool {
        self.held.contains(&child::slot_of(&self.ctx, name).0)
    }

    /// Read what `.decree/attention/` holds: the slot keys whose runs wait, and a notice, once
    /// until it changes, of the files that hold them.
    fn read_holds(&mut self) -> Result<(), Stop> {
        self.held_runs = Some(attention::release_dropped_holds(
            &self.ctx,
            self.held_runs.as_ref(),
        )?);
        let holds = attention::holds(&self.ctx)?;
        self.held = holds.keys.keys().cloned().collect();
        let note = holds.keys_message(&self.ctx);
        if note != self.held_note {
            if let Some(note) = &note {
                report::notice(format!("{}{note}", self.prefix));
            }
            self.held_note = note;
        }
        Ok(())
    }

    /// What files hold the runs of some machines now, for `daemon --once` to end with.
    pub(crate) fn held_note(&self) -> Option<String> {
        self.held_note.clone()
    }

    /// Read the machines and the `.env` files again, so edits apply to the next run without
    /// a restart. A machine with errors keeps every machine as last loaded, and a malformed
    /// `.env` file the variables last read; each problem is printed once, until it changes.
    /// A run already going keeps its machine until it stops.
    pub(crate) fn refresh(&mut self) {
        plugin_notices(&self.ctx.project_root, &mut self.plugin_notes, self.prefix);
        match self.reload_machines() {
            Ok(changed) => {
                self.machine_error = None;
                if !changed.is_empty() {
                    // A machine's `queue` may have changed: watchers hear its credits now.
                    crate::socket::look(&self.project.decree_dir);
                    report::notice(format!(
                        "{}reloaded machines: {}",
                        self.prefix,
                        changed.join(", ")
                    ));
                }
            }
            Err(message) => {
                if self.machine_error.as_ref() != Some(&message) {
                    report::notice(format!(
                        "{message}\n{}runs keep the machines last loaded until this is fixed. \
                         Run `decree check`.",
                        self.prefix
                    ));
                    self.machine_error = Some(message);
                }
            }
        }
        match check::load_env(&self.project) {
            Ok(env) => {
                self.ctx.env = env;
                self.env_error = None;
            }
            Err(e) => {
                let message = e.to_string();
                if self.env_error.as_ref() != Some(&message) {
                    report::notice(format!(
                        "{}{message}; keeping the variables last read",
                        self.prefix
                    ));
                    self.env_error = Some(message);
                }
            }
        }
    }

    /// Load the machines again and use them if they changed and have no errors. Returns the
    /// machines added, changed or removed, or the errors.
    fn reload_machines(&mut self) -> Result<Vec<String>, String> {
        // Unchanged files need no new check, unless the last one failed: it may have been a
        // script that is now there.
        if self.machine_error.is_none() && self.project.sources == self.read_sources()? {
            return Ok(Vec::new());
        }
        let project = Project::load(&self.ctx.project_root).map_err(|e| e.to_string())?;
        if !project.problems.is_empty() {
            let mut lines: Vec<String> = project.problems.iter().map(ToString::to_string).collect();
            lines.push(format!("{} machine error(s)", project.problems.len()));
            return Err(lines.join("\n"));
        }
        let (old, new) = (&self.project.sources, &project.sources);
        let changed: BTreeSet<&String> = old
            .keys()
            .chain(new.keys())
            .filter(|id| old.get(*id) != new.get(*id))
            .collect();
        let changed: Vec<String> = changed.into_iter().cloned().collect();
        if !changed.is_empty() {
            self.ctx.machines = Arc::clone(&project.machines);
            self.project = Arc::new(project);
        }
        Ok(changed)
    }

    /// Every machine file's text, by machine id.
    fn read_sources(&self) -> Result<BTreeMap<String, String>, String> {
        check::read_sources(&self.ctx.project_root.join(DECREE_DIR)).map_err(|e| e.to_string())
    }

    fn shutdown(&self) -> bool {
        self.ctx.shutdown.load(Ordering::Relaxed)
    }

    /// Stop for a signal, or for a file in `.decree/attention/` that holds every run, before
    /// a run starts or continues. A file that holds the runs of one machine or group is
    /// `read_holds`'s, and holds only those.
    fn may_run(&self) -> Result<(), Stop> {
        if self.shutdown() {
            return Err(Stop::Interrupted);
        }
        match attention::holds(&self.ctx)?.all_message(&self.ctx) {
            Some(message) => Err(Stop::Held(message)),
            None => Ok(()),
        }
    }

    /// Report run `id`, which ended in `failed`, with the command that continues it.
    /// Inbox messages are independent, so the pass goes on (docs/reference/messages.md, Lifecycle).
    fn fail(&mut self, id: &str, file: Option<&str>) {
        let file = file.map(|f| format!(" ({f})")).unwrap_or_default();
        report::notice(format!(
            "{}run {id}{file} ended in `{FAILED}`; see .decree/runs/{id}/, \
             then continue it with `decree retry {id}`",
            self.prefix
        ));
        self.failed.push(id.to_string());
    }

    /// The runs that ended in `failed` since the last call, in the order they failed.
    pub(crate) fn take_failed(&mut self) -> Vec<String> {
        std::mem::take(&mut self.failed)
    }

    /// The runs whose worker stopped with an error since the last call.
    pub(crate) fn take_errored(&mut self) -> Vec<String> {
        std::mem::take(&mut self.errored)
    }

    /// At start: mark runs a crash left behind `interrupted` (never continued). The `pending` runs it leaves are dispatched by the next pass
    /// (docs/reference/messages.md, Run status).
    pub(crate) fn recover(&mut self) -> Result<(), Stop> {
        let recovery = recover::recover(&self.ctx, |id| self.owns(id))?;
        for (id, state) in &recovery.crashed {
            eprintln!(
                "run {id} was interrupted in `{state}` (crash); \
                 continue it with `decree retry {id}`"
            );
        }
        for (id, why) in recovery.unreadable {
            self.note_unreadable(id, &why);
        }
        Ok(())
    }

    /// Print, once until it can be read again, that run `id` cannot be, for `why`. Returns
    /// whether it was new.
    fn note_unreadable(&mut self, id: String, why: &str) -> bool {
        if self.unreadable.contains(&id) {
            return false;
        }
        report::notice(format!(
            "{}run {id} cannot be read and is skipped: {why}; see \
             {DECREE_DIR}/{ATTENTION_DIR}/{id}.md",
            self.prefix
        ));
        self.unreadable.insert(id);
        true
    }

    /// Repeat until nothing is left and no run is executing: deliver timeouts and replies,
    /// start every `pending` run and inbox message whose machine has a free slot, and wait
    /// for a run to stop. A failed run, or one whose worker stopped with an error, is
    /// reported and the loop goes on. On a stop (a signal, a held queue, an I/O error of the
    /// dispatcher itself), every executing run is waited for first.
    pub(crate) fn drain(&mut self) -> Result<(), Stop> {
        let result = self.drain_until_idle();
        if result.is_err() {
            self.wait_all();
        }
        result
    }

    fn drain_until_idle(&mut self) -> Result<(), Stop> {
        let inbox = self.ctx.project_root.join(DECREE_DIR).join(INBOX_DIR);
        loop {
            self.reap(None);
            if self.dispatch()? {
                continue;
            }
            if self.in_flight.is_empty() {
                return Ok(());
            }
            // Nothing could start: look again when a run stops, a file arrives in inbox/, or
            // a second passes (a deadline, a run another process made pending), not every
            // `WAKE`, since a pass reads every run's events.
            let listing = md_files(&inbox)?;
            let since = std::time::Instant::now();
            loop {
                let before = self.in_flight.len();
                self.reap(Some(WAKE));
                if self.in_flight.len() < before
                    || std::mem::take(&mut self.woken)
                    || since.elapsed() >= RESCAN
                    || md_files(&inbox)? != listing
                {
                    break;
                }
                self.may_run()?;
            }
        }
    }

    /// `drain`, and again after each timer a run waits on (a reply wait with `attention:
    /// false` and a `timeout` or `timeout_at`, or a script's `backoff`, docs/reference/cli.md, `daemon --once`),
    /// sleeping until the earliest or until a file arrives in `inbox/`: returns when nothing
    /// can move on without outside input.
    pub(crate) fn drain_with_timers(&mut self) -> Result<(), Stop> {
        loop {
            self.drain()?;
            let Some(at) = reply::next_timer(&self.ctx, |id| self.may_step(id))? else {
                return Ok(());
            };
            // A file arriving in inbox/ meanwhile (a reply, a message) ends the sleep, so the
            // runs it answers go on now, not at the timer.
            let inbox = self.ctx.project_root.join(DECREE_DIR).join(INBOX_DIR);
            let queued = md_files(&inbox)?;
            while chrono::Utc::now() < at {
                self.may_run()?;
                if md_files(&inbox)? != queued {
                    break;
                }
                let left = (at - chrono::Utc::now())
                    .to_std()
                    .unwrap_or_default()
                    .min(WAKE);
                // A `wake` (docs/reference/socket.md) ends the sleep at once.
                if self.sleep(left)? {
                    break;
                }
            }
        }
    }

    /// One pass of the daemon: what can start starts, and the runs that stopped are
    /// collected; it never waits for a run. Returns whether anything moved.
    pub(crate) fn step(&mut self) -> Result<bool, Stop> {
        self.reap(None);
        self.dispatch()
    }

    /// Wait up to `wait` for a run to stop or a `wake` (`Waker`): the daemon's sleep
    /// between passes. Collects each run that stopped. Returns whether either happened.
    pub(crate) fn sleep(&mut self, wait: std::time::Duration) -> Result<bool, Stop> {
        let before = self.in_flight.len();
        self.reap(Some(wait));
        Ok(self.in_flight.len() < before || std::mem::take(&mut self.woken))
    }

    /// Every `pending` run this process runs, in `id` order: after `decree retry`, a delivered
    /// reply or timeout, a finished child, or a delivery another process made. A run another
    /// process holds is `active`, not `pending`. Only open runs are read (`.decree/open/`,
    /// docs/reference/messages.md, Open runs). One that cannot be read gets its attention
    /// file and is skipped; once a person repaired it, its file says what it needs now.
    pub(crate) fn pending(&mut self) -> Result<Vec<String>, Stop> {
        let mut pending = Vec::new();
        for id in open::runs(&self.ctx)? {
            let status = match self.ctx.status_of(&id) {
                Ok((status, _)) => status,
                Err(e) => {
                    let why = e.to_string();
                    if self.owns(&id) && self.note_unreadable(id.clone(), &why) {
                        attention::record_unreadable(&self.ctx, &id, &why)?;
                    }
                    continue;
                }
            };
            if self.unreadable.remove(&id) && status != RunStatus::Active {
                attention::record(&self.ctx, &id)?;
            }
            if status == RunStatus::Pending && self.may_step(&id) {
                pending.push(id);
            }
        }
        Ok(pending)
    }

    /// Start what can start (docs/reference/machines.md, Concurrency): deliver passed
    /// deadlines (a reply queued before one wins), then each `pending` run, then each inbox
    /// file in filename order, a reply delivered and a message claimed, each run in a worker
    /// thread holding a slot of its machine. A machine with no free slot keeps its messages
    /// queued, in order, and its runs pending; the others go on. Returns whether anything
    /// moved.
    fn dispatch(&mut self) -> Result<bool, Stop> {
        self.may_run()?;
        self.refresh();
        self.read_holds()?;
        let mut progressed = false;
        // Deadlines: replies queued before them first, then the timeouts. Both only append
        // an event; the runs they make pending start below.
        let now = chrono::Utc::now();
        progressed |= self.deliver_early_replies(now)?;
        progressed |= !reply::deliver_timeouts(&self.ctx, now, |id| self.may_step(id))?.is_empty();
        progressed |= self.start_pending()?;
        let decree_dir = self.ctx.project_root.join(DECREE_DIR);
        let inbox = decree_dir.join(INBOX_DIR);
        message::arrive(&decree_dir)?;
        // A machine (or group) found full keeps the rest of its messages queued, in order.
        let mut full: HashSet<String> = HashSet::new();
        // A run executing, about to (pending, its machine at its limit, in any process), or
        // answered in this pass, gets its next reply once it waits again: replies to one run
        // go in the order they were queued, each to the wait the run is in by then, as when
        // one run went at a time.
        let mut answered: HashSet<String> = HashSet::new();
        for file in md_files(&inbox)? {
            self.may_run()?;
            if self.lost.contains(&file) || !message::is_queued(&decree_dir, &file) {
                continue;
            }
            if !self.takes(&inbox, &file) {
                continue;
            }
            let Ok(message) = Message::read(&inbox.join(&file)) else {
                progressed |= self.claim_inline(file, None)?;
                continue;
            };
            if message.frontmatter.contains_key("to") {
                let run = message
                    .text("to")
                    .and_then(|to| reply::target_run(&self.ctx.runs_dir(), to));
                if let Some(run) = run {
                    if self.executing(&run)
                        || self.not_yet_waiting(&run)
                        || !self.may_step(&run)
                        || !answered.insert(run)
                    {
                        continue;
                    }
                }
                progressed |= self.take_reply(file, &message)?;
                continue;
            }
            let Some(name) = message
                .machine()
                .filter(|m| self.ctx.machines.contains_key(*m))
                .map(String::from)
            else {
                // No machine to run it: claimed and failed with `invalid_message` at once.
                progressed |= self.claim_inline(file, None)?;
                continue;
            };
            // Full is per slot key: a group found full keeps every member's messages queued;
            // so does a group a file in `.decree/attention/` holds.
            let key = crate::interpreter::child::slot_of(&self.ctx, &name).0;
            if full.contains(&key) || self.held_machine(&name) {
                continue;
            }
            let Some(slot) = self.try_slot(&name)? else {
                full.insert(key);
                continue;
            };
            let Some(claim) = message::claim(&decree_dir, &file)? else {
                self.lost.insert(file);
                continue;
            };
            let arrived = message.text(ARRIVED_AS).map(String::from).unwrap_or(file);
            self.spawn(
                claim.id.clone(),
                Some(arrived),
                slot,
                Job::Claim(Box::new(claim)),
            );
            progressed = true;
        }
        Ok(progressed)
    }

    /// Start each `pending` run not executing here whose machine has a free slot.
    fn start_pending(&mut self) -> Result<bool, Stop> {
        let mut progressed = false;
        for id in self.pending()? {
            if self.in_flight.contains(&id) {
                continue;
            }
            let Some(machine) = run_machine(&self.ctx, &id) else {
                continue;
            };
            if let Some(slot) = self.try_slot(&machine)? {
                self.spawn(id, None, slot, Job::Continue);
                progressed = true;
            }
        }
        Ok(progressed)
    }

    /// Whether run `id` executes now: dispatched here, or a process, this one or another,
    /// holds its lock.
    fn executing(&self, id: &str) -> bool {
        self.in_flight.contains(id)
            || matches!(
                message::lock_state(&self.ctx.runs_dir().join(id)),
                Ok(message::LockState::Live(_))
            )
    }

    /// Whether run `id` is `active` or `pending`, or waits out a script's `backoff`: it will wait again, or finish, and a reply
    /// to it is delivered then (or rejected, once it finished). So too one that cannot be
    /// read: its reply stays queued until it is repaired.
    fn not_yet_waiting(&self, id: &str) -> bool {
        match self.ctx.status_of(id) {
            Ok((RunStatus::Active | RunStatus::Pending, _)) | Err(_) => true,
            Ok((_, events)) => crate::events::waiting_attempt(&events).is_some(),
        }
    }

    /// A free slot of machine `name`.
    fn try_slot(&self, name: &str) -> Result<Option<SlotGuard>, Stop> {
        let (key, n) = crate::interpreter::child::slot_of(&self.ctx, name);
        let dir = self.ctx.project_root.join(DECREE_DIR);
        self.ctx
            .slots
            .try_take(&key, n)
            .map_err(|e| Stop::Error(DecreeError::Other(format!("{}: {e}", dir.display()))))
    }

    /// Run `job`, run `id`, in a worker thread holding `slot`; it reports back when the
    /// run stops.
    fn spawn(&mut self, id: String, file: Option<String>, slot: SlotGuard, job: Job) {
        self.in_flight.insert(id.clone());
        let ctx = self.ctx.clone();
        let project = Arc::clone(&self.project);
        let notes = self.report.as_ref().map(Reporter::notes);
        let tx = self.signal_tx.clone();
        let handle = std::thread::spawn(move || {
            let notes = notes.as_ref();
            // A panic in the run is that run's error: the worker still reports back, so the
            // run leaves `in_flight` and the daemon goes on.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match job {
                Job::Continue => {
                    match reported(notes, &ctx, &id, || continue_holding(&ctx, &id, Some(slot))) {
                        Ok(outcome) => Ok(Some(outcome)),
                        // Another process holds it now.
                        Err(InterpreterError::Active(_)) => Ok(None),
                        Err(e) => Err(Stop::from(e)),
                    }
                }
                Job::Claim(claim) => {
                    let _slot = slot;
                    reported(notes, &ctx, &id, || run_claim(&ctx, &project, *claim, None))
                        .map(Some)
                        .map_err(Stop::from)
                }
            }))
            .unwrap_or_else(|panic| {
                let what = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "a panic".to_string());
                Err(Stop::Error(DecreeError::Other(format!(
                    "it panicked: {what}"
                ))))
            });
            let _ = tx.send(Signal::Done(Done { id, file, result }));
        });
        self.workers.push(handle);
    }

    /// Collect the runs that stopped: each one ready now, or, with `wait`, the first to stop
    /// or `wake` within it and those ready after it. A `wake` sets `woken`. A run that ended
    /// in `failed`, or stopped with an error, is reported, and the others go on.
    fn reap(&mut self, wait: Option<std::time::Duration>) {
        // The pipeline holds a sender, so the channel never disconnects: a wait lasts until a
        // signal or the timeout.
        let first = wait.and_then(|wait| self.signal_rx.recv_timeout(wait).ok());
        let signals: Vec<Signal> = first.into_iter().chain(self.signal_rx.try_iter()).collect();
        let mut done = Vec::new();
        for signal in signals {
            match signal {
                Signal::Done(d) => done.push(d),
                Signal::Wake => self.woken = true,
            }
        }
        for Done { id, file, result } in done {
            self.in_flight.remove(&id);
            match result {
                Ok(Some(Outcome::Finished(state))) if state == FAILED => {
                    self.fail(&id, file.as_deref());
                }
                Ok(_) | Err(Stop::Interrupted) => {}
                // One run's error is that run's: it is reported, and the others go on.
                Err(stop) => {
                    let e = stop.into_error();
                    report::notice(format!(
                        "{}run {id} stopped with an error: {e}; see .decree/runs/{id}/ and \
                         `decree status {id}`, then continue it with `decree retry {id}`",
                        self.prefix
                    ));
                    self.errored.push(id.clone());
                }
            }
        }
        self.workers.retain(|h| !h.is_finished());
    }

    /// Wait for every executing run to stop, collecting each: on a signal, each running
    /// script is stopped and its run `interrupted`.
    pub(crate) fn wait_all(&mut self) {
        while !self.in_flight.is_empty() {
            self.reap(Some(WAKE));
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }

    /// For each run waiting past its deadline at `now`, take the queued replies to its wait
    /// that were queued at or before the deadline, in filename order (the order they were
    /// queued), until one is delivered. One that fails a check is rejected as any reply is.
    fn deliver_early_replies(&mut self, now: chrono::DateTime<chrono::Utc>) -> Result<bool, Stop> {
        let overdue = reply::overdue(&self.ctx, now, |id| self.may_step(id))?;
        if overdue.is_empty() {
            return Ok(false);
        }
        let decree_dir = self.ctx.project_root.join(DECREE_DIR);
        let inbox = decree_dir.join(INBOX_DIR);
        // A file written straight into `inbox/` gets its id, the time that counts, now.
        message::arrive(&decree_dir)?;
        // One scan for every wait; a reply that arrives later is delivered on the next pass.
        let replies = reply::queued(&inbox)
            .map_err(|e| DecreeError::Other(format!("{}: {e}", inbox.display())))?;
        let mut progressed = false;
        for wait in &overdue {
            let answers = replies.iter().filter(|(file, to)| {
                file.strip_suffix(".md")
                    .is_some_and(|id| wait.answered_by(to, id))
            });
            for (file, _) in answers {
                self.may_run()?;
                // Taken already (for another wait, or by another process) or lost: skip it.
                if self.lost.contains(file) || !message::is_queued(&decree_dir, file) {
                    continue;
                }
                let Ok(message) = Message::read(&inbox.join(file)) else {
                    continue;
                };
                progressed = true;
                if self.take_reply(file.clone(), &message)? {
                    break;
                }
            }
        }
        Ok(progressed)
    }

    /// Deliver queued reply `inbox/<file>` to its waiting run, which is then `pending` and
    /// starts like any other; one that fails a check becomes a failed `invalid_message` run.
    /// Returns whether it was delivered.
    fn take_reply(&mut self, file: String, message: &Message) -> Result<bool, Stop> {
        let inbox = self.ctx.project_root.join(DECREE_DIR).join(INBOX_DIR);
        let (to, event) = (message.text("to"), message.text("event"));
        match reply::deliver(&self.ctx, &inbox, &file, to, event)? {
            Delivery::Delivered(_) => Ok(true),
            Delivery::Lost => {
                self.lost.insert(file);
                Ok(false)
            }
            Delivery::Rejected(reason) => {
                self.claim_inline(file, Some(reason))?;
                Ok(false)
            }
        }
    }

    /// Claim `inbox/<file>` and fail it here, with no worker: a message that does not parse
    /// or names no machine, or a reply that failed a check (`reply_problem`). Nothing of a
    /// machine runs. Returns whether it was claimed.
    fn claim_inline(&mut self, file: String, reply_problem: Option<String>) -> Result<bool, Stop> {
        let decree_dir = self.ctx.project_root.join(DECREE_DIR);
        let arrived_as = Message::read(&decree_dir.join(INBOX_DIR).join(&file))
            .ok()
            .and_then(|m| m.text(ARRIVED_AS).map(String::from));
        let Some(claim) = message::claim(&decree_dir, &file)? else {
            self.lost.insert(file);
            return Ok(false);
        };
        let id = claim.id.clone();
        let notes = self.report.as_ref().map(Reporter::notes);
        let outcome = reported(notes.as_ref(), &self.ctx, &id, || {
            run_claim(&self.ctx, &self.project, claim, reply_problem)
        })?;
        if matches!(&outcome, Outcome::Finished(state) if state == FAILED) {
            self.fail(&id, Some(arrived_as.as_deref().unwrap_or(&file)));
        }
        Ok(true)
    }
}

/// How long the dispatcher waits for a run to stop before it looks at the queue again.
const WAKE: std::time::Duration = std::time::Duration::from_millis(100);

/// How long `daemon --once` waits, with runs executing and nothing else to start, before it
/// reads every run again: for deadlines and for runs another process made pending.
const RESCAN: std::time::Duration = std::time::Duration::from_secs(1);

/// What a worker thread does with its run.
enum Job {
    /// Continue the `pending` run.
    Continue,
    /// Run the claimed inbox message, whose run lock the claim holds.
    Claim(Box<Claim>),
}

/// A worker's report: run `id` (claimed from `file`, if it was) stopped with `result`;
/// `Ok(None)` when another process held it.
struct Done {
    id: String,
    file: Option<String>,
    result: Result<Option<Outcome>, Stop>,
}

/// The machine run `id` runs, from its `message.md`.
fn run_machine(ctx: &Context, id: &str) -> Option<String> {
    Message::read(&ctx.runs_dir().join(id).join(MESSAGE_FILE))
        .ok()?
        .machine()
        .map(String::from)
}

/// Whether a process that runs `filter` runs run `id`: its root run's machine is one it runs.
fn owns(ctx: &Context, filter: &MachineFilter, id: &str) -> bool {
    filter.is_all() || filter.runs(filter::owner(&ctx.runs_dir(), id).as_deref())
}

/// The machine `inbox/<file>` is for: a reply's, that of the run it answers; a message's, its
/// `machine`. `None` when it cannot be read.
fn inbox_machine(runs_dir: &Path, inbox: &Path, file: &str) -> Option<String> {
    let message = Message::read(&inbox.join(file)).ok()?;
    if message.frontmatter.contains_key("to") {
        let run = reply::target_run(runs_dir, message.text("to")?)?;
        return filter::owner(runs_dir, &run);
    }
    message.machine().map(String::from)
}

/// Run `run`, the steps of run `id`, telling `report` when it starts and stops.
fn reported<E>(
    report: Option<&RunNotes>,
    ctx: &Context,
    id: &str,
    run: impl FnOnce() -> Result<Outcome, E>,
) -> Result<Outcome, E> {
    let Some(report) = report else {
        return run();
    };
    report.start(id, &ctx.runs_dir().join(id), queued(ctx));
    let outcome = run();
    report.end(id, outcome.as_ref().ok());
    outcome
}

/// How many inbox messages wait.
fn queued(ctx: &Context) -> usize {
    md_files(&ctx.project_root.join(DECREE_DIR).join(INBOX_DIR)).map_or(0, |f| f.len())
}

/// The context runs of `project` are stepped, or their status derived, in.
pub(crate) fn context(
    project_root: &Path,
    project: &Project,
    shutdown: Arc<AtomicBool>,
) -> Context {
    Context {
        project_root: project_root.to_path_buf(),
        machines: Arc::clone(&project.machines),
        shutdown,
        env: Default::default(),
        slots: crate::slots::Slots::new(project_root),
    }
}

/// Print every run that ended in `failed` in this pass, with the command that continues it.
fn print_failed(failed: &[String]) {
    if failed.is_empty() {
        return;
    }
    eprintln!("{} run(s) ended in `{FAILED}` in this pass:", failed.len());
    for id in failed {
        eprintln!("  run {id}: decree retry {id}");
    }
}

/// `<n> run(s) need attention: .decree/attention/`, when the folder has files.
fn print_attention(project_root: &Path) -> Result<(), DecreeError> {
    let n = attention::list(project_root)?.len();
    if n > 0 {
        eprintln!("{n} run(s) need attention: {DECREE_DIR}/{ATTENTION_DIR}/");
    }
    Ok(())
}

/// Lifecycle steps 2 to 4 for a claimed inbox message: set `id` and `trigger` if missing,
/// validate, and start the run, or fail it with `invalid_message`. A reply (`to:`) never
/// starts a run: it was not delivered, for `reply_problem`.
fn run_claim(
    ctx: &Context,
    project: &Project,
    claim: Claim,
    reply_problem: Option<String>,
) -> Result<Outcome, DecreeError> {
    let Claim {
        id,
        run_dir,
        file,
        message,
        id_problem,
        lock,
    } = claim;
    let mut message = match message {
        Ok(message) => message,
        // The frontmatter did not parse: leave message.md unchanged.
        Err(e) => return reject(ctx, &id, "", "inbox", &file, &e.to_string(), false),
    };
    // The name the person or tool gave the file, before it got its id.
    let file = message.text(ARRIVED_AS).map_or(file, String::from);
    let trigger = message.text("trigger").unwrap_or("inbox").to_string();
    if message.frontmatter.get("id").is_none() || id_problem.is_some() {
        message.set("id", id.as_str());
    }
    if !message.frontmatter.contains_key("trigger") {
        message.set("trigger", trigger.as_str());
    }
    message.write(&run_dir.join(MESSAGE_FILE))?;

    let name = message.machine().unwrap_or_default().to_string();
    if let Some(problem) = id_problem {
        return reject(ctx, &id, &name, &trigger, &file, &problem, true);
    }
    // A retry of a message already queued with its `idempotency_key` (docs/reference/
    // messages.md, Retries): failed, holding nothing, as a rejected reply.
    let decree_dir = ctx.project_root.join(DECREE_DIR);
    if let Some(first) =
        crate::idempotency::duplicate_at_claim(&decree_dir, &message, &id, chrono::Utc::now())?
    {
        let reason = format!("duplicate idempotency_key; first queued as {first}");
        return reject(ctx, &id, &name, &trigger, &file, &reason, true);
    }
    if message.frontmatter.contains_key("to") {
        let reason = reply_problem.map_or_else(
            || "a reply (`to:`) was not delivered".to_string(),
            |p| format!("reply not delivered: {p}"),
        );
        return reject(ctx, &id, &name, &trigger, &file, &reason, true);
    }
    start(ctx, project, &id, &trigger, &file, &message, lock)
}

/// Validate `message`, now `runs/<id>/message.md`, and start its run; an invalid message
/// starts in `failed` (docs/reference/messages.md, Lifecycle step 3).
fn start(
    ctx: &Context,
    project: &Project,
    id: &str,
    trigger: &str,
    file: &str,
    message: &Message,
    lock: RunLock,
) -> Result<Outcome, DecreeError> {
    let name = match message::validate(message, &project.machines, &project.machine_ids) {
        Ok(name) => name,
        Err(errors) => {
            let reason = errors
                .iter()
                .map(|(line, msg)| format!("line {line}: {msg}"))
                .collect::<Vec<_>>()
                .join("; ");
            let name = message.machine().unwrap_or_default();
            return reject(ctx, id, name, trigger, file, &reason, true);
        }
    };
    // `Pipeline::new` refuses a project with a machine that does not load.
    let machine = project
        .machines
        .get(&name)
        .ok_or_else(|| DecreeError::Other(format!("machine `{name}` does not load")))?;
    let input = RunInput::new(message, Some(file.to_string()));
    let executor = ctx.executor(machine, id, trigger, &input.params, message.text("parent"))?;
    Ok(Interpreter::new(ctx, machine, executor, input)?.start_holding(Some(lock))?)
}

/// Fail a run at its claim with `invalid_message` and `reason`: one `transition` event to
/// `failed`, and `state: failed` mirrored unless the frontmatter did not parse.
fn reject(
    ctx: &Context,
    id: &str,
    machine: &str,
    trigger: &str,
    file: &str,
    reason: &str,
    mirror: bool,
) -> Result<Outcome, DecreeError> {
    let run_dir = ctx.runs_dir().join(id);
    let mut events = EventLog::open(&run_dir, id, machine, trigger)?;
    recover::reject(&mut events, &run_dir, file, reason, mirror)?;
    crate::open::release(&ctx.project_root.join(DECREE_DIR), id)?;
    attention::record(ctx, id)?;
    report::notice(format!("{file}: invalid message: {reason}"));
    Ok(Outcome::Finished(FAILED.to_string()))
}

/// Print every waiting run of the machines `filter` runs: its question (the state's
/// `description`), its wait id and options, and a `decree reply` command for each option
/// (docs/reference/messages.md, Replies).
fn print_waiting(ctx: &Context, owns: impl Fn(&str) -> bool) -> Result<(), DecreeError> {
    for id in open::runs(ctx)? {
        if !owns(&id) {
            continue;
        }
        let Ok(events) = ctx.events(&id) else {
            continue;
        };
        let Some(last) = events
            .last()
            .filter(|e| is_type(e, "waiting") && crate::attention::wants_attention(e))
        else {
            continue;
        };
        let (Some(state), Some(wait_id)) = (text(last, "state"), text(last, "wait_id")) else {
            continue;
        };
        let question = ctx
            .machines
            .get(text(last, "machine").unwrap_or_default())
            .and_then(|m| m.find(state).map(|s| &m.nodes[s]))
            .and_then(|node| node.description.as_deref())
            .unwrap_or(state);
        let options = strings(last, "options");
        println!("Waiting: run {id} in `{state}`: {question}");
        println!("  wait id {wait_id}, options: {}", options.join(", "));
        for option in options {
            println!("  decree reply {wait_id} {option}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interpreter::recover::logs_read;
    use crate::layout::HOLD_FILE;
    use std::fs;
    use tempfile::TempDir;

    const HELLO: &str = "\
name: hello
description: One script, then done.
initial: work
states:
  work:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

    const CLAIMED: &str = r#"{"type":"transition","machine":"hello","from":null,"event":"claimed","to":"work","source":"claim","exit_code":null}"#;

    /// Write `runs/<id>/` with a `message.md` for `hello` and `events.jsonl` with `lines`.
    fn run(root: &Path, id: &str, lines: &[&str]) {
        let dir = root.join(DECREE_DIR).join("runs").join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(MESSAGE_FILE),
            "---\nmachine: hello\nstate: work\n---\nGo.\n",
        )
        .unwrap();
        fs::write(dir.join("events.jsonl"), lines.join("\n") + "\n").unwrap();
    }

    /// Machine `hello` and its script in `decree`.
    fn hello(decree: &Path) {
        let scripts = decree.join("machines/hello/scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(decree.join("machines/hello/machine.yml"), HELLO).unwrap();
        fs::write(scripts.join("work"), "#!/bin/sh\n").unwrap();
        let mut perms = fs::metadata(scripts.join("work")).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        fs::set_permissions(scripts.join("work"), perms).unwrap();
    }

    fn pipeline(root: &Path) -> Pipeline {
        let project = Project::load(root).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        Pipeline::new(root, project, shutdown, "", &Select::default()).unwrap()
    }

    /// AC: with 1000 finished runs and one `pending`, a pass looking for `pending` runs reads
    /// the log of the open run only.
    #[test]
    fn a_pass_reads_only_the_open_runs_logs() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let decree = root.join(DECREE_DIR);
        hello(&decree);
        let done = r#"{"type":"transition","machine":"hello","from":"work","event":"done","to":"done","source":"exit_code","exit_code":0}"#;
        let finished =
            r#"{"type":"run_finished","machine":"hello","state":"done","duration_ms":0}"#;
        for n in 0..1000 {
            run(
                root,
                &format!("20260101T000000.000000Z-{n:06x}"),
                &[CLAIMED, done, finished],
            );
        }
        let retried = r#"{"type":"transition","machine":"hello","from":"work","event":"retry","to":"work","source":"retry","exit_code":null}"#;
        let pending = "20270101T000000.000000Z-000000";
        run(root, pending, &[CLAIMED, retried]);

        // A project made before the index: the start reconciles it from `runs/`.
        let mut p = pipeline(root);
        p.recover().map_err(Stop::into_error).unwrap();
        assert_eq!(open::runs(&p.ctx).unwrap(), [pending]);

        logs_read::take();
        assert_eq!(p.pending().map_err(Stop::into_error).unwrap(), [pending]);
        assert_eq!(logs_read::take(), [pending]);
        // So do the reply timer and timeout checks of a pass.
        assert_eq!(reply::next_timer(&p.ctx, |_| true).unwrap(), None);
        assert!(reply::overdue(&p.ctx, chrono::Utc::now(), |_| true)
            .unwrap()
            .is_empty());
        assert_eq!(logs_read::take(), [pending]);
    }

    /// The first pass after a start looks at every run's `hold`; later passes look only at
    /// the runs whose attention file held when last read, so a pass does not grow with
    /// history, and a run whose file a person deleted still has its `hold` released.
    #[test]
    fn a_pass_releases_dropped_holds_of_watched_runs_only() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let decree = root.join(DECREE_DIR);
        hello(&decree);
        let failed =
            r#"{"type":"run_finished","machine":"hello","state":"failed","duration_ms":0}"#;
        let held = "20260101T000000.000000Z-000001";
        let dropped = "20260101T000000.000000Z-000002";
        for id in [held, dropped] {
            run(root, id, &[CLAIMED, failed]);
            fs::write(decree.join("runs").join(id).join(HOLD_FILE), "changes\n").unwrap();
        }
        let mut p = pipeline(root);
        attention::record(&p.ctx, held).unwrap();
        // The start's pass sweeps `runs/`: `dropped` has no attention file, so its `hold` goes.
        p.read_holds().map_err(Stop::into_error).unwrap();
        assert!(decree.join("runs").join(held).join(HOLD_FILE).exists());
        assert!(!decree.join("runs").join(dropped).join(HOLD_FILE).exists());
        assert!(!p.held.is_empty());

        // A `hold` with no attention file in a run no pass saw hold is not looked at...
        fs::write(decree.join("runs").join(dropped).join(HOLD_FILE), "x\n").unwrap();
        // ...while the watched run whose file a person deleted is released.
        fs::remove_file(decree.join("attention").join(format!("{held}.md"))).unwrap();
        p.read_holds().map_err(Stop::into_error).unwrap();
        assert!(!decree.join("runs").join(held).join(HOLD_FILE).exists());
        assert!(decree.join("runs").join(dropped).join(HOLD_FILE).exists());
        assert!(p.held.is_empty());
    }

    /// A name in `open/` whose run folder is gone, or whose log ends in `run_finished`, is
    /// deleted and skipped by a pass.
    #[test]
    fn a_pass_drops_stale_names() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let decree = root.join(DECREE_DIR);
        hello(&decree);
        let failed =
            r#"{"type":"run_finished","machine":"hello","state":"failed","duration_ms":0}"#;
        run(root, "finished-1", &[CLAIMED, failed]);
        open::add(&decree, "finished-1").unwrap();
        open::add(&decree, "gone-1").unwrap();
        let mut p = pipeline(root);
        assert!(p.pending().map_err(Stop::into_error).unwrap().is_empty());
        assert!(open::listed(&decree).unwrap().is_empty());
    }
}
