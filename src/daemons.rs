//! The daemons running in one project (docs/reference/cli.md, Several processes): each
//! registers at its start in `.decree/cache/daemons/`, a file holding which machines it runs,
//! under an exclusive `flock` it holds until it ends, and one whose machines another already
//! runs refuses to start. A daemon that crashed holds no lock: the next start deletes its
//! file. A start registers under the lock `cache/daemons/.lock`, so two at once see each other.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::admission::flock;
use crate::error::DecreeError;
use crate::filter::MachineFilter;
use crate::layout::{CACHE_DIR, DECREE_DIR};
use crate::message::{try_flock, unflock};

/// This daemon's place among the project's daemons. Dropping it, or the process's end,
/// frees it.
#[derive(Debug)]
pub(crate) struct Registered {
    path: PathBuf,
    file: File,
}

impl Drop for Registered {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        unflock(&self.file);
    }
}

/// Register a daemon that runs `filter`'s machines, or fail with `DecreeError::DaemonRunning`
/// when a running one runs any of them.
pub(crate) fn register(
    project_root: &Path,
    filter: &MachineFilter,
) -> Result<Registered, DecreeError> {
    let dir = project_root
        .join(DECREE_DIR)
        .join(CACHE_DIR)
        .join("daemons");
    fs::create_dir_all(&dir).map_err(|e| at(&dir, e))?;
    let start = flock(&dir.join(".lock"))?;
    let registered = join(&dir, filter);
    unflock(&start);
    registered
}

/// Whether a running daemon runs `machine`, now that something was queued for it. `false`
/// too when that cannot be read: it only words a notice.
pub(crate) fn runs(project_root: &Path, machine: &str) -> bool {
    let dir = project_root
        .join(DECREE_DIR)
        .join(CACHE_DIR)
        .join("daemons");
    if !dir.is_dir() {
        return false;
    }
    // Under the same lock as a start, which would take this look at a file for its daemon.
    let Ok(start) = flock(&dir.join(".lock")) else {
        return false;
    };
    let found = running(&dir).is_ok_and(|all| all.iter().any(|d| d.filter.runs(Some(machine))));
    unflock(&start);
    found
}

/// A running daemon, as it registered itself.
struct Daemon {
    pid: Option<u64>,
    filter: MachineFilter,
}

/// The daemons running, deleting the files of those that crashed. Call it under the lock.
fn running(dir: &Path) -> io::Result<Vec<Daemon>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| at(dir, e))? {
        let path = entry.map_err(|e| at(dir, e))?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let file = match File::open(&path) {
            Ok(file) => file,
            // It ended meanwhile.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(at(&path, e)),
        };
        if try_flock(&file, libc::LOCK_EX).map_err(|e| at(&path, e))? {
            let _ = fs::remove_file(&path);
            continue;
        }
        let bytes = fs::read(&path).unwrap_or_default();
        let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        found.push(Daemon {
            pid: value["pid"].as_u64(),
            filter: read_filter(&value),
        });
    }
    Ok(found)
}

/// `register`, while no other start does.
fn join(dir: &Path, filter: &MachineFilter) -> Result<Registered, DecreeError> {
    for daemon in running(dir)? {
        if daemon.filter.overlaps(filter) {
            return Err(DecreeError::DaemonRunning {
                pid: daemon.pid,
                theirs: daemon.filter.to_string(),
                ours: filter.to_string(),
            });
        }
    }
    // The time tells apart two daemons with one pid, each in its own container.
    let nanos = chrono::Utc::now().timestamp_micros();
    let path = dir.join(format!("{}-{nanos}.json", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| at(&path, e))?;
    if !try_flock(&file, libc::LOCK_EX).map_err(|e| at(&path, e))? {
        return Err(DecreeError::Other(format!(
            "cannot lock {}",
            path.display()
        )));
    }
    let (machines, exclude) = match filter {
        MachineFilter::All => (None, None),
        MachineFilter::Only(names) => (Some(names), None),
        MachineFilter::Except(names) => (None, Some(names)),
    };
    let text = json!({ "pid": std::process::id(), "machines": machines, "exclude": exclude });
    file.write_all(format!("{text}\n").as_bytes())
        .map_err(|e| at(&path, e))?;
    Ok(Registered { path, file })
}

/// The machines a registered daemon runs. One that cannot be read counts as every machine:
/// its daemon runs, and nobody knows what.
fn read_filter(value: &Value) -> MachineFilter {
    let names = |key: &str| serde_json::from_value(value[key].clone()).ok();
    match (names("machines"), names("exclude")) {
        (Some(names), _) => MachineFilter::Only(names),
        (None, Some(names)) => MachineFilter::Except(names),
        (None, None) => MachineFilter::All,
    }
}

fn at(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn only(names: &[&str]) -> MachineFilter {
        MachineFilter::Only(names.iter().map(|n| n.to_string()).collect())
    }

    #[test]
    fn a_daemon_whose_machines_another_runs_is_refused_until_it_ends() {
        let tmp = TempDir::new().unwrap();
        let a = register(tmp.path(), &only(&["a"])).unwrap();
        let b = register(tmp.path(), &only(&["b"])).unwrap();
        let refused = register(tmp.path(), &MachineFilter::All).unwrap_err();
        assert_eq!(refused.exit_code(), 75);
        assert!(
            refused
                .to_string()
                .starts_with("another daemon owns this project: "),
            "{refused}"
        );
        assert!(register(tmp.path(), &only(&["b", "c"])).is_err());
        drop(a);
        drop(b);
        drop(register(tmp.path(), &MachineFilter::All).unwrap());
    }

    #[test]
    fn a_crashed_daemons_file_is_deleted_and_a_live_unreadable_one_runs_everything() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(".decree/cache/daemons");
        fs::create_dir_all(&dir).unwrap();
        let left = dir.join("1-1.json");
        fs::write(&left, "{\"pid\":1}").unwrap();
        drop(register(tmp.path(), &MachineFilter::All).unwrap());
        assert!(!left.exists());

        fs::write(&left, "torn").unwrap();
        let live = File::open(&left).unwrap();
        assert!(try_flock(&live, libc::LOCK_EX).unwrap());
        let refused = register(tmp.path(), &only(&["a"])).unwrap_err();
        assert!(
            matches!(refused, DecreeError::DaemonRunning { pid: None, .. }),
            "{refused}"
        );
    }
}
