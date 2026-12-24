//! `decree new` (docs/reference/cli.md, New): writes a machine and a script that check, draw,
//! run and export as they are, and refuses, writing nothing, a name it may not use.

use std::fs;
use tempfile::TempDir;

mod common;
#[path = "common/schema.rs"]
mod schema;
use common::decree_at;

fn project() -> TempDir {
    let dir = TempDir::new().unwrap();
    decree_at(&dir).arg("init").assert().success();
    dir
}

/// `decree <args>`: (exit code, stdout, stderr).
fn decree(dir: &TempDir, args: &[&str]) -> (i32, String, String) {
    let out = decree_at(dir).args(args).output().unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn a_new_machine_runs_and_is_kept_as_it_is() {
    let dir = project();
    let (code, stdout, stderr) = decree(&dir, &["new", "tidy_up2"]);
    assert_eq!(code, 0, "{stderr}");
    for line in [
        "wrote .decree/machines/tidy_up2/machine.yml",
        "decree run tidy_up2",
        "decree export tidy_up2",
    ] {
        assert!(stdout.contains(line), "{stdout}");
    }

    // Its graph is drawn, so the one thing `check` has to say is that no plugin keeps it yet.
    let (code, _, warnings) = decree(&dir, &["check"]);
    assert_eq!(code, 0, "{warnings}");
    assert!(!warnings.contains("graph"), "{warnings}");
    let (code, ran, stderr) = decree(&dir, &["run", "tidy_up2", "Two\nlines"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(ran.contains("tidy_up2: Two\nlines\n"), "{ran}");
    let (code, _, stderr) = decree(&dir, &["export", "tidy_up2"]);
    assert_eq!(code, 0, "{stderr}");
    let (code, stdout, stderr) = decree(&dir, &["check"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));
}

#[test]
fn the_json_names_the_files() {
    let dir = project();
    let (code, stdout, stderr) = decree(&dir, &["new", "hello", "--format", "json"]);
    assert_eq!(code, 0, "{stderr}");
    let doc: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let errors = schema::errors(&schema::validator(schema::CLI_NEW_SCHEMA), &doc);
    assert!(errors.is_empty(), "{errors:?}\n{doc}");
    assert_eq!(doc["machine"], "hello");
    for file in doc["files"].as_array().unwrap() {
        assert!(dir.path().join(file.as_str().unwrap()).is_file(), "{file}");
    }
}

#[test]
fn a_name_that_is_taken_reserved_or_no_name_is_refused() {
    let dir = project();
    let machines = dir.path().join(".decree/machines");
    let kept = "name: mine\n";
    common::write_file(&machines.join("mine/machine.yml"), kept);
    common::write_file(&dir.path().join(".decree/plugins/kept.md"), "a plugin");
    let before = fs::read_dir(&machines).unwrap().count();
    for (name, why) in [
        ("mine", ".decree/machines/mine is there already"),
        ("kept", ".decree/plugins/kept.md is there already"),
        ("decree_develop", "`decree install decree_develop` adds it"),
        ("decree_mine", "is reserved for the official plugins"),
        ("Hello", "does not match"),
        ("2fast", "does not match"),
        ("../up", "does not match"),
        ("", "does not match"),
    ] {
        let (code, stdout, stderr) = decree(&dir, &["new", name]);
        assert_eq!(code, 1, "{name}: {stdout}");
        assert!(stderr.contains(why), "{name}: {stderr}");
        assert!(stderr.contains("nothing was written"), "{name}: {stderr}");
    }
    assert_eq!(fs::read_dir(&machines).unwrap().count(), before);
    assert_eq!(
        fs::read_to_string(machines.join("mine/machine.yml")).unwrap(),
        kept
    );
}

/// `decree export` with no name takes a machine no plugin installed, once; one that does not
/// load is named and left, and does not stop the others.
#[test]
fn export_with_no_name_takes_a_new_machine() {
    let dir = project();
    assert_eq!(decree(&dir, &["new", "fresh"]).0, 0);
    let broken = dir.path().join(".decree/machines/broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("machine.yml"), "name: broken\n").unwrap();
    let file = dir.path().join(".decree/plugins/fresh.md");

    let (code, stdout, stderr) = decree(&dir, &["export", "--dry-run"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "would write .decree/plugins/fresh.md\n");
    assert!(!file.exists());

    let (code, stdout, stderr) = decree(&dir, &["export"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "wrote .decree/plugins/fresh.md\n");
    assert!(
        stderr.contains("not exported: machine `broken`"),
        "{stderr}"
    );
    assert!(file.is_file());
    assert!(!dir.path().join(".decree/plugins/broken.md").exists());

    std::fs::remove_file(broken.join("machine.yml")).unwrap();
    let (_, stdout, _) = decree(&dir, &["export"]);
    assert!(stdout.contains("nothing to export"), "{stdout}");

    // Its plugin file deleted, the machine waits for `decree install` to remove it: export
    // does not bring it back.
    fs::remove_file(&file).unwrap();
    let (_, stdout, _) = decree(&dir, &["export"]);
    assert!(stdout.contains("nothing to export"), "{stdout}");
    assert!(!file.exists());
}
