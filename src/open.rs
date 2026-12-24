//! `.decree/open/` (docs/reference/messages.md, Open runs): one empty file per run that has
//! not finished, named by the run id, so a daemon pass reads the runs open now and not every
//! run the project has made, as a database reads a secondary index rather than the table.
//!
//! The index is derived from each run's `events.jsonl`, never the other way round: a run's
//! status is still read from its log. decree writes `open/<id>` when it creates a run folder
//! and when `decree retry` makes a finished run `pending`, and deletes it when the run appends
//! `run_finished` or its folder is removed. It does so as the status changes; a pass only
//! drops the names it finds stale (`runs`). Each daemon start reconciles it with `runs/`
//! (`interpreter::recover::recover`, then `drop_gone`), so a project made before the index, a deleted `open/`, or a crash between a
//! status change and its index write come right then. Deleting `open/` is safe.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::interpreter::{io_err, Context, InterpreterError};
use crate::layout::{create_ignored_dir, DECREE_DIR, OPEN_DIR, RUNS_DIR};
use crate::message::is_valid_id;

/// `<decree_dir>/open/`.
pub fn dir(decree_dir: &Path) -> PathBuf {
    decree_dir.join(OPEN_DIR)
}

/// Create `<decree_dir>/open/` if it is missing, with the `.gitignore` that makes it ignore
/// itself: every writer into `open/` makes it through here. Returns the folder.
pub fn create(decree_dir: &Path) -> io::Result<PathBuf> {
    let dir = dir(decree_dir);
    create_ignored_dir(&dir)?;
    Ok(dir)
}

/// Write `<decree_dir>/open/<id>`: run `id` is open. Writing it again is harmless.
pub fn add(decree_dir: &Path, id: &str) -> io::Result<()> {
    let dir = create(decree_dir)?;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(id))
        .map(drop)
}

/// Delete `<decree_dir>/open/<id>`, if it is there: run `id` finished or is gone. Returns
/// whether it was there.
pub fn remove(decree_dir: &Path, id: &str) -> io::Result<bool> {
    match fs::remove_file(dir(decree_dir).join(id)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// `add`, its error naming the file.
pub fn record(decree_dir: &Path, id: &str) -> Result<(), InterpreterError> {
    add(decree_dir, id).map_err(io_err(&dir(decree_dir).join(id)))
}

/// `remove`, its error naming the file.
pub fn release(decree_dir: &Path, id: &str) -> Result<bool, InterpreterError> {
    remove(decree_dir, id).map_err(io_err(&dir(decree_dir).join(id)))
}

/// The names in `<decree_dir>/open/` that can name a run, in `id` order. A missing folder
/// names none; any other entry (a subfolder, an editor's swap file) is ignored.
pub(crate) fn listed(decree_dir: &Path) -> io::Result<Vec<String>> {
    let mut ids: Vec<String> = match fs::read_dir(dir(decree_dir)) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| is_valid_id(name))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    ids.sort();
    Ok(ids)
}

/// The open runs, in `id` order: what every per-pass loop over runs reads. A name whose run
/// folder is gone, or whose log ends in `run_finished`, is deleted and skipped; nothing else
/// of a run's log is read here.
pub fn runs(ctx: &Context) -> Result<Vec<String>, InterpreterError> {
    let decree_dir = ctx.project_root.join(DECREE_DIR);
    let open_dir = dir(&decree_dir);
    let runs_dir = ctx.runs_dir();
    let mut open = Vec::new();
    for id in listed(&decree_dir).map_err(io_err(&open_dir))? {
        if !runs_dir.join(&id).is_dir() {
            release(&decree_dir, &id)?;
            continue;
        }
        // A run whose log cannot be read is open: whoever reads the rest of it says why.
        if matches!(ctx.run_finished(&id), Ok(Some(_))) && drop_finished(ctx, &id)? {
            continue;
        }
        open.push(id);
    }
    Ok(open)
}

/// Delete `open/<id>` of a run whose log was read ending in `run_finished`, and if there was
/// one, read its last event again: a `decree retry` between the two (it appends, then writes
/// the file) made the run open, so the file is written back. Returns whether the run is
/// still finished.
pub fn drop_finished(ctx: &Context, id: &str) -> Result<bool, InterpreterError> {
    let decree_dir = ctx.project_root.join(DECREE_DIR);
    if !release(&decree_dir, id)? || ctx.run_finished(id)?.is_some() {
        return Ok(true);
    }
    record(&decree_dir, id)?;
    Ok(false)
}

/// At a daemon start, after `recover` has `record`ed or `release`d every run folder: delete
/// each name in `open/` whose run folder is gone.
pub fn drop_gone(decree_dir: &Path) -> Result<(), InterpreterError> {
    let open_dir = dir(decree_dir);
    let runs_dir = decree_dir.join(RUNS_DIR);
    for id in listed(decree_dir).map_err(io_err(&open_dir))? {
        if !runs_dir.join(&id).is_dir() {
            release(decree_dir, &id)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn add_and_remove_are_idempotent_and_list_only_run_names() {
        let tmp = TempDir::new().unwrap();
        let decree = tmp.path().join(DECREE_DIR);
        assert_eq!(listed(&decree).unwrap(), Vec::<String>::new());
        add(&decree, "b-2").unwrap();
        add(&decree, "a-1").unwrap();
        add(&decree, "a-1").unwrap();
        fs::write(dir(&decree).join(".a-1.swp"), "").unwrap();
        fs::create_dir(dir(&decree).join("sub")).unwrap();
        assert_eq!(listed(&decree).unwrap(), ["a-1", "b-2"]);
        assert_eq!(fs::read(dir(&decree).join("a-1")).unwrap(), b"");
        remove(&decree, "a-1").unwrap();
        remove(&decree, "a-1").unwrap();
        assert_eq!(listed(&decree).unwrap(), ["b-2"]);
    }

    #[test]
    fn drop_gone_keeps_names_whose_folder_exists() {
        let tmp = TempDir::new().unwrap();
        let decree = tmp.path().join(DECREE_DIR);
        fs::create_dir_all(decree.join(RUNS_DIR).join("here")).unwrap();
        for id in ["here", "gone"] {
            add(&decree, id).unwrap();
        }
        drop_gone(&decree).unwrap();
        assert_eq!(listed(&decree).unwrap(), ["here"]);
    }

    #[test]
    fn add_writes_the_folders_gitignore_and_listed_skips_it() {
        let tmp = TempDir::new().unwrap();
        let decree = tmp.path().join(DECREE_DIR);
        add(&decree, "a-1").unwrap();
        let ignore = dir(&decree).join(crate::layout::GITIGNORE_FILE);
        assert_eq!(
            fs::read_to_string(&ignore).unwrap(),
            crate::layout::SELF_IGNORE
        );
        assert_eq!(listed(&decree).unwrap(), ["a-1"]);
    }

    #[test]
    fn drop_gone_keeps_the_gitignore_and_writes_none() {
        let tmp = TempDir::new().unwrap();
        let decree = tmp.path().join(DECREE_DIR);
        add(&decree, "gone-1").unwrap();
        let ignore = dir(&decree).join(crate::layout::GITIGNORE_FILE);
        drop_gone(&decree).unwrap();
        assert!(ignore.is_file(), "the reconcile does not treat it as a run");
        assert!(listed(&decree).unwrap().is_empty());
        // An `open/` without one gets none: there is nothing to repair.
        fs::remove_file(&ignore).unwrap();
        drop_gone(&decree).unwrap();
        assert!(!ignore.exists());
    }
}
