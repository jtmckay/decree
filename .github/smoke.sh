#!/bin/sh
# Try a decree binary in an empty project: smoke.sh <absolute path to decree>. The release
# workflow runs it on each binary its machines can run: all but the Apple silicon one.
set -eu
decree=$1
dir=$(mktemp -d)
trap 'rm -rf "${dir}"' EXIT
cd "${dir}"
"${decree}" --version
"${decree}" init
"${decree}" new smoke
"${decree}" run smoke "it works" | tee out.txt
grep -q "smoke: it works" out.txt
"${decree}" export smoke
"${decree}" check
# The default plugins' own scripts too: the order queue runs one file and records it.
mkdir -p .decree/machines/smoke/order
printf '%s\n' "# First" > .decree/machines/smoke/order/01-first.md
"${decree}" daemon --once | tee out.txt
grep -q "smoke: # First" out.txt
"${decree}" status
echo "smoke: ok"
