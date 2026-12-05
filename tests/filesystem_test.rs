//! The filesystem notice (docs/reference/cli.md, Where decree runs): `decree daemon` and
//! `daemon --once` say when `.decree/` is on a network or FUSE filesystem, and nothing on a
//! local one. The type mapping itself is unit-tested in `src/filesystem.rs`.

mod common;
use common::decree_at;

/// AC: `decree daemon --once` in a project on the local temp directory prints no notice.
#[test]
fn daemon_once_on_a_local_disk_prints_no_filesystem_notice() {
    let dir = tempfile::tempdir().unwrap();
    decree_at(dir.path())
        .args(["init", "--ai", "claude"])
        .assert()
        .success();
    let out = decree_at(dir.path())
        .args(["daemon", "--once"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!text.contains("locks across hosts"), "{text}");
    assert!(!text.contains("where-decree-runs"), "{text}");
}
