//! `decree daemon [--interval <duration>]` (docs/reference/cli.md): report plugins not
//! installed, validate, mark crashed
//! runs `interrupted`, fire the `@reboot` cron files, then loop: read the machines and `.env`
//! files again, deliver replies and timeouts, continue `pending` runs, cron tick, drain the
//! inbox, sleep until the interval passes, a run stops or the socket wakes it
//! (`crate::socket`). Every step is the pipeline's (`commands::process::Pipeline`), which `daemon
//! --once` runs too. A failed or interrupted run does not stop it. On SIGINT or SIGTERM it
//! interrupts the current run and exits 0.

use crate::admission::{self, Admission};
use crate::commands::check::Project;
use crate::commands::process::{context, plugin_notices, reporting, Pipeline, Stop};
use crate::commands::report::{line, notice};
use crate::cron::{self, CronTracker};
use crate::error::DecreeError;
use crate::filter::{MachineFilter, Select};
use crate::layout;
use crate::machine::LoadedMachine;
use crate::runtime;
use crate::socket::{self, Listening};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Run the daemon polling loop. Unless `quiet`, each run's output is
/// printed as it goes (`commands::report`).
pub fn run(
    project_root: &Path,
    interval: Duration,
    quiet: bool,
    select: &Select,
) -> Result<(), DecreeError> {
    crate::filesystem::start_notice(project_root);
    let mut plugin_notes = std::collections::BTreeSet::new();
    plugin_notices(project_root, &mut plugin_notes, "decree daemon: ");
    let project = Project::load(project_root)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    runtime::register_signals(&shutdown)?;
    let observer_ctx = context(project_root, &project, Arc::clone(&shutdown));
    let mut pipeline = Pipeline::new(
        project_root,
        project,
        Arc::clone(&shutdown),
        "decree daemon: ",
        select,
    )?;
    pipeline.plugin_notes = plugin_notes;
    // Held until this daemon ends; refused if another runs any of its machines.
    let _registered = crate::daemons::register(project_root, pipeline.filter())?;
    // The socket and its owner's lock live as long as `listening`: dropping it at the end
    // removes the socket, then frees the lock.
    let mut listening = socket::listen(project_root, pipeline.project(), pipeline.waker());
    println!("decree daemon: polling every {}s", interval.as_secs());
    println!("decree daemon: {}", listening.line);
    reporting(&mut pipeline, &observer_ctx, quiet, |pipeline| {
        poll(project_root, pipeline, &mut listening, &shutdown, interval)
    })
}

/// Recover, then pass and sleep until a signal.
fn poll(
    project_root: &Path,
    pipeline: &mut Pipeline,
    listening: &mut Listening,
    shutdown: &AtomicBool,
    interval: Duration,
) -> Result<(), DecreeError> {
    let mut cron_tracker = CronTracker::new();
    // The last file in `.decree/attention/` that held the queue, so each is reported once.
    let mut held = None;
    let mut result = pipeline.recover();
    // `@reboot` cron files fire once per daemon process, here, whether or not the queue is
    // held (docs/reference/messages.md, Cron files).
    fire_cron_jobs(
        project_root,
        pipeline.filter(),
        pipeline.machines(),
        "cron fired at daemon start",
        |cf| matches!(cf.when, cron::When::DaemonStart),
    );
    loop {
        // The daemon that served the socket may have ended: the next one to look serves it.
        if listening.elsewhere {
            let again = socket::listen(project_root, pipeline.project(), pipeline.waker());
            if !again.elsewhere {
                line(format!("decree daemon: {}", again.line));
                *listening = again;
            }
        }
        if result.is_ok() {
            result = pass(project_root, pipeline, &mut cron_tracker);
        }
        match result {
            Err(Stop::Interrupted) => {
                line("decree daemon: shutting down (signal received)".to_string());
                pipeline.wait_all();
                return Ok(());
            }
            Err(Stop::Held(message)) => {
                if held.as_ref() != Some(&message) {
                    notice(format!("decree daemon: {message}"));
                    held = Some(message);
                }
                result = Ok(());
            }
            Err(stop) => {
                pipeline.wait_all();
                return Err(stop.into_error());
            }
            Ok(()) => held = None,
        }
        // The pipeline printed each failed run as it ended; the daemon keeps no list of them.
        pipeline.take_failed();
        pipeline.take_errored();
        // Sleep, checking for a signal every 100 ms, until the interval passes, a run stops,
        // which frees a slot, or a `wake` arrives (docs/reference/socket.md). An interval past what `Instant` holds sleeps until a
        // signal or a run stops.
        let wake = Instant::now().checked_add(interval);
        while !shutdown.load(Ordering::Relaxed) {
            let left = wake.map_or(Duration::MAX, |w| {
                w.saturating_duration_since(Instant::now())
            });
            if left.is_zero() {
                break;
            }
            match pipeline.sleep(left.min(Duration::from_millis(100))) {
                Ok(true) => break,
                Ok(false) => {}
                Err(stop) => {
                    result = Err(stop);
                    break;
                }
            }
        }
        if shutdown.load(Ordering::Relaxed) {
            result = Err(Stop::Interrupted);
        }
    }
}

/// One daemon pass. Returns an error only for a signal or a fault that stops the daemon.
fn pass(
    project_root: &Path,
    pipeline: &mut Pipeline,
    cron_tracker: &mut CronTracker,
) -> Result<(), Stop> {
    pipeline.step()?;
    fire_due_cron_jobs(
        project_root,
        cron_tracker,
        pipeline.filter(),
        pipeline.machines(),
    );
    // What cron queued starts in this pass; a run that stops is collected as the daemon
    // sleeps, and what it freed starts in the next.
    pipeline.step()?;
    // The credits' backstop for other processes' changes (a file placed in `inbox/`, a
    // second daemon's claim): the socket's monitor looks at each pass, at `--interval` or
    // at once on a `wake`. This process's own changes reached it as they happened.
    socket::look(&project_root.join(layout::DECREE_DIR));
    Ok(())
}

/// Check cron directory and fire due jobs for the machines `filter` runs into inbox. A
/// firing skipped for a full queue is a firing: the file fires again at its next time.
fn fire_due_cron_jobs(
    project_root: &Path,
    tracker: &mut CronTracker,
    filter: &MachineFilter,
    machines: &BTreeMap<String, LoadedMachine>,
) {
    let fired = fire_cron_jobs(project_root, filter, machines, "cron fired", |cf| {
        tracker.is_due(cf)
    });
    for cf in &fired {
        tracker.mark_fired(cf);
    }
}

/// Fire each cron file `fires` picks, for the machines `filter` runs: queue its message
/// through admission (`admission::admit`), or, when its machine's `queue` is full, print
/// that it was skipped and queue nothing. Returns those that fired, queued or skipped;
/// `what` names them in the output.
pub(crate) fn fire_cron_jobs(
    project_root: &Path,
    filter: &MachineFilter,
    machines: &BTreeMap<String, LoadedMachine>,
    what: &str,
    mut fires: impl FnMut(&cron::CronFile) -> bool,
) -> Vec<cron::CronFile> {
    let cron_files = match cron::scan_cron_files(project_root) {
        Ok(files) => files,
        Err(e) => {
            notice(format!("decree daemon: error scanning cron: {e}"));
            return Vec::new();
        }
    };

    let decree_dir = project_root.join(layout::DECREE_DIR);
    let mut fired = Vec::new();
    for cf in cron_files {
        if !filter.runs(cf.message.machine()) || !fires(&cf) {
            continue;
        }
        let mut msg = cron::cron_to_inbox_message(&cf);
        match admission::admit(&decree_dir, machines, &mut msg) {
            Ok(Admission::Queued(id)) => {
                line(format!("decree daemon: {what}: {} -> {id}.md", cf.filename));
                fired.push(cf);
            }
            Ok(Admission::Duplicate(id)) => {
                line(format!(
                    "decree daemon: {what}: {}: its idempotency_key was queued as {id}; skipped",
                    cf.filename
                ));
                fired.push(cf);
            }
            Ok(Admission::Full { machine, .. }) => {
                notice(format!(
                    "decree daemon: cron {}: machine `{machine}`'s queue is full; skipped",
                    cf.filename
                ));
                fired.push(cf);
            }
            Err(e) => {
                notice(format!(
                    "decree daemon: failed to write cron message for {}: {e}",
                    cf.filename
                ));
            }
        }
    }
    fired
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup_decree_dir(dir: &TempDir) {
        let decree = dir.path().join(".decree");
        std::fs::create_dir_all(decree.join("inbox")).unwrap();
        std::fs::create_dir_all(decree.join("machines/develop/cron")).unwrap();
    }

    #[test]
    fn test_fire_due_cron_jobs() {
        let dir = TempDir::new().unwrap();
        setup_decree_dir(&dir);

        // Write a cron file that fires every minute
        std::fs::write(
            dir.path()
                .join(".decree/machines/develop/cron/every-minute.md"),
            "---\ncron: \"* * * * *\"\nmachine: develop\n---\nMinutely task.\n",
        )
        .unwrap();

        let mut tracker = CronTracker::new();
        fire_due_cron_jobs(
            dir.path(),
            &mut tracker,
            &MachineFilter::All,
            &BTreeMap::new(),
        );

        // Should have created an inbox message
        let inbox_files =
            crate::commands::check::md_files(&dir.path().join(".decree/inbox")).unwrap();
        assert_eq!(inbox_files.len(), 1);

        // Verify the inbox message content
        let content =
            std::fs::read_to_string(dir.path().join(".decree/inbox").join(&inbox_files[0]))
                .unwrap();
        let id = inbox_files[0].strip_suffix(".md").unwrap();
        assert_eq!(
            content,
            format!("---\nid: {id}\nmachine: develop\ntrigger: cron\n---\nMinutely task.\n")
        );
        // cron field should NOT be present as a standalone YAML key
        assert!(!content.lines().any(|l| l.starts_with("cron:")));

        // Second fire within same minute should not create duplicate
        fire_due_cron_jobs(
            dir.path(),
            &mut tracker,
            &MachineFilter::All,
            &BTreeMap::new(),
        );
        let inbox_files2 =
            crate::commands::check::md_files(&dir.path().join(".decree/inbox")).unwrap();
        assert_eq!(inbox_files2.len(), 1); // Still just one
    }

    #[test]
    fn test_fire_due_cron_jobs_reads_crlf_files() {
        let dir = TempDir::new().unwrap();
        setup_decree_dir(&dir);
        std::fs::write(
            dir.path()
                .join(".decree/machines/develop/cron/every-minute.md"),
            "---\r\ncron: \"* * * * *\"\r\nmachine: develop\r\n---\r\nMinutely task.\r\n",
        )
        .unwrap();
        fire_due_cron_jobs(
            dir.path(),
            &mut CronTracker::new(),
            &MachineFilter::All,
            &BTreeMap::new(),
        );
        let inbox_files =
            crate::commands::check::md_files(&dir.path().join(".decree/inbox")).unwrap();
        assert_eq!(inbox_files.len(), 1);
        let content =
            std::fs::read_to_string(dir.path().join(".decree/inbox").join(&inbox_files[0]))
                .unwrap();
        assert!(
            content.ends_with("trigger: cron\n---\nMinutely task.\r\n"),
            "{content}"
        );
    }

    /// A cron file firing into a full queue queues nothing and is marked fired, so it is
    /// skipped once per firing; the next firing, once the queue drained, is queued.
    #[test]
    fn a_cron_file_skips_a_full_queue_and_the_next_firing_is_queued() {
        let dir = TempDir::new().unwrap();
        setup_decree_dir(&dir);
        let decree = dir.path().join(".decree");
        let machine = "name: develop\ndescription: d\nqueue: 1\ninitial: a\nstates:\n  \
                       a: { invoke: x, transitions: { done: done } }\n  done: { final: true }\n  \
                       failed: { final: true }\n";
        let mut machines = BTreeMap::new();
        machines.insert(
            "develop".to_string(),
            crate::machine::load_machine_text("develop", machine).unwrap(),
        );
        std::fs::write(
            decree.join("machines/develop/cron/every-minute.md"),
            "---\ncron: \"* * * * *\"\nmachine: develop\n---\nMinutely task.\n",
        )
        .unwrap();
        let inbox = decree.join("inbox");
        std::fs::write(inbox.join("waiting.md"), "---\nmachine: develop\n---\n").unwrap();
        let inbox_files = || crate::commands::check::md_files(&inbox).unwrap();

        let mut tracker = CronTracker::new();
        let fired = fire_cron_jobs(
            dir.path(),
            &MachineFilter::All,
            &machines,
            "cron fired",
            |cf| tracker.is_due(cf),
        );
        assert_eq!(fired.len(), 1, "a skip is a firing");
        assert_eq!(inbox_files(), ["waiting.md"]);
        for cf in &fired {
            tracker.mark_fired(cf);
        }
        // The same minute: not due again, so the skip is not repeated.
        fire_due_cron_jobs(dir.path(), &mut tracker, &MachineFilter::All, &machines);
        assert_eq!(inbox_files(), ["waiting.md"]);

        // The queue drains; the next firing (a new minute: a fresh tracker) is queued.
        std::fs::remove_file(inbox.join("waiting.md")).unwrap();
        fire_due_cron_jobs(
            dir.path(),
            &mut CronTracker::new(),
            &MachineFilter::All,
            &machines,
        );
        assert_eq!(inbox_files().len(), 1);
    }
}
