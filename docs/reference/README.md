# decree 0.6 reference

decree runs durable state-machine workflows from plain files: every run is an append-only log that survives crashes and restarts and continues where it stopped. It needs no AI; when a workflow uses AI, models and people only pick among the options a state declares. decree is built from three building blocks: **messages** (markdown), **machines** (YAML statecharts) and **scripts** (executables, bash by default). This reference describes how each behaves. A small project with real files, frozen partway through its runs, lives in [`examples/project/`](../../examples/project/README.md) (three simple machines, a finished run, a waiting run and an interrupted run). Why decree works this way is in [the decision log](../decisions.md).

| File | Subject |
| --- | --- |
| [messages.md](messages.md) | Frontmatter, parsing, the lifecycle of a message, replies, the run lock, order files, cron files |
| [machines.md](machines.md) | Examples, `invoke`, keys, state, concurrency, the SCXML subset, rules, the machine schema, validation V1–V22, M2–M3, E1 and P1–P3 |
| [scripts.md](scripts.md) | Resolution, execution, environment (`.decree/.env`, a machine's `env_file`), a machine's files beside its scripts, declared environment, state, run-directory files, events from an invoke |
| [runs.md](runs.md) | The step loop, `check`, `model` and routers, sub-machines, `reply`, `events.jsonl` |
| [cli.md](cli.md) | Every command and its exit codes |
| [socket.md](socket.md) | The daemon's socket, `.decree/daemon.sock`: ownership, access, JSON-RPC framing, `emit`, `reply`, `retry`, `wake`, `credits` and `credits.watch` (flow control), `events.subscribe` (the run event stream, replay from a cursor), error codes, durability |
| [plugins.md](plugins.md) | The plugin file, official plugins, `extends`, needs, `source`, installing, converting a 0.5 project |
| [graph.md](graph.md) | `decree graph`: the Mermaid documents and how to view them |
| [observability.md](observability.md) | Shipping `events.jsonl` and script logs to Loki; the socket's event stream; traces: W3C Trace Context, `TRACEPARENT` and `traces.jsonl` for the OpenTelemetry Collector |
| [standards.md](standards.md) | The standards and prior art decree draws from, and where it deviates |

Related guides: [routers](../routers.md) (router machines for other models), [services](../services.md) (long-running services next to decree) and an [escalation ladder](../escalation.md) for a develop machine (rounds with a cheap agent, then Claude, then a person). What changed between releases is in the [changelog](../../CHANGELOG.md); the files below are versioned as [Versioning](#versioning) says.

## Terms

Machines follow W3C SCXML 1.0 (the State Chart XML recommendation): its terms, its transition semantics, and a strict subset of its features ([SCXML subset](machines.md#scxml-subset)). They are written in YAML, never XML. Anyone, human or AI, who knows SCXML knows how a decree machine behaves.

| Term | Meaning |
| --- | --- |
| Message | A markdown file: YAML frontmatter (structured) plus a body (unstructured task text). One message = one run. |
| Machine | A YAML statechart in `.decree/machines/<name>/machine.yml`: one SCXML document, written as YAML. A type, never an instance. |
| State | An SCXML state: atomic (does one step), compound (has child `states`) or final (`final: true`, ends the run). |
| Configuration | SCXML's term for the set of active states: the current atomic state and all its ancestors. |
| Script | An executable file in a machine's `.decree/machines/<machine>/scripts/`. Machines refer to scripts by name, never by path. |
| Invoke | A state's function, `invoke:` with one key naming its kind (`script`, `check`, `model`, `reply` or `machine`); `invoke: <name>` runs a script. An SCXML `<invoke>`: it runs while the state is active and its completion raises exactly one event. |
| `onentry`, `onexit` | Scripts run when a state is entered or exited: SCXML executable content in `<onentry>` and `<onexit>`. They produce no event. |
| Event | A name such as `done`, `error` or `pass` that selects a transition out of a state. |
| Transition | An entry under a state's `transitions:` mapping an event to a `target` state: an SCXML `<transition event target>`. |
| Data | A machine's typed, read-only values (`data:`), set from a message's `params`: SCXML `<data>`, initialised the way `<invoke><param>` initialises an invoked session. |
| Decision | A built-in function a state can invoke instead of a script: `check` (a deterministic condition), `model` (a router machine asks a model to pick an option) or `reply` (a reply, from a person or a program, picks an option). See [Invoke](machines.md#invoke-the-states-function). |
| Sub-machine | A machine a state invokes, `invoke: { machine: <name> }`: SCXML's nested session. It runs as a child run with its own folder and a `parent` reference; the final state it reaches is the parent state's event. |
| Router | A machine that answers a `model` request: it reads the request, asks a model however it likes, and writes a reply. Replaceable; the official plugin `decree_router` is the default one. |
| Run | One message moving through one machine (an SCXML session), stored in `.decree/runs/<message id>/`. |

## Architecture

decree splits structured from unstructured data across three blocks. Messages carry the task, machines carry the control flow, and scripts do the work. The LLM only ever chooses among edges a machine declares.

```text
            decree emit
  +-------------------------------+
  |                               v
  |   Message   (frontmatter = structured, body = unstructured)
  |      | names machine; decree mirrors state
  |      v
  |   Machine   (states, invokes, transitions)            <-- options / one event -->  model or reply
  |      | script name + DECREE_* env       ^ event: exit code or event file
  |      v                                  |
  +-- Scripts   (scripts/<name>, bash by default)
```

Everything that crosses a boundary is listed below. Nothing else crosses.

| From → to | What crosses, exactly | Reference |
| --- | --- | --- |
| Message → machine | Frontmatter `machine` and `params`. The body is passed through untouched. | [messages.md](messages.md) |
| Machine → script | A script name, plus the `DECREE_*` environment variables. | [scripts.md](scripts.md) |
| Script → machine | One event, from an invoke only: from the exit code, or the name it writes to `$DECREE_EVENT_FILE`. | [scripts.md](scripts.md#events-from-an-invoke) |
| Machine → model → machine | A `model` state's options with their descriptions, its `output` state's output and the message body. One event back, validated against the options. | [runs.md](runs.md#model) |
| Reply → machine | A reply message naming the wait id and one of the options of a `reply` state. | [messages.md](messages.md#replies) |
| Script → message | `decree emit` writes a new message to `inbox/`. Allowed only for machines in the state's `emits`. | [cli.md](cli.md) |

Three guardrails keep the blocks apart:

- Machines contain no code and no file paths.
- Scripts make no routing decisions beyond an invoke naming one event.
- Messages hold no graph data. decree mirrors the current `state` into the run's copy for humans; the run's `events.jsonl` is the record.

## File layout

Each building block has its own directory in `.decree/`:

```text
.decree/
  .gitignore                        # contains: inbox/, runs/, schema/, the .env* files but .env.example, attention/, process.log, daemon.sock, cache/, ai-use.md, and machines/** but each machine's order/, graph.md and *.git.* files
  inbox/                            # queued messages: *.md; files starting with "." are ignored
  runs/<message id>/                # one folder per run, created when the message is claimed
    message.md                      # the claimed message; decree mirrors frontmatter `state`
    events.jsonl                    # one JSON line per event: the run's record and its telemetry (runs.md)
    traces.jsonl                    # one OTLP/JSON span per line, as each span ends (observability.md, Traces)
    0001-<state>-<script>.log       # stdout+stderr of each script execution, numbered in run order
    .lock                           # held with flock by the process stepping this run (messages.md, Run lock)
    .running                        # the script running now: pid, state, phase, script, started_at, log (scripts.md)
    .event                          # the running invoke's DECREE_EVENT_FILE, deleted once read (scripts.md)
    dismissed.json                  # written by `decree dismiss`: when, and the note (cli.md, Dismiss)
    hold                            # written by a script (keep): the run's attention file holds its machine's group (cli.md, Attention)
  plugins/<machine name>.md         # committed: any of a machine, its scripts, cron files, state and order seeds as one file, installed by `decree install` into machines/<name>/ (plugins.md)
  machines/<machine name>/          # one folder per machine, holding everything it owns
    machine.yml                     # the statechart (machines.md); installed from plugins/, so git ignores it
    scripts/<name>                  # its executables; optional extension: verify.sh (scripts.md)
    scripts/*                       # also its helpers, config and data, which decree never runs (scripts.md, A machine's files)
    cron/*.md                       # cron templates; `machine:` defaults to this machine (messages.md, Cron files)
    state/                          # what the machine keeps between runs: $DECREE_STATE_DIR, declared under `state_files:`; never deleted by decree; *.git.* files committed (scripts.md, State)
    order/*.md                      # messages run in order at each daemon start by the official `decree_order` plugin; committed (messages.md, Order files)
    graph.md                        # written by `decree graph`; committed, so graphs render on GitHub (graph.md)
  system.md                         # written by `decree graph`: how machines emit to and invoke each other; committed
  schema/v1/*.schema.json           # written by `init` and `decree install`, for agents and offline editors; ignored by git (Schemas, below)
  .env                              # optional, never committed: KEY=value variables every script gets, secrets included (scripts.md, .env files)
  .env.<name>                       # optional, never committed: a machine's `env_file`, for that machine's scripts only
  .env.example                      # optional, committed: the template people copy to .env; decree never reads it
  cache/                            # optional, never committed: project-wide files no machine owns, such as a test tool's browsers; decree keeps cache/plugins/ there, its record of each plugin install (plugins.md), cache/slots/, the concurrency locks, cache/queues/, the queue locks (machines.md), cache/daemons/, which machines each running daemon runs (cli.md, Several processes), and cache/daemon.lock, the lock that decides which daemon owns daemon.sock (socket.md)
  archive/<name>/<time>.md          # written by `decree install`, never committed (its own .gitignore is `*`): what an install replaced, an installed copy edited in place (exported as a plugin file) or a plugin file, which `decree install <file>` restores (plugins.md)
  process.log                       # what `daemon` prints as runs go, its last 2 MiB, even with --quiet (cli.md, Output)
  daemon.sock                       # the socket a running daemon listens on, removed when it exits; never committed (socket.md)
  attention/<id>.md                 # a run that needs a person: what happened and the command; one that holds stops its group's runs (cli.md, Attention)
  open/<id>                          # empty: a run that has not finished, the runs a daemon pass reads; derived from the logs, safe to delete (messages.md, Open runs)
  open/.gitignore                    # a comment and `*`: the folder ignores itself, so .gitignore above does not list it; written when decree creates the folder
  keys/<sha256 of the key>           # an `idempotency_key` a message was queued with: the first id and the time, kept 24 hours; never committed (messages.md, Retries)
  keys/.gitignore                    # a comment and `*`: the folder ignores itself, so .gitignore above does not list it; written when decree creates the folder
```

`plugins/`, `system.md` and each machine's `order/`, `graph.md` and `state/**/*.git.*` are committed to git; `inbox/`, `runs/`, the rest of `machines/`, `cache/`, `archive/`, `process.log`, `daemon.sock`, `attention/`, `open/`, `keys/` and the `.env*` files but `.env.example` are not. A run folder may also hold `received/` (delivered replies, [Replies](messages.md#replies)), `request.json` and `reply.json` (in a router run, [Model](runs.md#model)).

### No configuration file

A project is machines, scripts and messages; there is no configuration file for decree. (The `.env` files hold variables for scripts; the only settings decree reads from them are its own `DECREE_*` variables, [Environment](cli.md#environment).) Each setting is a convention, a built-in limit or a variable:

| Setting | Instead |
| --- | --- |
| Router for `model` | A `model` with no `router:` uses the machine named `decree_router` ([Model](runs.md#model)), the official plugin `decree install decree_router` adds. |
| Default machine | None: every message names its machine with `machine:`. `decree emit`, cron files and `decree init`'s examples always do. |
| Retries | `attempts` in the script invoke, a number or a list of values; default 1 (no retry), as a Step Functions task without `Retry`; `backoff` beside it waits between them ([Two kinds of retry](machines.md#two-kinds-of-retry)). |
| Emit depth | `max_depth`, 10 unless `DECREE_MAX_DEPTH` sets it, from the shell or `.decree/.env` ([Environment](cli.md#environment)). |
| Log size | Each script log is capped at 2 MiB (2097152 bytes). |
| Sharing across projects | A plugin: one file, `plugins/<name>.md`, that holds a machine and its scripts folder ([plugins.md](plugins.md)). |

The daemon poll interval is the `decree daemon --interval` flag.

## Schemas

Every file decree reads or writes, and every document a command prints with `--format json`, has a JSON Schema (draft 2020-12). Their single source is [`schema/v1/`](../../schema/v1/) at the root of the decree repository, compiled into decree, so the published files and the binary's are the same bytes. Each schema's `$id` is its raw URL there, `https://raw.githubusercontent.com/jtmckay/decree/main/schema/v1/<path>` (such as `…/schema/v1/cli/check.schema.json`); editors find the machine schema through SchemaStore ([editors.md](../editors.md)). `decree init` and every `decree install` that succeeds write a local copy into `.decree/schema/v1/`, for agents and offline use, and remove anything else in `.decree/schema/`; `init`'s `.gitignore` lists `schema/`. When `.decree/schema/` exists, `decree check` warns when a file there is missing, out of date, or one decree does not write (such as the unversioned `schema/machine.schema.json` of earlier 0.5 builds); with no folder it says nothing. Every property has a description taken from this reference.

| Schema | Covers | Documented in |
| --- | --- | --- |
| `machine.schema.json` | A machine file, `machines/<name>/machine.yml`. Editors apply it by path ([Schema](machines.md#schema)). | [machines.md](machines.md) |
| `message.schema.json` | The frontmatter of an inbox message, order file, cron file or reply. | [messages.md](messages.md#frontmatter-keys) |
| `events.schema.json` | One line of `runs/<id>/events.jsonl`: the common fields, then one branch per `type`. | [runs.md](runs.md#eventsjsonl) |
| `request.schema.json` | A router run's `request.json`, including `reply_schema`. | [runs.md](runs.md#model) |
| `attention.schema.json` | The frontmatter of a file decree writes in `.decree/attention/`, for a run that needs a person. A `.md` file there that does not match it holds the queue. | [cli.md](cli.md#attention) |
| `plugin.schema.json` | The frontmatter of a plugin, `plugins/<name>.md`. | [plugins.md](plugins.md) |
| `reply.schema.json` | The general shape of a router's `reply.json`. The `reply_schema` in each request stays the exact schema for that request. | [runs.md](runs.md#model) |
| `cli/<command>.schema.json` | The document `decree <command> --format json` prints, for `check`, `status`, `emit`, `reply`, `retry`, `cancel`, `dismiss`, `pause` and `resume` (one file, `pause`), `graph`, `upgrade`, and `install`, `list` and `export` (one file, `plugin`). `status`'s `events` refer to `events.schema.json`. | [cli.md](cli.md#machine-readable-output) |

Beside them, `schema/v1/openrpc.json` describes the daemon socket's methods in OpenRPC ([socket.md](socket.md)); it describes no file, so `decree install` does not copy it.

The schemas describe shape; `decree check` stays the authority for meaning. The events, request and reply schemas list every field decree writes and allow no other, so decree's tests catch a field the reference does not document. A consumer should still ignore fields and event types it does not know, because `v1` may gain them.

## Versioning

The files above are decree's contract with editors, routers, dashboards and pipelines. Its version is in the schema path, `v1`, and in the `v` field of every event and request. The rule follows Semantic Versioning 2.0.0, with the version in the path as Kubernetes API groups do (`apps/v1`):

- Within `v1`, changes are additive only: new optional fields, new event types, new optional keys.
- A rename, a removal, or a change of meaning is `v2`: a new directory, `schema/v2/`, and `v: 2` in events.
- decree 0.x may still change `v1` before 1.0 (SemVer item 4: major version zero is for initial development), and every such change is listed in the [changelog](../../CHANGELOG.md).
