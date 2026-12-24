//! The daemon's socket, `.decree/daemon.sock` (docs/reference/socket.md): JSON-RPC 2.0, one
//! object per line. A message queued over it, or by `decree emit` (which sends `wake`), starts
//! its run at once, not at the next poll; `reply` continues a waiting run; refusals carry the
//! spec's codes and decree's `-32001`; one daemon owns the socket, decided by a lock on
//! `cache/daemon.lock`, and replaces a stale one.
//! Every result, and every `credits`, `event` and `events.overflow` notification, is validated
//! against `schema/v1/openrpc.json` (an `event`'s `event` against `events.schema.json`). Each daemon polls every hour, so a run that starts within a
//! second was woken, and a notification within a second was sent by the credits monitor.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod common;
use common::write_script;
#[path = "common/schema.rs"]
mod schema;

/// Asks a person, then finishes; a typed `n`, and at most `QUEUE` of its messages wait.
const GATE: &str = "\
name: gate
description: Waits for a person.
queue: QUEUE
data:
  n: { type: int, default: 0 }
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

/// Has no `queue`: no bound, so no credits.
const FREE: &str = "\
name: free
description: Has no queue bound.
initial: work
states:
  work:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

/// Holds its one slot until a `release` file appears in the project root, which it takes;
/// at most 2 of its messages wait.
const BUSY: &str = "\
name: busy
description: Works until released.
queue: 2
initial: work
states:
  work:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

const BUSY_WORK: &str = "#!/usr/bin/env bash\nuntil rm release 2>/dev/null; do sleep 0.02; done\n";

/// How long a woken run may take to start: well before the hour-long poll.
const WOKEN: Duration = Duration::from_secs(1);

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

    /// Add machine `name` from `text`, with a script `work` of `script`.
    fn machine(&self, name: &str, text: &str, script: &str) {
        let dir = self.decree().join("machines").join(name);
        common::write_file(&dir.join("machine.yml"), text);
        write_script(&dir.join("scripts/work"), script);
    }

    fn socket(&self) -> PathBuf {
        self.decree().join("daemon.sock")
    }

    fn cmd(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = common::std_decree_at(self.tmp.path());
        cmd.env("NO_COLOR", "1").args(args);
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

    fn inbox(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.decree().join("inbox"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".md") && !n.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    fn events(&self, id: &str) -> Vec<Value> {
        fs::read_to_string(self.decree().join("runs").join(id).join("events.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// `(run, seq)` of every event of every run on disk.
    fn all_events(&self) -> std::collections::BTreeSet<(String, u64)> {
        let mut all = std::collections::BTreeSet::new();
        for entry in fs::read_dir(self.decree().join("runs")).unwrap() {
            let id = entry.unwrap().file_name().into_string().unwrap();
            for event in self.events(&id) {
                all.insert((id.clone(), event["seq"].as_u64().unwrap()));
            }
        }
        all
    }

    /// The runs whose `message.md` names `parent`.
    fn children(&self, parent: &str) -> Vec<String> {
        fs::read_dir(self.decree().join("runs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|id| {
                fs::read_to_string(self.decree().join("runs").join(id).join("message.md"))
                    .is_ok_and(|m| m.contains(&format!("parent: {parent}\n")))
            })
            .collect()
    }

    /// Whether run `id`'s last event is `type`.
    fn last_is(&self, id: &str, kind: &str) -> bool {
        self.events(id).last().is_some_and(|e| e["type"] == kind)
    }

    /// Start `decree daemon` with `args`; returns once it printed its first two lines.
    fn daemon(&self, args: &[&str]) -> Daemon {
        let mut daemon = self.spawn_daemon(args);
        daemon.read_head();
        daemon
    }

    /// Start `decree daemon` with `args`, without waiting for it to print anything.
    fn spawn_daemon(&self, args: &[&str]) -> Daemon {
        let mut child = self
            .cmd(&[&["daemon"], args].concat())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (tx, lines) = mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Daemon {
            child,
            lines,
            head: Vec::new(),
        }
    }
}

struct Daemon {
    child: Child,
    lines: mpsc::Receiver<String>,
    /// The first two lines it printed.
    head: Vec<String>,
}

impl Daemon {
    /// Wait for its first two lines, into `head`.
    fn read_head(&mut self) {
        for _ in 0..2 {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(20))
                .expect("the daemon printed its start lines");
            self.head.push(line);
        }
    }

    /// SIGTERM it and wait for it to exit.
    fn stop(&mut self) {
        // SAFETY: sends SIGTERM to the daemon this test spawned.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the daemon did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.stop();
        }
    }
}

/// A connection to the socket.
struct Client {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Client {
    fn connect(path: &Path) -> Client {
        let stream = UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Client {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        }
    }

    /// Send `line` as it is, and read one line back.
    fn raw(&mut self, line: &str) -> Value {
        self.writer.write_all(line.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
        let mut back = String::new();
        self.reader.read_line(&mut back).unwrap();
        assert!(back.ends_with('\n'), "one line per response: {back:?}");
        serde_json::from_str(&back).unwrap()
    }

    /// Call `method` with `params` as request `id` 1; the response.
    fn call(&mut self, method: &str, params: Value) -> Value {
        let response = self.raw(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string(),
        );
        assert_eq!(response["jsonrpc"], "2.0", "{response}");
        assert_eq!(response["id"], 1, "{response}");
        response
    }

    /// `call`, which must succeed; its result, validated against the OpenRPC document.
    fn ok(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params);
        let result = response
            .get("result")
            .unwrap_or_else(|| panic!("{method}: {response}"))
            .clone();
        assert_valid_result(method, &result);
        result
    }

    /// The next line, which must be a `credits` notification within `limit`; its params,
    /// validated against the OpenRPC document. `None` if none came.
    fn credits(&mut self, limit: Duration) -> Option<Value> {
        self.reader.get_ref().set_read_timeout(Some(limit)).unwrap();
        let mut back = String::new();
        let read = self.reader.read_line(&mut back);
        self.reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        match read {
            Ok(n) if n > 0 => {}
            _ => {
                assert!(back.is_empty(), "a partial line: {back:?}");
                return None;
            }
        }
        let notification: Value = serde_json::from_str(&back).unwrap();
        assert_eq!(notification["jsonrpc"], "2.0", "{notification}");
        assert_eq!(notification["method"], "credits", "{notification}");
        assert!(notification.get("id").is_none(), "{notification}");
        assert_valid_notification("credits", &notification["params"]);
        Some(notification["params"].clone())
    }

    /// Read `credits` notifications until `machine`'s credits are `value`, each within
    /// `limit` of the one before; the time that took. Each value on the way is one the
    /// credits passed through (changes may be coalesced).
    fn credits_reach(&mut self, machine: &str, value: Value, limit: Duration) -> Duration {
        let start = Instant::now();
        loop {
            let params = self
                .credits(limit)
                .unwrap_or_else(|| panic!("no notification of `{machine}` reaching {value}"));
            if params["machines"].get(machine) == Some(&value) {
                return start.elapsed();
            }
        }
    }

    /// The next line within `limit`, a notification (no `id`); `None` if none came.
    fn notification(&mut self, limit: Duration) -> Option<Value> {
        self.reader.get_ref().set_read_timeout(Some(limit)).unwrap();
        let mut back = String::new();
        let read = self.reader.read_line(&mut back);
        self.reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        match read {
            Ok(n) if n > 0 => {}
            _ => {
                assert!(back.is_empty(), "a partial line: {back:?}");
                return None;
            }
        }
        let notification: Value = serde_json::from_str(&back).unwrap();
        assert_eq!(notification["jsonrpc"], "2.0", "{notification}");
        assert!(notification.get("id").is_none(), "{notification}");
        let method = notification["method"].as_str().unwrap();
        assert_valid_notification(method, &notification["params"]);
        Some(notification)
    }

    /// `events.subscribe` with `params`; its result, validated.
    fn subscribe(&mut self, params: Value) -> Value {
        self.ok("events.subscribe", params)
    }

    /// Read `event` notifications, each within `limit` of the one before, until `done` holds
    /// of all read so far; their params, each stamped with when it was read. Panics on an
    /// `events.overflow`, or if none comes within `limit`.
    fn events_until(&mut self, limit: Duration, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let mut events = Vec::new();
        while !done(&events) {
            let notification = self
                .notification(limit)
                .unwrap_or_else(|| panic!("no event within {limit:?}; had {events:#?}"));
            assert_eq!(notification["method"], "event", "{notification}");
            let mut params = notification["params"].clone();
            params["read_at"] = json!(now_ms());
            events.push(params);
        }
        events
    }

    /// `call`, which must fail with `code`; its error.
    fn refused(&mut self, method: &str, params: Value, code: i64) -> Value {
        let response = self.call(method, params);
        assert_eq!(response["error"]["code"], code, "{method}: {response}");
        assert!(response.get("result").is_none(), "{response}");
        assert_documented_error(method, code);
        response["error"].clone()
    }
}

fn openrpc() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/v1/openrpc.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// `value`, or what its `$ref` (a `#/...` pointer into the OpenRPC document) points at.
fn resolve<'a>(doc: &'a Value, value: &'a Value) -> &'a Value {
    match value.get("$ref").and_then(Value::as_str) {
        Some(pointer) => doc.pointer(pointer.trim_start_matches('#')).unwrap(),
        None => value,
    }
}

fn method<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == name)
        .unwrap_or_else(|| panic!("openrpc.json has no method `{name}`"))
}

/// `schema` with each `$ref` into the OpenRPC document (`#/components/schemas/...`)
/// replaced by what it points at, so it validates on its own; a `$ref` to another of decree's
/// schemas (`events.schema.json`) is kept, and resolved offline by `schema::validator`.
fn inline(doc: &Value, schema: &Value) -> Value {
    match schema {
        Value::Object(map) => match map.get("$ref").and_then(Value::as_str) {
            Some(pointer) if pointer.starts_with('#') => {
                inline(doc, doc.pointer(pointer.trim_start_matches('#')).unwrap())
            }
            _ => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), inline(doc, v)))
                    .collect(),
            ),
        },
        Value::Array(items) => Value::Array(items.iter().map(|v| inline(doc, v)).collect()),
        other => other.clone(),
    }
}

/// `value` is valid against `schema`, a schema in the OpenRPC document.
fn assert_valid(what: &str, doc: &Value, schema: &Value, value: &Value) {
    let validator = schema::validator(&inline(doc, schema).to_string());
    let errors = schema::errors(&validator, value);
    assert!(errors.is_empty(), "{what}: {value}: {errors:?}");
}

/// `result` is valid against method `name`'s result schema in `schema/v1/openrpc.json`.
fn assert_valid_result(name: &str, result: &Value) {
    let doc = openrpc();
    let descriptor = resolve(&doc, &method(&doc, name)["result"]);
    assert_valid(name, &doc, &descriptor["schema"], result);
}

/// `params` are valid against the by-name params of notification `name` (the document's
/// `x-notifications`): each param's schema, the required ones present, no other.
fn assert_valid_notification(name: &str, params: &Value) {
    thread_local! {
        /// Each notification's validator, built once per thread: a stream sends thousands.
        static VALIDATORS: std::cell::RefCell<std::collections::HashMap<String, std::rc::Rc<jsonschema::Validator>>> =
            Default::default();
    }
    let validator = VALIDATORS.with(|cache| {
        let mut cache = cache.borrow_mut();
        let validator = cache
            .entry(name.to_string())
            .or_insert_with(|| std::rc::Rc::new(notification_validator(name)));
        std::rc::Rc::clone(validator)
    });
    let errors = schema::errors(&validator, params);
    assert!(errors.is_empty(), "{name}: {params}: {errors:?}");
}

/// The validator of notification `name`'s by-name params.
fn notification_validator(name: &str) -> jsonschema::Validator {
    let doc = openrpc();
    let notification = doc["x-notifications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["name"] == name)
        .unwrap_or_else(|| panic!("openrpc.json has no notification `{name}`"));
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for param in notification["params"].as_array().unwrap() {
        let param = resolve(&doc, param);
        let key = param["name"].as_str().unwrap().to_string();
        if param["required"] == true {
            required.push(json!(key));
        }
        properties.insert(key, param["schema"].clone());
    }
    let schema = json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    });
    schema::validator(&inline(&doc, &schema).to_string())
}

/// Method `name` documents error `code` (the spec's own codes need not be listed).
fn assert_documented_error(name: &str, code: i64) {
    if [-32700, -32600, -32601].contains(&code) {
        return;
    }
    let doc = openrpc();
    let codes: Vec<i64> = method(&doc, name)["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| resolve(&doc, e)["code"].as_i64().unwrap())
        .collect();
    assert!(codes.contains(&code), "{name} does not list {code}");
}

/// Now, in milliseconds since the epoch.
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// An event's `ts` in milliseconds since the epoch.
fn ts_ms(event: &Value) -> i64 {
    chrono::DateTime::parse_from_rfc3339(event["ts"].as_str().unwrap())
        .unwrap()
        .timestamp_millis()
}

/// `(run, seq)` of each `event` notification's params.
fn keys(events: &[Value]) -> std::collections::BTreeSet<(String, u64)> {
    events
        .iter()
        .map(|e| {
            (
                e["run"].as_str().unwrap().to_string(),
                e["event"]["seq"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// Whether `events` hold run `id`'s `run_finished`.
fn finished(events: &[Value], id: &str) -> bool {
    events
        .iter()
        .any(|e| e["run"] == id && e["event"]["type"] == "run_finished")
}

/// Wait up to `limit` for `done`; whether it came.
fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// The wait id run `id` waits on, once its last event is `waiting`.
fn wait_id(p: &Project, id: &str) -> String {
    let mut wait = None;
    assert!(
        within(Duration::from_secs(20), || {
            wait = p
                .events(id)
                .last()
                .filter(|e| e["type"] == "waiting")
                .and_then(|e| e["wait_id"].as_str().map(String::from));
            wait.is_some()
        }),
        "run {id} never waited: {:?}",
        p.events(id)
    );
    wait.unwrap()
}

/// AC: `decree daemon --interval 1h` with nothing to do; `emit` over the socket answers the
/// new id, the file is in `inbox/` or claimed, and its run starts within a second.
#[test]
fn emit_over_the_socket_queues_durably_and_starts_the_run_at_once() {
    let p = Project::new(5);
    let daemon = p.daemon(&["--interval", "1h"]);
    assert_eq!(
        daemon.head,
        [
            "decree daemon: polling every 3600s",
            "decree daemon: listening on .decree/daemon.sock"
        ]
    );
    let mut client = Client::connect(&p.socket());
    let result = client.ok(
        "emit",
        json!({ "machine": "gate", "params": { "n": 3 }, "body": "Hello.\n" }),
    );
    let id = result["id"].as_str().unwrap().to_string();
    let run = p.decree().join("runs").join(&id);
    assert!(
        p.decree().join("inbox").join(format!("{id}.md")).exists() || run.exists(),
        "the message is on disk when the id is sent"
    );
    assert!(
        within(WOKEN, || run.join("events.jsonl").exists()),
        "run {id} did not start within a second"
    );
    let message = fs::read_to_string(run.join("message.md")).unwrap();
    assert!(message.contains("machine: gate"), "{message}");
    assert!(message.contains("n: 3"), "{message}");
    assert!(message.contains("trigger: emit"), "{message}");
    assert!(message.ends_with("---\nHello.\n"), "{message}");

    // The whole-message form, as `decree emit` reads stdin.
    let result = client.ok(
        "emit",
        json!({ "message": "---\nmachine: gate\n---\nWhole.\n" }),
    );
    let id = result["id"].as_str().unwrap().to_string();
    let run = p.decree().join("runs").join(&id);
    assert!(within(WOKEN, || run.join("events.jsonl").exists()));
}

/// AC: `decree emit` from a shell wakes the daemon (its `wake` notification), so the run
/// starts within a second; with the socket gone, the emit still succeeds and the run starts
/// at the next poll.
#[test]
fn decree_emit_wakes_the_daemon_and_without_a_socket_the_poll_finds_it() {
    let p = Project::new(5);
    let daemon = p.daemon(&["--interval", "1h"]);
    let out = p
        .cmd(&["emit", "--machine", "gate"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let run = p.decree().join("runs").join(&id);
    assert!(
        within(WOKEN, || run.join("events.jsonl").exists()),
        "run {id} did not start within a second"
    );
    drop(daemon);
    assert!(!p.socket().exists(), "the daemon removes its socket");

    // A daemon whose socket is gone: the emit's wake fails silently, and the poll finds it.
    let _daemon = p.daemon(&["--interval", "1s"]);
    fs::remove_file(p.socket()).unwrap();
    let out = p
        .cmd(&["emit", "--machine", "gate"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let run = p.decree().join("runs").join(&id);
    assert!(within(Duration::from_secs(10), || run
        .join("events.jsonl")
        .exists()));
}

/// AC: a waiting run continues within a second of a `reply` over the socket; a second reply
/// to the same wait id is `-32602`.
#[test]
fn reply_over_the_socket_continues_the_run_and_a_second_is_refused() {
    let p = Project::new(5);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut client = Client::connect(&p.socket());
    let id = client.ok("emit", json!({ "machine": "gate" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let wait = wait_id(&p, &id);
    let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let result = client.ok(
        "reply",
        json!({ "to": wait, "event": "approve", "note": "Fine.", "traceparent": traceparent }),
    );
    assert!(result["id"].is_string(), "{result}");
    assert!(
        within(WOKEN, || p
            .events(&id)
            .iter()
            .any(|e| e["type"] == "received" && e["event"] == "approve")),
        "run {id} did not continue within a second: {:?}",
        p.events(&id)
    );
    // Delivered: the wait is over.
    let error = client.refused("reply", json!({ "to": wait, "event": "approve" }), -32602);
    assert!(
        error["data"].as_str().unwrap().contains("is not waiting"),
        "{error}"
    );

    // Two replies to one wait before either is delivered (the queue held meanwhile): the
    // second is refused as `decree reply` refuses it, and only the first is queued.
    let id = client.ok("emit", json!({ "machine": "gate" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let wait = wait_id(&p, &id);
    let out = p.cmd(&["pause"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    client.ok("reply", json!({ "to": wait, "event": "approve" }));
    let error = client.refused("reply", json!({ "to": wait, "event": "stop" }), -32602);
    assert!(
        error["data"]
            .as_str()
            .unwrap()
            .contains(&format!("wait {wait} already has a reply queued")),
        "{error}"
    );
    assert_eq!(p.inbox().len(), 1);
    // `decree resume` wakes the daemon, which delivers the first.
    let out = p.cmd(&["resume"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        within(WOKEN, || p
            .events(&id)
            .iter()
            .any(|e| e["type"] == "received" && e["event"] == "approve")),
        "{:?}",
        p.events(&id)
    );
}

/// `retry` over the socket makes a finished run `pending` and the daemon continues it at
/// once; its result `{ "redriven": [] }` (it has no parent) validates against `openrpc.json`. A second retry of the run while
/// it waits again is `-32602`, as `decree retry` refuses it.
#[test]
fn retry_over_the_socket_continues_a_finished_run_at_once() {
    let p = Project::new(5);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut client = Client::connect(&p.socket());
    let id = client.ok("emit", json!({ "machine": "gate" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let wait = wait_id(&p, &id);
    client.ok("reply", json!({ "to": wait, "event": "stop" }));
    assert!(
        within(Duration::from_secs(20), || p
            .events(&id)
            .iter()
            .any(|e| e["type"] == "run_finished")),
        "run {id} never finished: {:?}",
        p.events(&id)
    );
    let waits_before = p
        .events(&id)
        .iter()
        .filter(|e| e["type"] == "waiting")
        .count();

    let result = client.ok("retry", json!({ "id": id, "state": "approval" }));
    assert_eq!(result, json!({ "redriven": [] }));
    assert!(
        within(WOKEN, || {
            let events = p.events(&id);
            events.iter().any(|e| e["source"] == "retry")
                && events.iter().filter(|e| e["type"] == "waiting").count() > waits_before
        }),
        "run {id} did not continue within a second: {:?}",
        p.events(&id)
    );
    let error = client.refused("retry", json!({ "id": id }), -32602);
    assert!(
        error["data"].as_str().unwrap().contains("is waiting"),
        "{error}"
    );
}

/// Invokes `kid`; its result is the parent's event.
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

/// AC (B09): the socket's `retry` of a child whose parent ended `failed` with it redrives the
/// parent: `redriven` names it, the result validates against `openrpc.json` (`ok` checks),
/// and the parent then finishes in `done`.
#[test]
fn retry_over_the_socket_names_the_parent_it_redrove() {
    let p = Project::new(5);
    p.machine("mom", MOM, "#!/usr/bin/env bash\n");
    p.machine(
        "kid",
        KID,
        "#!/usr/bin/env bash\n[ -e \"$DECREE_PROJECT_ROOT/fixed\" ]\n",
    );
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut client = Client::connect(&p.socket());
    let mom = client.ok("emit", json!({ "machine": "mom" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        within(Duration::from_secs(20), || p.last_is(&mom, "run_finished")),
        "run {mom} never finished: {:?}",
        p.events(&mom)
    );
    let kid = p.children(&mom).pop().expect("mom started kid");
    fs::write(p.tmp.path().join("fixed"), "").unwrap();

    let result = client.ok("retry", json!({ "id": kid }));
    assert_eq!(result, json!({ "redriven": [mom] }));
    assert!(
        within(Duration::from_secs(20), || {
            p.events(&mom)
                .last()
                .is_some_and(|e| e["type"] == "run_finished" && e["state"] == "done")
        }),
        "run {mom} did not finish in done: {:?}",
        p.events(&mom)
    );
}

/// AC: an unknown machine and a param of the wrong type are `-32602`, a full queue `-32001`
/// with its machine and bound; nothing is queued for any.
#[test]
fn refused_emits_get_their_codes_and_queue_nothing() {
    let p = Project::new(1);
    // Held, so the daemon claims nothing and the placed message fills the queue.
    let out = p.cmd(&["pause"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    common::write_file(
        &p.decree().join("inbox/placed.md"),
        "---\nmachine: gate\n---\nPlaced.\n",
    );
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut client = Client::connect(&p.socket());
    let before = p.inbox();

    let error = client.refused("emit", json!({ "machine": "nope" }), -32602);
    assert!(
        error["data"]
            .as_str()
            .unwrap()
            .contains("unknown machine `nope`"),
        "{error}"
    );
    let error = client.refused(
        "emit",
        json!({ "machine": "gate", "params": { "n": "three" } }),
        -32602,
    );
    assert!(error["data"].as_str().unwrap().contains('n'), "{error}");
    let error = client.refused("emit", json!({ "machine": "gate" }), -32001);
    assert_eq!(error["data"], json!({ "machine": "gate", "queue": 1 }));
    assert_eq!(p.inbox(), before, "nothing was queued");
}

/// AC: two `emit`s with one `idempotency_key`, sent at once on two connections, repeated:
/// both results carry the same id, exactly one has `duplicate: true`, and one message is
/// queued for each key. Held, so the daemon claims nothing and `inbox/` holds what was queued.
#[test]
fn concurrent_emits_with_one_key_queue_once() {
    let p = Project::new(100);
    let out = p.cmd(&["pause"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let _daemon = p.daemon(&["--interval", "1h"]);
    let socket = p.socket();
    for round in 0..10 {
        let key = format!("k2.{round}");
        let barrier = std::sync::Barrier::new(2);
        let results: Vec<Value> = thread::scope(|s| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let mut client = Client::connect(&socket);
                    let (barrier, key) = (&barrier, &key);
                    s.spawn(move || {
                        barrier.wait();
                        client.ok(
                            "emit",
                            json!({ "machine": "gate", "body": "Once.\n", "idempotency_key": key }),
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(results[0]["id"], results[1]["id"], "{results:?}");
        let duplicates = results.iter().filter(|r| r["duplicate"] == true).count();
        assert_eq!(duplicates, 1, "{results:?}");
        let id = results[0]["id"].as_str().unwrap();
        let queued: Vec<String> = p
            .inbox()
            .into_iter()
            .filter(|name| {
                fs::read_to_string(p.decree().join("inbox").join(name))
                    .unwrap()
                    .contains(&format!("idempotency_key: {key}\n"))
            })
            .collect();
        assert_eq!(queued, [format!("{id}.md")], "round {round}");
    }
}

/// AC: `queue: 1`, full with a message a key queued: its retry over the socket answers the
/// first id with `duplicate: true`, not `-32001`; another message is still refused. A bad
/// key is invalid params.
#[test]
fn a_retry_into_a_full_queue_is_the_first_id_not_a_refusal() {
    let p = Project::new(1);
    let out = p.cmd(&["pause"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut client = Client::connect(&p.socket());
    let params = json!({ "machine": "gate", "body": "Hi.\n", "idempotency_key": "k5" });
    let first = client.ok("emit", params.clone());
    assert!(first.get("duplicate").is_none(), "{first}");
    let retry = client.ok("emit", params);
    assert_eq!(retry, json!({ "id": first["id"], "duplicate": true }));
    // The whole-message form: the frontmatter's key, the same answer.
    let retry = client.ok(
        "emit",
        json!({ "message": "---\nmachine: gate\nidempotency_key: k5\n---\nOther.\n" }),
    );
    assert_eq!(retry, json!({ "id": first["id"], "duplicate": true }));
    client.refused(
        "emit",
        json!({ "machine": "gate", "idempotency_key": "k6" }),
        -32001,
    );
    let error = client.refused(
        "emit",
        json!({ "machine": "gate", "idempotency_key": "" }),
        -32602,
    );
    assert!(
        error["data"]
            .as_str()
            .unwrap()
            .contains("`idempotency_key` must be"),
        "{error}"
    );
    assert_eq!(p.inbox().len(), 1);
}

/// AC: malformed JSON, a request without `jsonrpc: "2.0"` and an unknown method get
/// `-32700`, `-32600` and `-32601`, and the connection stays usable. Batches and
/// notifications are as the spec says.
#[test]
fn protocol_errors_get_the_spec_codes_and_the_connection_stays_usable() {
    let p = Project::new(5);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut client = Client::connect(&p.socket());
    let parse = client.raw("{\"jsonrpc\": \"2.0\", \"id\": 1, \"method\": ");
    assert_eq!(parse["error"]["code"], -32700, "{parse}");
    assert_eq!(parse["id"], Value::Null);
    let invalid = client.raw(r#"{"id": 7, "method": "wake"}"#);
    assert_eq!(invalid["error"]["code"], -32600, "{invalid}");
    assert_eq!(invalid["id"], 7);
    client.refused("launch", json!({}), -32601);
    // Still usable: a request is answered.
    assert_eq!(client.ok("wake", json!({})), json!({}));

    // A batch: a notification is not answered, the others are, in a batch.
    let batch = client.raw(
        &json!([
            { "jsonrpc": "2.0", "method": "wake" },
            { "jsonrpc": "2.0", "id": "a", "method": "emit", "params": { "machine": "nope" } },
            { "jsonrpc": "2.0", "id": "b", "method": "wake" },
            1
        ])
        .to_string(),
    );
    let batch = batch.as_array().unwrap();
    assert_eq!(batch.len(), 3, "{batch:?}");
    assert_eq!(batch[0]["id"], "a");
    assert_eq!(batch[0]["error"]["code"], -32602);
    assert_eq!(batch[1]["id"], "b");
    assert_eq!(batch[1]["result"], json!({}));
    assert_eq!(batch[2]["error"]["code"], -32600);
    let empty = client.raw("[]");
    assert_eq!(empty["error"]["code"], -32600, "{empty}");
    // By-position params are not taken.
    client.refused("retry", json!(["x"]), -32602);
    // A retry of no such run.
    client.refused("retry", json!({ "id": "nope" }), -32602);
}

/// AC: a second daemon in the project, for other machines, prints that the socket is served
/// by another and polls; a daemon started after a crash left a stale socket file binds it.
#[test]
fn one_daemon_owns_the_socket_and_a_stale_one_is_replaced() {
    let p = Project::new(5);
    p.machine("busy", BUSY, BUSY_WORK);
    let first = p.daemon(&["--interval", "1h", "--machine", "gate"]);
    assert_eq!(
        first.head[1],
        "decree daemon: listening on .decree/daemon.sock"
    );
    let mut second = p.daemon(&["--interval", "1h", "--machine", "busy"]);
    assert_eq!(
        second.head[1],
        "decree daemon: .decree/daemon.sock is served by another daemon; this one polls"
    );
    // The second leaves the first's socket alone when it exits.
    second.stop();
    assert!(p.socket().exists());
    drop(first);
    assert!(!p.socket().exists());

    // A crash leaves the file, which refuses connections: the next daemon replaces it.
    drop(std::os::unix::net::UnixListener::bind(p.socket()).unwrap());
    assert!(p.socket().exists());
    let third = p.daemon(&["--interval", "1h"]);
    assert_eq!(
        third.head[1],
        "decree daemon: listening on .decree/daemon.sock"
    );
    let mut client = Client::connect(&p.socket());
    assert_eq!(client.ok("wake", json!({})), json!({}));
}

/// The pid of the process listening on the other end of `stream` (`SO_PEERCRED`).
#[cfg(target_os = "linux")]
fn peer_pid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    // SAFETY: `ucred` is plain data, for which all zeros is a valid value.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes into `cred`, which is that size.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.pid as u32)
}

#[cfg(not(target_os = "linux"))]
fn peer_pid(_stream: &UnixStream) -> Option<u32> {
    None
}

/// AC: a stale socket file left by a crash, and two daemons started at the same moment,
/// repeated: exactly one listens (the one holding `cache/daemon.lock`), a client at the path
/// reaches that one, and when the other exits the socket is still there and still answers.
/// Deciding by connect-then-delete fails this: both see the stale socket refuse, and the
/// second to delete removes the first's live socket.
#[test]
fn two_daemons_started_together_after_a_crash_leave_one_live_socket() {
    let p = Project::new(5);
    p.machine("busy", BUSY, BUSY_WORK);
    let listening = "decree daemon: listening on .decree/daemon.sock";
    let served = "decree daemon: .decree/daemon.sock is served by another daemon; this one polls";
    for round in 0..5 {
        // A crash leaves the file, which refuses connections.
        drop(std::os::unix::net::UnixListener::bind(p.socket()).unwrap());
        let mut a = p.spawn_daemon(&["--interval", "1h", "--machine", "gate"]);
        let mut b = p.spawn_daemon(&["--interval", "1h", "--machine", "busy"]);
        a.read_head();
        b.read_head();
        let (owner, mut other) = match (a.head[1].as_str(), b.head[1].as_str()) {
            (l, s) if l == listening && s == served => (a, b),
            (s, l) if l == listening && s == served => (b, a),
            heads => panic!("round {round}: not exactly one listens: {heads:?}"),
        };
        // The owner's lock is decree's, in `cache/`; `inbox/` holds messages only.
        assert!(p.decree().join("cache/daemon.lock").exists());
        assert!(!p.decree().join("inbox/.daemon.lock").exists());
        let mut client = Client::connect(&p.socket());
        assert_eq!(client.ok("wake", json!({})), json!({}));
        if let Some(pid) = peer_pid(&client.writer) {
            assert_eq!(pid, owner.child.id(), "round {round}: reached the other");
        }
        other.stop();
        assert!(
            p.socket().exists(),
            "round {round}: the other removed the socket"
        );
        let mut client = Client::connect(&p.socket());
        assert_eq!(client.ok("wake", json!({})), json!({}));
        drop(owner);
        assert!(
            !p.socket().exists(),
            "round {round}: the owner leaves no socket"
        );
    }
}

/// Two daemons for the same machines, started at the same moment: one runs, and the other is
/// refused, whichever comes second.
#[test]
fn two_daemons_for_the_same_machines_started_together_leave_one() {
    let p = Project::new(5);
    for round in 0..5 {
        let mut a = p.spawn_daemon(&["--interval", "1h"]);
        let mut b = p.spawn_daemon(&["--interval", "1h"]);
        let mut codes = Vec::new();
        assert!(
            within(Duration::from_secs(20), || {
                codes = [&mut a, &mut b]
                    .iter_mut()
                    .filter_map(|d| d.child.try_wait().unwrap())
                    .map(|s| s.code())
                    .collect();
                !codes.is_empty()
            }),
            "round {round}: neither was refused"
        );
        assert_eq!(codes, [Some(75)], "round {round}");
    }
}

/// A daemon that found the socket served by another serves it once that one ends, without a
/// restart.
#[test]
fn the_socket_passes_to_the_daemon_left_running() {
    let p = Project::new(5);
    p.machine("busy", BUSY, BUSY_WORK);
    let mut first = p.daemon(&["--interval", "1h", "--machine", "gate"]);
    let second = p.daemon(&["--interval", "1s", "--machine", "busy"]);
    assert!(
        second.head[1].ends_with("this one polls"),
        "{:?}",
        second.head
    );
    first.stop();
    let line = second.lines.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(line, "decree daemon: listening on .decree/daemon.sock");
    let mut client = Client::connect(&p.socket());
    assert_eq!(client.ok("wake", json!({})), json!({}));
}

/// Connecting is the power to write `inbox/`: the socket is never open to others, and the
/// group may connect only when it may write `inbox/`.
#[test]
fn the_socket_is_open_to_those_who_may_write_inbox() {
    use std::os::unix::fs::PermissionsExt;
    let p = Project::new(5);
    let inbox = p.decree().join("inbox");
    for (dir, socket) in [(0o755, 0o600), (0o775, 0o660)] {
        fs::set_permissions(&inbox, fs::Permissions::from_mode(dir)).unwrap();
        let _daemon = p.daemon(&["--interval", "1h"]);
        let mode = fs::metadata(p.socket()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, socket, "inbox/ {dir:o}");
    }
}

/// `daemon --once` listens while it works too, and removes the socket when it ends; one
/// started beside a daemon, for other machines, says the socket is served by another.
#[test]
fn daemon_once_listens_and_steps_aside_for_a_daemon() {
    let p = Project::new(5);
    let out = p.cmd(&["daemon", "--once"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert!(!p.socket().exists());
    p.machine("busy", BUSY, BUSY_WORK);
    let _daemon = p.daemon(&["--interval", "1h", "--machine", "gate"]);
    let out = p
        .cmd(&["daemon", "--once", "--machine", "busy"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains(".decree/daemon.sock is served by another daemon; this one polls"),
        "{out:?}"
    );
    assert!(p.socket().exists(), "the daemon's socket stays");
}

/// `daemon --once` waiting on a timer (a wait with `attention: false` a day away) takes a
/// `reply` sent over its socket at once: the run finishes and `--once` ends within a second.
#[test]
fn daemon_once_on_a_timer_takes_a_socket_reply_at_once() {
    let p = Project::new(5);
    common::write_file(
        &p.decree().join("machines/gate/machine.yml"),
        GATE.replace("QUEUE", "5").replace(
            "        notify: ask\n",
            "        notify: ask\n        timeout: 1d\n        attention: false\n",
        ),
    );
    common::write_file(
        &p.decree().join("inbox/placed.md"),
        "---\nmachine: gate\n---\nPlaced.\n",
    );
    let mut once = p
        .cmd(&["daemon", "--once"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let runs = p.decree().join("runs");
    let mut id = String::new();
    assert!(within(Duration::from_secs(20), || {
        id = fs::read_dir(&runs)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().into_string().unwrap())
            .next()
            .unwrap_or_default();
        !id.is_empty()
    }));
    let wait = wait_id(&p, &id);
    let mut client = Client::connect(&p.socket());
    client.ok("reply", json!({ "to": wait, "event": "approve" }));
    let ended = within(WOKEN, || once.try_wait().unwrap().is_some());
    if !ended {
        let _ = once.kill();
    }
    assert!(ended, "daemon --once kept sleeping until the timer");
    assert!(once.wait().unwrap().success());
    assert_eq!(p.events(&id).last().unwrap()["type"], "run_finished");
    assert!(!p.socket().exists());
}

/// A daemon with a machine filter queues and wakes for any message; one not its own stays
/// in `inbox/` for the process that runs its machine.
#[test]
fn a_filtered_daemon_leaves_a_message_not_its_own_queued() {
    let p = Project::new(5);
    let _daemon = p.daemon(&["--interval", "1h", "--exclude-machine", "gate"]);
    let mut client = Client::connect(&p.socket());
    let id = client.ok("emit", json!({ "machine": "gate" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    // Woken, its pass has run well within this; the message is still queued.
    assert_eq!(client.ok("wake", json!({})), json!({}));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(p.inbox(), [format!("{id}.md")]);
}

/// AC: `credits` gives a machine with `queue: 3` and one message waiting `2`, and one without
/// `queue` `null`; it names only the machines asked for; an unknown machine is `-32602`.
#[test]
fn credits_are_the_queue_less_what_waits_and_null_without_one() {
    let p = Project::new(3);
    p.machine("free", FREE, "#!/usr/bin/env bash\n");
    // gate's message stays waiting: this daemon does not run gate.
    let _daemon = p.daemon(&["--interval", "1h", "--exclude-machine", "gate"]);
    let mut client = Client::connect(&p.socket());
    assert_eq!(
        client.ok("credits", json!({})),
        json!({ "machines": { "free": null, "gate": 3 } })
    );
    client.ok("emit", json!({ "machine": "gate" }));
    assert_eq!(
        client.ok("credits", json!({})),
        json!({ "machines": { "free": null, "gate": 2 } })
    );
    assert_eq!(
        client.ok("credits", json!({ "machines": ["gate"] })),
        json!({ "machines": { "gate": 2 } })
    );
    for method in ["credits", "credits.watch"] {
        let error = client.refused(method, json!({ "machines": ["nope"] }), -32602);
        assert_eq!(error["data"], "unknown machine `nope`");
        client.refused(method, json!({ "machine": "gate" }), -32602);
    }
}

/// AC: a client watching a machine with `queue: 2` whose slot is busy hears its credits
/// reach `0` as two messages are emitted over the socket, then `1` when the busy run
/// finishes and one is claimed, then `0` again when `decree emit` from a shell queues one;
/// each within a second.
#[test]
fn a_watcher_hears_credits_fall_and_rise_within_a_second() {
    let p = Project::new(5);
    p.machine("busy", BUSY, BUSY_WORK);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut sender = Client::connect(&p.socket());
    let first = sender.ok("emit", json!({ "machine": "busy" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        within(Duration::from_secs(20), || p
            .decree()
            .join("runs")
            .join(&first)
            .join("events.jsonl")
            .exists()
            && p.inbox().is_empty()),
        "busy's first run did not start"
    );

    let mut watcher = Client::connect(&p.socket());
    assert_eq!(
        watcher.ok("credits.watch", json!({ "machines": ["busy"] })),
        json!({ "machines": { "busy": 2 } })
    );
    for _ in 0..2 {
        sender.ok("emit", json!({ "machine": "busy" }));
    }
    let took = watcher.credits_reach("busy", json!(0), WOKEN);
    assert!(took < WOKEN, "{took:?}");
    // A sender within its credits is refused once none are left: the count is the rule.
    sender.refused("emit", json!({ "machine": "busy" }), -32001);
    assert!(watcher.credits(Duration::from_millis(300)).is_none());

    // The busy run finishes; the next message is claimed into the freed slot.
    fs::write(p.tmp.path().join("release"), "").unwrap();
    let took = watcher.credits_reach("busy", json!(1), WOKEN);
    assert!(took < WOKEN, "{took:?}");

    // `decree emit` from a shell: the daemon hears its `wake`, and the watcher the drop.
    let out = p
        .cmd(&["emit", "--machine", "busy"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let took = watcher.credits_reach("busy", json!(0), WOKEN);
    assert!(took < WOKEN, "{took:?}");
    // Let the runs end, so the daemon stops at once.
    fs::write(p.tmp.path().join("release"), "").unwrap();
}

/// AC: a watcher hears a machine's `queue` edited from 2 to 5 once the daemon reloads it,
/// a machine added (with `null`, no bound), and one removed (listed in `removed`). The daemon
/// polls hourly, so each edit is followed by a `wake` (another connection's), and the reload
/// of the pass it starts pushes the new credits, within a second.
#[test]
fn a_watcher_hears_a_reloaded_queue_and_machines_added_and_removed() {
    let p = Project::new(2);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut watcher = Client::connect(&p.socket());
    let mut waker = Client::connect(&p.socket());
    assert_eq!(
        watcher.ok("credits.watch", json!({})),
        json!({ "machines": { "gate": 2 } })
    );
    let gate = p.decree().join("machines/gate/machine.yml");
    common::write_file(&gate, GATE.replace("QUEUE", "5"));
    // Edited, not yet reloaded: nothing looks until the daemon is woken.
    assert!(watcher.credits(Duration::from_millis(300)).is_none());
    waker.ok("wake", json!({}));
    let params = watcher.credits(WOKEN).unwrap();
    assert_eq!(params, json!({ "machines": { "gate": 5 } }));

    p.machine("free", FREE, "#!/usr/bin/env bash\n");
    waker.ok("wake", json!({}));
    let params = watcher.credits(WOKEN).unwrap();
    assert_eq!(params, json!({ "machines": { "free": null } }));

    fs::remove_dir_all(p.decree().join("machines/free")).unwrap();
    waker.ok("wake", json!({}));
    let params = watcher.credits(WOKEN).unwrap();
    assert_eq!(params, json!({ "machines": {}, "removed": ["free"] }));
    // Nothing changed since: nothing is sent.
    waker.ok("wake", json!({}));
    assert!(watcher.credits(Duration::from_millis(500)).is_none());
}

/// Two script states, then `done`.
const TWO: &str = "\
name: two
description: Works twice, then is done.
initial: first
states:
  first:
    invoke: work
    transitions: { done: second }
  second:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

/// Runs machine `b` as its child.
const PARENT: &str = "\
name: a
description: Runs b as a child run.
initial: call
states:
  call:
    invoke:
      machine: { name: b }
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

/// One script state.
const CHILD: &str = "\
name: b
description: Works once.
initial: work
states:
  work:
    invoke: work
    transitions: { done: done }
  done: { final: true }
  failed: { final: true }
";

/// Loops on a check `n` times without running a script: 2 events a loop. Each loop reads
/// the run's log (`visits`), so a run is kept short and several run at once.
const SPIN: &str = "\
name: spin
description: Loops on a check.
concurrency: 8
data:
  n: { type: int, default: 100 }
initial: more
states:
  more:
    invoke:
      check: { visits: more, less_than: { data: n } }
    transitions: { 'true': more, 'false': done }
  done: { final: true }
  failed: { final: true }
";

const NOOP: &str = "#!/usr/bin/env bash\n";

/// AC: a client subscribed without `after` receives every event of a run that goes through
/// two states to a final one, in `seq` order, each within a second of its `ts`, ending with
/// `run_finished`; and nothing written before it subscribed.
#[test]
fn a_subscriber_receives_every_event_of_a_run_in_order_as_it_is_written() {
    let p = Project::new(5);
    p.machine("two", TWO, NOOP);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut sender = Client::connect(&p.socket());
    // A run that finished before the subscribe is not sent.
    let before = sender.ok("emit", json!({ "machine": "two" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(within(Duration::from_secs(10), || p
        .last_is(&before, "run_finished")));

    let mut client = Client::connect(&p.socket());
    let result = client.subscribe(json!({}));
    assert!(result.get("truncated").is_none(), "{result}");
    let id = sender.ok("emit", json!({ "machine": "two" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let events = client.events_until(Duration::from_secs(5), |e| finished(e, &id));
    assert!(events.iter().all(|e| e["run"] == id), "{events:#?}");
    let seqs: Vec<u64> = events
        .iter()
        .map(|e| e["event"]["seq"].as_u64().unwrap())
        .collect();
    let on_disk = p.events(&id);
    assert_eq!(seqs, (1..=on_disk.len() as u64).collect::<Vec<_>>());
    for (got, written) in events.iter().zip(&on_disk) {
        // The line as written.
        assert_eq!(&got["event"], written);
        assert_eq!(got["machine"], "two");
        let late = got["read_at"].as_i64().unwrap() - ts_ms(written);
        assert!(late < 1000, "read {late} ms after it was written: {got}");
    }
    let states: Vec<&str> = on_disk
        .iter()
        .filter(|e| e["type"] == "transition")
        .filter_map(|e| e["to"].as_str())
        .collect();
    assert_eq!(states, ["first", "second", "done"]);
    assert_eq!(events.last().unwrap()["event"]["type"], "run_finished");
    // The cursors never go back.
    let cursors: Vec<&str> = events
        .iter()
        .map(|e| e["cursor"].as_str().unwrap())
        .collect();
    assert!(cursors.windows(2).all(|w| w[0] <= w[1]), "{cursors:?}");
}

/// AC: a client that disconnects with the last cursor it saw, while one run finishes, one
/// starts and one waits, gets every event it had not received when it subscribes again
/// with `after`: the `(run, seq)` it received, before and after, are every event on disk.
#[test]
fn a_returning_subscriber_replays_every_event_it_missed() {
    let p = Project::new(5);
    p.machine("busy", BUSY, BUSY_WORK);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut sender = Client::connect(&p.socket());
    // A run that finished long before: without one, no run on disk reaches back to the
    // cursor, and the result says `truncated` (decree cannot tell a fresh project from a
    // pruned one).
    let old = "20260101T000000.000000Z-000000";
    common::write_file(
        &p.decree().join("runs").join(old).join("events.jsonl"),
        format!(
            "{}\n",
            json!({ "v": 1, "seq": 1, "ts": "2026-01-01T00:00:00.000Z", "type": "run_finished",
                    "run_id": old, "machine": "gate", "trigger": "inbox",
                    "trace_id": "1".repeat(32), "state": "done", "duration_ms": 1 })
        ),
    );

    let mut client = Client::connect(&p.socket());
    let first = client.subscribe(json!({}));
    let x = sender.ok("emit", json!({ "machine": "busy" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let seen = client.events_until(Duration::from_secs(5), |e| !e.is_empty());
    let cursor = seen.last().unwrap()["cursor"].as_str().unwrap().to_string();
    assert!(cursor.as_str() >= first["cursor"].as_str().unwrap());
    drop(client);

    // While it is away: `x` finishes, `y` starts, `z` waits.
    fs::write(p.tmp.path().join("release"), "").unwrap();
    assert!(within(Duration::from_secs(10), || p.last_is(&x, "run_finished")));
    let y = sender.ok("emit", json!({ "machine": "busy" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let z = sender.ok("emit", json!({ "machine": "gate" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_id(&p, &z);
    assert!(within(Duration::from_secs(10), || !p.events(&y).is_empty()));
    let everything = p.all_events();
    // Every event written since it first subscribed.
    let on_disk: std::collections::BTreeSet<_> = everything
        .iter()
        .filter(|(run, _)| run != old)
        .cloned()
        .collect();

    let mut back = Client::connect(&p.socket());
    let result = back.subscribe(json!({ "after": cursor }));
    assert_eq!(result["cursor"], cursor, "the replay starts at the cursor");
    assert!(result.get("truncated").is_none(), "{result}");
    let had = keys(&seen);
    let replayed = back.events_until(Duration::from_secs(5), |e| {
        had.union(&keys(e))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            == on_disk
    });
    let missing: Vec<_> = on_disk
        .difference(&had.union(&keys(&replayed)).cloned().collect())
        .cloned()
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
    // Each run's events come in `seq` order.
    for run in [&x, &y, &z] {
        let seqs: Vec<u64> = replayed
            .iter()
            .filter(|e| e["run"] == run.as_str())
            .map(|e| e["event"]["seq"].as_u64().unwrap())
            .collect();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{run}: {seqs:?}");
    }

    // A cursor older than every run on disk replays what is there, and says so.
    let mut early = Client::connect(&p.socket());
    let result = early.subscribe(json!({ "after": "2000-01-01T00:00:00.000000Z" }));
    assert_eq!(result["truncated"], true, "{result}");
    let all = early.events_until(Duration::from_secs(5), |e| keys(e) == everything);
    assert_eq!(keys(&all), everything);

    // A cursor that is not one, or an unknown machine, is refused.
    early.refused("events.subscribe", json!({ "after": "soon" }), -32602);
    early.refused("events.subscribe", json!({ "machines": ["nope"] }), -32602);
    fs::write(p.tmp.path().join("release"), "").unwrap();
}

/// AC: a subscribed client receives a waiting run's `run_finished` within a second of
/// `decree cancel <id>` from a shell: another process's write, which its `wake` makes the
/// daemon look for.
#[test]
fn a_cancel_from_a_shell_reaches_a_subscriber_within_a_second() {
    let p = Project::new(5);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut sender = Client::connect(&p.socket());
    let z = sender.ok("emit", json!({ "machine": "gate" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_id(&p, &z);
    let mut client = Client::connect(&p.socket());
    client.subscribe(json!({}));
    let out = p.cmd(&["cancel", &z]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let events = client.events_until(Duration::from_secs(5), |e| finished(e, &z));
    let finish = events.last().unwrap();
    let late = finish["read_at"].as_i64().unwrap() - ts_ms(&finish["event"]);
    assert!(late < 1000, "read {late} ms after it was written");
    assert_eq!(finish["event"]["cancelled"], true);
}

/// AC: a subscription with `machines: ["a"]` hears `a`'s runs and their child run of
/// machine `b`, named by its root's machine `a`, and none of `b`'s own runs.
#[test]
fn machines_selects_runs_by_their_root_runs_machine() {
    let p = Project::new(5);
    p.machine("a", PARENT, NOOP);
    p.machine("b", CHILD, NOOP);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut sender = Client::connect(&p.socket());
    let mut client = Client::connect(&p.socket());
    client.subscribe(json!({ "machines": ["a"] }));
    let own = sender.ok("emit", json!({ "machine": "b" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(within(Duration::from_secs(10), || p.last_is(&own, "run_finished")));
    let a = sender.ok("emit", json!({ "machine": "a" }))["id"]
        .as_str()
        .unwrap()
        .to_string();
    let events = client.events_until(Duration::from_secs(5), |e| finished(e, &a));
    let children = p.children(&a);
    assert_eq!(children.len(), 1, "{children:?}");
    let child = &children[0];
    assert!(
        events.iter().all(|e| e["run"] != own.as_str()),
        "{events:#?}"
    );
    assert!(events.iter().all(|e| e["machine"] == "a"), "{events:#?}");
    let child_events: Vec<&Value> = events
        .iter()
        .filter(|e| e["run"] == child.as_str())
        .collect();
    assert!(!child_events.is_empty());
    assert!(child_events.iter().all(|e| e["event"]["machine"] == "b"));
    let wanted: std::collections::BTreeSet<_> = p
        .all_events()
        .into_iter()
        .filter(|(run, _)| run == &a || run == child)
        .collect();
    assert_eq!(keys(&events), wanted);
}

/// AC: a client that stops reading never delays a run; once more events are written than
/// its buffer holds, it gets `events.overflow` with a cursor, and nothing after it; a
/// subscribe from that cursor replays the rest.
#[test]
fn a_client_that_stops_reading_overflows_and_replays_the_rest() {
    let p = Project::new(5);
    p.machine("spin", SPIN, NOOP);
    let _daemon = p.daemon(&["--interval", "1h"]);
    let mut sender = Client::connect(&p.socket());

    // Sixteen runs, eight at once, about 3200 events: the time they take with no subscriber, then
    // with one that reads nothing.
    let spin = |sender: &mut Client| {
        let start = Instant::now();
        let ids: Vec<String> = (0..16)
            .map(|_| {
                sender.ok("emit", json!({ "machine": "spin" }))["id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert!(within(Duration::from_secs(120), || ids
            .iter()
            .all(|id| p.last_is(id, "run_finished"))));
        (ids, start.elapsed())
    };
    let (_, unwatched) = spin(&mut sender);
    let mut slow = Client::connect(&p.socket());
    slow.subscribe(json!({}));
    let (ids, watched) = spin(&mut sender);
    assert!(
        watched < unwatched * 3 + Duration::from_secs(2),
        "a client that reads nothing slowed the runs: {watched:?} against {unwatched:?}"
    );
    let total: usize = ids.iter().map(|id| p.events(id).len()).sum();
    assert!(total > 3 * 1024, "{total} events");

    // It reads now: some events, then the overflow, then nothing.
    let mut got = Vec::new();
    let overflow = loop {
        let notification = slow
            .notification(Duration::from_secs(5))
            .expect("an events.overflow");
        match notification["method"].as_str().unwrap() {
            "event" => got.push(notification["params"].clone()),
            "events.overflow" => break notification["params"].clone(),
            other => panic!("{other}"),
        }
    };
    assert!(got.len() < total, "{} of {total}", got.len());
    assert!(slow.notification(Duration::from_millis(300)).is_none());
    if let Some(last) = got.last() {
        assert_eq!(overflow["cursor"], last["cursor"]);
    }

    // Subscribing from the overflow's cursor replays the rest.
    let mut back = Client::connect(&p.socket());
    back.subscribe(json!({ "after": overflow["cursor"] }));
    let wanted: std::collections::BTreeSet<_> = p
        .all_events()
        .into_iter()
        .filter(|(run, _)| ids.contains(run))
        .collect();
    let had = keys(&got);
    let rest = back.events_until(Duration::from_secs(5), |e| {
        let all: std::collections::BTreeSet<_> = had.union(&keys(e)).cloned().collect();
        wanted.is_subset(&all)
    });
    let all: std::collections::BTreeSet<_> = had.union(&keys(&rest)).cloned().collect();
    assert!(wanted.is_subset(&all));
}
