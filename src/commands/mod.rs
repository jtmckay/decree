pub mod cancel;
pub mod check;
pub mod daemon;
pub mod dismiss;
pub mod emit;
pub mod graph;
pub mod init;
pub mod new;
pub mod pause;
pub mod plugin;
pub mod process;
pub mod reply;
pub(crate) mod report;
pub mod retry;
pub mod run;
pub mod schema;
pub mod status;
pub mod tail;
pub mod upgrade;

use crate::error::DecreeError;

/// Bare `decree`: the quick start in short, `src/templates/synopsis.md` as it is
/// (docs/reference/cli.md). Reads, writes and runs nothing.
pub fn synopsis() -> Result<(), DecreeError> {
    print!("{}", include_str!("../templates/synopsis.md"));
    Ok(())
}

pub fn help() -> Result<(), DecreeError> {
    print!("{}", include_str!("../templates/help.txt"));
    Ok(())
}

/// Print `value` as one JSON document on stdout (docs/reference/cli.md, Machine-readable
/// output).
pub(crate) fn print_json(value: &serde_json::Value) -> Result<(), DecreeError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| DecreeError::Other(format!("cannot write JSON: {e}")))?;
    println!("{text}");
    Ok(())
}
