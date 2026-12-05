//! The daemon's socket, `.decree/daemon.sock` (docs/reference/socket.md): a Unix domain socket
//! in the project folder, as Docker's and containerd's daemons listen on one, speaking JSON-RPC
//! 2.0 one JSON object per line, as MCP's stdio transport frames it. Its methods, described in
//! `schema/v1/openrpc.json`, are `decree emit`, `decree reply` and `decree retry` through the
//! same functions (`commands::emit::emit`, `commands::reply::reply`, `commands::retry::retry`),
//! and `wake`. A result with an `id` is sent once the message is on disk (`message::queue`).
//!
//! One daemon per project owns the socket: one that finds another answering polls without
//! it. The socket's mode lets connect exactly those who may write `inbox/`.
//!
//! Each connection is served on its own thread, requests in the order received, so a slow
//! client never delays a run. A request that queued something, and every `wake`, wakes the
//! pipeline's wait (`process::Waker`).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::commands::check::{self, Project};
use crate::commands::emit::{self, Emit, Input, Params};
use crate::commands::process::Waker;
use crate::error::DecreeError;
use crate::layout::{DECREE_DIR, INBOX_DIR, SOCKET_FILE};
use crate::message::MessageError;

/// JSON-RPC 2.0's error codes (section 5.1), and decree's one in the implementation range.
pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;
pub(crate) const INTERNAL_ERROR: i64 = -32603;
/// A machine's `queue` is full: the sender keeps the message and tries later.
pub(crate) const QUEUE_FULL: i64 = -32001;

/// The longest line a connection reads: a request longer is refused and the connection
/// closed, so one client cannot make the daemon hold an unbounded line.
const MAX_LINE: u64 = 16 << 20;

/// How often the accepting thread looks whether the daemon is ending.
const ACCEPT_POLL: Duration = Duration::from_millis(200);

/// `.decree/daemon.sock` under `project_root`.
pub(crate) fn path(project_root: &Path) -> PathBuf {
    project_root.join(DECREE_DIR).join(SOCKET_FILE)
}

/// Tell a daemon listening on the project's socket to look now (a `wake` notification),
/// as `decree emit`, `reply`, `retry`, `cancel`, `pause` and `resume` do after they write.
/// Any failure is ignored: the daemon's poll still finds what was written.
pub(crate) fn wake(project_root: &Path) {
    let path = path(project_root);
    if std::fs::symlink_metadata(&path).is_err() {
        return;
    }
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = stream.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"wake\"}\n");
}

/// What became of the daemon's try to listen.
pub(crate) struct Listening {
    /// The server, while it listens; dropping it stops it and removes the socket.
    pub(crate) server: Option<Server>,
    /// What to print after `decree daemon: `: where it listens, or why it does not.
    pub(crate) line: String,
}

/// Listen on `.decree/daemon.sock` for the daemon whose pipeline `waker` wakes, starting
/// from `project`, unless another daemon answers on it, the path is too long for a socket,
/// or binding fails. A stale socket (a connect refused: its daemon crashed) is replaced.
pub(crate) fn listen(project_root: &Path, project: Arc<Project>, waker: Waker) -> Listening {
    let shown = format!("{DECREE_DIR}/{SOCKET_FILE}");
    let path = path(project_root);
    let not = |why: String| Listening {
        server: None,
        line: why,
    };
    let len = path.as_os_str().len();
    if len >= sun_path_len() {
        return not(format!(
            "{shown} is not listened on: its path, {}, is {len} bytes, longer than a socket \
             path may be here ({} with the final NUL); this one polls",
            path.display(),
            sun_path_len()
        ));
    }
    let listener = match bind(&path) {
        Ok(Bound::Listener(listener)) => listener,
        Ok(Bound::Served) => {
            return not(format!(
                "{shown} is served by another daemon; this one polls"
            ))
        }
        Err(e) => return not(format!("cannot listen on {shown}: {e}; this one polls")),
    };
    let inode = match std::fs::metadata(&path) {
        Ok(meta) => (meta.dev(), meta.ino()),
        Err(e) => return not(format!("cannot listen on {shown}: {e}; this one polls")),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(State {
        project_root: project_root.to_path_buf(),
        project: Mutex::new(project),
        waker,
    });
    let thread = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || accept(&listener, &stop, &state))
    };
    Listening {
        server: Some(Server {
            path,
            inode,
            stop,
            thread: Some(thread),
        }),
        line: format!("listening on {shown}"),
    }
}

/// The running server. Dropped, it stops accepting and removes the socket file, if the file
/// is still the one it bound.
pub(crate) struct Server {
    path: PathBuf,
    inode: (u64, u64),
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let ours = std::fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.inode);
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The size of `sockaddr_un.sun_path` here: a socket path must be shorter.
fn sun_path_len() -> usize {
    // SAFETY: `sockaddr_un` is plain data, for which all zeros is a valid value.
    let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_path.len()
}

enum Bound {
    Listener(UnixListener),
    /// Another daemon answers on the path.
    Served,
}

/// Bind `path`, unless a daemon answers on it. The socket is bound under a temp name, given
/// its mode (`restrict`), then hard-linked to `path`, which fails if `path` exists: so the
/// socket is never reachable with a wider mode, and two daemons starting at once never both
/// own it. A stale socket, whose connect is refused, is deleted first.
fn bind(path: &Path) -> io::Result<Bound> {
    let dir = path.parent().unwrap_or(Path::new("."));
    // No longer than `daemon.sock`, so it fits wherever the path does.
    let tmp = dir.join(format!(".s{}", std::process::id()));
    // Two tries: the second follows deleting a stale socket, or losing a race to bind.
    for _ in 0..2 {
        match UnixStream::connect(path) {
            Ok(_) => return Ok(Bound::Served),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                match std::fs::remove_file(path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
            Err(e) => return Err(e),
        }
        let _ = std::fs::remove_file(&tmp);
        let listener = UnixListener::bind(&tmp)?;
        let linked = restrict(&tmp, dir).and_then(|()| std::fs::hard_link(&tmp, path));
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => return Ok(Bound::Listener(listener)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Bound::Served)
}

/// Give the socket at `socket` the access `inbox/` (under `decree_dir`) gives writers: its
/// group, and read and write for the owner and the group exactly when they may write
/// `inbox/`; never others. Connecting is the power to write a message, and no more.
fn restrict(socket: &Path, decree_dir: &Path) -> io::Result<()> {
    let inbox = decree_dir.join(INBOX_DIR);
    let meta = std::fs::metadata(&inbox).or_else(|_| std::fs::metadata(decree_dir))?;
    let mode = socket_mode(meta.mode());
    let mode =
        if mode & 0o060 != 0 && std::os::unix::fs::chown(socket, None, Some(meta.gid())).is_err() {
            // Not in that group: only the owner.
            mode & 0o600
        } else {
            mode
        };
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(mode))
}

/// The socket's mode for an `inbox/` of mode `dir`: read and write (connect) for the owner
/// and the group exactly when it may write `inbox/`.
fn socket_mode(dir: u32) -> u32 {
    let owner = if dir & 0o200 != 0 { 0o600 } else { 0 };
    let group = if dir & 0o020 != 0 { 0o060 } else { 0 };
    owner | group
}

/// What every connection shares.
struct State {
    project_root: PathBuf,
    /// The project as last loaded; reloaded when a machine file changes (`project`).
    project: Mutex<Arc<Project>>,
    waker: Waker,
}

impl State {
    /// The project, loaded again when a machine file was added, removed or changed since,
    /// so a request is checked against the machines on disk, as `decree emit` checks it.
    fn project(&self) -> Result<Arc<Project>, DecreeError> {
        let mut project = self.project.lock().unwrap_or_else(PoisonError::into_inner);
        if check::read_sources(&project.decree_dir)? != project.sources {
            *project = Arc::new(Project::load(&self.project_root)?);
        }
        Ok(Arc::clone(&project))
    }
}

/// Accept connections until `stop`, each served on its own thread.
fn accept(listener: &UnixListener, stop: &AtomicBool, state: &Arc<State>) {
    while !stop.load(Ordering::Relaxed) {
        let mut fd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one `pollfd`, owned here, for a descriptor the listener keeps open.
        let ready = unsafe { libc::poll(&mut fd, 1, ACCEPT_POLL.as_millis() as libc::c_int) };
        if ready <= 0 {
            continue;
        }
        let Ok((stream, _)) = listener.accept() else {
            continue;
        };
        let state = Arc::clone(state);
        std::thread::spawn(move || serve(stream, &state));
    }
}

/// Serve one connection: each line a request, notification or batch, answered in order.
/// Ends when the client closes, or a write fails, or a line is longer than `MAX_LINE`.
fn serve(stream: UnixStream, state: &State) {
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let mut writer = io::BufWriter::new(writer);
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.len() as u64 > MAX_LINE {
            let response = error(
                Value::Null,
                INVALID_REQUEST,
                "Invalid Request",
                json!(format!("a line is longer than {MAX_LINE} bytes")),
            );
            let _ = send(&mut writer, &response);
            return;
        }
        let text = line.strip_suffix(b"\n").unwrap_or(&line);
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        if text.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Some(response) = handle_line(text, state) {
            if send(&mut writer, &response).is_err() {
                return;
            }
        }
    }
}

fn send(writer: &mut impl Write, response: &Value) -> io::Result<()> {
    // A `Value` always serializes, and never with a raw newline.
    let mut bytes = serde_json::to_vec(response).map_err(io::Error::other)?;
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    writer.flush()
}

/// The response to one line: a request's, a batch's (an array, none if all were
/// notifications), or none for a notification.
fn handle_line(text: &[u8], state: &State) -> Option<Value> {
    let value: Value = match serde_json::from_slice(text) {
        Ok(value) => value,
        Err(e) => {
            return Some(error(
                Value::Null,
                PARSE_ERROR,
                "Parse error",
                json!(e.to_string()),
            ))
        }
    };
    match value {
        Value::Array(items) if items.is_empty() => Some(error(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request",
            json!("an empty batch"),
        )),
        Value::Array(items) => {
            let responses: Vec<Value> = items
                .into_iter()
                .filter_map(|item| handle(item, state))
                .collect();
            (!responses.is_empty()).then_some(Value::Array(responses))
        }
        value => handle(value, state),
    }
}

/// The response to one request object, or none for a notification.
fn handle(value: Value, state: &State) -> Option<Value> {
    let invalid = |id: Value, why: &str| {
        Some(error(
            id,
            INVALID_REQUEST,
            "Invalid Request",
            json!(why.to_string()),
        ))
    };
    let Value::Object(mut request) = value else {
        return invalid(Value::Null, "a request is a JSON object");
    };
    let id = request.remove("id");
    if let Some(id) = &id {
        if !matches!(id, Value::String(_) | Value::Number(_) | Value::Null) {
            return invalid(Value::Null, "`id` is a string, a number or null");
        }
    }
    let reply_id = id.clone().unwrap_or(Value::Null);
    if request.get("jsonrpc") != Some(&json!("2.0")) {
        return invalid(reply_id, "`jsonrpc` must be \"2.0\"");
    }
    let Some(Value::String(method)) = request.remove("method") else {
        return invalid(reply_id, "`method` is a string");
    };
    let params = request.remove("params");
    if !matches!(params, None | Some(Value::Object(_) | Value::Array(_))) {
        return invalid(reply_id, "`params` is an object or an array");
    }
    let result = call(&method, params, state);
    // A notification is never answered (JSON-RPC 2.0, section 4.1).
    let id = id?;
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(Refusal {
            code,
            message,
            data,
        }) => error(id, code, message, data),
    })
}

fn error(id: Value, code: i64, message: &str, data: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message, "data": data },
    })
}

/// An error response's `code`, `message` and `data`.
#[derive(Debug)]
struct Refusal {
    code: i64,
    message: &'static str,
    data: Value,
}

impl Refusal {
    fn params(why: impl std::fmt::Display) -> Refusal {
        Refusal {
            code: INVALID_PARAMS,
            message: "Invalid params",
            data: json!(why.to_string()),
        }
    }
}

/// What a command's error means to a sender: a full queue (`-32001`, try later), an I/O
/// failure (`-32603`, nothing queued; try again), or anything else that would refuse the
/// same request again (`-32602`).
impl From<DecreeError> for Refusal {
    fn from(e: DecreeError) -> Refusal {
        match e {
            DecreeError::QueueFull { machine, bound, .. } => Refusal {
                code: QUEUE_FULL,
                message: "Queue full",
                data: json!({ "machine": machine, "queue": bound }),
            },
            DecreeError::Io(_)
            | DecreeError::Message(MessageError::Io { .. })
            | DecreeError::Interpreter(_) => Refusal {
                code: INTERNAL_ERROR,
                message: "Internal error",
                data: json!(e.to_string()),
            },
            e => Refusal::params(e),
        }
    }
}

/// `emit`'s params: a whole message as `decree emit` reads it on stdin, or a machine, its
/// params and a body (docs/reference/socket.md).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmitParams {
    message: Option<String>,
    machine: Option<String>,
    params: Option<serde_json::Map<String, Value>>,
    body: Option<String>,
    traceparent: Option<String>,
    tracestate: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyParams {
    to: String,
    event: String,
    note: Option<String>,
    traceparent: Option<String>,
    tracestate: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryParams {
    id: String,
    state: Option<String>,
}

/// `params` as `T`: by name only, so an array or a missing field is invalid params.
fn params<T: for<'de> Deserialize<'de>>(params: Option<Value>) -> Result<T, Refusal> {
    match params.unwrap_or_else(|| json!({})) {
        Value::Object(map) => serde_json::from_value(Value::Object(map)).map_err(Refusal::params),
        _ => Err(Refusal::params("params are by name: an object")),
    }
}

/// Run `method`. A method that queued or changed something wakes the pipeline.
fn call(method: &str, raw: Option<Value>, state: &State) -> Result<Value, Refusal> {
    match method {
        "emit" => {
            let p: EmitParams = params(raw)?;
            let input =
                match (p.message, &p.machine, p.params.is_some(), p.body) {
                    (Some(message), None, false, None) => Input::Stdin(message),
                    (None, Some(_), _, body) => Input::Body(body.unwrap_or_default()),
                    (Some(_), ..) => {
                        return Err(Refusal::params(
                            "give either `message`, or `machine` with `params` and `body`",
                        ))
                    }
                    (None, None, ..) => return Err(Refusal::params(
                        "no machine: give `machine`, or a `message` whose frontmatter names one",
                    )),
                };
            let values = match p.params {
                Some(map) => match serde_norway::to_value(Value::Object(map)) {
                    Ok(serde_norway::Value::Mapping(values)) => values,
                    // A JSON object is always a mapping.
                    Ok(_) => serde_norway::Mapping::new(),
                    Err(e) => return Err(Refusal::params(e)),
                },
                None => serde_norway::Mapping::new(),
            };
            let project = state.project()?;
            let id = emit::emit(
                &project,
                Emit {
                    input,
                    machine: p.machine.as_deref(),
                    params: Params::Values(values),
                    emitter: None,
                    parent: None,
                    traceparent: p.traceparent,
                    tracestate: p.tracestate,
                },
            )?;
            state.waker.wake();
            Ok(json!({ "id": id }))
        }
        "reply" => {
            let p: ReplyParams = params(raw)?;
            let project = state.project()?;
            let id = crate::commands::reply::reply(
                &state.project_root,
                &project,
                &p.to,
                &p.event,
                p.note.as_deref(),
                Some((p.traceparent.as_deref(), p.tracestate.as_deref())),
            )?;
            state.waker.wake();
            Ok(json!({ "id": id }))
        }
        "retry" => {
            let p: RetryParams = params(raw)?;
            let project = state.project()?;
            crate::commands::retry::retry(
                &state.project_root,
                &project,
                &p.id,
                p.state.as_deref(),
            )?;
            state.waker.wake();
            Ok(json!({}))
        }
        "wake" => {
            state.waker.wake();
            Ok(json!({}))
        }
        _ => Err(Refusal {
            code: METHOD_NOT_FOUND,
            message: "Method not found",
            data: json!(format!(
                "no method `{method}`; the methods are emit, reply, retry and wake"
            )),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_lets_connect_exactly_who_may_write_inbox() {
        assert_eq!(socket_mode(0o755), 0o600);
        assert_eq!(socket_mode(0o775), 0o660);
        assert_eq!(socket_mode(0o777), 0o660);
        assert_eq!(socket_mode(0o700), 0o600);
        assert_eq!(socket_mode(0o570), 0o060);
    }

    #[test]
    fn a_decree_error_maps_to_the_code_a_sender_acts_on() {
        let full = Refusal::from(DecreeError::QueueFull {
            machine: "m".into(),
            waiting: 3,
            bound: 2,
        });
        assert_eq!(full.code, QUEUE_FULL);
        assert_eq!(full.data, json!({ "machine": "m", "queue": 2 }));
        let io = Refusal::from(DecreeError::Io(io::Error::other("disk")));
        assert_eq!(io.code, INTERNAL_ERROR);
        let other = Refusal::from(DecreeError::Other("unknown machine `x`".into()));
        assert_eq!(other.code, INVALID_PARAMS);
        assert_eq!(other.data, json!("unknown machine `x`"));
    }
}
