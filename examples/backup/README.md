# Backup: a nightly job that checks its own work

Three scripts in a straight line, and no AI: archive a folder, read every file back out of the archive, then delete the oldest ones. A `crontab` line could run the first script; what the machine adds is that old archives go only after the new one was read back, and that a failure stays visible until someone deals with it.

```mermaid
stateDiagram-v2
    [*] --> archive
    archive --> verify: done
    archive --> failed: error
    verify --> prune: done
    verify --> failed: error
    prune --> done: done
    prune --> failed: error
    done --> [*]
    failed --> [*]
```

The whole machine is one plugin file, [`backup.md`](backup.md): its states, its scripts and its schedule.

## Running it

From a clone of decree, in a new project beside `examples/`:

```bash
mkdir -p my-backup/documents && cd my-backup
echo "keep me" > documents/note.txt
decree init
decree install ../examples/backup/backup.md
cat > .decree/.env <<'EOF'
BACKUP_FROM=documents
BACKUP_TO=backups
EOF
decree run backup
ls backups
```

`documents` and `backups` may be any folders; relative ones start at the project. In use, `BACKUP_TO` is on another disk. Leave `decree daemon` running, under systemd or in a container, and it backs up every night at 02:00.

## When it fails

Any script that exits non-zero ends the run in `failed`: a full disk, a folder that is gone, an archive with nothing in it. The run then has a file in `.decree/attention/`, and `decree status` lists it, until `decree retry <id>` succeeds or `decree dismiss <id>` says it was dealt with. Nothing was pruned.

## Changing it

- **How many to keep, for one run:** `decree run backup --param keep=30`; for all of them, `default:` in the machine.
- **When it runs:** the installed `.decree/machines/backup/cron/nightly.md` is yours to edit.
- **What it does:** edit `.decree/machines/backup/`, try it with `decree run backup`, and keep it with `decree export backup`. For a database, have `archive.sh` write a dump; for another machine, have it end with `rsync` or `rclone`.
