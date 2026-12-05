---
machine: develop
---
# B04: The socket tells a sender how much each machine can take, and when that changes

## Overview

B02 bounds a machine's queue and B03 refuses a full one with `-32001`. A sender that only learns of a full queue by being refused either sends too much or has to poll. The receiver should say how much it can take, and say again when that changes, so the sender fetches exactly that much: credit-based flow control.

Prior art: AMQP's `basic.qos` prefetch count, Reactive Streams' `request(n)`, HTTP/2's `WINDOW_UPDATE`, and NATS JetStream's own pull consumers (a client fetches a batch of the size it can handle).

## Outcome

- **Credits** of a machine = its `queue` minus the messages counted against it (B02's count). A machine without `queue` has no bound: its credits are `null`, and the docs say a sender must then bound itself.
- **`credits`** method, `{ "machines": ["<m>", …]? }` (all machines when absent): result `{ "machines": { "<m>": <n or null>, … } }`. An unknown machine name is `-32602`.
- **`credits.watch`** method, same params: result is the same as `credits`, and from then on the daemon sends a `credits` notification on that connection, `{ "machines": { "<m>": <n or null> } }` with only the machines whose credits changed, each time one does: a message queued (by any writer this daemon sees), claimed, or a machine's `queue` edited and reloaded. A notification is sent no more often than every change, and changes may be coalesced: the sender acts on the latest value. A machine added or removed by a reload is in the next notification (`null`, a number, or absent when removed, with a removed machine listed as removed: decide the shape and put it in the schema).
- **Changes this daemon makes are pushed, not polled.** Its own claims, arrivals, queueing (socket or cron), and machine reloads tell the credits monitor directly, as they happen.
- **Changes made by another process** (a `decree emit` from a shell, a second daemon claiming) reach watchers when this daemon next looks: at once on a `wake` (B03), which the CLI sends, and otherwise at the daemon's `--interval`, the same backstop every other outside change has. There is no fixed sub-second tick: a daemon with watchers and nothing happening reads `inbox/` no more often than once per `--interval`.
- **The count is the truth, the credits are advice.** A sender that sends within its credits can still get `-32001` (another writer took the place first), and must handle it by keeping the message and waiting for the next `credits` notification.
- `schema/v1/openrpc.json` describes both methods and the notification.

## Constraints

- No new dependency. No change to B02's count or its lock.
- Only this order's scope.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation:
  - `docs/reference/socket.md`: both methods, the notification, and how a sender should use them (fetch at most the credits it has, wait for a notification at zero, treat `-32001` as "wait", bound itself for `null`);
  - CHANGELOG `[Unreleased]` under Added;
  - `docs/decisions.md` gets a decision citing AMQP prefetch, Reactive Streams `request(n)` and HTTP/2 flow control, and saying why credits are advice and the queue bound is the rule.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** a machine with `queue: 3` and one message waiting, and a machine without `queue`
  **When** a client calls `credits`
  **Then** the result is `2` and `null` for them

- **Given** a client that called `credits.watch` for a machine with `queue: 2` whose `concurrency` slot is busy
  **When** two messages are emitted over the socket, and then the busy run finishes and one is claimed
  **Then** the client gets notifications reaching `0`, then `1`, each within a second of the change

- **Given** the same watching client
  **When** `decree emit` from a shell queues a message for that machine
  **Then** the client gets the lower value within a second

- **Given** `decree daemon --interval 1h` with a watching client and nothing to do
  **When** a second passes, and then the daemon claims a message it was woken for
  **Then** the monitor did not read `inbox/` in that second (a test that counts its looks), and the claim's new credits reach the client within a second

- **Given** a watching client
  **When** the machine's `queue` is edited from 2 to 5 and the daemon reloads it
  **Then** the client gets the new credits

- **Given** each notification and result in these tests
  **When** it is validated against `schema/v1/openrpc.json`
  **Then** it is valid
