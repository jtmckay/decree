//! `.github/workflows/release.yml` builds exactly the binaries install.sh asks for, tries
//! each on a machine of its own kind (`.github/smoke.sh`), all but the Apple silicon one, and
//! publishes only from a tag and only when every build passes. Reads this repository's files, and runs the smoke test on this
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

/// `(asset, target, runner, untried)` of each build.
fn builds(workflow: &Value) -> Vec<(String, String, String, bool)> {
    workflow["jobs"]["build"]["strategy"]["matrix"]["include"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|b| {
            let key = |k: &str| b[k].as_str().unwrap().to_string();
            let untried = b["untried"].as_bool().unwrap_or(false);
            (key("asset"), key("target"), key("runner"), untried)
        })
        .collect()
}

fn runs(job: &Value) -> String {
    let steps = job["steps"].as_sequence().unwrap();
    let runs: Vec<&str> = steps.iter().filter_map(|s| s["run"].as_str()).collect();
    runs.join("\n")
}

#[test]
fn it_builds_each_binary_install_sh_asks_for_on_a_machine_that_can_try_it() {
    let mut assets = Vec::new();
    for (asset, target, runner, untried) in builds(&workflow()) {
        // decree-<arch>-<os>, as install.sh names it.
        let (arch, os) = asset
            .strip_prefix("decree-")
            .unwrap()
            .split_once('-')
            .unwrap();
        assert!(target.starts_with(&format!("{arch}-")), "{asset}: {target}");
        let arm_runner = runner.ends_with("-arm") || runner == "macos-latest";
        let own_kind = (arch == "aarch64") == arm_runner;
        assert_eq!(untried, !own_kind, "{asset}: {runner}");
        // The one exception (D117): GitHub had no Apple silicon machine to give.
        assert_eq!(untried, asset == "decree-aarch64-macos", "{asset}");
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
fn it_publishes_from_a_tag_only_and_only_when_every_build_passes() {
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
    // Only an untried build skips the smoke test, and it is checked another way.
    let steps = workflow["jobs"]["build"]["steps"].as_sequence().unwrap();
    let condition = |command: &str| {
        let has = |s: &&Value| s["run"].as_str().is_some_and(|r| r.contains(command));
        steps.iter().find(has).unwrap()["if"].as_str().unwrap()
    };
    assert_eq!(condition(".github/smoke.sh"), "${{ !matrix.untried }}");
    assert_eq!(condition("codesign --verify"), "matrix.untried");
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
