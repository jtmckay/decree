---
machine: develop
---
# B09: Retrying a child run redrives the parent that failed with it

## Overview

A run that invokes another machine (`invoke: { machine: … }`) waits for its child run, then takes the child's result as its event. When the child fails, the parent takes `error` and usually ends `failed` too. The way to go on is to fix the cause and `decree retry` the child, which keeps the child's work (a develop run's work tree, for one). But the parent never hears about it:

1. A parent `mom` invokes `kid`; `kid` fails, so `mom` ends in `failed`, and both get attention files.
2. A person deletes `mom`'s attention file, fixes the cause, and runs `decree retry <kid> --state s`.
3. `kid` finishes in `ok`. `mom` stays `failed`, and its attention file is written again, although cli.md (Attention) says a file a person deleted stays deleted.

Reproduced with 0.6.2 and with this branch (the same steps, a script that fails until a file exists). The official `decree_order` hits it on every order file that needs a retry: its run ends `failed`, the retried develop run commits, and the order run's notice comes back and stops `run-queue.sh`; the file is recorded only by the next daemon start's order run.

Prior art: AWS Step Functions' `RedriveExecution`, which restarts a failed execution from the state that failed, and redrives a Distributed Map's failed child executions along with their parent; Temporal's reset; Argo Workflows' `retry`, which re-runs a workflow's failed nodes in place, parents included.

## Outcome

- **`decree retry <child>` redrives the parents that ended because of it.** When the run being retried is a child run whose parent finished in a final state reached by taking this child's result (the parent's last transition left the invoking state with the event the child's end gave it, and nothing else ran after it but `run_finished`), the retry also makes that parent wait on this child again, in the invoking state, as if the child had never ended. The same applies up the chain: a grandparent that ended because of that parent is redriven too. The retry prints each run it redrove: ``run <parent> waits again in `run` for <child>``.
- When the redriven child finishes, the parent takes its result as it would have the first time, and goes on (for `decree_order`: `record`, then the next file).
- A parent that ended for another reason, went on to other states after the child's result, or was cancelled, is not touched: the child is retried alone, as today, and the docs say so.
- **The events say what happened:** the parent gets one event marking the redrive (use the existing `transition` with `source: "retry"`, or `retry`'s existing event shape, whichever the reference already uses for `decree retry`; do not invent a new event type unless neither fits, and if one is needed, add it to `events.schema.json` and say why in the decision). Its `run_finished` stays in the log; the run's status follows the last event, as messages.md's Run status already says for a retried finished run.
- **Attention files:** the redriven parent's file is deleted when it becomes waiting again (it waits on a child, which needs no person), as for any run that leaves `failed`. A run that stays finished never has its attention file written again after a person deleted it: find what rewrote `mom`'s file in step 3 and stop it, whatever the redrive does.
- `open/` (B01) gets the redriven parent back, as `decree retry` does for the run it retries.
- The socket's `retry` method (B03) does the same, through the same function, and its result lists the redriven runs: `{ "redriven": ["<id>", …] }` (empty when none), in `schema/v1/openrpc.json`.

## Constraints

- **Additive only.** `decree retry` of a run with no parent, or of one whose parent is untouched, behaves exactly as today. Every command, flag, exit code and output line that exists keeps its meaning; the redrive line is new output.
- Only this order's scope. Do not change `decree_order`'s machine: the fix is in core, and `decree_order` benefits without an edit. If it does need one, it is an official plugin: change `plugins/decree_order.md`, keep it valid, and say why.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation:
  - `docs/reference/cli.md`, Retry: the redrive, which parents it touches and which it does not;
  - `docs/reference/runs.md`, Sub-machines: a retried child and its parent;
  - `docs/reference/socket.md`: `retry`'s `redriven`;
  - the decree skill template, where it covers `decree retry`;
  - CHANGELOG `[Unreleased]` under Fixed (the rewritten attention file, the parent left failed);
  - `docs/decisions.md` gets a decision citing Step Functions `RedriveExecution` and Argo's retry, and saying why a parent that went on after the child's result is left alone.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** a parent that invokes a child, the child failed, and the parent ended `failed` from that `error`
  **When** the cause is fixed, the parent's attention file deleted, `decree retry <child>` run, and `decree daemon --once` run
  **Then** the retry prints that it redrove the parent, the child finishes, the parent takes the child's result and finishes in the state that result leads to, and no attention file of either run is left

- **Given** a three-level chain (grandparent, parent, child) that ended `failed` because the child failed
  **When** the child is retried and then succeeds
  **Then** both ancestors are redriven and finish as if the child had succeeded the first time

- **Given** a parent that took the child's `error`, then ran another state before finishing
  **When** the child is retried
  **Then** the parent is untouched, the retry prints no redrive, and the parent's attention file, if a person deleted it, stays deleted

- **Given** `decree_order` running an order file whose develop run failed in `verify`
  **When** the develop run is retried and then passes
  **Then** the same `decree_order` run records the file and goes on to the next, and `.decree/attention/` is empty (a test with a stub develop machine, as tests/develop_test.rs does)

- **Given** the socket `retry` of a child whose parent ended with it
  **When** its result is read
  **Then** `redriven` names the parent, and the result validates against `schema/v1/openrpc.json`
