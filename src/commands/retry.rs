//! `decree retry <id> [--state <s>] [--format <text|json>]` (docs/reference/cli.md, Retry):
//! make an `interrupted` or finished run `pending` again, in its own folder, keeping its
//! history. It appends a `transition` event with `source: "retry"` and mirrors `state`;
//! whichever `decree daemon` runs the run's machine then continues it, re-running root
//! `onentry` and the `onentry` of every ancestor of `<s>` and of `<s>`
//! (docs/reference/runs.md, step 1). A running daemon needs no restart, and `decree daemon
//! --once` continues it when none runs. decree never retries a run by itself.
//!
//! A retried child run redrives the parents that ended because of it (docs/reference/runs.md,
//! Sub-machines): each waits on it again in its invoking state, as AWS Step Functions'
//! `RedriveExecution` and Argo Workflows' `retry` re-run a failed node's parents.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde_json::json;

use crate::attention;
use crate::cli::Format;
use crate::commands::check::Project;
use crate::commands::print_json;
use crate::commands::process::context;
use crate::error::DecreeError;
use crate::events::{
    cancelled, current_state, first_text, is_transition, is_type, run_attempt, text,
    waiting_attempt, Event, EventLog,
};
use crate::interpreter::recover::{mirror_state, RunStatus};
use crate::interpreter::Context;
use crate::layout::{DECREE_DIR, DISMISSED_FILE, MESSAGE_FILE};
use crate::machine::Invoke;
use crate::message::{is_valid_id, Message, RunLock};

/// Run `decree retry`: make run `id` `pending` (`retry`) and print where it continues, and
/// each parent run it redrove.
pub fn run(
    project_root: &Path,
    id: &str,
    state: Option<&str>,
    format: Format,
) -> Result<(), DecreeError> {
    let project = Project::load(project_root)?;
    let retried = retry(project_root, &project, id, state)?;
    if format == Format::Json {
        let redriven: Vec<&str> = retried.redriven.iter().map(|r| r.id.as_str()).collect();
        return print_json(&json!({
            "id": id,
            "state": retried.state,
            "redriven": redriven,
        }));
    }
    println!(
        "run {id} continues in `{}`: a running `decree daemon` continues it, or run \
         `decree daemon --once`",
        retried.state
    );
    for r in &retried.redriven {
        println!("run {} waits again in `{}` for {}", r.id, r.state, r.child);
    }
    Ok(())
}

/// What `retry` did.
#[derive(Debug)]
pub(crate) struct Retried {
    /// The state the retried run continues in.
    pub(crate) state: String,
    /// The parent runs it redrove, nearest first.
    pub(crate) redriven: Vec<Redriven>,
}

/// A parent run that ended because of its child's result, and waits on that child again.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Redriven {
    /// The parent run.
    pub(crate) id: String,
    /// Its invoking state, where it waits again.
    pub(crate) state: String,
    /// The child run it waits on.
    pub(crate) child: String,
}

/// Make run `id` `pending` in `state`, by default the state it was in (for a finished run,
/// the state it last left): the one function `decree retry` and the socket's `retry`
/// share. Each run above it that ended because of it (`ended_with`) is redriven: it waits on
/// its child again, in its invoking state. Returns the state `id` continues in, and the runs
/// redriven.
pub(crate) fn retry(
    project_root: &Path,
    project: &Project,
    id: &str,
    state: Option<&str>,
) -> Result<Retried, DecreeError> {
    let ctx = context(project_root, project, Arc::new(AtomicBool::new(false)));
    let run_dir = ctx.runs_dir().join(id);
    if !is_valid_id(id) || !run_dir.is_dir() {
        return Err(DecreeError::MessageNotFound(id.to_string()));
    }
    // Hold the lock while writing, so no process steps the run meanwhile; a daemon sees it
    // `active` until the lock drops, then `pending`.
    let Some(_lock) = RunLock::acquire(&run_dir)? else {
        return Err(refuse(id, RunStatus::Active));
    };
    let events = ctx.events(id)?;
    let machine_name = first_text(&events, "machine").unwrap_or_default();
    let Some(machine) = project.machines.get(machine_name) else {
        return Err(DecreeError::Other(format!(
            "run {id}: machine `{machine_name}` is not loaded; it cannot be continued"
        )));
    };
    // This process holds the lock, so no other is stepping the run.
    let status = ctx.status(machine, &events, false);
    match status {
        RunStatus::Interrupted | RunStatus::Finished => {}
        RunStatus::Waiting if waiting_attempt(&events).is_some() => {
            return Err(DecreeError::Other(format!(
                "run {id} is waiting out its script's `backoff`, not interrupted: its next attempt \
                 runs by itself; `decree status {id}` says when, and `decree cancel {id}` ends it"
            )))
        }
        RunStatus::Waiting => {
            return Err(DecreeError::Other(format!(
                "run {id} is waiting for a reply, not interrupted; answer it with `decree reply`, \
                 or end it with `decree cancel {id}`"
            )))
        }
        RunStatus::Pending | RunStatus::Active => return Err(refuse(id, status)),
    }

    let from = current_state(&events);
    let target = match (state, status) {
        (Some(s), _) => s.to_string(),
        (None, RunStatus::Finished) => last_from(&events).ok_or_else(|| {
            DecreeError::Other(format!(
                "run {id} never left a state; name one with --state"
            ))
        })?,
        (None, _) => from
            .ok_or_else(|| {
                DecreeError::Other(format!("run {id} has no state; name one with --state"))
            })?
            .to_string(),
    };
    let atomic = machine.find(&target).is_some_and(|n| {
        let node = &machine.nodes[n];
        node.children.is_empty() && !node.is_final
    });
    if !atomic {
        return Err(DecreeError::Other(format!(
            "`{target}` is not an atomic state of machine `{machine_name}`"
        )));
    }

    // Find every parent to redrive, and lock each, before writing anything: a parent that
    // cannot be locked refuses the whole retry.
    let parents = redrives(&ctx, id)?;

    append_retry(&run_dir, id, &events, from, &target)?;
    // A finished run is open again (docs/reference/messages.md, Open runs). After the event,
    // not before: a pass that read the log still ending in `run_finished` would drop it.
    crate::open::record(&ctx.project_root.join(DECREE_DIR), id)?;
    attention::release(&ctx, id)?;
    let mut redriven = Vec::new();
    for (_lock, parent) in &parents {
        redrive(&ctx, parent)?;
        redriven.push(parent.redriven.clone());
    }
    // The retried run's file, then each redriven parent's, which waits on a child now.
    attention::record(&ctx, id)?;
    Ok(Retried {
        state: target,
        redriven,
    })
}

/// Append the `retry` transition to run `id`'s log, from `from` to `target`, and mirror
/// `target`.
fn append_retry(
    run_dir: &Path,
    id: &str,
    events: &[Event],
    from: Option<&str>,
    target: &str,
) -> Result<(), DecreeError> {
    let machine_name = first_text(events, "machine").unwrap_or_default();
    let trigger = first_text(events, "trigger").unwrap_or_default();
    // It is no longer a failure someone dealt with; if it fails again, that is news.
    let dismissed = run_dir.join(DISMISSED_FILE);
    match std::fs::remove_file(&dismissed) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(crate::interpreter::io_err(&dismissed)(e).into())
        }
        _ => {}
    }
    let mut log = EventLog::open(run_dir, id, machine_name, trigger)?;
    log.append(
        "transition",
        json!({
            "from": from,
            "event": "retry",
            "to": target,
            "source": "retry",
            "exit_code": null,
            "run_attempt": run_attempt(events) + 1,
        }),
    )?;
    mirror_state(&run_dir.join(MESSAGE_FILE), target)?;
    Ok(())
}

/// A parent run to redrive: what it waits on again, its log, and its message's optional
/// `machine: { message }` file.
struct Redrive {
    redriven: Redriven,
    events: Vec<Event>,
    message: Option<String>,
}

/// The runs above `id` that ended because of the run below them, nearest first, each
/// locked: the parent of `id` if it ended because of `id`, then its parent if it ended
/// because of that parent, and so on. The walk stops at the first run that did not.
fn redrives(ctx: &Context, id: &str) -> Result<Vec<(RunLock, Redrive)>, DecreeError> {
    let mut found: Vec<(RunLock, Redrive)> = Vec::new();
    let mut child = id.to_string();
    let mut seen = std::collections::HashSet::from([id.to_string()]);
    while let Some(parent) = parent_of(ctx, &child) {
        if !seen.insert(parent.clone()) || !ended_because(ctx, &parent, &child)? {
            break;
        }
        let run_dir = ctx.runs_dir().join(&parent);
        let Some(lock) = RunLock::acquire(&run_dir)? else {
            return Err(DecreeError::Other(format!(
                "run {parent}, which ended because of run {child}, is active; retry {id} \
                 once it is not"
            )));
        };
        // Read again under the lock: nothing else can append now.
        let events = ctx.events(&parent)?;
        let Some(ended) = ended_with(&events, &child) else {
            break;
        };
        if !invokes_machine(ctx, &events, &ended) {
            break;
        }
        found.push((
            lock,
            Redrive {
                redriven: Redriven {
                    id: parent.clone(),
                    state: ended.state,
                    child: child.clone(),
                },
                events,
                message: ended.message,
            },
        ));
        child = parent;
    }
    Ok(found)
}

/// The run that invoked run `id`: its message's `parent`, when its `trigger` is `invoke`.
fn parent_of(ctx: &Context, id: &str) -> Option<String> {
    let message = Message::read(&ctx.runs_dir().join(id).join(MESSAGE_FILE)).ok()?;
    if message.text("trigger") != Some("invoke") {
        return None;
    }
    let parent = message.text("parent")?;
    (is_valid_id(parent) && ctx.runs_dir().join(parent).is_dir()).then(|| parent.to_string())
}

/// Whether run `parent`'s log ends because of child run `child`, read without its lock.
fn ended_because(ctx: &Context, parent: &str, child: &str) -> Result<bool, DecreeError> {
    let events = ctx.events(parent)?;
    Ok(ended_with(&events, child).is_some_and(|ended| invokes_machine(ctx, &events, &ended)))
}

/// Whether the run of `events` finished in a root final state of its loaded machine, and
/// `ended.state` is an atomic state of it with a `machine` invoke.
fn invokes_machine(ctx: &Context, events: &[Event], ended: &Ended) -> bool {
    let Some(machine) = ctx.run_machine(events) else {
        return false;
    };
    let is_final = machine
        .find(&ended.final_state)
        .is_some_and(|n| machine.is_root_final(n));
    let invokes = machine.find(&ended.state).is_some_and(|n| {
        let node = &machine.nodes[n];
        node.children.is_empty() && matches!(node.invoke, Some(Invoke::Machine(_)))
    });
    is_final && invokes
}

/// How a parent's log shows it ended because of its child's result.
#[derive(Debug, PartialEq)]
struct Ended {
    /// The invoking state, the transition's `from`.
    state: String,
    /// The final state it finished in, the transition's `to`.
    final_state: String,
    /// The `message` of its `waiting` event: a `machine: { message }` invoke's file.
    message: Option<String>,
}

/// Whether `events`, a parent run's log, end because of child run `child`'s result: it
/// waited on `child`, received its result, took it as its last `transition` (`source:
/// "machine"`, from the waiting state), and then finished, not cancelled. Only the scripts
/// of that transition (`onexit`, the final state's `onentry`) ran between. A run that went
/// on to another state after the result, ended for another reason, or was cancelled, did not.
fn ended_with(events: &[Event], child: &str) -> Option<Ended> {
    let (last, rest) = events.split_last()?;
    if !is_type(last, "run_finished") || cancelled(last) {
        return None;
    }
    let r = rest.iter().rposition(|e| is_type(e, "received"))?;
    let received = &rest[r];
    let after = &rest[r + 1..];
    let mut transitions = after.iter().filter(|e| is_transition(e));
    let (Some(taken), None) = (transitions.next(), transitions.next()) else {
        return None;
    };
    let only_scripts = after
        .iter()
        .all(|e| is_transition(e) || is_type(e, "script"));
    let waiting = rest[..r].last().filter(|e| is_type(e, "waiting"))?;
    let state = text(taken, "from")?;
    let matches = only_scripts
        && text(received, "child") == Some(child)
        && text(waiting, "child") == Some(child)
        && text(waiting, "state") == Some(state)
        && text(taken, "source") == Some("machine")
        && text(taken, "event") == text(received, "event");
    matches.then(|| Ended {
        state: state.to_string(),
        final_state: text(taken, "to").unwrap_or_default().to_string(),
        message: text(waiting, "message").map(String::from),
    })
}

/// Redrive parent run `r`, whose lock the caller holds: a `retry` transition back to its
/// invoking state, then a `waiting` event on its child, so it takes the child's result when
/// the child finishes. Its `hold` and attention file go, it is open again, and its
/// `message.md` mirrors the state.
fn redrive(ctx: &Context, r: &Redrive) -> Result<(), DecreeError> {
    let Redriven { id, state, child } = &r.redriven;
    let run_dir = ctx.runs_dir().join(id);
    append_retry(&run_dir, id, &r.events, current_state(&r.events), state)?;
    let machine_name = first_text(&r.events, "machine").unwrap_or_default();
    let trigger = first_text(&r.events, "trigger").unwrap_or_default();
    let mut log = EventLog::open(&run_dir, id, machine_name, trigger)?;
    let mut waiting = json!({ "state": state, "child": child });
    if let Some(file) = &r.message {
        waiting["message"] = json!(file);
    }
    log.append("waiting", waiting)?;
    crate::open::record(&ctx.project_root.join(DECREE_DIR), id)?;
    attention::release(ctx, id)?;
    Ok(())
}

/// The `from` of the last `transition` event that has one.
fn last_from(events: &[Event]) -> Option<String> {
    events
        .iter()
        .rev()
        .filter(|e| is_transition(e))
        .find_map(|e| text(e, "from"))
        .map(String::from)
}

fn refuse(id: &str, status: RunStatus) -> DecreeError {
    DecreeError::Other(format!(
        "run {id} is {}; only an interrupted or finished run can be retried",
        status.as_str()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn log(values: Vec<serde_json::Value>) -> Vec<Event> {
        values
            .into_iter()
            .map(|v| v.as_object().cloned().unwrap())
            .collect()
    }

    /// A parent that waited on `k` in `run`, took its `error` to `failed`, and finished.
    fn ended_by_k() -> Vec<serde_json::Value> {
        vec![
            json!({"type": "transition", "from": null, "to": "run", "source": "claim"}),
            json!({"type": "waiting", "state": "run", "child": "k"}),
            json!({"type": "received", "event": "error", "child": "k"}),
            json!({"type": "transition", "from": "run", "event": "error", "to": "failed", "source": "machine"}),
            json!({"type": "run_finished", "state": "failed"}),
        ]
    }

    #[test]
    fn test_ended_with_the_childs_result() {
        let ended = ended_with(&log(ended_by_k()), "k");
        assert_eq!(
            ended,
            Some(Ended {
                state: "run".into(),
                final_state: "failed".into(),
                message: None,
            })
        );
        assert_eq!(ended_with(&log(ended_by_k()), "other"), None);
    }

    #[test]
    fn test_ended_with_allows_the_transitions_own_scripts_and_keeps_the_message() {
        let mut events = ended_by_k();
        events[1]["message"] = json!("order.md");
        events.insert(
            3,
            json!({"type": "script", "phase": "onexit", "state": "run"}),
        );
        events.insert(
            5,
            json!({"type": "script", "phase": "onentry", "state": "failed"}),
        );
        let ended = ended_with(&log(events), "k").unwrap();
        assert_eq!(ended.message.as_deref(), Some("order.md"));
    }

    #[test]
    fn test_ended_with_is_none_when_the_parent_went_on() {
        let mut events = ended_by_k();
        events[3] = json!({"type": "transition", "from": "run", "event": "error", "to": "cleanup", "source": "machine"});
        events.insert(4, json!({"type": "transition", "from": "cleanup", "event": "done", "to": "failed", "source": "exit_code"}));
        assert_eq!(ended_with(&log(events), "k"), None);
    }

    #[test]
    fn test_ended_with_is_none_when_cancelled_unfinished_or_otherwise_ended() {
        let mut cancelled = ended_by_k();
        cancelled[4]["cancelled"] = json!(true);
        assert_eq!(ended_with(&log(cancelled), "k"), None);

        let mut waiting = ended_by_k();
        waiting.truncate(2);
        assert_eq!(ended_with(&log(waiting), "k"), None);

        // Already retried: its log ends in a `waiting`, not `run_finished`.
        let mut redriven = ended_by_k();
        redriven
            .push(json!({"type": "transition", "from": "failed", "to": "run", "source": "retry"}));
        redriven.push(json!({"type": "waiting", "state": "run", "child": "k"}));
        assert_eq!(ended_with(&log(redriven), "k"), None);

        // The transition did not come from the child (a `decree cancel` ends `failed` too).
        let mut other = ended_by_k();
        other[3]["source"] = json!("cancel");
        assert_eq!(ended_with(&log(other), "k"), None);

        // The child's result came after another wait than the child's own.
        let mut gap = ended_by_k();
        gap.insert(2, json!({"type": "interrupted", "state": "run"}));
        assert_eq!(ended_with(&log(gap), "k"), None);
    }

    #[test]
    fn test_last_from_skips_transitions_without_from() {
        let events: Vec<_> = [
            json!({"type": "transition", "from": null, "to": "a"}),
            json!({"type": "transition", "from": "a", "to": "b"}),
            json!({"type": "script", "state": "b"}),
            json!({"type": "transition", "from": "b", "to": "failed"}),
            json!({"type": "run_finished", "state": "failed"}),
        ]
        .into_iter()
        .map(|v| v.as_object().cloned().unwrap())
        .collect();
        assert_eq!(last_from(&events).as_deref(), Some("b"));
        assert_eq!(last_from(&events[..1]), None);
    }
}
