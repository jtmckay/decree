# Socket

A running daemon listens on a Unix domain socket in the project folder, `.decree/daemon.sock`, so a program that queues work (a front door such as decree-go, a script) hands it messages directly and the daemon starts their runs at once, not at its next poll ([D103](../decisions.md#d103-the-daemon-listens-on-a-socket-and-the-cli-wakes-it)). The protocol is [JSON-RPC 2.0](https://www.jsonrpc.org/specification), one JSON object per line, as MCP's stdio transport frames it. [`schema/v1/openrpc.json`](../../schema/v1/openrpc.json) describes the methods in [OpenRPC](https://spec.open-rpc.org/), as OpenAPI describes an HTTP API.

The socket is optional: everything it does, a file in `inbox/` and the commands in [cli.md](cli.md) do too. It saves a client the `decree emit` process, which loads and checks every machine before it writes one file, and the wait for the next poll.

## Where it is, and who owns it

- **Path.** `.decree/daemon.sock`. `decree daemon` and `decree daemon --once` listen on it while they run and remove it when they exit. `decree init`'s `.decree/.gitignore` lists `daemon.sock`, so a running daemon never makes the work tree look dirty; a project whose `.gitignore` predates it adds the line.
- **One owner per project.** At start a daemon connects to the path. If a daemon answers, this one runs without a socket and prints ``.decree/daemon.sock is served by another daemon; this one polls``, behind its usual prefix (`--once` prints it on stderr). If the connect is refused, the file is a crash's leftover: it is deleted and bound. Two daemons starting at once never both own it: the socket is bound under a temp name and hard-linked to the path, which fails if the path exists. Several daemons sharing a project with `--machine` filters ([Several processes](cli.md#several-processes)) share one socket, the first one's; the others poll.
- **A path too long.** A socket path must fit `sun_path` (108 bytes on Linux, 104 on macOS, with the final NUL). A project whose path is longer runs without a socket and says so, with the length, on the line after the start line.
- **Start lines.** `decree daemon` prints ``polling every <n>s`` first, behind its usual prefix, as before, then ``listening on .decree/daemon.sock`` or the reason it does not listen. `--once` prints only a reason.

## Access

Connecting is the same power as writing a message to `inbox/`, and no more. The socket's group is `inbox/`'s, and it is readable and writable (so connectable) by its owner when `inbox/` is writable by its owner, and by its group when `inbox/` is writable by its group; others never. With `inbox/` at `0755` the socket is `0600`; at `0775`, `0660`. A daemon not in `inbox/`'s group gives the socket to its owner only. The socket is given its mode before it is linked to its path, so it is never reachable with a wider one. See [SECURITY.md](../../SECURITY.md).

## Framing

- One JSON value per line, UTF-8, ended by `\n`; a value never holds a raw newline (JSON escapes them). A `\r` before the `\n` is ignored, and so is a blank line.
- Requests, notifications (no `id`), responses and batches (an array) are as the spec defines, in both directions on one connection. A notification is never answered; a batch of notifications only is not answered at all.
- A connection may send any number of requests; each is answered in the order received. Each connection is served on its own thread, so a slow client never delays another, or a run. A `credits` notification may come between two responses, never between a request and its response; a client tells them apart by `id` (a notification has none).
- A client must read what the daemon sends: a write to a connection that stays blocked for a second (the client reads nothing and its socket buffer is full) closes the connection.
- Params are by name, an object; an array is `-32602`. An unknown key in params is `-32602`.
- A line longer than 16 MiB is answered `-32600` and the connection closed.

## Methods

### `emit`

Queue a new message, as `decree emit` does, through the same function: the same checks on the target machine and its typed `params`, the machine's `queue` bound and `max_depth`. There is no emitting run, so the checks that need one (`emits`, the emitting state) do not apply, as when a person runs `decree emit` in a shell. Two forms:

- `{ "message": "<text>" }`: the text `decree emit` would read on stdin, a whole message whose frontmatter names the `machine`.
- `{ "machine": "<m>", "params": {…}, "body": "<text>" }`: as `decree emit --machine <m>` with the body on stdin; `params` and `body` are optional, and each param is a JSON value of the type the machine's `data` gives it.

Either form may add `traceparent` and `tracestate` (W3C Trace Context), as a script's `TRACEPARENT` and `TRACESTATE`: the run joins that trace ([Traces](observability.md#traces)); an invalid `traceparent` is left out.

```json
{"jsonrpc":"2.0","id":1,"method":"emit","params":{"machine":"develop","params":{"rounds":2},"body":"Add a --verbose flag.\n"}}
{"jsonrpc":"2.0","id":1,"result":{"id":"20261205T060511.812166Z-611573"}}
```

The result is sent only after the message is on disk ([Durability](#durability)).

### `reply`

Queue a reply to a waiting run, as `decree reply <to> <event> -m <note>` does, through the same function, including its refusal of a second reply to one wait id. Params: `to` (a wait id or a run id), `event`, optional `note`, and optional `traceparent` and `tracestate` as `emit` takes them.

```json
{"jsonrpc":"2.0","id":2,"method":"reply","params":{"to":"20261205T060511.812166Z-611573.w3","event":"approve","note":"Looks good."}}
{"jsonrpc":"2.0","id":2,"result":{"id":"20261205T060530.004211Z-1b9c0e"}}
```

### `retry`

Make an interrupted or finished run `pending` again, as `decree retry <id> [--state <s>]` does, through the same function ([Retry](cli.md#retry)). Params: `id`, optional `state`. Result `{}`.

```json
{"jsonrpc":"2.0","id":3,"method":"retry","params":{"id":"20261205T060511.812166Z-611573","state":"implement"}}
{"jsonrpc":"2.0","id":3,"result":{}}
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
- **When.** The daemon counts again when `inbox/`'s listing or a machine file changed, looking every 200 ms while a connection watches, and at once after a request or `wake` on the socket. A change made over the socket, a claim, and a `decree emit` from a shell (whose `wake` the daemon hears) reach watchers well within a second; a change by another process that sends no `wake` reaches them within 200 ms; an edited machine file is read again at that look, as the socket reads it for `emit`.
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

## Waking

The daemon sleeps between passes on one channel that carries both "a run stopped" and "wake": a request that queued something (`emit`, `reply`, `retry`) and every `wake` send the second, and the daemon runs its pass at once. `--interval` is the longest it sleeps with nothing to wake it (default `2s`). `daemon --once`'s waits, for runs to stop and for a timer, wake on the same channel, so a reply arriving while it waits on a timer is taken at once. A daemon with a `--machine` filter wakes for any message; one that is not its machine's stays in `inbox/` for the process that runs it.

## Errors

The spec's codes where one fits, and one of decree's in the implementation range. `data` says what failed: the message `decree` would print, or, for `-32001`, an object.

| Code | When | What the sender does |
| --- | --- | --- |
| `-32700` Parse error | The line is not JSON (or not UTF-8). `id` is `null`. | Fix the client. The connection stays usable. |
| `-32600` Invalid Request | Not a request object: no `"jsonrpc": "2.0"`, no string `method`, an `id` that is not a string, number or null, `params` that are not an object or array, an empty batch. | Fix the client. The connection stays usable. |
| `-32601` Method not found | A method other than `emit`, `reply`, `retry`, `wake`, `credits`, `credits.watch`. | Fix the client. |
| `-32602` Invalid params | Params of the wrong shape, an unknown machine named to `credits` or `credits.watch`, or what `decree emit`, `reply` or `retry` would refuse for anything but a full queue: an unknown machine, a param of the wrong type, a stale wait id, a second reply to one wait, a run that cannot be retried. | Do not send it again unchanged. |
| `-32001` Queue full | The machine's `queue` is full ([Concurrency](machines.md#concurrency)), as `decree emit`'s exit 75. `data` is `{ "machine": "<m>", "queue": <n> }`, `n` its bound. Nothing was queued. | Keep the message and send it again later: after the next `credits` notification that raises the machine's credits ([Using credits](#using-credits)). |
| `-32603` Internal error | An I/O failure. Nothing was queued. | It may be sent again. |

## Durability

An `id` in a result means the message survives a crash, a power loss included. decree writes a queued message to `inbox/.<id>.md.tmp`, `fsync`s it, renames it to `inbox/<id>.md` and `fsync`s `inbox/`, as Maildir delivery and a database commit do, and only then answers. Until the answer, the sender owns the message: a connection that breaks before it may or may not have queued it, so a sender that must not lose a message sends it again, and one that must not run it twice checks first (`decree status`). Every path that queues a message (`decree emit`, `decree reply`, cron) writes it the same way.
