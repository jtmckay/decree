---
machine: develop
---
# B07: A sender's retry queues a message once

## Overview

A sender owns a message until decree answers with its id (B03), then acks it upstream: a NATS JetStream ack, an HTTP 202. If the sender crashes, or the connection drops, after decree queued the message but before the sender saw the id, the sender still owns it as far as it knows, and sends it again. JetStream redelivers on its own when an ack is late. Today that queues a second message and runs the work twice. The sender cannot avoid this alone. Only the receiver can tell "this is a retry of something I already took".

Prior art: the IETF `Idempotency-Key` HTTP header (draft-ietf-httpapi-idempotency-key-header), and Stripe's use of it (a repeated key returns the first result, kept 24 hours); Amazon SQS FIFO's `MessageDeduplicationId`; NATS JetStream's `Nats-Msg-Id` with its duplicate window; Step Functions' `StartExecution` `name`, idempotent for the same input.

## Outcome

- **`idempotency_key`**, an optional frontmatter key on a message (a string of 1 to 255 printable ASCII characters), and the matching `decree emit --idempotency-key <key>` flag and socket `emit` param `"idempotency_key"`. The flag or param overrides the frontmatter, as `--machine` does. It is the sender's key, not one of decree's own (`DECREE_KEYS` stays as it is), and it stays in `message.md` so a run shows which request made it.
- **A repeated key returns the first message's id**, not an error: `decree emit` prints the first id and exits 0, the socket's `emit` result is `{ "id": "<first id>", "duplicate": true }`. So a sender that retries acks exactly as it would have. Nothing is queued the second time, whatever the second message says. This is the IETF draft's and Stripe's behaviour; the docs say a key must name one request, not be reused for different content.
- **Keys are kept 24 hours** from the first message, as Stripe keeps them, longer than JetStream's default duplicate window and any sane redelivery. After that a key is new again.
- **Where it is kept:** `.decree/keys/`, one file per key, named by a hash of the key (SHA-256, hex, so any key is a safe file name), holding the first id and the time. Written in the same admission critical section as B02's queue count (under its lock), so two concurrent emits with one key queue once. Expired files are deleted by the writer when it next writes one (no sweep in the daemon's pass). `src/templates/gitignore` ignores `keys/`. Hash with the `sha2` crate (RustCrypto), not a hand-written implementation: cryptographic code comes from a maintained, reviewed crate. Remove `src/sha256.rs`.
- **A file written straight into `inbox/`** with an `idempotency_key` already recorded is rejected on arrival as `invalid_message` with ``duplicate idempotency_key; first queued as <id>``, a failed run whose attention file does not hold (as rejected replies, messages.md Replies step 4). One with a new key records it.
- **Replies** take no key: one wait already takes one reply (`decree reply` refuses a second), which makes a reply idempotent by its wait id.
- `schema/v1/message.schema.json` and `schema/v1/openrpc.json` describe the key and the `duplicate` result.

## Constraints

- **Additive only.** A message without the key behaves exactly as today. Every command, flag, exit code and output line that exists keeps its meaning.
- Only this order's scope.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. Tests set the clock or the key's recorded time directly to test expiry; none sleeps 24 hours.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation:
  - `docs/reference/messages.md`: the key in Frontmatter keys, and a short section on retries;
  - `docs/reference/cli.md`: the flag;
  - `docs/reference/socket.md`: the param and `duplicate`, and that a NATS sender should use its stream sequence or `Nats-Msg-Id`, an HTTP sender the `Idempotency-Key` header;
  - CHANGELOG `[Unreleased]` under Added;
  - `docs/decisions.md` gets a decision citing the IETF draft, Stripe, SQS FIFO and JetStream, and saying why a duplicate returns the first id rather than an error.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** `decree emit --idempotency-key k1` queued a message
  **When** the same command runs again, with the same or a different body
  **Then** it prints the first id, exits 0, and `inbox/` and `runs/` hold one message with key `k1`

- **Given** two socket `emit`s with key `k2` sent at the same time on two connections (repeated)
  **When** both are answered
  **Then** both results carry the same id, exactly one has `duplicate: true`, and one message is queued

- **Given** a key recorded 25 hours ago
  **When** a message with that key is emitted
  **Then** it is queued as new, and the expired key files are gone

- **Given** a file written straight into `inbox/` with a key already recorded
  **When** the daemon sees it
  **Then** it becomes a failed `invalid_message` run naming the first id, and nothing holds the queue

- **Given** a machine with `queue: 1` that is full, and a retry of the message already queued for it, with its key
  **When** it is emitted
  **Then** the result is the first id with `duplicate: true`, not a full-queue refusal
