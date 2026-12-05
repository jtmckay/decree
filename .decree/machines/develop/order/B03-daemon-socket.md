---
machine: develop
---
# B03: The daemon listens on a socket, takes messages durably, and wakes at once

## Overview

A message reaches a running daemon only when its next pass lists `inbox/`: every 2 s by default (`--interval`) while idle. Something that queues work by running `decree emit` (a front door such as decree-go, a script, a person) waits up to a whole interval, and each `decree emit` process loads and checks every machine (`Project::load`) before writing one file.

The daemon should be told. It already has the project loaded, so a client should hand it messages directly, and a message written any other way should wake it.

The handoff must be durable: a sender owns a message until decree says it has it, then decree owns it until its run finishes. So decree answers only once the message is on disk in a way a crash cannot lose. Today `message::write_replace` writes and renames without `fsync`, so not even `decree emit` is durable against a power loss.

Prior art: JSON-RPC 2.0 (the current and only maintained version), framed one message per line as MCP's stdio transport does; OpenRPC to describe the methods, as OpenAPI describes HTTP; a Unix domain socket in the project folder, as Docker's and containerd's daemons listen on one; `fsync` of the file and its directory before acknowledging, as Maildir delivery and every database commit does.

## Outcome

### Durable queueing

- `message::queue` (and the writer replies use) `fsync`s the new file before the rename and the `inbox/` directory after it. Every path that queues a message gets this, not only the socket. A test cannot observe a power loss; check that the calls are made (a seam, or by reading the code path in review), and say how in the reply.

### The socket

- `decree daemon` and `decree daemon --once` listen on **`.decree/daemon.sock`** while they run, and remove it when they exit. `src/templates/gitignore` ignores it, so a running daemon never makes the work tree look dirty (`clean_tree`).
- **One owner per project, decided by a lock, not by connecting.** At start the daemon takes a non-blocking exclusive `flock` on `.decree/cache/daemon.lock` (beside the concurrency slot locks in `cache/slots/`, in a folder every project's `.gitignore` already ignores; never in `inbox/`, which holds only messages) and holds it until it exits. The holder owns the socket: it deletes whatever file is at the path (a stale socket from a crash can only be stale, since no other daemon holds the lock) and binds. A daemon that cannot take the lock runs without a socket and prints ``decree daemon: <path> is served by another daemon; this one polls``. The owner removes the socket on exit while it still holds the lock, so it never removes another daemon's. Deciding by connect-then-delete is not enough: two daemons starting together after a crash can both see the stale socket refuse, and the second to delete removes the first's live socket. This is the pidfile pattern of `flock(1)` and of daemons that hold a lock on their pidfile for their lifetime. If the path is longer than the platform's `sun_path` allows, the owner runs without a socket and prints that it polls, and why.
- **Access:** the socket's mode lets exactly those who may write `inbox/` connect (the same owner and group, no wider). Being able to connect is the same power as writing a message, and no more. Say so in `SECURITY.md`.
- **Protocol:** JSON-RPC 2.0, one JSON object per line (UTF-8, `\n`-terminated, no embedded newlines), in both directions on one connection. Requests, notifications and responses as the spec defines. Batches are allowed, as the spec requires.
- **Methods** (this order; B04 and B05 add more):
  - `emit` `{ "message": "<text>" }` or `{ "machine": "<m>", "params": {…}, "body": "<text>" }`, plus optional `traceparent` and `tracestate`: the same message `decree emit` would make from that stdin and flags, through **the same checks in the same function** (the target machine and its typed `params`, B02's queue bound, `max_depth`). It has no emitting run, so the checks that need one (`emits`, the emitting state) do not apply, as when a person runs `decree emit` in a shell. Result: `{ "id": "<id>" }`, sent only after the durable write.
  - `reply` `{ "to": "<wait id or run id>", "event": "<option>", "note": "<text>"? }`, plus optional `traceparent` and `tracestate` as `emit` takes them: what `decree reply` does, through the same function, including its refusal of a second reply to one wait. Result `{ "id": "<id>" }`.
  - `retry` `{ "id": "<run id>", "state": "<state>"? }`: what `decree retry` does, through the same function. Result `{}`.
  - `wake` (a notification, no `id`): look at `inbox/`, `attention/` and `open/` now.
- **Errors** use the spec's codes where one fits and the implementation range for the rest, with `data` saying what failed:
  - `-32700` parse error, `-32600` invalid request, `-32601` unknown method: as the spec says.
  - `-32602` invalid params: the message would be refused by `decree emit`/`reply`/`retry` for anything but a full queue (unknown machine, a param of the wrong type, a stale wait id, …). The sender should not try again unchanged.
  - `-32001` queue full: B02's refusal, `data: { "machine": "<m>", "queue": <n> }`. The sender should keep the message and try later.
  - `-32603` internal error: an I/O failure. Nothing was queued; the sender may try again.
- **Concurrency:** the socket is served on its own thread (or threads), so a slow client never delays a run. A request is answered in the order received on its connection.
- **Schema:** `schema/v1/openrpc.json` describes the methods, their params, results and error codes, and a test checks the server against it (each method's real result validates against its schema).

### Waking

- The daemon's sleep waits on one channel that carries both "a run stopped" (what `done_rx` carries now) and "wake": a request that queued something, and every `wake` notification, send it. Woken, the daemon runs its pass at once. `--interval` stays, and is now the longest the daemon sleeps with nothing to wake it; its default stays 2s. The start line is unchanged (``decree daemon: polling every 2s``, which tests and supervisors read as the first line); a second line follows it: ``decree daemon: listening on .decree/daemon.sock``, or the reason it does not listen.
- `decree emit`, `decree reply`, `decree retry`, `decree cancel`, `decree pause` and `decree resume`, after they write, send a `wake` notification if `.decree/daemon.sock` exists and accepts a connection. A failure to connect or send is ignored silently: the poll still finds the file. They still do their own work and write their own files; only the waking is new.
- `daemon --once`'s waits (`drain_until_idle`, `drain_with_timers`) wake on the same channel, so a reply arriving while `--once` waits on a timer is taken at once.
- A daemon run with a `--machine` filter wakes for any message; one that is not its own is left for the process that runs it, as today.

## Constraints

- No new dependency unless the standard library cannot do it; `std::os::unix::net` has the socket, `serde_json` the protocol. Do not add an async runtime.
- The CLI commands and the socket methods must share their checking and writing code: one function per operation, called by both. No second copy of `emit`'s checks.
- **Additive only.** Every command, flag, exit code, output line and file that exists today keeps its meaning; tests that pin them stay as they are. Nothing about message files, ids, the order `inbox/` is claimed in, replies, run locks or attention changes. A message the socket queues is claimed in id order with every other inbox file.
- Only this order's scope.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to; tests that check waking assert a run starts well before the poll interval (set `--interval` long, such as `1h`).
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation:
  - a new reference page, `docs/reference/socket.md`: where it is, who owns it, access, framing, each method with an example request and response, the error codes and what a sender does with each, and the durability promise (an `id` in a result means the message survives a crash);
  - `docs/reference/cli.md`: the start line, `--interval` as the longest sleep, one socket owner among several processes, the CLI's `wake`;
  - `docs/reference/README.md` links the new page;
  - `SECURITY.md`: the socket's access;
  - CHANGELOG `[Unreleased]` under Added (the socket) and Fixed (queued messages are fsynced);
  - `docs/decisions.md` gets a decision citing JSON-RPC 2.0, MCP's line framing, OpenRPC and the Docker daemon's socket, and saying why the CLI wakes the daemon rather than going through the socket.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** `decree daemon --interval 1h` running with nothing to do
  **When** a client sends `emit` for a machine over `.decree/daemon.sock`
  **Then** the result carries the new id, the message file is in `inbox/` (or already claimed), and its run starts within a second

- **Given** the same daemon
  **When** `decree emit` runs from a shell
  **Then** the run starts within a second (the `wake` notification), and the same with the socket missing still starts at the next poll

- **Given** a waiting run
  **When** a client sends `reply` over the socket
  **Then** the run continues within a second; a second `reply` to the same wait id gets `-32602`

- **Given** an `emit` naming an unknown machine, one with a param of the wrong type, and one for a machine whose `queue` is full
  **When** each is sent
  **Then** they get `-32602`, `-32602` and `-32001` with the `data` above, and nothing is queued for any of them

- **Given** malformed JSON, a request without `jsonrpc: "2.0"`, and an unknown method
  **When** each is sent
  **Then** they get `-32700`, `-32600` and `-32601`, and the connection stays usable

- **Given** a running daemon that owns the socket
  **When** a second `decree daemon` starts in the same project
  **Then** it prints that the socket is served by another daemon and polls; and a daemon started after a crash left a stale socket file binds it

- **Given** a stale socket file left by a crash
  **When** two daemons start at the same moment (a test that starts them together, repeated)
  **Then** exactly one listens, a client connecting at the path reaches that one, and when the other exits the socket is still there and still answers

- **Given** every method's result in the tests above
  **When** it is validated against `schema/v1/openrpc.json`
  **Then** it is valid
