//! Idempotency keys (docs/reference/messages.md, Retries): `decree emit --idempotency-key`
//! run twice queues once and prints the first id; a key kept longer than 24 hours is new
//! again, and the writer deletes the expired files; a file written into `inbox/` with a key
//! already taken becomes a failed `invalid_message` run that holds nothing; a full queue
//! answers a retry with the first id, not a refusal. The socket's side is in
//! `socket_test.rs`. Each test builds its own `.decree/` in a temp directory.

use assert_cmd::Command;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

mod common;
use common::write_script;

/// Asks a person, then finishes; at most `QUEUE` of its messages wait.
const GATE: &str = "\
name: gate
description: Waits for a person.
queue: QUEUE
initial: approval
states:
  approval:
    invoke:
      reply:
        question: Go on?
        notify: ask
    transitions:
      approve: { target: done, description: Go on. }
      stop: { target: done, description: Stop. }
  done: { final: true }
  failed: { final: true }
";

struct Project {
    tmp: TempDir,
}

impl Project {
    fn new(queue: u32) -> Project {
        let tmp = TempDir::new().unwrap();
        let decree = tmp.path().join(".decree");
        for dir in ["inbox", "runs"] {
            fs::create_dir_all(decree.join(dir)).unwrap();
        }
        common::write_file(
            &decree.join("machines/gate/machine.yml"),
            GATE.replace("QUEUE", &queue.to_string()),
        );
        write_script(
            &decree.join("machines/gate/scripts/ask"),
            "#!/usr/bin/env bash\n",
        );
        Project { tmp }
    }

    fn decree(&self) -> PathBuf {
        self.tmp.path().join(".decree")
    }

    fn cmd(&self) -> Command {
        let mut cmd = common::decree_at(self.tmp.path());
        cmd.env("NO_COLOR", "1");
        for var in [
            "DECREE_MESSAGE_ID",
            "DECREE_MACHINE",
            "DECREE_STATE",
            "TRACEPARENT",
            "TRACESTATE",
        ] {
            cmd.env_remove(var);
        }
        cmd
    }

    /// `decree emit --machine gate [--idempotency-key <key>]` with `body` on stdin.
    fn emit(&self, key: Option<&str>, body: &str, extra: &[&str]) -> std::process::Output {
        let mut cmd = self.cmd();
        cmd.args(["emit", "--machine", "gate"]).args(extra);
        if let Some(key) = key {
            cmd.args(["--idempotency-key", key]);
        }
        cmd.write_stdin(body).output().unwrap()
    }

    fn daemon_once(&self) -> std::process::Output {
        self.cmd().args(["daemon", "--once"]).output().unwrap()
    }

    /// Every message in `inbox/` and every run's `message.md` whose frontmatter has
    /// `idempotency_key: <key>`.
    fn with_key(&self, key: &str) -> Vec<PathBuf> {
        let line = format!("idempotency_key: {key}\n");
        let mut found = Vec::new();
        for name in names(&self.decree().join("inbox")) {
            let path = self.decree().join("inbox").join(name);
            if fs::read_to_string(&path).is_ok_and(|t| t.contains(&line)) {
                found.push(path);
            }
        }
        for id in names(&self.decree().join("runs")) {
            let path = self.decree().join("runs").join(id).join("message.md");
            if fs::read_to_string(&path).is_ok_and(|t| t.contains(&line)) {
                found.push(path);
            }
        }
        found
    }

    fn keys(&self) -> Vec<String> {
        names(&self.decree().join("keys"))
    }

    fn events(&self, id: &str) -> Vec<Value> {
        fs::read_to_string(self.decree().join("runs").join(id).join("events.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// The names in `dir` not starting with `.`, sorted; none when it is missing.
fn names(dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The id `decree emit` printed, which must have succeeded.
fn emitted(output: &std::process::Output) -> String {
    assert!(output.status.success(), "{}", stderr(output));
    stdout(output).trim().to_string()
}

/// AC: `decree emit --idempotency-key k1` run again, with the same or a different body,
/// prints the first id and exits 0, and `inbox/` and `runs/` hold one message with `k1`:
/// while it is queued, and after its run claimed it.
#[test]
fn a_repeated_emit_prints_the_first_id_and_queues_once() {
    let p = Project::new(10);
    let first = emitted(&p.emit(Some("k1"), "Hello.\n", &[]));
    assert_eq!(emitted(&p.emit(Some("k1"), "Hello.\n", &[])), first);
    assert_eq!(
        emitted(&p.emit(Some("k1"), "Something else.\n", &[])),
        first
    );
    assert_eq!(p.with_key("k1").len(), 1, "{:?}", p.with_key("k1"));
    let queued = fs::read_to_string(p.decree().join("inbox").join(format!("{first}.md"))).unwrap();
    assert!(queued.contains("idempotency_key: k1\n"), "{queued}");
    assert!(queued.ends_with("Hello.\n"), "{queued}");

    // Claimed: its run waits for a reply; a retry still gets its id, and the JSON says so.
    assert!(p.daemon_once().status.success());
    let out = p.emit(Some("k1"), "Hello.\n", &["--format", "json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["id"], first.as_str());
    assert_eq!(json["duplicate"], true);
    assert_eq!(
        json["path"],
        format!(".decree/runs/{first}/message.md").as_str()
    );
    assert_eq!(
        p.with_key("k1"),
        vec![p.decree().join("runs").join(&first).join("message.md")]
    );

    // Another key, and no key, queue as before.
    let other = emitted(&p.emit(Some("k2"), "Hello.\n", &[]));
    assert_ne!(other, first);
    let plain = p.emit(None, "Hello.\n", &["--format", "json"]);
    let json: Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert!(json.get("duplicate").is_none(), "{json}");
}

/// The frontmatter's `idempotency_key` is the key; `--idempotency-key` overrides it, as
/// `--machine` does. A key that is not 1 to 255 printable ASCII is refused.
#[test]
fn the_flag_overrides_the_frontmatter_and_a_bad_key_is_refused() {
    let p = Project::new(10);
    let whole = |key: &str| format!("---\nmachine: gate\nidempotency_key: {key}\n---\nHi.\n");
    let mut cmd = p.cmd();
    let first = emitted(
        &cmd.arg("emit")
            .write_stdin(whole("from-file"))
            .output()
            .unwrap(),
    );
    let mut cmd = p.cmd();
    let again = emitted(
        &cmd.arg("emit")
            .write_stdin(whole("from-file"))
            .output()
            .unwrap(),
    );
    assert_eq!(again, first);
    // The flag wins: a new key, a new message, holding the flag's key.
    let mut cmd = p.cmd();
    let flagged = emitted(
        &cmd.args(["emit", "--idempotency-key", "from-flag"])
            .write_stdin(whole("from-file"))
            .output()
            .unwrap(),
    );
    assert_ne!(flagged, first);
    assert_eq!(p.with_key("from-flag").len(), 1);
    assert_eq!(p.with_key("from-file").len(), 1);

    let long = "x".repeat(256);
    for bad in ["", long.as_str(), "tab\there"] {
        let out = p.emit(Some(bad), "Hi.\n", &[]);
        assert_eq!(out.status.code(), Some(1), "{bad:?}");
        assert!(
            stderr(&out).contains("`idempotency_key` must be"),
            "{}",
            stderr(&out)
        );
    }
    let mut cmd = p.cmd();
    let out = cmd.arg("emit").write_stdin(whole("[1]")).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("stdin: line 3: `idempotency_key` must be a string"),
        "{}",
        stderr(&out)
    );
}

/// AC: a key recorded 25 hours ago is new again: the message is queued, and the expired key
/// files are gone. Sets the recorded time in the key's file; nothing sleeps.
#[test]
fn a_key_kept_25_hours_is_new_again_and_expired_files_are_deleted() {
    let p = Project::new(10);
    let first = emitted(&p.emit(Some("k3"), "Hello.\n", &[]));
    let keys = p.keys();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_eq!(keys[0].len(), 64, "named by the hex SHA-256 of the key");
    let ago = (chrono::Utc::now() - chrono::TimeDelta::hours(25))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let record = |id: &str| format!("{{\"id\":\"{id}\",\"time\":\"{ago}\"}}\n");
    fs::write(p.decree().join("keys").join(&keys[0]), record(&first)).unwrap();
    // Another expired key, never seen again: the next writer deletes it too.
    let stale = p.decree().join("keys").join("0".repeat(64));
    fs::write(&stale, record("20261101T000000.000000Z-000000")).unwrap();

    let second = emitted(&p.emit(Some("k3"), "Hello.\n", &[]));
    assert_ne!(second, first, "queued as new");
    assert_eq!(p.with_key("k3").len(), 2);
    assert!(!stale.exists(), "the expired file is gone");
    assert_eq!(
        p.keys(),
        keys,
        "only k3's file, now recorded for the new id"
    );
    let text = fs::read_to_string(p.decree().join("keys").join(&keys[0])).unwrap();
    assert!(text.contains(&second), "{text}");
    // And kept again: a retry now gets the second id.
    assert_eq!(emitted(&p.emit(Some("k3"), "Hello.\n", &[])), second);
}

/// AC: a file written straight into `inbox/` with a key already taken becomes a failed
/// `invalid_message` run naming the first id, whose attention file does not hold: the next
/// message runs. A file with a new key records it, so a later emit with it is a duplicate.
#[test]
fn an_inbox_file_with_a_taken_key_is_rejected_and_holds_nothing() {
    let p = Project::new(10);
    let first = emitted(&p.emit(Some("k4"), "Hello.\n", &[]));
    common::write_file(
        &p.decree().join("inbox/retry.md"),
        "---\nmachine: gate\nidempotency_key: k4\n---\nAgain.\n",
    );
    let out = p.daemon_once();
    // A failed inbox run: `daemon --once` exits 1 once the inbox is drained.
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let retry = common::run_of(&p.decree(), "retry.md");
    let reason = format!("duplicate idempotency_key; first queued as {first}");
    let events = p.events(&retry);
    assert_eq!(events[0]["type"], "transition");
    assert_eq!(events[0]["source"], "invalid_message");
    assert_eq!(events[0]["to"], "failed");
    assert_eq!(events[0]["error"], reason.as_str());
    assert!(stderr(&out).contains(&reason), "{}", stderr(&out));
    let attention =
        fs::read_to_string(p.decree().join("attention").join(format!("{retry}.md"))).unwrap();
    assert!(attention.contains("holds: false"), "{attention}");
    // The first run still waits; the key still names it.
    assert_eq!(p.events(&first).last().unwrap()["type"], "waiting");
    assert_eq!(emitted(&p.emit(Some("k4"), "Hello.\n", &[])), first);

    // Nothing holds the queue: a new message runs. A file with a new key records it.
    common::write_file(
        &p.decree().join("inbox/new.md"),
        "---\nmachine: gate\nidempotency_key: k5\n---\nNew.\n",
    );
    let out = p.daemon_once();
    assert!(out.status.success(), "{}", stderr(&out));
    let new = common::run_of(&p.decree(), "new.md");
    assert_eq!(p.events(&new).last().unwrap()["type"], "waiting");
    assert_eq!(emitted(&p.emit(Some("k5"), "Hello.\n", &[])), new);
    assert_eq!(p.with_key("k5").len(), 1);
}

/// AC: `queue: 1`, full with the message a key queued: its retry gets the first id and
/// exits 0, not 75; another message is still refused.
#[test]
fn a_retry_into_a_full_queue_gets_the_first_id() {
    let p = Project::new(1);
    let first = emitted(&p.emit(Some("k7"), "Hello.\n", &[]));
    let out = p.emit(Some("k7"), "Hello.\n", &["--format", "json"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["id"], first.as_str());
    assert_eq!(json["duplicate"], true);
    assert_eq!(json["path"], format!(".decree/inbox/{first}.md").as_str());
    assert_eq!(p.emit(Some("k8"), "Hello.\n", &[]).status.code(), Some(75));
    assert_eq!(p.emit(None, "Hello.\n", &[]).status.code(), Some(75));
    assert_eq!(names(&p.decree().join("inbox")).len(), 1);
}
