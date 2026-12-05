//! Admission to a machine's queue (docs/reference/machines.md, Concurrency): a machine with
//! `queue: <n>` has at most `n` of its messages waiting in `inbox/`, unclaimed. A new message
//! for a full queue is refused, and adds no file, so its sender keeps it and tries later, as
//! RabbitMQ's `x-max-length` with `overflow: reject-publish` refuses a publish.
//!
//! What counts is each inbox message whose `machine` is the machine and that is not a reply
//! (`to:`): a reply answers a run that exists and is never refused. A run being executed,
//! waiting or `pending` was claimed, and does not count. Admission is atomic across
//! processes: the writer holds an exclusive `flock` on `.decree/cache/queues/<machine>.lock`
//! while it counts and writes, as a run holds its concurrency slot in `cache/slots/`
//! (`crate::slots`). `inbox/` holds only messages: no lock file goes there.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use crate::idempotency::{self, Keys};
use crate::layout::{CACHE_DIR, INBOX_DIR};
use crate::machine::LoadedMachine;
use crate::message::{self, Message, MessageError};

/// What became of a message offered to a machine's queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// Queued in `inbox/` with this id.
    Queued(String),
    /// Not queued: its `idempotency_key` was taken, within the last 24 hours, by the message
    /// with this id (`crate::idempotency`).
    Duplicate(String),
    /// Refused: `machine` has `queue: bound` and `waiting` messages already wait.
    Full {
        machine: String,
        waiting: usize,
        bound: usize,
    },
}

/// Queue `message` in `inbox/` (`message::queue`) unless its `idempotency_key` was taken
/// (`Admission::Duplicate`) or its machine's queue is full. A key is looked up first, so a
/// retry of a message already queued gets its id even when the queue is full; a new key is
/// recorded once the message is on disk, holding `keys/.lock` throughout, so two writers with
/// one key queue once. A reply, a message whose machine has no `queue`, or one naming no
/// loaded machine is queued without a count: `decree check` (M2) and the claim deal with the
/// last.
pub fn admit(
    decree_dir: &Path,
    machines: &BTreeMap<String, LoadedMachine>,
    message: &mut Message,
) -> Result<Admission, MessageError> {
    let now = chrono::Utc::now();
    let keyed = match idempotency::key_of(message) {
        Some(key) => {
            let keys = Keys::lock(decree_dir)?;
            if let Some(first) = keys.get(key, now)? {
                return Ok(Admission::Duplicate(first.id));
            }
            Some((keys, key.to_string()))
        }
        None => None,
    };
    let admitted = admit_unkeyed(decree_dir, machines, message)?;
    if let (Admission::Queued(id), Some((keys, key))) = (&admitted, &keyed) {
        keys.put(key, id, now)?;
    }
    Ok(admitted)
}

/// `admit` once the key, if any, is new.
fn admit_unkeyed(
    decree_dir: &Path,
    machines: &BTreeMap<String, LoadedMachine>,
    message: &mut Message,
) -> Result<Admission, MessageError> {
    let bounded = if message.frontmatter.contains_key("to") {
        None
    } else {
        message
            .machine()
            .and_then(|m| machines.get(m))
            .and_then(|m| Some((m.id.clone(), m.queue_bound()?)))
    };
    let Some((machine, bound)) = bounded else {
        return message::queue(decree_dir, message).map(Admission::Queued);
    };
    let _lock = lock(decree_dir, &machine)?;
    let waiting = waiting(decree_dir)?.get(&machine).copied().unwrap_or(0);
    if waiting >= bound {
        return Ok(Admission::Full {
            machine,
            waiting,
            bound,
        });
    }
    message::queue(decree_dir, message).map(Admission::Queued)
}

/// How many messages wait in `inbox/` for each machine: each `*.md` whose frontmatter parses,
/// names a `machine` and has no `to` (not a reply). A file another process claims while this
/// reads is not counted. Reads each file once.
pub fn waiting(decree_dir: &Path) -> Result<BTreeMap<String, usize>, MessageError> {
    let inbox = decree_dir.join(INBOX_DIR);
    let entries = match std::fs::read_dir(&inbox) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(io_err(&inbox)(e)),
    };
    let mut counts = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(io_err(&inbox))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.ends_with(".md") || name.starts_with('.') {
            continue;
        }
        let message = match Message::read(&entry.path()) {
            Ok(message) => message,
            // Claimed, or not a message decree can read: neither waits for a machine.
            Err(MessageError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                continue
            }
            Err(MessageError::Io { path, source }) => {
                return Err(MessageError::Io { path, source })
            }
            Err(MessageError::Parse { .. }) => continue,
        };
        if message.frontmatter.contains_key("to") {
            continue;
        }
        if let Some(machine) = message.machine() {
            *counts.entry(machine.to_string()).or_insert(0) += 1;
        }
    }
    Ok(counts)
}

/// `.decree/cache/queues/`: the queue locks, one per bounded machine.
const QUEUES_DIR: &str = "queues";

/// The exclusive lock on `.decree/cache/queues/<machine>.lock`, waiting for it: held while
/// one writer counts and writes. Dropping the file frees it, as does the process ending.
fn lock(decree_dir: &Path, machine: &str) -> Result<File, MessageError> {
    let dir = decree_dir.join(CACHE_DIR).join(QUEUES_DIR);
    std::fs::create_dir_all(&dir).map_err(io_err(&dir))?;
    flock(&dir.join(format!("{machine}.lock")))
}

/// Delete each `inbox/.<machine>.queue.lock` an earlier build left, which kept its queue
/// locks in `inbox/`: the daemon does this at start, so `inbox/` holds only messages.
/// Returns how many it deleted. A file gone already is not an error.
pub fn remove_inbox_locks(decree_dir: &Path) -> Result<usize, MessageError> {
    let inbox = decree_dir.join(INBOX_DIR);
    let entries = match std::fs::read_dir(&inbox) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(io_err(&inbox)(e)),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(io_err(&inbox))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with('.') && name.ends_with(".queue.lock")) {
            continue;
        }
        let path = entry.path();
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(&path)(e)),
        }
    }
    Ok(removed)
}

/// An exclusive `flock` on the file at `path`, created if missing, waiting for it. Dropping
/// the file frees it, as does the process ending.
pub(crate) fn flock(path: &Path) -> Result<File, MessageError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(io_err(path))?;
    loop {
        // SAFETY: flock on a descriptor this function owns; it reads no memory.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(file);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(io_err(path)(err));
        }
    }
}

fn io_err(path: &Path) -> impl Fn(io::Error) -> MessageError + '_ {
    move |source| MessageError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::load_machine_text;
    use tempfile::TempDir;

    fn machines(queue: &str) -> BTreeMap<String, LoadedMachine> {
        let text = format!(
            "name: m\ndescription: d\n{queue}initial: a\nstates:\n  \
             a: {{ invoke: x, transitions: {{ done: done }} }}\n  done: {{ final: true }}\n  \
             failed: {{ final: true }}\n"
        );
        let mut map = BTreeMap::new();
        map.insert("m".to_string(), load_machine_text("m", &text).unwrap());
        map
    }

    fn for_m() -> Message {
        let mut message = Message::new("hi\n");
        message.set("machine", "m");
        message
    }

    fn inbox_len(dir: &Path) -> usize {
        std::fs::read_dir(dir.join(INBOX_DIR))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".md"))
            .count()
    }

    #[test]
    fn a_full_queue_refuses_and_writes_nothing() {
        let tmp = TempDir::new().unwrap();
        let machines = machines("queue: 2\n");
        for _ in 0..2 {
            let admitted = admit(tmp.path(), &machines, &mut for_m()).unwrap();
            assert!(matches!(admitted, Admission::Queued(_)), "{admitted:?}");
        }
        assert_eq!(
            admit(tmp.path(), &machines, &mut for_m()).unwrap(),
            Admission::Full {
                machine: "m".into(),
                waiting: 2,
                bound: 2
            }
        );
        assert_eq!(inbox_len(tmp.path()), 2);
        // The lock is in `cache/queues/`; `inbox/` holds only the two messages.
        assert!(tmp.path().join("cache/queues/m.lock").is_file());
        assert_eq!(
            std::fs::read_dir(tmp.path().join(INBOX_DIR))
                .unwrap()
                .count(),
            2
        );
        // A reply is never refused, nor counted.
        let mut reply = for_m();
        reply.set("to", "x");
        assert!(matches!(
            admit(tmp.path(), &machines, &mut reply).unwrap(),
            Admission::Queued(_)
        ));
        assert_eq!(waiting(tmp.path()).unwrap().get("m"), Some(&2));
    }

    #[test]
    fn a_repeated_key_is_the_first_id_even_when_the_queue_is_full() {
        let tmp = TempDir::new().unwrap();
        let machines = machines("queue: 1\n");
        let keyed = || {
            let mut m = for_m();
            m.set(idempotency::KEY, "k");
            m
        };
        let Admission::Queued(first) = admit(tmp.path(), &machines, &mut keyed()).unwrap() else {
            panic!("not queued");
        };
        assert_eq!(
            admit(tmp.path(), &machines, &mut keyed()).unwrap(),
            Admission::Duplicate(first.clone())
        );
        // Another key is refused by the full queue; nothing is recorded for it.
        let mut other = for_m();
        other.set(idempotency::KEY, "other");
        assert!(matches!(
            admit(tmp.path(), &machines, &mut other).unwrap(),
            Admission::Full { .. }
        ));
        let keys = Keys::lock(tmp.path()).unwrap();
        assert_eq!(keys.get("other", chrono::Utc::now()).unwrap(), None);
        assert_eq!(
            keys.get("k", chrono::Utc::now()).unwrap().unwrap().id,
            first
        );
        assert_eq!(inbox_len(tmp.path()), 1);
    }

    #[test]
    fn concurrent_writers_with_one_key_queue_once() {
        let tmp = TempDir::new().unwrap();
        let machines = machines("");
        let results: Vec<Admission> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        let mut m = for_m();
                        m.set(idempotency::KEY, "same");
                        admit(tmp.path(), &machines, &mut m).unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let queued: Vec<_> = results
            .iter()
            .filter_map(|a| match a {
                Admission::Queued(id) => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(queued.len(), 1, "{results:?}");
        for a in &results {
            if let Admission::Duplicate(id) = a {
                assert_eq!(id, &queued[0]);
            }
        }
        assert_eq!(inbox_len(tmp.path()), 1);
    }

    #[test]
    fn inbox_locks_an_earlier_build_left_are_removed_and_messages_kept() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(remove_inbox_locks(tmp.path()).unwrap(), 0);
        let inbox = tmp.path().join(INBOX_DIR);
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::write(inbox.join(".m.queue.lock"), "").unwrap();
        std::fs::write(inbox.join(".other-m.queue.lock"), "").unwrap();
        std::fs::write(inbox.join("a.md"), "---\nmachine: m\n---\n").unwrap();
        std::fs::write(inbox.join(".a.md.tmp"), "").unwrap();
        assert_eq!(remove_inbox_locks(tmp.path()).unwrap(), 2);
        let mut left: Vec<_> = std::fs::read_dir(&inbox)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".a.md.tmp", "a.md"]);
    }

    #[test]
    fn no_queue_is_no_bound_and_other_machines_do_not_count() {
        let tmp = TempDir::new().unwrap();
        let unbounded = machines("");
        for _ in 0..3 {
            admit(tmp.path(), &unbounded, &mut for_m()).unwrap();
        }
        let inbox = tmp.path().join(INBOX_DIR);
        std::fs::write(inbox.join("other.md"), "---\nmachine: n\n---\n").unwrap();
        std::fs::write(inbox.join("broken.md"), "---\nmachine: [\n").unwrap();
        std::fs::write(inbox.join(".hidden.md"), "---\nmachine: m\n---\n").unwrap();
        let counts = waiting(tmp.path()).unwrap();
        assert_eq!(counts.get("m"), Some(&3));
        assert_eq!(counts.get("n"), Some(&1));
        // A file placed straight in `inbox/` counts toward the bound.
        assert!(matches!(
            admit(tmp.path(), &machines("queue: 3\n"), &mut for_m()).unwrap(),
            Admission::Full { waiting: 3, .. }
        ));
    }
}
