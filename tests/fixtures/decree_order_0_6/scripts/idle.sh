#!/usr/bin/env bash
# decree_order's idle: `idle` when inbox/ is empty and no other run is executing or about to
# (active or pending: machines run at once), so the next file starts only once
# everything before it has been processed, its follow-ups included; `busy` otherwise. A
# run waiting for a reply or a timer does not count. One order run works at a time: if
# another is still going (active, waiting or pending), this one ends with `other`.
set -euo pipefail
lock="${DECREE_STATE_DIR}/running"
if [ -s "${lock}" ] && [ "$(cat "${lock}")" != "${DECREE_MESSAGE_ID}" ]; then
  other=$(cat "${lock}")
  status=$("${DECREE:-decree}" status "${other}" --format json 2>/dev/null | jq -r '.status // empty' || true)
  case ${status} in
    active | waiting | pending)
      echo "order run ${other} is ${status}; it runs the order files"
      echo other > "${DECREE_EVENT_FILE}"
      exit 0
      ;;
  esac
fi
echo "${DECREE_MESSAGE_ID}" > "${lock}"
# Busy: pause until order.deadline, 1s after the first look and doubling up to 30s
# while the daemon stays busy; the count is reset once it is idle. Says why only on the
# first look of a pause, so a long run adds no line per look.
pauses="${DECREE_RUN_DIR}/order.pauses"
busy() {
  local k t ms
  k=$(cat "${pauses}" 2>/dev/null || echo 0)
  (( k > 0 )) || echo "$1"
  t="${EPOCHREALTIME//[!0-9]/}"
  ms=$(( 10#$t / 1000 + (k >= 5 ? 30000 : 1000 << k) ))
  jq -nr --argjson ms "${ms}" '($ms / 1000 | floor | strftime("%Y-%m-%dT%H:%M:%S")) + "." + ("00" + ($ms % 1000 | tostring))[-3:] + "Z"' \
    > "${DECREE_RUN_DIR}/order.deadline"
  echo $(( k + 1 )) > "${pauses}"
  echo busy > "${DECREE_EVENT_FILE}"
}
# A message or a pending run that a file in .decree/attention/ holds (`held`) waits for a
# person, not for this run: it does not count.
status=$("${DECREE:-decree}" status --format json)
queued=$(jq -r '.queued.inbox - .queued.held | length' <<<"${status}")
if [ "${queued}" != 0 ]; then
  busy "messages are queued in inbox/"
  exit 0
fi
others=$(jq -r --arg me "${DECREE_MESSAGE_ID}" \
  '[.runs.active[], .runs.pending[]] | map(select(.id != $me and (.held | not))) | length' <<<"${status}")
if [ "${others}" != 0 ]; then
  busy "${others} other run(s) executing or about to"
else
  rm -f "${pauses}"
  echo idle > "${DECREE_EVENT_FILE}"
fi
