#!/usr/bin/env bash
# decree_order's record: the file next found ran; put `<file> <sha256>` in its machine's
# state/order.git.txt, in place of any line for that file, sorted. Commit that file:
# a fresh clone then runs nothing that already ran.
#   record.sh                  the file in $DECREE_RUN_DIR/next (decree_order's own state)
#   record.sh <machine> <file> that order file, hashed now: a `commit` script calls it for a
#                              run with `order:` so the line is in the run's one commit
set -euo pipefail
if [ $# -ge 2 ]; then
  machine=$1
  file=$2
  path=".decree/machines/${machine}/order/${file}"
  [ -f "${path}" ] || exit 0
  hash=$(sha256sum "${path}" | cut -d' ' -f1)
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
