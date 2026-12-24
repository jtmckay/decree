---
name: backup
machine:
  description: Archive a folder, read the archive back to prove it is whole, then delete the oldest ones.
  data:
    keep: { type: int, default: 7, description: How many archives to keep. }
  initial: archive
  states:
    archive:
      invoke: archive
      transitions: { done: verify }
    verify:
      invoke: verify
      transitions: { done: prune }
    prune:
      invoke: prune
      transitions: { done: done }
    done: { final: true }
    failed: { final: true }
scripts:
  archive.sh: |
    #!/usr/bin/env bash
    # Archive the folder $BACKUP_FROM to $BACKUP_TO/<run id>.tar.gz, and leave the archive's
    # path in the run's folder for verify. It has its name only once it is whole. A run id
    # starts with its UTC time, and no two are the same.
    set -euo pipefail
    from=${BACKUP_FROM:?set it in .decree/.env: the folder to back up}
    to=${BACKUP_TO:?set it in .decree/.env: the folder the archives go to}
    mkdir -p "${to}"
    archive="${to}/${DECREE_MESSAGE_ID}.tar.gz"
    tar -czf "${archive}.partial" -C "${from}" .
    mv "${archive}.partial" "${archive}"
    echo "${archive}" > "${DECREE_RUN_DIR}/archive"
    echo "archived ${from} to ${archive}"
  verify.sh: |
    #!/usr/bin/env bash
    # Read every file back out of the archive, and fail if one cannot be, or there is none: a
    # backup nobody has read back is a guess.
    set -euo pipefail
    archive=$(cat "${DECREE_RUN_DIR}/archive")
    tar -xzOf "${archive}" > /dev/null
    files=$(tar -tzf "${archive}" | grep -vc '/$' || true)
    echo "read ${files} file(s) back from ${archive}"
    [ "${files}" -gt 0 ]
  prune.sh: |
    #!/usr/bin/env bash
    # Delete all but the newest $DECREE_DATA_KEEP archives. The names start with their time, so they sort.
    # Only a run whose archive was verified gets here.
    set -euo pipefail
    { ls -1 "${BACKUP_TO:?}" | grep -E '^[0-9]{8}T[0-9]{6}\.[0-9]{6}Z-[0-9a-f]{6}\.tar\.gz$' || true; } | sort -r |
      tail -n "+$((DECREE_DATA_KEEP + 1))" | while IFS= read -r old; do
        rm "${BACKUP_TO:?}/${old:?}"
        echo "deleted ${old}"
      done
cron:
  nightly.md: |
    ---
    cron: 0 2 * * *
    ---
    The nightly backup.
---
# backup

Archives the folder `BACKUP_FROM` to `BACKUP_TO`, reads every file back out of the archive, and keeps the newest 7. Set both in `.decree/.env`. `decree daemon` runs it every night at 02:00.
