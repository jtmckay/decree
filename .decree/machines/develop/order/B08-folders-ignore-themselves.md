---
machine: develop
---
# B08: Folders decree adds under `.decree/` ignore themselves, so a 0.6 project needs no edit

## Overview

B01 added `.decree/open/` and B07 `.decree/keys/`. Both are listed in `src/templates/gitignore`, but a project made by 0.6 keeps the `.decree/.gitignore` it was given, so after upgrading the binary `git status` lists `.decree/open/` and `.decree/keys/` as untracked. The official `decree_develop`'s `clean_tree` checks `git status --porcelain`, and a develop run's own `open/<id>` exists while it runs, so every develop run of a 0.6 project fails `clean_tree` after the upgrade. A newer decree must run a project an older one made without edits by hand; the CHANGELOG note B01 wrote asks for one.

Reproduced: `decree init` with 0.6.2, commit, then any run with the new binary leaves `?? .decree/open/` (and `?? .decree/keys/` after an emit with an idempotency key) in `git status`. A Unix socket is never listed by git, so `daemon.sock` needs nothing.

Prior art: Python's `venv` (3.13+) writes a `.gitignore` holding `*` into the environment it creates, and pytest writes one into `.pytest_cache/`: a generated folder ignores itself, whatever the project's own ignore files say.

## Outcome

- Whenever decree creates `.decree/open/` or `.decree/keys/`, it also writes `<folder>/.gitignore` holding a comment line naming decree and then `*`, if that file is missing. Decree creates these folders in one place each; write the file there, through one helper, so any folder added later uses it. The daemon start that reconciles `open/` (B01) writes it too, so a folder made by an earlier build of this branch gets it.
- The lines for `open/` and `keys/` stay in `src/templates/gitignore` (they are harmless and document the layout). Remove the CHANGELOG note that asks 0.6 projects to add them by hand, and say instead that nothing needs editing.
- Readers that list these folders skip `.gitignore` (and any dot-file), as `inbox/` readers skip `.tmp` files.
- Nothing else about `.decree/.gitignore`, `inbox/`, `runs/` or `attention/` changes.

## Constraints

- **Additive only.** Every command, flag, exit code, output line and file that exists today keeps its meaning.
- Only this order's scope.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation: where the docs describe `open/` and `keys/`, say each ignores itself; CHANGELOG `[Unreleased]` as above. No decision record is needed.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** a git repository whose `.decree/.gitignore` is the 0.6.2 template (no `open/` or `keys/` lines), committed clean
  **When** a run is left waiting for a reply, and a message is emitted with `--idempotency-key`
  **Then** `git status --porcelain` prints nothing

- **Given** the same project
  **When** a `decree_develop` run's `clean_tree` step runs while that run is open
  **Then** it passes (a test of the official plugin's `clean_tree` against that template)

- **Given** `.decree/open/` exists without its `.gitignore` (made by an earlier build)
  **When** `decree daemon --once` starts
  **Then** the file is written, and the reconcile does not treat `.gitignore` as a run
