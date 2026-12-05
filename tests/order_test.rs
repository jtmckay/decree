//! The official `order` plugin (plugins/decree_order.md, D86, D108): at each daemon start (here
//! `decree daemon --once`), each machine's `order/` files run one at a time in file-name
//! order, each as a top-level run of its own, the next only once the inbox is empty; each
//! runs once, and again when it changes; a failing file stops the ones after it, until its
//! run is retried and passes. And its `emit_if_changed` scripts. Skipped without `jq`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

mod common;

fn has(tool: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {tool}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A machine that logs the first heading of its message to `log.txt`; `emit` queues a
/// follow-up for `beta`, `fail` fails.
fn machine(name: &str) -> String {
    format!(
        "name: {name}\ndescription: Log what it ran.\ninitial: work\nstates:\n  work:\n    \
         invoke: work\n    emits: [beta]\n    transitions: {{ done: done }}\n  \
         done: {{ final: true }}\n  failed: {{ final: true }}\n"
    )
}

const WORK: &str = r##"#!/usr/bin/env bash
set -e
line=$(sed -n 's/^# //p' "$DECREE_MESSAGE" | head -1)
echo "$DECREE_MACHINE: $line" >> "$DECREE_PROJECT_ROOT/log.txt"
if [ "$line" = emit ]; then echo "# follow-up" | "$DECREE" emit --machine beta > /dev/null; fi
if [ "$line" = fail ]; then exit 1; fi
if [ "$line" = flaky ] && [ -e "$DECREE_PROJECT_ROOT/broken" ]; then exit 1; fi
"##;

struct Project {
    tmp: TempDir,
}

impl Project {
    fn new() -> Option<Project> {
        if !has("jq") || !has("sha256sum") {
            eprintln!("jq or sha256sum missing: skipping");
            return None;
        }
        let p = Project {
            tmp: TempDir::new().unwrap(),
        };
        p.ok(&["init"]);
        p.ok(&["install", "decree_order"]);
        for m in ["alpha", "beta"] {
            common::write_file(&p.decree(&format!("machines/{m}/machine.yml")), machine(m));
            common::write_script(&p.decree(&format!("machines/{m}/scripts/work.sh")), WORK);
        }
        Some(p)
    }

    fn decree(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(".decree").join(rel)
    }

    fn ok(&self, args: &[&str]) {
        common::decree_at(self.tmp.path())
            .env("NO_COLOR", "1")
            .env_remove("ORDER_MAX")
            .args(args)
            .assert()
            .success();
    }

    fn order(&self, machine: &str, file: &str, text: &str) {
        common::write_file(
            &self.decree(&format!("machines/{machine}/order/{file}")),
            text,
        );
    }

    /// `decree daemon --once`: its exit code, and `log.txt`, which it empties.
    fn start(&self) -> (i32, String) {
        let out = common::decree_at(self.tmp.path())
            .env("NO_COLOR", "1")
            // The caller's own order limit (run-queue.sh sets one) is not this project's.
            .env_remove("ORDER_MAX")
            .args(["daemon", "--once", "-q"])
            .output()
            .unwrap();
        let log = self.tmp.path().join("log.txt");
        let text = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);
        (out.status.code().unwrap(), text)
    }

    /// `decree status [<id>] --format json`.
    fn status(&self, id: Option<&str>) -> serde_json::Value {
        let mut cmd = common::decree_at(self.tmp.path());
        cmd.arg("status");
        if let Some(id) = id {
            cmd.arg(id);
        }
        let out = cmd.args(["--format", "json"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Every run: its id, its `message.md` and its `events.jsonl`, by id.
    fn runs(&self) -> Vec<(String, String, String)> {
        let mut runs: Vec<_> = fs::read_dir(self.decree("runs"))
            .unwrap()
            .map(|e| {
                let dir = e.unwrap().path();
                let id = dir.file_name().unwrap().to_string_lossy().into_owned();
                let message = fs::read_to_string(dir.join("message.md")).unwrap();
                let events = fs::read_to_string(dir.join("events.jsonl")).unwrap_or_default();
                (id, message, events)
            })
            .collect();
        runs.sort();
        runs
    }

    /// The ids of the runs of order file `<machine>/<file>`.
    fn runs_of(&self, order: &str) -> Vec<String> {
        let key = format!("\norder: {order}\n");
        self.runs()
            .into_iter()
            .filter(|(_, message, _)| message.contains(&key))
            .map(|(id, _, _)| id)
            .collect()
    }

    /// The `decree_order` runs, and all their scripts' output.
    fn order_runs(&self) -> Vec<(String, String)> {
        self.runs()
            .into_iter()
            .filter(|(_, message, _)| message.contains("machine: decree_order"))
            .map(|(id, _, _)| {
                let mut logs: Vec<_> = fs::read_dir(self.decree("runs").join(&id))
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .filter(|p| p.extension().is_some_and(|x| x == "log"))
                    .collect();
                logs.sort();
                let out = logs
                    .iter()
                    .map(|p| fs::read_to_string(p).unwrap())
                    .collect();
                (id, out)
            })
            .collect()
    }

    fn attention(&self) -> Vec<String> {
        let mut files: Vec<_> = fs::read_dir(self.decree("attention"))
            .map(|d| {
                d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|n| n.ends_with(".md"))
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
    }

    fn record(&self, machine: &str) -> String {
        fs::read_to_string(self.decree(&format!("machines/{machine}/state/order.git.txt")))
            .unwrap_or_default()
    }
}

#[test]
fn order_runs_each_file_once_in_name_order_after_its_follow_ups() {
    let Some(p) = Project::new() else { return };
    p.order("alpha", "01-one.md", "# one\n");
    p.order("beta", "02-two.md", "---\nmachine: alpha\n---\n# emit\n");
    p.order("alpha", "03-three.md", "# three\n");
    let (code, log) = p.start();
    assert_eq!(code, 0, "{log}");
    // 02 names `alpha`; its follow-up for `beta` runs before 03 starts.
    assert_eq!(
        log,
        "alpha: one\nalpha: emit\nbeta: follow-up\nalpha: three\n"
    );
    assert!(
        p.record("alpha").starts_with("01-one.md "),
        "{}",
        p.record("alpha")
    );
    assert!(p.record("alpha").contains("\n03-three.md "));
    assert!(p.record("beta").starts_with("02-two.md "));

    // A second start runs nothing.
    assert_eq!(p.start(), (0, String::new()));

    // An edited file runs again; a failing one stops the files after it, until it passes.
    p.order("alpha", "01-one.md", "# one again\n");
    p.order("beta", "04-four.md", "# fail\n");
    p.order("alpha", "05-five.md", "# five\n");
    let (code, log) = p.start();
    assert_eq!((code, log.as_str()), (1, "alpha: one again\nbeta: fail\n"));
    p.order("beta", "04-four.md", "# four\n");
    let (code, log) = p.start();
    assert_eq!((code, log.as_str()), (0, "beta: four\nalpha: five\n"));
}

/// Each order file's run, and each message one of them emits, is the root of its own
/// chain: its `DECREE_ROOT_RUN_DIR` is its own folder, so files a script keeps there (as
/// `decree_develop`'s `progress.md` and `STOP`) are never another file's.
#[test]
fn each_order_file_and_each_emitted_message_has_its_own_root_run_folder() {
    let Some(p) = Project::new() else { return };
    let script = r##"#!/usr/bin/env bash
set -e
line=$(sed -n 's/^# //p' "$DECREE_MESSAGE" | head -1)
echo "${line}" >> "$DECREE_ROOT_RUN_DIR/progress.md"
same=no
[ "$DECREE_ROOT_RUN_DIR" = "$DECREE_RUN_DIR" ] && same=yes
echo "$DECREE_MACHINE: $line, root is own: $same, progress: $(paste -sd, "$DECREE_ROOT_RUN_DIR/progress.md")" >> "$DECREE_PROJECT_ROOT/log.txt"
if [ "$line" = emit ]; then echo "# follow-up" | "$DECREE" emit --machine beta > /dev/null; fi
"##;
    for m in ["alpha", "beta"] {
        common::write_script(&p.decree(&format!("machines/{m}/scripts/work.sh")), script);
    }
    p.order("alpha", "01-one.md", "# one\n");
    p.order("alpha", "02-two.md", "# emit\n");
    p.order("alpha", "03-three.md", "# three\n");
    let (code, log) = p.start();
    assert_eq!(code, 0, "{log}");
    assert_eq!(
        log,
        "alpha: one, root is own: yes, progress: one\n\
         alpha: emit, root is own: yes, progress: emit\n\
         beta: follow-up, root is own: yes, progress: follow-up\n\
         alpha: three, root is own: yes, progress: three\n"
    );
    // The `decree_order` run's own folder holds none of it.
    let runs = fs::read_dir(p.decree("runs")).unwrap();
    for run in runs {
        let run = run.unwrap().path();
        let message = fs::read_to_string(run.join("message.md")).unwrap();
        if message.contains("machine: decree_order") {
            assert!(!run.join("progress.md").exists(), "{}", run.display());
        }
    }
}

#[test]
fn order_max_runs_that_many_files_per_start() {
    let Some(p) = Project::new() else { return };
    p.order("alpha", "01-one.md", "# one\n");
    p.order("alpha", "02-two.md", "# two\n");
    let start = |p: &Project| {
        let out = common::decree_at(p.tmp.path())
            .env("ORDER_MAX", "1")
            .args(["daemon", "--once", "-q"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let log = p.tmp.path().join("log.txt");
        let text = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);
        text
    };
    assert_eq!(start(&p), "alpha: one\n");
    assert_eq!(start(&p), "alpha: two\n");
    assert_eq!(start(&p), "");
}

/// git keeps each `order/` file, `graph.md` and `*.git.*` state file, and none of what is
/// installed.
#[test]
fn git_keeps_order_graph_and_git_txt_files() {
    let Some(p) = Project::new() else { return };
    if !has("git") {
        return;
    }
    p.order("alpha", "01-one.md", "# one\n");
    p.ok(&["graph"]);
    assert_eq!(p.start().0, 0);
    let ignored = |rel: &str| {
        Command::new("git")
            .args(["check-ignore", "-q", rel])
            .current_dir(p.tmp.path().join(".decree"))
            .status()
            .map(|s| s.success())
            .unwrap()
    };
    Command::new("git")
        .args(["init", "-q"])
        .current_dir(p.tmp.path())
        .status()
        .unwrap();
    for rel in [
        "machines/alpha/order/01-one.md",
        "machines/alpha/state/order.git.txt",
        "machines/alpha/graph.md",
    ] {
        assert!(Path::new(&p.decree(rel)).exists(), "{rel}");
        assert!(!ignored(rel), "{rel} is ignored");
    }
    // Any `*.git.*` file in a machine's folder, such as a script the owner keeps in state/.
    assert!(!ignored("machines/lease/state/swap/box1.git.sh"));
    for rel in [
        "machines/alpha/machine.yml",
        "machines/alpha/scripts/work.sh",
        "machines/decree_order/scripts/next.sh",
        "machines/decree_order/state/running",
    ] {
        assert!(ignored(rel), "{rel} is not ignored");
    }
}

/// `emit_if_changed` queues a message once, and again only when it changes;
/// `emit_if_changed_git` keeps its hash in a `.git.txt` file.
#[test]
fn emit_if_changed_queues_a_message_only_when_it_changed() {
    let Some(p) = Project::new() else { return };
    let script = p.decree("machines/decree_order/scripts/emit_if_changed.sh");
    let state = p.decree("machines/alpha/state");
    let emit = |script: &Path, key: &str, text: &str| {
        let out = Command::new(script)
            .args([key, "--machine", "alpha"])
            .current_dir(p.tmp.path())
            .env("DECREE_STATE_DIR", &state)
            .env("DECREE", env!("CARGO_BIN_EXE_decree"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child.stdin.take().unwrap().write_all(text.as_bytes())?;
                child.wait_with_output()
            })
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let inbox = || fs::read_dir(p.decree("inbox")).unwrap().count();
    emit(&script, "weekly", "# Week 1\n");
    assert_eq!(inbox(), 1);
    let out = emit(&script, "weekly", "# Week 1\n");
    assert!(out.contains("unchanged"), "{out}");
    assert_eq!(inbox(), 1);
    emit(&script, "weekly", "# Week 2\n");
    assert_eq!(inbox(), 2);
    assert!(state.join("weekly.txt").is_file());

    let git = p.decree("machines/decree_order/scripts/emit_if_changed_git.sh");
    emit(&git, "release", "# v1\n");
    emit(&git, "release", "# v1\n");
    assert_eq!(inbox(), 3);
    assert!(state.join("release.git.txt").is_file());
}

/// The final state of run `id`.
fn final_state(p: &Project, id: &str) -> (String, String) {
    let s = p.status(Some(id));
    (
        s["status"].as_str().unwrap().to_string(),
        s["state"].as_str().unwrap_or_default().to_string(),
    )
}

/// AC (B10): each order file is a top-level run, not the `decree_order` run's child: no
/// `parent` in its message or events, listed by `decree status` as a root run of its own.
#[test]
fn each_order_file_is_a_top_level_run_of_its_own() {
    let Some(p) = Project::new() else { return };
    p.order("alpha", "01-one.md", "# one\n");
    p.order("alpha", "02-two.md", "# two\n");
    let (code, log) = p.start();
    assert_eq!((code, log.as_str()), (0, "alpha: one\nalpha: two\n"));
    let mut ids = Vec::new();
    for order in ["alpha/01-one.md", "alpha/02-two.md"] {
        let runs = p.runs_of(order);
        assert_eq!(runs.len(), 1, "{order}: {runs:?}");
        ids.push(runs[0].clone());
    }
    for (id, message, events) in p.runs() {
        if ids.contains(&id) {
            assert!(!message.contains("\nparent:"), "{message}");
            assert!(message.contains("\ntrigger: emit\n"), "{message}");
            assert!(!events.contains("\"parent\""), "{events}");
        }
    }
    let record = p.record("alpha");
    assert!(record.starts_with("01-one.md ") && record.contains("\n02-two.md "));
    let done = p.status(None)["runs"]["finished"]["done"].clone();
    let listed: Vec<&str> = done
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    for id in &ids {
        assert!(listed.contains(&id.as_str()), "{listed:?}");
    }
    // `decree_order` records which run each file got, in a state file git ignores.
    let runs = fs::read_to_string(p.decree("machines/decree_order/state/runs.txt")).unwrap();
    let hash = |rel: &str| {
        let out = Command::new("sha256sum")
            .arg(p.decree(rel))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()[..64].to_string()
    };
    assert_eq!(
        runs,
        format!(
            "alpha/01-one.md {} {}\nalpha/02-two.md {} {}\n",
            hash("machines/alpha/order/01-one.md"),
            ids[0],
            hash("machines/alpha/order/02-two.md"),
            ids[1]
        )
    );
}

/// AC (B10): a failed order file's run has its attention file; the `decree_order` run ends
/// `done` with one retry line, and none; the next file waits. Retried once fixed, the
/// next start records it once and goes on, and no file's run is queued twice.
#[test]
fn a_failed_order_run_is_retried_and_the_next_start_goes_on() {
    let Some(p) = Project::new() else { return };
    fs::write(p.tmp.path().join("broken"), "").unwrap();
    p.order("alpha", "01-flaky.md", "# flaky\n");
    p.order("alpha", "02-two.md", "# two\n");
    let (_, log) = p.start();
    assert_eq!(log, "alpha: flaky\n");
    let failed = p.runs_of("alpha/01-flaky.md");
    assert_eq!(failed.len(), 1);
    let id = &failed[0];
    assert_eq!(final_state(&p, id), ("finished".into(), "failed".into()));
    assert_eq!(p.attention(), [format!("{id}.md")]);
    let orders = p.order_runs();
    assert_eq!(orders.len(), 1);
    let (order_run, out) = &orders[0];
    assert_eq!(
        final_state(&p, order_run),
        ("finished".into(), "done".into())
    );
    let line = format!(
        "order: alpha/01-flaky.md: run {id} failed; `decree retry {id}`, and the next start goes on"
    );
    assert_eq!(out.matches(&line).count(), 1, "{out}");
    assert!(p.runs_of("alpha/02-two.md").is_empty());
    assert_eq!(p.record("alpha"), "");

    // A start without a retry looks at the same run again: nothing runs, nothing is queued.
    assert_eq!(p.start().1, "");
    assert_eq!(p.runs_of("alpha/01-flaky.md"), failed);

    fs::remove_file(p.tmp.path().join("broken")).unwrap();
    p.ok(&["retry", id]);
    let (code, log) = p.start();
    assert_eq!((code, log.as_str()), (0, "alpha: flaky\nalpha: two\n"));
    assert_eq!(final_state(&p, id), ("finished".into(), "done".into()));
    let record = p.record("alpha");
    assert_eq!(record.matches("01-flaky.md ").count(), 1, "{record}");
    assert!(record.contains("\n02-two.md "), "{record}");
    assert!(p.attention().is_empty(), "{:?}", p.attention());
    assert_eq!(p.runs_of("alpha/01-flaky.md"), failed);
    assert_eq!(p.runs_of("alpha/02-two.md").len(), 1);
}

/// AC (B10): a `decree_order` killed after it queued a file but before it wrote the run
/// down emits the file again at the next start, and the idempotency key returns the
/// first run: one run for the file.
#[test]
fn a_file_queued_before_a_crash_is_not_queued_twice() {
    let Some(p) = Project::new() else { return };
    p.order("alpha", "01-one.md", "# one\n");
    let out = Command::new("sha256sum")
        .arg(p.decree("machines/alpha/order/01-one.md"))
        .output()
        .unwrap();
    let hash = String::from_utf8(out.stdout).unwrap()[..64].to_string();
    // What `queue` emits, as the killed run did.
    let first = common::decree_at(p.tmp.path())
        .args([
            "emit",
            "--idempotency-key",
            &format!("order:alpha/01-one.md:{hash}"),
        ])
        .write_stdin("---\norder: alpha/01-one.md\nmachine: alpha\n---\n# one\n")
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    let first = String::from_utf8(first.stdout).unwrap().trim().to_string();
    let (code, log) = p.start();
    assert_eq!((code, log.as_str()), (0, "alpha: one\n"));
    assert_eq!(p.runs_of("alpha/01-one.md"), std::slice::from_ref(&first));
    let runs = fs::read_to_string(p.decree("machines/decree_order/state/runs.txt")).unwrap();
    assert_eq!(runs, format!("alpha/01-one.md {hash} {first}\n"));
    let out = &p.order_runs()[0].1;
    assert!(
        out.contains(&format!("was queued already, as run {first}")),
        "{out}"
    );
    assert!(p.record("alpha").starts_with("01-one.md "));
}

/// AC (B10): a 0.6 project whose `decree_order` run waits on its file's child run when decree
/// is upgraded: the new start adopts that child as the file's run and reports it; once it
/// finishes, it is recorded and the next file runs, and nothing is left waiting.
#[test]
fn an_order_run_of_0_6_waiting_on_a_child_is_taken_over() {
    let Some(p) = Project::new() else { return };
    // `gamma` waits for a person, then logs.
    common::write_file(
        &p.decree("machines/gamma/machine.yml"),
        "name: gamma\ndescription: Ask, then log.\ninitial: ask\nstates:\n  ask:\n    \
         invoke:\n      reply:\n        question: Go on?\n        notify: notify\n    \
         transitions:\n      go: { target: work, description: Go on. }\n      \
         stop: { target: done, description: Stop. }\n  work:\n    \
         invoke: work\n    transitions: { done: done }\n  done: { final: true }\n  \
         failed: { final: true }\n",
    );
    common::write_script(&p.decree("machines/gamma/scripts/work.sh"), WORK);
    common::write_script(
        &p.decree("machines/gamma/scripts/notify.sh"),
        "#!/usr/bin/env bash\ntrue\n",
    );
    // decree 0.6's decree_order, installed.
    let installed = p.decree("machines/decree_order");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/decree_order_0_6");
    fs::copy(fixture.join("machine.yml"), installed.join("machine.yml")).unwrap();
    for s in ["idle.sh", "next.sh", "record.sh", "wait.sh"] {
        let text = fs::read_to_string(fixture.join("scripts").join(s)).unwrap();
        common::write_script(&installed.join("scripts").join(s), &text);
    }
    p.order("gamma", "01-ask.md", "# ask\n");
    p.order("alpha", "02-two.md", "# two\n");
    let (_, log) = p.start();
    assert_eq!(log, "");
    let child = p.runs_of("gamma/01-ask.md");
    assert_eq!(child.len(), 1);
    let child = &child[0];
    let orders = p.order_runs();
    assert_eq!(orders.len(), 1);
    let old = orders[0].0.clone();
    assert_eq!(p.status(Some(&old))["status"], "waiting");
    let message = fs::read_to_string(p.decree("runs").join(child).join("message.md")).unwrap();
    assert!(message.contains(&format!("\nparent: {old}\n")), "{message}");

    // The upgrade.
    p.ok(&["install"]);
    let (_, log) = p.start();
    assert_eq!(log, "");
    let runs = fs::read_to_string(p.decree("machines/decree_order/state/runs.txt")).unwrap();
    assert!(
        runs.starts_with("gamma/01-ask.md ") && runs.ends_with(&format!(" {child}\n")),
        "{runs}"
    );
    let new = p.order_runs();
    let (new_run, out) = new.iter().find(|(id, _)| *id != old).unwrap();
    assert_eq!(final_state(&p, new_run), ("finished".into(), "done".into()));
    assert!(
        out.contains(&format!(
            "order: gamma/01-ask.md: run {child} waits for a person (`decree status {child}`)"
        )),
        "{out}"
    );
    assert!(p.runs_of("alpha/02-two.md").is_empty());

    p.ok(&["reply", child, "go"]);
    let (code, log) = p.start();
    assert_eq!((code, log.as_str()), (0, "gamma: ask\nalpha: two\n"));
    assert!(p.record("gamma").starts_with("01-ask.md "));
    assert!(p.record("alpha").starts_with("02-two.md "));
    assert_eq!(p.runs_of("gamma/01-ask.md").len(), 1);
    assert_eq!(p.runs_of("alpha/02-two.md").len(), 1);
    assert!(p.attention().is_empty(), "{:?}", p.attention());
    assert_eq!(final_state(&p, &old), ("finished".into(), "done".into()));
    let counts = p.status(None)["counts"].clone();
    for open in ["active", "waiting", "pending", "interrupted"] {
        assert_eq!(counts[open], 0, "{open}: {counts}");
    }
}

/// An order file's run that waits for a timer, not a person, is still working: the order
/// run pauses and looks again, and the next file runs in the same start.
#[test]
fn an_order_run_waiting_for_a_timer_holds_the_next_file_until_it_finishes() {
    let Some(p) = Project::new() else { return };
    common::write_file(
        &p.decree("machines/delta/machine.yml"),
        "name: delta\ndescription: Wait a second, then log.\ninitial: wait\nstates:\n  \
         wait:\n    invoke:\n      reply:\n        question: Nothing to answer.\n        \
         notify: notify\n        timeout: 1s\n        attention: false\n    transitions:\n      \
         a: { target: work, description: Never sent. }\n      \
         b: { target: work, description: Never sent. }\n      error: work\n  work:\n    \
         invoke: work\n    transitions: { done: done }\n  done: { final: true }\n  \
         failed: { final: true }\n",
    );
    common::write_script(&p.decree("machines/delta/scripts/work.sh"), WORK);
    common::write_script(
        &p.decree("machines/delta/scripts/notify.sh"),
        "#!/usr/bin/env bash\ntrue\n",
    );
    p.order("delta", "01-wait.md", "# waited\n");
    p.order("alpha", "02-two.md", "# two\n");
    let (code, log) = p.start();
    assert_eq!((code, log.as_str()), (0, "delta: waited\nalpha: two\n"));
    assert!(p.record("delta").starts_with("01-wait.md "));
    assert!(p.attention().is_empty(), "{:?}", p.attention());
}
