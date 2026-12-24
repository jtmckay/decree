//! `decree run` (docs/reference/cli.md, Run): queues one message and sees that run through, by
//! itself or beside a daemon that does the work, and asks in the terminal what the run waits
//! for. The terminal is a pseudo-terminal of the test's own.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;

const ASK: &str = "\
name: ask
description: Work, ask, work again.
initial: work
states:
  work: { invoke: work, transitions: { done: approval } }
  approval:
    invoke: { reply: { question: Keep it?, notify: tell } }
    transitions:
      approve: { target: after, description: Keep it. }
      reject: { target: rejected, description: Throw it away. }
  after: { invoke: work, transitions: { done: done } }
  done: { final: true }
  rejected: { final: true }
  failed: { final: true }
";

const PLAIN: &str = "\
name: plain
description: One script.
initial: work
states:
  work: { invoke: work, transitions: { done: done }, emits: [plain] }
  done: { final: true }
  failed: { final: true }
";

/// Prints its message's body; `fail` in it fails, `more` queues another message.
const WORK: &str = r#"#!/usr/bin/env bash
body=$(awk 'n > 1; /^---$/ { n++ }' "$DECREE_MESSAGE")
echo "$DECREE_STATE says: $body"
case $body in
  fail) exit 1 ;;
  more) echo next | "$DECREE" emit --machine plain ;;
esac
"#;

struct Project {
    tmp: TempDir,
}

impl Project {
    fn new() -> Project {
        let p = Project {
            tmp: TempDir::new().unwrap(),
        };
        for (name, machine) in [("ask", ASK), ("plain", PLAIN)] {
            let dir = p.decree().join("machines").join(name);
            common::write_file(&dir.join("machine.yml"), machine);
            common::write_script(&dir.join("scripts/work"), WORK);
            common::write_script(&dir.join("scripts/tell"), "#!/bin/sh\necho told\n");
        }
        fs::create_dir_all(p.decree().join("inbox")).unwrap();
        p
    }

    fn root(&self) -> &Path {
        self.tmp.path()
    }

    fn decree(&self) -> PathBuf {
        self.tmp.path().join(".decree")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_decree"));
        cmd.args(args)
            .current_dir(self.root())
            .env("NO_COLOR", "1")
            .env("DECREE", env!("CARGO_BIN_EXE_decree"))
            .env_remove("DECREE_MESSAGE_ID");
        cmd
    }

    /// `decree <args>` with no terminal: (exit code, stdout, stderr).
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = self.command(args).stdin(Stdio::null()).output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    /// The runs, oldest first: (id, state).
    fn runs(&self) -> Vec<(String, String)> {
        let Ok(dir) = fs::read_dir(self.decree().join("runs")) else {
            return Vec::new();
        };
        let mut runs: Vec<(String, String)> = dir
            .map(|e| {
                let path = e.unwrap().path();
                let text = fs::read_to_string(path.join("message.md")).unwrap();
                let state = text.lines().find_map(|l| l.strip_prefix("state: "));
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    state.unwrap_or_default().to_string(),
                )
            })
            .collect();
        runs.sort();
        runs
    }

    fn queued(&self) -> usize {
        fs::read_dir(self.decree().join("inbox")).unwrap().count()
    }

    fn daemon(&self) -> Daemon {
        let child = self
            .command(&["daemon", "--interval", "1s"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Daemon(child);
        until("the daemon listens", || {
            self.decree().join("daemon.sock").exists()
        });
        daemon
    }
}

/// A daemon of the test's own, stopped with it.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        // SAFETY: the pid is this test's own child, not yet waited for.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `decree` on a pseudo-terminal: what it printed so far, and a way to type.
struct Terminal {
    child: Child,
    master: File,
    screen: std::sync::Arc<std::sync::Mutex<String>>,
    seen: usize,
}

impl Terminal {
    fn new(p: &Project, args: &[&str]) -> Terminal {
        let (mut master, mut slave) = (0, 0);
        // SAFETY: both descriptors are out-parameters; the names and modes may be null.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0);
        // SAFETY: `openpty` gave two open descriptors nothing else owns.
        let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        // Another test's child must not keep this terminal open.
        // SAFETY: a plain call on an open descriptor.
        unsafe {
            use std::os::fd::AsRawFd;
            libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
        let mut cmd = p.command(args);
        cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // Its controlling terminal, so Ctrl-C in it is SIGINT.
        // SAFETY: `setsid` and `ioctl` are async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        drop(cmd);
        let screen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let mut reader = master.try_clone().unwrap();
        let shown = std::sync::Arc::clone(&screen);
        // It reads until the process, and so the terminal's other end, is gone.
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                shown
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Terminal {
            child,
            master,
            screen,
            seen: 0,
        }
    }

    fn screen(&self) -> String {
        self.screen.lock().unwrap().clone()
    }

    /// Wait for `text` below what earlier calls waited for.
    fn expect(&mut self, text: &str) {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let screen = self.screen();
            if let Some(at) = screen[self.seen..].find(text) {
                self.seen += at + text.len();
                return;
            }
            assert!(Instant::now() < end, "no `{text}` in:\n{screen}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn type_in(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }

    /// Wait for it to end; its exit code.
    fn exit(&mut self) -> Option<i32> {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            if Instant::now() > end {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("still going:\n{}", self.screen());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const PROMPT: &str = "Your answer (a name or number, then a note if you like): ";

#[test]
fn it_runs_its_own_message_and_no_other() {
    let p = Project::new();
    common::write_file(
        &p.decree().join("inbox/a.md"),
        "---\nmachine: plain\n---\nother\n",
    );
    let (code, stdout, stderr) = p.run(&["run", "plain", "hi there"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("work says: hi there\n"), "{stdout}");
    let runs = p.runs();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].1, "done");
    assert_eq!(p.queued(), 1, "the other message stays queued");
}

#[test]
fn the_text_is_optional_or_comes_from_stdin_and_params_are_checked() {
    let p = Project::new();
    let (code, stdout, stderr) = p.run(&["run", "plain"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("work says: \n"), "{stdout}");

    let mut child = p
        .command(&["run", "plain", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"piped\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("work says: piped\n"));

    let (code, _, stderr) = p.run(&["run", "plain", "x", "--param", "nope=1"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("nope"), "{stderr}");
    assert_eq!(p.runs().len(), 2);
    assert_eq!(p.queued(), 0);
}

#[test]
fn a_run_that_fails_exits_1() {
    let p = Project::new();
    let (code, stdout, stderr) = p.run(&["run", "plain", "fail"]);
    assert_eq!(code, 1, "{stdout}");
    assert!(stderr.contains("ended in `failed`"), "{stderr}");
    assert_eq!(p.runs()[0].1, "failed");
}

#[test]
fn an_unknown_machine_queues_nothing_and_names_those_there_are() {
    let p = Project::new();
    let (code, _, stderr) = p.run(&["run", "nope", "x"]);
    assert_eq!(code, 1);
    for part in ["unknown machine `nope`", "ask, plain", "decree new nope"] {
        assert!(stderr.contains(part), "{stderr}");
    }
    assert_eq!((p.queued(), p.runs().len()), (0, 0));
}

/// A script that ran it would wait on work its own slot may hold.
#[test]
fn a_script_may_not_run_it() {
    let p = Project::new();
    let out = p
        .command(&["run", "plain", "x"])
        .env("DECREE_MESSAGE_ID", "20260101T000000.000001Z-00000a")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("`decree emit`"), "{stderr}");
    assert_eq!((p.queued(), p.runs().len()), (0, 0));
}

#[test]
fn work_the_run_queued_is_left_and_said() {
    let p = Project::new();
    let (code, stdout, stderr) = p.run(&["run", "plain", "more"]);
    assert_eq!(code, 0, "{stderr}");
    let all = format!("{stdout}{stderr}");
    assert!(all.contains("it queued more work: 1 for `plain`"), "{all}");
    assert_eq!((p.queued(), p.runs().len()), (1, 1));
}

/// Paused, or behind another run's hold, only a person lets it go on.
#[test]
fn a_held_machine_leaves_the_message_queued_and_says_why() {
    let p = Project::new();
    assert_eq!(p.run(&["pause"]).0, 0);
    let (code, _, stderr) = p.run(&["run", "plain", "x"]);
    assert_eq!(code, 1);
    assert!(stderr.contains("pause.md"), "{stderr}");
    assert!(
        stderr.contains("`decree daemon --once` runs it"),
        "{stderr}"
    );
    assert_eq!((p.queued(), p.runs().len()), (1, 0));
}

#[test]
fn without_a_terminal_it_prints_the_commands_that_answer() {
    let p = Project::new();
    let (code, stdout, stderr) = p.run(&["run", "ask", "x"]);
    assert_eq!(code, 0, "{stderr}");
    let id = &p.runs()[0].0;
    assert!(
        stdout.contains(&format!("decree reply {id}.w3 approve")),
        "{stdout}"
    );
    assert_eq!(p.runs()[0].1, "approval");
}

#[test]
fn a_terminal_is_asked_and_the_run_goes_on_with_the_answer() {
    let p = Project::new();
    let mut t = Terminal::new(&p, &["run", "ask", "x"]);
    t.expect("Keep it?");
    t.expect("1  approve  Keep it.");
    t.expect("2  reject   Throw it away.");
    t.expect(PROMPT);
    t.type_in("maybe\n");
    t.expect("not one of: approve, reject");
    t.expect(PROMPT);
    t.type_in("1 looks right\n");
    t.expect("after says: x");
    assert_eq!(t.exit(), Some(0), "{}", t.screen());
    let (id, state) = p.runs().remove(0);
    assert_eq!(state, "done");
    let received = p.decree().join("runs").join(id).join("received");
    let reply = fs::read_dir(received).unwrap().next().unwrap().unwrap();
    let reply = fs::read_to_string(reply.path()).unwrap();
    assert!(reply.contains("looks right"), "{reply}");
}

#[test]
fn ctrl_c_and_ctrl_d_leave_the_run_waiting() {
    for (key, code) in [("\u{3}", 130), ("\u{4}", 0)] {
        let p = Project::new();
        let mut t = Terminal::new(&p, &["run", "ask", "x"]);
        t.expect(PROMPT);
        t.type_in(key);
        t.expect("decree reply ");
        assert_eq!(t.exit(), Some(code), "{}", t.screen());
        assert_eq!(p.runs()[0].1, "approval");
    }
}

#[test]
fn an_answer_from_elsewhere_ends_the_question() {
    let p = Project::new();
    let mut t = Terminal::new(&p, &["run", "ask", "x"]);
    t.expect(PROMPT);
    let id = p.runs()[0].0.clone();
    assert_eq!(p.run(&["reply", &id, "reject"]).0, 0);
    t.expect("answered elsewhere");
    assert_eq!(t.exit(), Some(0), "{}", t.screen());
    assert_eq!(p.runs()[0].1, "rejected");
}

/// A daemon that runs the machine does the work, once; this shows all of it, and asks.
#[test]
fn beside_a_daemon_it_follows_the_run_the_daemon_works_on() {
    let p = Project::new();
    let _daemon = p.daemon();
    let mut t = Terminal::new(&p, &["run", "ask", "x"]);
    t.expect("work says: x");
    t.expect(PROMPT);
    t.type_in("approve\n");
    t.expect("after says: x");
    t.expect(" done");
    assert_eq!(t.exit(), Some(0), "{}", t.screen());
    let runs = p.runs();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].1, "done");
    let (code, _, stderr) = p.run(&["run", "plain", "fail"]);
    assert_eq!(code, 1, "{stderr}");
}
