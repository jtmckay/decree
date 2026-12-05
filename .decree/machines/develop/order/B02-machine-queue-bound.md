---
machine: develop
---
# B02: A machine bounds its queue, and a full queue refuses instead of growing

## Overview

A sender such as a NATS consumer or an HTTP front door owns a message until decree has it, and must not send more than decree can take. Today a machine's queue in `inbox/` has no bound: `decree emit` always succeeds, so a burst becomes thousands of files, and the sender never learns to slow down. The receiver needs a bound, and a refusal the sender can tell from a bad message, so it can keep the message and try later.

Prior art: RabbitMQ's `x-max-length` with `overflow: reject-publish` (a full queue refuses the publish, the publisher keeps the message), and sysexits.h's `EX_TEMPFAIL` (75, "try again later") for the command line.

## Outcome

- **`queue: <n>`** at a machine's root, an integer of at least 1, beside `concurrency`: at most `n` messages for this machine wait in `inbox/`, unclaimed. Absent means no bound, as today. A machine of a `concurrency_group` bounds only its own messages.
- **What counts:** inbox messages whose `machine` is this machine and that are not replies. A reply (`to:`) answers a run that exists; it is never refused for a full queue. A run being executed, waiting or `pending` does not count: it was claimed.
- **Admission is atomic across processes.** Two `decree emit`s that each see one free place must not both be queued. Take an exclusive `flock` on a per-machine lock file, `.decree/cache/queues/<machine>.lock`, count, write, release: the same tools, and the same folder, the concurrency slots use (`cache/slots/`, machines.md Concurrency). Never put a lock file in `inbox/`: it holds only messages, and tools and tests list it. A lock file an earlier build left in `inbox/` (`inbox/.<machine>.queue.lock`) is deleted by the daemon at start.
- **Every writer of a new message checks it:**
  - `decree emit` refuses with ``machine `<m>`'s queue is full (<n> waiting); try again later`` on stderr and exits 75. Every other failure keeps its exit code.
  - A script's `decree emit` gets the same exit 75, so a script can tell full from invalid; the docs for scripts say so.
  - A cron file that fires into a full queue is not queued: the daemon prints ``cron <file>: machine `<m>`'s queue is full; skipped`` once per firing, and the next firing tries again. An `@reboot` cron file the same.
  - A file a person or program writes straight into `inbox/` is not refused (it is already there); it counts toward the bound, so later emits are refused until the queue drains.
  - A child run started by a `machine:` invoke does not go through `inbox/` (check this; if it does, say so in the decision and treat it as a message of the child machine).
  - Order files and their runs are not bounded.
- **Exit code 75 is documented** in the CLI reference's exit codes, for `emit` (and for `reply` only if a reply can ever be refused this way: it cannot, per the rule above).
- `decree check` validates `queue` (a whole number of at least 1), and `schema/v1/machine.schema.json` describes it, citing RabbitMQ `x-max-length`. The validation rule gets the next V number.
- `decree status` shows each bounded machine's queue as `<waiting>/<n>` wherever it shows queued messages; JSON output gets the same numbers.

## Constraints

- No new dependency. No new frontmatter key on messages, no new event type.
- The count must not read every file's frontmatter more than once per admission. Reading the inbox listing and the frontmatter of the files in it is acceptable: a bounded queue keeps the inbox small.
- Only this order's scope. B03 adds the socket and its `emit` method; write the admission check as one function that B03 can call.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation:
  - `docs/reference/machines.md`: `queue` in the root keys table and in Concurrency;
  - `docs/reference/cli.md`: exit code 75, and the cron skip;
  - `docs/reference/scripts.md`: a script's `decree emit` can exit 75;
  - the decree skill template, where it covers `concurrency`;
  - CHANGELOG `[Unreleased]` under Added;
  - `docs/decisions.md` gets a decision citing RabbitMQ `reject-publish` and `EX_TEMPFAIL`, and saying why replies are exempt.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** a machine with `queue: 2` and two of its messages waiting in `inbox/`
  **When** `decree emit --machine <m>` runs
  **Then** it exits 75 with the message above, and no file is added to `inbox/`

- **Given** the same full queue
  **When** `decree reply <wait id> <event>` answers a waiting run of that machine
  **Then** the reply is queued and delivered

- **Given** a machine with `queue: 1` and an empty inbox
  **When** two `decree emit` processes for it start at the same time (a test that runs them concurrently, repeated)
  **Then** exactly one is queued and the other exits 75

- **Given** a cron file for a machine whose queue is full
  **When** it fires
  **Then** nothing is queued, the skip is printed once, and the next firing after the queue drains is queued

- **Given** a machine with `queue: 0` or `queue: two`
  **When** `decree check` runs
  **Then** it reports the new V rule at that line
