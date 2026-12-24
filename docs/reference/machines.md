# Machines

A machine is a YAML statechart in `.decree/machines/<name>/machine.yml`: an SCXML document written as YAML. It holds only structure: states, what each state invokes, and transitions from events to states. It never contains code or paths. Keys use SCXML's names (`initial`, `states`, `transitions`, `target`, `type`, `onentry`, `onexit`, `invoke`, `data`, `final`); a few decree extensions are marked as such.

Every state does one thing: it **invokes a function**, and the function's result is an event that picks the next state. A function is a script, one of decree's three built-in decision functions (`check`, `model`, `reply`), or another machine. As far as the machine is concerned, they are all just functions.

The first three examples are the machines of [`examples/project`](../../examples/project/README.md), each the simplest that does its job. The fragments after them show the building blocks a machine adds only when it needs them.

## Example: the smallest machine

```yaml
# Graph: graph.md
name: hello
description: Run one script.
initial: greet
states:
  greet:
    invoke: greet                  # runs .decree/machines/hello/scripts/greet*
    transitions: { done: done }    # exit 0 -> done; non-zero -> failed, implicitly
  done:   { final: true }
  failed: { final: true }          # every machine has one
```

## Example: an attempt list

```yaml
# Graph: graph.md
name: develop
description: Implement a message, then test it.
initial: implement
states:
  implement:
    invoke:                        # the local model fails often: try Claude second
      script: { name: implement, attempts: [local, claude] }
    transitions: { done: test }
  test:
    invoke: test
    transitions: { done: done }
  done:   { final: true }
  failed: { final: true }
```

## Example: asking a person

```yaml
# Graph: graph.md
name: deploy
description: Build, ask a person to approve, then ship.
initial: build
states:
  build:
    invoke: build
    transitions: { done: approval }
  approval:                        # a person picks one option; the run pauses for the reply
    invoke:
      reply:
        question: Ship this build?
        notify: notify_person
        timeout: 1d
    transitions:
      approve: { target: ship, description: Ship this build. }
      reject:  { target: rejected, description: Do not ship. }
  ship:
    invoke: ship
    transitions: { done: done }
  done:     { final: true }
  rejected: { final: true }
  failed:   { final: true }
```

## Example: composing machines

A state can invoke a whole machine. It runs as a child run, and the final state it reaches becomes this state's event: `done`, `rejected`, and `failed` as `error`.

```yaml
# Graph: graph.md
name: release
description: Implement a change, then deploy it.
initial: build
states:
  build:
    invoke: { machine: develop }
    transitions: { done: deploy }
  deploy:
    invoke: { machine: deploy }
    transitions: { done: done, rejected: done }
  done:   { final: true }
  failed: { final: true }
```

Keep a child machine's final states few and generic, such as `resolved`, `answered` and `failed`: V8 makes every caller handle every root final state of the child except `failed`, so each one is a transition every caller must have. A child that ends in `approved_by_lead`, `approved_by_owner` and `approved_late` asks each caller to tell them apart; one that ends in `approved` and records who and when in its events does not.

## Fragment: a compound state

A state with `states` is a compound state: its children run as one unit, starting at its `initial`. When a child final state is reached, decree raises `done.state.<id>`, which the compound state handles like any event. `onentry` and `onexit` scripts run every time a state is entered or exited, and report no event; at the machine's root they run once, when the run starts and after it ends.

```yaml
work:                              # compound: the implement/verify loop as one unit
  transitions: { done.state.work: done }   # raised when work reaches its own final state
  initial: implement
  states:
    implement:
      invoke: implement
      onentry: [snapshot]          # every entry: a new round
      onexit: [collect_logs]       # every exit
      transitions: { done: verify }
    verify:                        # script: names pass or fail
      invoke: verify
      transitions: { pass: verified, fail: implement }
    verified: { final: true }      # raises done.state.work
```

## Fragment: decisions

A `check` is deterministic; a `model` picks one of the state's transitions through a router machine, and is `unsure` below `min_confidence`; a `reply` waits until someone or something picks one. Here the `rounds_left` check reads `data`, a typed value a message's `params` can set (`data: { max_rounds: { type: int, default: 2 } }` at the machine's root).

```yaml
rounds_left:                       # deterministic check: true or false
  invoke:
    check: { visits: implement, less_than: { data: max_rounds } }
  transitions: { true: triage, false: review }
triage:                            # a model picks one option; below the floor it is unsure
  invoke:
    model:
      question: Should we implement again or split the work?
      min_confidence: 0.8
      output: verify
  transitions:
    retry:  { target: implement, description: The failures look fixable; implement again. }
    split:  { target: spawn_followups, description: The scope is too large; emit smaller follow-up messages. }
    unsure: review
review:                            # a person picks one option; the run pauses for the reply
  invoke:
    reply:
      question: Tests still fail. What next?
      notify: notify_person
      timeout: 2d
  transitions:
    approve: { target: verified, description: Good enough; commit it. }
    retry:   { target: implement, description: Try again; see my note. }
    reject:  { target: failed, description: Stop. }
```

## Fragment: emits

```yaml
spawn_followups:
  invoke: spawn
  transitions: { done: done }
  emits: [develop]                 # extension: machines its scripts may emit messages for
```

## Two kinds of retry

There are two retry mechanisms, and they mean different things. `attempts`, inside the script invoke, re-runs a crashing script in place: same state, no `onexit` or `onentry`. A transition back to an earlier state (`retry` in the decisions fragment) is a new round chosen by the machine, bounded there by the `rounds_left` check.

`attempts` is a number or a list. `attempts: 2` runs the script up to twice with `$DECREE_ATTEMPT_VALUE` unset. A list gives each attempt a value, in order, and its length is the limit, as a model gateway's fallback list (LiteLLM `fallbacks`, OpenRouter `models`):

```yaml
implement:
  invoke:
    script: { name: implement, attempts: [local, local, claude, local], timeout: 3h }
  transitions: { done: verify, error: ask_person }   # all four failed: a person
```

`implement` runs with `DECREE_ATTEMPT_VALUE=local`; if it exits non-zero or times out, it runs again with `local`, then `claude`, then `local`. The first attempt that ends in anything but `error` (`done`, or an event the script names) is the state's event; if all four fail, the event is `error`. Each entry matches `^[A-Za-z0-9][A-Za-z0-9._:/@-]{0,127}$`, so model ids such as `claude-opus-5-5` or `qwen3:8b` fit, and repeats are allowed. A new visit starts again at attempt 1; a script that should start higher on a later round reads `$DECREE_VISITS`.

Only `error`, a non-zero exit or a timeout, runs the next attempt. `done`, or any event the script names, such as `stop`, ends the list at once and goes to the state's `transitions`: with `attempts: [local, claude]`, a local model that writes `STOP` (and names `stop`) is never followed by Claude.

Use a list when the same step, with the same inputs and the same next state, is only done by something else: a stronger model, another host. Use a transition to a different state when what happens next differs: another script, a person, a step whose output the machine branches on.

**Waiting between attempts.** Attempts follow each other at once unless the script invoke has a `backoff`, for a failure that needs time to pass: a service restarting, a rate limit. It is a Step Functions `Retry`'s `IntervalSeconds`, `BackoffRate` and `MaxDelaySeconds` ([D114](../decisions.md#d114-backoff-waits-between-attempts-holding-nothing)):

```yaml
upload:
  invoke:
    script: { name: upload, attempts: 6, backoff: { initial: 30s, factor: 2, max: 10m } }
  transitions: { done: done, error: ask_person }
```

`upload` is tried again 30 s after its first failure, then after 1, 2, 4 and 8 minutes. `initial` is the first wait; each later one is `factor` times the one before (default 2; 1 waits the same each time), at most `max` (default: no limit). There is no jitter: the machine's `concurrency` already bounds how many runs try at once.

- Meanwhile the run is `waiting` and holds nothing: no slot, no lock. `decree status` shows the next attempt and when it runs, and `decree cancel` ends the run.
- The time is in the run's events, so a restart of the daemon keeps it: an attempt whose time passed while none ran starts at the next start. `decree daemon --once` waits for it.
- The state is not left: no `onexit`, no `onentry`, no new visit. The last attempt's failure is the state's `error` at once.
- A crash during a later attempt interrupts the run, as one during the first does; decree does not run the attempt again by itself.

A stronger model answering a weaker one's question (its `STOP`) is not an attempt: the question is a named event, so make it a transition to a child machine:

```yaml
implement:
  invoke:
    script: { name: implement, attempts: [local, local] }
  transitions: { done: gate, stop: escalate }
escalate:                        # a stronger model answers the local model's question
  invoke:
    machine: { name: escalate }
  transitions: { answered: implement }
```

The child reads the question from `$DECREE_PARENT_RUN_DIR/STOP`, appends the answer to `$DECREE_PARENT_RUN_DIR/plan.md`, which the next `implement` visit follows, deletes `STOP` and ends in `answered`; a child that ends in `failed` reaches the parent as `error`, which goes to `failed` implicitly. A child machine's final states are transitions every caller must handle, so keep them few.

## Invoke: the state's function

`invoke` is SCXML's `<invoke>`. Invoking another state machine is SCXML's own invoke type; the others are decree's, as SCXML lets each platform define types.

`invoke` is a map with exactly one key, which names the kind; its value is that kind's object. This is how serde writes an externally tagged enum, and how GitHub Actions tells a step's `uses` from its `run`. For `script` and `machine`, a bare name is short for `{ name: <name> }`, and `invoke: <script name>` is short for `invoke: { script: <script name> }`.

| `invoke` | SCXML `type` | What runs | Events it produces |
| --- | --- | --- | --- |
| `script: { name: <script>, attempts?: <int> \| [<value>, …], backoff?: { initial, factor?, max? }, timeout?: <duration> }` | `decree:script` | The script ([scripts.md](scripts.md)), once per attempt until one does not end in `error` (default 1 attempt; a list gives each its `$DECREE_ATTEMPT_VALUE`), `backoff` apart ([Waiting between attempts](#two-kinds-of-retry)), each stopped after `timeout` ([Durations](#durations), [Execution](scripts.md#execution)). | `done` (exit 0), `error` (non-zero), or the event the script names in `$DECREE_EVENT_FILE`. |
| `check: <condition>` | `decree:check` | decree evaluates the condition. Deterministic, no AI. | `true` or `false`. |
| `model: { question: <text>, router?: <machine>, min_confidence?: <0..1>, output?: <state> }` | `decree:model` | A router machine (default: the machine named `decree_router`) asks a model to pick one of the state's transitions ([Model](runs.md#model)). | One of the state's events; `unsure` if its confidence is below `min_confidence`; `error` if the router fails or replies with something that is not an option. |
| `reply: { question: <text>, notify: <script>, timeout?: <duration> \| timeout_at?: <file>[#<pointer>], attention?: <bool> }` | `decree:reply` | The `notify` script tells someone or something (a person, a UI, a program) that a reply is wanted; the run pauses until a reply picks one of the state's transitions, or until `timeout` passes ([Durations](#durations), [Replies](messages.md#replies)). `timeout_at`, instead of `timeout`, ends the wait at an instant a script wrote: a file in the run's folder holding an RFC 3339 instant, or `<file>#<JSON Pointer>` for one in a JSON file, such as `job.json#/due`, read when the wait starts, as the Step Functions Wait state's `TimestampPath`; with no instant there, the event is `error` at once. `attention: false` marks a wait that needs no person, one only programs answer, such as a short `timeout` used as a timer: it gets no file in `.decree/attention/` and no `Waiting:` line ([Attention](cli.md#attention)). This is BPMN's receive task and the AWS Step Functions callback pattern, with the wait id as the task token ([Standards](standards.md)). | One of the state's events; `error` on timeout. |
| `machine: { name: <machine>, params?: {…} }` | `http://www.w3.org/TR/scxml/` (SCXML's own: a child state machine) | The machine runs as a child run ([Sub-machines](runs.md#sub-machines)). | The id of the root final state the child reached; `failed` becomes `error`. |

A state with no `invoke` and a `done` transition passes straight through (SCXML's eventless transition).

**Choices.** For `model` and `reply`, `question` is what is being decided, and the options are the state's transitions, except `unsure` and `error`. Each option must have a `description`. The question and the options with their descriptions are exactly what the model, or whoever replies, sees, so write them to stand alone. They map directly onto decision models: TypeSafe Jev's `instructions` and `criteria`, GLiNER2's described labels, and the question-and-answers of OpenAI's Decisions API. Write prose (`question`, `description`) in block style, one key per line, so no character in it can end a YAML flow map.

**Output.** `output` names a state with a script invoke; a `matches` condition and a model read that state's latest script output, as logged (stdout and stderr, interleaved as written). A model sees only what it is given: that output, if `output` is named, and the message body. Without `output`, the request's `input` is empty.

**Conditions** are typed objects with exactly one subject and one operator, so the YAML parser and `decree check` catch mistakes:

| Subject | Value | Operators |
| --- | --- | --- |
| `output: <state>` | That state's latest script output, as logged (Output, above). The state must have a script invoke. | `matches` |
| `data: <name>` | A `data` value. `int` and `number` data compare numerically, with an int, a float (`number` data only) or each other. | `equals`, `not_equals`, `less_than`, `at_most`, `more_than`, `at_least`; `matches` for `string` data |
| `visits: <state>` | How many times that atomic state was entered in this run, since its last retry ([Visits](runs.md#step-loop)). | the comparison operators |
| `confidence: <state>` | The latest `model` decision's confidence in that state, 0 to 1 (0 if the router reported none). | the comparison operators |

For example `{ output: read_text, matches: '(?i)invoice' }`, `{ data: file, matches: '\.pdf$' }`, `{ visits: implement, less_than: { data: max_rounds } }` or `{ confidence: big_model, at_least: 0.4 }`. The comparison operators are `equals`, `not_equals`, `less_than`, `at_most`, `more_than` and `at_least`; `matches` is only an operator. `<value>` is a literal or `{ data: <name> }`. Regular expressions use the `regex` crate's syntax and match anywhere unless anchored. There is no `and`/`or`: to test two things, use two `check` states in a row.

**Escalation** is a chain of states, cheapest first, each passing what it cannot decide to the next: `false` from a `check`, `unsure` from a `model` below its `min_confidence`. A `confidence` check after `unsure` splits the rest into bands (worth asking a person, or not). [Router machines](../routers.md#cheap-model-first-stronger-model-when-unsure) shows a ladder that goes from a small model to a large one, then to a person.

## Durations

A duration is a whole number of at most 9 digits followed by one unit: `s` (seconds), `m` (minutes), `h` (hours) or `d` (days), such as `90s`, `10m`, `12h` or `7d`. There are no fractions (`1.5h`), no combinations (`1h30m`), no other units (`1w`), no sign (`-1m`) and no bare numbers (`10`); write `90m` or `5400s` instead. It is the format of Kubernetes and Go durations (`time.ParseDuration`), restricted to one whole-number term. A machine's `timeout` and the `decree daemon --interval` flag ([cli.md](cli.md)) take it, through one parser, and the `prune` plugin's `PRUNE_OLDER_THAN` the same strings.

## Keys

"SCXML" gives the element or attribute a key stands for; "extension" marks keys SCXML does not have.

| Where | Key | Type | SCXML | Meaning |
| --- | --- | --- | --- | --- |
| Root | `name` | string | `<scxml name>` | Must equal the file stem. `^[a-z][a-z0-9_]*$`. |
| Root | `description` | string | extension | Required. Used in prompts, `decree status` and graphs. |
| Root | `data` | map of name to `{type, default, enum?, description?}` | `<datamodel><data id>` | Optional. `type` is `string`, `int`, `number` (a JSON number: an int or a float, as in JSON Schema) or `bool`. `default` is required and must match `type`. `enum`, on `string` data only, is a non-empty list of distinct strings, as in JSON Schema: the `default` and every `params` value must be one of them. `description`, as in JSON Schema, says what the value is for, to whoever sends the message: a person, or a program that offers the machine to one, such as an MCP server; it is not empty (V14) and changes nothing in a run. A message's `params` override the defaults; nothing else changes them. |
| Root | `state_files` | map of name to description | extension | Optional. What the machine keeps between runs in `.decree/machines/<machine>/state/` ([State](#state)). Each name is a file or folder directly in that folder, `^[A-Za-z0-9][A-Za-z0-9._-]*$` (no `/`); each description is a non-empty string (V14). |
| Root | `concurrency` | integer, at least 1 | extension (Step Functions Map's `MaxConcurrency`) | Optional, default 1. How many runs of this machine may execute at once, across every process ([Concurrency](#concurrency), V14). |
| Root | `concurrency_group` | name | extension (GitHub Actions' `concurrency.group`) | Optional. Machines naming the same group share its slots ([Concurrency](#concurrency), V14, V20). |
| Root | `queue` | integer, at least 1 | extension (RabbitMQ's `x-max-length` with `overflow: reject-publish`) | Optional, no bound by default. How many of this machine's messages may wait in `inbox/`, unclaimed; a new one for a full queue is refused ([Concurrency](#concurrency), V22). |
| Root | `env_file` | string | extension (Docker Compose's `env_file`) | Optional. A dotenv file in `.decree/`, `.env.<name>` (V14), whose variables this machine's scripts get, over `.decree/.env` and the process environment; no other machine's scripts get them ([`.env` files](scripts.md#env-files)). |
| Root | `onentry`, `onexit` | list of script names | extension (`<scxml>` has neither; they act like a top-level compound state around all others) | Optional. Root `onentry` runs once when the run starts (and again when `decree retry` continues it); root `onexit` runs once after a root final state is entered. |
| Root | `initial` | state id | `<scxml initial>` | Required. Must be a direct child in `states`. |
| Root | `states` | map of id to state | child `<state>` and `<final>` | Required. The map key is the state's `id`. |
| State | `final` | `true` | `<final>` | Marks a final state. Final states may only have `description`, `onentry` and `emits`. |
| State | `description` | string | extension | Optional. |
| State | `invoke` | script name, or a map with one key: `script`, `check`, `model`, `reply` or `machine` | `<invoke type>` | Optional on atomic states (above). `attempts`, `backoff` and `timeout` go inside it. |
| State | `onentry`, `onexit` | list of script names | `<onentry>`, `<onexit>` | Optional. Run every time this state is entered or exited. |
| State | `initial`, `states` | as root | `<state initial>`, child states | Present together on compound states, absent on all others. |
| State | `transitions` | map of event to target | `<transition event target type>` | Short form `event: target`, or long form `{target, description, type}`. Not allowed on final states. |
| State | `emits` | list of machine names | extension | Machines this state's scripts may emit messages for. Enforced by `decree emit`, drawn by `decree graph`. |

## State

A machine that remembers something from one run to the next keeps it in its state folder, `.decree/machines/<machine>/state/`, which its scripts find as `$DECREE_STATE_DIR` ([State](scripts.md#state)), and says so under `state_files:`, so the machine file shows what it remembers and where:

```yaml
state_files:
  seen.tsv: Links already sent, so an item is never in two issues. gather reads it; deliver appends.
```

Each name is a file or folder directly in the state folder; its description says what it is and which states read or write it. `decree graph` shows the names in a note on the machine, `state_files: seen.tsv` ([Graph](graph.md)).

What goes in the state folder is what the machine itself reads back in a later run: what it has seen, sent or counted. [State](scripts.md#state) says what else goes where, which files in it are committed, that it holds data and never code, and what `decree check` warns about.

## Concurrency

Runs of different machines execute at once, and a machine says how many of its own may: `concurrency: <n>`, 1 by default ([D89](../decisions.md#d89-machines-run-at-once-each-saying-how-many-of-itself)). A run *executes* from when it is claimed or continued until it finishes, waits (for a reply, a timer or a child run) or is interrupted; a waiting run holds nothing, so a hundred leases waiting in line cost no slot. A machine at its limit keeps its messages in `inbox/`, unclaimed and in order, and its `pending` runs pending, while every other machine goes on.

```yaml
concurrency: 4          # at the machine's root: four of its runs at once
```

Machines that must not run beside each other, such as those editing one git work tree, name one `concurrency_group`: they share its slots, so at most `concurrency` runs of all of them execute at once. Every machine of a group gives the same `concurrency` (V14), 1 by default, which makes the group a mutex, as GitHub Actions' `concurrency.group` is. The official `decree_develop` (and its variants), `decree_qa` and `decree_infra` are in group `worktree`, and so is a plugin that extends one.

A child run takes a slot of its own machine (or group), waiting for one while its parent keeps its own; a run of this process waiting for a slot goes before a new message is claimed. A child that waited (for a reply, a timer) and then finishes leaves its parent `pending`, and the dispatcher continues the parent in a run of its own holding its own slot, as any pending run. So a wait for a slot always runs from parent to child, and V20 forbids any cycle of invokes between slots, counting each group as one (lock ordering): no two runs ever wait for each other's slot.

A machine may also bound its queue: `queue: <n>` at its root, beside `concurrency`, lets at most `n` of its messages wait in `inbox/`, unclaimed ([D102](../decisions.md#d102-a-full-queue-refuses-a-new-message-with-exit-75)). Without it the queue has no bound. A sender such as an HTTP front door or a NATS consumer owns a message until decree has it; a full queue refuses the message rather than growing, so the sender keeps it and tries later, as RabbitMQ's `x-max-length` with `overflow: reject-publish` refuses a publish.

```yaml
concurrency: 4
queue: 100              # at most 100 of its messages wait in inbox/
```

- **What counts:** each `inbox/*.md` whose `machine` is this machine and that is not a reply (`to:`). A run being executed, waiting or `pending` was claimed and does not count. A machine of a `concurrency_group` bounds only its own messages.
- **Who is refused:** `decree emit`, from a person or a script, queues nothing and exits 75 (sysexits.h `EX_TEMPFAIL`, try again later; [CLI](cli.md), [Scripts](scripts.md#example-scripts)). A cron file that fires into a full queue is skipped, with a line on stderr, and its next firing tries again; an `@reboot` file likewise.
- **Who is not:** a reply answers a run that already exists, and is always queued. A file a person or program writes straight into `inbox/` is already there: it is not refused, and it counts, so later emits are refused until the queue drains. A child run of a `machine` invoke is written straight to `runs/`, never through `inbox/`, so it is not bounded. An order file's run is queued with `decree emit`, so it counts: when its machine's queue is full, `decree_order` queues nothing, says so, and the next start tries again ([Order files](messages.md#order-files-run-in-order-at-each-start)).
- **Across processes:** a writer holds an exclusive `flock` on `.decree/cache/queues/<machine>.lock` while it counts and writes, so two emits that each see one free place never both queue. The lock sits beside the concurrency slots in `cache/`, never in `inbox/`, which holds only messages. `decree status` shows each bounded machine as `<waiting>/<n>` under `Queued:`.

The limit holds across every `decree` process sharing the project: each slot is a lock file, `.decree/cache/slots/machine/<machine>/<k>.lock` (or `group/<group>/`), held with `flock` while a run executes, and freed when its process ends, even by a crash. `decree status` shows, under `active`, how many runs of each machine execute and its limit, and for a machine in a group, how many of the group's (`group_running`).

## SCXML subset

decree implements SCXML's semantics (the algorithm in Appendix D, "Algorithm for SCXML Interpretation") for exactly this subset:

| SCXML feature | In decree |
| --- | --- |
| `<scxml>`, `<state>` (atomic and compound), `<final>` (at any level), `initial` | Yes. |
| `<transition event target type>` on atomic and compound states | Yes. One transition per event per state (a map), always with a target. `type: internal` as in SCXML. |
| Event matching | SCXML's: a transition's event matches an event with the same name, or one that extends it after a `.` (`done.state` matches `done.state.work`). The active state's transitions are checked first, then each ancestor's, innermost first. |
| `done.state.<id>` | Yes: raised when a compound state's own final child is entered, and handled before anything else. |
| `<invoke type>` | Yes: one per atomic state, its kind the key under `invoke`: a child machine (SCXML's own type), or `decree:script`, `decree:check`, `decree:model` or `decree:reply` (above). The invoked function's result is an event sent to the machine, as SCXML invoked services send events to their parent. Script completion is `done` (SCXML `done.invoke.<id>`); failure is `error` (SCXML `error.execution`). |
| External events | Yes: a `reply` invoke receives the reply as an external event ([Replies](messages.md#replies)). |
| `<onentry>`, `<onexit>` | Yes, as lists of scripts. |
| Eventless transitions | Only `done` on a state with no `invoke`. |
| Data model | A custom data model (SCXML allows these through the `datamodel` attribute): read-only typed `data`, plus `visits`. Conditions are evaluated by `check` invokes, not on transitions. |
| `cond` on transitions | No. A decision is a state of its own (a `check`, `model` or `reply` invoke), so every transition is unconditional. |
| `<parallel>`, `<history>` | No. A run is always in exactly one atomic state, which is what `events.jsonl` records. |
| `<send>`, `<raise>`, `<assign>`, `<script>`, `<if>`, `<foreach>`, `<log>`, `<cancel>`, `<donedata>` | No. A script's named event replaces `<raise>`; `decree emit` replaces `<send>` to other sessions; `data` is read-only. |
| Targetless transitions | No. |
| `<onentry>`, `<onexit>` on `<scxml>` | Not in SCXML. decree's root `onentry`/`onexit` (Keys) are an extension that behaves like a top-level compound state around all others. |
| `<onexit>` on `<final>` | No (V7). A final state has `onentry` only. |
| Unhandled events | Differs. SCXML discards an event no transition matches; decree turns it into `error`, and an unhandled `error` goes to `failed` (Rules), so a run never stalls on an invoke result. |
| `error.execution` in `<onentry>` | As SCXML: the failing block stops, entry completes, then `error` is handled ([Events from an invoke](scripts.md#events-from-an-invoke)). One difference: a failing `onentry` on a root-level final state moves the run to `failed`, where SCXML would already have terminated. |
| Result of a child machine | Differs. SCXML sends `done.invoke.<id>` (with `<donedata>`); decree sends the name of the child's root final state, `failed` as `error` (Invoke). |
| XML | Never. YAML is the only syntax. |

Where SCXML leaves a choice to the platform, decree's choice is in this reference. Anything outside the subset fails validation with a message that names the SCXML feature and the decree alternative, for example `cond on a transition is not supported: make the decision a state with invoke: { check: ... }`.

## Rules

- **State ids are unique across the whole machine,** as SCXML requires. A target is always a bare state id.
- **Events.** Script events are described in [Events from an invoke](scripts.md#events-from-an-invoke). Decision events are listed in the Invoke table. `done.state.<id>` is raised by decree. Event names match `^[a-z][a-z0-9_]*(\.[a-z0-9_]+)*$`. Events a script names and `model` or `reply` options may not be `error`, `unsure`, or start with `done.` or `error.`, nor may an option be `done`; a script that names `done` gets `done`, as if it named nothing; `true`, `false`, `yes` and `no` are ordinary event names.
- **Selecting a transition.** For an event, check the current atomic state's `transitions`, then its parent's, up to the root, and take the first match (Event matching, above). Within one state, no transition's event may extend another's (`done` beside `done.state.work`): SCXML would pick by document order, which a YAML map does not keep (V21).
- **Unhandled events.** If `error` matches nothing, the target is the root-level final state `failed`. Every machine must have it. (Like a Step Functions `Catch` on `States.ALL`.) Any other event that matches nothing becomes `error`.
- **`visits.<state>`** is how many times that state has been entered in this run since its last `decree retry`, derived from `events.jsonl` ([Step loop](runs.md#step-loop), Visits).
- **Exit and entry order** is SCXML's. The transition domain is the deepest compound state (or the root) that is a proper ancestor of both the source and the declared target; for a `type: internal` transition from a compound state to one of its descendants, it is the source itself. Exiting runs `onexit` from the innermost active state outward, stopping below the domain. Entering runs `onentry` from the outermost new state inward, then follows `initial` down to an atomic state. A self-transition therefore exits and re-enters its state.


## YAML

Machines are YAML 1.2. In YAML 1.2, `true:` and `false:` as map keys are booleans; decree reads a boolean key in `transitions` as the event name `true` or `false`, so `transitions: { true: a, false: b }` works without quotes. YAML 1.1 tools (PyYAML, some editors) also read `on`, `yes` and `no` as booleans, the "Norway problem" `serde_norway` is named after. decree reads them as strings.

Unknown keys fail validation everywhere: at the root, in a state, a `data` entry, a long-form transition, every `invoke` object and every condition, so a misspelled key never falls back to another meaning (V19). A condition's `<value>` is a literal (int, float, string, bool) or `{ data: <name> }`; floats appear only in `confidence` conditions and conditions on `number` data.

**Style.** Decision invokes, and anything holding prose (`question`, `description`), use block style. Short structural maps (`transitions: { done: verify }`, `{ final: true }`) may stay inline. Inside a state, keys go in this order: `description`, `invoke`, `onentry`, `onexit`, `transitions`, `emits`, then `initial` and `states` for a compound state. Defaults are not written out (no `attempts: 1`). Prose with `: ` in it (`description: Step one: build`) is not valid YAML as a plain value: quote it (`description: "Step one: build"`) or write it as a folded block scalar, `description: >-` with the text indented on the lines below. `decree check` says so at the line.

**Start simple.** Write the most naive machine that does the job: one state per script, in a straight line, ending in `done`. Add decisions, loops, `data`, `attempts`, `backoff`, `timeout`, child machines or `emits` only when someone asks for them or a run has shown they are needed, and say why in the state's comment. The cheapest fix comes first: change the script, then `attempts`, then a transition on an event the script names, then a `check`, a `model` or `reply` decision, and last a child machine.

## Schema

decree has a JSON Schema (draft 2020-12) for every file it reads or writes ([Schemas](README.md#schemas)): among them `machine.schema.json` for machine files and `message.schema.json` for message frontmatter ([messages.md](messages.md)). They are compiled into decree and published at a stable URL, `https://raw.githubusercontent.com/jtmckay/decree/main/schema/v1/machine.schema.json` for the machine schema. `decree init` and `decree install` write a local copy into `.decree/schema/v1/`; the copy is optional and ignored by git, and `decree check` warns that it is missing or out of date only when `.decree/schema/` exists. Every property has a description taken from this reference, and the schemas carry examples, so they are one precise contract for people, editors and models alike.

**Editors.** Machines carry no schema line. Editors that read SchemaStore, such as VS Code with the YAML extension by Red Hat and JetBrains IDEs, apply the machine schema to `.decree/machines/*/machine.yml` by path, then complete keys, show each key's description on hover, and underline a misspelled key or a wrong value as you type. Until decree's entry is in SchemaStore, or offline, map the schema in your editor's settings, or put the per-file line above a machine's `# Graph:` line; both ways work ([editors.md](../editors.md)):

```text
# yaml-language-server: $schema=../../schema/v1/machine.schema.json
```

That path is relative to the machine file, so it needs the local copy, which `decree install` writes. The language server does not read Markdown, so message frontmatter is checked by `decree check`, or by any JSON Schema validator given `message.schema.json`.

**Models.** A model that writes or edits a machine reads `.decree/schema/v1/machine.schema.json` first, writes against it, and runs `decree check` after.

**What the schema checks** is everything about one file's shape: its keys and their types, required keys and unknown keys (V19, including each shape an earlier format used), each `invoke` kind and its short forms, transitions in short and long form (with `true:` and `false:` keys read as the event names), conditions with exactly one subject and one operator that subject takes and a value of the right type (V10), the name patterns (V1, V2, V18, script and machine names), the ranges of `min_confidence` and `confidence` values (V10, V16), the root-level final state `failed` (V5), which keys each kind of state may have (V6, V7, `type: internal` only on a compound state for V17), the options of a `model` or `reply` state (at least two, each with a `description`, none reserved; V8, V18), `true` and `false` rather than `yes` and `no` on a `check` state (V8), `data` defaults of their `type`, with `enum` a non-empty list of distinct strings on `string` data only, and `store` names and their non-empty descriptions (V14). A message has one of two shapes: a message that names its `machine`, or a reply with `to` and `event`.

**What only `decree check` checks** is what a schema of one file cannot see: whether a name resolves (`initial` V3, targets V4, `output` V9, the `data`, `visits` and `confidence` a condition names and the types it compares V10, that a `data` default is one of its `enum` values V14, scripts V12, `emits` V13, `router`, `machine` and `params` V16, a message's machine and params M2–M3), that `name` equals the file stem (V1), that state ids are unique across nesting levels (V2), reachability (V11), `done.state.<id>` handling (V15), events handled through an ancestor (V8), that an internal transition targets a descendant (V17), cycles (V20), overlapping events (V21), that a regular expression compiles in the `regex` crate's syntax (V10), that a cron file has a `cron:` expression that parses or is `@reboot` (M3), that the `.env` files are valid dotenv files (E1), and that a value written `1.0` is not an int (JSON Schema counts it as an integer).

The schema never accepts a machine that `decree check` rejects for its shape. It is stricter than the parser in three corners, as this reference is: a string key holds a string (`description: 123` is not one), `final` is only ever `true`, and a final state has no `onexit`, `transitions` or `states` at all, not even empty ones.

## Validation

`decree check` runs every rule below, plus the message checks M2–M3, the `.env` check E1 and the plugin checks P1–P3 ([plugins.md](plugins.md#checks)), and warns (without failing) when a machine's `graph.md` or `.decree/system.md` is missing or differs from what `decree graph` would write, or `.decree/schema/`, when it exists, from what `decree install` would write, or when a machine's `state/` holds what its `state_files:` does not declare ([State](#state)), or when an `.env` file uses a variable that is not set, a machine's `env_file` does not exist, or `.decree/.gitignore` does not list `.env*` while an `.env` file exists ([`.env` files](scripts.md#env-files)), or when a project has `plugins/` and a machine that no plugin installed. `daemon` run V1–V22 and E1 at start; any failure stops startup. Error format: `<path relative to .decree/>: <state path or line>: <message>`.

| Rule | Check |
| --- | --- |
| V1 | `name` equals the file stem and matches `^[a-z][a-z0-9_]*$`. |
| V2 | State ids match the same pattern and are unique across the machine. |
| V3 | Root and every compound `initial` names a direct child. |
| V4 | Every transition target exists. |
| V5 | A root-level final state named `failed` exists. |
| V6 | Compound states have `initial` and `states`, and no `invoke`. |
| V7 | Final states have only `final`, `description`, `onentry` and `emits`. |
| V8 | Decision and sub-machine states cover their events: a `check` state handles `true` and `false` (one still written with `yes` and `no` is told to rename them); a `model` state with `min_confidence` handles `unsure`; a `model` or `reply` state has a `question` and at least two options, each with a `description`; a `machine` state handles every root final state of the child except `failed`. |
| V9 | Every `output`, in a condition or a `model`, names a state with a script invoke. |
| V10 | Every condition has exactly one subject (`output`, `data`, `visits` or `confidence`) and exactly one operator that subject takes; `visits` names an atomic state; `confidence` names a `model` state and compares to a number from 0 to 1; `data` names existing data, compared to a value of its type, or with `matches` to a regex when its type is `string`; every `matches` compiles as a regular expression. |
| V11 | Every state is reachable from root `initial`, and every non-final state can reach a root-level final state. |
| V12 | Every script name (`script`, `notify`, `onentry`, `onexit`, root `onentry`, `onexit`) resolves to exactly one executable file ([Resolution](scripts.md#resolution)); a `reply` has a `notify` script. |
| V13 | Every `emits` entry is an existing machine name. |
| V14 | Every `data` default matches its `type`. `enum` appears only on `string` data, is a non-empty list of distinct strings, and holds the `default`. A `data` entry's `description`, if any, is not empty. Every `state_files` name matches `^[A-Za-z0-9][A-Za-z0-9._-]*$`, a file or folder directly in the state folder, and has a non-empty description. An `env_file` matches `^\.env\.[A-Za-z0-9][A-Za-z0-9._-]*$` and is not `.env.example`: a file directly in `.decree/` that `.gitignore`'s `.env*` keeps out of git. `concurrency` is a whole number of at least 1, `concurrency_group` matches `^[a-z][a-z0-9_]*$`, and every machine of a group gives the same `concurrency`, the group's number of slots. |
| V15 | Every compound state with a final child handles `done.state.<id>`, itself or through an ancestor, so the run cannot stall. |
| V16 | Every `router` and `machine` names an existing machine, and a machine named `decree_router` exists if any `model` names no router; `params` are valid for the child's `data`; `min_confidence` is between 0 and 1; every `timeout` is a [duration](#durations); a `reply` has at most one of `timeout` and `timeout_at`, whose file is a plain path in the run's folder and whose part after `#`, if any, is a JSON Pointer; `attempts` is a positive integer or a non-empty list of values that match `^[A-Za-z0-9][A-Za-z0-9._:/@-]{0,127}$`; a `backoff` has an `initial` of at least 1s, a `factor` of at least 1, a `max` no shorter than `initial`, and `attempts` of 2 or more beside it; `attempts`, `backoff` and `timeout` appear only inside a `script` invoke (and `timeout` inside a `reply`), which the parser enforces with V19. |
| V17 | `type: internal` appears only on a compound state's transition whose target is one of its descendants. |
| V18 | Event names follow the Rules (a boolean key in `transitions` is the event `true` or `false`); no reserved name is a script-named event or a `model` or `reply` option. |
| V19 | Nothing outside the SCXML subset: unknown keys fail with the name of the SCXML feature, when there is one, and the decree alternative. Each shape this format replaced fails with the one to write instead: `choose` (`model:` or `reply:`), `person:` (`reply:`, and its `ask:` is `notify:`), `input` (`output`), a bare `matches` (`{ output: <state>, matches: … }`), `max_attempts` anywhere (`attempts: <n>` or `attempts: [<value>, …]`, inside `invoke: { script: … }`), `timeout_s` on a state (inside `invoke: { script: … }`), `timeout_s` in an invoke (`timeout: <n>s\|m\|h\|d`) and `{ machine: x, params: … }` (`{ machine: { name: x, params: … } }`). |
| V20 | No cycle of `machine` and `router` invokes: a machine never invokes itself, directly or through others. No chain of invokes leads from a machine's slots back to the same slots, counting each `concurrency_group` as one: a machine never invokes, directly or through others, one in its own group, and two groups never each invoke a machine of the other. |
| V21 | Within one state, no transition's event equals another's followed by `.` and more (`done` and `done.state.work`), so at most one of a state's transitions matches any event. |
| V22 | `queue` is a whole number of at least 1. |
| M2 | Every `inbox/*.md` parses, names a known machine in `machine:` (or is a reply, with `to:`), and has valid `params` for that machine's `data`, and an `idempotency_key`, if it has one, of 1 to 255 printable ASCII characters ([Retries](messages.md#retries)). |
| M3 | Every cron file, `machines/<name>/cron/*.md`, passes the same checks, with `machine` defaulting to `<name>`, and its `cron:` expression parses or is `@reboot`. |
| E1 | `.decree/.env` and every machine's `env_file`, each if it exists, is a dotenv file: each line is blank, a `#` comment or `KEY=value` (optionally after `export `, the value optionally in matching single or double quotes, and interpolated unless single-quoted: `${VAR}`, `$VAR`, `${VAR:-default}`, `${VAR-default}`, `$$`); each key matches `^[A-Za-z_][A-Za-z0-9_]*$` and is not `DECREE_*`, `TRACEPARENT` or `TRACESTATE`, except that `.decree/.env` may set `DECREE_MACHINES`, `DECREE_EXCLUDE_MACHINES` ([Several processes](cli.md#several-processes)) and `DECREE_MAX_DEPTH`, a whole number of at least 1 ([Environment](cli.md#environment)). |
| P1 | Every `plugins/*.md` follows the plugin schema: `name` equals the file stem and matches `^[a-z][a-z0-9_]*$`, and starts with `decree_` only for an official plugin this decree ships; `extends` names another plugin, not itself, not a library, with no loop; `source` is an https:// URL; `machine` is a mapping without `name`; each `scripts` path is a plain relative path (no `..`, `.`, empty parts or leading `/`) to the file's text, or `null` in a plugin that extends another; `needs` lists distinct plugin names, or one-key maps `{<need>: <plugin>}`; no other key. |
| P2 | Every plugin a plugin `needs` or `extends` is in `plugins/`. |
| P3 | An official plugin (`decree_*`) is this decree's copy, in `plugins/` and installed under `machines/`: it is never edited; a plugin of the project's own extends it. |
