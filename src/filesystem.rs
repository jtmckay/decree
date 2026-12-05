//! Whether `.decree/` is on a network or FUSE filesystem (docs/reference/cli.md, Where decree
//! runs). decree's slots and run locks rely on `flock`, and on `link` and `rename` being atomic
//! and seen at once by every process sharing the project; on NFS, SMB/CIFS and FUSE mounts they
//! may not be across hosts. The daemon reads the type with `statfs` at each start and says so;
//! it changes nothing. An unknown type, or a failed `statfs`, says nothing.

use std::path::Path;

/// Linux `statfs` `f_type` magic numbers of network and FUSE filesystems, with the name the
/// notice gives. Source: the `statfs(2)` man page and `include/uapi/linux/magic.h` (and, for
/// `SMB2_MAGIC_NUMBER`, `CIFS_MAGIC_NUMBER`, `CEPH_SUPER_MAGIC` and `V9FS_MAGIC`, which
/// `magic.h` does not hold, the same man page). The only list of them in decree.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android")),
    allow(dead_code) // read on Linux; the unit test reads it everywhere
)]
const LINUX_NETWORK: &[(u32, &str)] = &[
    (0x6969, "nfs"),       // NFS_SUPER_MAGIC
    (0x517B, "smb"),       // SMB_SUPER_MAGIC
    (0xFE53_4D42, "smb2"), // SMB2_MAGIC_NUMBER
    (0xFF53_4D42, "cifs"), // CIFS_MAGIC_NUMBER
    (0x6573_5546, "fuse"), // FUSE_SUPER_MAGIC
    (0x564C, "ncp"),       // NCP_SUPER_MAGIC
    (0x7375_7245, "coda"), // CODA_SUPER_MAGIC
    (0x5346_414F, "afs"),  // AFS_SUPER_MAGIC
    (0x6B41_4653, "afs"),  // AFS_FS_MAGIC
    (0x00C3_6400, "ceph"), // CEPH_SUPER_MAGIC
    (0x0102_1997, "9p"),   // V9FS_MAGIC
];

/// macOS and BSD `statfs` `f_fstypename` names of network and FUSE filesystems (`mount(8)`,
/// `getfsstat(2)`); a FUSE mount on FreeBSD may read `fusefs.<subtype>`. Kept beside
/// `LINUX_NETWORK`, as the one other list.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd"
    )),
    allow(dead_code) // read on the BSDs; the unit test reads it everywhere
)]
const BSD_NETWORK: &[&str] = &[
    "nfs", "smbfs", "afpfs", "webdav", "macfuse", "osxfuse", "fusefs", "fuse",
];

/// The name of a Linux filesystem type that is network or FUSE, or `None` for any other.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android")),
    allow(dead_code) // read on Linux; the unit test reads it everywhere
)]
pub(crate) fn linux_network(magic: u32) -> Option<&'static str> {
    LINUX_NETWORK
        .iter()
        .find(|(m, _)| *m == magic)
        .map(|(_, name)| *name)
}

/// Whether a macOS or BSD filesystem type name is network or FUSE.
#[cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd"
    )),
    allow(dead_code) // read on the BSDs; the unit test reads it everywhere
)]
pub(crate) fn bsd_network(name: &str) -> bool {
    let base = name.split_once('.').map_or(name, |(base, _)| base);
    BSD_NETWORK.contains(&base)
}

/// The network or FUSE filesystem type `dir` is on, or `None` when it is local, unknown, or
/// `statfs` fails.
pub(crate) fn network_type(dir: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `path` is a NUL-terminated string and `stat` points to a `statfs` to fill.
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `statfs` returned 0, so it filled `stat`.
    let stat = unsafe { stat.assume_init() };
    type_of(&stat)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn type_of(stat: &libc::statfs) -> Option<String> {
    // `f_type`'s width and sign differ by target; every magic number fits in 32 bits.
    #[allow(clippy::unnecessary_cast)]
    let magic = stat.f_type as u32;
    linux_network(magic).map(str::to_string)
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd"
))]
fn type_of(stat: &libc::statfs) -> Option<String> {
    let bytes: Vec<u8> = stat
        .f_fstypename
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    let name = String::from_utf8_lossy(&bytes).into_owned();
    bsd_network(&name).then_some(name)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd"
)))]
fn type_of(_stat: &libc::statfs) -> Option<String> {
    None
}

/// The line `decree daemon` and `daemon --once` print at start when `decree_dir` is on a network
/// or FUSE filesystem, or `None`.
pub(crate) fn notice(decree_dir: &Path) -> Option<String> {
    network_type(decree_dir).map(|kind| notice_line(&kind))
}

/// Print `notice` for the project's `.decree/` on stderr, at a daemon's start: information only.
pub(crate) fn start_notice(project_root: &Path) {
    if let Some(line) = notice(&project_root.join(crate::layout::DECREE_DIR)) {
        crate::commands::report::notice(line);
    }
}

fn notice_line(kind: &str) -> String {
    format!(
        "decree daemon: .decree/ is on {kind}; locks across hosts are not guaranteed there. \
         Keep .decree/ on a local disk (docs/reference/cli.md#where-decree-runs)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_and_fuse_types_are_network_and_the_rest_local() {
        // Linux magic numbers (linux/magic.h).
        assert_eq!(linux_network(0x6969), Some("nfs"));
        assert_eq!(linux_network(0x517B), Some("smb"));
        assert_eq!(linux_network(0xFE53_4D42), Some("smb2"));
        assert_eq!(linux_network(0xFF53_4D42), Some("cifs"));
        assert_eq!(linux_network(0x6573_5546), Some("fuse"));
        for local in [
            0xEF53,      // EXT4_SUPER_MAGIC
            0x5846_5342, // XFS_SUPER_MAGIC
            0x9123_683E, // BTRFS_SUPER_MAGIC
            0x0102_1994, // TMPFS_MAGIC
            0x794C_7630, // OVERLAYFS_SUPER_MAGIC
        ] {
            assert_eq!(linux_network(local), None, "{local:#x}");
        }
        // macOS and BSD type names.
        for network in ["nfs", "smbfs", "macfuse", "osxfuse", "fusefs.sshfs"] {
            assert!(bsd_network(network), "{network}");
        }
        for local in ["apfs", "hfs", "ufs", "zfs", "tmpfs"] {
            assert!(!bsd_network(local), "{local}");
        }
    }

    #[test]
    fn a_local_temp_directory_and_a_failed_statfs_give_no_notice() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(notice(dir.path()), None);
        assert_eq!(notice(&dir.path().join("missing")), None);
    }

    #[test]
    fn the_notice_names_the_type_and_the_docs_anchor() {
        assert_eq!(
            notice_line("nfs"),
            "decree daemon: .decree/ is on nfs; locks across hosts are not guaranteed there. \
             Keep .decree/ on a local disk (docs/reference/cli.md#where-decree-runs)"
        );
    }
}
