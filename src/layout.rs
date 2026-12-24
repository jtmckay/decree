//! The `.decree/` layout (docs/reference/README.md): a project is machines, scripts and
//! messages, grouped by domain: each machine owns `machines/<name>/`, which holds its
//! `machine.yml`, `graph.md`, `scripts/`, `cron/`, `state/` and `order/`.

use std::io;
use std::path::{Path, PathBuf};

pub const DECREE_DIR: &str = ".decree";
/// `.decree/machines/`: one folder per machine, `machines/<name>/`.
pub const MACHINES_DIR: &str = "machines";
/// The machine's statechart, `machines/<name>/machine.yml`.
pub const MACHINE_FILE: &str = "machine.yml";
/// The machine's scripts, `machines/<name>/scripts/` (docs/reference/scripts.md, Resolution).
pub const SCRIPTS_DIR: &str = "scripts";
/// The machine's cron files, `machines/<name>/cron/*.md` (docs/reference/messages.md).
pub const CRON_DIR: &str = "cron";
/// What the machine keeps between runs, `machines/<name>/state/` (docs/reference/scripts.md,
/// State): a file named `*.git.*` there (`order.git.txt`, `swap/box1.git.sh`) is committed, any other is not.
pub const STATE_DIR: &str = "state";
/// The machine's ordered work, `machines/<name>/order/*.md`, which the `order` plugin runs.
pub const ORDER_DIR: &str = "order";
/// The machine's diagram, `machines/<name>/graph.md` (docs/reference/graph.md).
pub const GRAPH_FILE: &str = "graph.md";
/// The diagram of every machine, `.decree/system.md` (docs/reference/graph.md).
pub const SYSTEM_GRAPH_FILE: &str = "system.md";
pub const INBOX_DIR: &str = "inbox";
pub const RUNS_DIR: &str = "runs";
pub const GITIGNORE_FILE: &str = ".gitignore";
/// `.decree/daemon.sock`: the socket a running daemon listens on (docs/reference/socket.md).
pub const SOCKET_FILE: &str = "daemon.sock";

/// `.decree/cache/`: what decree and scripts keep that git ignores, such as the record of
/// each plugin install (docs/reference/plugins.md).
pub const CACHE_DIR: &str = "cache";

/// `.decree/attention/`: one file per run that needs a person; a file with `holds: true`, or
/// one decree cannot read, stops `process` and `daemon` (docs/reference/cli.md, Attention).
pub const ATTENTION_DIR: &str = "attention";

/// `.decree/open/`: one empty file per run that has not finished, named by its id, which
/// every per-pass loop over runs reads instead of `runs/` (docs/reference/messages.md, Open
/// runs). Derived from the runs' logs, and safe to delete.
pub const OPEN_DIR: &str = "open";

/// `.decree/keys/`: the idempotency keys messages were queued with, one file per key, kept
/// 24 hours (docs/reference/messages.md, Retries).
pub const KEYS_DIR: &str = "keys";

/// `runs/<id>/hold`: written by a script (the built-in `keep`), it makes the run's
/// attention file hold the queue (docs/reference/scripts.md, Run directory).
pub const HOLD_FILE: &str = "hold";

/// `runs/<id>/dismissed.json`: `decree dismiss` wrote it, `{ "at", "note"? }`, for a run that
/// finished in `failed` and was dealt with; `decree retry` deletes it.
pub const DISMISSED_FILE: &str = "dismissed.json";

/// `runs/<id>/leftovers`: written by a script (the built-in `clean_tree`), it names the
/// runs that may have left the changes this run found; the run's attention file quotes it
/// (docs/reference/scripts.md, Run directory).
pub const LEFTOVERS_FILE: &str = "leftovers";

/// `runs/<id>/STOP`: an agent's question, which the run's attention file quotes
/// (docs/reference/scripts.md).
pub const STOP_FILE: &str = "STOP";

/// `.decree/process.log`: what `process` and `daemon` print as runs go, kept even with
/// `--quiet`, its last 2 MiB (docs/reference/cli.md, Output).
pub const PROCESS_LOG_FILE: &str = "process.log";

/// The dotenv file every script gets, `.decree/.env` (docs/reference/scripts.md,
/// Environment). Never committed, as no `.env*` file but `ENV_EXAMPLE_FILE` is.
pub const ENV_FILE: &str = ".env";

/// The committed template of the `.env*` files, which decree never reads.
pub const ENV_EXAMPLE_FILE: &str = ".env.example";

/// The claimed message, in the run directory (docs/reference/README.md).
pub const MESSAGE_FILE: &str = "message.md";

/// Folder in the run directory that delivered replies are moved into (docs/reference/messages.md).
pub const RECEIVED_DIR: &str = "received";

/// `machines/<machine>`, relative to `.decree/`.
pub fn machine_dir_rel(machine: &str) -> String {
    format!("{MACHINES_DIR}/{machine}")
}

/// `machines/<machine>/machine.yml`, relative to `.decree/`.
pub fn machine_file_rel(machine: &str) -> String {
    format!("{MACHINES_DIR}/{machine}/{MACHINE_FILE}")
}

/// `<decree_dir>/machines/<machine>/`.
pub fn machine_dir(decree_dir: &Path, machine: &str) -> PathBuf {
    decree_dir.join(MACHINES_DIR).join(machine)
}

/// `.decree/machines/<machine>/state/`, the folder `DECREE_STATE_DIR` names for `machine`'s
/// scripts.
pub fn state_dir(project_root: &Path, machine: &str) -> PathBuf {
    machine_dir(&project_root.join(DECREE_DIR), machine).join(STATE_DIR)
}

/// What `create_ignored_dir` writes into `<folder>/.gitignore`: a comment naming decree,
/// then `*`, so git ignores the folder whatever the project's own ignore files say, as
/// Python's `venv` and pytest's `.pytest_cache/` ignore themselves.
pub const SELF_IGNORE: &str =
    "# Written by decree: git ignores this folder and everything in it.\n*\n";

/// Create `dir` (and its parents) if missing; when this call creates `dir`, write
/// `dir/.gitignore` holding `SELF_IGNORE` into it. Every folder decree adds under `.decree/`
/// that git must not see (`open/`, `keys/`) is made through here, so `.decree/.gitignore`
/// need not list it. A folder that already exists is left as it is: no released decree made
/// one of these folders without its `.gitignore`, so there is nothing to repair.
pub fn create_ignored_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        // Already there, or another process created it first and writes the file.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => return Ok(()),
        Err(e) => return Err(e),
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(GITIGNORE_FILE))
    {
        Ok(mut file) => io::Write::write_all(&mut file, SELF_IGNORE.as_bytes()),
        // Something wrote one between the two calls; it is kept.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn create_ignored_dir_writes_its_gitignore_once() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("a").join("open");
        create_ignored_dir(&dir).unwrap();
        let ignore = dir.join(GITIGNORE_FILE);
        assert_eq!(std::fs::read_to_string(&ignore).unwrap(), SELF_IGNORE);
        assert!(SELF_IGNORE.starts_with("# ") && SELF_IGNORE.contains("decree"));
        assert!(SELF_IGNORE.lines().any(|l| l == "*"));
        // An existing file, even one a person edited, is left as it is.
        std::fs::write(&ignore, "*\n").unwrap();
        create_ignored_dir(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&ignore).unwrap(), "*\n");
    }

    #[test]
    fn create_ignored_dir_writes_nothing_into_a_folder_that_exists() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("keys");
        std::fs::create_dir(&dir).unwrap();
        create_ignored_dir(&dir).unwrap();
        assert!(!dir.join(GITIGNORE_FILE).exists());
    }

    #[test]
    fn create_ignored_dir_refuses_a_file_in_its_place() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("open");
        std::fs::write(&dir, "").unwrap();
        assert!(create_ignored_dir(&dir).is_err());
    }
}
