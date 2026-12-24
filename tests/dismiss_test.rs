//! `decree dismiss` (docs/reference/cli.md, Dismiss): a failed run someone dealt with needs no
//! one and holds nothing, its history stays, and `decree retry` still continues it. Each test
//! builds its own `.decree/` in a temp directory.

use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use tempfile::TempDir;

mod common;
#[path = "common/schema.rs"]
mod schema;

/// Fails while `bad` exists, and holds its machine then.
const WORK: &str = "\
name: NAME
description: One script.
initial: work
states:
  work:
    invoke: work
    transitions: { done: done, error: failed }
  done: { final: true }
  failed: { final: true }
";

const PARENT: &str = "\
name: parent
description: Run a as a child.
initial: child
states:
  child:
    invoke: { machine: a }
    transitions: { done: done, error: failed }
  done: { final: true }
  failed: { final: true }
";

const A1: &str = "20260101T000000.000001Z-00000a";
const A2: &str = "20260101T000000.000002Z-00000b";
const B1: &str = "20260101T000000.000003Z-00000c";

struct Project {
    tmp: TempDir,
}

impl Project {
    fn new() -> Project {
        let p = Project {
            tmp: TempDir::new().unwrap(),
        };
        for name in ["a", "b"] {
            common::write_file(
                &p.decree().join(format!("machines/{name}/machine.yml")),
                WORK.replace("NAME", name),
            );
        }
        common::write_file(&p.decree().join("machines/parent/machine.yml"), PARENT);
        common::write_script(
            &p.decree().join("scripts/work"),
            "#!/usr/bin/env bash\n[ ! -e bad ] && exit\n\
             [ -e holds ] && echo 'Look here.' > \"$DECREE_RUN_DIR/hold\"\nexit 1\n",
        );
        fs::create_dir_all(p.decree().join("inbox")).unwrap();
        fs::write(p.tmp.path().join("bad"), "").unwrap();
        p
    }

    fn decree(&self) -> PathBuf {
        self.tmp.path().join(".decree")
    }

    fn queue(&self, id: &str, machine: &str) {
        fs::write(
            self.decree().join(format!("inbox/{id}.md")),
            format!("---\nid: {id}\nmachine: {machine}\n---\n"),
        )
        .unwrap();
    }

    /// Exit code, stdout, stderr.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = common::std_decree_at(self.tmp.path())
            .env("NO_COLOR", "1")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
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

    fn status(&self) -> Value {
        self.json(&["status", "--format", "json"], schema::CLI_STATUS_SCHEMA)
    }

    fn dismiss(&self, args: &[&str]) -> Value {
        let args = [&["dismiss", "--format", "json"], args].concat();
        self.json(&args, schema::CLI_DISMISS_SCHEMA)["dismissed"].clone()
    }

    fn attention(&self, id: &str) -> bool {
        self.decree().join(format!("attention/{id}.md")).exists()
    }

    fn log(&self, id: &str) -> String {
        fs::read_to_string(self.decree().join(format!("runs/{id}/events.jsonl"))).unwrap()
    }
}

/// The run leaves `failed` and `.decree/attention/`; its log is as it was. A retry that fails
/// again is a new failure.
#[test]
fn a_dismissed_run_needs_no_one_and_keeps_its_history() {
    let p = Project::new();
    p.queue(A1, "a");
    p.run(&["daemon", "--once"]);
    assert!(p.attention(A1));
    let log = p.log(A1);

    assert_eq!(p.dismiss(&[A1, "-m", "Fixed by hand."]), json!([A1]));
    assert!(!p.attention(A1));
    assert_eq!(p.log(A1), log);
    let doc = p.status();
    assert_eq!(doc["runs"]["finished"]["dismissed"][0]["id"], A1);
    assert_eq!(doc["runs"]["finished"].get("failed"), None);
    let one = p.json(
        &["status", A1, "--format", "json"],
        schema::CLI_STATUS_SCHEMA,
    );
    assert_eq!(one["dismissed"]["note"], "Fixed by hand.");
    let (_, text, _) = p.run(&["status", A1]);
    assert!(text.contains(": Fixed by hand."), "{text}");
    // Again: nothing to do, and the first note stays. A daemon's start brings nothing back.
    assert_eq!(p.dismiss(&[A1, "-m", "Other."]), json!([]));
    p.run(&["daemon", "--once"]);
    assert!(!p.attention(A1));

    assert_eq!(p.run(&["retry", A1]).0, 0);
    p.run(&["daemon", "--once"]);
    assert!(p.attention(A1));
    assert_eq!(p.status()["runs"]["finished"]["failed"][0]["id"], A1);
}

/// `--failed` takes every failed run, `--machine` only a machine's.
#[test]
fn failed_runs_are_dismissed_by_machine_or_all_at_once() {
    let p = Project::new();
    p.queue(A1, "a");
    p.queue(A2, "a");
    p.queue(B1, "b");
    p.run(&["daemon", "--once"]);
    assert_eq!(p.dismiss(&["--machine", "a", "--failed"]), json!([A1, A2]));
    assert!(p.attention(B1));
    assert_eq!(p.dismiss(&["--failed"]), json!([B1]));
    let (code, text, _) = p.run(&["dismiss", "--failed"]);
    assert_eq!((code, text.as_str()), (0, "no failed run to dismiss\n"));
    // Neither a run nor `--failed`, or both, is a mistake; so is a machine there is not.
    assert_eq!(p.run(&["dismiss"]).0, 2);
    assert_eq!(p.run(&["dismiss", "--machine", "a"]).0, 2);
    assert_eq!(p.run(&["dismiss", A1, "--failed"]).0, 2);
    let (code, _, err) = p.run(&["dismiss", "--failed", "--machine", "nope"]);
    assert_eq!(code, 1);
    assert!(err.contains("nope"), "{err}");
}

/// The run held its machine; once dismissed, the machine's next message runs.
#[test]
fn dismissing_a_run_that_holds_lets_the_queue_go_on() {
    let p = Project::new();
    fs::write(p.tmp.path().join("holds"), "").unwrap();
    p.queue(A1, "a");
    p.queue(A2, "a");
    p.run(&["daemon", "--once"]);
    assert!(p.decree().join(format!("inbox/{A2}.md")).exists());
    fs::remove_file(p.tmp.path().join("bad")).unwrap();
    p.dismiss(&[A1]);
    p.run(&["daemon", "--once"]);
    assert_eq!(p.status()["runs"]["finished"]["done"][0]["id"], A2);
}

/// The failed child runs below it go with it, and a retry of the child, which redrives the
/// parent, clears both.
#[test]
fn a_parents_failed_child_runs_go_with_it() {
    let p = Project::new();
    p.queue(A1, "parent");
    p.run(&["daemon", "--once"]);
    let doc = p.status();
    let child = doc["runs"]["finished"]["failed"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|r| r["id"].as_str().filter(|id| *id != A1))
        .unwrap()
        .to_string();
    let dismissed = p.dismiss(&[A1]);
    assert_eq!(dismissed.as_array().unwrap().len(), 2, "{dismissed}");
    assert_eq!(p.status()["runs"]["finished"].get("failed"), None);
    fs::remove_file(p.tmp.path().join("bad")).unwrap();
    assert_eq!(p.run(&["retry", &child]).0, 0);
    p.run(&["daemon", "--once"]);
    let finished = &p.status()["runs"]["finished"];
    assert_eq!(finished["done"].as_array().unwrap().len(), 2, "{finished}");
}

/// Only a failed run can be dismissed, and one that cannot be stops them all.
#[test]
fn only_a_failed_run_is_dismissed() {
    let p = Project::new();
    p.queue(A1, "a");
    p.run(&["daemon", "--once"]);
    fs::remove_file(p.tmp.path().join("bad")).unwrap();
    p.queue(A2, "a");
    p.run(&["daemon", "--once"]);
    let (code, _, err) = p.run(&["dismiss", A1, A2]);
    assert_eq!(code, 1);
    assert!(err.contains("finished in `done`"), "{err}");
    assert!(p.attention(A1));
    p.queue(B1, "b");
    assert_eq!(p.run(&["cancel", B1]).0, 0);
    let (code, _, err) = p.run(&["dismiss", B1]);
    assert_eq!(code, 1);
    assert!(err.contains("was cancelled"), "{err}");
    let (code, _, err) = p.run(&["dismiss", "20260101T000000.000009Z-00000f"]);
    assert_eq!(code, 1, "{err}");
}
