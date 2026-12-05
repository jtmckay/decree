---
machine: develop
---
# B05: The socket streams run events as they are written, and replays what a client missed

## Overview

A sender that handed decree a message wants to know when its run finished, and how. Today the only way is to read `runs/<id>/events.jsonl` files: a client must find new run folders and follow each file, which is polling again, in another process, racing `decree_prune`. The daemon writes the events, so it should hand them out as it writes them.

A client also disconnects and comes back (a restart, a deploy). It must be able to say where it got to and receive what it missed, at least once, so it can publish every event onward without gaps. Duplicates are acceptable if the client can recognise them: every event already has its run id and `seq`.

Prior art: Server-Sent Events' `Last-Event-ID` and Kafka/JetStream consumer offsets (a client resumes from a cursor); the Kubernetes watch API's `resourceVersion` (list, then watch from a version, at least once); CloudEvents for the shape of an event published onward (id, source, type, time).

## Outcome

- **`events.subscribe`** method, `{ "after": "<cursor>"?, "machines": ["<m>", …]? }`. Result `{ "cursor": "<cursor>" }`, the position now. Then the daemon sends an `event` notification on that connection for every event appended to a run's `events.jsonl` after the cursor, in each run's `seq` order: `{ "cursor": "<cursor>", "run": "<run id>", "machine": "<root run's machine>", "event": { …the line as written… } }`. `machines` limits it to runs whose root run's machine is one of them.
- **The cursor** is an opaque string to the client. Choose its form and say why in the decision. A sensible one is the event's `at` time; whatever the choice, it must allow the replay below to be correct at least once across several writers (threads, other processes, the CLI's `cancel` and `retry`), whose events are not appended in one global order. Replay may repeat events near the cursor; it must never skip one. A client tells a repeat by `(run, event.seq)`; the docs say so, and suggest it as a dedupe key (for NATS JetStream, `Nats-Msg-Id: <run>:<seq>`).
- **Without `after`**, the stream starts with the events written after the subscribe (no replay).
- **With `after`**, the daemon first replays every event after the cursor, from the runs in `open/` (B01) and from runs that finished after the cursor, then streams live ones, with no gap and no event both missed and not replayed in between. Finding runs that finished after the cursor may read the last line of every run (messages.md, Run status: one small read each); this happens once per subscribe, not per pass. A cursor older than any run still on disk (pruned) replays what is still there, and the result says so: `{ "cursor": …, "truncated": true }`.
- **Events written by this daemon** are sent as they are appended (`EventLog`'s append is the one place to hook).
- **Events written by another process** (the CLI's `cancel` and `retry`, a second daemon, a script's own writes if any) are sent when this daemon next looks: on a `wake` (B03), which those CLI commands send, and on each pass, by reading the new lines of the runs in `open/` past what it has already sent. Keep, per open run, how far it has been sent; forget it when the run leaves `open/`, after sending its last lines.
- **Slow clients** never slow a run: each subscription has a bounded buffer. A client that falls behind past it is sent a final `events.overflow` notification with the cursor of the last event sent, and its subscription ends; it resubscribes with that cursor and gets the rest by replay. Choose the bound and document it.
- `schema/v1/openrpc.json` describes the method, the result and both notifications; the `event` field refers to `schema/v1/events.schema.json`.

## Constraints

- No new dependency. No change to `events.jsonl`, its schema, or how it is written, other than the hook that hands each appended line to the subscriptions.
- No journal or second copy of the events on disk: replay reads `runs/`.
- Only this order's scope.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation:
  - `docs/reference/socket.md`: the method, both notifications, the cursor and its at-least-once promise, how to dedupe, the overflow, `truncated`;
  - `docs/reference/observability.md`: the stream, beside the logs and traces it already describes;
  - CHANGELOG `[Unreleased]` under Added;
  - `docs/decisions.md` gets a decision: the cursor's form and why it is correct with several writers, citing SSE `Last-Event-ID`, Kubernetes watch and consumer offsets.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** a client subscribed without `after`
  **When** a message is emitted and its run goes through two states to a final one
  **Then** the client receives every event of that run, in `seq` order, each within a second of being written, ending with `run_finished`

- **Given** a client that subscribed, received some events, and disconnected with the last cursor it saw
  **When** runs go on while it is away (one finishes, one starts, one waits), and it subscribes again with `after` set to that cursor
  **Then** it receives every event it had not received, possibly with repeats, none missing (a test that compares the set of `(run, seq)` received against every log on disk)

- **Given** a subscribed client and a waiting run
  **When** `decree cancel <id>` runs from a shell
  **Then** the client receives the run's `run_finished` within a second

- **Given** a subscription with `machines: ["a"]`
  **When** runs of machines `a` and `b` (and a child run of `a`'s run, of machine `b`) write events
  **Then** the client receives the events of `a`'s runs and of that child, and none of `b`'s own runs

- **Given** a client that stops reading
  **When** more events are written than its buffer holds
  **Then** runs are not delayed, the client gets `events.overflow` with a cursor, and resubscribing from it replays the rest

- **Given** every notification and result in these tests
  **When** it is validated against `schema/v1/openrpc.json`
  **Then** it is valid
