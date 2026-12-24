//! A script invoke's `backoff` (docs/reference/machines.md, Two kinds of retry): the run waits
//! between attempts holding no slot, the wait grows by `factor` up to `max`, it outlives the
//! daemon, and a crash in a later attempt interrupts the run as one in the first does. Each
//! test builds its own `.decree/` in a temp directory.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;
#[path = "common/schema.rs"]
mod schema;

/// `flaky` fails until its third attempt; `INVOKE` is its script invoke.
const FLAKY: &str = "\
name: flaky
description: A script that fails at first.
initial: work
states:
  work:
    onentry: [entered]
    invoke:
      script: INVOKE
    transitions: { done: done, error: gave_up }
  done: { final: true }
  gave_up: { final: true }
  failed: { final: true }
";

const WORK: &str = "\
#!/usr/bin/env bash
echo \"flaky $DECREE_ATTEMPT ${DECREE_ATTEMPT_VALUE:-}\" >> ran.log
[ \"$DECREE_ATTEMPT\" -ge \"$(cat good_from)\" ]
";

const OTHER: &str = "\
name: other
description: One script.
initial: work
concurrency_group: shared
states:
  work:
    invoke: other
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

/// Runs `flaky` as a child run.
const PARENT: &str = "\
name: parent
description: Run flaky as a child.
initial: child
states:
  child:
    invoke: { machine: flaky }
    transitions: { done: done, gave_up: failed, error: failed }
  done: { final: true }
  failed: { final: true }
";

const A: &str = "20260101T000000.000001Z-00000a";
const B: &str = "20260101T000000.000002Z-00000b";

struct Project {
    tmp: TempDir,
}

impl Project {
    /// A project whose `flaky` succeeds from attempt `good_from`.
    fn new(invoke: &str, good_from: u32) -> Project {
        let p = Project {
            tmp: TempDir::new().unwrap(),
        };
        let machine = |name: &str, text: &str| {
            common::write_file(
                &p.decree().join(format!("machines/{name}/machine.yml")),
                text,
            );
        };
        machine("flaky", &FLAKY.replace("INVOKE", invoke));
        machine("other", OTHER);
        machine("parent", PARENT);
        let script = |name: &str, text: &str| {
            common::write_script(&p.decree().join("scripts").join(name), text);
        };
        script("work", WORK);
        script("other", "#!/usr/bin/env bash\necho other >> ran.log\n");
        script("entered", "#!/usr/bin/env bash\necho entered >> ran.log\n");
        fs::create_dir_all(p.decree().join("inbox")).unwrap();
        fs::write(p.tmp.path().join("good_from"), good_from.to_string()).unwrap();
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

    fn cmd(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = common::std_decree_at(self.tmp.path());
        cmd.env("NO_COLOR", "1").args(args);
        cmd
    }

    /// Exit code, stdout, stderr.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = self.cmd(args).stdin(Stdio::null()).output().unwrap();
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

    fn ran(&self) -> Vec<String> {
        fs::read_to_string(self.tmp.path().join("ran.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim_end().to_string())
            .collect()
    }

    fn daemon(&self) -> Daemon {
        Daemon(
            self.cmd(&["daemon", "--interval", "1s"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    /// Wait until run `id` waits out a backoff.
    fn until_backoff(&self, id: &str) {
        until("the backoff", || {
            fs::read_to_string(self.decree().join(format!("runs/{id}/events.jsonl")))
                .is_ok_and(|t| t.ends_with('\n') && t.lines().last().unwrap().contains("retry_at"))
        });
    }
}

struct Daemon(std::process::Child);

impl Daemon {
    fn kill(mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn at(event: &Value, key: &str) -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339(event[key].as_str().unwrap()).unwrap()
}

/// `daemon --once` waits each backoff out. The waits grow by `factor` up to `max`, each
/// attempt has its number and its `attempts` entry, and the state is entered once.
#[test]
fn each_attempt_waits_longer_up_to_max_and_the_state_is_entered_once() {
    let p = Project::new(
        "{ name: work, attempts: [one, two, three, four], backoff: { initial: 1s, factor: 3, max: 2s } }",
        4,
    );
    p.queue(A, "flaky");
    let (code, _, err) = p.run(&["daemon", "--once"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        p.ran(),
        [
            "entered",
            "flaky 1 one",
            "flaky 2 two",
            "flaky 3 three",
            "flaky 4 four"
        ]
    );
    let events = p.events(A);
    let waits: Vec<(i64, i64)> = events
        .iter()
        .filter(|e| e["type"] == "waiting")
        .map(|e| {
            let wait = at(e, "retry_at") - at(e, "ts");
            // Rounded: `ts` is written a moment after the wait is worked out.
            (
                e["attempt"].as_i64().unwrap(),
                (wait.num_milliseconds() + 500) / 1000,
            )
        })
        .collect();
    assert_eq!(waits, [(2, 1), (3, 2), (4, 2)]);
    for pair in events.windows(2).filter(|w| w[0]["type"] == "waiting") {
        assert_eq!(pair[1]["type"], "received", "{pair:#?}");
        assert_eq!(pair[1]["attempt"], pair[0]["attempt"]);
        assert!(at(&pair[1], "ts") >= at(&pair[0], "retry_at"));
    }
    assert_eq!(events.last().unwrap()["state"], "done");
}

/// The last attempt's failure is the state's event, with no wait after it.
#[test]
fn the_last_failure_is_the_event_at_once() {
    let p = Project::new("{ name: work, attempts: 2, backoff: { initial: 1s } }", 9);
    p.queue(A, "flaky");
    p.run(&["daemon", "--once"]);
    let events = p.events(A);
    assert_eq!(p.ran(), ["entered", "flaky 1", "flaky 2"]);
    assert_eq!(events.iter().filter(|e| e["type"] == "waiting").count(), 1);
    assert_eq!(events.last().unwrap()["state"], "gave_up");
}

/// A run in a backoff holds no slot: another message of its group runs meanwhile. `status`
/// says which attempt comes and when, `retry` and `reply` are refused, `cancel` ends it.
#[test]
fn a_run_in_a_backoff_frees_its_slot_and_can_be_cancelled() {
    let p = Project::new("{ name: work, attempts: 2, backoff: { initial: 1h } }", 2);
    let path = p.decree().join("machines/flaky/machine.yml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{text}concurrency_group: shared\n")).unwrap();
    p.queue(A, "flaky");
    p.queue(B, "other");
    let daemon = p.daemon();
    p.until_backoff(A);
    until("the other run", || p.ran().contains(&"other".to_string()));
    daemon.kill();

    let doc = p.json(&["status", "--format", "json"], schema::CLI_STATUS_SCHEMA);
    let row = &doc["runs"]["waiting"][0];
    assert_eq!(row["id"], A);
    assert_eq!(row["attempt"], 2);
    assert!(row["retry_at"].is_string(), "{row}");
    assert_eq!(
        doc["attention"],
        serde_json::json!([]),
        "no person is needed"
    );
    let (_, text, _) = p.run(&["status", A]);
    assert!(text.contains("attempt 2 at "), "{text}");

    let (code, _, err) = p.run(&["retry", A]);
    assert_eq!(code, 1);
    assert!(err.contains("backoff"), "{err}");
    let (code, _, err) = p.run(&["reply", A, "approve"]);
    assert_eq!(code, 1, "{err}");

    let (code, out, err) = p.run(&["cancel", A]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("in `work`"), "{out}");
    assert_eq!(p.events(A).last().unwrap()["cancelled"], true);
    assert_eq!(p.ran(), ["entered", "flaky 1", "other"]);
}

/// The wait is in the log, so a new daemon goes on from it with the right attempt.
#[test]
fn a_backoff_outlives_the_daemon() {
    let p = Project::new(
        "{ name: work, attempts: [one, two], backoff: { initial: 2s } }",
        2,
    );
    p.queue(A, "flaky");
    let daemon = p.daemon();
    p.until_backoff(A);
    daemon.kill();
    assert_eq!(p.ran(), ["entered", "flaky 1 one"]);
    let (code, _, err) = p.run(&["daemon", "--once"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(p.ran(), ["entered", "flaky 1 one", "flaky 2 two"]);
    assert_eq!(p.events(A).last().unwrap()["state"], "done");
}

/// A child run waits out its backoff while its parent waits for it.
#[test]
fn a_child_run_backs_off_too() {
    let p = Project::new("{ name: work, attempts: 2, backoff: { initial: 1s } }", 2);
    p.queue(A, "parent");
    let (code, _, err) = p.run(&["daemon", "--once"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(p.ran(), ["entered", "flaky 1", "flaky 2"]);
    assert_eq!(p.events(A).last().unwrap()["state"], "done");
}

/// A crash in the attempt after a backoff interrupts the run, as one in the first attempt
/// does: the attempt does not run again until a person says so.
#[test]
fn a_crash_after_a_backoff_does_not_run_the_attempt_again() {
    let p = Project::new("{ name: work, attempts: 2, backoff: { initial: 1s } }", 9);
    common::write_script(
        &p.decree().join("scripts/work"),
        "#!/usr/bin/env bash\necho \"flaky $DECREE_ATTEMPT\" >> ran.log\n\
         [ \"$DECREE_ATTEMPT\" = 1 ] && exit 1\nexec sleep 2\n",
    );
    p.queue(A, "flaky");
    let daemon = p.daemon();
    until("the second attempt", || {
        p.ran().contains(&"flaky 2".to_string())
    });
    daemon.kill();
    let doc = p.json(
        &["status", A, "--format", "json"],
        schema::CLI_STATUS_SCHEMA,
    );
    assert_eq!(doc["status"], "interrupted");
    p.run(&["daemon", "--once"]);
    assert_eq!(p.ran(), ["entered", "flaky 1", "flaky 2"]);
    let events = p.events(A);
    let last = events.last().unwrap();
    assert_eq!(
        (&last["type"], &last["cause"]),
        (&"interrupted".into(), &"crash".into())
    );
}

/// V16 refuses a `backoff` that can do nothing, or is no wait.
#[test]
fn check_refuses_a_backoff_that_makes_no_sense() {
    for (invoke, says) in [
        ("{ name: work, backoff: { initial: 1s } }", "only one"),
        (
            "{ name: work, attempts: 2, backoff: { initial: 0s } }",
            "`initial` is 0",
        ),
        (
            "{ name: work, attempts: 2, backoff: { initial: 1s, factor: 0.5 } }",
            "`factor` 0.5",
        ),
        (
            "{ name: work, attempts: 2, backoff: { initial: 1m, max: 1s } }",
            "`max` is shorter",
        ),
        (
            "{ name: work, attempts: 2, backoff: { factor: 2 } }",
            "initial",
        ),
    ] {
        let p = Project::new(invoke, 1);
        let (code, out, err) = p.run(&["check"]);
        assert_ne!(code, 0, "{invoke}");
        assert!(format!("{out}{err}").contains(says), "{invoke}: {out}{err}");
    }
    let good = "{ name: work, attempts: 5, backoff: { initial: 30s, factor: 2, max: 10m } }";
    let p = Project::new(good, 1);
    let (code, out, err) = p.run(&["check"]);
    assert_eq!(code, 0, "{out}{err}");
    let machine: Value = serde_norway::from_str(&FLAKY.replace("INVOKE", good)).unwrap();
    let errors = schema::errors(&schema::validator(schema::MACHINE_SCHEMA), &machine);
    assert!(errors.is_empty(), "{errors:#?}");
    p.run(&["graph"]);
    let graph = fs::read_to_string(p.decree().join("machines/flaky/graph.md")).unwrap();
    assert!(graph.contains("backoff: 30s × 2, at most 10m"), "{graph}");
}
