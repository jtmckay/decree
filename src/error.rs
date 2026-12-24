use std::path::PathBuf;

use crate::layout::DECREE_DIR;

/// Exit codes (docs/reference/cli.md).
pub const EXIT_SUCCESS: i32 = 0;
const EXIT_FAILURE: i32 = 1;
const EXIT_USAGE: i32 = 2;
/// sysexits.h `EX_TEMPFAIL`: a machine's queue is full, or another daemon runs these machines;
/// try again later (docs/reference/cli.md).
pub const EXIT_TEMPFAIL: i32 = 75;
/// SIGINT or SIGTERM stopped the run (docs/reference/cli.md).
const EXIT_INTERRUPTED: i32 = 130;

/// All error variants for the decree application.
#[derive(Debug, thiserror::Error)]
pub enum DecreeError {
    #[error("message not found: {0}")]
    MessageNotFound(String),

    #[error("not inside a decree project (run `decree init` first)")]
    NoProject,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("yaml error: {0}")]
    Yaml(#[from] serde_norway::Error),

    #[error(transparent)]
    Message(#[from] crate::message::MessageError),

    #[error(transparent)]
    Interpreter(#[from] crate::interpreter::InterpreterError),

    #[error(".decree/ already exists; decree init does not touch an existing project")]
    AlreadyInitialized,

    /// SIGINT or SIGTERM stopped `process`; the current run is `interrupted`.
    #[error("interrupted")]
    Interrupted,

    /// A new message for a machine whose `queue` is full (`crate::admission`): nothing was
    /// queued, and the same message may be sent again later (exit 75, `EX_TEMPFAIL`).
    #[error("machine `{machine}`'s queue is full ({waiting} waiting); try again later")]
    QueueFull {
        machine: String,
        waiting: usize,
        /// The machine's `queue`.
        bound: usize,
    },

    /// A daemon start whose machines a running daemon already runs (`crate::daemons`): nothing
    /// was done (exit 75, `EX_TEMPFAIL`). Programs that start one match the text's first words.
    #[error(
        "another daemon owns this project: {}it runs {theirs}, and this one would run {ours}. \
         Stop it, or give each its own machines with --machine (docs/reference/cli.md, Several \
         processes)",
        .pid.map_or(String::new(), |pid| format!("pid {pid}; "))
    )]
    DaemonRunning {
        pid: Option<u64>,
        theirs: String,
        ours: String,
    },

    /// A command line that cannot run, as clap's own usage errors (exit 2).
    #[error("{0}")]
    Usage(String),

    #[error("{0}")]
    Other(String),
}

impl DecreeError {
    /// Map error to the appropriate exit code.
    pub fn exit_code(&self) -> i32 {
        match self {
            DecreeError::AlreadyInitialized | DecreeError::Usage(_) => EXIT_USAGE,
            DecreeError::Interrupted => EXIT_INTERRUPTED,
            DecreeError::QueueFull { .. } | DecreeError::DaemonRunning { .. } => EXIT_TEMPFAIL,
            _ => EXIT_FAILURE,
        }
    }
}

/// Find the project root by searching upward for `.decree/`.
pub fn find_project_root() -> Option<PathBuf> {
    let mut dir = std::env::current_dir().ok()?;
    loop {
        if dir.join(DECREE_DIR).is_dir() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Require that we're inside a decree project, returning the root path.
pub fn require_project_root() -> Result<PathBuf, DecreeError> {
    find_project_root().ok_or(DecreeError::NoProject)
}
