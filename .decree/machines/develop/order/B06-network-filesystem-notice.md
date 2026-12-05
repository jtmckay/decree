---
machine: develop
---
# B06: Say when `.decree/` is on a network filesystem, and document the supported layout

## Overview

decree's concurrency slots and run locks rely on `flock` and on `link`/`rename` being atomic and visible at once to every process sharing the project (machines.md, Concurrency; messages.md, Run lock). On a local filesystem they are. On NFS (v3's lock daemon in particular) and on SMB/CIFS and FUSE mounts they may not be, and a lost or unshared lock means two processes step one run. The B03 socket is local to one host too. A common, safe layout is `.decree/` on a local disk with the project backed up to network storage; running decree with `.decree/` itself on a network mount should at least be visible.

The filesystem type can be read reliably: `statfs`'s `f_type` on Linux (`NFS_SUPER_MAGIC`, `SMB_SUPER_MAGIC`, `SMB2_MAGIC_NUMBER`, `CIFS_MAGIC_NUMBER`, `FUSE_SUPER_MAGIC`, …) and `f_fstypename` on macOS and the BSDs (`nfs`, `smbfs`, `macfuse`, …). Watching for a test file's own change is not a reliable probe and is not used: on NFS a host sees its own writes, but not another host's.

## Outcome

- At each start, `decree daemon` and `decree daemon --once` read the filesystem type of `.decree/` with `statfs` (through `libc`, already a dependency). On a network or FUSE filesystem they print, once: ``decree daemon: .decree/ is on <type>; locks across hosts are not guaranteed there. Keep .decree/ on a local disk (docs/reference/cli.md#where-decree-runs)``. They then run as usual. An unknown type, or a failed `statfs`, prints nothing.
- No flag silences it and none changes behaviour: it is information.
- A **"Where decree runs"** section in `docs/reference/cli.md`: `.decree/` on a local disk; back up the project (committed files and, if wanted, `runs/`) to network storage with standard tools (rsync, restic, a filesystem snapshot), never by running a second daemon against the copy; containers on one host may share `.decree/` through a bind mount or volume (the socket works across them); several hosts each need their own project folder.

## Constraints

- No new dependency. The list of filesystem types lives in one place in the code, with a comment naming its source (the Linux `statfs(2)` man page / `linux/magic.h`).
- Only this order's scope.
- If the reference docs and this order disagree in a way you cannot settle, write the question to a file named `STOP` in the run directory (the directory that holds the message file you were given) and end without further changes.
- No test calls a real model or the network. No test sleeps longer than it needs to.
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and `decree check` passes in every example directory.
- Documentation: the new section above; `SECURITY.md` if it discusses shared folders; CHANGELOG `[Unreleased]` under Added; no decision record is needed unless the implementation has to choose something this order leaves open.
- Print the evidence for each acceptance criterion (test names or command output) at the end of your reply.

## Acceptance Criteria

- **Given** the function that maps a filesystem type to "network or FUSE"
  **When** it is given the magic numbers (Linux) or type names (macOS) of NFS, SMB/CIFS, FUSE, ext4, xfs, btrfs, tmpfs, overlayfs and apfs
  **Then** it says network for the first three and local for the rest (a unit test; no network mount is needed)

- **Given** `decree daemon --once` in a project on the test machine's local temp directory
  **When** it starts
  **Then** it prints no filesystem notice

- **Given** the docs
  **When** "Where decree runs" is read
  **Then** it gives the local-disk layout, the backup advice, containers sharing a volume, and links from the notice's anchor resolve
