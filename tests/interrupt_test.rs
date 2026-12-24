//! Interrupts, run status and the run lock (docs/reference/messages.md: Lifecycle step 6, Source of
//! truth, Run status, Stopping, Run lock; docs/reference/runs.md, step 1). Each test builds its own
//! `.decree/` in a temp directory and drives the `decree` binary.

use assert_cmd::Command;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;
use common::write_script;

const SLOW: &str = "\
name: slow
description: Root and state scripts around an invoke that sleeps while a flag file exists.
onentry: [root_entry]
onexit: [root_exit]
initial: work
states:
  work:
    onentry: [work_entry]
    invoke: work
    onexit: [work_exit]
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

const ASK: &str = "\
name: ask
description: Ask a person.
initial: approval
states:
  approval:
    invoke:
      reply:
        question: Ship it?
        notify: ask_person
    transitions:
      approve: { target: done, description: Ship. }
      reject: { target: done, description: Do not ship. }
  done: { final: true }
  failed: { final: true }
";

/// Appends its own name to `order.log`.
const RECORD: &str = r#"#!/usr/bin/env bash
echo "$(basename "$0")" >> "$DECREE_PROJECT_ROOT/order.log"
"#;

/// While `sleep.flag` exists in the project root: start `sleep 100`, record its pid and the
/// script's own (the leader of its process group), and wait for it.
const WORK: &str = r#"#!/usr/bin/env bash
echo work >> "$DECREE_PROJECT_ROOT/order.log"
if [ -e "$DECREE_PROJECT_ROOT/sleep.flag" ]; then
  sleep 100 &
  echo "$$" > "$DECREE_RUN_DIR/script.pid"
  echo "$!" > "$DECREE_RUN_DIR/child.pid"
  wait
fi
"#;

struct Project {
    tmp: TempDir,
}

impl Project {
    fn new() -> Project {
        let tmp = TempDir::new().unwrap();
        let decree = tmp.path().join(".decree");
        for dir in ["machines", "scripts", "inbox", "runs"] {
            fs::create_dir_all(decree.join(dir)).unwrap();
        }
        fs::write(decree.join("processed.md"), "").unwrap();
        common::write_file(&decree.join("machines/slow/machine.yml"), SLOW);
        common::write_file(&decree.join("machines/ask/machine.yml"), ASK);
        let scripts = [
            ("root_entry", RECORD),
            ("root_exit", RECORD),
            ("work_entry", RECORD),
            ("work_exit", RECORD),
            ("ask_person", RECORD),
            ("work", WORK),
        ];
        for (name, text) in scripts {
            write_script(&decree.join("scripts").join(name), text);
        }
        fs::write(tmp.path().join("sleep.flag"), "").unwrap();
        Project { tmp }
    }

    fn decree(&self) -> PathBuf {
        self.tmp.path().join(".decree")
    }

    fn run_dir(&self, id: &str) -> PathBuf {
        self.decree().join("runs").join(id)
    }

    /// The run folders, in id order.
    fn runs(&self) -> Vec<String> {
        let mut runs: Vec<String> = fs::read_dir(self.decree().join("runs"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        runs.sort();
        runs
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.decree().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.decree().join(rel)).unwrap_or_default()
    }

    fn order(&self) -> Vec<String> {
        fs::read_to_string(self.tmp.path().join("order.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn events(&self, id: &str) -> Vec<Value> {
        fs::read_to_string(self.run_dir(id).join("events.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Append an event with the fields every event carries, as decree writes them.
    fn append(&self, id: &str, machine: &str, trigger: &str, fields: Value) {
        let seq = self.events(id).len() + 1;
        let mut event = json!({
            "v": 1, "seq": seq, "ts": "2026-10-02T00:00:00.000Z",
            "run_id": id, "machine": machine, "trigger": trigger,
        });
        event
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let path = self.run_dir(id).join("events.jsonl");
        let mut text = fs::read_to_string(&path).unwrap_or_default();
        text.push_str(&format!("{event}\n"));
        fs::write(path, text).unwrap();
    }

    /// The `transition` event `decree retry <id>` appends for an interrupted run
    /// (docs/reference/cli.md): back into the state it was in, without continuing it. The
    /// command itself is tested in `cli_test.rs` and `process_test.rs`.
    fn retry(&self, id: &str, machine: &str, trigger: &str, state: &str) {
        let fields = json!({
            "type": "transition", "from": state, "event": "retry", "to": state,
            "source": "retry", "exit_code": null,
        });
        self.append(id, machine, trigger, fields);
    }

    fn process(&self) -> Command {
        let mut cmd = common::decree_at(self.tmp.path());
        cmd.env("NO_COLOR", "1").args(["daemon", "--once"]);
        cmd
    }

    /// `decree process` in the background.
    fn spawn_process(&self) -> Child {
        common::std_decree_at(self.tmp.path())
            .env("NO_COLOR", "1")
            .args(["daemon", "--once"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// Start `decree process` and wait until run `id`'s invoke sleeps. Returns decree, the
    /// script's pid and the sleeping child's pid.
    fn sleeping(&self, id: &str) -> (Child, i32, i32) {
        let decree = self.spawn_process();
        let deadline = Instant::now() + Duration::from_secs(30);
        // A migration (`<file>.md`) gets its run's id as it starts.
        let id = loop {
            let id = match id.strip_suffix(".md") {
                Some(_) => self.runs().into_iter().find(|run| {
                    fs::read_to_string(self.run_dir(run).join("message.md"))
                        .is_ok_and(|m| m.contains(&format!("\nmigration: {id}\n")))
                }),
                None => Some(id.to_string()),
            };
            let started = id.as_ref().is_some_and(|id| {
                fs::read_to_string(self.run_dir(id).join("child.pid"))
                    .is_ok_and(|t| t.ends_with('\n'))
            });
            if started {
                break id.unwrap();
            }
            assert!(Instant::now() < deadline, "the invoke never started");
            thread::sleep(Duration::from_millis(20));
        };
        let pid = |name: &str| -> i32 {
            fs::read_to_string(self.run_dir(&id).join(name))
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        };
        (decree, pid("script.pid"), pid("child.pid"))
    }

    /// Kill decree with SIGKILL during run `id`'s sleeping invoke (or that of migration `id`,
    /// a `.md` file), as a crash would, then clean up the script it leaves behind.
    fn crash_during_sleep(&self, id: &str) {
        let (mut decree, script, _) = self.sleeping(id);
        decree.kill().unwrap();
        assert_eq!(decree.wait().unwrap().signal(), Some(libc::SIGKILL));
        // SAFETY: kill(2) on the script's own process group.
        unsafe { libc::kill(-script, libc::SIGKILL) };
        fs::remove_file(self.tmp.path().join("sleep.flag")).unwrap();
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "decree did not exit in time");
        thread::sleep(Duration::from_millis(20));
    }
}

fn last_state(events: &[Value]) -> &str {
    events
        .iter()
        .rev()
        .find(|e| e["type"] == "transition")
        .and_then(|e| e["to"].as_str())
        .unwrap()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn exists(path: &Path) -> bool {
    path.exists()
}

#[test]
fn sigterm_stops_the_child_appends_interrupted_and_exits_130() {
    let p = Project::new();
    p.write(
        "inbox/20260101T000000.000000Z-000000.md",
        "---\nid: 20260101T000000.000000Z-000000\nmachine: slow\n---\n",
    );
    let (mut decree, script, child) = p.sleeping("20260101T000000.000000Z-000000");
    // The lock holds decree's pid, then its token, while the run is stepped.
    assert_eq!(
        p.read("runs/20260101T000000.000000Z-000000/.lock")
            .split_whitespace()
            .next(),
        Some(decree.id().to_string().as_str())
    );

    let sent = Instant::now();
    // SAFETY: sends SIGTERM to the decree process.
    unsafe { libc::kill(decree.id() as i32, libc::SIGTERM) };
    let status = wait_with_timeout(&mut decree, Duration::from_secs(15));
    assert_eq!(status.code(), Some(130));
    while alive(child) || alive(script) {
        assert!(
            sent.elapsed() < Duration::from_secs(10),
            "the child is not gone"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let events = p.events("20260101T000000.000000Z-000000");
    let last = events.last().unwrap();
    assert_eq!(last["type"], "interrupted");
    assert_eq!(last["cause"], "signal");
    assert_eq!(last["state"], "work");
    assert_eq!(last["script"], "work");
    // No `onexit` script ran, and the lock and `.running` are gone.
    assert_eq!(p.order(), ["root_entry", "work_entry", "work"]);
    assert!(!exists(
        &p.run_dir("20260101T000000.000000Z-000000").join(".lock")
    ));
    assert!(!exists(
        &p.run_dir("20260101T000000.000000Z-000000").join(".running")
    ));

    // A later pass leaves the interrupted run alone.
    p.process().assert().success();
    assert_eq!(
        p.events("20260101T000000.000000Z-000000").len(),
        events.len()
    );
    assert_eq!(p.order(), ["root_entry", "work_entry", "work"]);
}

#[test]
fn sigkill_then_process_marks_the_run_crashed_and_retry_continues_it() {
    let p = Project::new();
    p.write(
        "inbox/20260101T000000.000000Z-000000.md",
        "---\nid: 20260101T000000.000000Z-000000\nmachine: slow\n---\n",
    );
    p.crash_during_sleep("20260101T000000.000000Z-000000");
    let before = p.events("20260101T000000.000000Z-000000").len();
    // A stale lock and `.running` are left behind.
    assert!(exists(
        &p.run_dir("20260101T000000.000000Z-000000").join(".lock")
    ));
    assert!(p
        .read("runs/20260101T000000.000000Z-000000/.running")
        .contains(r#""script":"work""#));

    let out = p.process().output().unwrap();
    assert!(
        stderr(&out).contains("`decree retry 20260101T000000.000000Z-000000`"),
        "{}",
        stderr(&out)
    );
    let events = p.events("20260101T000000.000000Z-000000");
    assert_eq!(events.len(), before + 1);
    let last = events.last().unwrap();
    assert_eq!(last["type"], "interrupted");
    assert_eq!(last["cause"], "crash");
    assert_eq!(last["state"], "work");
    // The leftover `.running` names the script, and is gone.
    assert_eq!(last["script"], "work");
    assert!(!exists(
        &p.run_dir("20260101T000000.000000Z-000000").join(".running")
    ));
    // Not continued: no script ran again.
    assert_eq!(p.order(), ["root_entry", "work_entry", "work"]);

    // Marked once only.
    p.process().output().unwrap();
    assert_eq!(p.events("20260101T000000.000000Z-000000").len(), before + 1);
    assert_eq!(p.order(), ["root_entry", "work_entry", "work"]);

    // `decree retry 20260101T000000.000000Z-000000`, then `daemon --once`: root `onentry`
    // and the state's `onentry` run again, then the invoke, and the run finishes.
    decree(&p, &["retry", "20260101T000000.000000Z-000000"])
        .assert()
        .success();
    p.process().assert().success();
    assert_eq!(
        p.order(),
        [
            "root_entry",
            "work_entry",
            "work",
            "root_entry",
            "work_entry",
            "work",
            "work_exit",
            "root_exit"
        ]
    );
    let events = p.events("20260101T000000.000000Z-000000");
    assert_eq!(last_state(&events), "done");
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    let transitions: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "transition")
        .map(|e| format!("{} {} {}", e["from"], e["to"], e["source"]))
        .collect();
    assert_eq!(
        transitions,
        [
            r#"null "work" "claim""#,
            r#""work" "work" "retry""#,
            r#""work" "done" "exit_code""#
        ]
    );
    assert!(p
        .read("runs/20260101T000000.000000Z-000000/message.md")
        .contains("state: done"));
    assert!(!exists(
        &p.run_dir("20260101T000000.000000Z-000000").join(".lock")
    ));
}

#[test]
fn run_with_a_live_lock_is_active_and_skipped() {
    let p = Project::new();
    p.write(
        "runs/20260101T000000.000000Z-000000/message.md",
        "---\nid: 20260101T000000.000000Z-000000\nmachine: slow\ntrigger: inbox\nstate: work\n---\n",
    );
    let claim = json!({
        "type": "transition", "from": null, "event": "claimed", "to": "work",
        "source": "claim", "exit_code": null, "file": "a.md",
    });
    p.append("20260101T000000.000000Z-000000", "slow", "inbox", claim);
    let holder = common::hold_lock(
        &p.run_dir("20260101T000000.000000Z-000000").join(".lock"),
        "1 0",
    );

    // Neither marked as a crash nor continued, even once it is pending.
    p.process().assert().success();
    assert_eq!(p.events("20260101T000000.000000Z-000000").len(), 1);
    p.retry("20260101T000000.000000Z-000000", "slow", "inbox", "work");
    p.process().assert().success();
    assert_eq!(p.events("20260101T000000.000000Z-000000").len(), 2);
    assert!(p.order().is_empty());
    assert_eq!(p.read("runs/20260101T000000.000000Z-000000/.lock"), "1 0");

    // Once the holder is gone, the lock is stale, though pid 1 lives, and the pending run
    // continues.
    drop(holder);
    fs::remove_file(p.tmp.path().join("sleep.flag")).unwrap();
    p.process().assert().success();
    assert_eq!(
        last_state(&p.events("20260101T000000.000000Z-000000")),
        "done"
    );
}

#[test]
fn waiting_run_without_a_lock_is_waiting_not_a_crash() {
    let p = Project::new();
    p.write(
        "inbox/20260101T000000.000000Z-000000.md",
        "---\nid: 20260101T000000.000000Z-000000\nmachine: ask\n---\n",
    );
    let out = p.process().assert().success().get_output().clone();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        stdout.contains("Waiting: run 20260101T000000.000000Z-000000"),
        "{stdout}"
    );
    assert!(!exists(
        &p.run_dir("20260101T000000.000000Z-000000").join(".lock")
    ));
    let events = p.events("20260101T000000.000000Z-000000");
    assert_eq!(events.last().unwrap()["type"], "waiting");

    let out = p.process().assert().success().get_output().clone();
    assert!(!stderr(&out).contains("interrupted"), "{}", stderr(&out));
    assert_eq!(p.events("20260101T000000.000000Z-000000"), events);
}

#[test]
fn mirror_that_disagrees_with_the_events_is_rewritten() {
    let p = Project::new();
    // A crash between the `transition` event and the mirror write: events say `work`,
    // message.md still says `done`.
    p.write(
        "runs/20260101T000000.000000Z-000000/message.md",
        "---\nid: 20260101T000000.000000Z-000000\nmachine: slow\ncustom: kept\ntrigger: inbox\nstate: done\n---\n# Body\r\n",
    );
    let claim = json!({
        "type": "transition", "from": null, "event": "claimed", "to": "work",
        "source": "claim", "exit_code": null, "file": "a.md",
    });
    p.append("20260101T000000.000000Z-000000", "slow", "inbox", claim);
    p.process().output().unwrap();
    assert_eq!(
        p.read("runs/20260101T000000.000000Z-000000/message.md"),
        "---\nid: 20260101T000000.000000Z-000000\nmachine: slow\ncustom: kept\ntrigger: inbox\nstate: work\n---\n# Body\r\n"
    );
    assert_eq!(
        p.events("20260101T000000.000000Z-000000").last().unwrap()["cause"],
        "crash"
    );
}

/// `decree <args>` in the project.
fn decree(p: &Project, args: &[&str]) -> Command {
    let mut cmd = common::decree_at(p.tmp.path());
    cmd.env("NO_COLOR", "1").args(args);
    cmd
}

/// Run `20260101T000000.000000Z-000000` of `slow` to `done`.
fn finished_run(p: &Project) {
    fs::remove_file(p.tmp.path().join("sleep.flag")).unwrap();
    p.write(
        "inbox/20260101T000000.000000Z-000000.md",
        "---\nid: 20260101T000000.000000Z-000000\nmachine: slow\n---\n",
    );
    p.process().assert().success();
    assert_eq!(
        p.events("20260101T000000.000000Z-000000").last().unwrap()["type"],
        "run_finished"
    );
}

#[test]
fn finished_run_is_read_from_its_last_line_only() {
    let p = Project::new();
    finished_run(&p);
    // A line in the middle that is not JSON: only the last line of a finished run is read.
    let path = p
        .run_dir("20260101T000000.000000Z-000000")
        .join("events.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    let (first, rest) = text.split_once('\n').unwrap();
    let corrupt = format!("{first}\nnot json\n{rest}");
    fs::write(&path, &corrupt).unwrap();

    let out = decree(&p, &["status", "--all"])
        .assert()
        .success()
        .get_output()
        .clone();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(stdout.contains("  finished: 1\n    done: 1\n"), "{stdout}");
    assert!(
        stdout.contains("20260101T000000.000000Z-000000  slow  `done`"),
        "{stdout}"
    );
    assert!(!stdout.contains("interrupted"), "{stdout}");

    p.process().assert().success();
    assert_eq!(fs::read_to_string(&path).unwrap(), corrupt);
}

#[test]
fn finished_run_retried_continues_after_run_finished() {
    let p = Project::new();
    finished_run(&p);
    let before_events = p.events("20260101T000000.000000Z-000000");
    let before = p.order().len();
    decree(
        &p,
        &["retry", "20260101T000000.000000Z-000000", "--state", "work"],
    )
    .assert()
    .success();
    decree(&p, &["daemon", "--once"]).assert().success();
    let events = p.events("20260101T000000.000000Z-000000");
    assert_eq!(events[..before_events.len()], before_events[..]);
    assert_eq!(events[before_events.len() - 1]["type"], "run_finished");
    assert_eq!(events[before_events.len()]["source"], "retry");
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    assert_eq!(last_state(&events), "done");
    assert_eq!(
        p.order()[before..],
        ["root_entry", "work_entry", "work", "work_exit", "root_exit"]
    );
}

/// `run_finished` is in the log a moment before the run's process drops its lock: whoever reads
/// it and retries at once is not refused.
#[test]
fn a_finished_run_whose_lock_is_about_to_drop_is_retried() {
    let p = Project::new();
    finished_run(&p);
    let id = "20260101T000000.000000Z-000000";
    let holder = common::hold_lock(&p.run_dir(id).join(".lock"), "1 0");
    let letting_go = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(holder);
    });
    decree(&p, &["retry", id, "--state", "work"])
        .assert()
        .success();
    letting_go.join().unwrap();

    // Held for good, it is active.
    let _holder = common::hold_lock(&p.run_dir(id).join(".lock"), "1 0");
    let out = decree(&p, &["retry", id]).assert().failure();
    assert!(stderr(out.get_output()).contains("is active"));
}

/// The same for a reply to a run that has just started to wait.
#[test]
fn a_waiting_run_whose_lock_is_about_to_drop_takes_a_reply() {
    let p = Project::new();
    p.write("inbox/a.md", "---\nmachine: ask\n---\n");
    p.process().assert().success();
    let run = fs::read_dir(p.tmp.path().join(".decree/runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let id = run.file_name().into_string().unwrap();
    assert_eq!(p.events(&id).last().unwrap()["type"], "waiting");
    let holder = common::hold_lock(&p.run_dir(&id).join(".lock"), "1 0");
    let letting_go = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(holder);
    });
    decree(&p, &["reply", &id, "approve"]).assert().success();
    letting_go.join().unwrap();
    p.process().assert().success();
    assert_eq!(last_state(&p.events(&id)), "done");
}
