# Scripts

A script is any executable file. decree runs it directly, so the shebang picks the language. Bash is what every official plugin's scripts use. decree is Unix-only.

## Long-running services

Model servers, ComfyUI and other long-running processes are not scripts and are not managed by decree. A state that needs one starts it in an `onentry` script (for example `use_comfy`: use the service, or start it, wait until it answers), so the switch is visible in the machine, its graph and its events. [Long-running services](../services.md) shows how: systemd user units with `Conflicts=` for processes that must not share a GPU, llama-swap for hot-swapping model servers behind one endpoint, and a tmux layout for watching it all. decree runs scripts directly, never inside tmux: it needs exact exit codes, separate stdout and stderr, and no terminal.

## Resolution

A machine's scripts live in its own folder, `.decree/machines/<machine>/scripts/`, and only there ([D86](../decisions.md#d86-machines-own-their-folders-order-replaces-migrations)): script `X` used by machine `M` is `.decree/machines/M/scripts/X`. A child machine's states run the child's scripts.

A match is a file named exactly `X`, or `X.<ext>` with one extension (`verify.sh`, `verify.py`). The folder must hold exactly one match, it must be a regular file, and `mode & 0o111` must be non-zero. Anything else fails V12. There is no other search path. Script names match `^[a-z][a-z0-9_]*$`.

Code several machines share is a library: a machine (or a plugin with no machine) whose scripts the others source by path, `source .decree/machines/<library>/scripts/<file>`, listing it in their plugin's `needs` ([Libraries](plugins.md#the-plugin-file)). Every `script` event records the path that was run ([events.jsonl](runs.md#eventsjsonl)).

## Execution

The same executor runs invokes and `onentry`/`onexit` scripts.

- decree executes the file itself, with no `bash` wrapper. Working directory is the project root (the directory containing `.decree/`). stdin is `/dev/null`. The parent environment is inherited, plus the variables below. There is no sandbox: a script runs as the user who runs decree, with that user's permissions ([security policy](../../SECURITY.md)).
- Each script runs in its own process group. To stop a script (on SIGINT, SIGTERM or timeout), decree sends SIGTERM to the whole group, waits up to 10 s for every process in it to exit, then sends SIGKILL.
- stdout and stderr are both read line by line, on two threads, into one log file `runs/<id>/NNNN-<state>-<script>.log`, or `NNNN-<state>.log` when the script is named as its state (`0004-gate.log`, not `0004-gate-gate.log`). `NNNN` is a counter of script executions in this run, starting at `0001`: 4 digits, zero-padded, and more digits past `9999`; every attempt gets its own number. The two interleave unmarked, as a terminal, CI runners and `docker logs` show them. Root `onentry` and `onexit` scripts use `_root` as the state.
- While a script runs, `runs/<id>/.running` holds one JSON object: `{"pid": 4242, "state": "implement", "phase": "invoke", "script": "implement", "started_at": "<RFC 3339 UTC, ms>", "log": "0004-implement.log"}`. decree writes it (temp file plus rename) right after spawning and deletes it after writing the `script` event. `decree status` and `decree tail` read it; it is not part of the record. A `.running` left behind by a crash names the `script` of the `interrupted` event.
- The log of a state's latest script run is that state's output: what a `{ output: <state>, matches: … }` check tests and what a `model` with `output: <state>` reads ([Invoke](machines.md#invoke-the-states-function), Output).
- **Timeout.** If the script invoke sets `timeout` ([Durations](machines.md#durations)) and the invoke runs longer, decree stops it and treats it as a non-zero exit. Its `script` event records `"timed_out": true`.
- **Attempts.** If the invoke exits non-zero (or times out) and the state has attempts left, decree runs it again without leaving the state: no `onexit` or `onentry`, one `transition` event with `event: "error"`, `from` and `to` equal, `source: "attempt"`, and the next attempt's `attempt_value` when it has one. The attempts are the script invoke's `attempts` ([Invoke](machines.md#invoke-the-states-function)): a number, or a list whose entries run in order, each as `DECREE_ATTEMPT_VALUE`; default 1. With a [`backoff`](machines.md#two-kinds-of-retry) the run waits before each attempt after the first, `waiting` and holding nothing. The first attempt that does not end in `error` decides the event; only when attempts run out does `error` take its transition. Each visit starts again at attempt 1. `onentry` failures are not retried.
- **Signals.** If decree receives SIGINT or SIGTERM while a script runs, it stops the script, writes no `script` event for it, and interrupts the run ([Replies](messages.md#replies), Stopping). `decree retry` re-runs the step, so scripts must be safe to re-run.
- **Logs** are capped at 2 MiB (2097152 bytes). After the script exits, a larger log keeps only its last 2 MiB, behind the line `[log truncated — showing last 2MB of output]`.

## Environment

A script inherits decree's environment, with every inherited `DECREE_*` variable and `TRACESTATE` removed, then gets the variables below. So a decree started inside another decree run (a test suite run by a gate script, say) never hands the outer run's variables to its own scripts.

A variable can come from four places. When two set the same name, the first in this list wins:

1. decree's own variables: the table below.
2. The machine's `env_file`, for that machine's scripts only ([`.env` files](#env-files)).
3. The process environment decree was started with.
4. `.decree/.env` ([`.env` files](#env-files)).

| Variable | Value |
| --- | --- |
| `DECREE` | Absolute path of the decree executable running the script, as Make's `MAKE` and Cargo's `CARGO`. A script that calls decree (`"${DECREE}" emit`) gets the same decree whether or not it is on `PATH`. |
| `DECREE_PROJECT_ROOT` | Absolute path of the directory containing `.decree/`. |
| `DECREE_MESSAGE` | Absolute path of `runs/<id>/message.md`. |
| `DECREE_MESSAGE_ID` | The message `id`. |
| `DECREE_MACHINE` | Machine name. |
| `DECREE_STATE` | State the script runs for, or `_root`. |
| `DECREE_PHASE` | `onentry`, `invoke` or `onexit`. |
| `DECREE_VISITS` | `visits.<state>` for this state, including the current visit, since the run's last retry. `0` for `_root`. |
| `DECREE_MAX_DEPTH` | The project's `max_depth` in effect: `DECREE_MAX_DEPTH` from decree's environment, else `.decree/.env`, else `10` ([Environment](cli.md#environment)). `decree emit` in the script checks against it. |
| `DECREE_RUN_ATTEMPT` | The run's attempt: `1`, then one more for each `decree retry` ([Run attempts](runs.md#step-loop)). |
| `DECREE_RUN_DIR` | Absolute path of `runs/<id>/`. |
| `DECREE_STATE_DIR` | Absolute path of `.decree/machines/<machine>/state/`, what this machine keeps between runs ([State](#state)); a child machine's scripts get the child's. decree creates it before the script runs. |
| `DECREE_ATTEMPT` | Attempt number of the invoke in this visit, from 1. `1` for `onentry` and `onexit` scripts. |
| `DECREE_ATTEMPT_VALUE` | This attempt's entry in the invoke's `attempts` list, e.g. `claude`. Unset with the integer form, and for `onentry` and `onexit` scripts. |
| `DECREE_ATTEMPT_VALUES` | The whole `attempts` list, space-separated. Unset with the integer form. |
| `DECREE_MAX_ATTEMPTS` | Attempts allowed for this state: the `attempts` list's length, or the integer. |
| `DECREE_FINAL_ATTEMPT` | `true` if `DECREE_ATTEMPT` equals `DECREE_MAX_ATTEMPTS`, else `false`. |
| `DECREE_TRIGGER` | The message's `trigger`. |
| `DECREE_EVENTS` | The events the current state accepts, space-separated, in name order. Lets a script check what it may name. |
| `DECREE_EVENT_FILE` | For a script invoke: absolute path of `runs/<id>/.event`, created empty before each attempt, where the script names its event ([Events from an invoke](#events-from-an-invoke)). Empty for `onentry` and `onexit` scripts and the `notify` script of a `reply` state, which produce no events. |
| `DECREE_PARENT` | In a child run: the parent run's id. Empty otherwise. |
| `DECREE_PARENT_RUN_DIR` | In a child run: absolute path of the parent run's directory, `runs/<parent>/`. Empty otherwise. |
| `DECREE_ROOT_RUN_DIR` | Absolute path of the directory of the root run: the run that started this piece of work. A child run of a `machine` or `model` invoke helps its parent's work, so its root is its parent's: in a grandchild, the grandparent's. A run that starts work of its own is its own root, though it may have a `parent`: a top-level run, such as an order file's run, a message a script queued with `decree emit`, and the child of a `machine: { message }` invoke ([Sub-machines](runs.md#sub-machines)). There it equals `DECREE_RUN_DIR`. |
| `DECREE_REQUEST` | In a router run: absolute path of the request JSON ([Model](runs.md#model)). Empty otherwise. |
| `DECREE_REPLY` | In a router run: absolute path where the reply JSON must be written. Empty otherwise. |
| `DECREE_WAIT_ID` | For the `notify` script of a `reply` state: the wait id a reply must name. Empty otherwise. |
| `DECREE_QUESTION` | For the `notify` script of a `reply` state: its `question`. Empty otherwise. |
| `DECREE_CHOICES` | For the `notify` script: absolute path of a JSON file mapping each option to its description. Empty otherwise. |
| `DECREE_RECEIVED` | Absolute path of the last reply this run received (`runs/<id>/received/<file>`), or empty. |
| `DECREE_NEED_<NEED>` | One per need of the machine's plugin (its `needs`, and its bases' through `extends`), `<NEED>` uppercased: the plugin that meets it, the need itself unless a `needs` map names another (`DECREE_NEED_DECREE_INFRA=app_infra` for `needs: [{decree_infra: app_infra}]`, `decree_infra` without the map). A script reaches another plugin's files through it, `.decree/machines/${DECREE_NEED_DECREE_INFRA}/scripts/run.sh`, so it works whichever plugin meets the need ([Meeting a need with another plugin](plugins.md#meeting-a-need-with-another-plugin)). Unset for a machine no plugin file installs. |
| `DECREE_DATA_<NAME>` | One per `data` entry, `<NAME>` uppercased: the message's `params` value, else the default. Ints as decimal, numbers in their shortest round-trip form without an exponent (`0.5`, `2`; a default of `1.0` is `1`), bools as `true` or `false`. |
| `TRACEPARENT` | W3C Trace Context `00-<trace id>-<span id>-01`: the run's trace and this script execution's own span, the `span_id` of its `script` event. Set for every script, replacing any `TRACEPARENT` decree inherited ([Traces](observability.md#traces)). |
| `TRACESTATE` | The message's `tracestate`, when it carried one beside a valid `traceparent`; unset otherwise. |

One variable decree reads itself, never set for a script: `DECREE_CURL`, the program `decree install --update` fetches a plugin's `source` with, in place of the system `curl` ([Environment](cli.md#environment)).

`TRACEPARENT` and `TRACESTATE` follow OpenTelemetry's environment variable carrier (the `traceparent` and `tracestate` keys of W3C Trace Context, uppercased), so an OpenTelemetry SDK in the script, or a tool that reads them, makes its own spans children of the script's span, and `decree emit` puts them in the message it queues ([Traces](observability.md#traces)).

### `.env` files

Variables for scripts live in dotenv files in `.decree/`, never committed: `decree init`'s `.decree/.gitignore` lists `.env*`, and `!.env.example`, the one that is committed. They hold secrets and local settings (an API key, a service URL, a model name), so a Python script reads `os.environ` like any other variable and no script sources a file of its own.

- **`.decree/.env`**: every script gets its variables. The process environment wins over it, as with Docker Compose's `.env`, so a deployment can override it (`COMFY_URL=http://other:8188 decree daemon`).
- **A machine's `env_file`**, the root key `env_file: .env.comfy` ([Keys](machines.md#keys)), as a Compose service's `env_file`: that machine's scripts get its variables too, over `.decree/.env` and over the process environment. The name is `.env.<name>`, a file directly in `.decree/`, so `.env*` keeps it out of git (V14). Only that machine's scripts get them: a child machine it invokes, its router, and a message it emits run with their own machine's file, not this one's. A missing file is a `decree check` warning, and the machine's scripts run without it.
- **`.decree/.env.example`**: the committed template. decree never reads it; a README tells people to copy it to `.env` and fill it in.

```bash
# .decree/.env: every machine
OLLAMA_URL=http://box:11434
# .decree/.env.comfy: only machines with `env_file: .env.comfy`
COMFY_URL="http://box:8188"
export COMFY_TOKEN=s3cret
```

They are dotenv files, read as Docker Compose's `env_file` and systemd's `EnvironmentFile` read one:

- One `KEY=value` per line. Blank lines and lines starting with `#` are ignored. `export ` before a key is allowed.
- A value wrapped in single or double quotes loses them. No escapes, no inline comments, no multi-line values.
- **Interpolation**, as Compose's `env_file` does it ([Variable interpolation](https://docs.docker.com/compose/how-tos/environment-variables/variable-interpolation/)), the subset: `${VAR}` and `$VAR` are the value of `VAR`; `${VAR:-default}` is `default` when `VAR` is unset or empty, `${VAR-default}` only when it is unset (a default is interpolated in turn); `$$` is a literal `$`, and a `$` that starts none of these stays a `$`. A single-quoted value is literal. In `.decree/.env`, `VAR` is looked up in decree's process environment first, then in the lines above, as their effective values (the process environment winning for their keys too). In a machine's `env_file`, it is looked up in the lines above first, then as the machine's scripts would see it without the file: the process environment, then `.decree/.env`. An unknown variable is empty, as in Compose, and `decree check` warns about each (``.env: line 4: `${HOST}` is not set``). An unterminated `${` or a form outside the subset (`${VAR:?error}`, `${VAR:+x}`) is an E1 error.

  ```sh
  HOST=192.168.1.20
  OLLAMA_URL=http://${HOST}:11434
  COMFY_URL=http://${HOST}:8188
  ```

  `HOST=192.168.1.30 decree daemon` moves both URLs of `.decree/.env`.
- Keys match `^[A-Za-z_][A-Za-z0-9_]*$`. `DECREE_*`, `TRACEPARENT` and `TRACESTATE` belong to decree and are errors, except `DECREE_MACHINES`, `DECREE_EXCLUDE_MACHINES` and `DECREE_MAX_DEPTH` in `.decree/.env`, which decree reads itself ([Environment](cli.md#environment)); the first two never reach scripts, and scripts get `DECREE_MAX_DEPTH` as decree resolves it. A later line wins over an earlier one with the same key.
- `daemon` read them at start and again before each run, so an edit applies without a restart ([Edits while running](cli.md#edits-while-running)). A malformed line is a `decree check` error naming the file and line (E1, [Validation](machines.md#validation)); `daemon` refuse to start with the same error, and one that finds it later prints it once and keeps the variables it read last. Other commands that run no scripts read none of them, except `decree emit`, which reads `.decree/.env` for `DECREE_MAX_DEPTH` when its own environment does not set it ([Environment](cli.md#environment)).
- `decree check` warns when one of them exists and `.decree/.gitignore` has no `.env*` line.

### One script, several states

To run one script with a different value in each state, give each state a two-line script that sets the value and runs the shared one, rather than having the script parse its state name:

```bash
#!/usr/bin/env bash
# scripts/build_image_text.sh
METHOD=image_text exec "$(dirname "$0")/build.sh"
```

## A machine's files

A machine's helpers, config and data sit beside its scripts, in `.decree/machines/<machine>/scripts/`: bash functions its scripts source, a prompt template, ComfyUI workflow files. decree runs only a file a state names ([Resolution](#resolution)); any other file there is never run and never an error. A script reaches them by path from the project root, its working directory, through `$DECREE_MACHINE`, or from its own location; it reaches a library or another plugin it needs through `$DECREE_NEED_<NEED>`, so the same script works in a plugin that extends its own:

```bash
#!/usr/bin/env bash
set -euo pipefail
. ".decree/machines/${DECREE_MACHINE}/scripts/helpers.sh"
. ".decree/machines/${DECREE_NEED_DECREE_AI}/scripts/ai.sh"
ai "Summarize $DECREE_MESSAGE" > summary.md
```

```python
workflow = Path(__file__).parent / f"{os.environ['METHOD']}.json"
```

A project may keep code its machines share in any folder it likes (`lib/`, `tools/`); decree does not look at it. To share it as decree files, make it a library machine ([Resolution](#resolution)).

What a machine keeps between runs goes in its state folder instead ([State](#state)).

### The AI helper

The official plugin `decree_ai` is a library: one `ai.sh`, in `.decree/machines/decree_ai/scripts/`. Each official plugin whose scripts ask AI (`decree_develop` and so its variants, `decree_infra`, `decree_qa`, `decree_develop_by_size`) lists `decree_ai` in its `needs`, so `decree install` brings it along, and its scripts source it through the need (`. ".decree/machines/${DECREE_NEED_DECREE_AI:-decree_ai}/scripts/ai.sh"`). `ai.sh` defines `ai <prompt>`, which asks an AI agent and prints its reply, and one function per backend: `ai_claude`, `ai_opencode`, `ai_copilot`. `ai` calls, most specific first: the one the run's `data` entry `ai_cli` names (`DECREE_DATA_AI_CLI`: a message's or a parent's `params`, else the machine's default), so a child machine invoked with `params: { ai_cli: claude }` works with Claude whatever the project's setting; else the one `AI_CLI` names (`.decree/.env` or the shell); else the first of `claude`, `opencode` and `copilot` found on `PATH`, and with none of them it fails, naming `AI_CLI`. No installed file names a backend; `decree init --ai` writes `AI_CLI` into `.env.example` only. A message can pick the CLI only on a machine that declares `ai_cli` under `data`. Another backend is one more `ai_<name>` function, in a library of the project's own that a `needs` map puts in place of `decree_ai` (`needs: [{decree_ai: my_ai}]`), since `decree_ai` is never edited. Scripts call AI only through `ai`, never `claude` or `opencode` directly, so every call gets the same handling:

- The agent names no event: a script it runs, such as the gate, gets `DECREE_EVENT_FILE=/dev/null`, and the caller's event file is emptied after the call. A call that leaves a `STOP` file in the run folder returns 0, so the caller's `STOP` check names `stop` instead of failing an attempt.
- Every call adds a line to `.decree/ai-use.md` (gitignored), a Markdown table: time, run, machine and state, backend, model, `DECREE_RUN_ATTEMPT`, `DECREE_ATTEMPT`, seconds and exit code. Past 2 MiB it keeps the header and the last 10000 calls.
- **Claude** (`CLAUDE_MODEL`, `CLAUDE_PERMISSION_MODE`): each call is a new session, listed in the run's `sessions.txt`. When Claude stops at its usage limit, the call waits until the reset time the message names (an hour if it names none) and resumes the same session, so the work is kept and no attempt is used. A reset further away than `AI_LIMIT_WAIT` (default `6h`; `s`, `m`, `h` or `d`) is not waited for: the call writes `STOP` with the reset time and the retry command.
- **OpenCode** (`OPENCODE_MODEL`, passed as `-m`): its file tools ask before touching a path outside the project, and `opencode run` cannot answer, so with OpenCode's default `"external_directory": "ask"` the session ends with no reply. `decree init --permissions` writes `"deny"`, which rejects the call and lets the agent go on. If a rejection ends the session anyway, the call continues it (`opencode run -c`) up to `AI_NUDGES` times (default 2), saying scratch files go in the run folder; the last output stays in `opencode.out` there. The permission covers OpenCode's file tools, not its shell commands, so it is no sandbox: the prompt and the project's `AGENTS.md` are what keep an agent's writes in the project.

## Declared environment

What the project's environment needs (commands, packages, tools) is declared, not scripted, as Ansible declares state: a project's own plugin that extends `decree_infra` (`app_infra`, below) holds `scripts/requirements`, one resource per line, in order, and `scripts/kinds/<kind>.sh` says how to check and install that kind. Another machine may keep its own `requirements` beside its scripts (`machines/decree_develop_rust/scripts/requirements`, say, for the tools its gate runs); every `.decree/machines/*/scripts/requirements` is one list, the running infra machine's first, then the others in name order, a line already checked (a plugin and its base declaring it both) checked once.

```text
# kind    name         version   source
command   claude
command   python3
system    python3-venv
pip       hypothesis   6.112.0
```

`machines/app_infra/scripts/run.sh check` reports each line `ok` or `missing`, ending with the file it came from (`missing  command cargo (machines/decree_develop_rust/scripts/requirements)`), and changes nothing; `run.sh apply` installs what is missing, checks it again (`changed`) and stops at the first line that fails, naming it. A kind is a file with two bash functions, `check` and `install`, each called with the line's name, version and source. The official `decree_infra` plugin ships one kind, `command` (on `PATH`, at the version if the line gives one, from `<name> --version`; `install` names it for a person and fails), and a requirements file with `git`, its comment saying to add the AI CLI's line. `decree_infra` is never edited: the project's requirements and its own kinds (`pip` into a project venv, `release` for a pinned binary into `.tools/bin`) go in its own plugin that extends it, and an edit to its installed `requirements` or `kinds/` is kept in that plugin's file by `decree export app_infra`, or by the next run's `commit`.

A kind installs into the project, never with `sudo`. A step only a person can do, such as a system package, prints the exact command and returns 1; the person runs it, then `decree retry`. The `decree_infra` machine changes the environment ([D61](../decisions.md#d61-the-environment-is-declared)): `declare`, where the AI edits only its own machine's `scripts/requirements` (and adds a kind only if none fits), then `apply`. Run as `decree_infra` itself, `declare` fails at once, saying to extend it. `decree_develop`'s `precheck` runs `run.sh check` of the plugin that meets its `decree_infra` need, so a run stops before the AI starts when the environment is short. A fresh checkout or CI runs `.decree/machines/app_infra/scripts/run.sh apply` directly.

A kind that downloads must check what it downloaded: its line's source carries the file's SHA-256 in the URL's fragment, `<url>#sha256=<hex>`, as pip's hash-checking and PyPI's simple index do, and `install` fails on a mismatch. The hash comes from what the project publishes (a `SHA256SUMS` file, the release page), never from downloading the file and hashing it, which proves only that the download matches itself. `decree_infra`'s `declare` prompt says so. A `release` kind, for a pinned binary from a release archive:

```bash
# kinds/release.sh: a pinned binary from a release archive, into .tools/bin. source is
# <url>#sha256=<hex>, with {version} where the version goes in the URL.
check() { [ -x ".tools/bin/$1" ] && ".tools/bin/$1" --version 2>&1 | grep -qF "$2"; }
install() {
  local url=${3%%#sha256=*} sum=${3##*#sha256=} dir status=0
  [ "${sum}" != "$3" ] || { echo "$1: no #sha256= in its source" >&2; return 1; }
  dir=$(mktemp -d)
  curl -fsSL "${url//\{version\}/$2}" -o "${dir}/archive" &&
    echo "${sum}  ${dir}/archive" | sha256sum --check --quiet &&
    tar -xf "${dir}/archive" -C "${dir}" &&
    mkdir -p .tools/bin &&
    command install -m 755 "$(find "${dir}" -type f -name "$1" | head -n 1)" ".tools/bin/$1" ||
    status=1
  rm -rf "${dir}"
  return "${status}"
}
```

```text
release   shellcheck   0.10.0   https://github.com/koalaman/shellcheck/releases/download/v{version}/shellcheck-v{version}.linux.x86_64.tar.xz#sha256=6c881ab0698e4e6ea235245f22832860544f17ba386442fe7e9d629f8cbedf87
```

## State

`.decree/machines/<machine>/state/` holds what a machine remembers from one run to the next: the links a newsletter already sent, the last item a feed reader saw, a counter. Every script of the machine, in every phase, finds it through `DECREE_STATE_DIR`; decree creates it before a script runs. It survives runs and installs: the `decree_prune` plugin never touches it, and nothing in decree deletes it. It is not committed, except each file whose name holds `.git.` before its extension (`order.git.txt`, `services.git.txt`): `decree init`'s `.decree/.gitignore` ignores `machines/**` but `machines/**/*.git.*`. The idea is the *state* directory of the XDG Base Directory spec, n8n's workflow static data and Node-RED's persistent flow context. `DECREE_STATE` is another thing: the id of the state the run is in.

**The convention:** anything a script keeps between runs goes in `$DECREE_STATE_DIR` and is declared under the machine's `state_files:` ([State](machines.md#state)), with what it is and which states read or write it. Name a file `<name>.git.<ext>` when the project should commit it with the run's work, as the `decree_order` plugin's `order.git.txt` is. Data the project's owner writes, which an install of the plugin must never replace, goes there too, seeded by the plugin's `state:` key: `decree_registry` keeps its table of services in `state/services.git.txt`.

**`state/` holds data, never code.** A machine's `state/` holds data its runs and people write: records, queues, the project's content. Nothing in it is run, sourced, `eval`ed or loaded as code, by decree or by any script. Code and settings that choose what runs (rules like `decree_lease`'s, a gate, a list of folders to write) are scripts: a plugin ships them in `scripts/`, and a project changes an official plugin's with its own plugin that extends it (`decree_lease`'s rules are `scripts/resources` and its swaps `scripts/swap/<resource>.sh`, in the project's `gpu_lease`). Why: `state/` is the folder runs and people are expected to write, and may be writable where `machines/` is mounted read-only, so code there would run without anyone having read it as a plugin file; a person reads a plugin file and accepts it, and that is the only path code takes into a project. This is the Filesystem Hierarchy Standard's split, `/var` for variable data and `/usr` for programs, which a system may mount read-only, and the `noexec` mount of data volumes. A run's own files go in `$DECREE_RUN_DIR` ([Run-directory files](#run-directory-files)); a machine's helpers and data that ship with it beside its scripts ([A machine's files](#a-machines-files)); outputs for people wherever the user wants them.

```bash
seen="$DECREE_STATE_DIR/seen.tsv"
touch "$seen"
printf '%s\t%s\n' "$link" "$(date +%F)" >> "$seen"
```

`decree check` warns, without failing, about a file or folder in a machine's `state/` that its `state_files:` does not declare; about each file under a machine's `state/` that has an execute bit or starts with `#!` (`state/ is for data, and code belongs in scripts/`); and about each line of an installed machine's scripts that runs or sources a path under `$DECREE_STATE_DIR` or `state/` (with `bash`, `sh`, `source`, `.`, `exec`, `eval "$(cat`, or the path itself as a command), naming the file and line. The last is a heuristic over the script's text: decree cannot make the rule airtight, since a script can always `bash` what it reads, so the warnings catch what they can see, and the rule is stated wherever a person or an agent learns where files go. Tests hold the official plugins to it: none seeds an executable file in `state/`, and none runs or sources a path under it. Lease rules and swap scripts left in `machines/lease/state/` (`resources.git.txt`, `swap/`) are warned about too: nothing reads them, and the warning quotes a ready plugin file, `local_lease`, that extends `decree_lease` and holds them as scripts. Files that no machine owns go elsewhere: project-wide files such as a test tool's downloaded browsers in `.decree/cache/`, which git ignores and `decree check` never looks at, and what `daemon` prints in `.decree/process.log`, which decree writes itself ([Output](cli.md#output)). That is all decree can check: a script that writes outside its state folder, or into another machine's, is not detectable.

## Run-directory files

Scripts that hand work to one another, or to a person, do it through files in the root run's folder, `DECREE_ROOT_RUN_DIR`: in a run that started its own work that is `DECREE_RUN_DIR`, and in a child run of a `machine` or `model` invoke its root run's folder, so a child machine whose steps are `decree_develop`'s scripts shares their notes ([Escalation ladder](../escalation.md)). Separate pieces of work never share them: each order file's run, and each message a script emits (`decree_qa`'s bug reports), has its own `progress.md` and `STOP`. decree reads none of them but `hold`, and quotes `STOP` and `leftovers` in the run's attention file; they are a convention the official `decree_develop` plugin's scripts follow, and a script of your own can too:

| File | Written by | Meaning |
| --- | --- | --- |
| `progress.md` | The AI, one line per step | The step log: what is done and what is next. A retry reads it and continues where the last attempt stopped. |
| `STOP` | The AI, instead of guessing | A question the message does not answer. A script that finds it prints it and names the event `stop`, before asking the AI and after; it stops every later attempt and retry until a person answers in `plan.md`, deletes it and runs `decree retry`. The run's file in `.decree/attention/` quotes it. |
| `gate.log` | The `gate` script | The output of the project's own checks, which the step that fixes them reads. The gate names `pass` or `fail` from the checks; a missing tool, or anything else that stops them from running, is a non-zero exit (`error`) with its message here. |
| `plan.md` | Any step, or a person | A plan for later steps to follow, and a person's answer to a `STOP`. |
| `gaps.md` | `verify`, on `fail` | What is still missing, one line per unmet requirement or failing test. A retry's `implement` closes each first. `verify` sets the last one aside before asking the AI and puts it back if the attempt ends without a verdict; a `pass` removes it. |
| `hold` | A script whose failure must stop the runs that share its machine's slots (the official plugins' `keep`, for the work tree), in its own `DECREE_RUN_DIR` | The only one that holds: when decree writes the run's file in `.decree/attention/`, it sets `holds: true` and includes this text, and no run of the machine's `concurrency_group` (or of the machine alone) starts or continues until the run is retried or the file deleted ([Attention](cli.md#attention)). |
| `leftovers` | The official plugins' `clean_tree`, in its own `DECREE_RUN_DIR`, when it finds uncommitted changes | The runs that may have left them: each run that passed `clean_tree` and is now `interrupted` or `failed` (an interrupted run never reaches `keep`, so nothing else names it), found with `"${DECREE}" status --all --format json` read by `jq` (without `jq` on `PATH` it names none), each with its id and first heading, `decree retry <id>` to continue it on the changes, and `git stash push --include-untracked -m "decree <id>" -- .` to set them aside. `clean_tree` prints the same lines, after at most 20 of the paths, and still names `.decree/attention/`; with no such run it writes no file. decree includes the text in the run's file in `.decree/attention/`, as it does `hold`, and runs no git command itself. |

## Events from an invoke

A script names its event by writing the name to the file `$DECREE_EVENT_FILE`:

```bash
echo pass > "$DECREE_EVENT_FILE"
```

```python
open(os.environ["DECREE_EVENT_FILE"], "w").write("pass")
```

Before each attempt, decree creates `runs/<id>/.event` empty and sets `DECREE_EVENT_FILE` to its absolute path. After the script exits, decree reads the file and deletes it. Then:

1. It exits non-zero: the event is `error`. The file is not read.
2. It exits 0 and the file holds a name (surrounding whitespace, a trailing newline included, is trimmed): that is the event.
3. It exits 0 and the file is empty or missing, or holds `done`: the event is `done`. A script need not write `done`; writing it is the same as writing nothing.
4. A name from step 2 other than `done` that is reserved ([Rules](machines.md#rules)), invalid, or that matches no transition of the state or its ancestors: the event becomes `error`, and the `transition` event records `"invalid_event": "<name>"`.

stdout and stderr are only the script's log; decree never parses them. A log can end with anything, a model's JSON reply or a test runner's summary, so an event read from it could be one the script never meant to raise. GitHub Actions retired `::set-output` on stdout for `$GITHUB_OUTPUT` for the same reason ([decisions.md](../decisions.md#d48-scripts-name-their-event-in-decree_event_file)).

`onentry` and `onexit` scripts never produce events:

- An `onentry` script exits non-zero: skip the remaining `onentry` scripts of that state only (SCXML stops the failing block, `error.execution`). The other states being entered still run theirs, outermost first. Once entry is complete, the event is `error`, selected from the atomic state entered like any other event ([Rules](machines.md#rules), Selecting a transition), and the invoke does not run. This holds for root `onentry` too: an `error` transition can handle it, and otherwise it goes to `failed`.
- A root-level final state's `onentry` script exits non-zero: the run moves to `failed` instead of ending in that state. (SCXML would end in it; decree does not report a failed `commit` as `done`.)
- An `onexit` script exits non-zero: record it in the `transition` event under `exit_failures` and continue. The event and target do not change.

## Example scripts

`machines/feature/scripts/verify.sh` (a `feature`-only script): a test pass is deterministic, and only failures go to the LLM.

```bash
#!/usr/bin/env bash
set -uo pipefail
cargo test 2>&1 | tail -n 40
if [ "${PIPESTATUS[0]}" -eq 0 ]; then
  echo pass > "$DECREE_EVENT_FILE"
else
  echo fail > "$DECREE_EVENT_FILE"
fi
```

`machines/feature/scripts/spawn.sh` (also `feature`-only): follow-ups go through `decree emit`, never by writing files.

```bash
#!/usr/bin/env bash
set -euo pipefail
decree emit --machine feature <<'EOF'
# Follow-up: split rate limiting per route

## Overview
## Outcome
## Constraints
## Acceptance Criteria
EOF
```

`decree emit` in a script exits 75 (sysexits.h `EX_TEMPFAIL`) when the target machine's `queue` is full ([Concurrency](machines.md#concurrency)), and 1 when the message is invalid, so a script can tell the two apart: 75 means nothing was queued and the same message may be sent again later; 1 means it never will be. With `set -e`, either ends the script, which takes `error`; to handle a full queue in the machine instead (a `full` transition to a state that waits and emits again, say), test the code:

```bash
code=0
"${DECREE}" emit --machine publish < "$DECREE_RUN_DIR/issue.md" || code=$?
if [ "$code" -eq 75 ]; then echo full > "$DECREE_EVENT_FILE"; exit 0; fi
exit "$code"
```
