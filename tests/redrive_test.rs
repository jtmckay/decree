//! `decree retry` of a child run redrives the parents that ended because of it
//! (docs/reference/cli.md, Retry; docs/reference/runs.md, Sub-machines): each waits on the
//! child again in its invoking state, and takes the child's result when it finishes. A
//! parent that went on to another state after the child's result is left alone, and its
//! attention file, once a person deleted it, stays deleted. Each test builds its own
//! `.decree/` in a temp directory and drives the `decree` binary; the socket's `retry` is
//! tested in `socket_test.rs`.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

mod common;
use common::write_script;
#[path = "common/schema.rs"]
mod schema;

/// One script, `work`, which fails until `fixed` exists in the project root.
const KID: &str = "\
name: kid
description: Fails until fixed.
initial: s
states:
  s:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

/// Invokes `kid`; its result is this run's event.
const MOM: &str = "\
name: mom
description: Invokes kid.
initial: run
states:
  run:
    invoke: { machine: { name: kid } }
    transitions: { done: done, error: failed }
  done: { final: true }
  failed: { final: true }
";

/// Invokes `mom`.
const GRAN: &str = "\
name: gran
description: Invokes mom.
initial: run
states:
  run:
    invoke: { machine: { name: mom } }
    transitions: { done: done, error: failed }
  done: { final: true }
  failed: { final: true }
";

/// Invokes `kid`, and on its `error` goes on to `cleanup` before ending `failed`.
const AUNT: &str = "\
name: aunt
description: Invokes kid, and cleans up after its error.
initial: run
states:
  run:
    invoke: { machine: { name: kid } }
    transitions: { done: done, error: cleanup }
  cleanup:
    transitions: { done: failed }
  done: { final: true }
  failed: { final: true }
";

struct Project {
    tmp: TempDir,
}

impl Project {
    fn new() -> Project {
        let tmp = TempDir::new().unwrap();
        let decree = tmp.path().join(".decree");
        for dir in ["inbox", "runs"] {
            fs::create_dir_all(decree.join(dir)).unwrap();
        }
        fs::write(decree.join("processed.md"), "").unwrap();
        for (name, text) in [("kid", KID), ("mom", MOM), ("gran", GRAN), ("aunt", AUNT)] {
            common::write_file(&decree.join(format!("machines/{name}/machine.yml")), text);
        }
        write_script(
            &decree.join("machines/kid/scripts/work"),
            "#!/usr/bin/env bash\n[ -e \"$DECREE_PROJECT_ROOT/fixed\" ]\n",
        );
        Project { tmp }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(".decree").join(rel)
    }

    fn output(&self, args: &[&str]) -> (Option<i32>, String, String) {
        let out = common::decree_at(self.tmp.path())
            .env("NO_COLOR", "1")
            .env_remove("DECREE_MESSAGE_ID")
            .env_remove("TRACEPARENT")
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Queue a message for `machine` and run one pass, in which its runs fail.
    fn fail(&self, machine: &str) {
        common::write_file(
            &self.path("inbox/a.md"),
            format!("---\nmachine: {machine}\n---\n# Work\n"),
        );
        let (code, _, stderr) = self.output(&["daemon", "--once"]);
        assert_eq!(code, Some(1), "{stderr}");
    }

    /// The one run of `machine`.
    fn run_of(&self, machine: &str) -> String {
        let runs: Vec<String> = fs::read_dir(self.path("runs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|id| {
                self.events(id)
                    .first()
                    .is_some_and(|e| e["machine"] == machine)
            })
            .collect();
        assert_eq!(runs.len(), 1, "{machine}: {runs:?}");
        runs[0].clone()
    }

    fn events(&self, id: &str) -> Vec<Value> {
        fs::read_to_string(self.path(&format!("runs/{id}/events.jsonl")))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// The state run `id` finished in, from its last event, `run_finished`.
    fn finished_in(&self, id: &str) -> String {
        let events = self.events(id);
        let last = events.last().unwrap();
        assert_eq!(last["type"], "run_finished", "{id}: {events:?}");
        last["state"].as_str().unwrap().to_string()
    }

    fn attention(&self, id: &str) -> PathBuf {
        self.path(&format!("attention/{id}.md"))
    }

    /// The `.md` files in `.decree/attention/`.
    fn attention_files(&self) -> Vec<String> {
        fs::read_dir(self.path("attention"))
            .map(|d| {
                d.map(|e| e.unwrap().file_name().into_string().unwrap())
                    .filter(|n| n.ends_with(".md"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every run's log is valid against `events.schema.json`.
    fn assert_logs_valid(&self) {
        let validator = schema::events_validator();
        for entry in fs::read_dir(self.path("runs")).unwrap() {
            let path = entry.unwrap().path().join("events.jsonl");
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(
                schema::events_errors(&validator, &text),
                Vec::<String>::new(),
                "{}",
                path.display()
            );
        }
    }
}

/// The `received` events of run `id` that took child `child`'s result, by event.
fn received_from(p: &Project, id: &str, child: &str) -> Vec<String> {
    p.events(id)
        .iter()
        .filter(|e| e["type"] == "received" && e["child"] == child)
        .map(|e| e["event"].as_str().unwrap().to_string())
        .collect()
}

/// AC: a parent that ended `failed` from its child's `error`, its attention file deleted by
/// a person: retrying the fixed child prints the redrive; the parent's file is not written
/// again; `daemon --once` finishes the child in `done` and the parent, taking that result,
/// in `done`; no attention file is left.
#[test]
fn retrying_a_child_redrives_the_parent_that_failed_with_it() {
    let p = Project::new();
    p.fail("mom");
    let (mom, kid) = (p.run_of("mom"), p.run_of("kid"));
    assert_eq!(p.finished_in(&mom), "failed");
    assert_eq!(p.finished_in(&kid), "failed");
    assert!(p.attention(&mom).exists());
    fs::remove_file(p.attention(&mom)).unwrap();
    fs::write(p.tmp.path().join("fixed"), "").unwrap();

    let (code, stdout, stderr) = p.output(&["retry", &kid]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains(&format!("run {kid} continues in `s`")),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("run {mom} waits again in `run` for {kid}\n")),
        "{stdout}"
    );
    assert!(!p.attention(&mom).exists(), "the parent waits on its child");
    // It waits on the child again, and is open again (docs/reference/messages.md, Open runs).
    let events = p.events(&mom);
    let n = events.len();
    assert_eq!(events[n - 3]["type"], "run_finished", "the old end stays");
    assert_eq!(events[n - 2]["source"], "retry");
    assert_eq!(events[n - 2]["from"], "failed");
    assert_eq!(events[n - 2]["to"], "run");
    assert_eq!(events[n - 1]["type"], "waiting");
    assert_eq!(events[n - 1]["child"], kid.as_str());
    assert!(p.path(&format!("open/{mom}")).exists());
    let (_, status, _) = p.output(&["status", "--format", "json"]);
    assert!(status.contains(&mom), "{status}");

    let (code, _, stderr) = p.output(&["daemon", "--once"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(p.finished_in(&kid), "done");
    assert_eq!(p.finished_in(&mom), "done");
    assert_eq!(received_from(&p, &mom, &kid), ["error", "done"]);
    assert_eq!(p.attention_files(), Vec::<String>::new());
    assert!(!p.path(&format!("open/{mom}")).exists());
    p.assert_logs_valid();
}

/// AC: a grandparent, parent and child that all ended `failed` because the child failed:
/// retrying the child redrives both ancestors, nearest first (`--format json` names them,
/// valid against `cli/retry.schema.json`), and each finishes as if the child had succeeded
/// the first time.
#[test]
fn retrying_a_grandchild_redrives_the_whole_chain() {
    let p = Project::new();
    p.fail("gran");
    let (gran, mom, kid) = (p.run_of("gran"), p.run_of("mom"), p.run_of("kid"));
    for id in [&gran, &mom, &kid] {
        assert_eq!(p.finished_in(id), "failed");
    }
    fs::write(p.tmp.path().join("fixed"), "").unwrap();

    let (code, stdout, stderr) = p.output(&["retry", &kid, "--format", "json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let json: Value = serde_json::from_str(&stdout).unwrap();
    let validator = schema::validator(schema::CLI_RETRY_SCHEMA);
    assert_eq!(schema::errors(&validator, &json), Vec::<String>::new());
    assert_eq!(
        json,
        serde_json::json!({ "id": kid, "state": "s", "redriven": [mom, gran] })
    );

    let (code, _, stderr) = p.output(&["daemon", "--once"]);
    assert_eq!(code, Some(0), "{stderr}");
    for id in [&gran, &mom, &kid] {
        assert_eq!(p.finished_in(id), "done", "{id}");
    }
    assert_eq!(received_from(&p, &mom, &kid), ["error", "done"]);
    assert_eq!(received_from(&p, &gran, &mom), ["error", "done"]);
    assert_eq!(p.attention_files(), Vec::<String>::new());
    p.assert_logs_valid();
}

/// The text output of the same chain: one line for each run redriven.
#[test]
fn the_retry_prints_each_run_it_redrove() {
    let p = Project::new();
    p.fail("gran");
    let (gran, mom, kid) = (p.run_of("gran"), p.run_of("mom"), p.run_of("kid"));
    let (code, stdout, stderr) = p.output(&["retry", &kid]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.ends_with(&format!(
            "run {mom} waits again in `run` for {kid}\nrun {gran} waits again in `run` for {mom}\n"
        )),
        "{stdout}"
    );
}

/// AC: a parent that took the child's `error`, then ran `cleanup` before finishing: the
/// retry of the child prints no redrive, leaves the parent's log as it was, and the parent's
/// attention file, which a person deleted, stays deleted through the retry and the pass
/// that finishes the child.
#[test]
fn a_parent_that_went_on_after_the_childs_result_is_left_alone() {
    let p = Project::new();
    p.fail("aunt");
    let (aunt, kid) = (p.run_of("aunt"), p.run_of("kid"));
    assert_eq!(p.finished_in(&aunt), "failed");
    assert!(p.attention(&aunt).exists());
    fs::remove_file(p.attention(&aunt)).unwrap();
    let before = p.events(&aunt);
    fs::write(p.tmp.path().join("fixed"), "").unwrap();

    let (code, stdout, stderr) = p.output(&["retry", &kid]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(!stdout.contains("waits again"), "{stdout}");
    assert!(
        !p.attention(&aunt).exists(),
        "the deleted file stays deleted"
    );
    assert_eq!(p.events(&aunt), before);

    let (code, _, stderr) = p.output(&["daemon", "--once"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(p.finished_in(&kid), "done");
    assert_eq!(p.events(&aunt), before);
    assert!(
        !p.attention(&aunt).exists(),
        "the deleted file stays deleted"
    );
}

/// A child run that failed but whose parent never ended because of it (no parent: a
/// top-level run) is retried alone, as before: no redrive line, `redriven` empty.
#[test]
fn a_run_with_no_parent_is_retried_alone() {
    let p = Project::new();
    p.fail("kid");
    let kid = p.run_of("kid");
    let (code, stdout, stderr) = p.output(&["retry", &kid]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        format!(
            "run {kid} continues in `s`: a running `decree daemon` continues it, or run \
             `decree daemon --once`\n"
        )
    );
}
