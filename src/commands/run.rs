//! `decree run <machine> [<text>]` (docs/reference/cli.md, Run): queue one message and see it
//! through, in this terminal: `decree emit`, `decree daemon --once` for that message alone, and
//! `decree reply`, whose options it asks for when the run waits for a person. A running daemon
//! that runs the machine does the work, and this command follows it; else it steps the run here,
//! through the pipeline `decree daemon` uses, held to this one run (`Pipeline::hold_to`). It
//! registers as no daemon: a claim and a run's lock keep it and one that starts meanwhile apart.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::attention;
use crate::commands::check::Project;
use crate::commands::emit::{self, Emit, Input, Params};
use crate::commands::process::{self, Pipeline};
use crate::commands::report;
use crate::commands::tail::{run_header, Follower, POLL};
use crate::error::DecreeError;
use crate::events::{strings, text, waiting_attempt, waiting_child};
use crate::filter::Select;
use crate::interpreter::decide::CHOICES_FILE;
use crate::interpreter::recover::RunStatus;
use crate::interpreter::Context;
use crate::layout::{DECREE_DIR, INBOX_DIR};
use crate::machine::FAILED;
use crate::message::Message;
use crate::reply;
use crate::runtime;

/// How long a run may be unable to start before this says what it waits for.
const PATIENCE: Duration = Duration::from_secs(1);

/// Run `decree run`: `text` is the message's body, `-` reads a body or a whole message from
/// stdin, as `decree emit` does, and none leaves it empty. Exits 0 when the run finishes in any
/// state but `failed`, or waits for a reply there is no terminal to ask for, printing the
/// commands that answer it.
pub fn run(
    project_root: &Path,
    machine: &str,
    text: Option<&str>,
    params: &[String],
) -> Result<(), DecreeError> {
    if std::env::var("DECREE_MESSAGE_ID").is_ok_and(|id| !id.is_empty()) {
        return Err(DecreeError::Other(
            "decree run is for a person at a terminal: a script queues work with `decree emit`, \
             and a machine runs another with `invoke: { machine: <name> }`"
                .into(),
        ));
    }
    crate::filesystem::start_notice(project_root);
    let shutdown = Arc::new(AtomicBool::new(false));
    // The machines are checked before anything is queued.
    let project = Project::load(project_root)?;
    let observer_ctx = process::context(project_root, &project, Arc::clone(&shutdown));
    if !project.machine_ids.contains(machine) {
        return Err(unknown(&project, machine));
    }
    let select = Select::new(vec![machine.to_string()], Vec::new());
    let mut pipeline = Pipeline::new(project_root, project, Arc::clone(&shutdown), "", &select)?;

    let input = match text {
        Some("-") => {
            let mut text = String::new();
            io::stdin().read_to_string(&mut text)?;
            Input::Stdin(text)
        }
        Some(text) if text.ends_with('\n') || text.is_empty() => Input::Body(text.to_string()),
        Some(text) => Input::Body(format!("{text}\n")),
        None => Input::Body(String::new()),
    };
    let id = emit::emit(
        &pipeline.project(),
        Emit {
            input,
            machine: Some(machine),
            params: Params::Flags(params),
            idempotency_key: None,
            emitter: None,
            parent: None,
            traceparent: None,
            tracestate: None,
        },
    )?
    .id;
    crate::socket::wake(project_root);
    // Only now: until the message is queued, Ctrl-C ends the command as it ends any other.
    runtime::register_signals(&shutdown)?;
    pipeline.hold_to(&id);

    let see = See {
        root: project_root,
        ctx: &observer_ctx,
        machine,
        id: &id,
        asks: io::stdin().is_terminal() && io::stdout().is_terminal(),
        follower: RefCell::new(None),
        ended: Cell::new(false),
    };
    let result = see.through(&mut pipeline);
    see.left_queued()?;
    result
}

fn unknown(project: &Project, machine: &str) -> DecreeError {
    let known: Vec<&str> = project.machine_ids.iter().map(String::as_str).collect();
    let known = if known.is_empty() {
        "the project has none".to_string()
    } else {
        format!("the project has {}", known.join(", "))
    };
    DecreeError::Other(format!(
        "unknown machine `{machine}`; {known}. `decree new {machine}` writes a working one"
    ))
}

/// Where the run is.
#[derive(Debug)]
enum Stage {
    /// Its message is in `inbox/`.
    Queued,
    /// It goes on without a person: executing, about to, or waiting for a timer.
    Going,
    /// It, or the child run it waits for, waits for a person.
    Asks(Ask),
    /// This run, it or its child, was interrupted: only `decree retry` continues it.
    Interrupted(String),
    /// It finished in this state.
    Finished(String),
}

/// A wait for a person's reply.
#[derive(Debug)]
struct Ask {
    run: String,
    wait_id: String,
    question: String,
    /// Each option and its description, in the wait's order.
    options: Vec<(String, String)>,
    /// When it times out, if it does.
    deadline: Option<chrono::DateTime<chrono::Utc>>,
}

/// What came of asking.
enum Answer {
    /// This event, and a note if one was typed after it.
    Event(String, Option<String>),
    /// The wait may be over (another reply, its timeout): look again.
    Over,
    /// The terminal closed (Ctrl-D): the run stays waiting.
    Closed,
}

/// One run to see through.
struct See<'a> {
    root: &'a Path,
    ctx: &'a Context,
    machine: &'a str,
    id: &'a str,
    /// A person is there to ask.
    asks: bool,
    /// What it printed of a run a daemon works on, kept from one step to the next.
    follower: RefCell<Option<Follower>>,
    /// The run's last line is printed.
    ended: Cell<bool>,
}

impl See<'_> {
    /// Step or follow the run until it finishes, is interrupted, or waits for a person who is
    /// not here.
    fn through(&self, pipeline: &mut Pipeline) -> Result<(), DecreeError> {
        let mut keys = Keys::default();
        // Since when the run could not start, and whether that was said.
        let mut stuck: Option<Instant> = None;
        let mut told = false;
        loop {
            if self.shutdown() {
                return Err(self.stopped());
            }
            let stage = self.stage(self.id)?;
            if matches!(stage, Stage::Finished(_)) && !self.ended.get() {
                // A daemon finished it between two looks.
                self.print_rest()?;
            }
            match stage {
                Stage::Finished(state) if state == FAILED => {
                    return Err(DecreeError::Other(format!(
                        "run {} ended in `{FAILED}`",
                        self.id
                    )));
                }
                Stage::Finished(_) => return Ok(()),
                Stage::Interrupted(run) => {
                    return Err(DecreeError::Other(format!(
                        "run {run} was interrupted; continue it with `decree retry {run}`, then \
                         `decree daemon --once`"
                    )));
                }
                Stage::Asks(ask) => {
                    stuck = None;
                    if !self.asks {
                        return pipeline.print_waiting();
                    }
                    match self.ask(&ask, &mut keys)? {
                        Answer::Event(event, note) => self.reply(&ask, &event, note.as_deref())?,
                        Answer::Over => {}
                        Answer::Closed => {
                            println!();
                            return pipeline.print_waiting();
                        }
                    }
                }
                Stage::Queued | Stage::Going => {
                    if crate::daemons::runs(self.root, self.machine) {
                        self.follow()?;
                    } else {
                        process::reporting(pipeline, self.ctx, false, Pipeline::drain_with_timers)
                            .map_err(|stop| self.stop(stop))?;
                        // All of it is printed: a daemon that takes over is followed from here.
                        if self.ctx.runs_dir().join(self.id).is_dir() {
                            *self.follower.borrow_mut() = Some(Follower::join(self.ctx, self.id)?);
                        }
                        let finished = matches!(self.stage(self.id)?, Stage::Finished(_));
                        self.ended.set(finished);
                    }
                    // What it could not start another process has, or a file holds.
                    if !matches!(self.stage(self.id)?, Stage::Queued | Stage::Going) {
                        continue;
                    }
                    self.held()?;
                    let since = *stuck.get_or_insert_with(Instant::now);
                    if since.elapsed() >= PATIENCE && !told {
                        told = true;
                        eprintln!(
                            "decree run: {} waits: another process has it, or `{}` already runs \
                             as many runs at once as its `concurrency` lets it",
                            self.id, self.machine
                        );
                    }
                    std::thread::sleep(POLL);
                }
            }
        }
    }

    fn shutdown(&self) -> bool {
        self.ctx.shutdown.load(Ordering::Relaxed)
    }

    /// A signal ended this command: say what became of the run.
    fn stopped(&self) -> DecreeError {
        let id = self.id;
        match self.stage(id) {
            Ok(Stage::Queued) => eprintln!(
                "{id} stays queued: `decree daemon --once` runs it, `decree cancel {id}` drops it"
            ),
            Ok(Stage::Going) => eprintln!("run {id} goes on: `decree tail {id}` follows it"),
            Ok(Stage::Asks(ask)) => {
                eprintln!(
                    "\nrun {id} still waits: `decree reply {} <event>`",
                    ask.wait_id
                )
            }
            Ok(Stage::Interrupted(run)) => eprintln!("continue it with `decree retry {run}`"),
            Ok(Stage::Finished(_)) | Err(_) => {}
        }
        DecreeError::Interrupted
    }

    fn stop(&self, stop: process::Stop) -> DecreeError {
        match stop {
            process::Stop::Interrupted => self.stopped(),
            process::Stop::Held(why) => self.waits(&why),
            stop => stop.into_error(),
        }
    }

    /// The error for a run a file in `.decree/attention/` holds.
    fn waits(&self, why: &str) -> DecreeError {
        DecreeError::Other(format!(
            "{why}\n{} waits until then: `decree daemon --once` runs it",
            self.id
        ))
    }

    /// Fail if a file in `.decree/attention/` holds the run: only a person ends that.
    fn held(&self) -> Result<(), DecreeError> {
        let holds = attention::holds(self.ctx)?;
        if let Some(why) = holds.all_message(self.ctx) {
            return Err(self.waits(&why));
        }
        let key = crate::interpreter::child::slot_of(self.ctx, self.machine).0;
        match holds.keys_message(self.ctx) {
            Some(why) if holds.keys.contains_key(&key) => Err(self.waits(&why)),
            _ => Ok(()),
        }
    }

    /// Where run `id` is, or the innermost child run it waits for.
    fn stage(&self, id: &str) -> Result<Stage, DecreeError> {
        if !self.ctx.runs_dir().join(id).is_dir() {
            return Ok(Stage::Queued);
        }
        let (status, events) = self.ctx.status_of(id)?;
        let last = events.last();
        Ok(match status {
            RunStatus::Active | RunStatus::Pending => Stage::Going,
            RunStatus::Finished => {
                let state = crate::events::current_state(&events).unwrap_or(FAILED);
                Stage::Finished(state.to_string())
            }
            RunStatus::Interrupted => Stage::Interrupted(id.to_string()),
            RunStatus::Waiting => {
                if waiting_attempt(&events).is_some() {
                    return Ok(Stage::Going);
                }
                if let Some(child) = waiting_child(&events) {
                    return Ok(match self.stage(child)? {
                        // Its parent goes on with what came of it.
                        Stage::Finished(_) | Stage::Queued => Stage::Going,
                        stage => stage,
                    });
                }
                match last {
                    // A wait no person answers, such as a timer.
                    Some(last) if attention::wants_attention(last) => {
                        let ask = self.asked(id, last);
                        if self.answered(&ask)? {
                            Stage::Going
                        } else {
                            Stage::Asks(ask)
                        }
                    }
                    _ => Stage::Going,
                }
            }
        })
    }

    /// The question run `id` waits on, from its `waiting` event, its machine, and the
    /// `choices.json` its `notify` script reads.
    fn asked(&self, id: &str, waiting: &crate::events::Event) -> Ask {
        let state = text(waiting, "state").unwrap_or_default();
        let node = self
            .ctx
            .machines
            .get(text(waiting, "machine").unwrap_or_default())
            .and_then(|m| m.find(state).map(|s| &m.nodes[s]));
        let question = node
            .and_then(|n| n.invoke.as_ref()?.question()?.1)
            .or_else(|| node?.description.as_deref())
            .unwrap_or(state);
        let mut choices: BTreeMap<String, String> =
            std::fs::read(self.ctx.runs_dir().join(id).join(CHOICES_FILE))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
        Ask {
            run: id.to_string(),
            wait_id: text(waiting, "wait_id").unwrap_or_default().to_string(),
            question: question.to_string(),
            options: strings(waiting, "options")
                .into_iter()
                .map(|o| (o.to_string(), choices.remove(o).unwrap_or_default()))
                .collect(),
            deadline: reply::deadline(waiting),
        }
    }

    /// Print the question and its options, and read an answer: an option's name or number,
    /// then, if wanted, a note. Asks again until it is one.
    fn ask(&self, ask: &Ask, keys: &mut Keys) -> Result<Answer, DecreeError> {
        println!("\n{}", ask.question);
        let width = ask.options.iter().map(|(o, _)| o.len()).max().unwrap_or(0);
        for (n, (option, description)) in ask.options.iter().enumerate() {
            println!("  {}  {option:width$}  {description}", n + 1);
        }
        // What was typed before the question was there answers nothing.
        keys.discard();
        loop {
            print!("Your answer (a name or number, then a note if you like): ");
            io::stdout().flush()?;
            let line = loop {
                match keys.line(Duration::from_millis(500))? {
                    Typed::Line(line) => break line,
                    Typed::Closed => return Ok(Answer::Closed),
                    Typed::Nothing => {}
                }
                if self.shutdown() {
                    return Err(self.stopped());
                }
                if self.over(ask)? {
                    println!("\nanswered elsewhere, or timed out");
                    return Ok(Answer::Over);
                }
            };
            if let Some((event, note)) = pick(&ask.options, &line) {
                return Ok(Answer::Event(event, note));
            }
            let names: Vec<&str> = ask.options.iter().map(|(o, _)| o.as_str()).collect();
            println!("not one of: {}", names.join(", "));
        }
    }

    /// Whether the wait has its answer: a reply to it is queued, or its deadline passed.
    fn answered(&self, ask: &Ask) -> Result<bool, DecreeError> {
        if ask.deadline.is_some_and(|at| at <= chrono::Utc::now()) {
            return Ok(true);
        }
        let queued = reply::queued(&self.ctx.project_root.join(DECREE_DIR).join(INBOX_DIR))?;
        Ok(queued
            .iter()
            .any(|(_, to)| *to == ask.wait_id || *to == ask.run))
    }

    /// Whether the run waits for this answer no more.
    fn over(&self, ask: &Ask) -> Result<bool, DecreeError> {
        Ok(!matches!(self.stage(self.id)?, Stage::Asks(now) if now.wait_id == ask.wait_id))
    }

    /// Queue the answer as `decree reply` does. One the run no longer takes is said, and the
    /// run looked at again.
    fn reply(&self, ask: &Ask, event: &str, note: Option<&str>) -> Result<(), DecreeError> {
        let project = Project::load(self.root)?;
        match super::reply::reply(self.root, &project, &ask.wait_id, event, note, None) {
            Ok(_) => crate::socket::wake(self.root),
            Err(e @ DecreeError::Other(_)) => println!("{e}"),
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Print the run's output as the daemon that has it runs it, until the run stops, or that
    /// daemon does. A held run is left to the caller.
    fn follow(&self) -> Result<(), DecreeError> {
        let started = |id: &str| Ok::<_, DecreeError>(!matches!(self.stage(id)?, Stage::Queued));
        while !started(self.id)? {
            if self.shutdown() {
                return Ok(());
            }
            self.held()?;
            if !crate::daemons::runs(self.root, self.machine) {
                return Ok(());
            }
            std::thread::sleep(POLL);
        }
        self.print_rest()
    }

    /// Print what the run wrote since the last look, as it writes it, until it stops.
    fn print_rest(&self) -> Result<(), DecreeError> {
        let mut follower = self.follower.borrow_mut();
        let follower = match follower.as_mut() {
            Some(follower) => follower,
            None => {
                println!("{}", run_header(self.ctx, self.id)?);
                follower.insert(Follower::from_log(self.id, 1))
            }
        };
        let mut out = io::stdout();
        while follower.step(self.ctx, &mut out)? && !self.shutdown() {
            std::thread::sleep(POLL);
        }
        if let Stage::Finished(state) = self.stage(self.id)? {
            let mark = if state == FAILED { "✗" } else { "✓" };
            println!("{mark} {} {state}", self.id);
            self.ended.set(true);
        }
        Ok(())
    }

    /// Say how many messages the run queued that nothing works on.
    fn left_queued(&self) -> Result<(), DecreeError> {
        let inbox = self.ctx.project_root.join(DECREE_DIR).join(INBOX_DIR);
        let mut waiting: BTreeMap<String, usize> = BTreeMap::new();
        for file in crate::commands::check::md_files(&inbox)? {
            let Ok(message) = Message::read(&inbox.join(&file)) else {
                continue;
            };
            let runs = self.ctx.runs_dir();
            let ours = message.text("parent").is_some_and(|parent| {
                crate::filter::root(&runs, parent).is_some_and(|(root, _)| root == self.id)
            });
            if let Some(machine) = message.machine().filter(|_| ours) {
                *waiting.entry(machine.to_string()).or_default() += 1;
            }
        }
        waiting.retain(|machine, _| !crate::daemons::runs(self.root, machine));
        if !waiting.is_empty() {
            let each: Vec<String> = waiting
                .iter()
                .map(|(m, n)| format!("{n} for `{m}`"))
                .collect();
            report::notice(format!(
                "it queued more work: {}; `decree daemon --once` runs it",
                each.join(", ")
            ));
        }
        Ok(())
    }
}

/// The option `line` names, by name or number, and the note after it.
fn pick(options: &[(String, String)], line: &str) -> Option<(String, Option<String>)> {
    let line = line.trim();
    let (word, note) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let number = word.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
    let option = options
        .iter()
        .find(|(o, _)| o == word)
        .or_else(|| options.get(number?))?;
    let note = Some(note.trim()).filter(|n| !n.is_empty());
    Some((option.0.clone(), note.map(String::from)))
}

/// What a wait for a line gave.
enum Typed {
    Line(String),
    /// Nothing yet.
    Nothing,
    /// End of input.
    Closed,
}

/// Lines from the terminal, read with a timeout: `Stdin::read_line` starts again after a
/// signal, so Ctrl-C would not end a question, nor an answer from elsewhere.
#[derive(Default)]
struct Keys {
    held: Vec<u8>,
}

impl Keys {
    /// Drop what was typed so far.
    fn discard(&mut self) {
        self.held.clear();
        // SAFETY: plain call on this process's standard input; an error changes nothing.
        unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
    }

    /// The next line, waiting for at most `wait`.
    fn line(&mut self, wait: Duration) -> io::Result<Typed> {
        if let Some(end) = self.held.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.held.drain(..=end).collect();
            return Ok(Typed::Line(String::from_utf8_lossy(&line).into_owned()));
        }
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: `fd` is one valid pollfd, and the count says so.
        if unsafe { libc::poll(&mut fd, 1, millis) } <= 0 {
            // Nothing in time, or a signal: the caller looks at which.
            return Ok(Typed::Nothing);
        }
        let mut buf = [0u8; 1024];
        // SAFETY: `buf` is writable for the length given.
        let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
        match usize::try_from(n) {
            Ok(0) => Ok(Typed::Closed),
            Ok(n) => {
                self.held.extend_from_slice(&buf[..n]);
                self.line(Duration::ZERO)
            }
            Err(_) => match io::Error::last_os_error() {
                e if e.kind() == io::ErrorKind::Interrupted => Ok(Typed::Nothing),
                e => Err(e),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_a_name_or_a_number_and_a_note() {
        let options: Vec<(String, String)> = ["approve", "reject"]
            .map(|o| (o.to_string(), String::new()))
            .into();
        let picked = |line: &str| pick(&options, line);
        assert_eq!(picked("approve\n"), Some(("approve".into(), None)));
        assert_eq!(picked(" 2 \n"), Some(("reject".into(), None)));
        assert_eq!(
            picked("reject  too risky today\n"),
            Some(("reject".into(), Some("too risky today".into())))
        );
        for line in ["", "\n", "0", "3", "app", "Approve"] {
            assert_eq!(picked(line), None, "{line:?}");
        }
    }
}
