# Socket

A running daemon listens on a Unix domain socket in the project folder, `.decree/daemon.sock`, so a program that queues work (a front door such as decree-go, a script) hands it messages directly and the daemon starts their runs at once, not at its next poll ([D103](../decisions.md#d103-the-daemon-listens-on-a-socket-and-the-cli-wakes-it)). The protocol is [JSON-RPC 2.0](https://www.jsonrpc.org/specification), one JSON object per line, as MCP's stdio transport frames it. [`schema/v1/openrpc.json`](../../schema/v1/openrpc.json) describes the methods in [OpenRPC](https://spec.open-rpc.org/), as OpenAPI describes an HTTP API.

The socket is optional: everything it does, a file in `inbox/` and the commands in [cli.md](cli.md) do too. It saves a client the `decree emit` process, which loads and checks every machine before it writes one file, and the wait for the next poll.

## Where it is, and who owns it

- **Path.** `.decree/daemon.sock`. `decree daemon` and `decree daemon --once` listen on it while they run and remove it when they exit. `decree init`'s `.decree/.gitignore` lists `daemon.sock`, so a running daemon never makes the work tree look dirty; a project whose `.gitignore` predates it adds the line.
- **One owner per project, decided by a lock.** At start a daemon takes an exclusive `flock` on `.decree/cache/daemon.lock` without waiting (beside the concurrency slots, in a folder every project's `.gitignore` ignores; `inbox/` holds only messages), and holds it until it exits, as `flock(1)` and daemons that lock their pidfile do. The holder owns the socket: it deletes whatever file is at the path (a socket left by a crash can only be stale, since no other daemon holds the lock) and binds. A daemon that cannot take the lock runs without a socket and prints ``.decree/daemon.sock is served by another daemon; this one polls``, behind its usual prefix (`--once` prints it on stderr). The owner removes the socket on exit while it still holds the lock, so it never removes another daemon's. Connecting first and deleting a socket that refuses would not do: two daemons starting together after a crash both see the stale socket refuse, and the second to delete removes the first's live socket. The lock is freed when its process ends however it ends, so a crash never leaves it held. Several daemons sharing a project with `--machine` filters ([Several processes](cli.md#several-processes)) share one socket, the first one's; the others poll. Each of them tries the lock again at every pass, so when the owner ends, one still running takes the socket over and prints ``listening on .decree/daemon.sock``; a client that lost its connection connects again.
- **A path too long.** A socket path must fit `sun_path` (108 bytes on Linux, 104 on macOS, with the final NUL). In a project whose path is longer, the owner runs without a socket and says so, with the length, on the line after the start line.
- **Start lines.** `decree daemon` prints ``polling every <n>s`` first, behind its usual prefix, as before, then ``listening on .decree/daemon.sock`` or the reason it does not listen. `--once` prints only a reason.

## Access

Connecting is the same power as writing a message to `inbox/`, and no more. The socket's group is `inbox/`'s, and it is readable and writable (so connectable) by its owner when `inbox/` is writable by its owner, and by its group when `inbox/` is writable by its group; others never. With `inbox/` at `0755` the socket is `0600`; at `0775`, `0660`. A daemon not in `inbox/`'s group gives the socket to its owner only. The socket is given its mode before it is linked to its path, so it is never reachable with a wider one. See [SECURITY.md](../../SECURITY.md).

## Framing

- One JSON value per line, UTF-8, ended by `\n`; a value never holds a raw newline (JSON escapes them). A `\r` before the `\n` is ignored, and so is a blank line.
- Requests, notifications (no `id`), responses and batches (an array) are as the spec defines, in both directions on one connection. A notification is never answered; a batch of notifications only is not answered at all.
- A connection may send any number of requests; each is answered in the order received. Each connection is served on its own thread, so a slow client never delays another, or a run. A notification (`credits`, `event`, `events.overflow`) may come between two responses, never between a request and its response; a client tells them apart by `id` (a notification has none).
- A client must read what the daemon sends: a response or `credits` notification whose write stays blocked for a second (the client reads nothing and its socket buffer is full) closes the connection. The event stream waits for a slow reader instead, up to its buffer ([Overflow](#overflow)).
- Params are by name, an object; an array is `-32602`. An unknown key in params is `-32602`.
- A line longer than 16 MiB is answered `-32600` and the connection closed.

## Methods

### `emit`

Queue a new message, as `decree emit` does, through the same function: the same checks on the target machine and its typed `params`, the machine's `queue` bound and `max_depth`. There is no emitting run, so the checks that need one (`emits`, the emitting state) do not apply, as when a person runs `decree emit` in a shell. Two forms:

- `{ "message": "<text>" }`: the text `decree emit` would read on stdin, a whole message whose frontmatter names the `machine`.
- `{ "machine": "<m>", "params": {…}, "body": "<text>" }`: as `decree emit --machine <m>` with the body on stdin; `params` and `body` are optional, and each param is a JSON value of the type the machine's `data` gives it.

Either form may add `traceparent` and `tracestate` (W3C Trace Context), as a script's `TRACEPARENT` and `TRACESTATE`: the run joins that trace ([Traces](observability.md#traces)); an invalid `traceparent` is left out.

Either form may add `idempotency_key`, the sender's name for the request, 1 to 255 printable ASCII characters, as `decree emit --idempotency-key` (over the frontmatter's): when a message took that key within the last 24 hours, nothing is queued, whatever this message says, and the result is the first message's id with `"duplicate": true`, even when the machine's queue is full ([Retries](messages.md#retries)). The sender acks it as it would have. A NATS sender gives its stream sequence or `Nats-Msg-Id`; an HTTP sender, the request's `Idempotency-Key` header. A new message's result has no `duplicate`.

```json
{"jsonrpc":"2.0","id":1,"method":"emit","params":{"machine":"develop","params":{"rounds":2},"body":"Add a --verbose flag.\n"}}
{"jsonrpc":"2.0","id":1,"result":{"id":"20261205T060511.812166Z-611573"}}
```

The same request with a key, sent twice (the sender saw no answer to the first):

```json
{"jsonrpc":"2.0","id":2,"method":"emit","params":{"machine":"develop","body":"Add a --verbose flag.\n","idempotency_key":"orders.42"}}
{"jsonrpc":"2.0","id":2,"result":{"id":"20261205T061502.004113Z-8a21c0"}}
{"jsonrpc":"2.0","id":3,"method":"emit","params":{"machine":"develop","body":"Add a --verbose flag.\n","idempotency_key":"orders.42"}}
{"jsonrpc":"2.0","id":3,"result":{"id":"20261205T061502.004113Z-8a21c0","duplicate":true}}
```

The result is sent only after the message is on disk ([Durability](#durability)).

### `reply`

Queue a reply to a waiting run, as `decree reply <to> <event> -m <note>` does, through the same function, including its refusal of a second reply to one wait id. Params: `to` (a wait id or a run id), `event`, optional `note`, and optional `traceparent` and `tracestate` as `emit` takes them.

```json
{"jsonrpc":"2.0","id":2,"method":"reply","params":{"to":"20261205T060511.812166Z-611573.w3","event":"approve","note":"Looks good."}}
{"jsonrpc":"2.0","id":2,"result":{"id":"20261205T060530.004211Z-1b9c0e"}}
```

### `retry`

Make an interrupted or finished run `pending` again, as `decree retry <id> [--state <s>]` does, through the same function ([Retry](cli.md#retry)), redriving the parent runs that ended because of it. Params: `id`, optional `state`. Result `{ "redriven": [<id>…] }`: the parents redriven, each now waiting on the retried run (or on a run redriven with it) in its invoking state, nearest first; empty when none.

```json
{"jsonrpc":"2.0","id":3,"method":"retry","params":{"id":"20261205T060511.812166Z-611573","state":"implement"}}
{"jsonrpc":"2.0","id":3,"result":{"redriven":["20261205T060502.117020Z-9d03aa"]}}
```

### `wake`

A notification: the daemon looks at `inbox/`, `attention/` and `open/` now. `decree emit`, `reply`, `retry`, `cancel`, `pause` and `resume` send it after they write ([`decree` wakes the daemon](cli.md#the-socket)). Sent as a request, it is answered `{}`.

```json
{"jsonrpc":"2.0","method":"wake"}
```

### `credits`

How many more messages each machine's queue takes now: credit-based flow control ([D104](../decisions.md#d104-the-socket-tells-a-sender-its-credits-and-the-queue-bound-stays-the-rule)), as AMQP's prefetch count, Reactive Streams' `request(n)` and HTTP/2's `WINDOW_UPDATE` tell a sender how much it may send. A machine's **credits** are its `queue` ([Concurrency](machines.md#concurrency)) less the messages counted against it (each unclaimed, non-reply message for it in `inbox/`), never below 0. A machine without `queue` has no bound: its credits are `null`, and a sender must bound itself.

Params: optional `machines`, a list of machine names; every machine that loads when absent. An unknown machine is `-32602`. Result: `{ "machines": { "<m>": <n or null>, … } }`.

```json
{"jsonrpc":"2.0","id":4,"method":"credits","params":{"machines":["develop","notify"]}}
{"jsonrpc":"2.0","id":4,"result":{"machines":{"develop":2,"notify":null}}}
```

### `credits.watch`

The same params and result as `credits`; from then on the daemon sends this connection a `credits` notification each time the credits of a watched machine change. A second `credits.watch` on one connection replaces the first's machines; the watch ends with the connection.

### The `credits` notification

Sent by the daemon to a connection that called `credits.watch`, never answered: `{ "machines": { "<m>": <n or null> }, "removed": ["<m>"]? }`, with only the watched machines whose credits changed.

- **What changes them.** A message queued (over the socket, by `decree emit`, by cron, or a file placed in `inbox/`), a message claimed, a machine's `queue` edited, a machine added or removed. A watcher watching every machine hears of a machine a reload added, with its credits; a watched machine a reload removed is absent from `machines` and listed in `removed`, which is present only when one was. A watched machine that is added again later is in `machines` again.
- **When.** Changes are pushed, not polled. The daemon's own changes reach watchers as they happen: a message queued over the socket or by its cron files, a file it finds placed in `inbox/` and names, a message it claims, and its reload of an edited machine file. Another process's changes (a `decree emit` from a shell, a second daemon's claim, a file placed in `inbox/`) reach them when the daemon next looks: at once on a `wake`, which every `decree` command that writes sends, and otherwise at the daemon's next pass, every `--interval`. There is no faster tick: a daemon with watchers and nothing happening reads `inbox/` no more often than once per `--interval`. Each look counts again only when `inbox/`'s listing or a machine file changed. A change made over the socket, a claim, and a `decree emit` from a shell reach watchers well within a second.
- **How often.** Never more often than the credits change, and changes may be coalesced: two emits may arrive as one notification of their sum, so the sender acts on the latest value of each machine.

```json
{"jsonrpc":"2.0","method":"credits","params":{"machines":{"develop":0}}}
{"jsonrpc":"2.0","method":"credits","params":{"machines":{},"removed":["notify"]}}
```

OpenRPC 1.3 describes only methods a client calls, so `openrpc.json` describes this notification under `x-notifications`, a specification extension.

### Using credits

A sender that queues work for decree (a front door such as decree-go, a NATS pull consumer) keeps a credit count per machine:

1. Call `credits.watch` for the machines it feeds; the result is its first count.
2. Fetch from its source at most that many messages for a machine (a JetStream pull consumer's batch size), and `emit` each, counting one down per `emit` sent.
3. At zero, fetch nothing for that machine; wait for a `credits` notification that raises it. Each notification replaces the count with its value.
4. **The count is the truth; the credits are advice.** Another writer (a person's `decree emit`, cron, a second sender) may take a place first, so an `emit` within the credits may still be refused `-32001`. Keep the message (do not acknowledge it at the source), and send it again after the next notification raises the credits.
5. For a machine whose credits are `null`, nothing bounds the queue: the sender bounds itself, by its own limit on messages in flight.

### `events.subscribe`

Stream every run event as the daemon writes it, and replay what a client missed while it was away ([D105](../decisions.md#d105-the-event-streams-cursor-is-a-time-every-earlier-event-was-sent-before)). A sender that handed decree a message learns when its run finished, and how, without reading `runs/`.

Params, both optional: `after`, a cursor this daemon sent; `machines`, a list of machine names (an unknown one is `-32602`). Result: `{ "cursor": "<cursor>" }`, the position now, with `"truncated": true` when [replay](#replay) cannot reach back to `after`. Then the daemon sends the connection an `event` notification for every event appended to a run's [`events.jsonl`](runs.md#eventsjsonl):

```json
{"jsonrpc":"2.0","id":5,"method":"events.subscribe","params":{"machines":["develop"]}}
{"jsonrpc":"2.0","id":5,"result":{"cursor":"2026-12-05T08:07:40.454922Z"}}
{"jsonrpc":"2.0","method":"event","params":{"cursor":"2026-12-05T08:07:40.654102Z","run":"20261205T080745.454922Z-076702","machine":"develop","event":{"v":1,"seq":1,"ts":"2026-12-05T08:07:45.512Z","type":"transition","run_id":"20261205T080745.454922Z-076702","machine":"develop","trigger":"emit","trace_id":"…","from":null,"to":"implement","source":"claim"}}}
```

- **`event`** is the line as written, valid against [`events.schema.json`](../../schema/v1/events.schema.json). **`run`** is the run's id. **`machine`** is the machine of the run's root run: the run's own, unless it is a child run helping its parent's work (a `machine` or `model` invoke, as `DECREE_ROOT_RUN_DIR` names it, [Environment](scripts.md#environment)), so a child's events reach a client watching its parent's machine. **`cursor`** is the position after this event.
- **`machines`** keeps the runs whose root run's machine is one of them; absent, every run.
- **Order.** Each run's events come in `seq` order. Events of different runs interleave in the order the daemon saw them.
- **Without `after`** the stream starts with the events written after the subscribe; nothing is replayed.
- **A second `events.subscribe`** on one connection replaces the first: the first sends nothing after the second's result. The subscription ends with the connection.

#### The cursor

A cursor is a string, opaque to a client: keep the latest one received, and send it back as `after`. It promises that every event whose `ts` is before it was sent on this connection before the notification that carried it. So a replay from it may repeat events near it, and never skips one: **at least once**.

- **Dedupe by `(run, event.seq)`.** A run's `seq` counts its events 1, 2, 3, …, so the pair names an event, here and in `runs/`. A client that publishes onward makes it the message id: for NATS JetStream, `Nats-Msg-Id: <run>:<seq>`, whose duplicate window then drops a repeat; for CloudEvents, `id: <run>:<seq>`, with `source` the project and `type` from `event.type`.
- **What the cursor is now.** The daemon looks for other processes' writes at every `wake`, at each pass (its `--interval`) and at each subscribe ([Other processes' writes](#other-processes-writes)); each look brings the cursor up to 5 seconds before it started, the time a writer may take between stamping an event's `ts` and its line landing. Between looks, the daemon's own events carry the cursor of the last look. So a replay repeats at least the events of the 5 seconds before the last look, and more on a quiet daemon with a long `--interval`, which a client drops by `(run, seq)`.
- **The cursor never goes back, though the clock may.** A wall clock can step backwards (an NTP correction, a VM restored from a snapshot); an event stamped by it after the daemon issued cursor `C` could carry a `ts` before `C`, and a replay from `C` would skip it. So the daemon writes the latest cursor it has issued, its mark, to `.decree/open/.cursor` before sending it, and every writer of `events.jsonl` (the daemon, and the CLI's `cancel` and `retry`) stamps `ts` as the later of the clock and the mark. While the clock is behind the mark, events are stamped at the mark, in `seq` order still, until the clock catches up, and the daemon prints once, on stderr:

  ```text
  decree daemon: the clock is behind the event cursor by <d>; event times are held at the cursor until it catches up
  ```

  A writer reads the mark, then the clock immediately before its line's single write, with nothing that can block between them. The one window left: a writer stopped between reading the time and its write for longer than the cursor's 5-second margin (a process suspended, a machine swapping hard), while the daemon looks and issues a cursor past that time. Its event then carries a `ts` before a cursor already sent, and a replay from exactly that cursor misses it. It is the same window whether or not the clock stepped, 5 seconds wide, and a live subscriber still receives the event.

#### Replay

With `after`, the daemon first sends every event on disk whose `ts` is at least the cursor, from the runs in `open/` ([Open runs](messages.md#open-runs)) and from every run whose last event is from then on (it reads the last line of every run once per subscribe), then the live events, with no gap and no event both missed and not replayed in between: the subscription takes live events from before it reads `runs/`, and drops those the replay already sent. The replay keeps each run's `seq` order, interleaving runs by time, and each replayed event carries a cursor that keeps the promise above. The result's `cursor` is `after` (the replay starts there), or the position now if `after` is later than it.

`decree_prune` deletes old runs ([decree_prune](../../plugins/decree_prune.md)). A cursor older than the first event of every run still on disk replays what is there, and the result says so with `"truncated": true`: events between the cursor and the oldest run left may be gone. A project's very first runs, after a cursor taken before them, read the same way, since decree keeps no record of what it pruned.

#### Overflow

A run never waits for a client. Each subscription buffers at most **1024** notifications for a client that is not reading (beyond what the socket itself holds); the daemon waits for a slow reader for as long as the connection is open, and the buffer bounds how far behind it falls. One that falls further behind is sent a last notification, then nothing more:

```json
{"jsonrpc":"2.0","method":"events.overflow","params":{"cursor":"2026-12-05T08:07:52.120533Z"}}
```

`cursor` is that of the last event sent (or the result's, if none was). The client subscribes again with it as `after`, on this connection or another, and replay sends the rest. 1024 is a few minutes of a busy project's events, and about half a megabyte held per subscriber.

#### Other processes' writes

The daemon sends its own runs' events as it appends them. Another process's (`decree cancel` and `decree retry` from a shell, a second daemon, a script appending to its own log) are sent when the daemon next looks: at once at the `wake` those commands send, and otherwise at the daemon's next pass, at most `--interval` later. There is no faster look of its own: the daemon's own events are handed over as they are written, so a daemon with subscribers and nothing happening reads no run's log between passes. A look reads the new lines of each run in `open/`, and of each run folder created since the last look. The one write a look cannot see is to a finished run that `decree retry` reopens and a second daemon then runs to its end, all before this daemon's next look: the run is in `open/` only meanwhile. `retry`'s `wake` makes that look come at once, so the window is the moment between `retry`'s write and the look; a daemon that runs the retried run itself, or a `retry` over the socket, sends every line.

## Waking

The daemon sleeps between passes on one channel that carries both "a run stopped" and "wake": a request that queued something (`emit`, `reply`, `retry`) and every `wake` send the second, and the daemon runs its pass at once. `--interval` is the longest it sleeps with nothing to wake it (default `2s`). `daemon --once`'s waits, for runs to stop and for a timer, wake on the same channel, so a reply arriving while it waits on a timer is taken at once. A daemon with a `--machine` filter wakes for any message; one that is not its machine's stays in `inbox/` for the process that runs it.

## Errors

The spec's codes where one fits, and one of decree's in the implementation range. `data` says what failed: the message `decree` would print, or, for `-32001`, an object.

| Code | When | What the sender does |
| --- | --- | --- |
| `-32700` Parse error | The line is not JSON (or not UTF-8). `id` is `null`. | Fix the client. The connection stays usable. |
| `-32600` Invalid Request | Not a request object: no `"jsonrpc": "2.0"`, no string `method`, an `id` that is not a string, number or null, `params` that are not an object or array, an empty batch. | Fix the client. The connection stays usable. |
| `-32601` Method not found | A method other than `emit`, `reply`, `retry`, `wake`, `credits`, `credits.watch`, `events.subscribe`. | Fix the client. |
| `-32602` Invalid params | Params of the wrong shape, an unknown machine named to `credits`, `credits.watch` or `events.subscribe`, an `after` that is not a cursor, or what `decree emit`, `reply` or `retry` would refuse for anything but a full queue: an unknown machine, a param of the wrong type, a stale wait id, a second reply to one wait, a run that cannot be retried. | Do not send it again unchanged. |
| `-32001` Queue full | The machine's `queue` is full ([Concurrency](machines.md#concurrency)), as `decree emit`'s exit 75. `data` is `{ "machine": "<m>", "queue": <n> }`, `n` its bound. Nothing was queued. | Keep the message and send it again later: after the next `credits` notification that raises the machine's credits ([Using credits](#using-credits)). |
| `-32603` Internal error | An I/O failure. Nothing was queued. | It may be sent again. |

## Durability

An `id` in a result means the message survives a crash, a power loss included. decree writes a queued message to `inbox/.<id>.md.tmp`, `fsync`s it, renames it to `inbox/<id>.md` and `fsync`s `inbox/`, as Maildir delivery and a database commit do, and only then answers. Until the answer, the sender owns the message: a connection that breaks before it may or may not have queued it, so a sender that must not lose a message sends it again, with the same `idempotency_key` so it is queued once ([Retries](messages.md#retries)). Every path that queues a message (`decree emit`, `decree reply`, cron) writes it the same way.
