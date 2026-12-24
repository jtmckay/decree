//! `.decree/open/` (docs/reference/messages.md, Open runs): one empty file per run that has
//! not finished, written when its folder is made or `decree retry` reopens it, deleted when
//! it appends `run_finished` or is pruned, and reconciled with `runs/` at each daemon start.
//! Each test builds its own `.decree/` in a temp directory and drives the `decree` binary.
//! That a pass reads the logs of open runs only is tested in `src/commands/process.rs`.

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

mod common;
use common::{run_of, write_script};

const HELLO: &str = "\
name: hello
description: One script, then done.
initial: work
states:
  work:
    invoke: work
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

const PARENT: &str = "\
name: parent
description: Runs ask as a child.
initial: call
states:
  call:
    invoke: { machine: ask }
    transitions: { done: done, error: failed }
  done: { final: true }
  failed: { final: true }
";

/// Records the names in `.decree/open/` while it runs; fails while `fail.flag` exists.
const WORK: &str = r#"#!/usr/bin/env bash
ls "$DECREE_PROJECT_ROOT/.decree/open" > "$DECREE_RUN_DIR/open-seen"
[ ! -e "$DECREE_PROJECT_ROOT/fail.flag" ]
"#;

struct Project {
    tmp: TempDir,
}

impl Project {
    fn new() -> Project {
        Project::write(TempDir::new().unwrap())
    }

    /// A project made by `decree init` of this build, then given `new`'s machines, and the
    /// work `init` queues done (the skill it writes), as a person runs it before committing.
    fn init() -> Project {
        let tmp = TempDir::new().unwrap();
        common::decree_at(tmp.path()).arg("init").assert().success();
        let p = Project::write(tmp);
        p.once(0);
        p
    }

    /// Write `new`'s machines and scripts into `tmp`.
    fn write(tmp: TempDir) -> Project {
        let decree = tmp.path().join(".decree");
        for dir in ["inbox", "runs"] {
            fs::create_dir_all(decree.join(dir)).unwrap();
        }
        for (name, text) in [("hello", HELLO), ("ask", ASK), ("parent", PARENT)] {
            common::write_file(&decree.join(format!("machines/{name}/machine.yml")), text);
        }
        write_script(&decree.join("scripts/work"), WORK);
        write_script(&decree.join("scripts/ask_person"), "#!/bin/sh\n");
        Project { tmp }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(".decree").join(rel)
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = common::decree_at(self.tmp.path());
        cmd.env("NO_COLOR", "1").args(args);
        cmd
    }

    /// Queue `inbox/<file>` for `machine`.
    fn queue(&self, file: &str, machine: &str) {
        let text = format!("---\nmachine: {machine}\n---\nGo.\n");
        fs::write(self.path("inbox").join(file), text).unwrap();
    }

    /// `decree daemon --once`, which must exit with `code`.
    fn once(&self, code: i32) {
        self.cmd(&["daemon", "--once"]).assert().code(code);
    }

    fn run_of(&self, file: &str) -> String {
        run_of(&self.path(""), file)
    }

    /// The names in `.decree/open/`, but its `.gitignore`.
    fn open(&self) -> BTreeSet<String> {
        match fs::read_dir(self.path("open")) {
            Ok(entries) => entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name != ".gitignore")
                .collect(),
            Err(_) => BTreeSet::new(),
        }
    }

    fn last_event(&self, id: &str) -> Value {
        let text = fs::read_to_string(self.path(&format!("runs/{id}/events.jsonl"))).unwrap();
        serde_json::from_str(text.lines().last().unwrap()).unwrap()
    }

    /// Whether run `id` has an attention file with `holds: true`.
    fn holds(&self, id: &str) -> bool {
        fs::read_to_string(self.path(&format!("attention/{id}.md")))
            .is_ok_and(|text| text.lines().any(|l| l == "holds: true"))
    }

    fn fail(&self, fail: bool) {
        let flag = self.tmp.path().join("fail.flag");
        if fail {
            fs::write(flag, "").unwrap();
        } else {
            fs::remove_file(flag).unwrap();
        }
    }
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

/// AC: a run claimed from `inbox/` has its file in `open/` while it runs, and loses it when
/// it appends `run_finished`.
#[test]
fn a_claimed_run_is_open_until_it_finishes() {
    let p = Project::new();
    p.queue("a.md", "hello");
    p.once(0);
    let id = p.run_of("a.md");
    let seen = fs::read_to_string(p.path(&format!("runs/{id}/open-seen"))).unwrap();
    assert_eq!(seen.lines().collect::<Vec<_>>(), [id.as_str()]);
    assert_eq!(p.last_event(&id)["type"], "run_finished");
    assert!(p.open().is_empty(), "{:?}", p.open());
}

/// AC: a run waiting for a reply and a run waiting for a child run each keep their file in
/// `open/`, and neither has a holding attention file because of it; both lose it once they
/// finish.
#[test]
fn waiting_runs_are_open_and_hold_nothing() {
    let p = Project::new();
    p.queue("a.md", "parent");
    p.once(0);
    let parent = p.run_of("a.md");
    let child = fs::read_dir(p.path("runs"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .find(|id| *id != parent)
        .unwrap();
    assert_eq!(p.last_event(&parent)["type"], "waiting");
    assert_eq!(p.last_event(&child)["type"], "waiting");
    assert_eq!(p.open(), set(&[&parent, &child]));
    assert!(!p.path(&format!("attention/{parent}.md")).exists());
    assert!(!p.holds(&child));

    p.cmd(&["reply", &child, "approve"]).assert().success();
    p.once(0);
    assert_eq!(p.last_event(&child)["state"], "done");
    assert_eq!(p.last_event(&parent)["state"], "done");
    assert!(p.open().is_empty(), "{:?}", p.open());
}

/// AC: `decree retry` of a finished run puts its file back in `open/`, and the next pass
/// continues it.
#[test]
fn retry_reopens_a_finished_run_and_the_next_pass_continues_it() {
    let p = Project::new();
    p.fail(true);
    p.queue("a.md", "hello");
    p.once(1);
    let id = p.run_of("a.md");
    assert_eq!(p.last_event(&id)["state"], "failed");
    assert!(p.open().is_empty());

    p.fail(false);
    p.cmd(&["retry", &id]).assert().success();
    assert_eq!(p.open(), set(&[&id]));
    p.once(0);
    let last = p.last_event(&id);
    assert_eq!(
        (&last["type"], &last["state"]),
        (&"run_finished".into(), &"done".into())
    );
    assert!(p.open().is_empty());
}

/// `decree cancel` finishes a run: its file goes.
#[test]
fn cancel_closes_the_run() {
    let p = Project::new();
    p.queue("a.md", "ask");
    p.once(0);
    let id = p.run_of("a.md");
    assert_eq!(p.open(), set(&[&id]));
    p.cmd(&["cancel", &id]).assert().success();
    assert!(p.open().is_empty());
}

/// A project with a finished run (`hello`), a `pending` one (`hello`, retried) and a
/// `waiting` one (`ask`): their ids, in that order.
fn three_runs(p: &Project) -> [String; 3] {
    p.queue("a.md", "hello");
    p.once(0);
    p.fail(true);
    p.queue("b.md", "hello");
    p.once(1);
    p.fail(false);
    p.queue("c.md", "ask");
    p.once(0);
    let [finished, pending, waiting] = ["a.md", "b.md", "c.md"].map(|f| p.run_of(f));
    p.cmd(&["retry", &pending]).assert().success();
    assert_eq!(p.open(), set(&[&pending, &waiting]));
    [finished, pending, waiting]
}

/// AC: a project made by 0.6 (no `open/`), one whose `open/` was deleted, and one with a
/// stale file for a finished run and for a run folder that is gone: `daemon --once` names
/// exactly the unfinished runs in `open/`, and continues the `pending` run.
#[test]
fn a_daemon_start_reconciles_the_index_with_runs() {
    for case in ["no open/", "stale files"] {
        let p = Project::new();
        let [finished, pending, waiting] = three_runs(&p);
        fs::remove_dir_all(p.path("open")).unwrap();
        if case == "stale files" {
            for id in [finished.as_str(), "20200101T000000.000000Z-000000"] {
                common::write_file(&p.path("open").join(id), "");
            }
        }
        p.once(0);
        assert_eq!(p.open(), set(&[&waiting]), "{case}");
        assert_eq!(p.last_event(&pending)["state"], "done", "{case}");
        assert_eq!(p.last_event(&pending)["type"], "run_finished", "{case}");
    }
}

/// AC: after `decree_prune` removes finished runs, no file in `open/` names a run folder that
/// is gone, even a stale one a crash left for a finished run.
#[test]
fn prune_leaves_no_file_for_a_removed_run() {
    let p = Project::new();
    let [finished, _, waiting] = three_runs(&p);
    common::write_file(&p.path("open").join(&finished), "");
    // Finished a day ago, so a prune of runs older than an hour takes it.
    let events = p.path(&format!("runs/{finished}/events.jsonl"));
    let text = fs::read_to_string(&events).unwrap();
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    let mut last: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    let ts = chrono::Utc::now() - chrono::Duration::days(1);
    last["ts"] = ts
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
        .into();
    *lines.last_mut().unwrap() = last.to_string();
    fs::write(&events, lines.join("\n") + "\n").unwrap();
    let script = p.tmp.path().join("prune.sh");
    fs::write(
        &script,
        common::plugin_script("plugins/decree_prune.md", "prune.sh"),
    )
    .unwrap();
    let out = std::process::Command::new("bash")
        .arg(&script)
        .current_dir(p.tmp.path())
        .env("PRUNE_OLDER_THAN", "1h")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!p.path(&format!("runs/{finished}")).exists(), "{out:?}");
    for id in p.open() {
        assert!(p.path(&format!("runs/{id}")).is_dir(), "{id} is gone");
    }
    assert!(p.open().contains(&waiting));
}

/// AC: `decree_prune` leaves a finished run a decree process holds, by its flock or, where
/// there is no flock(1), by the pid in its lock file; one nobody holds goes.
#[test]
fn prune_leaves_a_run_a_process_holds() {
    let p = Project::new();
    let [finished, ..] = three_runs(&p);
    let script = p.tmp.path().join("prune.sh");
    fs::write(
        &script,
        common::plugin_script("plugins/decree_prune.md", "prune.sh"),
    )
    .unwrap();
    // PATH without flock(1).
    let bin = p.tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for tool in [
        "bash", "date", "tail", "jq", "basename", "sed", "head", "rm",
    ] {
        let path = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|d| d.join(tool))
            .find(|f| f.is_file())
            .unwrap();
        std::os::unix::fs::symlink(path, bin.join(tool)).unwrap();
    }
    let prune = |flock: bool| {
        let mut cmd = std::process::Command::new("bash");
        cmd.arg(&script)
            .current_dir(p.tmp.path())
            .env("PRUNE_OLDER_THAN", "0s");
        if !flock {
            cmd.env("PATH", &bin);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let run = p.path(&format!("runs/{finished}"));
    let lock = common::hold_lock(&run.join(".lock"), &format!("{} 1", std::process::id()));
    prune(true);
    assert!(run.exists(), "a run held by flock was pruned");
    prune(false);
    assert!(run.exists(), "a run whose lock names a live pid was pruned");
    drop(lock);
    prune(true);
    assert!(!run.exists(), "a run nobody holds was kept");
}

/// `.decree/.gitignore` as `decree init` of 0.6.2 wrote it: no `open/` or `keys/` line.
const GITIGNORE_0_6_2: &str = "\
inbox/
runs/
schema/
.env*
!.env.example
attention/
process.log
cache/
ai-use.md
machines/**
!machines/**/
!machines/*/order/**
!machines/*/graph.md
!machines/**/*.git.*
";

/// What decree writes into each folder it adds under `.decree/`.
const SELF_IGNORE: &str = "# Written by decree: git ignores this folder and everything in it.\n*\n";

/// `git` in `root`, which must succeed: its output.
fn git(root: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Commit everything in the project in `p` clean, as a person would before queuing work;
/// the test helpers' ledger of the scripts they copy (`common::decree_at`) is ignored.
fn commit_clean(p: &Project) {
    let root = p.tmp.path();
    fs::write(root.join(".gitignore"), ".decree/scripts/.shared\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "a project"]);
    assert_eq!(git(root, &["status", "--porcelain"]), "");
}

/// Leave a run waiting for a reply (so `open/` holds it) and emit a message with an
/// idempotency key (so `keys/` holds it); then `git status` lists nothing, and each folder
/// holds the `.gitignore` decree wrote.
fn wait_and_emit_leave_git_clean(p: &Project) {
    p.queue("a.md", "ask");
    p.once(0);
    let id = p.run_of("a.md");
    assert_eq!(p.last_event(&id)["type"], "waiting");
    assert_eq!(p.open(), set(&[&id]));
    p.cmd(&["emit", "--machine", "hello", "--idempotency-key", "k1"])
        .write_stdin("Go.\n")
        .assert()
        .success();
    assert!(fs::read_dir(p.path("keys")).unwrap().count() > 1);

    for dir in ["open", "keys"] {
        let ignore = p.path(&format!("{dir}/.gitignore"));
        assert_eq!(fs::read_to_string(ignore).unwrap(), SELF_IGNORE, "{dir}");
    }
    assert_eq!(
        git(
            p.tmp.path(),
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        ""
    );
}

/// AC: in a project whose `.decree/.gitignore` is 0.6.2's, committed clean, a run left
/// waiting and a keyed emit leave `git status --porcelain` empty: each folder ignores itself.
#[test]
fn folders_decree_adds_ignore_themselves_in_a_0_6_project() {
    let p = Project::new();
    fs::write(p.path(".gitignore"), GITIGNORE_0_6_2).unwrap();
    commit_clean(&p);
    wait_and_emit_leave_git_clean(&p);
}

/// AC: the same in a project `decree init` of this build made, whose `.decree/.gitignore`
/// names neither `open/` nor `keys/`: one mechanism ignores them.
#[test]
fn folders_decree_adds_ignore_themselves_in_a_project_this_build_made() {
    let p = Project::init();
    let ignore = fs::read_to_string(p.path(".gitignore")).unwrap();
    for line in ["open/", "keys/"] {
        assert!(
            !ignore.lines().any(|l| l.trim() == line),
            "{line}: {ignore}"
        );
    }
    commit_clean(&p);
    wait_and_emit_leave_git_clean(&p);
    let after = fs::read_to_string(p.path(".gitignore")).unwrap();
    assert_eq!(
        after, ignore,
        "decree edits no line of `.decree/.gitignore`"
    );
}

/// AC: `open/` holding its `.gitignore` (and a stale name): a daemon start reconciles it and
/// treats `.gitignore` as no run: it stays, as written, and no run is made of it.
#[test]
fn a_daemon_start_does_not_take_open_gitignore_for_a_run() {
    let p = Project::new();
    fs::create_dir_all(p.path("open")).unwrap();
    fs::write(p.path("open/.gitignore"), SELF_IGNORE).unwrap();
    fs::write(p.path("open/gone-1"), "").unwrap();
    p.cmd(&["daemon", "--once"])
        .assert()
        .code(0)
        .stdout(predicates::str::contains(".gitignore").not())
        .stderr(predicates::str::contains(".gitignore").not());
    assert!(p.open().is_empty(), "{:?}", p.open());
    assert_eq!(
        fs::read_to_string(p.path("open/.gitignore")).unwrap(),
        SELF_IGNORE
    );
    assert_eq!(fs::read_dir(p.path("runs")).unwrap().count(), 0);
}

/// Nothing writes `.gitignore` into an `open/` that already exists, at a daemon start or as
/// a run is added: no released decree made one without it, so there is nothing to repair.
#[test]
fn nothing_writes_gitignore_into_an_open_that_exists() {
    let p = Project::new();
    fs::create_dir_all(p.path("open")).unwrap();
    p.queue("a.md", "ask");
    p.once(0);
    let id = p.run_of("a.md");
    assert_eq!(p.open(), set(&[&id]));
    assert!(!p.path("open/.gitignore").exists());
}
