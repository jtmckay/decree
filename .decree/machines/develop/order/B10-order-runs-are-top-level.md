---
machine: develop
---
# B10: Each order file runs as its own top-level run

## Overview

The official `decree_order` runs every order file as a child of one long `decree_order` run (`run: invoke: machine: { message: next.md }`). 0.6.1 gave each child its own root folder (`DECREE_ROOT_RUN_DIR`), but the parent link stays, and with it:

- A failed order file fails the `decree_order` run too, and leaves two attention files for one problem. Retrying the order file's run never continues the `decree_order` run, so its notice stays, and a queue runner that stops on any attention file (this repository's `run-queue.sh`) stops on it.
- `decree status` shows every order file's run under one parent that ran for hours, not as the separate pieces of work they are.

An order file is a piece of work like any message: it should be a top-level run, as a message queued with `decree emit` is, and `decree_order` should only decide what runs next and record what finished.

Prior art: Kubernetes Jobs created by a CronJob are independent objects the controller watches, not children whose failure fails the controller; database migration tools (Flyway, Rails) record each applied migration and stop at the first failed one, which the next run tries again.

## Outcome

- **`decree_order` queues each order file with `decree emit`**, not as a child: the run has no `parent`, its message keeps `order: <machine>/<file>`, and it is its own root (as today). Give the emit an `idempotency_key` (B07) of `order:<machine>/<file>:<sha256 of the file>`, so an emit repeated after a crash returns the same run.
- **It records which run each file got**, `<machine>/<file> <sha256> <run id>`, in a state file that git ignores (not `*.git.*`), declared in `state_files`.
- **It waits as it already does.** After queuing, it goes back to `settle`, which waits until `inbox/` is empty and no run is executing or pending; the order file's run counts like any other. Then a step looks at that file's run:
  - finished in a state the machine's root marks as success (as today's `run` treats the child's `done`): record the file in `state/order.git.txt` (as `record` does), and go on to the next file;
  - failed, interrupted, cancelled, or waiting for a person: end this `decree_order` run in `done`, printing one line, for example ``order: develop/B03-x.md: run <id> failed; `decree retry <id>`, and the next start goes on``. The `decree_order` run itself does not fail and leaves no attention file: the order file's run has its own.
- **At each start, `next` reconciles with what it recorded:** a file whose recorded run (for the same hash) is still open or failed is not queued again; it is looked at as above. So retrying a failed order run, then starting again, records it once it is done and goes on. A file edited since (another hash) is queued afresh, as today.
- `ORDER_MAX`, the order of files, `order.git.txt`'s format, `emit_if_changed`, and every other documented behaviour of `decree_order` stay as they are.
- This is an official plugin: change `plugins/decree_order.md`, keep its `description`s accurate, and install it here (`decree install`) so this repository runs the new machine.

## Constraints

- **Additive for projects.** A project's `order/` files, `order.git.txt` and how a person runs them do not change. A 0.6 project whose `decree_order` run is waiting on a child when it upgrades must not be left stuck: its next start finds the child's run (it is recorded in the child's message as `order:`) and treats it as the file's run.
- **This repository's queue runs this order under `decree_order` while you change it.** The `decree_order` run that started this file is waiting in `run` for this develop run. Keep a state named `run` in the new machine that accepts the events its child run can end with (`done`, `error`), leading somewhere valid, so that waiting run can finish; say in the decision whether it stays or why it is harmless.
- No core change unless the plugin cannot do it with `decree emit`, `decree status --format json` and its own state; if one is needed, write the question to `STOP` instead.
- Only this order's scope.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation: `plugins/decree_order.md`'s own guide (what a start does, what a failed file leaves); `docs/reference/messages.md`, Order files; `docs/reference/plugins.md` where it lists `decree_order`; the decree skill template where it covers order files; CHANGELOG `[Unreleased]` under Changed; `docs/decisions.md` gets a decision citing CronJob/Job and migration tools, and saying why the order run is not a child.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** two order files that pass
  **When** `decree daemon --once` runs
  **Then** each has a top-level run (no `parent` in its message or events), both are recorded in `order.git.txt`, and `decree status` lists them as separate root runs

- **Given** an order file whose run fails, and one after it
  **When** `decree daemon --once` runs
  **Then** the failed run has an attention file, the `decree_order` run ends `done` with the retry line and has none, and the next file is not run

- **Given** that failed run, fixed and retried with `decree retry <id>`, then `decree daemon --once` started
  **When** the retried run finishes `done`
  **Then** its file is recorded once, the next file runs, `.decree/attention/` is empty, and no order file's run was queued twice

- **Given** a `decree_order` that queued a file and was killed before recording which run it got
  **When** the next start emits the file again
  **Then** the idempotency key returns the same run id, and one run exists for the file

- **Given** a 0.6 project whose `decree_order` run waits on a child order run across the upgrade
  **When** the new daemon starts
  **Then** the child's outcome is recorded or reported as above, and nothing is left stuck
