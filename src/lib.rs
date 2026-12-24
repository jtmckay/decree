pub(crate) mod admission;
pub(crate) mod attention;
pub(crate) mod cli;
pub(crate) mod commands;
pub(crate) mod cond;
pub(crate) mod console;
pub(crate) mod cron;
pub(crate) mod daemons;
pub(crate) mod dotenv;
pub(crate) mod duration;
pub(crate) mod error;
pub(crate) mod events;
pub(crate) mod filesystem;
pub(crate) mod filter;
pub(crate) mod graph;
pub(crate) mod idempotency;
pub(crate) mod interpreter;
pub(crate) mod layout;
pub(crate) mod machine;
pub(crate) mod message;
pub(crate) mod official;
pub(crate) mod open;
pub(crate) mod plugin;
pub(crate) mod reaper;
pub(crate) mod reply;
pub(crate) mod runtime;
pub(crate) mod slots;
pub(crate) mod socket;
pub(crate) mod stream;
pub(crate) mod trace;

use clap::Parser;
use cli::{Cli, Command};
use colored::Colorize;
use error::{DecreeError, EXIT_SUCCESS};

/// Parse the command line, run the command and return the process exit code.
/// This is the crate's only public item; `src/main.rs` calls it.
pub fn run() -> i32 {
    let cli = Cli::parse();

    // `colored` already honours NO_COLOR, CLICOLOR and TTY detection; the flag overrides it.
    if cli.no_color {
        colored::control::set_override(false);
    }

    match dispatch(cli.command) {
        Ok(()) => EXIT_SUCCESS,
        Err(e) => {
            eprintln!("{}: {e}", "error".red());
            e.exit_code()
        }
    }
}

fn dispatch(command: Option<Command>) -> Result<(), DecreeError> {
    let root = error::require_project_root;
    // Bare `decree` prints the synopsis and touches nothing; every command but `init`, `upgrade`
    // and `help` needs a project.
    let Some(command) = command else {
        return commands::synopsis();
    };
    match command {
        Command::Init { ai, permissions } => commands::init::run(ai, permissions),
        Command::Help => commands::help(),
        Command::Upgrade { yes, format } => commands::upgrade::run(yes, format),
        Command::New { name, format } => commands::new::run(&root()?, &name, format),
        Command::Run {
            machine,
            text,
            params,
        } => {
            // As for `daemon`, below.
            if let Some(code) = reaper::split()? {
                std::process::exit(code);
            }
            commands::run::run(&root()?, &machine, text.as_deref(), &params)
        }
        Command::Check { format } => commands::check::run(&root()?, format),
        Command::Graph { format } => commands::graph::run(&root()?, format),
        Command::Emit {
            machine,
            params,
            idempotency_key,
            format,
        } => {
            let root = root()?;
            waking(
                &root,
                commands::emit::run(
                    &root,
                    machine.as_deref(),
                    &params,
                    idempotency_key.as_deref(),
                    format,
                ),
            )
        }
        Command::Reply {
            target,
            event,
            note,
            format,
        } => {
            let root = root()?;
            let result = commands::reply::run(&root, &target, &event, note.as_deref(), format);
            waking(&root, result)
        }
        Command::Daemon {
            once,
            interval,
            quiet,
            machines,
            exclude_machines,
        } => {
            // Before any thread starts: as a container's first process, only this one's child
            // goes on.
            if let Some(code) = reaper::split()? {
                std::process::exit(code);
            }
            let select = filter::Select::new(machines, exclude_machines);
            if once {
                commands::process::run(&root()?, quiet, &select)
            } else {
                commands::daemon::run(&root()?, interval, quiet, &select)
            }
        }
        Command::List { format } => commands::plugin::list(&root()?, format),
        Command::Export {
            name,
            dry_run,
            format,
        } => match name {
            Some(name) => commands::plugin::export(&root()?, &name, format),
            None => commands::plugin::export_edited(&root()?, dry_run, format),
        },
        Command::Install {
            sources,
            update,
            cron,
            format,
        } => {
            if update {
                commands::plugin::update(&root()?, &sources, format)
            } else {
                commands::plugin::install(&root()?, &sources, cron, format)
            }
        }
        Command::Retry { id, state, format } => {
            let root = root()?;
            waking(
                &root,
                commands::retry::run(&root, &id, state.as_deref(), format),
            )
        }
        Command::Cancel { id, note, format } => {
            let root = root()?;
            waking(
                &root,
                commands::cancel::run(&root, &id, note.as_deref(), format),
            )
        }
        Command::Dismiss {
            ids,
            failed: _,
            machines,
            note,
            format,
        } => {
            let root = root()?;
            waking(
                &root,
                commands::dismiss::run(&root, &ids, &machines, note.as_deref(), format),
            )
        }
        Command::Pause { note, format } => {
            let root = root()?;
            waking(
                &root,
                commands::pause::pause(&root, note.as_deref(), format),
            )
        }
        Command::Resume { format } => {
            let root = root()?;
            waking(&root, commands::pause::resume(&root, format))
        }
        Command::Tail { id } => commands::tail::run(&root()?, id.as_deref()),
        Command::Status {
            id,
            cron,
            all,
            format,
        } => {
            let cwd = std::env::current_dir()?;
            let root = error::find_project_root();
            commands::status::run_from(&cwd, root, id.as_deref(), cron, all, format)
        }
    }
}

/// `result`, after a command that wrote succeeded: wake a daemon listening on the project's
/// socket, so it looks now, not at its next poll (`socket::wake`).
fn waking(root: &std::path::Path, result: Result<(), DecreeError>) -> Result<(), DecreeError> {
    if result.is_ok() {
        socket::wake(root);
    }
    result
}
