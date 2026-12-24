---
name: decree_order
machine:
  description: At daemon start, queue each machine's order/ files one at a time in file-name order, each as a top-level run of its own, once each, and again when a file changes.
  state_files:
    running: The id of the order run working now, so a second one ends with `other`. idle writes it.
    runs.txt: The run each order file got, a line `<machine>/<file> <sha256> <run id>` each, so a start finds a file's run instead of queuing the file again. queue and adopt write it.
  initial: settle
  states:
    settle:
      description: The next file starts only once everything before it has been processed, its follow-ups included, as an empty inbox and no other run executing or pending show.
      invoke: idle
      transitions:
        idle: next
        busy: pause
        other: done
    pause:
      description: A timer while the daemon works through the inbox, or the file's run waits for a timer or a child, 1s at first and doubling to 30s while it stays busy (idle and look write order.deadline), so a quick follow-up goes on soon and a long run costs a look every 30s, at the cost of the next file starting up to 30s after the daemon goes idle; nothing answers it.
      invoke:
        reply:
          question: Nothing to answer; order waits for the inbox to empty.
          notify: wait
          timeout_at: order.deadline
          attention: false
      transitions:
        ready:
          target: settle
          description: Never sent; the timer ends the wait.
        again:
          target: settle
          description: Never sent; the timer ends the wait.
        error: settle
    next:
      description: Find the first file that has not run, or changed since it ran; `queued` when runs.txt names its run for this hash, else write it to next.md, `found`.
      invoke: next
      transitions:
        found: queue
        queued: look
        none: done
        child:
          target: run
          description: Never sent; only an order run of decree 0.6 is in `run`.
    queue:
      description: Queue next.md with `decree emit` as a top-level run, under the idempotency key `order:<machine>/<file>:<sha256>`, so a repeat after a crash returns the same run, and write its id to runs.txt; settle then waits for it. `full` when its machine's queue is full.
      invoke: queue
      transitions:
        queued: settle
        full: done
    look:
      description: Look at the file's run. Finished in any state but `failed`, `passed`; still running, or waiting for a timer or a child, `busy`; failed, interrupted, cancelled, waiting for a person or held, print how to go on and end here, `stopped`, leaving the run's own attention file to say so.
      invoke: look
      transitions:
        passed: record
        busy: pause
        stopped: done
    record:
      description: Record the file and its hash in its machine's state/order.git.txt.
      invoke: record
      transitions:
        done: settle
    run:
      description: Where a decree_order of decree 0.6 waits on its file's child run; whatever the child ends with, adopt takes it as the file's run.
      invoke:
        machine:
          message: next.md
      transitions:
        done: adopt
        error: adopt
    adopt:
      description: Write the child run `run` waited on to runs.txt as its file's run, found by its `order:`, so next looks at it as at any file's run.
      invoke: adopt
      transitions:
        done: settle
    done:
      final: true
    failed:
      final: true
scripts:
  adopt.sh: |
    #!/usr/bin/env bash
    # decree_order's adopt: decree 0.6's decree_order ran each file as its child run, waiting in
    # `run`. Write such a child to runs.txt as its file's run, so next looks at it as at any
    # file's run, and nothing is left waiting across the upgrade.
    #   adopt.sh                     this run's own child: `run` has just taken its result
    #   adopt.sh <order run> <child> another order run's, still waiting on it (idle calls it)
    # The file is the child's `order: <machine>/<file>`; its hash, the one the order run had in
    # its next, else the file's now.
    set -euo pipefail
    source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
    parent=${1:-${DECREE_MESSAGE_ID}}
    child=${2:-}
    if [ -z "${child}" ]; then
      child=$("${DECREE:-decree}" status "${parent}" --format json |
        jq -r '[.events[] | select(.type == "waiting" and .child != null) | .child] | last // empty')
    fi
    if [ -z "${child}" ]; then
      echo "adopt: order run ${parent} waited on no child run" >&2
      exit 1
    fi
    message=".decree/runs/${child}/message.md"
    order=$(awk 'NR == 1 && !/^---[[:space:]]*$/ { exit } NR > 1 && /^---[[:space:]]*$/ { exit }
      NR > 1 && sub(/^order:[[:space:]]*/, "") { gsub(/^["'\'']|["'\''][[:space:]]*$/, ""); print; exit }' "${message}")
    if [ -z "${order}" ] || [ "${order}" = "${order#*/}" ]; then
      echo "adopt: run ${child} has no \`order: <machine>/<file>\` in ${message}" >&2
      exit 1
    fi
    machine=${order%%/*}
    file=${order#*/}
    hash=""
    next=".decree/runs/${parent}/next"
    if [ -f "${next}" ]; then
      m="" f="" h=""
      IFS="$(printf '\t')" read -r m f h < "${next}" || true
      [ "${m}/${f}" = "${order}" ] && hash=${h}
    fi
    path=".decree/machines/${machine}/order/${file}"
    if [ -z "${hash}" ] && [ -f "${path}" ]; then
      hash=$(order_sha256 < "${path}")
    fi
    if [ -z "${hash}" ]; then
      echo "order: ${order}: the file is gone; run ${child} is not adopted"
      exit 0
    fi
    order_run_set "${order}" "${hash}" "${child}"
    echo "order: ${order}: run ${child}, the child an order run of decree 0.6 started, is its run"
  emit_if_changed.sh: |
    #!/usr/bin/env bash
    # emit_if_changed <key> [decree emit options...] < message
    # Queue the message on stdin with `decree emit` only when it differs from the last one
    # this key queued: reconcile, not repeat. The latest hash is in the calling machine's
    # $DECREE_STATE_DIR/<key>.txt, which git ignores; emit_if_changed_git keeps it in
    # <key>.git.txt, committed with the change that made it. Run it from a script:
    #   .decree/machines/decree_order/scripts/emit_if_changed.sh weekly < "$DECREE_RUN_DIR/issue.md"
    set -euo pipefail
    suffix=${EMIT_IF_CHANGED_SUFFIX:-.txt}
    key=${1:?usage: emit_if_changed <key> [decree emit options] < message}
    shift
    case ${key} in
      "" | */* | .*)
        echo "emit_if_changed: key '${key}' must be a plain name" >&2
        exit 2
        ;;
    esac
    # The sha256 of stdin; macOS has shasum, not sha256sum.
    order_sha256() {
      if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -d' ' -f1
    }
    dir=${DECREE_STATE_DIR:?emit_if_changed runs from a decree script}
    record="${dir}/${key}${suffix}"
    message=$(cat; echo x)
    message=${message%x}
    hash=$(printf '%s' "${message}" | order_sha256)
    if [ -f "${record}" ] && [ "$(cat "${record}")" = "${hash}" ]; then
      echo "${key}: unchanged since it was queued; not queued again"
      exit 0
    fi
    printf '%s' "${message}" | "${DECREE:-decree}" emit "$@"
    mkdir -p "${dir}"
    echo "${hash}" > "${record}"
  emit_if_changed_git.sh: |
    #!/usr/bin/env bash
    # emit_if_changed_git <key> [decree emit options...] < message
    # emit_if_changed, with the latest hash in $DECREE_STATE_DIR/<key>.git.txt, which git
    # tracks: commit it with the change that made the message, and a fresh clone queues
    # nothing that already ran.
    set -euo pipefail
    EMIT_IF_CHANGED_SUFFIX=.git.txt exec "$(dirname "${BASH_SOURCE[0]}")/emit_if_changed.sh" "$@"
  idle.sh: |
    #!/usr/bin/env bash
    # decree_order's idle: `idle` when inbox/ is empty and no other run is executing or about to
    # (active or pending: machines run at once), so the next file starts only once
    # everything before it has been processed, its follow-ups included; `busy` otherwise. A
    # run waiting for a reply or a timer does not count. One order run works at a time: if
    # another is still going (active, waiting or pending), this one ends with `other`. An
    # order run of decree 0.6 waiting on its file's child run is not going: this run adopts
    # that child as the file's run and takes over.
    set -euo pipefail
    source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
    decree=${DECREE:-decree}
    lock="${DECREE_STATE_DIR}/running"
    if [ -s "${lock}" ] && [ "$(cat "${lock}")" != "${DECREE_MESSAGE_ID}" ]; then
      other=$(cat "${lock}")
      status=$("${decree}" status "${other}" --format json 2>/dev/null | jq -r '.status // empty' || true)
      case ${status} in
        active | waiting | pending)
          child=""
          if [ "${status}" = waiting ]; then
            child=$("${decree}" status --format json |
              jq -r --arg o "${other}" '.runs.waiting[] | select(.id == $o) | .child // empty')
          fi
          if [ -z "${child}" ]; then
            echo "order run ${other} is ${status}; it runs the order files"
            echo other > "${DECREE_EVENT_FILE}"
            exit 0
          fi
          "$(dirname "${BASH_SOURCE[0]}")/adopt.sh" "${other}" "${child}"
          ;;
      esac
    fi
    echo "${DECREE_MESSAGE_ID}" > "${lock}"
    # A message or a pending run that a file in .decree/attention/ holds (`held`) waits for a
    # person, not for this run: it does not count.
    status=$("${decree}" status --format json)
    queued=$(jq -r '.queued.inbox - .queued.held | length' <<<"${status}")
    if [ "${queued}" != 0 ]; then
      order_busy "messages are queued in inbox/"
      exit 0
    fi
    others=$(jq -r --arg me "${DECREE_MESSAGE_ID}" \
      '[.runs.active[], .runs.pending[]] | map(select(.id != $me and (.held | not))) | length' <<<"${status}")
    if [ "${others}" != 0 ]; then
      order_busy "${others} other run(s) executing or about to"
    else
      echo idle > "${DECREE_EVENT_FILE}"
    fi
  lib.sh: |
    #!/usr/bin/env bash
    # decree_order's shared functions, sourced by its scripts (they run from the project root).
    #   order_busy <why>             pause until order.deadline, 1s after the first look and doubling
    #                                up to 30s while the daemon stays busy; says why only on the
    #                                first look of a pause, so a long run adds no line per look.
    #                                queue resets the count, so each file starts again at 1s.
    #   order_run_of <key> <sha256>  the run runs.txt names for that file and hash, if any
    #   order_run_set <key> <sha256> <run id>
    #                                record it, in place of any line for that file, sorted
    #   order_run_drop <key>         forget the file's run
    #   order_sha256 < file          its sha256
    # <key> is `<machine>/<file>`.
    order_pauses="${DECREE_RUN_DIR}/order.pauses"
    order_runs="${DECREE_STATE_DIR}/runs.txt"

    order_busy() {
      local k
      k=$(cat "${order_pauses}" 2>/dev/null || echo 0)
      (( k > 0 )) || echo "$1"
      jq -nr --argjson wait "$(( k >= 5 ? 30000 : 1000 << k ))" \
        '(now * 1000 | floor) + $wait
          | (. / 1000 | floor | strftime("%Y-%m-%dT%H:%M:%S")) + "." + ("00" + (. % 1000 | tostring))[-3:] + "Z"' \
        > "${DECREE_RUN_DIR}/order.deadline"
      echo $(( k + 1 )) > "${order_pauses}"
      echo busy > "${DECREE_EVENT_FILE}"
    }

    # The sha256 of stdin; macOS has shasum, not sha256sum.
    order_sha256() {
      if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -d' ' -f1
    }

    order_run_of() {
      [ -f "${order_runs}" ] || return 0
      awk -v k="$1" -v h="$2" '$1 == k && $2 == h { print $3; exit }' "${order_runs}"
    }

    # Rewrite runs.txt through a temporary file beside it, so a reader never sees half of it.
    order_runs_write() {
      local tmp
      mkdir -p "$(dirname "${order_runs}")"
      tmp=$(mktemp "${order_runs}.XXXXXX")
      {
        [ -f "${order_runs}" ] && awk -v k="$1" '$1 != k' "${order_runs}"
        [ $# -lt 3 ] || echo "$1 $2 $3"
      } | LC_ALL=C sort > "${tmp}"
      mv "${tmp}" "${order_runs}"
    }

    order_run_set() {
      order_runs_write "$1" "$2" "$3"
    }

    order_run_drop() {
      order_runs_write "$1"
    }
  look.sh: |
    #!/usr/bin/env bash
    # decree_order's look: the file in $DECREE_RUN_DIR/next has a run in runs.txt; what became of it.
    #   finished in any state but `failed`                 passed: record it, go on
    #   active or pending, queued in inbox/, or waiting
    #   for a timer or a child run                         busy: pause, and look again
    #   failed, cancelled, interrupted, waiting for a
    #   person, or held by a file in .decree/attention/    stopped: print one line, end `done`
    # A stopped file's run has its own attention file (but a cancelled one); this run leaves
    # none. The next start looks at the same run again, so a retried run that finishes is
    # recorded then, and the files after it go on.
    set -euo pipefail
    source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
    decree=${DECREE:-decree}
    IFS="$(printf '\t')" read -r machine file hash < "${DECREE_RUN_DIR}/next"
    order="${machine}/${file}"
    id=$(order_run_of "${order}" "${hash}")
    if [ -z "${id}" ]; then
      echo "look: runs.txt names no run for ${order} at ${hash}" >&2
      exit 1
    fi
    stop() {
      echo "order: ${order}: run ${id} $1"
      echo stopped > "${DECREE_EVENT_FILE}"
      exit 0
    }
    goes_on="the next start goes on"
    if run=$("${decree}" status "${id}" --format json 2>/dev/null); then
      status=$(jq -r '.status' <<<"${run}")
      state=$(jq -r '.state // ""' <<<"${run}")
    elif [ -f ".decree/inbox/${id}.md" ]; then
      status=queued
    else
      order_run_drop "${order}"
      stop "no longer exists; the next start queues the file again"
    fi
    overview() { "${decree}" status --format json; }
    case ${status} in
      finished)
        if [ "${state}" != failed ]; then
          echo "order: ${order}: run ${id} finished in \`${state}\`"
          echo passed > "${DECREE_EVENT_FILE}"
          exit 0
        fi
        if jq -e '.events | last | .type == "run_finished" and .cancelled == true' <<<"${run}" > /dev/null; then
          stop "was cancelled; \`decree retry ${id}\`, or edit the file, and ${goes_on}"
        fi
        stop "failed; \`decree retry ${id}\`, and ${goes_on}"
        ;;
      interrupted)
        stop "was interrupted; \`decree retry ${id}\`, and ${goes_on}"
        ;;
      waiting)
        if overview | jq -e --arg id "${id}" '.attention | any(.run == $id)' > /dev/null; then
          stop "waits for a person (\`decree status ${id}\`); once it finishes, ${goes_on}"
        fi
        order_busy "run ${id} of ${order} waits for a timer or a child run"
        ;;
      pending | queued)
        if overview | jq -e --arg id "${id}" \
          '(.runs.pending | any(.id == $id and .held == true)) or (.queued.held | index($id + ".md") != null)' > /dev/null; then
          stop "is held by a file in .decree/attention/ (\`decree status\`); once it finishes, ${goes_on}"
        fi
        order_busy "run ${id} of ${order} is ${status}"
        ;;
      *)
        order_busy "run ${id} of ${order} is ${status}"
        ;;
    esac
  next.sh: |
    #!/usr/bin/env bash
    # decree_order's next: the first file, across every .decree/machines/<machine>/order/, that has
    # not run, or changed since it ran: by file name, the machine's name breaking a tie. What
    # ran is in that machine's state/order.git.txt, a line `<file> <sha256>` each. Writes
    # `<machine>\t<file>\t<sha256>` to $DECREE_RUN_DIR/next and names the event: `queued` when
    # runs.txt names the file's run for this hash (look then looks at it: it is not queued again);
    # else `found`, with the file in $DECREE_RUN_DIR/next.md, its `machine` the folder's unless it
    # names one, with `order: <machine>/<file>` added; or `none`. With ORDER_MAX set, it queues
    # at most that many files; the rest wait for the next start.
    set -euo pipefail
    source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
    machines=.decree/machines
    max=${ORDER_MAX:-0}
    count_file="${DECREE_RUN_DIR}/order-count"
    count=$(cat "${count_file}" 2>/dev/null || echo 0)
    list() {
      for dir in "${machines}"/*/order; do
        [ -d "${dir}" ] || continue
        machine=$(basename "$(dirname "${dir}")")
        for path in "${dir}"/*.md; do
          [ -f "${path}" ] && printf '%s\t%s\t%s\n' "$(basename "${path}")" "${machine}" "${path}"
        done
      done | LC_ALL=C sort -t "$(printf '\t')" -k1,1 -k2,2
    }
    while IFS="$(printf '\t')" read -r file machine path; do
      hash=$(order_sha256 < "${path}")
      record="${machines}/${machine}/state/order.git.txt"
      if [ -f "${record}" ] && grep -qxF "${file} ${hash}" "${record}"; then
        continue
      fi
      printf '%s\t%s\t%s\n' "${machine}" "${file}" "${hash}" > "${DECREE_RUN_DIR}/next"
      run=$(order_run_of "${machine}/${file}" "${hash}")
      if [ -n "${run}" ]; then
        echo "next: ${machine}/order/${file}, queued as run ${run}"
        echo queued > "${DECREE_EVENT_FILE}"
        exit 0
      fi
      if [ "${max}" -gt 0 ] && [ "${count}" -ge "${max}" ]; then
        echo "queued ${count} order file(s), ORDER_MAX=${max}: the rest wait for the next start"
        echo none > "${DECREE_EVENT_FILE}"
        exit 0
      fi
      {
        echo '---'
        echo "order: ${machine}/${file}"
        if head -n 1 "${path}" | grep -qx -- '---'; then
          frontmatter=$(awk 'NR > 1 && /^---[[:space:]]*$/ { exit } NR > 1 { print }' "${path}")
          printf '%s\n' "${frontmatter}" | grep -q '^machine:' || echo "machine: ${machine}"
          tail -n +2 "${path}"
        else
          echo "machine: ${machine}"
          echo '---'
          cat "${path}"
        fi
      } > "${DECREE_RUN_DIR}/next.md"
      echo "$((count + 1))" > "${count_file}"
      echo "next: ${machine}/order/${file}"
      echo found > "${DECREE_EVENT_FILE}"
      exit 0
    done < <(list)
    echo "every order file has run, as it is now"
    echo none > "${DECREE_EVENT_FILE}"
  queue.sh: |
    #!/usr/bin/env bash
    # decree_order's queue: queue next.md with `decree emit` as a top-level run, as a person's
    # message is, not this run's child: no `parent`, its own root. Its idempotency key,
    # `order:<machine>/<file>:<sha256>`, makes a repeat after a crash (queued, but not yet in
    # runs.txt) return the same run. Writes `<machine>/<file> <sha256> <run id>` to runs.txt.
    # `full` when the message's machine's queue is full: the next start tries again.
    set -euo pipefail
    source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
    IFS="$(printf '\t')" read -r machine file hash < "${DECREE_RUN_DIR}/next"
    order="${machine}/${file}"
    # No DECREE_MESSAGE_ID: no `parent`, so the run is top-level; no DECREE_MACHINE and
    # DECREE_STATE: an order file names its own machine, which no `emits` lists.
    code=0
    out=$(DECREE_MESSAGE_ID='' DECREE_MACHINE='' DECREE_STATE='' "${DECREE:-decree}" emit \
      --idempotency-key "order:${order}:${hash}" --format json < "${DECREE_RUN_DIR}/next.md") || code=$?
    if [ "${code}" = 75 ]; then
      echo "order: ${order}: not queued, its machine's queue is full; the next start goes on"
      echo full > "${DECREE_EVENT_FILE}"
      exit 0
    fi
    [ "${code}" = 0 ] || exit "${code}"
    id=$(jq -r '.id' <<<"${out}")
    order_run_set "${order}" "${hash}" "${id}"
    rm -f "${order_pauses}"
    if [ "$(jq -r '.duplicate // false' <<<"${out}")" = true ]; then
      echo "${machine}/order/${file} was queued already, as run ${id}"
    else
      echo "queued ${machine}/order/${file} as run ${id}"
    fi
    echo queued > "${DECREE_EVENT_FILE}"
  record.sh: |
    #!/usr/bin/env bash
    # decree_order's record: the file next found ran; put `<file> <sha256>` in its machine's
    # state/order.git.txt, in place of any line for that file, sorted. Commit that file:
    # a fresh clone then runs nothing that already ran.
    #   record.sh                  the file in $DECREE_RUN_DIR/next (decree_order's own state)
    #   record.sh <machine> <file> that order file, hashed now: a `commit` script calls it for a
    #                              run with `order:` so the line is in the run's one commit
    set -euo pipefail
    # The sha256 of stdin; macOS has shasum, not sha256sum.
    order_sha256() {
      if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -d' ' -f1
    }
    if [ $# -ge 2 ]; then
      machine=$1
      file=$2
      path=".decree/machines/${machine}/order/${file}"
      [ -f "${path}" ] || exit 0
      hash=$(order_sha256 < "${path}")
    else
      IFS="$(printf '\t')" read -r machine file hash < "${DECREE_RUN_DIR}/next"
    fi
    record=".decree/machines/${machine}/state/order.git.txt"
    mkdir -p "$(dirname "${record}")"
    {
      [ -f "${record}" ] && awk -v f="${file}" '$1 != f' "${record}"
      echo "${file} ${hash}"
    } | LC_ALL=C sort > "${record}.tmp"
    mv "${record}.tmp" "${record}"
    echo "recorded ${machine}/order/${file}"
  wait.sh: |
    #!/usr/bin/env bash
    # decree_order's pause needs no answer: its timeout is the timer.
    true
cron:
  boot.md: |
    ---
    cron: '@reboot'
    ---
    Run each machine's order/ files that have not run, or changed since they ran.
---
# decree_order

Ordered work for every machine, run when the daemon starts. A machine's `order/` folder, `.decree/machines/<machine>/order/`, holds messages to run in file-name order, one at a time: the declared state of what that machine manages ("this is how things should be"), not commands. `decree init` adds this plugin; delete `.decree/plugins/order.md` to go without it.

Each time `decree daemon` starts (and `decree daemon --once`, which CI and a system crontab run), its cron file `boot.md` (`@reboot`) starts this machine, which decides what runs next and records what finished, as a Kubernetes CronJob creates Jobs and a migration tool records each migration ([D108](https://github.com/jtmckay/decree/blob/main/docs/decisions.md#d108-each-order-file-runs-as-its-own-top-level-run)):

1. waits until `.decree/inbox/` is empty and no other run is executing or pending (machines run at once; a run waiting for a reply or a timer does not count, nor a message or run that a file in `.decree/attention/` holds), so a file starts only once everything before it has been processed, its follow-ups included;
2. finds the first file, across every machine's `order/`, by file name (the machine's name breaks a tie), that has not run, or changed since it ran;
3. queues it with `decree emit` as a top-level run of its own, as a message a person queues: no `parent`, its own root run. Its `machine` is the folder's unless it names another, and it gets `order: <machine>/<file>` so its scripts know which file it is. The emit's idempotency key is `order:<machine>/<file>:<sha256>`, so a start that was killed after queuing it gets the same run back, and `state/runs.txt` (git ignores it) records `<machine>/<file> <sha256> <run id>`;
4. waits as in 1, the file's run counting like any other, then looks at that run. Finished in any state but `failed`: it records `<file> <sha256>` in that machine's `state/order.git.txt` and goes back to 1. Still working, or waiting for a timer or a child run: it looks again later.

A file whose run fails stops the files after it. This run prints one line, ``order: develop/B03-x.md: run <id> failed; `decree retry <id>`, and the next start goes on``, and ends in `done`: it does not fail, and leaves no attention file, since the file's run has its own. The same goes for a run that was interrupted or cancelled, one waiting for a person, and one a file in `.decree/attention/` holds. Each start looks at that same run again rather than queuing the file again: retry it (`decree retry <id>`), and once it finishes the next start records it and goes on; edit the file instead, and the new version is queued afresh. A file you edit runs again, so write each one to be safe to re-run: check, then change only what differs. Name files so they sort in the order to run (`A01-setup.md`, `A02-…`); a machine with no `order/` has none.

An order run of decree 0.6 ran each file as its child, waiting in its state `run`. After an upgrade, the next start takes over from such a run that still waits: the child, found by its `order:`, is that file's run, looked at as above. When the child finishes, the old run writes it down the same way and goes on, or ends if a newer order run is working.

- **Commit** each `order/` folder and each `state/order.git.txt` (`decree init`'s `.gitignore` keeps both in git), so a fresh clone runs only what has not run.
- **One file per start:** set `ORDER_MAX=1` for the daemon (`ORDER_MAX=1 decree daemon --once`); the rest wait for the next start.
- **Needs:** `jq`, and `sha256sum` or `shasum` (macOS has it), on `PATH`.

## Queue a message only when it changed

Two scripts here let any machine reconcile rather than repeat: give a message a key, and it is queued only when it differs from the last one queued with that key.

```bash
# In a script of machine `decree_newsletter`: queue this week's issue once, and again only if it changes.
.decree/machines/decree_order/scripts/emit_if_changed.sh weekly --machine publish < "$DECREE_RUN_DIR/issue.md"
```

- `emit_if_changed.sh <key> [decree emit options] < message` keeps the latest hash in the calling machine's `$DECREE_STATE_DIR/<key>.txt`, which git ignores.
- `emit_if_changed_git.sh` keeps it in `<key>.git.txt`, which git tracks: commit it with the change that made the message, and a fresh clone queues nothing that already ran.

A plugin that uses them lists `decree_order` in its `needs`.
