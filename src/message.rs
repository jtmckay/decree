use crate::layout;
use crate::layout::MESSAGE_FILE;
use crate::layout::{INBOX_DIR, RUNS_DIR};
use crate::machine::LoadedMachine;
use chrono::{DateTime, Utc};
use serde_norway::{Mapping, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

// =================================================================
// Message (docs/reference/messages.md)
// =================================================================

/// One message: YAML frontmatter plus a body (docs/reference/messages.md). The frontmatter is a `Mapping`,
/// so unknown keys and key order survive a read and write; the body is kept byte for byte.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Message {
    pub frontmatter: Mapping,
    pub body: String,
    /// File line of each top-level frontmatter key, for error locations.
    key_lines: BTreeMap<String, usize>,
}

/// Why a message file could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum MessageError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },

    /// The frontmatter does not parse. `line` is the line in the file.
    #[error("{}: line {line}: {message}", path.display())]
    Parse {
        path: PathBuf,
        line: usize,
        message: String,
    },
}

impl Message {
    /// A message with no frontmatter and this body.
    pub fn new(body: impl Into<String>) -> Message {
        Message {
            body: body.into(),
            ..Message::default()
        }
    }

    /// Parse a message (docs/reference/messages.md, Parsing and writing): an optional UTF-8 BOM, `\n` or
    /// `\r\n` line ends, fences that are `---` once trailing whitespace is removed, and a
    /// YAML mapping without duplicate keys between them. No opening fence means an empty
    /// map and the whole text is the body. Errors are `(file line, message)`.
    pub fn parse(text: &str) -> Result<Message, (usize, String)> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let is_fence = |l: &str| l.trim_end() == "---";
        let mut lines = text.split_inclusive('\n');
        if !lines.next().is_some_and(is_fence) {
            return Ok(Message::new(text));
        }
        let mut yaml_lines = Vec::new();
        let mut offset = text.split_inclusive('\n').next().map_or(0, str::len);
        let mut closed = false;
        for line in lines {
            offset += line.len();
            if is_fence(line) {
                closed = true;
                break;
            }
            yaml_lines.push(line.trim_end_matches(['\r', '\n']));
        }
        if !closed {
            return Err((
                1,
                "frontmatter has an opening `---` but no closing `---`".into(),
            ));
        }
        // YAML line `n` is file line `n + 1`: the opening fence is line 1.
        let yaml = yaml_lines.join("\n");
        let value: Value = serde_norway::from_str(&yaml).map_err(|e| {
            let msg = yaml_syntax_message(&e.to_string());
            let line = duplicate_key_line(&yaml_lines, &msg)
                .or_else(|| e.location().map(|l| l.line() + 1))
                .unwrap_or(1);
            (line, msg)
        })?;
        let frontmatter = match value {
            Value::Null => Mapping::new(),
            Value::Mapping(map) => map,
            _ => return Err((2, "frontmatter is not a YAML mapping".into())),
        };
        let mut key_lines = BTreeMap::new();
        for (i, line) in yaml_lines.iter().enumerate() {
            if let Some((key, _)) = line.split_once(':') {
                if !key.is_empty() && !key.starts_with([' ', '\t', '#', '-']) {
                    key_lines.entry(key.trim().to_string()).or_insert(i + 2);
                }
            }
        }
        Ok(Message {
            frontmatter,
            body: text[offset..].to_string(),
            key_lines,
        })
    }

    /// Read and parse the message at `path`.
    pub fn read(path: &Path) -> Result<Message, MessageError> {
        let bytes = std::fs::read(path).map_err(|source| MessageError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let parse_err = |line, message| MessageError::Parse {
            path: path.to_path_buf(),
            line,
            message,
        };
        let text = String::from_utf8(bytes)
            .map_err(|_| parse_err(1, "file is not valid UTF-8".to_string()))?;
        Message::parse(&text).map_err(|(line, message)| parse_err(line, message))
    }

    /// `---\n` + the frontmatter + `---\n` + the body bytes, unchanged.
    pub fn to_bytes(&self) -> Vec<u8> {
        let yaml = if self.frontmatter.is_empty() {
            String::new()
        } else {
            // A `Mapping` of YAML values always serializes.
            serde_norway::to_string(&self.frontmatter).unwrap_or_default()
        };
        format!("---\n{yaml}---\n{}", self.body).into_bytes()
    }

    /// Write the message to `path` through `.<name>.tmp` in the same directory and a rename,
    /// so `path` never holds a partial message.
    pub fn write(&self, path: &Path) -> Result<(), MessageError> {
        write_replace(path, &self.to_bytes())
            .map_err(|(path, source)| MessageError::Io { path, source })
    }

    /// Frontmatter `key` as a string, if it is one.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.frontmatter.get(key).and_then(Value::as_str)
    }

    /// The machine the message names: `machine`, as a string.
    pub fn machine(&self) -> Option<&str> {
        self.text("machine")
    }

    /// Frontmatter `params`, or an empty mapping if it is missing or not a mapping.
    pub fn params(&self) -> Mapping {
        match self.frontmatter.get("params") {
            Some(Value::Mapping(params)) => params.clone(),
            _ => Mapping::new(),
        }
    }

    /// Frontmatter `depth`: 0 if it is missing or not a non-negative integer.
    pub fn depth(&self) -> u32 {
        self.frontmatter
            .get("depth")
            .and_then(Value::as_u64)
            .map_or(0, |d| u32::try_from(d).unwrap_or(u32::MAX))
    }

    /// Set frontmatter `key`, keeping its position if it exists, else appending it.
    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.frontmatter.insert(key.into(), value.into());
    }

    /// The file line of top-level key `key`, or 1 if it is not there.
    pub fn line_of(&self, key: &str) -> usize {
        self.key_lines.get(key).copied().unwrap_or(1)
    }
}

/// The deepest a message may sit in a chain of emits and child runs without
/// `DECREE_MAX_DEPTH` (docs/reference/README.md, No configuration file).
pub const DEFAULT_MAX_DEPTH: u32 = 10;

/// The variable that sets `max_depth`, from decree's own environment or `.decree/.env`.
pub const MAX_DEPTH_VAR: &str = "DECREE_MAX_DEPTH";

/// A `DECREE_MAX_DEPTH` that is not a whole number of at least 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadMaxDepth {
    /// Whether it came from `.decree/.env`, not decree's own environment.
    pub in_dotenv: bool,
    pub value: String,
}

impl std::fmt::Display for BadMaxDepth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let place = if self.in_dotenv {
            ".decree/.env"
        } else {
            "the environment"
        };
        write!(
            f,
            "{MAX_DEPTH_VAR} in {place} is `{}`: it must be a whole number of at least 1",
            self.value
        )
    }
}

/// `max_depth`: `DECREE_MAX_DEPTH` from decree's own environment (`shell`), else from
/// `.decree/.env` (`dotenv`, its resolved variables), else `DEFAULT_MAX_DEPTH`. An empty
/// value is unset, as for `DECREE_MACHINES`.
pub fn max_depth(
    shell: impl Fn(&str) -> Option<String>,
    dotenv: &[(String, String)],
) -> Result<u32, BadMaxDepth> {
    let from_dotenv = dotenv
        .iter()
        .rev()
        .find(|(k, _)| k == MAX_DEPTH_VAR)
        .map(|(_, v)| v.clone());
    let (value, in_dotenv) = match shell(MAX_DEPTH_VAR).filter(|v| !v.is_empty()) {
        Some(value) => (value, false),
        None => match from_dotenv.filter(|v| !v.is_empty()) {
            Some(value) => (value, true),
            None => return Ok(DEFAULT_MAX_DEPTH),
        },
    };
    let depth = value
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| value.parse::<u32>().ok())
        .flatten()
        .filter(|&n| n >= 1);
    depth.ok_or(BadMaxDepth { in_dotenv, value })
}

/// The run folders in `runs_dir`, in `id` order. A missing `runs_dir` holds none.
pub fn run_ids(runs_dir: &Path) -> io::Result<Vec<String>> {
    let mut ids: Vec<String> = match std::fs::read_dir(runs_dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            // The entry's type comes from the directory listing, without a `stat`; a
            // symlink is followed, as `Path::is_dir` does.
            .filter(|e| match e.file_type() {
                Ok(t) if t.is_dir() => true,
                Ok(t) if !t.is_symlink() => false,
                _ => e.path().is_dir(),
            })
            .filter_map(|e| e.file_name().into_string().ok())
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    ids.sort();
    Ok(ids)
}

/// Create `runs/<id>/` for a new run, with a new id (`new_id`).
pub fn create_run_dir(decree_dir: &Path) -> Result<(String, PathBuf), MessageError> {
    let runs = decree_dir.join(RUNS_DIR);
    std::fs::create_dir_all(&runs).map_err(io_err(&runs))?;
    let id = new_id(decree_dir, |id| {
        let dir = runs.join(id);
        match std::fs::create_dir(&dir) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(io_err(&dir)(e)),
        }
    })?;
    let dir = runs.join(&id);
    mark_open(decree_dir, &id)?;
    Ok((id, dir))
}

/// Write `.decree/open/<id>` for the run folder just created (docs/reference/messages.md,
/// Open runs).
fn mark_open(decree_dir: &Path, id: &str) -> Result<(), MessageError> {
    crate::open::add(decree_dir, id).map_err(io_err(&crate::open::dir(decree_dir).join(id)))
}

/// A new message id (docs/reference/messages.md, Frontmatter keys): the UTC time to the
/// microsecond, `YYYYMMDDTHHMMSS.ffffffZ`, then `-` and 6 lowercase hex chars, the low 24
/// bits of (sub-second nanoseconds XOR process id). While that id exists in `inbox/` or
/// `runs/`, or `take` declines it, add 1.
fn new_id(
    decree_dir: &Path,
    mut take: impl FnMut(&str) -> Result<bool, MessageError>,
) -> Result<String, MessageError> {
    let now = next_time();
    let stamp = now.format("%Y%m%dT%H%M%S%.6fZ");
    let mut low = (now.timestamp_subsec_nanos() ^ std::process::id()) & 0xff_ffff;
    for _ in 0..=0xff_ffff {
        let id = format!("{stamp}-{low:06x}");
        let queued = decree_dir.join(INBOX_DIR).join(format!("{id}.md")).exists();
        let has_run = decree_dir.join(RUNS_DIR).join(&id).exists();
        if !queued && !has_run && take(&id)? {
            return Ok(id);
        }
        low = (low + 1) & 0xff_ffff;
    }
    let runs = decree_dir.join(RUNS_DIR);
    Err(io_err(&runs)(io::Error::other(format!(
        "every id for {stamp} is taken"
    ))))
}

/// The current UTC time to the microsecond, later than any this process returned before,
/// so ids from one process sort in the order they were made even if the clock steps back
/// (RFC 9562, section 6.2, monotonicity).
fn next_time() -> DateTime<Utc> {
    static LAST: Mutex<i64> = Mutex::new(i64::MIN);
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    *last = Utc::now().timestamp_micros().max(last.saturating_add(1));
    DateTime::from_timestamp_micros(*last).unwrap_or_else(Utc::now)
}

/// Queue `message` in `inbox/` (docs/reference/messages.md, Lifecycle step 1): give it a new `id` as its
/// first key, and write `inbox/<id>.md` through `.<id>.md.tmp` and a rename, so no partial
/// `*.md` is ever visible. The one writer for `decree emit`, `decree reply` and cron.
/// Returns the id.
pub fn queue(decree_dir: &Path, message: &mut Message) -> Result<String, MessageError> {
    let inbox = decree_dir.join(INBOX_DIR);
    std::fs::create_dir_all(&inbox).map_err(io_err(&inbox))?;
    let id = new_id(decree_dir, |_| Ok(true))?;
    write_queued(&inbox, &id, message)?;
    crate::socket::look(decree_dir);
    Ok(id)
}

/// Set `id` as the first key of `message` and write it to `inbox/<id>.md` through
/// `inbox/.<id>.md.tmp`.
fn write_queued(inbox: &Path, id: &str, message: &mut Message) -> Result<(), MessageError> {
    let mut frontmatter = Mapping::new();
    frontmatter.insert("id".into(), id.into());
    for (key, value) in std::mem::take(&mut message.frontmatter) {
        if key.as_str() != Some("id") {
            frontmatter.insert(key, value);
        }
    }
    message.frontmatter = frontmatter;
    write_durable(&inbox.join(format!("{id}.md")), &message.to_bytes())
        .map_err(|(path, source)| MessageError::Io { path, source })
}

/// `write_replace`, durable against a crash or a power loss, as Maildir delivery is: the
/// temp file is `fsync`ed before the rename, and the directory after it, so once this
/// returns the file is on disk under its name (docs/reference/socket.md, Durability).
pub fn write_durable(path: &Path, bytes: &[u8]) -> Result<(), (PathBuf, io::Error)> {
    use std::io::Write;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut file = std::fs::File::create(&tmp).map_err(|e| (tmp.clone(), e))?;
    file.write_all(bytes).map_err(|e| (tmp.clone(), e))?;
    sync(&file, &tmp).map_err(|e| (tmp.clone(), e))?;
    drop(file);
    std::fs::rename(&tmp, path).map_err(|e| (path.to_path_buf(), e))?;
    let dir_file = std::fs::File::open(dir).map_err(|e| (dir.to_path_buf(), e))?;
    sync(&dir_file, dir).map_err(|e| (dir.to_path_buf(), e))
}

/// `fsync` `file`, opened from `path`. Under test, each path synced is recorded on this
/// thread (`synced`), the seam that shows a queued message is made durable.
fn sync(file: &std::fs::File, path: &Path) -> io::Result<()> {
    #[cfg(test)]
    SYNCED.with(|s| s.borrow_mut().push(path.to_path_buf()));
    #[cfg(not(test))]
    let _ = path;
    file.sync_all()
}

#[cfg(test)]
thread_local! {
    static SYNCED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The paths `sync` synced on this thread since the last call.
#[cfg(test)]
pub(crate) fn synced() -> Vec<PathBuf> {
    SYNCED.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

/// The frontmatter key that records the name a file had when it arrived in `inbox/`, set
/// when decree gives it an id (`arrive`).
pub const ARRIVED_AS: &str = "arrived_as";

/// The keys only decree sets: a file placed in `inbox/` loses them when it gets its id.
pub(crate) const DECREE_KEYS: [&str; 4] = ["id", "state", "trigger", ARRIVED_AS];

/// Whether `s` has the form of an id decree makes (`new_id`):
/// `YYYYMMDDTHHMMSS.ffffffZ-xxxxxx`.
pub fn is_message_id(s: &str) -> bool {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    b.len() == 30
        && digits(0..8)
        && b[8] == b'T'
        && digits(9..15)
        && b[15] == b'.'
        && digits(16..22)
        && b[22] == b'Z'
        && b[23] == b'-'
        && b[24..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

/// The time an id decree made (`is_message_id`) was made: when its message reached the
/// queue (docs/reference/messages.md, Frontmatter keys). `None` for any other string.
pub fn id_time(id: &str) -> Option<DateTime<Utc>> {
    if !is_message_id(id) {
        return None;
    }
    chrono::NaiveDateTime::parse_from_str(&id[..22], "%Y%m%dT%H%M%S%.6f")
        .ok()
        .map(|t| t.and_utc())
}

/// Whether `inbox/<file>` is queued: named `<id>.md` by an id decree made that has no run
/// yet, its frontmatter `id` (if it parses) that same id. Only queued files are claimed;
/// `arrive` gives every other one an id. A run folder without `message.md` is a claim in
/// progress, so the file stays queued.
pub fn is_queued(decree_dir: &Path, file: &str) -> bool {
    let Some(stem) = file.strip_suffix(".md").filter(|s| is_message_id(s)) else {
        return false;
    };
    if decree_dir
        .join(RUNS_DIR)
        .join(stem)
        .join(MESSAGE_FILE)
        .exists()
    {
        return false;
    }
    match Message::read(&decree_dir.join(INBOX_DIR).join(file)) {
        Ok(message) => message.text("id") == Some(stem),
        Err(_) => true,
    }
}

/// Give every file in `inbox/` that is not queued (`is_queued`) an id, as Maildir names a
/// message on delivery (docs/reference/messages.md, Lifecycle step 1): a new id from now,
/// in order of modification time, then name. Its `id`, `state`, `trigger` and `arrived_as`
/// are dropped, `id` set first and `arrived_as` set to its name; then it is
/// renamed to `inbox/<id>.md`.
/// A file whose frontmatter does not parse is renamed unchanged. A file with an
/// `idempotency_key` no message has taken in 24 hours records it for its new id, holding
/// `keys/.lock` (`idempotency`), so a later message with that key is a duplicate; one whose
/// key was taken is renamed as any other, and its claim rejects it. Only one process does
/// this at a time, holding `inbox/.lock`; while another holds it, nothing is renamed.
/// Returns (old name, new name) for each file renamed.
pub fn arrive(decree_dir: &Path) -> Result<Vec<(String, String)>, MessageError> {
    let inbox = decree_dir.join(INBOX_DIR);
    let names = md_names(&inbox)?;
    if names.iter().all(|n| is_queued(decree_dir, n)) {
        return Ok(Vec::new());
    }
    let Some(_lock) = RunLock::acquire(&inbox).map_err(io_err(&inbox))? else {
        return Ok(Vec::new());
    };
    // Listed again under the lock: another process may have renamed some meanwhile.
    let mut arrivals = Vec::new();
    for name in md_names(&inbox)? {
        if is_queued(decree_dir, &name) {
            continue;
        }
        let path = inbox.join(&name);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                arrivals.push((meta.modified().map_err(io_err(&path))?, name));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(&path)(e)),
        }
    }
    arrivals.sort();
    let mut renamed = Vec::new();
    let mut keys: Option<crate::idempotency::Keys> = None;
    for (_, name) in arrivals {
        let path = inbox.join(&name);
        let id = new_id(decree_dir, |_| Ok(true))?;
        let target = inbox.join(format!("{id}.md"));
        let mut key = None;
        // Rewritten in place first: a crash before the rename leaves a file that is not
        // queued, so the next pass gives it an id again.
        match Message::read(&path) {
            Ok(mut message) => {
                key = crate::idempotency::key_of(&message).map(String::from);
                let mut frontmatter = Mapping::new();
                frontmatter.insert("id".into(), id.as_str().into());
                frontmatter.insert(ARRIVED_AS.into(), name.as_str().into());
                for (key, value) in std::mem::take(&mut message.frontmatter) {
                    if !key.as_str().is_some_and(|k| DECREE_KEYS.contains(&k)) {
                        frontmatter.insert(key, value);
                    }
                }
                message.frontmatter = frontmatter;
                message.write(&path)?;
            }
            Err(MessageError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                continue
            }
            Err(MessageError::Io { path, source }) => {
                return Err(MessageError::Io { path, source })
            }
            Err(MessageError::Parse { .. }) => {}
        }
        match std::fs::rename(&path, &target) {
            Ok(()) => renamed.push((name, format!("{id}.md"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_err(&path)(e)),
        }
        if let Some(key) = key {
            let held = match keys.take() {
                Some(held) => held,
                None => crate::idempotency::Keys::lock(decree_dir)?,
            };
            let now = Utc::now();
            if held.get(&key, now)?.is_none() {
                held.put(&key, &id, now)?;
            }
            keys = Some(held);
        }
    }
    // A file another process placed here: watchers of the credits hear of it now.
    if !renamed.is_empty() {
        crate::socket::look(decree_dir);
    }
    Ok(renamed)
}

/// The `*.md` files in `inbox`, not starting with `.`, in filename order. A missing `inbox`
/// holds none.
fn md_names(inbox: &Path) -> Result<Vec<String>, MessageError> {
    let entries = match std::fs::read_dir(inbox) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_err(inbox)(e)),
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".md") && !n.starts_with('.'))
        .collect();
    names.sort();
    Ok(names)
}

/// A message claimed from `inbox/` (docs/reference/messages.md, Lifecycle step 2): it was renamed to
/// `runs/<id>/message.md`.
#[derive(Debug)]
pub struct Claim {
    pub id: String,
    pub run_dir: PathBuf,
    /// The inbox filename.
    pub file: String,
    /// The message as claimed, or why its frontmatter does not parse.
    pub message: Result<Message, MessageError>,
    /// Why frontmatter `id` was not used: it cannot name a run folder, or has a run.
    pub id_problem: Option<String>,
    /// The run's lock, held since before the message was its: from its claim on, the run is
    /// `active` to every reader, never one with no events and no lock, which reads as
    /// interrupted.
    pub lock: RunLock,
}

/// Claim `inbox/<file>`: create `runs/<id>/` (frontmatter `id`, else a new id) and rename the
/// file to `runs/<id>/message.md`, holding the run's lock. The rename is the claim: `None`
/// means another process won, or is claiming a message with this `id` right now. A folder a
/// crash left between the two is claimed as if it were new. A frontmatter `id` that cannot
/// name a run folder, or that already has a run, is replaced by a new id, so the message is
/// still claimed and its run can be failed with the reason.
pub fn claim(decree_dir: &Path, file: &str) -> Result<Option<Claim>, MessageError> {
    let path = decree_dir.join(layout::INBOX_DIR).join(file);
    let message = match Message::read(&path) {
        Err(MessageError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(None)
        }
        other => other,
    };
    let runs = decree_dir.join(layout::RUNS_DIR);
    let wanted = message.as_ref().ok().and_then(|m| m.frontmatter.get("id"));
    let mut id_problem = None;
    let (id, run_dir) = match wanted {
        None => create_run_dir(decree_dir)?,
        Some(Value::String(id)) if is_valid_id(id) => {
            std::fs::create_dir_all(&runs).map_err(io_err(&runs))?;
            let dir = runs.join(id);
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    mark_open(decree_dir, id)?;
                    (id.clone(), dir)
                }
                // Another process created the folder and is about to rename the file, or
                // crashed before it did: its lock, below, tells.
                Err(e)
                    if e.kind() == io::ErrorKind::AlreadyExists
                        && !dir.join(MESSAGE_FILE).exists() =>
                {
                    (id.clone(), dir)
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    id_problem = Some(format!("`id` {id} already has a run"));
                    create_run_dir(decree_dir)?
                }
                Err(e) => return Err(io_err(&dir)(e)),
            }
        }
        Some(_) => {
            id_problem = Some(
                "`id` must be a string of ASCII letters, digits, `.`, `_` and `-`, \
                 not starting with `.`"
                    .to_string(),
            );
            create_run_dir(decree_dir)?
        }
    };
    let lock = match RunLock::acquire(&run_dir) {
        Ok(Some(lock)) => lock,
        // Another claim of it holds the lock, or has just undone itself.
        Ok(None) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(&run_dir)(e)),
    };
    let target = run_dir.join(MESSAGE_FILE);
    match std::fs::rename(&path, &target) {
        Ok(()) => crate::socket::look(decree_dir),
        Err(e) => {
            // A folder another process claimed first holds its message, and stays.
            if !target.exists() {
                let _ = crate::open::remove(decree_dir, &id);
                drop(lock);
                let _ = std::fs::remove_dir(&run_dir);
            }
            return match e.kind() {
                io::ErrorKind::NotFound => Ok(None),
                _ => Err(io_err(&path)(e)),
            };
        }
    }
    // The folder a crash left may have no file in `open/` yet.
    mark_open(decree_dir, &id)?;
    // Errors name the file where it now is.
    let message = message.map_err(|e| match e {
        MessageError::Parse { line, message, .. } => MessageError::Parse {
            path: target.clone(),
            line,
            message,
        },
        other => other,
    });
    Ok(Some(Claim {
        id,
        run_dir,
        file: file.to_string(),
        message,
        id_problem,
        lock,
    }))
}

/// An `id` that can name a run folder: ASCII letters, digits, `.`, `_` and `-`, not
/// starting with `.`.
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The run lock in a run folder (docs/reference/messages.md, Run lock).
pub const LOCK_FILE: &str = ".lock";

/// What a run's `.lock` says (docs/reference/messages.md, Run lock): whether a process holds
/// the `flock` on it. The pid in it only names the holder to a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// No lock: no process is stepping the run.
    Free,
    /// A process holds the lock, and wrote this pid in it (0 when it cannot be read): the run
    /// is `active`.
    Live(u32),
    /// Nobody holds the lock: its process is gone, and a crash left the file.
    Stale,
}

/// Read the `.lock` in `run_dir`, trying its `flock`: the kernel frees a dead process's lock,
/// whatever process has its pid now, or in whatever container it ran.
pub fn lock_state(run_dir: &Path) -> io::Result<LockState> {
    let path = run_dir.join(LOCK_FILE);
    loop {
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(LockState::Free),
            Err(e) => return Err(e),
        };
        if !try_flock(&file, libc::LOCK_SH)? {
            return Ok(LockState::Live(lock_pid(&path)));
        }
        // Not held: a crash left it, unless its holder deleted it since it was opened.
        if is_at(&file, &path)? {
            return Ok(LockState::Stale);
        }
    }
}

/// The pid in the lock file at `path`, `<pid> <token>`; 0 when there is none to read.
fn lock_pid(path: &Path) -> u32 {
    let bytes = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let first = text.split_whitespace().next();
    first.and_then(|w| w.parse().ok()).unwrap_or(0)
}

/// Take the `flock` `how` (`LOCK_EX` or `LOCK_SH`) on `file` without waiting: whether it is
/// now held. It is freed when every copy of the descriptor is closed.
pub(crate) fn try_flock(file: &std::fs::File, how: libc::c_int) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: flock on a descriptor the caller owns; it reads no memory.
        if unsafe { libc::flock(file.as_raw_fd(), how | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(false),
            Some(libc::EINTR) => {}
            _ => return Err(err),
        }
    }
}

/// Free the `flock` on `file` now. Closing it is not enough: a process forked by another
/// thread shares the open file until it execs.
pub(crate) fn unflock(file: &std::fs::File) {
    use std::os::fd::AsRawFd;
    // SAFETY: flock on a descriptor the caller owns; it reads no memory.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
}

/// Whether the file at `path` is still `file`, not deleted or replaced since it was opened.
fn is_at(file: &std::fs::File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let open = file.metadata()?;
    match std::fs::metadata(path) {
        Ok(now) => Ok((now.dev(), now.ino()) == (open.dev(), open.ino())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Delete the lock at `path` if nobody holds it: whether the caller may try to take it.
/// It is deleted under its own `flock`, so of two processes that find it stale, neither
/// deletes the lock the other has since put there.
fn clear_stale(path: &Path) -> io::Result<bool> {
    // A reader (`lock_state`) holds the lock shared for an instant: that is not a holder.
    for _ in 0..200 {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e),
        };
        if try_flock(&file, libc::LOCK_EX)? {
            if is_at(&file, path)? {
                std::fs::remove_file(path)?;
            }
            return Ok(true);
        }
        if !try_flock(&file, libc::LOCK_SH)? {
            return Ok(false);
        }
        drop(file);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    Ok(false)
}

/// A held run lock: an exclusive `flock` on `runs/<id>/.lock`, which holds this process's id
/// and a token of its own. Dropping it deletes the file, so a run that finishes, waits, is
/// interrupted by a signal or hits an error releases it; only a killed process leaves the
/// file behind, and nobody holds it then.
#[derive(Debug)]
pub struct RunLock {
    path: PathBuf,
    /// The open file whose `flock` is the lock.
    file: std::fs::File,
}

impl RunLock {
    /// Take the lock of the run in `run_dir` (docs/reference/messages.md, Run lock). The
    /// lock appears whole and held, or not at all: its temp file is locked and written
    /// first, then hard-linked to `.lock`, which fails if `.lock` exists, so no reader ever
    /// sees one that is not held yet and takes it for stale. A stale lock is deleted first;
    /// a live one is never taken over. `Ok(None)` means another process, or another thread
    /// of this one, holds the lock: the run is `active`.
    pub fn acquire(run_dir: &Path) -> io::Result<Option<RunLock>> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = run_dir.join(LOCK_FILE);
        let content = format!(
            "{} {}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        // The time tells apart two processes with one pid, each in its own container.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let tmp = run_dir.join(format!("{LOCK_FILE}.{}.{nanos}", content.replace(' ', ".")));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let result = (|| {
            if !try_flock(&file, libc::LOCK_EX)? {
                return Ok(false);
            }
            file.write_all(content.as_bytes())?;
            // Two tries: the second follows deleting a stale lock. Losing again means another
            // process took the lock in between.
            for _ in 0..2 {
                match std::fs::hard_link(&tmp, &path) {
                    Ok(()) => return Ok(true),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                if !clear_stale(&path)? {
                    return Ok(false);
                }
            }
            Ok(false)
        })();
        let _ = std::fs::remove_file(&tmp);
        Ok(result?.then_some(RunLock { path, file }))
    }
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // Only this lock: a run folder deleted and made again holds another's.
        if is_at(&self.file, &self.path).unwrap_or(false) {
            let _ = std::fs::remove_file(&self.path);
        }
        unflock(&self.file);
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> MessageError + '_ {
    move |source| MessageError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// docs/reference/messages.md, Lifecycle step 3: the message names a machine (`machine`) that exists, its `params` fit that machine's `data`, and its `idempotency_key`, if any, is a key (`idempotency::problem`).
/// `machine_ids` holds every machine, `machines` those that loaded; a machine that fails to
/// load is reported on its own, so its `params` are not checked. Returns the machine name,
/// or every error as `(file line, message)`.
pub fn validate(
    msg: &Message,
    machines: &BTreeMap<String, LoadedMachine>,
    machine_ids: &BTreeSet<String>,
) -> Result<String, Vec<(usize, String)>> {
    let Some(value) = msg.frontmatter.get("machine") else {
        return Err(vec![(1, "no `machine` key".to_string())]);
    };
    let line = msg.line_of("machine");
    let Value::String(name) = value else {
        return Err(vec![(line, "`machine` must be a string".to_string())]);
    };
    if !machine_ids.contains(name) {
        return Err(vec![(line, format!("unknown machine `{name}`"))]);
    }
    let mut errors = machines
        .get(name)
        .map(|m| check_params(msg, m))
        .unwrap_or_default();
    if let Some(problem) = crate::idempotency::frontmatter_problem(msg) {
        errors.push((msg.line_of(crate::idempotency::KEY), problem));
    }
    if errors.is_empty() {
        Ok(name.to_string())
    } else {
        Err(errors)
    }
}

/// `params` must be a map from a name in the machine's `data` to a value of its type.
fn check_params(fm: &Message, m: &LoadedMachine) -> Vec<(usize, String)> {
    let line = fm.line_of("params");
    let params = match fm.frontmatter.get("params") {
        None => return Vec::new(),
        Some(Value::Mapping(params)) => params,
        Some(_) => return vec![(line, "`params` must be a mapping".to_string())],
    };
    let mut errors = Vec::new();
    for (key, value) in params {
        let Some(key) = key.as_str() else {
            errors.push((line, "`params` keys must be strings".to_string()));
            continue;
        };
        match m.data.get(key) {
            None => errors.push((
                line,
                format!(
                    "unknown param `{key}`: machine `{}` has no data `{key}`",
                    m.id
                ),
            )),
            Some(spec) => {
                if let Some(problem) = spec.param_problem(key, value) {
                    errors.push((line, problem));
                }
            }
        }
    }
    errors
}

/// Write `bytes` to `.<name>.tmp` beside `path`, then rename it over `path` (docs/reference/messages.md).
/// The temp file is `fsync`ed before the rename, so a power loss leaves the old file or the
/// new one, never an empty or torn one.
/// The error carries the path that failed.
pub fn write_replace(path: &Path, bytes: &[u8]) -> Result<(), (PathBuf, io::Error)> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    let write = || {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()
    };
    write().map_err(|e| (tmp.clone(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| (path.to_path_buf(), e))
}

/// serde_norway reports a duplicate key at the start of its mapping; find the file line of
/// the second top-level occurrence instead.
fn duplicate_key_line(yaml_lines: &[&str], msg: &str) -> Option<usize> {
    let key = msg
        .strip_prefix("duplicate entry with key \"")?
        .strip_suffix('"')?;
    yaml_lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.strip_prefix(key).is_some_and(|r| r.starts_with(':')))
        .nth(1)
        .map(|(i, _)| i + 2)
}

/// serde_norway messages end with `at line N column M`, a line inside the YAML; the caller
/// reports the file line instead. A `: ` inside a plain value, the most common YAML slip in
/// prose, gets how to write it.
pub(crate) fn yaml_syntax_message(msg: &str) -> String {
    let msg = match msg.find(" at line ") {
        Some(i) => &msg[..i],
        None => msg,
    };
    if msg.starts_with("mapping values are not allowed") {
        format!(
            "{msg}: a value with `: ` in it must be quoted (`description: \"Step one: build\"`) \
             or written as a block (`description: >-`, the text indented on the lines below)"
        )
    } else {
        msg.to_string()
    }
}

// =================================================================
// Tests
// =================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_id_time_is_the_time_an_id_was_made() {
        let t = id_time("20261117T203956.486781Z-2e1c33").unwrap();
        assert_eq!(t.to_rfc3339(), "2026-11-17T20:39:56.486781+00:00");
        assert_eq!(id_time("reply"), None);
        assert_eq!(id_time("20261317T203956.486781Z-2e1c33"), None);
        let made = new_id(Path::new("/nonexistent"), |_| Ok(true)).unwrap();
        let ahead = Utc::now() - id_time(&made).unwrap();
        assert!(ahead >= chrono::TimeDelta::zero() && ahead.num_seconds() < 5);
    }

    // --- Message (docs/reference/messages.md, Parsing and writing) ---

    fn parse_err(text: &str) -> (usize, String) {
        Message::parse(text).unwrap_err()
    }

    #[test]
    fn message_round_trip_keeps_unknown_keys_order_and_crlf_body() {
        let text = "---\r\nzeta: 1\r\nmachine: hello\r\nalpha: [a, b]\r\ncustom:\r\n  nested: x\r\n---\r\n# Title\r\nline two\nmixed\r\n";
        let msg = Message::parse(text).unwrap();
        let keys: Vec<&str> = msg.frontmatter.keys().filter_map(Value::as_str).collect();
        assert_eq!(keys, ["zeta", "machine", "alpha", "custom"]);
        assert_eq!(msg.body, "# Title\r\nline two\nmixed\r\n");

        let written = msg.to_bytes();
        let again = Message::parse(std::str::from_utf8(&written).unwrap()).unwrap();
        assert_eq!(again.frontmatter, msg.frontmatter);
        assert_eq!(again.body.as_bytes(), b"# Title\r\nline two\nmixed\r\n");
        assert!(written.ends_with(b"---\n# Title\r\nline two\nmixed\r\n"));
    }

    #[test]
    fn message_write_goes_through_a_temp_file_and_keeps_the_body() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("m.md");
        let mut msg = Message::parse("---\nmachine: a\nx: 1\n---\r\nbody\r\n").unwrap();
        msg.set("state", "verify");
        msg.set("machine", "b");
        msg.write(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "---\nmachine: b\nx: 1\nstate: verify\n---\nbody\r\n"
        );
        assert!(!dir.path().join(".m.md.tmp").exists());
        assert_eq!(Message::read(&path).unwrap().body, "body\r\n");
    }

    #[test]
    fn message_without_fence_is_all_body() {
        let msg = Message::parse("# Title\nbody\n").unwrap();
        assert!(msg.frontmatter.is_empty());
        assert_eq!(msg.body, "# Title\nbody\n");
        assert_eq!(msg.to_bytes(), b"---\n---\n# Title\nbody\n");
    }

    #[test]
    fn message_bom_crlf_and_trailing_spaces_on_fences_parse() {
        let msg = Message::parse(
            "\u{feff}---  \r\nmachine: hello\r\nparams:\n  x: 1\n--- \t\r\nbody\r\n",
        )
        .unwrap();
        assert_eq!(msg.text("machine"), Some("hello"));
        assert_eq!(msg.line_of("machine"), 2);
        assert_eq!(msg.line_of("params"), 3);
        assert_eq!(msg.body, "body\r\n");
    }

    #[test]
    fn message_empty_frontmatter_is_empty_map() {
        let msg = Message::parse("---\n---\nbody").unwrap();
        assert!(msg.frontmatter.is_empty());
        assert_eq!(msg.body, "body");
    }

    #[test]
    fn message_unclosed_fence_fails_naming_file_and_line() {
        let (line, msg) = parse_err("---\nmachine: hello\nbody\n");
        assert_eq!(line, 1);
        assert!(msg.contains("no closing"), "{msg}");

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("01-open.md");
        std::fs::write(&path, "---\nmachine: hello\n# body, not frontmatter\n").unwrap();
        let err = Message::read(&path).unwrap_err().to_string();
        assert!(
            err.starts_with(&format!("{}: line 1: ", path.display())),
            "{err}"
        );
    }

    #[test]
    fn message_yaml_error_names_the_file_line() {
        let (line, msg) = parse_err("---\nmachine: a\nid: x\nmachine: b\n---\n");
        assert_eq!(line, 4, "{msg}");
        assert!(msg.contains("duplicate"), "{msg}");
        assert!(!msg.contains("at line"), "{msg}");

        let (line, _) = parse_err("---\nmachine: a\nparams: [\n---\n");
        assert!(line >= 3, "{line}");
    }

    fn machines() -> (BTreeMap<String, LoadedMachine>, BTreeSet<String>) {
        let text = "name: x\ndescription: Test.\ninitial: a\ndata:\n  rounds: { type: int, default: 1 }\nstates:\n  a:\n    invoke: a\n    transitions: { done: done }\n  done: { final: true }\n  failed: { final: true }\n";
        let m = crate::machine::load_machine_text("x", text).unwrap();
        let machines = BTreeMap::from([("x".to_string(), m)]);
        let ids = machines.keys().cloned().collect();
        (machines, ids)
    }

    fn validated(text: &str) -> Result<String, Vec<(usize, String)>> {
        let (machines, ids) = machines();
        validate(&Message::parse(text).unwrap(), &machines, &ids)
    }

    #[test]
    fn validate_reads_machine() {
        assert_eq!(validated("---\nmachine: x\n---\n").unwrap(), "x");
    }

    #[test]
    fn validate_rejects_unknown_machine_and_params() {
        let errors = validated("---\nid: a\nmachine: nope\n---\n").unwrap_err();
        assert_eq!(errors, [(3, "unknown machine `nope`".to_string())]);
        let errors =
            validated("---\nmachine: x\nparams:\n  rounds: two\n  other: 1\n---\n").unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors[0].1.contains("`rounds` must be of type `int`"),
            "{errors:?}"
        );
        assert!(errors[1].1.contains("unknown param `other`"), "{errors:?}");
        assert_eq!(
            validated("body\n").unwrap_err(),
            [(1, "no `machine` key".to_string())]
        );
    }

    fn inbox(dir: &TempDir, name: &str, text: &str) -> PathBuf {
        let decree = dir.path().join(".decree");
        std::fs::create_dir_all(decree.join("inbox")).unwrap();
        std::fs::write(decree.join("inbox").join(name), text).unwrap();
        decree
    }

    /// Both threads try to claim the same file at once; returns how many succeeded.
    fn race(text: &str) -> usize {
        let dir = TempDir::new().unwrap();
        let decree = inbox(&dir, "a.md", text);
        let barrier = std::sync::Barrier::new(2);
        let won = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        claim(&decree, "a.md").unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        // The loser leaves no run folder behind.
        let runs = std::fs::read_dir(decree.join("runs")).unwrap().count();
        assert_eq!(runs, won.len());
        // Nor a file in `open/`: the winner's run is open.
        let open: Vec<String> = std::fs::read_dir(decree.join("open"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != crate::layout::GITIGNORE_FILE)
            .collect();
        assert_eq!(open, won.iter().map(|c| c.id.clone()).collect::<Vec<_>>());
        assert!(!decree.join("inbox/a.md").exists());
        won.len()
    }

    #[test]
    fn claim_two_threads_exactly_one_succeeds() {
        for _ in 0..50 {
            assert_eq!(race("---\nmachine: x\n---\nbody\n"), 1);
            assert_eq!(race("---\nid: fixed-1\nmachine: x\n---\nbody\n"), 1);
        }
    }

    #[test]
    fn claim_moves_the_file_into_the_run_folder() {
        let dir = TempDir::new().unwrap();
        let decree = inbox(&dir, "b.md", "---\nid: run-b\n---\nbody\r\n");
        let c = claim(&decree, "b.md").unwrap().unwrap();
        assert_eq!(c.id, "run-b");
        assert_eq!(c.file, "b.md");
        assert_eq!(c.run_dir, decree.join("runs/run-b"));
        assert_eq!(
            std::fs::read_to_string(c.run_dir.join(MESSAGE_FILE)).unwrap(),
            "---\nid: run-b\n---\nbody\r\n"
        );
        assert_eq!(c.message.unwrap().body, "body\r\n");
        assert!(
            decree.join("open/run-b").is_file(),
            "the claimed run is open"
        );
        assert!(claim(&decree, "b.md").unwrap().is_none());
    }

    #[test]
    fn claim_gives_a_new_id_when_the_id_is_taken_or_unusable() {
        let dir = TempDir::new().unwrap();
        let decree = inbox(&dir, "c.md", "---\nid: run-c\n---\n");
        claim(&decree, "c.md").unwrap().unwrap();
        inbox(&dir, "c.md", "---\nid: run-c\n---\n");
        let again = claim(&decree, "c.md").unwrap().unwrap();
        assert_ne!(again.id, "run-c");
        assert_eq!(again.id_problem.unwrap(), "`id` run-c already has a run");
        inbox(&dir, "d.md", "---\nid: ../escape\n---\n");
        let bad = claim(&decree, "d.md").unwrap().unwrap();
        assert!(is_valid_id(&bad.id) && bad.id != "../escape");
        assert!(bad.id_problem.unwrap().starts_with("`id` must be"));
        for id in ["run-c", again.id.as_str(), bad.id.as_str()] {
            assert!(decree.join("open").join(id).is_file(), "{id} is open");
        }
    }

    #[test]
    fn claim_keeps_an_unparsable_message_and_names_its_new_path() {
        let dir = TempDir::new().unwrap();
        let decree = inbox(&dir, "e.md", "---\nmachine: x\n");
        let c = claim(&decree, "e.md").unwrap().unwrap();
        let err = c.message.unwrap_err().to_string();
        assert!(err.contains("message.md: line 1:"), "{err}");
        assert_eq!(
            std::fs::read_to_string(c.run_dir.join(MESSAGE_FILE)).unwrap(),
            "---\nmachine: x\n"
        );
    }

    #[test]
    fn queue_writes_inbox_id_md_with_the_id_first() {
        let dir = TempDir::new().unwrap();
        let decree = dir.path().join(".decree");
        let mut message = Message::parse("---\nmachine: x\nid: old\n---\nbody\r\n").unwrap();
        let id = queue(&decree, &mut message).unwrap();
        assert!(
            id.len() == 30
                && id.as_bytes()[8] == b'T'
                && id.as_bytes()[15] == b'.'
                && id.as_bytes()[22] == b'Z'
        );
        assert!(id[24..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        let names: Vec<_> = std::fs::read_dir(decree.join("inbox"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [format!("{id}.md")]);
        assert_eq!(
            std::fs::read_to_string(decree.join("inbox").join(&names[0])).unwrap(),
            format!("---\nid: {id}\nmachine: x\n---\nbody\r\n")
        );
        // An id that is queued or has a run is never reused.
        let second = queue(&decree, &mut Message::new("b")).unwrap();
        assert_ne!(second, id);
    }

    #[test]
    fn messages_queued_in_the_same_second_sort_in_queue_order() {
        let dir = TempDir::new().unwrap();
        let decree = dir.path().join(".decree");
        let ids: Vec<String> = (0..200)
            .map(|_| queue(&decree, &mut Message::new("b")).unwrap())
            .collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(sorted, ids);
    }

    /// The seam for durability: a queued message's temp file is synced, then, after the
    /// rename, `inbox/` itself, in that order.
    #[test]
    fn queue_fsyncs_the_file_then_the_inbox_directory() {
        let dir = TempDir::new().unwrap();
        let decree = dir.path().join(".decree");
        synced();
        let id = queue(&decree, &mut Message::new("b")).unwrap();
        let inbox = decree.join("inbox");
        assert_eq!(
            synced(),
            [inbox.join(format!(".{id}.md.tmp")), inbox.clone()]
        );
        // A reply goes through the same writer.
        let mut reply = Message::new("");
        reply.set("to", "x");
        let id = queue(&decree, &mut reply).unwrap();
        assert_eq!(synced(), [inbox.join(format!(".{id}.md.tmp")), inbox]);
    }

    #[test]
    fn queue_writes_through_the_temp_name() {
        let dir = TempDir::new().unwrap();
        let inbox = dir.path().join("inbox");
        std::fs::create_dir_all(inbox.join(".x-1.md.tmp")).unwrap();
        let err = write_queued(&inbox, "x-1", &mut Message::new("b")).unwrap_err();
        assert!(err.to_string().contains(".x-1.md.tmp"), "{err}");
        assert!(!inbox.join("x-1.md").exists());
    }

    #[test]
    fn queue_never_shows_a_partial_md_in_inbox() {
        let dir = TempDir::new().unwrap();
        let decree = dir.path().join(".decree");
        std::fs::create_dir_all(decree.join("inbox")).unwrap();
        let body = "x".repeat(1 << 20);
        let done = std::sync::atomic::AtomicBool::new(false);
        let seen = std::thread::scope(|scope| {
            let lister = scope.spawn(|| {
                let mut seen = 0;
                // One more pass after the writer is done, so every file is read at least once.
                let mut last = false;
                while !last {
                    last = done.load(std::sync::atomic::Ordering::Relaxed);
                    for entry in std::fs::read_dir(decree.join("inbox")).unwrap() {
                        let name = entry.unwrap().file_name().into_string().unwrap();
                        if name.starts_with('.') || !name.ends_with(".md") {
                            continue;
                        }
                        let text = std::fs::read_to_string(decree.join("inbox").join(&name));
                        let message = Message::parse(&text.unwrap()).unwrap();
                        assert_eq!(message.body.len(), body.len(), "{name} is partial");
                        seen += 1;
                    }
                }
                seen
            });
            for _ in 0..20 {
                queue(&decree, &mut Message::new(body.as_str())).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            lister.join().unwrap()
        });
        assert!(seen >= 20);
        let left = std::fs::read_dir(decree.join("inbox"))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(left, 0);
    }

    #[test]
    fn is_message_id_accepts_only_ids_decree_makes() {
        assert!(is_message_id("20261001T143005.218734Z-3fa9c1"));
        for bad in [
            "01-hi",
            "20261001T143005Z-3fa9c1",
            "20261001T143005.218734Z-3FA9C1",
            "20261001X143005.218734Z-3fa9c1",
            "20261001T143005.218734Z-3fa9c1x",
        ] {
            assert!(!is_message_id(bad), "{bad}");
        }
    }

    fn set_mtime(path: &Path, secs: u64) {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn arrive_names_files_by_a_new_id_in_mtime_then_name_order() {
        let dir = TempDir::new().unwrap();
        let decree = inbox(&dir, "a.md", "---\nmachine: x\n---\na\n");
        inbox(&dir, "b.md", "---\nmachine: x\n---\nb\n");
        inbox(&dir, "c.md", "---\nmachine: x\n---\nc\n");
        set_mtime(&decree.join("inbox/a.md"), 2000);
        set_mtime(&decree.join("inbox/b.md"), 1000);
        set_mtime(&decree.join("inbox/c.md"), 2000);
        let queued = queue(&decree, &mut Message::new("emitted")).unwrap();
        let renamed = arrive(&decree).unwrap();
        let old: Vec<&str> = renamed.iter().map(|(o, _)| o.as_str()).collect();
        assert_eq!(old, ["b.md", "a.md", "c.md"]);
        let mut names = md_names(&decree.join("inbox")).unwrap();
        let new: Vec<String> = renamed.iter().map(|(_, n)| n.clone()).collect();
        assert_eq!(names.remove(0), format!("{queued}.md"));
        assert_eq!(names, new, "the new names sort in arrival order");
        for name in &names {
            assert!(is_queued(&decree, name), "{name}");
        }
        assert!(arrive(&decree).unwrap().is_empty());
    }

    #[test]
    fn arrive_records_a_new_key_for_the_new_id_and_keeps_a_taken_one() {
        use crate::idempotency::Keys;
        let dir = TempDir::new().unwrap();
        let decree = inbox(
            &dir,
            "a.md",
            "---\nmachine: x\nidempotency_key: k\n---\na\n",
        );
        inbox(
            &dir,
            "b.md",
            "---\nmachine: x\nidempotency_key: k\n---\nb\n",
        );
        inbox(
            &dir,
            "r.md",
            "---\nto: x.w1\nevent: go\nidempotency_key: r\n---\n",
        );
        set_mtime(&decree.join("inbox/a.md"), 1000);
        set_mtime(&decree.join("inbox/b.md"), 2000);
        let renamed = arrive(&decree).unwrap();
        let first = renamed[0].1.strip_suffix(".md").unwrap();
        assert_eq!(renamed[0].0, "a.md");
        let keys = Keys::lock(&decree).unwrap();
        // The first to arrive holds the key; the second is left for its claim to reject.
        assert_eq!(keys.get("k", Utc::now()).unwrap().unwrap().id, first);
        // A reply takes no key.
        assert_eq!(keys.get("r", Utc::now()).unwrap(), None);
    }

    #[test]
    fn arrive_replaces_decree_keys_and_keeps_the_rest() {
        let dir = TempDir::new().unwrap();
        let text = "---\nid: old-run\nmachine: x\nstate: done\ntrigger: cron\narrived_as: x.md\nparams:\n  a: 1\nnote: kept\n---\nbody\r\n";
        let decree = inbox(&dir, "copy.md", text);
        let renamed = arrive(&decree).unwrap();
        let (old, new) = &renamed[0];
        assert_eq!(old, "copy.md");
        let id = new.strip_suffix(".md").unwrap();
        assert_eq!(
            std::fs::read_to_string(decree.join("inbox").join(new)).unwrap(),
            format!("---\nid: {id}\narrived_as: copy.md\nmachine: x\nparams:\n  a: 1\nnote: kept\n---\nbody\r\n")
        );
    }

    #[test]
    fn arrive_gives_an_id_named_file_a_new_id_when_it_is_not_queued() {
        let dir = TempDir::new().unwrap();
        let ran = "20261001T143005.218734Z-3fa9c1";
        // A copy of a run's message, under the run's own name.
        let decree = inbox(
            &dir,
            &format!("{ran}.md"),
            &format!("---\nid: {ran}\n---\n"),
        );
        std::fs::create_dir_all(decree.join("runs").join(ran)).unwrap();
        std::fs::write(decree.join("runs").join(ran).join(MESSAGE_FILE), "x").unwrap();
        // An id name with another `id`, and one with none.
        let other = "20261001T143005.218735Z-3fa9c1";
        inbox(&dir, &format!("{other}.md"), "---\nid: else\n---\n");
        let bare = "20261001T143005.218736Z-3fa9c1";
        inbox(&dir, &format!("{bare}.md"), "---\nmachine: x\n---\n");
        assert_eq!(arrive(&decree).unwrap().len(), 3);
        // A claim in progress (folder, no message.md yet) keeps its file.
        let claiming = "20261001T143005.218737Z-3fa9c1";
        inbox(
            &dir,
            &format!("{claiming}.md"),
            &format!("---\nid: {claiming}\n---\n"),
        );
        std::fs::create_dir_all(decree.join("runs").join(claiming)).unwrap();
        assert!(arrive(&decree).unwrap().is_empty());
    }

    #[test]
    fn arrive_renames_an_unparsable_file_unchanged_and_ignores_dot_files() {
        let dir = TempDir::new().unwrap();
        let decree = inbox(&dir, "bad.md", "---\nmachine: x\n");
        inbox(&dir, ".draft.md", "---\nmachine: x\n---\n");
        let renamed = arrive(&decree).unwrap();
        assert_eq!(renamed.len(), 1);
        assert_eq!(
            std::fs::read_to_string(decree.join("inbox").join(&renamed[0].1)).unwrap(),
            "---\nmachine: x\n"
        );
        assert!(decree.join("inbox/.draft.md").exists());
    }

    #[test]
    fn arrive_renames_nothing_while_another_process_holds_the_inbox() {
        let dir = TempDir::new().unwrap();
        let decree = inbox(&dir, "a.md", "---\nmachine: x\n---\n");
        let held = RunLock::acquire(&decree.join("inbox")).unwrap();
        assert!(held.is_some());
        assert!(arrive(&decree).unwrap().is_empty());
        assert!(decree.join("inbox/a.md").exists());
    }

    #[test]
    fn message_non_mapping_is_an_error() {
        let (_, msg) = parse_err("---\n- a\n- b\n---\n");
        assert!(msg.contains("not a YAML mapping"), "{msg}");
    }

    // --- Frontmatter parsing tests ---

    // --- Run lock (docs/reference/messages.md) ---

    #[test]
    fn lock_holds_the_pid_and_is_deleted_on_drop() {
        let dir = TempDir::new().unwrap();
        assert_eq!(lock_state(dir.path()).unwrap(), LockState::Free);
        let lock = RunLock::acquire(dir.path()).unwrap().expect("lock is free");
        let text = std::fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap();
        let (pid, token) = text.split_once(' ').unwrap();
        assert_eq!(pid, std::process::id().to_string());
        assert!(token.parse::<u64>().is_ok(), "{text}");
        // A second lock of the same run, in this process, is refused: another thread holds it.
        assert!(RunLock::acquire(dir.path()).unwrap().is_none());
        // Nothing but the lock is left in the folder.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(
            lock_state(dir.path()).unwrap(),
            LockState::Live(std::process::id())
        );
        drop(lock);
        assert!(!dir.path().join(LOCK_FILE).exists());
    }

    /// The holder is whoever has the `flock`, whatever pid the file names: one in another
    /// container is held though no process here has its pid.
    #[test]
    fn a_held_lock_is_never_taken_over() {
        for text in ["999999999 0", "1 0", ""] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join(LOCK_FILE);
            std::fs::write(&path, text).unwrap();
            let holder = std::fs::File::open(&path).unwrap();
            assert!(try_flock(&holder, libc::LOCK_EX).unwrap());
            let pid = lock_pid(&path);
            assert_eq!(lock_state(dir.path()).unwrap(), LockState::Live(pid));
            assert!(RunLock::acquire(dir.path()).unwrap().is_none());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            unflock(&holder);
            assert_eq!(lock_state(dir.path()).unwrap(), LockState::Stale);
        }
    }

    /// Readers of a stale lock do not make it look held, and one of many takers gets it.
    #[test]
    fn a_stale_lock_has_one_taker_among_many() {
        let dir = TempDir::new().unwrap();
        for _ in 0..50 {
            std::fs::write(dir.path().join(LOCK_FILE), "1 0").unwrap();
            let start = std::sync::Barrier::new(8);
            let taken: Vec<Option<RunLock>> = std::thread::scope(|s| {
                let takers: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            lock_state(dir.path()).unwrap();
                            RunLock::acquire(dir.path()).unwrap()
                        })
                    })
                    .collect();
                takers.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert_eq!(taken.iter().flatten().count(), 1);
            drop(taken);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    /// A crash leaves the file and frees its `flock`: the lock is stale, though its pid is
    /// this live process's, as when a restarted container reuses it.
    #[test]
    fn stale_lock_is_replaced() {
        let reused = format!("{} 0", std::process::id());
        for stale in [
            reused,
            "999999999 0".to_string(),
            String::new(),
            "0".to_string(),
        ] {
            let dir = TempDir::new().unwrap();
            std::fs::write(dir.path().join(LOCK_FILE), &stale).unwrap();
            assert_eq!(
                lock_state(dir.path()).unwrap(),
                LockState::Stale,
                "{stale:?}"
            );
            let lock = RunLock::acquire(dir.path()).unwrap().expect("stale lock");
            assert_eq!(
                lock_state(dir.path()).unwrap(),
                LockState::Live(std::process::id())
            );
            drop(lock);
            assert!(!dir.path().join(LOCK_FILE).exists());
        }
    }

    #[test]
    fn dropping_a_lock_keeps_another_process_lock() {
        let dir = TempDir::new().unwrap();
        let lock = RunLock::acquire(dir.path()).unwrap().unwrap();
        std::fs::remove_file(dir.path().join(LOCK_FILE)).unwrap();
        std::fs::write(dir.path().join(LOCK_FILE), "1").unwrap();
        drop(lock);
        assert!(dir.path().join(LOCK_FILE).exists());
    }

    // --- max_depth (docs/reference/cli.md, Environment) ---

    fn depth(shell: Option<&str>, dotenv: Option<&str>) -> Result<u32, BadMaxDepth> {
        let dotenv: Vec<(String, String)> = dotenv
            .map(|v| (MAX_DEPTH_VAR.to_string(), v.to_string()))
            .into_iter()
            .collect();
        max_depth(
            |k| shell.filter(|_| k == MAX_DEPTH_VAR).map(String::from),
            &dotenv,
        )
    }

    #[test]
    fn max_depth_is_10_without_the_variable_or_when_it_is_empty() {
        assert_eq!(depth(None, None), Ok(10));
        assert_eq!(depth(Some(""), Some("")), Ok(10));
    }

    #[test]
    fn max_depth_comes_from_the_shell_over_dotenv() {
        assert_eq!(depth(None, Some("20")), Ok(20));
        assert_eq!(depth(Some("2"), Some("20")), Ok(2));
        assert_eq!(depth(Some(""), Some("20")), Ok(20));
        assert_eq!(depth(Some("1"), None), Ok(1));
        // The shell wins even over an invalid `.decree/.env` value.
        assert_eq!(depth(Some("3"), Some("ten")), Ok(3));
    }

    #[test]
    fn max_depth_refuses_what_is_not_a_whole_number_of_at_least_1() {
        for value in ["0", "ten", "-1", "+5", " 5", "1.5", "99999999999"] {
            let err = depth(Some(value), None).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "DECREE_MAX_DEPTH in the environment is `{value}`: it must be a whole number of at least 1"
                )
            );
        }
        let err = depth(None, Some("0")).unwrap_err();
        assert!(err.in_dotenv);
        assert_eq!(
            err.to_string(),
            "DECREE_MAX_DEPTH in .decree/.env is `0`: it must be a whole number of at least 1"
        );
    }
}
