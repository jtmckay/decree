//! decree as a container's first process (docs/reference/cli.md, Where decree runs): it reaps
//! the processes its scripts leave behind, passes signals on to the daemon, and exits as the
//! daemon does. A test cannot be pid 1, so it makes decree a child subreaper, the other
//! process orphans are given to.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;

const MACHINE: &str = "\
name: m
description: One script.
initial: work
states:
  work:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

fn project(script: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let decree = tmp.path().join(".decree");
    common::write_file(&decree.join("machines/m/machine.yml"), MACHINE);
    common::write_script(&decree.join("machines/m/scripts/work"), script);
    common::write_file(&decree.join("inbox/a.md"), "---\nmachine: m\n---\n");
    tmp
}

/// `decree <args>` in `tmp`, a child subreaper.
fn subreaper(tmp: &TempDir, args: &[&str]) -> Command {
    let mut cmd = common::std_decree_at(tmp.path());
    cmd.args(args).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: one system call, which is safe between fork and exec.
    unsafe {
        cmd.pre_exec(|| match libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    cmd
}

/// `(pid, state)` of each child of `pid`.
fn children(pid: u32) -> Vec<(u32, char)> {
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| {
            let id: u32 = e.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
            let (_, rest) = stat.rsplit_once(") ")?;
            let mut fields = rest.split(' ');
            let state = fields.next()?.chars().next()?;
            (fields.next()? == pid.to_string()).then_some((id, state))
        })
        .collect()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(20), "not {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait(child: &mut Child) -> Option<i32> {
    let mut status = None;
    wait_for("ended", || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    status.unwrap().code()
}

fn ran(tmp: &TempDir) -> PathBuf {
    tmp.path().join("ran")
}

/// Each run leaves a process that ends after its parent did; none stays a zombie. A SIGTERM
/// reaches the daemon, which stops as it does without a reaper.
#[test]
fn orphans_are_reaped_and_sigterm_stops_the_daemon() {
    let tmp = project(
        "#!/usr/bin/env bash\n\
         (setsid sh -c 'sleep 0.3; echo orphan >> ran' > /dev/null 2>&1 &)\n",
    );
    let mut decree = subreaper(&tmp, &["daemon", "--interval", "1h"])
        .spawn()
        .unwrap();
    wait_for("orphaned", || ran(&tmp).exists());
    // Only the daemon is left.
    wait_for("reaped", || children(decree.id()).len() == 1);
    let (daemon, state) = children(decree.id())[0];
    assert_ne!(state, 'Z');

    // SAFETY: sends SIGTERM to the decree this test spawned.
    unsafe { libc::kill(decree.id() as i32, libc::SIGTERM) };
    assert_eq!(wait(&mut decree), Some(0));
    assert!(!PathBuf::from(format!("/proc/{daemon}")).exists());
    assert!(!tmp.path().join(".decree/daemon.sock").exists());
}

/// `daemon --once` ends with the daemon's own exit code: 1 for a failed run, 128 and the
/// signal's number when a signal killed it.
#[test]
fn the_exit_code_is_the_daemons() {
    let tmp = project("#!/usr/bin/env bash\nexit 3\n");
    let mut decree = subreaper(&tmp, &["daemon", "--once"]).spawn().unwrap();
    assert_eq!(wait(&mut decree), Some(1));

    let mut decree = subreaper(&tmp, &["daemon", "--interval", "1h"])
        .spawn()
        .unwrap();
    wait_for("listening", || {
        tmp.path().join(".decree/daemon.sock").exists()
    });
    let (daemon, _) = children(decree.id())[0];
    // SAFETY: kills the daemon this test's decree forked.
    unsafe { libc::kill(daemon as i32, libc::SIGKILL) };
    assert_eq!(wait(&mut decree), Some(137));
}
