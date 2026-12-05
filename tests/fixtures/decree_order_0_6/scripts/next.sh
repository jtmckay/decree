#!/usr/bin/env bash
# decree_order's next: the first file, across every .decree/machines/<machine>/order/, that has
# not run, or changed since it ran: by file name, the machine's name breaking a tie. What
# ran is in that machine's state/order.git.txt, a line `<file> <sha256>` each. Writes the
# file to $DECREE_RUN_DIR/next.md, its `machine` the folder's unless it names one, with
# `order: <machine>/<file>` added, and names the event: `found`, or `none`. With
# ORDER_MAX set, it stops after that many files; the rest wait for the next start.
set -euo pipefail
machines=.decree/machines
max=${ORDER_MAX:-0}
count_file="${DECREE_RUN_DIR}/order-count"
count=$(cat "${count_file}" 2>/dev/null || echo 0)
if [ "${max}" -gt 0 ] && [ "${count}" -ge "${max}" ]; then
  echo "ran ${count} order file(s), ORDER_MAX=${max}: the rest wait for the next start"
  echo none > "${DECREE_EVENT_FILE}"
  exit 0
fi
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
  hash=$(sha256sum "${path}" | cut -d' ' -f1)
  record="${machines}/${machine}/state/order.git.txt"
  if [ -f "${record}" ] && grep -qxF "${file} ${hash}" "${record}"; then
    continue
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
  printf '%s\t%s\t%s\n' "${machine}" "${file}" "${hash}" > "${DECREE_RUN_DIR}/next"
  echo "$((count + 1))" > "${count_file}"
  echo "next: ${machine}/order/${file}"
  echo found > "${DECREE_EVENT_FILE}"
  exit 0
done < <(list)
echo "every order file has run, as it is now"
echo none > "${DECREE_EVENT_FILE}"
