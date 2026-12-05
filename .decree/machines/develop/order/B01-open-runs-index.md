---
machine: develop
---
# B01: An index of open runs, so a pass costs what is open, not every run ever made

## Overview

Every daemon pass looks over every run folder: `Pipeline::pending` (`src/commands/process.rs`) lists `runs/` with `message::run_ids` and reads each run's status, and the timer and timeout checks (`reply::next_timer`, the delivery of passed deadlines) do the same. A finished run costs one small read (messages.md, Run status), but the cost of a pass still grows with every run the project has ever made, until `decree_prune` removes some. The orders after this one (B02–B05) let a daemon be woken the moment a message arrives and push its events to a client. Both need a pass to cost what is open now, not the project's history.

`.decree/attention/` is not that index. It holds the runs that need a person, its files can hold machine slots, and people delete them. A run waiting on a timer or a child run does not belong there, and a file there that holds by accident stops the queue.

## Outcome

- **`.decree/open/<id>`**: one empty file per run that has not finished, named by the run id. Like `.decree/attention/`, decree writes and deletes it as the run's status changes, never by rescanning during a pass:
  - written when a run folder is created (an inbox message claimed, an order file or emitted message given its root run folder, a child run started, a reply's rejection run);
  - deleted when the run appends `run_finished` (a final state, `decree cancel`);
  - written again when `decree retry` makes a finished run `pending`;
  - deleted when a run folder is removed (`decree_prune`, or anything else decree does that removes one).
  Put the writes and deletes beside the existing `attention::record` / `attention::release` / `attention::remove` calls where they fit, through one module (`src/open.rs` or similar), so there is one writer.
- **Every per-pass loop over runs reads `open/`**, not `runs/`: `pending`, the reply timer and timeout checks, and anything else the daemon or `daemon --once` repeats each pass. A name in `open/` whose run folder is gone is deleted and skipped. A run that `open/` says is open but whose log ends in `run_finished` is treated as finished, and its file deleted.
- **Each daemon start reconciles the index with `runs/`** once, in `recover`, which already looks over every run then: it writes the file of each unfinished run that has none and deletes each file of a run that is finished or gone. So a project made by 0.6, a deleted `open/`, or a crash between a status change and its index write all come right at the next start. This is a reconcile of derived state, as the `message.md` mirror is repaired from the log, not a migration step.
- `decree status` (no id), `decree tail` and `decree_prune` may still list `runs/`: they look at history, not only open runs.
- `open/` is derived from `events.jsonl` (the source of truth, messages.md Source of truth). The docs say so, and that deleting it is safe.
- A 0.6 daemon sharing the project with a newer one does not write `open/`, so runs it starts are seen by the newer one only after the newer one's next start. The docs (cli.md, Several processes) say every daemon of one project should run the same decree version.
- `src/templates/gitignore` ignores `open/`, as it does `runs/` and `attention/`. Projects that already have a `.decree/.gitignore` get it through whatever path `decree upgrade` uses for template changes; if there is none, say in the CHANGELOG that the line should be added.

## Constraints

- No new dependency. No change to `events.jsonl`, `message.md`, attention files or their schemas.
- The status of a run is still derived from its log, never from `open/`: the index only narrows which runs a pass reads.
- Only this order's scope.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation:
  - `docs/reference/messages.md`: a short section on `.decree/open/` beside Run status (what it holds, who writes it, that it is derived and safe to delete);
  - `docs/reference/cli.md`: the daemon start step that reconciles it;
  - the project layout wherever the docs list `.decree/`'s folders;
  - CHANGELOG `[Unreleased]` under Changed (passes read only open runs);
  - `docs/decisions.md` gets a decision: why a separate index and not `attention/`, and that it is a reconciled index derived from the log (prior art: a database's secondary index, Maildir's `new/` and `cur/` split by state).
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** a message claimed from `inbox/`
  **When** its run starts
  **Then** `.decree/open/<id>` exists, and it is deleted when the run appends `run_finished`

- **Given** a run that waits for a reply, and a run that waits for a child run
  **When** each is waiting
  **Then** each has its file in `open/`, and neither has a holding attention file because of it

- **Given** a finished run
  **When** `decree retry <id>` makes it `pending`
  **Then** its file is in `open/` again, and the next pass continues it

- **Given** a project with 1000 finished runs and one `pending` run
  **When** a daemon pass looks for `pending` runs
  **Then** it reads the events of only the open run (a test that counts the runs read, or an equivalent observable)

- **Given** a project made by 0.6 with no `open/`, or one whose `open/` was deleted, or one with a stale file for a finished run
  **When** `decree daemon --once` starts
  **Then** `open/` names exactly the unfinished runs, and the `pending` run is continued

- **Given** `decree_prune` removes finished runs
  **When** it runs
  **Then** no file in `open/` names a run folder that no longer exists
