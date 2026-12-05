//! Idempotency keys (docs/reference/messages.md, Retries): a sender names each request with
//! `idempotency_key`, and a second message with a key decree already took is not queued: its
//! sender is answered with the first message's id, as the IETF `Idempotency-Key` header
//! (draft-ietf-httpapi-idempotency-key-header) and Stripe answer a repeated key with the first
//! result. Keys are kept 24 hours from the first message, as Stripe keeps them.
//!
//! Each key is `.decree/keys/<sha256 of the key, hex>`, holding the first id and the time it
//! was recorded, as JSON. Every reader and writer holds an exclusive `flock` on
//! `keys/.lock` (`Keys::lock`) while it looks a key up and records it, so two writers with one
//! key queue once. The writer deletes the expired files when it records a key; nothing else
//! sweeps them.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde_json::json;
use serde_norway::Value;
use sha2::{Digest, Sha256};

use crate::admission::flock;
use crate::layout::KEYS_DIR;
use crate::message::{write_durable, Message, MessageError};

/// The frontmatter key: the sender's, not one of decree's (`message::DECREE_KEYS`).
pub const KEY: &str = "idempotency_key";

/// The longest key, in characters.
pub const MAX_LEN: usize = 255;

/// How long a key is kept from its first message.
pub const KEPT: TimeDelta = TimeDelta::hours(24);

/// Why `key` is not a key: one to 255 printable ASCII characters (space to `~`).
pub fn problem(key: &str) -> Option<String> {
    if key.is_empty() || key.len() > MAX_LEN {
        return Some(format!(
            "`{KEY}` must be 1 to {MAX_LEN} characters, not {}",
            key.chars().count()
        ));
    }
    if !key.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        return Some(format!("`{KEY}` must be printable ASCII (space to `~`)"));
    }
    None
}

/// Why `message`'s `idempotency_key`, if it has one, is not a key.
pub fn frontmatter_problem(message: &Message) -> Option<String> {
    match message.frontmatter.get(KEY)? {
        Value::String(key) => problem(key),
        _ => Some(format!("`{KEY}` must be a string")),
    }
}

/// The key of `message`, if it has a valid one and is not a reply: a reply takes no key, as
/// one wait already takes one reply.
pub fn key_of(message: &Message) -> Option<&str> {
    if message.frontmatter.contains_key("to") {
        return None;
    }
    message.text(KEY).filter(|key| problem(key).is_none())
}

/// A key's record: the id of the first message queued with it, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: String,
    pub time: DateTime<Utc>,
}

impl Record {
    /// Whether the record has expired at `now`: kept `KEPT` from `time`.
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        now.signed_duration_since(self.time) >= KEPT
    }
}

/// The key store, locked: holding one is the critical section in which a key is looked up
/// and recorded. Dropping it frees the lock.
pub struct Keys {
    dir: PathBuf,
    _lock: File,
}

impl Keys {
    /// Lock `keys/` under `decree_dir`, creating it, waiting for another holder.
    pub fn lock(decree_dir: &Path) -> Result<Keys, MessageError> {
        let dir = decree_dir.join(KEYS_DIR);
        crate::layout::create_ignored_dir(&dir).map_err(io_err(&dir))?;
        let lock = flock(&dir.join(".lock"))?;
        Ok(Keys { dir, _lock: lock })
    }

    /// The file that records `key`.
    pub fn path(&self, key: &str) -> PathBuf {
        self.dir.join(file_name(key))
    }

    /// The record of `key` if one is kept at `now`; an expired one is none.
    pub fn get(&self, key: &str, now: DateTime<Utc>) -> Result<Option<Record>, MessageError> {
        let path = self.path(key);
        match read(&path)? {
            Some(record) if !record.expired(now) => Ok(Some(record)),
            _ => Ok(None),
        }
    }

    /// Record `key` for the message `id`, at `now`, durably; then delete every expired file.
    pub fn put(&self, key: &str, id: &str, now: DateTime<Utc>) -> Result<(), MessageError> {
        let text = json!({ "id": id, "time": now.to_rfc3339_opts(SecondsFormat::Micros, true) });
        let path = self.path(key);
        write_durable(&path, format!("{text}\n").as_bytes())
            .map_err(|(path, source)| MessageError::Io { path, source })?;
        self.sweep(now)
    }

    /// Delete the files of expired keys. A file that is not a record is left alone.
    fn sweep(&self, now: DateTime<Utc>) -> Result<(), MessageError> {
        let entries = std::fs::read_dir(&self.dir).map_err(io_err(&self.dir))?;
        for entry in entries {
            let entry = entry.map_err(io_err(&self.dir))?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(Some(record)) = read(&path) else {
                continue;
            };
            if record.expired(now) {
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_err(&path)(e)),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

/// At the claim of run `id` from `inbox/` (docs/reference/messages.md, Retries): the id of
/// the first message with `message`'s key, when an earlier message took it within 24 hours,
/// so this one is a duplicate and its run is rejected. A key no message holds now is
/// recorded for `id` (a file written into `inbox/` already named by an id never arrived,
/// so nothing recorded it). A message queued before the key's holder, or the holder itself,
/// is no duplicate.
pub fn duplicate_at_claim(
    decree_dir: &Path,
    message: &Message,
    id: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>, MessageError> {
    let Some(key) = key_of(message) else {
        return Ok(None);
    };
    let keys = Keys::lock(decree_dir)?;
    match keys.get(key, now)? {
        // Ids sort in the order messages were queued.
        Some(first) if first.id.as_str() < id => Ok(Some(first.id)),
        Some(_) => Ok(None),
        None => keys.put(key, id, now).map(|()| None),
    }
}

/// The name of `key`'s file: the SHA-256 of the key (`sha2`, RustCrypto), in lowercase hex,
/// so any key is a safe file name.
fn file_name(key: &str) -> String {
    use std::fmt::Write;
    Sha256::digest(key.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            // Writing to a String cannot fail.
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The record in `path`; none when the file is missing.
fn read(path: &Path) -> Result<Option<Record>, MessageError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(path)(e)),
    };
    let bad = |message: String| MessageError::Parse {
        path: path.to_path_buf(),
        line: 1,
        message,
    };
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| bad(format!("not a key record: {e}")))?;
    let id = value["id"]
        .as_str()
        .ok_or_else(|| bad("a key record has no string `id`".into()))?;
    let time = value["time"]
        .as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .ok_or_else(|| bad("a key record has no RFC 3339 `time`".into()))?;
    Ok(Some(Record {
        id: id.to_string(),
        time: time.with_timezone(&Utc),
    }))
}

/// Write `record` for `key` as is, for tests that set the recorded time.
#[cfg(test)]
pub fn write_record(decree_dir: &Path, key: &str, record: &Record) {
    let keys = Keys::lock(decree_dir).unwrap();
    let text = json!({
        "id": record.id,
        "time": record.time.to_rfc3339_opts(SecondsFormat::Micros, true),
    });
    std::fs::write(keys.path(key), format!("{text}\n")).unwrap();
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
    use tempfile::TempDir;

    #[test]
    fn the_keys_folder_ignores_itself_and_the_sweep_keeps_its_gitignore() {
        let tmp = TempDir::new().unwrap();
        let keys = Keys::lock(tmp.path()).unwrap();
        let ignore = tmp
            .path()
            .join(KEYS_DIR)
            .join(crate::layout::GITIGNORE_FILE);
        assert_eq!(
            std::fs::read_to_string(&ignore).unwrap(),
            crate::layout::SELF_IGNORE
        );
        let later = Utc::now() + KEPT + TimeDelta::hours(1);
        keys.put("k1", "a-1", later).unwrap();
        assert!(ignore.is_file());
    }

    #[test]
    fn a_key_file_is_named_by_the_sha256_of_the_key() {
        // FIPS 180-4 examples, as `printf abc | sha256sum` prints them.
        assert_eq!(
            file_name("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            file_name(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn a_key_is_one_to_255_printable_ascii() {
        assert_eq!(problem("k1"), None);
        assert_eq!(problem(" a~b "), None);
        assert_eq!(problem(&"x".repeat(255)), None);
        assert!(problem("").unwrap().contains("1 to 255"));
        assert!(problem(&"x".repeat(256)).unwrap().contains("not 256"));
        assert!(problem("tab\there").unwrap().contains("printable ASCII"));
        assert!(problem("é").unwrap().contains("printable ASCII"));
        let mut m = Message::new("");
        m.set(KEY, 3u64);
        assert_eq!(
            frontmatter_problem(&m).unwrap(),
            "`idempotency_key` must be a string"
        );
    }

    #[test]
    fn a_reply_takes_no_key() {
        let mut m = Message::new("");
        m.set(KEY, "k");
        assert_eq!(key_of(&m), Some("k"));
        m.set("to", "x.w1");
        assert_eq!(key_of(&m), None);
    }

    #[test]
    fn a_key_is_kept_24_hours_and_the_writer_deletes_expired_ones() {
        let tmp = TempDir::new().unwrap();
        let now = Utc::now();
        let keys = Keys::lock(tmp.path()).unwrap();
        assert_eq!(keys.get("k1", now).unwrap(), None);
        keys.put("k1", "first", now).unwrap();
        let name = keys.path("k1");
        assert_eq!(
            name.file_name().unwrap().to_string_lossy().len(),
            64,
            "named by the hex SHA-256 of the key"
        );
        let kept = keys.get("k1", now + TimeDelta::hours(23)).unwrap().unwrap();
        assert_eq!(kept.id, "first");
        assert_eq!(keys.get("k1", now + KEPT).unwrap(), None);
        drop(keys);

        // A record of 25 hours ago is gone once another key is written.
        write_record(
            tmp.path(),
            "old",
            &Record {
                id: "old-id".into(),
                time: now - TimeDelta::hours(25),
            },
        );
        let keys = Keys::lock(tmp.path()).unwrap();
        let old = keys.path("old");
        assert!(old.exists());
        assert_eq!(keys.get("old", now).unwrap(), None);
        keys.put("k2", "second", now).unwrap();
        assert!(!old.exists());
        assert!(keys.path("k1").exists() && keys.path("k2").exists());
    }

    #[test]
    fn the_claim_rejects_only_a_later_message_with_a_kept_key() {
        let tmp = TempDir::new().unwrap();
        let now = Utc::now();
        let mut m = Message::new("");
        m.set("machine", "m");
        m.set(KEY, "k");
        let (early, first, late) = (
            "20261201T000000.000000Z-000001",
            "20261202T000000.000000Z-000001",
            "20261203T000000.000000Z-000001",
        );
        // No record: this claim records one.
        assert_eq!(
            duplicate_at_claim(tmp.path(), &m, first, now).unwrap(),
            None
        );
        assert_eq!(
            duplicate_at_claim(tmp.path(), &m, first, now).unwrap(),
            None
        );
        assert_eq!(
            duplicate_at_claim(tmp.path(), &m, late, now).unwrap(),
            Some(first.to_string())
        );
        // Queued before the holder: it ran first in the sender's eyes, so it runs.
        assert_eq!(
            duplicate_at_claim(tmp.path(), &m, early, now).unwrap(),
            None
        );
        // Expired: the later message runs, and holds the key now.
        assert_eq!(
            duplicate_at_claim(tmp.path(), &m, late, now + KEPT).unwrap(),
            None
        );
        let keys = Keys::lock(tmp.path()).unwrap();
        assert_eq!(keys.get("k", now + KEPT).unwrap().unwrap().id, late);
        drop(keys);
        // A reply takes no key.
        m.set("to", "x.w1");
        assert_eq!(duplicate_at_claim(tmp.path(), &m, "z", now).unwrap(), None);
    }

    #[test]
    fn a_damaged_record_is_an_error_naming_its_file() {
        let tmp = TempDir::new().unwrap();
        let keys = Keys::lock(tmp.path()).unwrap();
        std::fs::write(keys.path("k"), "nope").unwrap();
        let err = keys.get("k", Utc::now()).unwrap_err().to_string();
        assert!(err.contains("not a key record"), "{err}");
        // The sweep leaves it alone.
        keys.put("other", "id", Utc::now()).unwrap();
        assert!(keys.path("k").exists());
    }
}
