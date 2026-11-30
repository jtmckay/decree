use crate::error::DecreeError;
use crate::layout;
use crate::message::Message;
#[cfg(test)]
use chrono::Utc;
use chrono::{DateTime, Local, TimeZone, Timelike};
use serde_norway::{Mapping, Value};
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;

/// A parsed cron file from `.decree/machines/<machine>/cron/`.
#[derive(Debug, Clone)]
pub struct CronFile {
    /// `<machine>/<file>.md`: the machine whose folder holds it, and its file name.
    pub filename: String,
    /// Raw cron expression as written in the frontmatter (e.g., `*/15 * * * *`).
    pub cron_expr: String,
    /// When it fires.
    pub when: When,
    /// The file as a message, parsed as every other message is (docs/reference/messages.md,
    /// Parsing and writing).
    pub message: Message,
}

impl CronFile {
    /// The machine its messages name: frontmatter `machine`, else the machine whose folder
    /// holds it.
    pub fn machine(&self) -> Option<&str> {
        self.message.machine()
    }
}

/// Vixie cron's `@reboot`: fire once when the cron daemon starts (`decree daemon`).
pub const REBOOT: &str = "@reboot";

/// When a cron file fires: on a schedule, or once each time `decree daemon` starts.
#[derive(Debug, Clone)]
pub enum When {
    Schedule(Box<cron::Schedule>),
    DaemonStart,
}

/// Parse a `cron:` value: `@reboot`, or a schedule ([`parse_schedule`]).
pub fn parse_when(cron_expr: &str) -> Result<When, cron::error::Error> {
    if cron_expr.trim() == REBOOT {
        return Ok(When::DaemonStart);
    }
    parse_schedule(cron_expr).map(|s| When::Schedule(Box::new(s)))
}

/// Every valid cron file, `machines/*/cron/*.md`, sorted by machine, then file name.
pub fn scan_cron_files(project_root: &Path) -> Result<Vec<CronFile>, DecreeError> {
    let decree_dir = project_root.join(layout::DECREE_DIR);
    let mut cron_files = Vec::new();
    for (owner, file) in file_names(&decree_dir)? {
        let path = layout::machine_dir(&decree_dir, &owner)
            .join(layout::CRON_DIR)
            .join(&file);
        let content = std::fs::read_to_string(&path)?;
        // A file with no or an invalid `cron:` is skipped here; `decree check` reports it (M3).
        if let Ok(cf) = parse_cron_file(&owner, &file, &content) {
            cron_files.push(cf);
        }
    }
    Ok(cron_files)
}

/// Every cron file, as (the machine whose folder holds it, its file name), sorted: each
/// `*.md` in `machines/<machine>/cron/` (docs/reference/messages.md, Cron files). A file
/// whose name starts with `.`, and a folder inside `cron/`, are not read.
pub fn file_names(decree_dir: &Path) -> std::io::Result<Vec<(String, String)>> {
    let is_md = |p: &Path| p.is_file() && p.extension().is_some_and(|ext| ext == "md");
    let mut out = Vec::new();
    let machines = decree_dir.join(layout::MACHINES_DIR);
    if !machines.is_dir() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(&machines)? {
        let entry = entry?;
        let Ok(owner) = entry.file_name().into_string() else {
            continue;
        };
        let dir = entry.path().join(layout::CRON_DIR);
        if owner.starts_with('.') || !dir.is_dir() {
            continue;
        }
        for inner in std::fs::read_dir(&dir)? {
            let inner = inner?;
            if let Ok(file) = inner.file_name().into_string() {
                if !file.starts_with('.') && is_md(&inner.path()) {
                    out.push((owner.clone(), file));
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Give a cron file in `machines/<owner>/cron/` its owner as `machine` when it names none
/// (docs/reference/messages.md, Cron files).
pub fn default_machine(message: &mut Message, owner: &str) {
    if !message.frontmatter.contains_key("machine") {
        message.set("machine", owner);
    }
}

/// Parse one cron file of machine `owner`'s folder from its file name and content.
fn parse_cron_file(owner: &str, file: &str, content: &str) -> Result<CronFile, DecreeError> {
    let filename = format!("{owner}/{file}");
    let mut message = Message::parse(content)
        .map_err(|(line, e)| DecreeError::Other(format!("{filename}: line {line}: {e}")))?;
    default_machine(&mut message, owner);
    let cron_expr = message
        .text("cron")
        .ok_or_else(|| DecreeError::Other(format!("no cron field in {filename}")))?
        .to_string();
    let when = parse_when(&cron_expr)
        .map_err(|e| DecreeError::Other(format!("invalid cron expression in {filename}: {e}")))?;
    Ok(CronFile {
        filename,
        cron_expr,
        when,
        message,
    })
}

/// Parse a cron expression. Standard 5-field cron is accepted: the cron crate expects 6 or 7
/// fields (seconds included), so a 5-field expression gets a "0" seconds prefix.
fn parse_schedule(cron_expr: &str) -> Result<cron::Schedule, cron::error::Error> {
    let fields_count = cron_expr.split_whitespace().count();
    let schedule_expr = if fields_count == 5 {
        format!("0 {cron_expr}")
    } else {
        cron_expr.to_string()
    };
    cron::Schedule::from_str(&schedule_expr)
}

/// Tracker for preventing duplicate firings within the same minute.
#[derive(Debug, Default)]
pub struct CronTracker {
    /// Maps cron filename to the last minute string it fired (e.g., "202603041530").
    last_fire: HashMap<String, String>,
}

impl CronTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a cron file is due now and has not fired this minute: its schedule includes
    /// the current minute in the daemon's local time zone (`TZ`, else the system's), as
    /// Vixie cron reads a crontab. A `@reboot` file is never due: it fires only when the
    /// daemon starts.
    pub fn is_due(&self, cron_file: &CronFile) -> bool {
        self.is_due_at(cron_file, &Local::now())
    }

    /// `is_due` at `now`, in `now`'s time zone. The minute matches when the schedule
    /// includes its start: a file fires during the minute it names, never before it.
    fn is_due_at<Z: TimeZone>(&self, cron_file: &CronFile, now: &DateTime<Z>) -> bool
    where
        Z::Offset: std::fmt::Display,
    {
        let When::Schedule(schedule) = &cron_file.when else {
            return false;
        };
        if self.last_fire.get(&cron_file.filename) == Some(&minute_key(now)) {
            return false;
        }
        now.with_second(0)
            .and_then(|t| t.with_nanosecond(0))
            .is_some_and(|minute| schedule.includes(minute))
    }

    /// Record that a cron file has fired this minute.
    pub fn mark_fired(&mut self, cron_file: &CronFile) {
        self.last_fire
            .insert(cron_file.filename.clone(), minute_key(&Local::now()));
    }
}

/// The minute `t` falls in, in its own time zone ("202603041530"). A local time that
/// occurs twice (the hour repeated when daylight saving time ends) has one key, so a file
/// that names it fires once.
fn minute_key<Z: TimeZone>(t: &DateTime<Z>) -> String
where
    Z::Offset: std::fmt::Display,
{
    t.format("%Y%m%d%H%M").to_string()
}

/// The message a fired cron job queues: the cron file's keys in the order written, without
/// `cron` (and any `trigger`), then `trigger: cron`; and its body.
/// `message::queue` writes it to `inbox/` and gives it its `id`.
pub fn cron_to_inbox_message(cron_file: &CronFile) -> Message {
    let source = &cron_file.message;
    let mut frontmatter = Mapping::new();
    for (key, value) in &source.frontmatter {
        match key.as_str() {
            Some("cron" | "trigger") => {}
            _ => {
                frontmatter.insert(key.clone(), value.clone());
            }
        }
    }
    frontmatter.insert("trigger".into(), Value::from("cron"));
    let mut message = Message::new(source.body.as_str());
    message.frontmatter = frontmatter;
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup_decree_dir(dir: &TempDir) {
        let decree = dir.path().join(".decree");
        std::fs::create_dir_all(decree.join("machines/m/cron")).unwrap();
        std::fs::create_dir_all(decree.join("inbox")).unwrap();
        std::fs::create_dir_all(decree.join("runs")).unwrap();
    }

    #[test]
    fn test_parse_cron_file_basic() {
        let content = "---\ncron: \"0 * * * *\"\nmachine: develop\n---\nRun hourly task.\n";
        let cf = parse_cron_file("develop", "hourly-task.md", content).unwrap();
        assert_eq!(cf.filename, "develop/hourly-task.md");
        assert_eq!(cf.machine(), Some("develop"));
        assert_eq!(cf.message.body, "Run hourly task.\n");
    }

    #[test]
    fn test_parse_cron_file_no_machine() {
        let content = "---\ncron: \"*/15 * * * *\"\n---\nEvery 15 minutes.\n";
        let cf = parse_cron_file("develop", "frequent.md", content).unwrap();
        assert_eq!(cf.machine(), Some("develop"), "the folder's machine");
    }

    #[test]
    fn test_parse_cron_file_crlf() {
        let content = "---\r\ncron: \"0 * * * *\"\r\nmachine: develop\r\n---\r\nBody.\r\n";
        let cf = parse_cron_file("develop", "crlf.md", content).unwrap();
        assert_eq!(cf.cron_expr, "0 * * * *");
        assert_eq!(cf.machine(), Some("develop"));
        assert_eq!(cf.message.body, "Body.\r\n");
    }

    #[test]
    fn test_inbox_message_keeps_key_order_and_drops_cron() {
        let content = "---\nzeta: 1\ncron: \"0 9 * * *\"\nmachine: develop\ntrigger: manual\nalpha: [a, b]\n---\nDaily task.\n";
        let cf = parse_cron_file("develop", "daily.md", content).unwrap();
        let msg = cron_to_inbox_message(&cf);
        assert_eq!(
            String::from_utf8(msg.to_bytes()).unwrap(),
            "---\nzeta: 1\nmachine: develop\nalpha:\n- a\n- b\ntrigger: cron\n---\nDaily task.\n"
        );
    }

    #[test]
    fn test_parse_cron_file_no_cron_field() {
        let content = "---\nmachine: develop\n---\nBody.\n";
        let result = parse_cron_file("develop", "test.md", content);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_cron_file_invalid_expression() {
        let content = "---\ncron: \"invalid cron\"\n---\nBody.\n";
        let result = parse_cron_file("develop", "test.md", content);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_cron_file_no_frontmatter() {
        let content = "Just plain text.\n";
        let result = parse_cron_file("develop", "test.md", content);
        assert!(result.is_err());
    }

    #[test]
    fn test_scan_cron_files_empty() {
        let dir = TempDir::new().unwrap();
        setup_decree_dir(&dir);
        let files = scan_cron_files(dir.path()).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn test_scan_cron_files_no_dir() {
        let dir = TempDir::new().unwrap();
        let files = scan_cron_files(dir.path()).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn test_scan_cron_files_sorted() {
        let dir = TempDir::new().unwrap();
        setup_decree_dir(&dir);
        let cron_dir = dir.path().join(".decree/machines/m/cron");

        std::fs::write(
            cron_dir.join("beta.md"),
            "---\ncron: \"0 * * * *\"\n---\nBeta.\n",
        )
        .unwrap();
        std::fs::write(
            cron_dir.join("alpha.md"),
            "---\ncron: \"0 * * * *\"\n---\nAlpha.\n",
        )
        .unwrap();
        // Non-md files should be excluded
        std::fs::write(cron_dir.join("notes.txt"), "not cron").unwrap();

        let files = scan_cron_files(dir.path()).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].filename, "m/alpha.md");
        assert_eq!(files[1].filename, "m/beta.md");
    }

    #[test]
    fn test_scan_cron_files_skips_invalid() {
        let dir = TempDir::new().unwrap();
        setup_decree_dir(&dir);
        let cron_dir = dir.path().join(".decree/machines/m/cron");

        std::fs::write(
            cron_dir.join("valid.md"),
            "---\ncron: \"0 * * * *\"\n---\nValid.\n",
        )
        .unwrap();
        std::fs::write(
            cron_dir.join("invalid.md"),
            "---\ncron: \"bad expression\"\n---\nInvalid.\n",
        )
        .unwrap();
        std::fs::write(
            cron_dir.join("no-cron.md"),
            "---\nmachine: develop\n---\nNo cron.\n",
        )
        .unwrap();

        let files = scan_cron_files(dir.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "m/valid.md");
    }

    #[test]
    fn test_cron_tracker_prevents_duplicate() {
        let content = "---\ncron: \"* * * * *\"\n---\nBody.\n";
        let cf = parse_cron_file("develop", "test.md", content).unwrap();

        let mut tracker = CronTracker::new();

        // First check: is_due should return true (every minute matches)
        assert!(tracker.is_due(&cf));

        // Mark as fired
        tracker.mark_fired(&cf);

        // Second check within same minute: should return false
        assert!(!tracker.is_due(&cf));
    }

    /// A schedule is read in the daemon's time zone, and a file fires during the minute it
    /// names, not the minute before.
    #[test]
    fn test_due_in_the_minute_it_names_in_the_local_time_zone() {
        use chrono::FixedOffset;
        let cf =
            parse_cron_file("develop", "nine.md", "---\ncron: \"0 9 * * *\"\n---\nB.\n").unwrap();
        let tracker = CronTracker::new();
        let plus_two = FixedOffset::east_opt(2 * 3600).unwrap();
        let at = |h, m, s| plus_two.with_ymd_and_hms(2026, 11, 30, h, m, s).unwrap();
        assert!(tracker.is_due_at(&cf, &at(9, 0, 0)));
        assert!(tracker.is_due_at(&cf, &at(9, 0, 59)));
        assert!(
            !tracker.is_due_at(&cf, &at(8, 59, 30)),
            "fires a minute early"
        );
        assert!(!tracker.is_due_at(&cf, &at(9, 1, 0)));
        // 09:00 UTC is 11:00 here: not due.
        assert!(!tracker.is_due_at(&cf, &at(11, 0, 0)));
    }

    #[test]
    fn test_cron_to_inbox_message() {
        let content = "---\ncron: \"0 * * * *\"\nmachine: develop\npriority: high\ntrigger: x\n---\nHourly maintenance.\n";
        let cf = parse_cron_file("develop", "hourly-maintenance.md", content).unwrap();
        let msg = cron_to_inbox_message(&cf);
        assert_eq!(
            String::from_utf8(msg.to_bytes()).unwrap(),
            "---\nmachine: develop\npriority: high\ntrigger: cron\n---\nHourly maintenance.\n"
        );
    }

    #[test]
    fn test_cron_to_inbox_message_without_machine_names_the_folders_machine() {
        let cf = parse_cron_file(
            "develop",
            "task.md",
            "---\ncron: \"0 * * * *\"\n---\nTask.\n",
        )
        .unwrap();
        let msg = cron_to_inbox_message(&cf);
        assert_eq!(msg.text("machine"), Some("develop"));
        assert_eq!(msg.text("trigger"), Some("cron"));
    }

    fn next(cf: &CronFile) -> bool {
        match &cf.when {
            When::Schedule(s) => s.upcoming(Utc).next().is_some(),
            When::DaemonStart => false,
        }
    }

    #[test]
    fn test_reboot_fires_at_daemon_start_only() {
        let cf = parse_cron_file(
            "boot",
            "boot.md",
            "---\ncron: \"@reboot\"\nmachine: boot\n---\nWarm up.\n",
        )
        .unwrap();
        assert!(matches!(cf.when, When::DaemonStart));
        assert_eq!(cf.cron_expr, "@reboot");
        assert!(!CronTracker::new().is_due(&cf));
        let msg = cron_to_inbox_message(&cf);
        assert_eq!(
            String::from_utf8(msg.to_bytes()).unwrap(),
            "---\nmachine: boot\ntrigger: cron\n---\nWarm up.\n"
        );
    }

    #[test]
    fn test_parse_when_only_reboot_is_new() {
        assert!(matches!(parse_when("@reboot"), Ok(When::DaemonStart)));
        assert!(matches!(parse_when("0 * * * *"), Ok(When::Schedule(_))));
        assert!(parse_when("@daemon").is_err());
        assert!(parse_when("@reboot 0").is_err());
    }

    #[test]
    fn test_various_cron_expressions() {
        // Every minute
        let cf = parse_cron_file("develop", "t.md", "---\ncron: \"* * * * *\"\n---\n").unwrap();
        assert!(next(&cf));

        // Every hour
        let cf = parse_cron_file("develop", "t.md", "---\ncron: \"0 * * * *\"\n---\n").unwrap();
        assert!(next(&cf));

        // Daily at 9am
        let cf = parse_cron_file("develop", "t.md", "---\ncron: \"0 9 * * *\"\n---\n").unwrap();
        assert!(next(&cf));

        // Weekdays at 9am
        let cf = parse_cron_file("develop", "t.md", "---\ncron: \"0 9 * * 1-5\"\n---\n").unwrap();
        assert!(next(&cf));

        // Every 15 minutes
        let cf = parse_cron_file("develop", "t.md", "---\ncron: \"*/15 * * * *\"\n---\n").unwrap();
        assert!(next(&cf));
    }
}
