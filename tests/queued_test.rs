//! A message still in `inbox/` (docs/reference/cli.md, `status`, `cancel` and `emit`): `decree
//! status <id>` answers for it with its place among its machine's messages, `decree cancel`
//! ends it before anything of it runs and keeps its history, `decree emit` says when no daemon
//! will run it, and one a crash caught as it was claimed is not lost. Each test builds its own
//! `.decree/` in a temp directory.

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;
#[path = "common/schema.rs"]
mod schema;

const MACHINE: &str = "\
name: NAME
description: One script.
initial: work
states:
  work:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

const A1: &str = "20260101T000000.000001Z-00000a";
const B1: &str = "20260101T000000.000002Z-00000b";
const A2: &str = "20260101T000000.000003Z-00000c";

struct Project {
    tmp: TempDir,
}

impl Project {
    fn new() -> Project {
        let p = Project {
            tmp: TempDir::new().unwrap(),
        };
        for name in ["a", "b"] {
            let dir = p.decree().join("machines").join(name);
            common::write_file(&dir.join("machine.yml"), MACHINE.replace("NAME", name));
            common::write_script(
                &dir.join("scripts/work"),
                "#!/usr/bin/env bash\necho \"$DECREE_MESSAGE_ID\" >> ran.log\n",
            );
        }
        fs::create_dir_all(p.decree().join("inbox")).unwrap();
        p
    }

    fn decree(&self) -> PathBuf {
        self.tmp.path().join(".decree")
    }

    fn queue(&self, id: &str, frontmatter: &str) {
        fs::write(
            self.decree().join(format!("inbox/{id}.md")),
            format!("---\nid: {id}\n{frontmatter}\n---\n"),
        )
        .unwrap();
    }

    fn cmd(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = common::std_decree_at(self.tmp.path());
        cmd.env("NO_COLOR", "1").args(args);
        cmd
    }

    /// Exit code, stdout, stderr.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let mut child = self
            .cmd(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that reads no stdin may have closed it.
        let _ = child.stdin.take().unwrap().write_all(b"Hello.\n");
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn json(&self, args: &[&str], schema: &str) -> Value {
        let (code, out, err) = self.run(args);
        assert_eq!(code, 0, "{args:?}: {err}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        let errors = schema::errors(&schema::validator(schema), &doc);
        assert!(errors.is_empty(), "{errors:#?}");
        doc
    }

    fn events(&self, id: &str) -> Vec<Value> {
        let text =
            fs::read_to_string(self.decree().join(format!("runs/{id}/events.jsonl"))).unwrap();
        let errors = schema::events_errors(&schema::events_validator(), &text);
        assert!(errors.is_empty(), "{errors:#?}");
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn ran(&self) -> String {
        fs::read_to_string(self.tmp.path().join("ran.log")).unwrap_or_default()
    }
}

#[test]
fn status_answers_for_a_queued_message_with_its_position() {
    let p = Project::new();
    p.queue(A1, "machine: a");
    p.queue(B1, "machine: b");
    p.queue(A2, "machine: a");
    let status = |id: &str| {
        p.json(
            &["status", id, "--format", "json"],
            schema::CLI_STATUS_SCHEMA,
        )
    };
    assert_eq!(
        status(A2),
        json!({
            "id": A2, "machine": "a", "status": "queued", "state": null, "events": [],
            "position": 2, "held": false,
        })
    );
    // Another machine's messages are not ahead of it.
    assert_eq!(status(B1)["position"], 1);
    let (code, text, _) = p.run(&["status", A2]);
    assert_eq!(code, 0);
    assert!(
        text.contains("status: queued, number 2 of `a`'s messages in .decree/inbox/"),
        "{text}"
    );

    // Paused: every machine is held.
    p.run(&["pause"]);
    assert_eq!(status(A2)["held"], true);
    p.run(&["resume"]);

    // Once it ran it is a run, and an unknown id is an error as before.
    p.run(&["daemon", "--once"]);
    assert_eq!(status(A2)["status"], "finished");
    assert!(status(A2).get("position").is_none());
    let (code, out, err) = p.run(&["status", "nope", "--format", "json"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(err, "error: no run nope in .decree/runs/\n");
}

/// A queued reply is no run, and `status` has none for its id.
#[test]
fn a_queued_reply_is_neither_a_run_nor_cancelled() {
    let p = Project::new();
    p.queue(A1, "to: x\nevent: approve");
    let (code, _, err) = p.run(&["status", A1]);
    assert_eq!(code, 1);
    assert!(err.contains(&format!("no run {A1}")), "{err}");
    let (code, _, err) = p.run(&["cancel", A1]);
    assert_eq!(code, 1);
    assert!(err.contains("is a queued reply, not a run"), "{err}");
    assert!(p.decree().join(format!("inbox/{A1}.md")).exists());
}

#[test]
fn a_queued_message_is_cancelled_before_it_runs_and_can_be_retried() {
    let p = Project::new();
    p.queue(A1, "machine: a");
    p.queue(A2, "machine: a");
    assert_eq!(
        p.json(
            &["cancel", A1, "-m", "not now", "--format", "json"],
            schema::CLI_CANCEL_SCHEMA
        ),
        json!({ "cancelled": [A1] })
    );
    assert!(!p.decree().join(format!("inbox/{A1}.md")).exists());
    let (_, text, _) = p.run(&["cancel", A2]);
    assert_eq!(
        text,
        format!("cancelled queued message {A2}; nothing of it ran\n")
    );
    // Neither runs, neither needs anyone, and the history shows both.
    assert_eq!(p.run(&["daemon", "--once"]).0, 0);
    assert_eq!(p.ran(), "");
    let events = p.events(A1);
    assert_eq!(events[0]["event"], "claimed");
    assert_eq!(events[1]["event"], "cancel");
    assert_eq!(events[1]["note"], "not now");
    assert_eq!(events[2]["cancelled"], true);
    let doc = p.json(&["status", "--format", "json"], schema::CLI_STATUS_SCHEMA);
    assert_eq!(doc["attention"], json!([]));
    assert_eq!(
        doc["runs"]["finished"]["cancelled"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // `retry` runs it after all.
    assert_eq!(p.run(&["retry", A1]).0, 0);
    assert_eq!(p.run(&["daemon", "--once"]).0, 0);
    assert_eq!(p.ran(), format!("{A1}\n"));
    assert_eq!(p.events(A1).last().unwrap()["state"], "done");
}

/// `emit` queues the message whether or not a daemon runs its machine, and says which.
#[test]
fn emit_says_when_no_daemon_runs_the_machine() {
    let p = Project::new();
    let emit = |machine: &str| {
        let args = ["emit", "--machine", machine, "--format", "json"];
        let (code, out, err) = p.run(&args);
        assert_eq!(code, 0, "{err}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        let errors = schema::errors(&schema::validator(schema::CLI_EMIT_SCHEMA), &doc);
        assert!(errors.is_empty(), "{errors:#?}");
        (doc["daemon"].clone(), err)
    };
    let none = "decree emit: no daemon that runs `a` is running; the message waits for \
                `decree daemon --once` or `decree daemon`\n";
    assert_eq!(emit("a"), (json!(false), none.to_string()));

    let mut daemon = p
        .cmd(&["daemon", "--machine", "a"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !p.decree().join("daemon.sock").exists() {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(10));
    }
    let a = emit("a");
    let b = emit("b");
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(a, (json!(true), String::new()));
    assert_eq!(b.0, false);
    // Killed, it runs nothing, though its registration is still there.
    assert_eq!(emit("a").0, false);
}

/// A crash between claiming a message and its first event leaves a run with no event, or a
/// run folder without its message: the first says it was interrupted and `retry` runs it, the
/// second is claimed as if new.
#[test]
fn a_message_a_crash_caught_at_its_claim_is_not_lost() {
    let p = Project::new();
    p.queue(A1, "machine: a");
    let run = p.decree().join(format!("runs/{A1}"));
    fs::create_dir_all(&run).unwrap();
    fs::rename(
        p.decree().join(format!("inbox/{A1}.md")),
        run.join("message.md"),
    )
    .unwrap();
    p.queue(A2, "machine: a");
    fs::create_dir_all(p.decree().join(format!("runs/{A2}"))).unwrap();

    p.run(&["daemon", "--once"]);
    assert_eq!(p.ran(), format!("{A2}\n"));
    assert_eq!(p.events(A1).last().unwrap()["type"], "interrupted");
    assert_eq!(p.run(&["retry", A1]).0, 0);
    assert_eq!(p.run(&["daemon", "--once"]).0, 0);
    assert_eq!(p.ran(), format!("{A2}\n{A1}\n"));
}
