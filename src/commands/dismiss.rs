//! `decree dismiss <id>… | --failed [--machine <name>…] [-m <note>] [--format <text|json>]`
//! (docs/reference/cli.md, Dismiss): a person has dealt with runs that finished in `failed`.
//! Each run, and each failed child run below it, gets a `dismissed.json` in its folder with
//! the time and the note, and its `hold` and attention file go. Nothing else changes: its log
//! still ends as it did, and `decree retry` continues it, deleting `dismissed.json`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use chrono::Utc;
use serde_json::json;

use crate::attention;
use crate::cli::Format;
use crate::commands::cancel::children;
use crate::commands::check::Project;
use crate::commands::print_json;
use crate::commands::process::context;
use crate::error::DecreeError;
use crate::events::{cancelled, text, timestamp};
use crate::interpreter::{io_err, Context};
use crate::layout::DISMISSED_FILE;
use crate::machine::FAILED;
use crate::message::{is_valid_id, run_ids, write_replace, RunLock};

/// Run `decree dismiss`: the runs `ids`, or with none every failed run, of `machines` when any
/// is named. Every run named is checked before the first is dismissed.
pub fn run(
    project_root: &Path,
    ids: &[String],
    machines: &[String],
    note: Option<&str>,
    format: Format,
) -> Result<(), DecreeError> {
    let project = Project::load(project_root)?;
    let ctx = context(project_root, &project, Arc::new(AtomicBool::new(false)));
    let mut found = if ids.is_empty() {
        failed_runs(&ctx, &project, machines)?
    } else {
        for id in ids {
            check(&ctx, id)?;
        }
        ids.to_vec()
    };
    // The failed runs below each: what failed there is what the person dealt with.
    let below = children(&ctx)?;
    let mut i = 0;
    let mut seen: BTreeSet<String> = found.iter().cloned().collect();
    while i < found.len() {
        for child in below.get(&found[i]).into_iter().flatten() {
            if seen.insert(child.clone()) && is_failed(&ctx, child) {
                found.push(child.clone());
            }
        }
        i += 1;
    }
    let at = timestamp(Utc::now());
    let mut dismissed = Vec::new();
    for id in seen.iter().filter(|id| found.contains(id)) {
        if dismiss_one(&ctx, id, &at, note)? {
            dismissed.push(id);
        }
    }
    if format == Format::Json {
        return print_json(&json!({ "dismissed": dismissed }));
    }
    for id in &dismissed {
        println!("dismissed run {id}");
    }
    if dismissed.is_empty() {
        println!("no failed run to dismiss");
    }
    Ok(())
}

/// Refuse `id` unless it names a run that finished in `failed`, dismissed already or not.
fn check(ctx: &Context, id: &str) -> Result<(), DecreeError> {
    if !is_valid_id(id) || !ctx.runs_dir().join(id).is_dir() {
        return Err(DecreeError::MessageNotFound(id.to_string()));
    }
    let Some(last) = ctx.run_finished(id)? else {
        return Err(DecreeError::Other(format!(
            "run {id} has not finished: continue it with `decree retry {id}` if it was \
             interrupted, or end it with `decree cancel {id}`"
        )));
    };
    if cancelled(&last) {
        return Err(DecreeError::Other(format!(
            "run {id} was cancelled, so it needs no one: there is nothing to dismiss"
        )));
    }
    match text(&last, "state") {
        Some(FAILED) => Ok(()),
        state => Err(DecreeError::Other(format!(
            "run {id} finished in `{}`, not `{FAILED}`: there is nothing to dismiss",
            state.unwrap_or_default()
        ))),
    }
}

/// Whether run `id` finished in `failed`, and was not cancelled. One decree cannot read did
/// not: its own attention file says what to do with it.
fn is_failed(ctx: &Context, id: &str) -> bool {
    matches!(ctx.run_finished(id), Ok(Some(last))
        if text(&last, "state") == Some(FAILED) && !cancelled(&last))
}

/// Every run that finished in `failed`, of `machines` when any is named. A machine that is
/// neither in the project nor in the history of one of these runs is a mistake.
fn failed_runs(
    ctx: &Context,
    project: &Project,
    machines: &[String],
) -> Result<Vec<String>, DecreeError> {
    let runs = ctx.runs_dir();
    let mut found = Vec::new();
    let mut unknown: BTreeSet<&String> = machines
        .iter()
        .filter(|m| !project.machines.contains_key(*m))
        .collect();
    for id in run_ids(&runs).map_err(io_err(&runs))? {
        if !is_failed(ctx, &id) {
            continue;
        }
        let last = ctx.run_finished(&id)?;
        let machine = last.as_ref().and_then(|e| text(e, "machine"));
        if machines.is_empty() || machines.iter().any(|m| Some(m.as_str()) == machine) {
            unknown.retain(|m| Some(m.as_str()) != machine);
            found.push(id);
        }
    }
    match unknown.first() {
        Some(m) => Err(DecreeError::Other(format!("unknown machine `{m}`"))),
        None => Ok(found),
    }
}

/// Dismiss run `id` under its lock, unless it is dismissed already or a `decree retry` got
/// there first. Returns whether this call did.
fn dismiss_one(ctx: &Context, id: &str, at: &str, note: Option<&str>) -> Result<bool, DecreeError> {
    let run_dir = ctx.runs_dir().join(id);
    let Some(_lock) = RunLock::acquire(&run_dir)? else {
        return Err(DecreeError::Other(format!(
            "run {id} is active: something retried it"
        )));
    };
    let path = run_dir.join(DISMISSED_FILE);
    if path.exists() || !is_failed(ctx, id) {
        return Ok(false);
    }
    let mut dismissed = json!({ "at": at });
    if let Some(note) = note {
        dismissed["note"] = json!(note);
    }
    write_replace(&path, format!("{dismissed}\n").as_bytes())
        .map_err(|(path, source)| io_err(&path)(source))?;
    let hold = run_dir.join(crate::layout::HOLD_FILE);
    match fs::remove_file(&hold) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io_err(&hold)(e).into()),
        _ => {}
    }
    attention::remove(&ctx.project_root, id)?;
    Ok(true)
}

/// What `runs/<id>/dismissed.json` says, `{ "at", "note"? }`; `None` when the run was not
/// dismissed.
pub(crate) fn read(run_dir: &Path) -> Option<serde_json::Value> {
    let text = fs::read_to_string(run_dir.join(DISMISSED_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}
