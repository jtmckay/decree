//! The event stream (docs/reference/socket.md, `events.subscribe`): the daemon hands each line
//! appended to a run's `events.jsonl` to the socket's subscribers as it is written, and replays
//! from `runs/` what a returning client missed. There is no journal: replay reads the logs.
//!
//! **The feed.** While a connection subscribes, the feed follows the runs: for each run it
//! keeps how far into its `events.jsonl` it has sent (a byte offset), and sends each whole line
//! past it, once, in file (`seq`) order. Lines come to it two ways: `EventLog::append` in this
//! process calls `appended` after each write; and a look (`Feed::look`), when the daemon is
//! nudged (at once on a `wake`, and at each pass, so at its `--interval`), reads the new lines
//! of the runs in `open/` and of the run folders created since the last look (another
//! process's writes: `decree cancel`, `decree retry`, a second daemon). There is no look on a
//! timer of the feed's own. A run is forgotten once it has left `open/` and its last line,
//! sent, is `run_finished`. With no subscriber the feed follows nothing.
//!
//! **The cursor** (D105) is a time, `C`, with this promise: every event whose `ts` is before
//! `C` was sent on the connection before the notification carrying `C`. A look that starts
//! at `t` and reads every run another process could have appended to brings the cursor to
//! `t - MARGIN`; `MARGIN` covers a writer's stamping `ts` before its line lands. Replay after
//! `C` sends every event on disk whose `ts` is at least `C`, so it may repeat events near `C`
//! and never skips one; a client dedupes by `(run, seq)`.
//!
//! **The clock may step back.** The cursor never does: the latest one issued, the mark, is
//! written to `open/.cursor` before it is sent, and every writer of a log stamps `ts` as the
//! later of the clock and the mark (`stamp`), so no event written after `C` was issued has a
//! `ts` before it. A feed that finds the clock behind the mark says so once.
//!
//! **Slow clients** never slow a run: each subscription holds at most `BUFFER` notifications.
//! One that falls behind further is ended with `events.overflow`, carrying the cursor of the
//! last event sent, from which it resubscribes and replays the rest.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, DurationRound, SecondsFormat, TimeDelta, Utc};
use serde_json::{json, Value};

use crate::events::{self, Event, EVENTS_FILE};
use crate::layout::{create_ignored_dir, MESSAGE_FILE, RUNS_DIR};
use crate::message::Message;

/// How many notifications a subscription holds for a client that is not reading: past it,
/// the subscription ends with `events.overflow` (docs/reference/socket.md).
pub(crate) const BUFFER: usize = 1024;

/// How much earlier than a look a writer may stamp an event's `ts` that the look does not see
/// yet: the time between a writer's `Utc::now()` and its line (and, for `decree retry`, its
/// `open/` file) landing. The cursor trails each look by this much (D105).
const MARGIN: TimeDelta = TimeDelta::seconds(5);

/// How long after a change to `runs/` a look lists it again even if its mtime is unchanged,
/// for file systems whose times are coarse.
const COARSE: Duration = Duration::from_secs(2);

/// The mark, `open/.cursor`: the latest cursor the daemon has issued. A dot-file, which
/// readers of `open/` skip.
pub(crate) const MARK_FILE: &str = ".cursor";

/// A lock, taken even if a thread panicked while it held it: every value behind one here
/// is whole between statements.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The wall clock, as the project whose `.decree/` is `decree_dir` reads it. Tests step a
/// project's clock (`step_clock`); nothing else changes it.
pub(crate) fn now(decree_dir: &Path) -> DateTime<Utc> {
    let now = Utc::now();
    #[cfg(test)]
    if let Some(step) = lock(&CLOCK_STEPS).get(decree_dir) {
        return now + *step;
    }
    #[cfg(not(test))]
    let _ = decree_dir;
    now
}

/// The test seam for the clock: per project, so tests running beside it keep the real one.
#[cfg(test)]
static CLOCK_STEPS: Mutex<BTreeMap<PathBuf, TimeDelta>> = Mutex::new(BTreeMap::new());

/// Move the project's clock by `step` (negative: back), as an NTP correction would.
#[cfg(test)]
pub(crate) fn step_clock(decree_dir: &Path, step: TimeDelta) {
    *lock(&CLOCK_STEPS)
        .entry(decree_dir.to_path_buf())
        .or_insert(TimeDelta::zero()) += step;
}

/// The mark in `decree_dir/open/.cursor`, if there is one that parses.
pub(crate) fn mark(decree_dir: &Path) -> Option<DateTime<Utc>> {
    let text = std::fs::read_to_string(crate::open::dir(decree_dir).join(MARK_FILE)).ok()?;
    parse_cursor(text.trim()).ok()
}

/// The `ts` for an event of the project whose `.decree/` is `decree_dir`, written next: the
/// later of the clock and the mark, so that while the clock is behind the mark, `ts` holds
/// at the mark. The mark is read first, then the clock, last before the line's write.
pub(crate) fn stamp(decree_dir: &Path) -> DateTime<Utc> {
    let mark = mark(decree_dir);
    let now = now(decree_dir);
    mark.map_or(now, |mark| now.max(mark))
}

/// Write the mark: `open/.cursor` holds `cursor`, whole (written beside it, then renamed).
fn write_mark(decree_dir: &Path, cursor: DateTime<Utc>) -> io::Result<()> {
    let dir = crate::open::dir(decree_dir);
    create_ignored_dir(&dir)?;
    let temp = dir.join(format!("{MARK_FILE}.{}", std::process::id()));
    std::fs::write(&temp, format!("{}\n", cursor_text(cursor)))?;
    std::fs::rename(&temp, dir.join(MARK_FILE))
}

/// `t` to the millisecond below: the precision of `ts`, so a `ts` held at a cursor is not
/// written below it.
fn floor_ms(t: DateTime<Utc>) -> DateTime<Utc> {
    t.duration_trunc(TimeDelta::milliseconds(1)).unwrap_or(t)
}

/// A cursor's text: RFC 3339 UTC with microseconds. Opaque to a client.
pub(crate) fn cursor_text(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// A cursor a client sent back, or why it is not one.
pub(crate) fn parse_cursor(text: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| format!("`after` is not a cursor this daemon sent: {text:?}"))
}

/// The feeds of the daemons listening in this process, for `appended`.
static FEEDS: Mutex<Vec<Weak<Feed>>> = Mutex::new(Vec::new());

/// `EventLog::append` wrote a line to `run_dir/events.jsonl`: each feed following the project
/// sends it (and any line before it not yet sent). Costs a lock when nothing listens.
pub(crate) fn appended(run_dir: &Path) {
    let feeds: Vec<Arc<Feed>> = {
        let mut feeds = lock(&FEEDS);
        if feeds.is_empty() {
            return;
        }
        feeds.retain(|feed| feed.strong_count() > 0);
        feeds.iter().filter_map(Weak::upgrade).collect()
    };
    let (Some(parent), Some(id)) = (run_dir.parent(), run_dir.file_name()) else {
        return;
    };
    let Some(id) = id.to_str() else { return };
    for feed in feeds {
        if feed.holds(parent) {
            feed.appended(id);
        }
    }
}

/// One `event` notification: line `line` of run `run`'s log, which starts at byte `offset`.
#[derive(Debug, Clone)]
pub(crate) struct Note {
    run: Arc<str>,
    /// The run's root run's machine.
    machine: Arc<str>,
    offset: u64,
    line: Arc<str>,
    /// The event's `ts`, for ordering a replay; `None` if it has none that parses.
    ts: Option<DateTime<Utc>>,
    cursor: DateTime<Utc>,
}

impl Note {
    /// The JSON-RPC notification, one line with its `\n`: `event` is the line as written.
    pub(crate) fn to_line(&self) -> Vec<u8> {
        // `line` parsed as a JSON object, so it is one JSON value and splices in whole.
        format!(
            "{{\"jsonrpc\":\"2.0\",\"method\":\"event\",\"params\":{{\"cursor\":{},\"run\":{},\
             \"machine\":{},\"event\":{}}}}}\n",
            json!(cursor_text(self.cursor)),
            json!(&*self.run),
            json!(&*self.machine),
            self.line
        )
        .into_bytes()
    }

    pub(crate) fn cursor(&self) -> DateTime<Utc> {
        self.cursor
    }

    /// Whether replay already sent this line: it starts before where replay read its run to.
    pub(crate) fn replayed_in(&self, replayed: &HashMap<Arc<str>, u64>) -> bool {
        replayed
            .get(&self.run)
            .is_some_and(|&end| self.offset < end)
    }
}

/// The `events.overflow` notification: the subscription ended at `cursor`.
pub(crate) fn overflow_line(cursor: DateTime<Utc>) -> Vec<u8> {
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "events.overflow",
        "params": { "cursor": cursor_text(cursor) },
    });
    let mut line = notification.to_string().into_bytes();
    line.push(b'\n');
    line
}

/// One subscriber's buffer and filter.
pub(crate) struct Subscription {
    /// The root machines it hears of; all when `None`.
    machines: Option<BTreeSet<String>>,
    queue: Mutex<Queue>,
    ready: Condvar,
}

#[derive(Default)]
struct Queue {
    notes: VecDeque<Note>,
    /// It fell `BUFFER` behind: once `notes` are sent, `events.overflow` ends it.
    overflowed: bool,
    /// Its connection closed or subscribed again: nothing more is sent.
    ended: bool,
}

/// What a subscription's sender does next.
pub(crate) enum Next {
    Send(Note),
    /// Send `events.overflow` and end.
    Overflow,
    Ended,
    /// Nothing yet: look at the time again.
    Idle,
}

impl Subscription {
    fn wants(&self, machine: &str) -> bool {
        self.machines.as_ref().is_none_or(|m| m.contains(machine))
    }

    /// Queue `note`, unless the buffer is full; returns whether it fit.
    fn push(&self, note: Note) -> bool {
        let mut queue = lock(&self.queue);
        if queue.ended || queue.overflowed {
            return false;
        }
        if queue.notes.len() >= BUFFER {
            queue.overflowed = true;
            self.ready.notify_all();
            return false;
        }
        queue.notes.push_back(note);
        self.ready.notify_all();
        true
    }

    /// The next thing to send, waiting at most `wait` for one.
    pub(crate) fn next(&self, wait: Duration) -> Next {
        let queue = lock(&self.queue);
        let (mut queue, _) = self
            .ready
            .wait_timeout_while(queue, wait, |q| {
                !q.ended && !q.overflowed && q.notes.is_empty()
            })
            .unwrap_or_else(PoisonError::into_inner);
        if queue.ended {
            return Next::Ended;
        }
        match queue.notes.pop_front() {
            Some(note) => Next::Send(note),
            None if queue.overflowed => Next::Overflow,
            None => Next::Idle,
        }
    }

    /// Nothing more is sent on it.
    pub(crate) fn end(&self) {
        lock(&self.queue).ended = true;
        self.ready.notify_all();
    }

    pub(crate) fn ended(&self) -> bool {
        lock(&self.queue).ended
    }
}

/// What a new subscription starts with.
pub(crate) struct Start {
    /// The result's cursor.
    pub(crate) cursor: DateTime<Utc>,
    /// No run on disk reaches back to `after`: runs may have been pruned.
    pub(crate) truncated: bool,
    /// The events after `after`, to send before the live ones.
    pub(crate) replay: Vec<Note>,
    /// Per run, the byte offset replay read to: a live note before it was replayed.
    pub(crate) replayed: HashMap<Arc<str>, u64>,
}

/// One daemon's event feed: the project's runs, and the subscriptions.
pub(crate) struct Feed {
    decree_dir: PathBuf,
    runs_dir: PathBuf,
    inner: Mutex<Inner>,
    /// How many times the feed read a run's log.
    reads: AtomicU64,
    /// How many times it printed that the clock is behind the mark.
    clock_notices: AtomicU64,
}

#[derive(Default)]
struct Inner {
    subscriptions: Vec<Arc<Subscription>>,
    /// The runs followed, while there is a subscription.
    following: Option<Following>,
    /// The cursor now, and the mark: every event with an earlier `ts` has been sent.
    cursor: Option<DateTime<Utc>>,
    /// The clock was behind the mark at the last look, and that was printed.
    behind: bool,
}

struct Following {
    runs: BTreeMap<String, Followed>,
    /// The run folders known: in `runs/` at the last listing, or followed since. A run not
    /// known is new, and every line of it is sent.
    known: BTreeSet<String>,
    /// `runs/`'s mtime at the last listing, and when that listing was.
    listed: Option<(SystemTime, SystemTime)>,
}

struct Followed {
    /// How far into its `events.jsonl` has been sent.
    offset: u64,
    /// Whether the last line sent (or skipped) is `run_finished`.
    finished: bool,
    /// Its root run's machine once read: `Some(None)` when the run is its own root.
    root: Option<Option<Arc<str>>>,
}

impl Followed {
    fn at((offset, finished): (u64, bool)) -> Followed {
        Followed {
            offset,
            finished,
            root: None,
        }
    }
}

impl Feed {
    /// The feed of the project whose `.decree/` is `decree_dir`, which `appended` reaches.
    pub(crate) fn new(decree_dir: &Path) -> Arc<Feed> {
        let feed = Arc::new(Feed {
            decree_dir: decree_dir.to_path_buf(),
            runs_dir: decree_dir.join(RUNS_DIR),
            // The cursor never goes back, across daemons either.
            inner: Mutex::new(Inner {
                cursor: mark(decree_dir),
                ..Inner::default()
            }),
            reads: AtomicU64::new(0),
            clock_notices: AtomicU64::new(0),
        });
        lock(&FEEDS).push(Arc::downgrade(&feed));
        feed
    }

    /// How many times the feed has read a run's log.
    #[cfg(test)]
    pub(crate) fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// How many times it has printed that the clock is behind the mark.
    #[cfg(test)]
    pub(crate) fn clock_notices(&self) -> u64 {
        self.clock_notices.load(Ordering::Relaxed)
    }

    /// `read_lines`, counted.
    fn read(&self, run_dir: &Path, offset: u64) -> io::Result<Vec<Line>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        read_lines(run_dir, offset)
    }

    /// `tail`, counted.
    fn tail(&self, run_dir: &Path, from: impl Fn(&Event) -> bool) -> io::Result<(u64, bool)> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        tail(run_dir, from)
    }

    /// `root_machine`, counted: it reads the logs of the run's chain.
    fn root_machine(&self, id: &str) -> Option<Arc<str>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        root_machine(&self.runs_dir, id)
    }

    /// Bring the cursor up to a look that started at `started` (by this project's clock),
    /// writing the mark before the cursor can be sent. A clock behind the mark holds the
    /// cursor, and is printed once until it catches up.
    fn advance(&self, inner: &mut Inner, started: DateTime<Utc>) -> io::Result<()> {
        self.check_clock(inner, started);
        let cursor = floor_ms(started - MARGIN);
        let cursor = inner.cursor.map_or(cursor, |c| c.max(cursor));
        // Written again if `open/` was deleted meanwhile, so the writers still hold to it.
        if inner.cursor != Some(cursor) || mark(&self.decree_dir) != Some(cursor) {
            write_mark(&self.decree_dir, cursor)?;
        }
        inner.cursor = Some(cursor);
        Ok(())
    }

    /// Print, once until it catches up, that the clock (`now`) is behind the mark.
    fn check_clock(&self, inner: &mut Inner, now: DateTime<Utc>) {
        let Some(mark) = inner.cursor else { return };
        let behind = now < mark;
        if behind && !inner.behind {
            let by = (mark - now).to_std().unwrap_or_default();
            self.clock_notices.fetch_add(1, Ordering::Relaxed);
            crate::commands::report::notice(format!(
                "decree daemon: the clock is behind the event cursor by {}; event times are \
                 held at the cursor until it catches up",
                crate::console::duration(by)
            ));
        }
        inner.behind = behind;
    }

    /// The cursor now: the last one issued, or, before any, the clock less `MARGIN`.
    fn cursor(&self, inner: &Inner) -> DateTime<Utc> {
        inner
            .cursor
            .unwrap_or_else(|| floor_ms(now(&self.decree_dir) - MARGIN))
    }

    /// Whether `runs_dir` is this feed's `runs/`.
    fn holds(&self, runs_dir: &Path) -> bool {
        if runs_dir == self.runs_dir {
            return true;
        }
        let id = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
        id(runs_dir).is_some_and(|a| Some(a) == id(&self.runs_dir))
    }

    /// End every subscription and follow nothing more: the daemon stops.
    pub(crate) fn close(&self) {
        let mut inner = lock(&self.inner);
        for subscription in inner.subscriptions.drain(..) {
            subscription.end();
        }
        inner.following = None;
        let me: *const Feed = self;
        lock(&FEEDS).retain(|w| w.strong_count() > 0 && !std::ptr::eq(w.as_ptr(), me));
    }

    /// Subscribe: from now on, every event appended goes to the new subscription. With
    /// `after`, also the events on disk from `after` on, in `Start::replay`.
    pub(crate) fn subscribe(
        &self,
        after: Option<DateTime<Utc>>,
        machines: Option<BTreeSet<String>>,
    ) -> io::Result<(Arc<Subscription>, Start)> {
        let subscription = Arc::new(Subscription {
            machines,
            queue: Mutex::new(Queue::default()),
            ready: Condvar::new(),
        });
        let now = {
            let mut inner = lock(&self.inner);
            // Send what is pending to the others first, so this one starts after it.
            self.look(&mut inner)?;
            // No subscription before (or the look overflowed the last): start following.
            if inner.following.is_none() {
                self.begin(&mut inner)?;
            }
            inner.subscriptions.push(Arc::clone(&subscription));
            self.cursor(&inner)
        };
        let start = match after {
            None => Start {
                cursor: now,
                truncated: false,
                replay: Vec::new(),
                replayed: HashMap::new(),
            },
            Some(after) => match self.replay(after, now, &subscription) {
                Ok(start) => start,
                Err(e) => {
                    self.unsubscribe(&subscription);
                    return Err(e);
                }
            },
        };
        Ok((subscription, start))
    }

    /// `subscription` ends: its connection closed or subscribed again.
    pub(crate) fn unsubscribe(&self, subscription: &Arc<Subscription>) {
        subscription.end();
        let mut inner = lock(&self.inner);
        inner
            .subscriptions
            .retain(|s| !Arc::ptr_eq(s, subscription));
        if inner.subscriptions.is_empty() {
            inner.following = None;
        }
    }

    /// The first subscriber: follow the open runs from their ends, and know every run folder.
    fn begin(&self, inner: &mut Inner) -> io::Result<()> {
        let started = now(&self.decree_dir);
        let mut following = Following {
            runs: BTreeMap::new(),
            known: BTreeSet::new(),
            listed: None,
        };
        self.list(&mut following, false)?;
        for id in crate::open::listed(&self.decree_dir)? {
            let end = self.tail(&self.runs_dir.join(&id), |_| true)?;
            following.runs.insert(id, Followed::at(end));
        }
        inner.following = Some(following);
        self.advance(inner, started)
    }

    /// List `runs/` if it changed since the last listing. With `follow`, a run folder that is
    /// new is followed from its first line.
    fn list(&self, following: &mut Following, follow: bool) -> io::Result<()> {
        let mtime = match std::fs::metadata(&self.runs_dir) {
            Ok(meta) => meta.modified()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => SystemTime::UNIX_EPOCH,
            Err(e) => return Err(e),
        };
        let fresh = following.listed.is_some_and(|(seen, at)| {
            seen == mtime && at.duration_since(mtime).is_ok_and(|age| age > COARSE)
        });
        if fresh {
            return Ok(());
        }
        let now = SystemTime::now();
        let listing = crate::message::run_ids(&self.runs_dir)?;
        for id in &listing {
            if follow && !following.known.contains(id) && !following.runs.contains_key(id) {
                following.runs.insert(id.clone(), Followed::at((0, false)));
            }
        }
        following.known = listing.into_iter().collect();
        following.known.extend(following.runs.keys().cloned());
        following.listed = Some((mtime, now));
        Ok(())
    }

    /// Look now (when the daemon is nudged: a `wake`, a pass): send the new lines of every
    /// run another process may have appended to, and bring the cursor up to this look.
    pub(crate) fn look_now(&self) -> io::Result<()> {
        let mut inner = lock(&self.inner);
        if inner.following.is_none() {
            // Nothing to read; a mark from an earlier daemon still holds the writers' times.
            self.check_clock(&mut inner, now(&self.decree_dir));
            return Ok(());
        }
        self.look(&mut inner)
    }

    fn look(&self, inner: &mut Inner) -> io::Result<()> {
        let started = now(&self.decree_dir);
        let Some(mut following) = inner.following.take() else {
            return Ok(());
        };
        let result = self.look_at(inner, &mut following);
        // An overflow may have ended the last subscription meanwhile.
        if !inner.subscriptions.is_empty() {
            inner.following = Some(following);
        }
        result?;
        self.advance(inner, started)
    }

    fn look_at(&self, inner: &mut Inner, following: &mut Following) -> io::Result<()> {
        self.list(following, true)?;
        let open: BTreeSet<String> = crate::open::listed(&self.decree_dir)?.into_iter().collect();
        for id in &open {
            if !following.runs.contains_key(id) {
                let known = following.known.contains(id);
                self.start_following(following, id, known)?;
            }
        }
        let ids: Vec<String> = following.runs.keys().cloned().collect();
        for id in ids {
            let (finished, gone) = self.send_new(inner, following, &id)?;
            if gone || (finished && !open.contains(&id)) {
                following.runs.remove(&id);
            }
        }
        Ok(())
    }

    /// Follow run `id`: a `known` run (one whose earlier lines were sent before it was
    /// forgotten, or written before the first subscriber) from after its last `run_finished`,
    /// as only `decree retry` appends after one; a new run from its first line.
    fn start_following(&self, following: &mut Following, id: &str, known: bool) -> io::Result<()> {
        let at = if known {
            self.tail(&self.runs_dir.join(id), |e| {
                events::is_type(e, "run_finished")
            })?
        } else {
            (0, false)
        };
        following.runs.insert(id.to_string(), Followed::at(at));
        following.known.insert(id.to_string());
        Ok(())
    }

    /// `EventLog::append` in this process wrote to run `id`: send its new lines.
    fn appended(&self, id: &str) {
        let mut inner = lock(&self.inner);
        let Some(mut following) = inner.following.take() else {
            return;
        };
        let result = (|| {
            if !following.runs.contains_key(id) {
                let known = following.known.contains(id);
                self.start_following(&mut following, id, known)?;
            }
            self.send_new(&mut inner, &mut following, id).map(drop)
        })();
        if !inner.subscriptions.is_empty() {
            inner.following = Some(following);
        }
        // A read that failed is tried again at the next look, from the same offset.
        let _ = result;
    }

    /// Send each whole line of run `id`'s log past its offset to each subscription that
    /// wants it. Returns whether the last line sent so far is `run_finished`, and whether
    /// the run's folder is gone.
    fn send_new(
        &self,
        inner: &mut Inner,
        following: &mut Following,
        id: &str,
    ) -> io::Result<(bool, bool)> {
        let dir = self.runs_dir.join(id);
        let Some(followed) = following.runs.get_mut(id) else {
            return Ok((false, false));
        };
        let lines = match self.read(&dir, followed.offset) {
            Ok(lines) => lines,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((false, !dir.is_dir()));
            }
            Err(e) => return Err(e),
        };
        if lines.is_empty() {
            return Ok((followed.finished, false));
        }
        let root = followed
            .root
            .get_or_insert_with(|| self.root_machine(id))
            .clone();
        let cursor = self.cursor(inner);
        let run: Arc<str> = Arc::from(id);
        for line in lines {
            followed.offset = line.end;
            let Some(event) = line.event else { continue };
            followed.finished = events::is_type(&event, "run_finished");
            let machine = root
                .clone()
                .or_else(|| events::text(&event, "machine").map(Arc::from))
                .unwrap_or_else(|| Arc::from(""));
            let note = Note {
                run: Arc::clone(&run),
                machine,
                offset: line.start,
                line: line.text,
                ts: ts_of(&event),
                cursor,
            };
            inner.subscriptions.retain(|s| {
                if !s.wants(&note.machine) {
                    return true;
                }
                // A subscription that overflowed or ended is dropped here.
                s.push(note.clone())
            });
        }
        Ok((followed.finished, false))
    }

    /// The events on disk from `after` on, for `subscription`, read after it was registered:
    /// those of the runs in `open/` and of every run whose last event is from `after` on
    /// (less `MARGIN`). `now` is the cursor at registering.
    fn replay(
        &self,
        after: DateTime<Utc>,
        now: DateTime<Utc>,
        subscription: &Subscription,
    ) -> io::Result<Start> {
        let open: BTreeSet<String> = crate::open::listed(&self.decree_dir)?.into_iter().collect();
        let mut truncated = true;
        let mut notes: Vec<Note> = Vec::new();
        let mut replayed = HashMap::new();
        for id in crate::message::run_ids(&self.runs_dir)? {
            let dir = self.runs_dir.join(&id);
            self.reads.fetch_add(2, Ordering::Relaxed);
            if truncated {
                let first = events::first_event(&dir).ok().flatten();
                if first.as_ref().and_then(ts_of).is_some_and(|ts| ts <= after) {
                    truncated = false;
                }
            }
            let last = events::last_event(&dir).ok().flatten();
            let recent = match last.as_ref() {
                // A log whose last line does not parse is read whole.
                None => dir.join(EVENTS_FILE).is_file(),
                Some(last) => ts_of(last).is_none_or(|ts| ts >= after - MARGIN),
            };
            if !open.contains(&id) && !recent {
                continue;
            }
            let lines = match self.read(&dir, 0) {
                Ok(lines) => lines,
                // Pruned meanwhile.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let run: Arc<str> = Arc::from(id.as_str());
            let root = self.root_machine(&id);
            let mut end = 0;
            for line in lines {
                end = line.end;
                let Some(event) = line.event else { continue };
                let ts = ts_of(&event);
                if ts.is_some_and(|ts| ts < after) {
                    continue;
                }
                let machine = root
                    .clone()
                    .or_else(|| events::text(&event, "machine").map(Arc::from))
                    .unwrap_or_else(|| Arc::from(""));
                if !subscription.wants(&machine) {
                    continue;
                }
                notes.push(Note {
                    run: Arc::clone(&run),
                    machine,
                    offset: line.start,
                    line: line.text,
                    ts,
                    cursor: now,
                });
            }
            replayed.insert(run, end);
        }
        order_replay(&mut notes, after, now);
        Ok(Start {
            cursor: after.min(now),
            truncated,
            replay: notes,
            replayed,
        })
    }
}

/// Order replayed notes: each run's in file order, runs interleaved by time (each note's key
/// is the latest `ts` of its run up to it, so a run's order is kept), and give each the
/// latest cursor its promise allows: the earliest `ts` of the notes after it, and never past
/// `now`, the cursor when the subscription was registered.
fn order_replay(notes: &mut [Note], after: DateTime<Utc>, now: DateTime<Utc>) {
    let mut key: HashMap<Arc<str>, DateTime<Utc>> = HashMap::new();
    let mut keyed: Vec<(DateTime<Utc>, usize)> = Vec::with_capacity(notes.len());
    for (i, note) in notes.iter().enumerate() {
        let k = key.entry(Arc::clone(&note.run)).or_insert(after);
        if let Some(ts) = note.ts {
            *k = (*k).max(ts);
        }
        keyed.push((*k, i));
    }
    keyed.sort_by(|a, b| {
        let (na, nb) = (&notes[a.1], &notes[b.1]);
        a.0.cmp(&b.0)
            .then_with(|| na.run.cmp(&nb.run))
            .then_with(|| na.offset.cmp(&nb.offset))
    });
    let mut ordered: Vec<Note> = keyed.iter().map(|&(_, i)| notes[i].clone()).collect();
    // The cursor after each note: the earliest `ts` still to come, at most `now`. A note
    // without a `ts` holds it at `after`.
    let mut earliest = now;
    for note in ordered.iter_mut().rev() {
        note.cursor = earliest;
        earliest = earliest.min(note.ts.unwrap_or(after));
    }
    notes.clone_from_slice(&ordered);
}

/// An event's `ts`.
fn ts_of(event: &Event) -> Option<DateTime<Utc>> {
    events::text(event, "ts")
        .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
        .map(|t| t.with_timezone(&Utc))
}

/// The machine of run `id`'s root run, when that is another run; `None` when the run is its
/// own root, or its chain cannot be read (its own machine stands).
fn root_machine(runs_dir: &Path, id: &str) -> Option<Arc<str>> {
    let message = Message::read(&runs_dir.join(id).join(MESSAGE_FILE)).ok()?;
    let trigger = message.text("trigger").unwrap_or("inbox");
    let root = crate::interpreter::root_run(runs_dir, id, trigger, message.text("parent"), |r| {
        let dir = runs_dir.join(r);
        events::read_events(&dir).map_err(crate::interpreter::io_err(&dir.join(EVENTS_FILE)))
    })
    .ok()?;
    if root == id {
        return None;
    }
    let dir = runs_dir.join(&root);
    let machine = events::first_event(&dir)
        .ok()
        .flatten()
        .and_then(|e| events::text(&e, "machine").map(String::from))
        .or_else(|| {
            Message::read(&dir.join(MESSAGE_FILE))
                .ok()
                .and_then(|m| m.machine().map(String::from))
        })?;
    Some(Arc::from(machine))
}

/// One whole line of a log, read from `start` to `end` (after its `\n`).
struct Line {
    start: u64,
    end: u64,
    text: Arc<str>,
    /// The line as an event; `None` for a blank line or one that is not a JSON object.
    event: Option<Event>,
}

/// The whole lines of `run_dir/events.jsonl` from byte `offset`; a last line without its
/// `\n` is still being written, and is left for later.
fn read_lines(run_dir: &Path, offset: u64) -> io::Result<Vec<Line>> {
    let mut file = File::open(run_dir.join(EVENTS_FILE))?;
    if file.metadata()?.len() <= offset {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut lines = Vec::new();
    let mut at = 0;
    while let Some(newline) = bytes[at..].iter().position(|&b| b == b'\n') {
        let raw = &bytes[at..at + newline];
        let text = std::str::from_utf8(raw).unwrap_or("").trim();
        let event = match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => Some(map),
            _ => None,
        };
        lines.push(Line {
            start: offset + at as u64,
            end: offset + (at + newline + 1) as u64,
            text: Arc::from(text),
            event,
        });
        at += newline + 1;
    }
    Ok(lines)
}

/// Where following `run_dir/events.jsonl` starts: the end of its last whole line that
/// `from` picks (0 if none), and whether that line is `run_finished`. A missing log has none.
fn tail(run_dir: &Path, from: impl Fn(&Event) -> bool) -> io::Result<(u64, bool)> {
    let lines = match read_lines(run_dir, 0) {
        Ok(lines) => lines,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((0, false)),
        Err(e) => return Err(e),
    };
    Ok(lines
        .iter()
        .rev()
        .find_map(|l| l.event.as_ref().filter(|e| from(e)).map(|e| (l.end, e)))
        .map_or((0, false), |(end, e)| {
            (end, events::is_type(e, "run_finished"))
        }))
}

#[cfg(test)]
mod tests;
