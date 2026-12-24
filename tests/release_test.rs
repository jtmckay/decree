//! `.github/workflows/release.yml` builds, on a machine of its own kind, exactly the binaries
//! install.sh asks for, tries each (`.github/smoke.sh`), and publishes only from a tag and only
//! when all of them work. Reads this repository's files, and runs the smoke test on this
//! build; what GitHub's own machines do, only a run of the workflow shows.

use serde_norway::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn workflow() -> Value {
    let text = std::fs::read_to_string(repo().join(".github/workflows/release.yml")).unwrap();
    serde_norway::from_str(&text).unwrap()
}

/// `(asset, target, runner)` of each build.
fn builds(workflow: &Value) -> Vec<(String, String, String)> {
    workflow["jobs"]["build"]["strategy"]["matrix"]["include"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|b| {
            let key = |k: &str| b[k].as_str().unwrap().to_string();
            (key("asset"), key("target"), key("runner"))
        })
        .collect()
}

fn runs(job: &Value) -> String {
    let steps = job["steps"].as_sequence().unwrap();
    let runs: Vec<&str> = steps.iter().filter_map(|s| s["run"].as_str()).collect();
    runs.join("\n")
}

#[test]
fn it_builds_each_binary_install_sh_asks_for_on_its_own_kind_of_machine() {
    let mut assets = Vec::new();
    for (asset, target, runner) in builds(&workflow()) {
        // decree-<arch>-<os>, as install.sh names it.
        let (arch, os) = asset
            .strip_prefix("decree-")
            .unwrap()
            .split_once('-')
            .unwrap();
        assert!(target.starts_with(&format!("{arch}-")), "{asset}: {target}");
        let arm_runner = runner.ends_with("-arm") || runner == "macos-latest";
        assert_eq!(arch == "aarch64", arm_runner, "{asset}: {runner}");
        match os {
            // Static, so it runs on any distribution.
            "linux" => assert!(
                target.ends_with("-linux-musl") && runner.starts_with("ubuntu-"),
                "{asset}"
            ),
            "macos" => assert!(
                target.ends_with("-apple-darwin") && runner.starts_with("macos-"),
                "{asset}"
            ),
            _ => panic!("{asset}: install.sh knows no `{os}`"),
        }
        assets.push(asset);
    }
    assets.sort();
    assert_eq!(
        assets,
        [
            "decree-aarch64-linux",
            "decree-aarch64-macos",
            "decree-x86_64-linux",
            "decree-x86_64-macos"
        ]
    );
}

#[test]
fn it_publishes_from_a_tag_only_and_only_what_was_tried() {
    let workflow = workflow();
    let on = &workflow["on"];
    assert_eq!(on["push"]["tags"][0], "v*");
    assert!(
        on.as_mapping().unwrap().contains_key("workflow_dispatch"),
        "it can be tried by hand, before a tag"
    );
    assert_eq!(workflow["permissions"]["contents"], "read");
    let build = runs(&workflow["jobs"]["build"]);
    assert!(build.contains("--locked"), "{build}");
    assert!(build.contains(".github/smoke.sh"), "{build}");
    assert!(!build.contains("gh release"), "{build}");
    let publish = &workflow["jobs"]["publish"];
    assert_eq!(publish["needs"], "build");
    assert_eq!(publish["if"], "github.ref_type == 'tag'");
    assert!(runs(publish).contains("gh release create"));
}

/// The smoke test passes on this build, so the workflow fails only for a machine's own reasons.
#[test]
fn the_smoke_test_passes_on_this_build() {
    if Command::new("jq").arg("--version").output().is_err() {
        eprintln!("jq is not installed: skipping");
        return;
    }
    let out = Command::new(repo().join(".github/smoke.sh"))
        .arg(Path::new(env!("CARGO_BIN_EXE_decree")))
        .env_remove("ORDER_MAX")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
