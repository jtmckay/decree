#!/usr/bin/env bash
# {name}'s work. Exit 0 is the event `done`; anything else is `error`. It runs from the
# project's root; $DECREE_MESSAGE is the message, its frontmatter first.
set -euo pipefail
task=$(awk 'n > 1; /^---$/ { n++ }' "$DECREE_MESSAGE")
echo "$DECREE_MACHINE: ${task:-nothing asked}"
