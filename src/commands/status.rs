//! `decree status [<id>] [--cron]` (docs/reference/cli.md). Reads runs and queues; never touches
//! a run.
//!
//! - No id: first `.decree/attention/`, its files, those that hold the queue first; then the
//!   runs by status, with the script each `active`
//!   run is running now (from `.running`, docs/reference/scripts.md) and the wait of each
//!   `waiting` run; then the queued messages. Runs finished in a state other than `failed`
//!   are counted, not listed, and each list shows its last `SHOWN` entries, unless `--all`.
//! - With id: the run's frontmatter, status, and its events as a table; for a message still
//!   in `inbox/`, `queued` and its place among its machine's.
//! - `--cron`: the cron files and when each fires next (`daemon start` for `@reboot`).
//!
//! Without an id it also lists the active runs of decree projects below the project root,
//! or below the current folder when it is in no project (`examples/project/`, say).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use chrono::{DateTime, Local, Utc};
use colored::Colorize;
use serde_json::{json, Value};

use crate::attention;
use crate::cli::Format;
use crate::commands::check::{md_files, Project};
use crate::commands::dismiss;
use crate::commands::print_json;
use crate::commands::process::context;
use crate::cron;
use crate::error::DecreeError;
use crate::events::{current_state, strings, text, waiting_attempt, Event};
use crate::interpreter::recover::RunStatus;
use crate::interpreter::Context;
use crate::layout::{ATTENTION_DIR, DECREE_DIR, INBOX_DIR, RUNS_DIR};
use crate::layout::{DISMISSED_FILE, MESSAGE_FILE};
use crate::machine::FAILED;
use crate::message::{is_queued, run_ids, Message};
use crate::runtime::Running;

/// How deep below a folder `decree status` looks for nested projects.
const NESTED_DEPTH: usize = 4;

/// Folders never searched for nested projects: dependencies and build output.
const SKIPPED: [&str; 4] = ["node_modules", "target", "vendor", "dist"];

/// How many entries each list in the overview shows without `--all`.
const SHOWN: usize = 5;

/// Run `decree status` from `cwd`: in the project at or above it, else, without an id or
/// `--cron`, as a listing of the active runs of the projects below it.
pub fn run_from(
    cwd: &Path,
    root: Option<PathBuf>,
    id: Option<&str>,
    cron: bool,
    all: bool,
    format: Format,
) -> Result<(), DecreeError> {
    if let Some(root) = root {
        return run(&root, id, cron, all, format);
    }
    if id.is_some() || cron || format == Format::Json {
        return Err(DecreeError::NoProject);
    }
    let nested = nested_projects(cwd)?;
    if nested.is_empty() {
        return Err(DecreeError::NoProject);
    }
    println!(
        "No .decree/ here; {} decree project(s) below.",
        nested.len()
    );
    print_nested(cwd, &nested)
}

/// Run `decree status`.
pub fn run(
    project_root: &Path,
    id: Option<&str>,
    cron: bool,
    all: bool,
    format: Format,
) -> Result<(), DecreeError> {
    if cron {
        return show_cron(project_root, format);
    }
    let project = Project::load(project_root)?;
    let ctx = context(project_root, &project, Arc::new(AtomicBool::new(false)));
    let Some(name) = id else {
        return overview(&ctx, &project, all, format);
    };
    // Looked for in the inbox first: a message claimed meanwhile has its run by now.
    if let Some(queued) = Queued::find(&ctx, &project.decree_dir, name)? {
        return queued.show(format);
    }
    match format {
        Format::Text => show_run(&ctx, name),
        Format::Json => run_json(&ctx, name),
    }
}

/// A message in `inbox/` that no run has claimed yet.
struct Queued {
    id: String,
    message: Message,
    machine: String,
    /// Its place among the queued messages of its machine, the next to run being 1.
    position: usize,
    /// A file in `.decree/attention/` holds its machine: it will not run until the file goes.
    held: bool,
}

impl Queued {
    /// The queued message `id`; `None` when there is none, or it is a reply, which answers a
    /// run and becomes none.
    fn find(ctx: &Context, decree_dir: &Path, id: &str) -> Result<Option<Queued>, DecreeError> {
        let file = format!("{id}.md");
        if !is_queued(decree_dir, &file) {
            return Ok(None);
        }
        let inbox = decree_dir.join(INBOX_DIR);
        let Ok(message) = Message::read(&inbox.join(&file)) else {
            return Ok(None);
        };
        if message.frontmatter.contains_key("to") {
            return Ok(None);
        }
        let machine = message.machine().unwrap_or_default().to_string();
        let mut position = 1;
        for other in md_files(&inbox)?.iter().take_while(|f| **f < file) {
            // One claimed meanwhile is ahead no more.
            let ahead = Message::read(&inbox.join(other)).is_ok_and(|m| {
                !m.frontmatter.contains_key("to") && m.machine().unwrap_or_default() == machine
            });
            position += usize::from(ahead);
        }
        let held = held(ctx, &attention::holds(ctx)?, &machine);
        Ok(Some(Queued {
            id: id.to_string(),
            message,
            machine,
            position,
            held,
        }))
    }

    /// Print it as a run is, with the status `queued`, no state and no events.
    fn show(&self, format: Format) -> Result<(), DecreeError> {
        if format == Format::Json {
            return print_json(&json!({
                "id": self.id,
                "machine": self.machine,
                "status": QUEUED,
                "state": null,
                "events": [],
                "position": self.position,
                "held": self.held,
            }));
        }
        println!("{} {}", "Message".bold(), self.id);
        println!("  machine: {}", self.machine);
        println!(
            "  status: {QUEUED}, number {} of `{}`'s messages in {DECREE_DIR}/{INBOX_DIR}/",
            self.position, self.machine
        );
        if self.held {
            println!("  held by a file in {DECREE_DIR}/{ATTENTION_DIR}/ until it goes");
        }
        print_frontmatter(&self.message)
    }
}

/// The status of a message no run has claimed yet.
const QUEUED: &str = "queued";

/// Whether the files in `.decree/attention/` hold `machine`: its runs and messages wait.
fn held(ctx: &Context, holds: &attention::Holds, machine: &str) -> bool {
    !holds.all.is_empty()
        || holds
            .keys
            .contains_key(&crate::interpreter::child::slot_of(ctx, machine).0)
}

fn print_frontmatter(message: &Message) -> Result<(), DecreeError> {
    println!("{}", "Frontmatter:".bold());
    let yaml = serde_norway::to_string(&message.frontmatter)?;
    for line in yaml.lines() {
        println!("  {line}");
    }
    Ok(())
}

fn no_run(id: &str) -> DecreeError {
    DecreeError::Other(format!("no run {id} in {DECREE_DIR}/{RUNS_DIR}/"))
}

/// The group `decree status` counts the runs `decree cancel` ended in.
const CANCELLED: &str = "cancelled";

/// The group `decree status` counts the failed runs `decree dismiss` marked in.
const DISMISSED: &str = "dismissed";

/// One run, as the overview lists it.
struct Row {
    id: String,
    machine: String,
    state: String,
    detail: Option<Detail>,
    /// A `waiting` or `pending` run whose machine a file in `.decree/attention/` holds: it
    /// will not move until the file goes.
    held: bool,
}

/// What the overview says about a run beyond its id, machine and state.
enum Detail {
    /// An `active` run's script running now.
    Running(Running),
    /// A `waiting` run's last event, a `waiting` event.
    Wait(Event),
    /// An `interrupted` run, or one finished in `failed`.
    Retry,
}

impl Row {
    /// The detail line under the run, as text.
    fn detail_line(&self) -> Option<String> {
        let id = &self.id;
        self.detail.as_ref().map(|detail| match detail {
            Detail::Running(r) => running_line(id, r),
            Detail::Wait(last) => wait_line(last),
            Detail::Retry => retry_line(id),
        })
    }

    /// The run as JSON: `id`, `machine`, `state`, and `running`, `wait_id` and `options`,
    /// or `child`, where they apply.
    fn json(&self) -> Value {
        let mut out = json!({ "id": self.id, "machine": self.machine, "state": self.state });
        if self.held {
            out["held"] = json!(true);
        }
        match &self.detail {
            Some(Detail::Running(r)) => {
                out["running"] = json!({
                    "script": r.script,
                    "phase": r.phase,
                    "state": r.state,
                    "pid": r.pid,
                    "started_at": r.started_at,
                    "log": format!("{DECREE_DIR}/{RUNS_DIR}/{}/{}", self.id, r.log),
                });
            }
            Some(Detail::Wait(last)) => {
                let child = field(Some(last), "child");
                if let Some((attempt, _)) = waiting_attempt(std::slice::from_ref(last)) {
                    out["attempt"] = attempt.into();
                    out["retry_at"] = field(Some(last), "retry_at").into();
                } else if child.is_empty() {
                    out["wait_id"] = field(Some(last), "wait_id").into();
                    out["options"] = strings(last, "options").into();
                } else {
                    out["child"] = child.into();
                }
            }
            Some(Detail::Retry) | None => {}
        }
        out
    }
}

/// What stops the queue, then counts and lists of runs by status, then of queued messages;
/// every entry of each list with `all`.
fn overview(
    ctx: &Context,
    project: &Project,
    all: bool,
    format: Format,
) -> Result<(), DecreeError> {
    let mut groups: Vec<(RunStatus, Row)> = Vec::new();
    let mut finished: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    // The runs that cannot be read, each with why: listed, and the others still shown.
    let mut unreadable: Vec<(&String, String)> = Vec::new();
    // What the files in `.decree/attention/` hold: a held machine's runs and messages wait.
    let holds = attention::holds(ctx)?;
    let held = |machine: &str| held(ctx, &holds, machine);
    let ids = run_ids(&ctx.runs_dir())?;
    let retry = |_: &str| Detail::Retry;
    for id in &ids {
        // A finished run: its last line, `run_finished`, names its machine and final state.
        if let Ok(Some(last)) = ctx.run_finished(id) {
            let state = field(Some(&last), "state").to_string();
            // A run `decree cancel` ended is in `failed`, but counted apart: nobody needs to
            // look at it.
            let group = if crate::events::cancelled(&last) {
                CANCELLED.to_string()
            } else if state == FAILED && ctx.runs_dir().join(id).join(DISMISSED_FILE).exists() {
                DISMISSED.to_string()
            } else {
                state.clone()
            };
            let row = Row {
                id: id.clone(),
                machine: field(Some(&last), "machine").to_string(),
                detail: (group == FAILED).then(|| retry(id)),
                state,
                held: false,
            };
            finished.entry(group).or_default().push(row);
            continue;
        }
        let (status, events) = match ctx.status_of(id) {
            Ok(read) => read,
            Err(e) => {
                unreadable.push((id, e.to_string()));
                continue;
            }
        };
        let state = current_state(&events).unwrap_or("-").to_string();
        let run_dir = ctx.runs_dir().join(id);
        let detail = match status {
            RunStatus::Active => Running::read(&run_dir)?.map(Detail::Running),
            RunStatus::Waiting => events.last().cloned().map(Detail::Wait),
            RunStatus::Interrupted => Some(retry(id)),
            RunStatus::Finished if state == FAILED => Some(retry(id)),
            RunStatus::Finished | RunStatus::Pending => None,
        };
        let machine = field(events.first(), "machine").to_string();
        let row = Row {
            held: matches!(status, RunStatus::Waiting | RunStatus::Pending) && held(&machine),
            id: id.clone(),
            machine,
            state: state.clone(),
            detail,
        };
        match status {
            RunStatus::Finished => finished.entry(state).or_default().push(row),
            _ => groups.push((status, row)),
        }
    }

    let inbox_dir = project.decree_dir.join(INBOX_DIR);
    let inbox = md_files(&inbox_dir)?;
    // The queued messages a hold keeps there: for a held machine, or replies to its runs.
    let held_inbox: Vec<&String> = inbox
        .iter()
        .filter(|file| {
            let Ok(message) = crate::message::Message::read(&inbox_dir.join(file)) else {
                return !holds.all.is_empty();
            };
            let machine = match message.text("to") {
                Some(to) => crate::reply::target_run(&ctx.runs_dir(), to).and_then(|run| {
                    ctx.events(&run)
                        .ok()
                        .and_then(|e| e.first().map(|e| field(Some(e), "machine").to_string()))
                }),
                None => message.machine().map(String::from),
            };
            machine.map_or(!holds.all.is_empty(), |m| held(&m))
        })
        .collect();
    // Each machine with a `queue` bound: how many of its messages wait, against it
    // (docs/reference/machines.md, Concurrency).
    let waiting = crate::admission::waiting(&project.decree_dir)?;
    let bounded: BTreeMap<&str, (usize, usize)> = project
        .machines
        .values()
        .filter_map(|m| {
            let n = m.queue_bound()?;
            Some((m.id.as_str(), (waiting.get(&m.id).copied().unwrap_or(0), n)))
        })
        .collect();
    // The files that hold the queue first, each group by name.
    let mut attention = attention::list(&ctx.project_root)?;
    attention.sort_by_key(|e| !e.holds());
    let unfinished = [
        RunStatus::Active,
        RunStatus::Waiting,
        RunStatus::Pending,
        RunStatus::Interrupted,
    ];
    let of = |status: RunStatus| -> Vec<&Row> {
        groups
            .iter()
            .filter(|(s, _)| *s == status)
            .map(|(_, row)| row)
            .collect()
    };
    // How many runs of each machine execute now, against its `concurrency`
    // (docs/reference/machines.md, Concurrency): one slot per active run.
    let mut executing: BTreeMap<&str, usize> = BTreeMap::new();
    for row in of(RunStatus::Active) {
        *executing.entry(row.machine.as_str()).or_default() += 1;
    }
    let limit = |machine: &str| {
        project
            .machines
            .get(machine)
            .map_or(1, crate::machine::LoadedMachine::concurrency)
    };
    // A machine in a `concurrency_group` shares the group's slots: its limit is the group's,
    // and what counts against it is every run of the group.
    let group_of = |machine: &str| {
        project
            .machines
            .get(machine)
            .and_then(|m| m.concurrency_group.clone())
    };
    let mut in_group: BTreeMap<String, usize> = BTreeMap::new();
    for (m, n) in &executing {
        if let Some(g) = group_of(m) {
            *in_group.entry(g).or_default() += n;
        }
    }
    let entry = |m: &str, n: usize| match group_of(m) {
        Some(g) => {
            json!({ "running": n, "limit": limit(m), "group": g, "group_running": in_group[&g] })
        }
        None => json!({ "running": n, "limit": limit(m) }),
    };
    if format == Format::Json {
        let mut counts = json!({ "total": ids.len() });
        let mut runs = json!({});
        for status in unfinished {
            let rows = of(status);
            counts[status.as_str()] = rows.len().into();
            runs[status.as_str()] = rows.iter().map(|r| r.json()).collect::<Vec<_>>().into();
        }
        counts["unreadable"] = unreadable.len().into();
        runs["unreadable"] = unreadable
            .iter()
            .map(|(id, why)| json!({ "id": id, "error": why }))
            .collect::<Vec<_>>()
            .into();
        counts["finished"] = finished.values().map(Vec::len).sum::<usize>().into();
        runs["finished"] = finished
            .iter()
            .map(|(state, rows)| (state.clone(), rows.iter().map(Row::json).collect()))
            .collect::<serde_json::Map<String, Value>>()
            .into();
        let mut out = json!({
            "attention": attention.iter().map(attention::Entry::json).collect::<Vec<_>>(),
            "counts": counts,
            "runs": runs,
            "queued": {
                "inbox": inbox,
                "held": held_inbox,
                "bounded": bounded
                    .iter()
                    .map(|(m, (w, n))| (m.to_string(), json!({ "waiting": w, "queue": n })))
                    .collect::<serde_json::Map<String, Value>>(),
            },
            "executing": executing
                .iter()
                .map(|(m, n)| (m.to_string(), entry(m, *n)))
                .collect::<serde_json::Map<String, Value>>(),
        });
        let nested: Vec<Value> = nested_projects(&ctx.project_root)?
            .into_iter()
            .filter(|n| !n.active.is_empty())
            .map(|n| {
                json!({
                    "path": relative(&ctx.project_root, &n.root),
                    "active": n.active.iter().map(Row::json).collect::<Vec<_>>(),
                })
            })
            .collect();
        if !nested.is_empty() {
            out["nested"] = nested.into();
        }
        return print_json(&out);
    }

    if !attention.is_empty() {
        println!(
            "{} {DECREE_DIR}/{ATTENTION_DIR}/: {} file(s)",
            "Attention:".bold(),
            attention.len()
        );
    }
    for entry in &attention {
        println!("  {}", entry.summary(ctx));
    }
    println!("{} {}", "Runs:".bold(), ids.len());
    for status in unfinished {
        let rows = of(status);
        if !rows.is_empty() {
            println!("  {}: {}", status.as_str(), rows.len());
            print_rows(&shown(&rows, all, "    "), "    ");
        }
        if status == RunStatus::Active && !executing.is_empty() {
            let each: Vec<String> = executing
                .iter()
                .map(|(m, n)| match group_of(m) {
                    Some(g) => format!("{m} {n} (group {g} {}/{})", in_group[&g], limit(m)),
                    None => format!("{m} {n}/{}", limit(m)),
                })
                .collect();
            println!("    by machine: {}", each.join(", "));
        }
    }
    if !unreadable.is_empty() {
        println!("  unreadable: {}", unreadable.len());
        for (id, why) in &unreadable {
            println!("    {}  {why}", id.dimmed());
        }
    }
    let total: usize = finished.values().map(Vec::len).sum();
    if total > 0 {
        println!("  {}: {total}", RunStatus::Finished.as_str());
    }
    for (state, rows) in &finished {
        println!("    {state}: {}", rows.len());
        if all || state == FAILED {
            print_rows(
                &shown(&rows.iter().collect::<Vec<_>>(), all, "      "),
                "      ",
            );
        }
    }

    println!("{}", "Queued:".bold());
    for (label, files) in [(format!("{INBOX_DIR}/: {}", inbox.len()), &inbox)] {
        println!("  {label}");
        if !bounded.is_empty() {
            let each: Vec<String> = bounded
                .iter()
                .map(|(m, (w, n))| format!("{m} {w}/{n}"))
                .collect();
            println!("    bounded: {}", each.join(", "));
        }
        // The next to run come first.
        let more = if all {
            0
        } else {
            files.len().saturating_sub(SHOWN)
        };
        for file in &files[..files.len() - more] {
            println!("    {file}");
        }
        if more > 0 {
            println!("    … {more} more; `decree status --all` lists them");
        }
    }
    let nested = nested_projects(&ctx.project_root)?;
    if nested.iter().any(|n| !n.active.is_empty()) {
        println!("{}", "Nested projects:".bold());
        print_nested(&ctx.project_root, &nested)?;
    }
    Ok(())
}

/// A decree project below another folder, and its active runs.
struct Nested {
    root: PathBuf,
    active: Vec<Row>,
    /// Why its machines could not be read, when they could not.
    problem: Option<String>,
}

/// The decree projects below `dir`, not `dir` itself, at most `NESTED_DEPTH` folders down,
/// in path order. Hidden folders and those in `SKIPPED` are not searched.
fn nested_projects(dir: &Path) -> Result<Vec<Nested>, DecreeError> {
    let mut roots = Vec::new();
    find_projects(dir, NESTED_DEPTH, &mut roots);
    roots.sort();
    roots
        .into_iter()
        .map(|root| {
            Ok(match active_rows(&root) {
                Ok(active) => Nested {
                    root,
                    active,
                    problem: None,
                },
                Err(e) => Nested {
                    root,
                    active: Vec::new(),
                    problem: Some(e.to_string()),
                },
            })
        })
        .collect()
}

fn find_projects(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // A symlink is not followed, so a loop cannot be.
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if !is_dir || name.starts_with('.') || SKIPPED.contains(&name.as_ref()) {
            continue;
        }
        let path = entry.path();
        if path.join(DECREE_DIR).is_dir() {
            out.push(path.clone());
        }
        find_projects(&path, depth - 1, out);
    }
}

/// The `active` runs of the project at `root`, each with the script it runs now.
fn active_rows(root: &Path) -> Result<Vec<Row>, DecreeError> {
    let project = Project::load(root)?;
    let ctx = context(root, &project, Arc::new(AtomicBool::new(false)));
    let mut rows = Vec::new();
    for id in run_ids(&ctx.runs_dir())? {
        if matches!(ctx.run_finished(&id), Ok(Some(_))) {
            continue;
        }
        let Ok((status, events)) = ctx.status_of(&id) else {
            continue;
        };
        if status != RunStatus::Active {
            continue;
        }
        rows.push(Row {
            machine: field(events.first(), "machine").to_string(),
            state: current_state(&events).unwrap_or("-").to_string(),
            detail: Running::read(&ctx.runs_dir().join(&id))?.map(Detail::Running),
            id,
            held: false,
        });
    }
    Ok(rows)
}

/// Each nested project, relative to `base`, with its active runs.
fn print_nested(base: &Path, nested: &[Nested]) -> Result<(), DecreeError> {
    for n in nested {
        let path = relative(base, &n.root);
        match &n.problem {
            Some(problem) => println!("  {path}/: cannot read: {problem}"),
            None => {
                println!("  {path}/: active: {}", n.active.len());
                print_rows(&n.active.iter().collect::<Vec<_>>(), "    ");
            }
        }
    }
    Ok(())
}

/// `path` relative to `base`, as `/`-separated text.
fn relative(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// The last `SHOWN` of `rows`, the latest runs, or all of them with `all`; says at `indent`
/// how many earlier ones it leaves out.
fn shown<'r>(rows: &[&'r Row], all: bool, indent: &str) -> Vec<&'r Row> {
    let earlier = if all {
        0
    } else {
        rows.len().saturating_sub(SHOWN)
    };
    if earlier > 0 {
        println!("{indent}… {earlier} earlier; `decree status --all` lists them");
    }
    rows[earlier..].to_vec()
}

fn print_rows(rows: &[&Row], indent: &str) {
    for row in rows {
        println!(
            "{indent}{}  {}  `{}`",
            row.id.dimmed(),
            row.machine,
            row.state
        );
        if let Some(detail) = row.detail_line() {
            println!("{indent}  {detail}");
        }
    }
}

/// The command that continues an `interrupted` or `failed` run.
fn retry_line(id: &str) -> String {
    format!("continue with `decree retry {id}`")
}

/// The script an `active` run is running now: name, pid, how long, and log path.
fn running_line(id: &str, r: &Running) -> String {
    let elapsed = DateTime::parse_from_rfc3339(&r.started_at)
        .map(|t| {
            (Utc::now() - t.with_timezone(&Utc))
                .num_milliseconds()
                .max(0) as u64
        })
        .map_or_else(|_| "?".to_string(), duration);
    format!(
        "running {} ({} of `{}`), pid {}, for {elapsed}, log {DECREE_DIR}/{RUNS_DIR}/{id}/{}",
        r.script, r.phase, r.state, r.pid, r.log
    )
}

/// The wait of a `waiting` run, from its last event: its wait id and options, the child run
/// it waits for, or its script's next attempt.
fn wait_line(last: &Event) -> String {
    let child = field(Some(last), "child");
    if !child.is_empty() {
        return format!("waiting for child run {child}");
    }
    if let Some((attempt, at)) = waiting_attempt(std::slice::from_ref(last)) {
        let at = at.with_timezone(&Local);
        return format!(
            "attempt {attempt} at {} (in {})",
            at.format("%Y-%m-%d %H:%M:%S"),
            countdown(at)
        );
    }
    format!(
        "wait id {}, options: {}",
        field(Some(last), "wait_id"),
        strings(last, "options").join(", ")
    )
}

/// One run as JSON: its id, machine, derived status and current state, and its events as
/// parsed objects. An unknown id is an error, as in text.
fn run_json(ctx: &Context, id: &str) -> Result<(), DecreeError> {
    let run_dir = ctx.runs_dir().join(id);
    if id.is_empty() || id.contains('/') || !run_dir.is_dir() {
        return Err(no_run(id));
    }
    let (status, events) = ctx.status_of(id)?;
    let mut out = json!({
        "id": id,
        "machine": field(events.first(), "machine"),
        "status": status.as_str(),
        "state": current_state(&events),
        "events": events,
    });
    if let Some(dismissed) = dismiss::read(&run_dir) {
        out["dismissed"] = dismissed;
    }
    print_json(&out)
}

/// One run: frontmatter, status, and the events as a table.
fn show_run(ctx: &Context, id: &str) -> Result<(), DecreeError> {
    let run_dir = ctx.runs_dir().join(id);
    if id.is_empty() || id.contains('/') || !run_dir.is_dir() {
        return Err(no_run(id));
    }
    let (status, events) = ctx.status_of(id)?;
    println!("{} {id}", "Run".bold());
    println!("  machine: {}", field(events.first(), "machine"));
    let state = current_state(&events).unwrap_or("-");
    println!("  status: {} in `{state}`", status.as_str());
    if let Some(r) = Running::read(&run_dir)? {
        println!("  {}", running_line(id, &r));
    }
    if status == RunStatus::Waiting {
        if let Some(last) = events.last() {
            println!("  {}", wait_line(last));
        }
    }
    if let Some(dismissed) = dismiss::read(&run_dir) {
        let note = dismissed["note"]
            .as_str()
            .map_or(String::new(), |n| format!(": {n}"));
        let at = dismissed["at"].as_str().unwrap_or("-");
        println!("  dismissed at {at}{note}");
    }
    if status == RunStatus::Interrupted || (status == RunStatus::Finished && state == FAILED) {
        println!("  {}", retry_line(id));
    }

    match Message::read(&run_dir.join(MESSAGE_FILE)) {
        Ok(m) => print_frontmatter(&m)?,
        Err(e) => println!("{}\n  ({e})", "Frontmatter:".bold()),
    }

    println!("{}", "Events:".bold());
    println!("  {:<4} {:<12} {:<12} DETAIL", "SEQ", "TIME", "TYPE");
    for e in &events {
        let ts = field(Some(e), "ts");
        let time = ts.get(11..23).unwrap_or(ts);
        let kind = field(Some(e), "type");
        println!(
            "  {:<4} {:<12} {:<12} {}",
            e.get("seq").map_or_else(String::new, Value::to_string),
            time,
            kind,
            event_detail(kind, e)
        );
    }
    Ok(())
}

/// The DETAIL column for one event (docs/reference/runs.md, events.jsonl).
fn event_detail(kind: &str, e: &Event) -> String {
    let f = |key: &str| field(Some(e), key);
    let ms = |key: &str| e.get(key).and_then(Value::as_u64).map(duration);
    let mut out = match kind {
        "transition" => {
            let from = text(e, "from").unwrap_or("·");
            let mut s = format!("{from} --{}--> {} ({})", f("event"), f("to"), f("source"));
            if let Some(code) = e.get("exit_code").and_then(Value::as_i64) {
                s.push_str(&format!(", exit {code}"));
            }
            if let Some(version) = text(e, "decree_version") {
                s.push_str(&format!(", decree {version}"));
            }
            s
        }
        "script" => {
            let exit = e
                .get("exit_code")
                .and_then(Value::as_i64)
                .map_or_else(|| "killed".to_string(), |c| format!("exit {c}"));
            let mut s = format!(
                "{}/{} ({}, attempt {}) {exit} in {}",
                f("state"),
                f("script"),
                f("phase"),
                e.get("attempt").map_or_else(String::new, Value::to_string),
                ms("duration_ms").unwrap_or_default()
            );
            if e.get("timed_out") == Some(&Value::Bool(true)) {
                s.push_str(", timed out");
            }
            s.push_str(&format!(", log {}", f("log")));
            s
        }
        "decision" => {
            let mut s = format!("{}: {} → {}", f("state"), f("kind"), f("event"));
            match f("kind") {
                "model" => {
                    s.push_str(&format!(
                        " (router {}, run {}, pick {}",
                        f("router"),
                        f("child_run"),
                        f("pick")
                    ));
                    if let Some(c) = e.get("confidence").and_then(Value::as_f64) {
                        s.push_str(&format!(", confidence {c}"));
                    }
                    if let Some(d) = ms("duration_ms") {
                        s.push_str(&format!(", {d}"));
                    }
                    s.push(')');
                }
                "reply" => s.push_str(&format!(" (reply {})", f("reply"))),
                _ => {}
            }
            s
        }
        "waiting" => format!("{}: {}", f("state"), wait_line(e)),
        "received" => {
            let child = f("child");
            if let Some(attempt) = e.get("attempt") {
                format!("attempt {attempt} begins")
            } else if child.is_empty() {
                let mut s = format!("{} for {}", f("event"), f("wait_id"));
                if !f("file").is_empty() {
                    s.push_str(&format!(" (reply {})", f("file")));
                }
                if e.get("timed_out") == Some(&Value::Bool(true)) {
                    s.push_str(", timed out");
                }
                s
            } else {
                format!("child run {child} ended: {}", f("event"))
            }
        }
        "run_finished" => format!(
            "{} after {}",
            f("state"),
            ms("duration_ms").unwrap_or_default()
        ),
        "interrupted" => {
            let mut s = format!("{}: {}", f("state"), f("cause"));
            if !f("script").is_empty() {
                s.push_str(&format!(", script {}", f("script")));
            }
            s
        }
        _ => String::new(),
    };
    for key in ["invalid_event", "error", "reason", "router_error"] {
        if !f(key).is_empty() {
            out.push_str(&format!(", {key}: {}", f(key)));
        }
    }
    if e.contains_key("exit_failures") {
        out.push_str(&format!(
            ", exit_failures: {}",
            strings(e, "exit_failures").join(", ")
        ));
    }
    out
}

/// `--cron`: each cron file, its schedule and machine, and when it fires next: a time, or
/// `daemon start` for `@reboot` (docs/reference/messages.md, Cron files).
fn show_cron(project_root: &Path, format: Format) -> Result<(), DecreeError> {
    let files = cron::scan_cron_files(project_root)?;
    if format == Format::Json {
        let rows: Vec<Value> = files.iter().map(cron_json).collect();
        return print_json(&json!({ "cron": rows }));
    }
    if files.is_empty() {
        println!("No cron files.");
        return Ok(());
    }
    println!(
        "{:<32}{:<19}{:<16}NEXT RUN",
        "CRON FILE", "SCHEDULE", "MACHINE"
    );
    for cf in &files {
        let machine = cf.machine().unwrap_or("\u{2014}");
        let next = match &cf.when {
            cron::When::DaemonStart => "daemon start".to_string(),
            cron::When::Schedule(schedule) => schedule.upcoming(Local).next().map_or_else(
                || "\u{2014}".to_string(),
                |t| format!("{} (in {})", t.format("%Y-%m-%d %H:%M"), countdown(t)),
            ),
        };
        println!(
            "{:<32}{:<19}{:<16}{next}",
            cf.filename, cf.cron_expr, machine
        );
    }
    Ok(())
}

/// One cron file in `status --cron --format json`: `next` is null for `@reboot`, which
/// has `at_daemon_start: true` instead.
fn cron_json(cf: &cron::CronFile) -> Value {
    let (next, at_daemon_start) = match &cf.when {
        cron::When::DaemonStart => (None, true),
        cron::When::Schedule(schedule) => (
            schedule.upcoming(Local).next().map(|t| {
                t.with_timezone(&Utc)
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            }),
            false,
        ),
    };
    json!({
        "file": cf.filename,
        "cron": cf.cron_expr,
        "machine": cf.machine(),
        "next": next,
        "at_daemon_start": at_daemon_start,
    })
}

/// Time left until `t`: "30s", "5m", "2h", "3d".
fn countdown(t: DateTime<Local>) -> String {
    let secs = (t - Local::now()).num_seconds().max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// A duration in milliseconds: "850ms", "4.2s", "3m 04s", "1h 02m".
fn duration(ms: u64) -> String {
    let secs = ms / 1000;
    match ms {
        0..1000 => format!("{ms}ms"),
        1000..60_000 => format!("{}.{}s", secs, (ms % 1000) / 100),
        60_000..3_600_000 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60),
    }
}

/// String field `key` of `e`, or empty.
fn field<'e>(e: Option<&'e Event>, key: &str) -> &'e str {
    e.and_then(|e| text(e, key)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(v: Value) -> Event {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn test_duration() {
        assert_eq!(duration(850), "850ms");
        assert_eq!(duration(4_230), "4.2s");
        assert_eq!(duration(184_000), "3m 04s");
        assert_eq!(duration(3_720_000), "1h 02m");
    }

    #[test]
    fn test_countdown() {
        let now = Local::now();
        assert_eq!(countdown(now + chrono::Duration::seconds(90)), "1m");
        assert_eq!(countdown(now + chrono::Duration::seconds(3700)), "1h");
        assert_eq!(countdown(now + chrono::Duration::seconds(86500)), "1d");
        assert!(countdown(now + chrono::Duration::seconds(30)).ends_with('s'));
    }

    #[test]
    fn test_event_detail_per_type() {
        let cases = [
            (
                json!({"type": "transition", "from": null, "event": "claimed", "to": "work",
                       "source": "claim", "exit_code": null}),
                "· --claimed--> work (claim)",
            ),
            (
                json!({"type": "transition", "from": null, "event": "claimed", "to": "work",
                       "source": "claim", "exit_code": null, "decree_version": "0.5.0-beta.11"}),
                "· --claimed--> work (claim), decree 0.5.0-beta.11",
            ),
            (
                json!({"type": "transition", "from": "work", "event": "retry", "to": "work",
                       "source": "retry", "exit_code": null, "run_attempt": 2,
                       "decree_version": "0.5.0-beta.11"}),
                "work --retry--> work (retry), decree 0.5.0-beta.11",
            ),
            (
                json!({"type": "script", "state": "work", "phase": "invoke", "script": "build",
                       "attempt": 2, "duration_ms": 4230, "exit_code": 0, "log": "0002-work-build.log"}),
                "work/build (invoke, attempt 2) exit 0 in 4.2s, log 0002-work-build.log",
            ),
            (
                json!({"type": "decision", "state": "route", "kind": "model", "event": "fix",
                       "router": "router", "child_run": "c1", "pick": "fix",
                       "confidence": 0.9, "duration_ms": 1500, "reason": "tests fail"}),
                "route: model → fix (router router, run c1, pick fix, confidence 0.9, 1.5s), reason: tests fail",
            ),
            (
                json!({"type": "waiting", "state": "approval", "wait_id": "r.w3",
                       "options": ["approve", "reject"]}),
                "approval: wait id r.w3, options: approve, reject",
            ),
            (
                json!({"type": "received", "wait_id": "r.w3", "event": "approve", "file": "x.md"}),
                "approve for r.w3 (reply x.md)",
            ),
            (
                json!({"type": "interrupted", "state": "work", "cause": "signal", "script": "build"}),
                "work: signal, script build",
            ),
        ];
        for (e, want) in cases {
            let e = event(e);
            assert_eq!(event_detail(field(Some(&e), "type"), &e), want);
        }
    }

    #[test]
    fn test_running_line_names_script_pid_elapsed_and_log() {
        let r = Running {
            pid: 4242,
            state: "work".into(),
            phase: "invoke".into(),
            script: "build".into(),
            started_at: crate::events::timestamp(Utc::now() - chrono::Duration::seconds(3)),
            log: "0001-work-build.log".into(),
        };
        let line = running_line("r1", &r);
        assert!(
            line.starts_with("running build (invoke of `work`), pid 4242, for 3."),
            "{line}"
        );
        assert!(line.ends_with(", log .decree/runs/r1/0001-work-build.log"));
    }
}
