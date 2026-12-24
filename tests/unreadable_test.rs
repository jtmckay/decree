//! A run whose `events.jsonl` a crash or a power loss tore (docs/reference/runs.md, Events):
//! a torn last line is ended when the run is next written, and a run that still cannot be read
//! stands still, named in `.decree/attention/` and `decree status`, while every other run goes
//! on. Each test builds its own `.decree/` in a temp directory and drives the `decree` binary.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

mod common;
#[path = "common/schema.rs"]
mod schema;

const TORN: &str = "20260101T000000.000000Z-00000a";
const NEXT: &str = "20260101T000000.000001Z-00000b";

const WORK: &str = "\
name: work
description: One script.
initial: work
states:
  work:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

struct Project {
    tmp: TempDir,
}

impl Project {
    /// A project where run `TORN` started and its log goes on with `tail`, as a crash left
    /// it, and `NEXT` is queued behind it.
    fn torn(tail: &[u8]) -> Project {
        let p = Project {
            tmp: TempDir::new().unwrap(),
        };
        common::write_file(&p.decree().join("machines/work/machine.yml"), WORK);
        common::write_script(
            &p.decree().join("machines/work/scripts/work"),
            "#!/usr/bin/env bash\necho ran\n",
        );
        fs::create_dir_all(p.decree().join("inbox")).unwrap();
        p.queue(TORN);
        assert_eq!(p.run(&["daemon", "--once"]).0, 0);
        let log = p.log(TORN);
        let text = fs::read_to_string(&log).unwrap();
        // Up to and with the claim, as when the machine stopped during the first script.
        let first = text.lines().next().unwrap();
        fs::write(&log, [first.as_bytes(), b"\n", tail].concat()).unwrap();
        p.queue(NEXT);
        p
    }

    fn decree(&self) -> PathBuf {
        self.tmp.path().join(".decree")
    }

    fn log(&self, id: &str) -> PathBuf {
        self.decree().join("runs").join(id).join("events.jsonl")
    }

    fn queue(&self, id: &str) {
        fs::write(
            self.decree().join(format!("inbox/{id}.md")),
            format!("---\nid: {id}\nmachine: work\n---\n"),
        )
        .unwrap();
    }

    /// Exit code, stdout, stderr.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let out = common::std_decree_at(self.tmp.path())
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Every event of run `id`; each line must be one.
    fn events(&self, id: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.log(id)).unwrap();
        assert!(text.ends_with('\n'), "{text:?}");
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn attention(&self, id: &str) -> PathBuf {
        self.decree().join(format!("attention/{id}.md"))
    }

    fn status(&self) -> Value {
        let (code, out, err) = self.run(&["status", "--format", "json"]);
        assert_eq!(code, 0, "{err}");
        let doc: Value = serde_json::from_str(&out).unwrap();
        let errors = schema::errors(&schema::validator(schema::CLI_STATUS_SCHEMA), &doc);
        assert!(errors.is_empty(), "{errors:#?}");
        doc
    }
}

/// The tail a power loss leaves, whether NULs where the filesystem had not written the data
/// yet or half a line: the start drops it, marks the run `interrupted`, and runs the next
/// message; `decree retry` then finishes the torn run.
#[test]
fn a_torn_last_line_is_dropped_and_the_run_is_interrupted() {
    for tail in [&[0u8; 1976][..], b"{\"seq\":2,\"type\":\"scr"] {
        let p = Project::torn(tail);
        let (_, _, err) = p.run(&["daemon", "--once"]);
        assert!(err.contains(&format!("`decree retry {TORN}`")), "{err}");
        let events = p.events(TORN);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["type"], "interrupted");
        assert_eq!(p.events(NEXT).last().unwrap()["state"], "done");

        assert_eq!(p.run(&["retry", TORN]).0, 0);
        assert_eq!(p.run(&["daemon", "--once"]).0, 0);
        assert_eq!(p.events(TORN).last().unwrap()["state"], "done");
    }
}

/// A whole line that is not an event (an older decree appended after the tear) is not
/// guessed at: the run stands still and says why, the next message runs, and every start and
/// `status` works. Once a person deletes the line, the run is as any other.
#[test]
fn a_run_that_cannot_be_read_stops_no_other() {
    let p = Project::torn(&[&[0u8; 100][..], b"{\"seq\":2}\n"].concat());
    let (_, _, err) = p.run(&["daemon", "--once"]);
    let why = format!(".decree/runs/{TORN}/events.jsonl: line 2 is not an event");
    assert!(err.contains(&why), "{err}");
    assert_eq!(p.events(NEXT).last().unwrap()["state"], "done");

    let file = fs::read_to_string(p.attention(TORN)).unwrap();
    assert!(file.contains("status: unreadable"), "{file}");
    assert!(file.contains("line 2 is not an event"), "{file}");
    let frontmatter = schema::frontmatter_to_json(&file).unwrap();
    let errors = schema::errors(&schema::validator(schema::ATTENTION_SCHEMA), &frontmatter);
    assert!(errors.is_empty(), "{errors:#?}");

    let doc = p.status();
    assert_eq!(doc["counts"]["unreadable"], 1);
    assert_eq!(doc["runs"]["unreadable"][0]["id"], TORN);
    assert_eq!(doc["attention"][0]["status"], "unreadable");
    let (_, text, _) = p.run(&["status"]);
    assert!(text.contains("unreadable: 1"), "{text}");
    // The commands about it say what is wrong with it.
    for args in [["retry", TORN], ["cancel", TORN], ["status", TORN]] {
        let (code, _, err) = p.run(&args);
        assert_eq!(code, 1, "{args:?}");
        assert!(err.contains("is not an event"), "{args:?}: {err}");
    }

    let text = fs::read(p.log(TORN)).unwrap();
    let first = text.iter().position(|b| *b == b'\n').unwrap() + 1;
    fs::write(p.log(TORN), &text[..first]).unwrap();
    p.run(&["daemon", "--once"]);
    assert_eq!(p.events(TORN)[1]["type"], "interrupted");
    let file = fs::read_to_string(p.attention(TORN)).unwrap();
    assert!(file.contains("status: interrupted"), "{file}");
    assert_eq!(p.status()["counts"]["unreadable"], 0);
}

/// A run whose `message.md` is gone stops no other either.
#[test]
fn a_run_without_its_message_stops_no_other() {
    let p = Project::torn(b"");
    fs::remove_file(p.decree().join(format!("runs/{TORN}/message.md"))).unwrap();
    p.run(&["daemon", "--once"]);
    assert_eq!(p.events(NEXT).last().unwrap()["state"], "done");
    assert_eq!(p.run(&["daemon", "--once"]).0, 0);
    p.status();
}
