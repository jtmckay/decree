//! A machine's `queue` bound (docs/reference/machines.md, Concurrency): `decree emit` into a
//! full queue exits 75 and adds no file, a script's `decree emit` sees the same 75, a reply
//! is never refused, two emits racing for one place queue one, a cron file firing into a full
//! queue is skipped, and `decree status` shows `<waiting>/<n>`. Each test builds its own
//! `.decree/` in a temp directory.

use assert_cmd::Command;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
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

/// Emits a message for `gate` and keeps what `decree emit` exited with.
const FEEDER: &str = "\
name: feeder
description: Feeds gate.
initial: work
states:
  work:
    invoke: feed
    emits: [gate]
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

const FEED: &str = r#"#!/usr/bin/env bash
code=0
echo 'from a script' | "${DECREE}" emit --machine gate 2> "$DECREE_RUN_DIR/emit.err" || code=$?
echo "$code" > "$DECREE_RUN_DIR/emit.code"
"#;

const FULL: &str = "machine `gate`'s queue is full (2 waiting); try again later";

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
        fs::write(decree.join("processed.md"), "").unwrap();
        common::write_file(
            &decree.join("machines/gate/machine.yml"),
            GATE.replace("QUEUE", &queue.to_string()),
        );
        common::write_file(&decree.join("machines/feeder/machine.yml"), FEEDER);
        write_script(
            &decree.join("machines/gate/scripts/ask"),
            "#!/usr/bin/env bash\n",
        );
        write_script(&decree.join("machines/feeder/scripts/feed"), FEED);
        Project { tmp }
    }

    fn decree(&self) -> PathBuf {
        self.tmp.path().join(".decree")
    }

    fn inbox(&self) -> Vec<String> {
        sorted_names(&self.decree().join("inbox"))
    }

    /// Place a message for `machine` straight in `inbox/`, as a person or program may.
    fn place(&self, name: &str, machine: &str) {
        common::write_file(
            &self.decree().join("inbox").join(name),
            format!("---\nmachine: {machine}\n---\nPlaced.\n"),
        );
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

    fn emit(&self, machine: &str) -> std::process::Output {
        self.cmd()
            .args(["emit", "--machine", machine])
            .write_stdin("Hello.\n")
            .output()
            .unwrap()
    }

    fn daemon_once(&self) -> std::process::Output {
        self.cmd().args(["daemon", "--once"]).output().unwrap()
    }

    fn events(&self, id: &str) -> Vec<Value> {
        fs::read_to_string(self.decree().join("runs").join(id).join("events.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn runs(&self) -> Vec<String> {
        sorted_names(&self.decree().join("runs"))
    }
}

fn sorted_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// AC: `queue: 2` and two of its messages waiting: `decree emit` exits 75 with the message,
/// and adds no file. A message for another machine is not refused, and a file placed
/// straight in `inbox/` counts.
#[test]
fn emit_into_a_full_queue_exits_75_and_adds_no_file() {
    let p = Project::new(2);
    assert!(p.emit("gate").status.success());
    p.place("placed.md", "gate");
    let before = p.inbox();
    assert_eq!(before.len(), 2);
    let out = p.emit("gate");
    assert_eq!(out.status.code(), Some(75), "{}", stderr(&out));
    assert!(stderr(&out).contains(FULL), "{}", stderr(&out));
    assert!(out.stdout.is_empty());
    assert_eq!(p.inbox(), before);
    // Another machine's queue is its own; an invalid emit keeps exit 1.
    assert!(p.emit("feeder").status.success());
    assert_eq!(p.emit("nobody").status.code(), Some(1));
}

/// A script's `decree emit` into a full queue exits 75, so the script can tell full from
/// invalid.
#[test]
fn a_scripts_emit_into_a_full_queue_exits_75() {
    let p = Project::new(2);
    p.place("a.md", "gate");
    p.place("b.md", "gate");
    assert!(p.emit("feeder").status.success());
    let out = p
        .cmd()
        .args(["daemon", "--once", "--machine", "feeder"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let run = p
        .runs()
        .into_iter()
        .find(|r| p.events(r)[0]["machine"] == "feeder")
        .unwrap();
    let dir = p.decree().join("runs").join(&run);
    let err = fs::read_to_string(dir.join("emit.err")).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("emit.code")).unwrap(),
        "75\n",
        "{err}"
    );
    assert!(fs::read_to_string(dir.join("emit.err"))
        .unwrap()
        .contains(FULL));
    assert_eq!(p.inbox().len(), 2);
}

/// AC: with the queue full, `decree reply` to a waiting run of the machine is queued and
/// delivered.
#[test]
fn a_reply_is_queued_and_delivered_into_a_full_queue() {
    let p = Project::new(2);
    assert!(p.emit("gate").status.success());
    let out = p.daemon_once();
    assert!(out.status.success(), "{}", stderr(&out));
    let run = p.runs().pop().unwrap();
    let wait_id = p.events(&run).last().unwrap()["wait_id"]
        .as_str()
        .unwrap()
        .to_string();
    p.place("a.md", "gate");
    p.place("b.md", "gate");
    assert_eq!(p.emit("gate").status.code(), Some(75));

    let out = p
        .cmd()
        .args(["reply", &wait_id, "approve"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(p.inbox().len(), 3);
    let out = p.daemon_once();
    assert!(out.status.success(), "{}", stderr(&out));
    let events = p.events(&run);
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "received" && e["event"] == "approve"),
        "{events:?}"
    );
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    assert_eq!(events.last().unwrap()["state"], "done");
}

/// AC: `queue: 1` and an empty inbox: two `decree emit`s started at once queue exactly one,
/// and the other exits 75. Repeated, so the race is run more than once.
#[test]
fn two_emits_racing_for_one_place_queue_exactly_one() {
    let p = Project::new(1);
    for round in 0..8 {
        let children: Vec<_> = (0..2)
            .map(|_| {
                let mut cmd = common::std_decree_at(p.tmp.path());
                cmd.args(["emit", "--machine", "gate"])
                    .env_remove("DECREE_MESSAGE_ID")
                    .env_remove("DECREE_MACHINE")
                    .env_remove("DECREE_STATE")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let mut codes: Vec<i32> = children
            .into_iter()
            .map(|mut c| c.wait().unwrap().code().unwrap())
            .collect();
        codes.sort_unstable();
        assert_eq!(codes, [0, 75], "round {round}");
        let inbox = p.inbox();
        assert_eq!(inbox.len(), 1, "round {round}: {inbox:?}");
        fs::remove_file(p.decree().join("inbox").join(&inbox[0])).unwrap();
    }
}

/// AC: an `@reboot` cron file firing into a full queue queues nothing and prints the skip
/// once; its next firing, after the queue drained, is queued.
#[test]
fn a_cron_file_firing_into_a_full_queue_is_skipped_until_it_drains() {
    let p = Project::new(2);
    common::write_file(
        &p.decree().join("machines/gate/cron/boot.md"),
        "---\ncron: '@reboot'\n---\nAt start.\n",
    );
    p.place("a.md", "gate");
    p.place("b.md", "gate");
    // The daemon start fires the file into the full queue, then claims the two placed.
    let out = p.daemon_once();
    assert!(out.status.success(), "{}", stderr(&out));
    let skip = "cron gate/boot.md: machine `gate`'s queue is full; skipped";
    assert_eq!(stderr(&out).matches(skip).count(), 1, "{}", stderr(&out));
    assert_eq!(p.runs().len(), 2);
    assert!(p.inbox().is_empty());
    // The two runs wait for replies: claimed, so they do not count. The next start queues it.
    let out = p.daemon_once();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!stderr(&out).contains(skip), "{}", stderr(&out));
    assert_eq!(p.runs().len(), 3);
}

/// Every file in `dir`, hidden ones too, sorted.
fn all_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The queue lock is `.decree/cache/queues/<machine>.lock`, never in `inbox/`, which holds
/// only messages; a lock an earlier build left in `inbox/` is deleted at daemon start.
#[test]
fn the_queue_lock_lives_in_cache_and_the_daemon_deletes_one_left_in_inbox() {
    let p = Project::new(2);
    assert!(p.emit("gate").status.success());
    assert!(p.decree().join("cache/queues/gate.lock").is_file());
    let inbox = all_names(&p.decree().join("inbox"));
    assert_eq!(inbox.len(), 1, "{inbox:?}");
    assert!(inbox[0].ends_with(".md") && !inbox[0].starts_with('.'));

    common::write_file(&p.decree().join("inbox/.gate.queue.lock"), "");
    common::write_file(&p.decree().join("inbox/.gone.queue.lock"), "");
    let out = p.daemon_once();
    assert!(out.status.success(), "{}", stderr(&out));
    // The message was claimed; the two stale locks are gone with it.
    assert_eq!(all_names(&p.decree().join("inbox")), Vec::<String>::new());
    assert_eq!(p.runs().len(), 1);
}

/// `decree status` shows a bounded machine's queue as `<waiting>/<n>`, in text and JSON.
#[test]
fn status_shows_a_bounded_queue_as_waiting_of_n() {
    let p = Project::new(2);
    p.place("a.md", "gate");
    let out = p.cmd().arg("status").output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("gate 1/2"), "{text}");
    let out = p
        .cmd()
        .args(["status", "--format", "json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        json["queued"]["bounded"],
        serde_json::json!({ "gate": { "waiting": 1, "queue": 2 } })
    );
}
