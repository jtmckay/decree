//! The daemon's socket, `.decree/daemon.sock` (docs/reference/socket.md): a Unix domain socket
//! in the project folder, as Docker's and containerd's daemons listen on one, speaking JSON-RPC
//! 2.0 one JSON object per line, as MCP's stdio transport frames it. Its methods, described in
//! `schema/v1/openrpc.json`, are `decree emit`, `decree reply` and `decree retry` through the
//! same functions (`commands::emit::emit`, `commands::reply::reply`, `commands::retry::retry`),
//! `wake`, and `credits` and `credits.watch` (credit-based flow control: how many messages
//! each machine's `queue` can still take). A result with an `id` is sent once the message is
//! on disk (`message::queue`).
//!
//! One daemon per project owns the socket: the one holding the exclusive `flock` on
//! `cache/daemon.lock`, taken at start and held until it exits, as `flock(1)` and daemons
//! that lock their pidfile do. One that cannot take it polls without the socket, and tries again
//! at each pass. The socket's mode lets connect exactly those who may write `inbox/`.
//!
//! Each connection is served on its own thread, requests in the order received, so a slow
//! client never delays a run. A request that queued something, and every `wake`, wakes the
//! pipeline's wait (`process::Waker`).
//!
//! `events.subscribe` streams each run event as it is written and replays what a returning
//! client missed (`stream`): each subscription has its own sender thread, which writes the
//! replay and then the live events from the subscription's bounded buffer, so a client that
//! reads slowly holds up only its own connection.
//!
//! One more thread, the credits monitor, keeps each machine's credits (`queue` minus the
//! messages B02's `admission::waiting` counts) and sends each `credits.watch` connection a
//! `credits` notification with the machines whose credits changed. Changes are pushed to it,
//! never polled for: it looks when nudged, by a socket request or `wake`, or through `look` by
//! this process's own queueing (`message::queue`), arrivals (`message::arrive`), claims
//! (`message::claim`), machine reloads and each daemon pass, the `--interval` backstop for
//! other processes' changes. A look counts again only when `inbox/`'s listing or the machine
//! files changed, so it costs one directory read and the machine files.
//! At each nudge the same thread has the event feed look for other processes' writes
//! (`stream::Feed::look_now`) while a connection subscribes: so at once on a `wake`, and at
//! each pass, the daemon's `--interval`, otherwise. Neither ever looks on a timer of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::admission;
use crate::commands::check::{self, Project};
use crate::commands::emit::{self, Emit, Input, Params};
use crate::commands::process::Waker;
use crate::error::DecreeError;
use crate::layout::{CACHE_DIR, DECREE_DIR, INBOX_DIR, SOCKET_FILE};
use crate::message::MessageError;
use crate::stream::{self, Feed, Next, Start, Subscription};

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

/// How soon a `credits` notification is tried again when its connection's writer was busy
/// (the connection was answering a request).
const RESEND: Duration = Duration::from_millis(10);

/// How long a write to a client may block: a client that reads nothing for this long, with
/// its socket buffer full, has its connection closed, so it never stalls the notifications
/// to the others.
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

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

/// What became of the daemon's try to listen. Held for the daemon's life: dropping it stops
/// the server, removes the socket, then frees the owner's lock, in that order.
pub(crate) struct Listening {
    /// The server, while it listens; dropping it stops it and removes the socket.
    pub(crate) server: Option<Server>,
    /// What to print after `decree daemon: `: where it listens, or why it does not.
    pub(crate) line: String,
    /// Another daemon serves the socket now: worth asking again, for once it ends.
    pub(crate) elsewhere: bool,
    /// The owner's lock (`cache/daemon.lock`) when this daemon owns the socket but could
    /// not listen on it (a path too long, a bind that failed): still held, so no other
    /// daemon takes the socket from under it. A listening owner's lock is in its `Server`.
    _owner: Option<File>,
}

/// Listen on `.decree/daemon.sock` for the daemon whose pipeline `waker` wakes, starting
/// from `project`, if this daemon owns it: it takes the exclusive `flock` on
/// `cache/daemon.lock` without waiting, and holds it until it exits. The owner deletes
/// whatever file is at the path (a socket left by a crash: no other daemon holds the lock,
/// so none serves it) and binds. One that cannot take the lock polls without a socket, as
/// does an owner whose path is too long for a socket or whose bind fails.
pub(crate) fn listen(project_root: &Path, project: Arc<Project>, waker: Waker) -> Listening {
    let shown = format!("{DECREE_DIR}/{SOCKET_FILE}");
    let path = path(project_root);
    let not = |line: String, owner: Option<File>| Listening {
        server: None,
        line,
        elsewhere: false,
        _owner: owner,
    };
    let lock = match own(&project_root.join(DECREE_DIR).join(CACHE_DIR)) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return Listening {
                elsewhere: true,
                ..not(
                    format!("{shown} is served by another daemon; this one polls"),
                    None,
                )
            }
        }
        Err(e) => {
            return not(
                format!("cannot listen on {shown}: {e}; this one polls"),
                None,
            )
        }
    };
    let len = path.as_os_str().len();
    if len >= sun_path_len() {
        return not(
            format!(
                "{shown} is not listened on: its path, {}, is {len} bytes, longer than a \
                 socket path may be here ({} with the final NUL); this one polls",
                path.display(),
                sun_path_len()
            ),
            Some(lock),
        );
    }
    let listener = match bind(&path) {
        Ok(listener) => listener,
        Err(e) => {
            return not(
                format!("cannot listen on {shown}: {e}; this one polls"),
                Some(lock),
            )
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(State::new(project_root, project, waker, Arc::clone(&stop)));
    self::lock(&SERVERS).push(Arc::downgrade(&state));
    let thread = {
        let stop = Arc::clone(&stop);
        let state = Arc::clone(&state);
        std::thread::spawn(move || accept(&listener, &stop, &state))
    };
    let monitor = {
        let stop = Arc::clone(&stop);
        let state = Arc::clone(&state);
        std::thread::spawn(move || monitor(&stop, &state))
    };
    Listening {
        server: Some(Server {
            path,
            stop,
            state,
            threads: vec![thread, monitor],
            _lock: lock,
        }),
        line: format!("listening on {shown}"),
        elsewhere: false,
        _owner: None,
    }
}

/// The lock file that decides the socket's owner, in `cache/` beside decree's other
/// cross-process locks (the concurrency slots), which every project's `.gitignore` ignores.
/// `inbox/` holds messages only.
const OWNER_LOCK: &str = "daemon.lock";

/// Take the exclusive `flock` on `cache/daemon.lock` without waiting: `Some` (the open
/// file, which holds it until dropped or the process ends) when this daemon now owns the
/// socket, `None` when another holds it.
fn own(cache: &Path) -> io::Result<Option<File>> {
    let path = cache.join(OWNER_LOCK);
    // A project need not have a `cache/` yet.
    std::fs::create_dir_all(cache)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", cache.display())))?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    loop {
        // SAFETY: flock on a descriptor this function owns; it reads no memory.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(file));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(None),
            Some(libc::EINTR) => continue,
            _ => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("{}: {err}", path.display()),
                ))
            }
        }
    }
}

/// The running server. Dropped, it stops accepting and removes the socket file while it
/// still holds the owner's lock, so the file it removes is its own; then the lock is freed.
pub(crate) struct Server {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    state: Arc<State>,
    threads: Vec<JoinHandle<()>>,
    /// Dropped after `drop` below has removed the socket: fields drop after the body.
    _lock: File,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.state.feed.close();
        let me = Arc::as_ptr(&self.state);
        lock(&SERVERS).retain(|w| w.strong_count() > 0 && !std::ptr::eq(w.as_ptr(), me));
        self.state.nudge();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The size of `sockaddr_un.sun_path` here: a socket path must be shorter.
fn sun_path_len() -> usize {
    // SAFETY: `sockaddr_un` is plain data, for which all zeros is a valid value.
    let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_path.len()
}

/// Bind `path`, which the caller owns (it holds the owner's lock): whatever file is there
/// is deleted first, since no other daemon can be serving it. The socket is bound under a
/// temp name, given its mode (`restrict`), then hard-linked to `path`, so it is never
/// reachable with a wider mode.
fn bind(path: &Path) -> io::Result<UnixListener> {
    let dir = path.parent().unwrap_or(Path::new("."));
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    // No longer than `daemon.sock`, so it fits wherever the path does.
    let tmp = dir.join(format!(".s{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let listener = UnixListener::bind(&tmp)?;
    let linked = restrict(&tmp, dir).and_then(|()| std::fs::hard_link(&tmp, path));
    let _ = std::fs::remove_file(&tmp);
    linked.map(|()| listener)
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

/// Each machine's credits: how many more of its messages its `queue` takes now, `None` for
/// a machine without `queue` (no bound).
type Credits = BTreeMap<String, Option<usize>>;

/// A connection's writer, shared by its thread's responses and the credits notifications.
/// Its thread holds it while it handles a line and sends the response, so a notification
/// never comes between a `credits.watch` and its result.
type Writer = Arc<Mutex<io::BufWriter<UnixStream>>>;

/// The credits as last counted, and what they were counted from.
#[derive(Default)]
struct Ledger {
    /// `inbox/`'s messages, by name, when counted.
    listing: Vec<String>,
    /// The project counted against.
    project: Option<Arc<Project>>,
    credits: Credits,
}

/// A connection that called `credits.watch`.
struct Watcher {
    connection: u64,
    /// The machines it watches; `None` for all of them.
    machines: Option<BTreeSet<String>>,
    /// What it was last told of each machine it watches that exists.
    sent: Credits,
    writer: Writer,
}

/// What every connection shares.
struct State {
    project_root: PathBuf,
    /// The project as last loaded; reloaded when a machine file changes (`project`).
    project: Mutex<Arc<Project>>,
    waker: Waker,
    ledger: Mutex<Ledger>,
    watchers: Mutex<Vec<Watcher>>,
    /// The project's `.decree/`, which `look` matches.
    decree_dir: PathBuf,
    /// How many times the credits monitor counted the credits (read `inbox/`).
    looks: AtomicU64,
    /// Set, with the condvar notified, to have the credits monitor look now.
    nudged: Mutex<bool>,
    nudge: Condvar,
    /// The next connection's number.
    connections: AtomicU64,
    /// The run events, for `events.subscribe`.
    feed: Arc<Feed>,
    /// Set when the daemon stops: subscription senders end.
    stop: Arc<AtomicBool>,
}

/// A lock, taken even if a thread panicked while it held it: every value behind one here
/// is whole between statements.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    fn new(
        project_root: &Path,
        project: Arc<Project>,
        waker: Waker,
        stop: Arc<AtomicBool>,
    ) -> State {
        let feed = Feed::new(&project.decree_dir);
        State {
            decree_dir: project.decree_dir.clone(),
            looks: AtomicU64::new(0),
            feed,
            stop,
            project_root: project_root.to_path_buf(),
            project: Mutex::new(project),
            waker,
            ledger: Mutex::new(Ledger::default()),
            watchers: Mutex::new(Vec::new()),
            nudged: Mutex::new(false),
            nudge: Condvar::new(),
            connections: AtomicU64::new(0),
        }
    }

    /// Have the credits monitor look now.
    fn nudge(&self) {
        *lock(&self.nudged) = true;
        self.nudge.notify_all();
    }

    /// Every machine's credits now: counted again when `inbox/`'s listing or the project
    /// changed since the last count, else the last count.
    fn credits(&self) -> Result<(Arc<Project>, Credits), DecreeError> {
        let project = self.project()?;
        let listing = check::md_files(&project.decree_dir.join(INBOX_DIR))?;
        let mut ledger = lock(&self.ledger);
        let same = ledger.listing == listing
            && ledger
                .project
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(p, &project));
        if !same {
            let waiting = admission::waiting(&project.decree_dir)?;
            ledger.credits = credits(&project, &waiting);
            ledger.listing = listing;
            ledger.project = Some(Arc::clone(&project));
        }
        Ok((project, ledger.credits.clone()))
    }

    /// Send each watcher the machines whose credits differ from what it was last told, and
    /// those removed. A watcher whose writer is busy (its connection is answering a request)
    /// is skipped; one whose write fails is dropped and its connection shut. Returns whether
    /// any was skipped, to be sent again soon (`RESEND`).
    fn publish(&self, credits: &Credits) -> bool {
        let mut skipped = false;
        let mut watchers = lock(&self.watchers);
        watchers.retain_mut(|watcher| {
            let (changed, removed) = watcher.changes(credits);
            if changed.is_empty() && removed.is_empty() {
                return true;
            }
            let mut writer = match watcher.writer.try_lock() {
                Ok(writer) => writer,
                Err(TryLockError::WouldBlock) => {
                    skipped = true;
                    return true;
                }
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
            };
            let mut params = json!({ "machines": changed });
            if !removed.is_empty() {
                params["removed"] = json!(removed);
            }
            let notification = json!({ "jsonrpc": "2.0", "method": "credits", "params": params });
            if send(&mut *writer, &notification).is_err() {
                let _ = writer.get_ref().shutdown(std::net::Shutdown::Both);
                return false;
            }
            for (machine, value) in changed {
                watcher.sent.insert(machine, value);
            }
            for machine in removed {
                watcher.sent.remove(&machine);
            }
            true
        });
        skipped
    }

    /// Whether `decree_dir` is this server's project's `.decree/`.
    fn holds(&self, decree_dir: &Path) -> bool {
        if decree_dir == self.decree_dir {
            return true;
        }
        let id = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
        id(decree_dir).is_some_and(|a| Some(a) == id(&self.decree_dir))
    }

    /// Have connection `connection` watch `machines` (all when `None`), told so far
    /// `credits`; a second watch on one connection replaces the first.
    fn watch(
        &self,
        connection: u64,
        machines: Option<BTreeSet<String>>,
        credits: Credits,
        writer: &Writer,
    ) {
        let mut watchers = lock(&self.watchers);
        watchers.retain(|w| w.connection != connection);
        watchers.push(Watcher {
            connection,
            machines,
            sent: credits,
            writer: Arc::clone(writer),
        });
    }

    /// Connection `connection` ended: it watches no more.
    fn unwatch(&self, connection: u64) {
        lock(&self.watchers).retain(|w| w.connection != connection);
    }
    /// The project, loaded again when a machine file was added, removed or changed since,
    /// so a request is checked against the machines on disk, as `decree emit` checks it.
    fn project(&self) -> Result<Arc<Project>, DecreeError> {
        let mut project = lock(&self.project);
        if check::read_sources(&project.decree_dir)? != project.sources {
            *project = Arc::new(Project::load(&self.project_root)?);
        }
        Ok(Arc::clone(&project))
    }
}

impl Watcher {
    /// What changed since the watcher was last told: each machine it watches whose credits
    /// differ or that is new, and each it was told of that is gone.
    fn changes(&self, credits: &Credits) -> (Credits, Vec<String>) {
        let watched = |m: &String| self.machines.as_ref().is_none_or(|w| w.contains(m));
        let changed = credits
            .iter()
            .filter(|(m, value)| watched(m) && self.sent.get(*m) != Some(value))
            .map(|(m, value)| (m.clone(), *value))
            .collect();
        let removed = self
            .sent
            .keys()
            .filter(|m| !credits.contains_key(*m))
            .cloned()
            .collect();
        (changed, removed)
    }
}

/// Each loaded machine's credits: its `queue` bound less the messages `waiting` for it, or
/// `None` without a bound. A queue over its bound (a file placed straight in `inbox/`, a
/// bound lowered) has none.
fn credits(project: &Project, waiting: &BTreeMap<String, usize>) -> Credits {
    project
        .machines
        .iter()
        .map(|(id, machine)| {
            let left = machine
                .queue_bound()
                .map(|bound| bound.saturating_sub(waiting.get(id).copied().unwrap_or(0)));
            (id.clone(), left)
        })
        .collect()
}

/// The credits monitor: until `stop`, when nudged, count the credits if anything changed and
/// tell the watchers; a notification skipped for a busy writer is sent again after `RESEND`.
/// It never counts on a timer: with watchers and nothing pushed, it does not read `inbox/`.
/// A count that fails (an unreadable `inbox/`, a machine file that no longer loads) is tried
/// again at the next nudge. At each nudge the event feed looks too, and only then: this
/// process's own events reach it as they are appended (`stream::appended`).
fn monitor(stop: &AtomicBool, state: &State) {
    // The credits last counted, while a watcher still has to be sent them.
    let mut unsent: Option<Credits> = None;
    while !stop.load(Ordering::Relaxed) {
        let nudged = {
            let nudged = lock(&state.nudged);
            let mut nudged = if unsent.is_some() {
                state
                    .nudge
                    .wait_timeout_while(nudged, RESEND, |nudged| !*nudged)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            } else {
                state
                    .nudge
                    .wait_while(nudged, |nudged| !*nudged)
                    .unwrap_or_else(PoisonError::into_inner)
            };
            std::mem::take(&mut *nudged)
        };
        if nudged {
            // A look that fails (an unreadable log) is tried again at the next.
            let _ = state.feed.look_now();
        }
        if lock(&state.watchers).is_empty() {
            unsent = None;
            continue;
        }
        if nudged {
            state.looks.fetch_add(1, Ordering::Relaxed);
            if let Ok((_, credits)) = state.credits() {
                unsent = Some(credits);
            }
        }
        if let Some(credits) = unsent.take() {
            if state.publish(&credits) {
                unsent = Some(credits);
            }
        }
    }
}

/// The servers listening in this process, for `look`.
static SERVERS: Mutex<Vec<Weak<State>>> = Mutex::new(Vec::new());

/// Something in the project whose `.decree/` is `decree_dir` that changes the credits
/// happened in this process (a message queued, arrived or claimed, the machines reloaded),
/// or a daemon pass looks for other processes' changes: the credits monitor of each server
/// on that project looks now. Costs a lock when nothing listens.
pub(crate) fn look(decree_dir: &Path) {
    let servers: Vec<Arc<State>> = {
        let mut servers = lock(&SERVERS);
        if servers.is_empty() {
            return;
        }
        servers.retain(|server| server.strong_count() > 0);
        servers.iter().filter_map(Weak::upgrade).collect()
    };
    for server in servers {
        if server.holds(decree_dir) {
            server.nudge();
        }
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
    if stream.set_write_timeout(Some(WRITE_TIMEOUT)).is_err() {
        return;
    }
    let connection = Connection {
        id: state.connections.fetch_add(1, Ordering::Relaxed),
        writer: Arc::new(Mutex::new(io::BufWriter::new(writer))),
        subscription: Mutex::new(None),
    };
    serve_lines(stream, state, &connection);
    state.unwatch(connection.id);
    let subscription = lock(&connection.subscription).take();
    if let Some(subscription) = subscription {
        state.feed.unsubscribe(&subscription);
    }
}

/// One connection's number, its writer, and its event subscription.
struct Connection {
    id: u64,
    writer: Writer,
    subscription: Mutex<Option<Arc<Subscription>>>,
}

fn serve_lines(stream: UnixStream, state: &State, connection: &Connection) {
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
            let _ = send(&mut *lock(&connection.writer), &response);
            return;
        }
        let text = line.strip_suffix(b"\n").unwrap_or(&line);
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        if text.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let mut writer = lock(&connection.writer);
        if let Some(response) = handle_line(text, state, connection) {
            if send(&mut *writer, &response).is_err() {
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
fn handle_line(text: &[u8], state: &State, connection: &Connection) -> Option<Value> {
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
                .filter_map(|item| handle(item, state, connection))
                .collect();
            (!responses.is_empty()).then_some(Value::Array(responses))
        }
        value => handle(value, state, connection),
    }
}

/// The response to one request object, or none for a notification.
fn handle(value: Value, state: &State, connection: &Connection) -> Option<Value> {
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
    let result = call(&method, params, state, connection);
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
    idempotency_key: Option<String>,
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

/// `credits`' and `credits.watch`'s params: the machines, all when absent.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreditsParams {
    machines: Option<Vec<String>>,
}

/// `events.subscribe`'s params.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscribeParams {
    after: Option<String>,
    machines: Option<Vec<String>>,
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

/// The machines `credits` and `credits.watch` name (all when `None`), and their credits
/// now; an unknown machine is invalid params.
fn selected(
    state: &State,
    machines: Option<Vec<String>>,
) -> Result<(Option<BTreeSet<String>>, Credits), Refusal> {
    let (_, credits) = state.credits()?;
    let Some(machines) = machines else {
        return Ok((None, credits));
    };
    let machines: BTreeSet<String> = machines.into_iter().collect();
    if let Some(unknown) = machines.iter().find(|m| !credits.contains_key(*m)) {
        return Err(Refusal::params(format!("unknown machine `{unknown}`")));
    }
    let credits = credits
        .into_iter()
        .filter(|(m, _)| machines.contains(m))
        .collect();
    Ok((Some(machines), credits))
}

/// Run `method`. A method that queued or changed something wakes the pipeline, and has the
/// credits monitor look.
fn call(
    method: &str,
    raw: Option<Value>,
    state: &State,
    connection: &Connection,
) -> Result<Value, Refusal> {
    let result = dispatch(method, raw, state, connection);
    if matches!(method, "emit" | "reply" | "retry" | "wake") {
        state.nudge();
    }
    result
}

fn dispatch(
    method: &str,
    raw: Option<Value>,
    state: &State,
    connection: &Connection,
) -> Result<Value, Refusal> {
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
            let emitted = emit::emit(
                &project,
                Emit {
                    input,
                    machine: p.machine.as_deref(),
                    params: Params::Values(values),
                    idempotency_key: p.idempotency_key.as_deref(),
                    emitter: None,
                    parent: None,
                    traceparent: p.traceparent,
                    tracestate: p.tracestate,
                },
            )?;
            // A retry queued nothing: the sender acks it with the first message's id.
            if emitted.duplicate {
                return Ok(json!({ "id": emitted.id, "duplicate": true }));
            }
            state.waker.wake();
            Ok(json!({ "id": emitted.id }))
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
            let retried = crate::commands::retry::retry(
                &state.project_root,
                &project,
                &p.id,
                p.state.as_deref(),
            )?;
            state.waker.wake();
            let redriven: Vec<&str> = retried.redriven.iter().map(|r| r.id.as_str()).collect();
            Ok(json!({ "redriven": redriven }))
        }
        "wake" => {
            state.waker.wake();
            Ok(json!({}))
        }
        "credits" => {
            let p: CreditsParams = params(raw)?;
            let (_, credits) = selected(state, p.machines)?;
            Ok(json!({ "machines": credits }))
        }
        "credits.watch" => {
            let p: CreditsParams = params(raw)?;
            let (machines, credits) = selected(state, p.machines)?;
            state.watch(connection.id, machines, credits.clone(), &connection.writer);
            Ok(json!({ "machines": credits }))
        }
        "events.subscribe" => {
            let p: SubscribeParams = params(raw)?;
            subscribe(state, connection, p)
        }
        _ => Err(Refusal {
            code: METHOD_NOT_FOUND,
            message: "Method not found",
            data: json!(format!(
                "no method `{method}`; the methods are emit, reply, retry, wake, credits, \
                 credits.watch and events.subscribe"
            )),
        }),
    }
}

/// `events.subscribe`: end the connection's subscription, if any; start a new one, and its
/// sender. Its thread waits for this connection's writer, which the caller holds until the
/// result is sent, so the result comes before any `event`.
fn subscribe(state: &State, connection: &Connection, p: SubscribeParams) -> Result<Value, Refusal> {
    let after = p
        .after
        .as_deref()
        .map(stream::parse_cursor)
        .transpose()
        .map_err(Refusal::params)?;
    let machines = match p.machines {
        None => None,
        Some(machines) => {
            let project = state.project()?;
            let machines: BTreeSet<String> = machines.into_iter().collect();
            if let Some(unknown) = machines.iter().find(|m| !project.machines.contains_key(*m)) {
                return Err(Refusal::params(format!("unknown machine `{unknown}`")));
            }
            Some(machines)
        }
    };
    if let Some(previous) = lock(&connection.subscription).take() {
        state.feed.unsubscribe(&previous);
    }
    let (subscription, start) = state
        .feed
        .subscribe(after, machines)
        .map_err(|e| Refusal::from(DecreeError::Io(e)))?;
    let mut result = json!({ "cursor": stream::cursor_text(start.cursor) });
    if start.truncated {
        result["truncated"] = json!(true);
    }
    *lock(&connection.subscription) = Some(Arc::clone(&subscription));
    let writer = Arc::clone(&connection.writer);
    let stop = Arc::clone(&state.stop);
    let feed = Arc::clone(&state.feed);
    std::thread::spawn(move || {
        send_events(&subscription, start, &writer, &stop);
        // An overflow or a write that failed: the feed sends it no more.
        feed.unsubscribe(&subscription);
    });
    Ok(result)
}

/// A subscription's sender: the replay, then each live event not replayed, until the
/// subscription ends, the daemon stops, or a write fails; after an overflow, the buffered
/// events and then `events.overflow`.
fn send_events(subscription: &Subscription, start: Start, writer: &Writer, stop: &AtomicBool) {
    let alive = || !stop.load(Ordering::Relaxed) && !subscription.ended();
    let mut last = start.cursor;
    for note in &start.replay {
        if !deliver(writer, &note.to_line(), alive) {
            return;
        }
        last = note.cursor();
    }
    loop {
        if !alive() {
            return;
        }
        match subscription.next(ACCEPT_POLL) {
            Next::Send(note) => {
                if note.replayed_in(&start.replayed) {
                    continue;
                }
                if !deliver(writer, &note.to_line(), alive) {
                    return;
                }
                last = note.cursor();
            }
            Next::Overflow => {
                let _ = deliver(writer, &stream::overflow_line(last), alive);
                return;
            }
            Next::Ended => return,
            Next::Idle => {}
        }
    }
}

/// Write `line` to the connection, waiting for a client that is slow to read as long as
/// `alive` holds (the subscription's buffer, not this write, bounds what it falls behind);
/// whether it was written. `alive` is checked with the writer held, so a subscription that a
/// second `events.subscribe` replaced writes nothing after the new one's result.
fn deliver(writer: &Writer, line: &[u8], alive: impl Fn() -> bool) -> bool {
    let mut writer = lock(writer);
    let retry = |e: &io::Error| {
        matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        )
    };
    let mut written = 0;
    while written < line.len() {
        if !alive() {
            return false;
        }
        match writer.write(&line[written..]) {
            Ok(0) => return false,
            Ok(n) => written += n,
            Err(e) if retry(&e) => {}
            Err(_) => return false,
        }
    }
    loop {
        match writer.flush() {
            Ok(()) => return true,
            Err(e) if retry(&e) && alive() => {}
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_holder_of_the_owner_lock_at_a_time_and_dropping_it_frees_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        // `cache/` need not exist yet.
        let cache = tmp.path().join(CACHE_DIR);
        let first = own(&cache).unwrap().expect("the first takes the lock");
        assert!(cache.join(OWNER_LOCK).exists());
        // A second open file description is refused while the first holds it, as a second
        // process is.
        assert!(own(&cache).unwrap().is_none());
        drop(first);
        assert!(own(&cache).unwrap().is_some());
    }

    #[test]
    fn the_owner_replaces_whatever_file_is_at_the_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join(INBOX_DIR)).unwrap();
        let path = tmp.path().join(SOCKET_FILE);
        // A stale socket, as a crash leaves it, and then a plain file.
        drop(UnixListener::bind(&path).unwrap());
        let listener = bind(&path).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
        drop(listener);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "not a socket").unwrap();
        let _listener = bind(&path).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
    }

    #[test]
    fn the_socket_lets_connect_exactly_who_may_write_inbox() {
        assert_eq!(socket_mode(0o755), 0o600);
        assert_eq!(socket_mode(0o775), 0o660);
        assert_eq!(socket_mode(0o777), 0o660);
        assert_eq!(socket_mode(0o700), 0o600);
        assert_eq!(socket_mode(0o570), 0o060);
    }

    fn watcher(machines: Option<&[&str]>, sent: &[(&str, Option<usize>)]) -> Watcher {
        let (stream, _) = UnixStream::pair().unwrap();
        Watcher {
            connection: 0,
            machines: machines.map(|m| m.iter().map(|m| m.to_string()).collect()),
            sent: credits_of(sent),
            writer: Arc::new(Mutex::new(io::BufWriter::new(stream))),
        }
    }

    fn credits_of(pairs: &[(&str, Option<usize>)]) -> Credits {
        pairs.iter().map(|(m, v)| (m.to_string(), *v)).collect()
    }

    #[test]
    fn a_watcher_is_told_only_what_changed_was_added_or_was_removed() {
        let all = watcher(None, &[("a", Some(2)), ("b", None), ("c", Some(1))]);
        let (changed, removed) =
            all.changes(&credits_of(&[("a", Some(1)), ("b", None), ("d", None)]));
        assert_eq!(changed, credits_of(&[("a", Some(1)), ("d", None)]));
        assert_eq!(removed, ["c"]);
        // Nothing changed: nothing to send.
        let (changed, removed) = all.changes(&all.sent);
        assert!(changed.is_empty() && removed.is_empty());

        // A watcher of `a` alone hears nothing of others, and of `a` again once re-added.
        let one = watcher(Some(&["a"]), &[("a", Some(2))]);
        let (changed, removed) = one.changes(&credits_of(&[("b", Some(0))]));
        assert!(changed.is_empty());
        assert_eq!(removed, ["a"]);
        let gone = watcher(Some(&["a"]), &[]);
        let (changed, removed) = gone.changes(&credits_of(&[("a", Some(3))]));
        assert_eq!(changed, credits_of(&[("a", Some(3))]));
        assert!(removed.is_empty());
    }

    #[test]
    fn credits_are_the_bound_less_what_waits_and_null_without_one() {
        use crate::machine::load_machine_text;
        let machine = |name: &str, queue: &str| {
            let text = format!(
                "name: {name}\ndescription: d\n{queue}initial: a\nstates:\n  \
                 a: {{ invoke: x, transitions: {{ done: done }} }}\n  done: {{ final: true }}\n  \
                 failed: {{ final: true }}\n"
            );
            (name.to_string(), load_machine_text(name, &text).unwrap())
        };
        let project = Project {
            decree_dir: PathBuf::new(),
            machine_ids: BTreeSet::new(),
            machines: Arc::new(BTreeMap::from([
                machine("three", "queue: 3\n"),
                machine("over", "queue: 1\n"),
                machine("free", ""),
            ])),
            problems: Vec::new(),
            sources: BTreeMap::new(),
        };
        let waiting = BTreeMap::from([
            ("three".to_string(), 1),
            ("over".to_string(), 4),
            ("free".to_string(), 9),
        ]);
        assert_eq!(
            credits(&project, &waiting),
            credits_of(&[("free", None), ("over", Some(0)), ("three", Some(2))])
        );
    }

    /// The next line on `reader` within `limit`, which must be a `credits` notification; its
    /// params. `None` if none came.
    fn notification(reader: &mut BufReader<UnixStream>, limit: Duration) -> Option<Value> {
        reader.get_ref().set_read_timeout(Some(limit)).unwrap();
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(n) if n > 0 => {}
            _ => return None,
        }
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["method"], "credits", "{value}");
        Some(value["params"].clone())
    }

    /// Read notifications until `m`'s credits are `want`, each within a second.
    fn reach(reader: &mut BufReader<UnixStream>, want: Value) {
        loop {
            let params = notification(reader, Duration::from_secs(1))
                .unwrap_or_else(|| panic!("no notification of `m` reaching {want}"));
            if params["machines"]["m"] == want {
                return;
            }
        }
    }

    /// AC: with a watching client and nothing to do, the credits monitor does not read
    /// `inbox/` (it counts no look in a second, as with `--interval 1h`); a message queued and
    /// then claimed by the daemon's pipeline push their credits to the watcher within a second.
    #[test]
    fn the_monitor_never_looks_unpushed_and_a_claim_reaches_the_watcher() {
        use crate::commands::process::Pipeline;
        use crate::filter::Select;
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let decree = root.join(DECREE_DIR);
        let scripts = decree.join("machines/m/scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::create_dir_all(decree.join(INBOX_DIR)).unwrap();
        std::fs::write(
            decree.join("machines/m/machine.yml"),
            "name: m\ndescription: d\nqueue: 2\ninitial: work\nstates:\n  \
             work: { invoke: work, transitions: { done: done } }\n  done: { final: true }\n  \
             failed: { final: true }\n",
        )
        .unwrap();
        std::fs::write(scripts.join("work"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(scripts.join("work"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let project = Project::load(root).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut pipeline = Pipeline::new(root, project, shutdown, "", &Select::default()).unwrap();
        let listening = listen(root, pipeline.project(), pipeline.waker());
        let server = listening.server.as_ref().expect("listening");
        let looks = || server.state.looks.load(Ordering::Relaxed);

        let stream = UnixStream::connect(path(root)).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"credits.watch\"}\n")
            .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["result"], json!({ "machines": { "m": 2 } }));

        // A second with watchers and nothing pushed: no look, nothing sent.
        let before = looks();
        assert!(notification(&mut reader, Duration::from_secs(1)).is_none());
        assert_eq!(
            looks(),
            before,
            "the monitor read inbox/ with nothing pushed"
        );

        // Queued in this process (as the socket and cron queue), then claimed by a pass.
        let mut message = crate::message::Message::new("Go.");
        message.set("machine", "m");
        crate::message::queue(&decree, &mut message).unwrap();
        reach(&mut reader, json!(1));
        assert!(pipeline.step().unwrap(), "the pass claimed the message");
        reach(&mut reader, json!(2));
        assert!(looks() > before);
        pipeline.wait_all();
    }

    /// AC: a daemon at `--interval 1h` with a subscribed client, an open run and nothing
    /// happening reads no run's log in a second; a `wake` has it look at once.
    #[test]
    fn an_idle_subscribed_feed_reads_no_log_until_woken() {
        use crate::commands::process::Pipeline;
        use crate::filter::Select;
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let decree = root.join(DECREE_DIR);
        let scripts = decree.join("machines/m/scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::create_dir_all(decree.join(INBOX_DIR)).unwrap();
        std::fs::write(
            decree.join("machines/m/machine.yml"),
            "name: m\ndescription: d\ninitial: work\nstates:\n  \
             work: { invoke: work, transitions: { done: done } }\n  done: { final: true }\n  \
             failed: { final: true }\n",
        )
        .unwrap();
        std::fs::write(scripts.join("work"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(scripts.join("work"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        // An open run, waiting: a look reads its log.
        let id = "20260101T000000.000000Z-000000";
        let run = decree.join("runs").join(id);
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(
            run.join("events.jsonl"),
            "{\"seq\":1,\"type\":\"waiting\"}\n",
        )
        .unwrap();
        crate::open::add(&decree, id).unwrap();
        let project = Project::load(root).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let pipeline = Pipeline::new(root, project, shutdown, "", &Select::default()).unwrap();
        let listening = listen(root, pipeline.project(), pipeline.waker());
        let server = listening.server.as_ref().expect("listening");
        let reads = || server.state.feed.reads();

        let stream = UnixStream::connect(path(root)).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"events.subscribe\"}\n")
            .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert!(response["result"]["cursor"].is_string(), "{response}");

        let before = reads();
        assert!(before > 0, "the subscribe read the open run");
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(
            reads(),
            before,
            "the feed read a log with nothing happening"
        );

        // Another process appends and wakes the daemon: the feed looks, and sends the line.
        std::fs::OpenOptions::new()
            .append(true)
            .open(run.join("events.jsonl"))
            .unwrap()
            .write_all(b"{\"seq\":2,\"type\":\"run_finished\"}\n")
            .unwrap();
        wake(root);
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let event: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["params"]["event"]["seq"], 2, "{event}");
        assert!(reads() > before);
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
