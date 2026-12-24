//! Every project in `examples/` is a 0.5 project.
//! `decree check` passes in each without a warning, before any other command (it installs the
//! project's plugins first, as in a fresh clone), no 0.4 word remains in the examples,
//! `plugins/`, `src/`, `docs/reference/`, `README.md` or `tests/`, and each README's commands
//! run as written, with a stub on `PATH` for the services they call.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod common;
use common::write_script;

/// Words from decree 0.4 that must not appear in `src/`, `docs/reference/`, `README.md`,
/// `tests/` or `examples/`, matched as whole words, ignoring case. `docs/decisions.md` and
/// `docs/code-review.md` keep the history, and this file holds the list.
/// Versions are named precisely (`0.4.2`, `decree 0.4`, `v0.4`), so a number such as a
/// confidence threshold of `0.4` or a ComfyUI workflow's `"version": 0.4` is not one.
const VERSION_TERMS: &[&str] = &[
    "routine",
    "config.yml",
    "migrate-0.4",
    "0.4.2",
    "decree 0.4",
    "v0.4",
];

/// 0.4 concepts that must not appear in `examples/` either.
const OLD_TERMS: &[&str] = &["routines", "outbox", "hooks", "ai_router"];

/// This file, which holds the word lists.
const THIS_FILE: &str = "tests/examples_test.rs";

/// The example frozen partway through its life: it commits their queues, recorded runs
/// and ledger so they can be read, and `replay_test.rs` replays the runs. The other examples
/// start fresh.
const RECORDED: &[&str] = &["project"];

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn examples() -> PathBuf {
    repo().join("examples")
}

/// The examples that are decree projects, in name order.
fn projects() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(examples())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join(".decree").is_dir())
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whole-word matches of `term` in `line`, ignoring case, as `rg -w -i` finds them.
fn has_word(line: &str, term: &str) -> bool {
    let line = line.to_lowercase();
    line.match_indices(term).any(|(i, _)| {
        let before = line[..i].chars().next_back();
        let after = line[i + term.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

#[test]
fn every_example_passes_check_without_a_warning() {
    let names = projects();
    // The other examples are official plugins (`plugins/`), and keep only their demo
    // messages and what is not a plugin.
    assert_eq!(names, ["project"]);
    for name in names {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(&examples().join(&name), dir.path());
        // As after a clone: git ignores what is installed, so install it first.
        let install = Command::new(env!("CARGO_BIN_EXE_decree"))
            .arg("install")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            install.status.success(),
            "decree install in examples/{name}: {}",
            String::from_utf8_lossy(&install.stderr)
        );
        let out = Command::new(env!("CARGO_BIN_EXE_decree"))
            .arg("check")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
            "decree check in examples/{name} ({}):\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// The 0.4 words on one line of `rel` (a path relative to the repository).
fn old_words(rel: &Path, line: &str) -> Vec<&'static str> {
    let in_examples = rel.starts_with("examples") || rel.starts_with("plugins");
    VERSION_TERMS
        .iter()
        .chain(if in_examples { OLD_TERMS } else { &[] })
        .copied()
        .filter(|term| has_word(line, term))
        .collect()
}

#[test]
fn no_0_4_word_in_src_docs_readme_tests_or_examples() {
    let mut all = Vec::new();
    for root in ["src", "docs/reference", "tests", "examples", "plugins"] {
        files(&repo().join(root), &mut all);
    }
    all.push(repo().join("README.md"));
    let mut hits = Vec::new();
    for path in all {
        let rel = path.strip_prefix(repo()).unwrap();
        if rel == Path::new(THIS_FILE) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue; // not text
        };
        for (n, line) in text.lines().enumerate() {
            let words = old_words(rel, line);
            if !words.is_empty() {
                hits.push(format!("{}:{}: {words:?}: {line}", rel.display(), n + 1));
            }
        }
    }
    assert!(hits.is_empty(), "0.4 words remain:\n{}", hits.join("\n"));
}

#[test]
fn the_0_4_scan_matches_versions_not_thresholds() {
    let doc = Path::new("docs/reference/x.md");
    assert_eq!(
        old_words(doc, "as decree 0.4.2 did"),
        ["0.4.2", "decree 0.4"]
    );
    assert_eq!(old_words(doc, "In v0.4, a Routine"), ["routine", "v0.4"]);
    assert!(old_words(
        Path::new("examples/text-to-media/.decree/machines/comfy/scripts/a.json"),
        "\"version\": 0.4"
    )
    .is_empty());
    assert_eq!(old_words(doc, "no .decree/config.yml"), ["config.yml"]);
    assert!(old_words(doc, "check: { confidence: c, at_least: 0.4 }").is_empty());
    assert!(old_words(doc, "\"ts\":\"2026-10-01T14:43:30.410Z\", 0.45").is_empty());
    assert!(old_words(doc, "a hooks list, the outbox").is_empty());
    let example = Path::new("examples/x/README.md");
    assert_eq!(
        old_words(example, "hooks and routines"),
        ["routines", "hooks"]
    );
}

#[test]
fn every_example_ships_its_graph_not_its_schema_and_starts_fresh_unless_recorded() {
    for name in projects() {
        let decree = examples().join(&name).join(".decree");
        assert!(decree.join("system.md").is_file(), "{name}: no graph");
        // Editors read the hosted schemas; a local copy is generated (by `decree install`)
        // and ignored, so none is committed.
        let tracked = std::process::Command::new("git")
            .arg("-C")
            .arg(&decree)
            .args(["ls-files", "schema"])
            .output()
            .unwrap();
        assert!(
            !tracked.status.success() || tracked.stdout.is_empty(),
            "{name}: .decree/schema is committed"
        );
        let gitignore = fs::read_to_string(decree.join(".gitignore")).unwrap();
        assert!(
            gitignore.lines().any(|l| l == "schema/"),
            "{name}: .gitignore does not list schema/"
        );
        // Secrets stay out of git; only the template is committed.
        for line in [".env*", "!.env.example"] {
            assert!(
                gitignore.lines().any(|l| l == line),
                "{name}: .gitignore does not list {line}"
            );
        }
        for gone in ["routines", "outbox"] {
            assert!(!decree.join(gone).exists(), "{name}: .decree/{gone} exists");
        }
        let recorded = RECORDED.contains(&name.as_str());
        assert_eq!(
            decree.join("runs").is_dir(),
            recorded,
            "{name}: .decree/runs"
        );
        if !recorded {
            for gone in ["processed.md", "inbox"] {
                assert!(!decree.join(gone).exists(), "{name}: .decree/{gone} exists");
            }
        }
        // Its machines are plugins, each drawn in its graph.md; git ignores the installed copies.
        for line in ["machines/**", "!machines/*/graph.md"] {
            assert!(
                gitignore.lines().any(|l| l == line),
                "{name}: .gitignore does not list {line}"
            );
        }
        let mut plugins = Vec::new();
        files(&decree.join("plugins"), &mut plugins);
        assert!(!plugins.is_empty(), "{name}: no plugins");
        for plugin in plugins {
            let stem = plugin.file_stem().unwrap().to_string_lossy();
            // A library has no machine to draw.
            let library = !fs::read_to_string(&plugin)
                .unwrap()
                .contains("\nmachine:\n");
            assert!(
                library || decree.join(format!("machines/{stem}/graph.md")).is_file(),
                "{}: no graph",
                plugin.display()
            );
            let text = fs::read_to_string(&plugin).unwrap();
            assert!(!text.contains("$schema="), "{}", plugin.display());
        }
    }
}

// --- README commands -------------------------------------------------------

/// Stand-ins for the tools the examples call. Each does just enough for the
/// next script to find what it expects.
const STUBS: &[(&str, &str)] = &[
    // `-o <file>` gets a body; ComfyUI's /upload/image and /history/<id> get a reply that
    // names one saved image; anything else gets a ComfyUI prompt id.
    (
        "curl",
        r#"out=""; url=""
while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift 2 ;; http*) url=$1; shift ;; *) shift ;; esac; done
if [ -n "$out" ]; then echo stub > "$out"
elif [[ "$url" == */upload/image ]]; then printf '{"name":"stub.png","subfolder":"","type":"input"}'
elif [[ "$url" == */history/* ]]; then printf '{"stub":{"status":{"status_str":"success"},"outputs":{"9":{"images":[{"filename":"stub.png","subfolder":"","type":"output"}]}}}}'
else printf '{"prompt_id":"stub"}'; fi"#,
    ),
];

/// Runs `decree daemon` until every queued message has a finished run, then
/// stops it with SIGTERM, which is a clean exit (0).
const RUN_DAEMON: &str = r#"run_daemon() {
  decree daemon --interval 1s & local pid=$!
  for _ in $(seq 100); do
    if [ -z "$(ls .decree/inbox)" ] && ! grep -L '^state: \(done\|failed\)' .decree/runs/*/message.md | grep -q .; then
      break
    fi
    sleep 0.1
  done
  kill -TERM "$pid"
  wait "$pid"
}
"#;

fn readme_bash_blocks(readme: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in readme.lines() {
        match current.as_mut() {
            None if line.trim_end() == "```bash" => current = Some(String::new()),
            None => {}
            Some(_) if line.trim_end() == "```" => blocks.push(current.take().unwrap()),
            Some(block) => {
                block.push_str(line);
                block.push('\n');
            }
        }
    }
    assert!(current.is_none(), "unclosed ```bash block");
    blocks
}

/// Copies `examples/<name>` into a temp directory (as `examples/<name>`, so the
/// README's `cd` and paths work), runs `prepare` there and then every line of the README's
/// ```bash blocks in one shell, with the stubs and this build of decree first
/// on PATH. `decree daemon` runs
/// until the queue is empty, then gets SIGTERM. Returns the project copy.
fn run_readme(name: &str, prepare: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("examples").join(name);
    copy_dir(&examples().join(name), &project);

    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for (tool, body) in STUBS {
        write_script(&bin.join(tool), &format!("#!/usr/bin/env bash\n{body}\n"));
    }
    let decree_dir = Path::new(env!("CARGO_BIN_EXE_decree")).parent().unwrap();
    let path = std::env::join_paths(
        [bin, decree_dir.to_path_buf()]
            .into_iter()
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let readme = fs::read_to_string(examples().join(name).join("README.md")).unwrap();
    let mut script = format!("set -euo pipefail\n{RUN_DAEMON}({prepare})\n");
    for block in readme_bash_blocks(&readme) {
        for line in block.lines() {
            if line == "decree daemon" {
                script.push_str("run_daemon\n");
            } else {
                script.push_str(line);
                script.push('\n');
            }
        }
    }

    let out = Command::new("bash")
        .arg("-c")
        .arg(&script)
        .current_dir(dir.path())
        .env("PATH", path)
        // The caller's own order limit (run-queue.sh sets one) is not the example's.
        .env_remove("ORDER_MAX")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "examples/{name}/README.md commands failed ({}):\nscript:\n{script}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    dir
}

/// Every run in the project ended in `done`; returns how many there are.
fn all_runs_done(project: &Path) -> usize {
    let runs = project.join(".decree/runs");
    let mut count = 0;
    for entry in fs::read_dir(&runs).unwrap() {
        let message = entry.unwrap().path().join("message.md");
        let text = fs::read_to_string(&message).unwrap();
        assert!(
            text.lines().any(|l| l == "state: done"),
            "{}:\n{text}",
            message.display()
        );
        count += 1;
    }
    count
}

/// The order files `machine` has run, from its `state/order.git.txt`.
fn ordered(project: &Path, machine: &str) -> Vec<String> {
    fs::read_to_string(
        project
            .join(".decree/machines")
            .join(machine)
            .join("state/order.git.txt"),
    )
    .unwrap()
    .lines()
    .map(str::to_owned)
    .collect()
}

/// jq is a real dependency of `text-to-media`'s scripts, not a stand-in.
fn has_jq() -> bool {
    let found = Command::new("jq").arg("--version").output().is_ok();
    if !found {
        eprintln!("jq is not installed: skipping this example's README commands");
    }
    found
}

#[test]
fn text_to_media_readme_commands_run() {
    if !has_jq() {
        return;
    }
    // The README's prerequisite: a picture of yours for the third render, in the project the
    // README makes.
    let dir = run_readme(
        "text-to-media",
        "mkdir -p renders/images && echo picture > renders/images/reference.png",
    );
    let project = dir.path().join("renders");
    assert_eq!(ordered(&project, "decree_comfy").len(), 4);
    // The four order files, the lighthouse, and the `order` and `skill` runs of each of the
    // two daemon starts.
    assert_eq!(all_runs_done(&project), 9);
    for render in [
        "unicorn_landscape",
        "character_lily_fullbody",
        "style_transfer_demo",
        "lily_waving",
        "lighthouse",
    ] {
        assert!(
            project.join(format!("output/{render}.png")).is_file(),
            "{render}"
        );
    }
    let run = common::run_of(&project.join(".decree"), "04-animate-character.md");
    let payload = fs::read_to_string(
        project
            .join(".decree/runs")
            .join(run)
            .join("comfy-payload.json"),
    )
    .unwrap();
    assert!(payload.contains("The character gently waves"), "{payload}");
}

/// The examples' commands only read the example: nothing runs there, and `decree graph`
/// changes nothing. `decree check` installs its plugins into `machines/` and `scripts/`
/// (recording each in `cache/`), which git ignores.
fn assert_readme_reads_only(name: &str) {
    let dir = run_readme(name, "true");
    let project = dir.path().join("examples").join(name);
    // Leave out what `decree install` writes and git ignores, here and in the example
    // itself (installed there too when a person or a test runs it in the example directory).
    let not_installed = |root: &Path, p: &PathBuf| {
        let rel = p.strip_prefix(root).unwrap();
        !["machines", "scripts", "cache", "schema", "archive"]
            .iter()
            .any(|d| rel.starts_with(Path::new(".decree").join(d)))
    };
    let mut copied = Vec::new();
    files(&project, &mut copied);
    copied.retain(|p| not_installed(&project, p));
    let mut original = Vec::new();
    files(&examples().join(name), &mut original);
    original.retain(|p| not_installed(&examples().join(name), p));
    assert_eq!(copied.len(), original.len(), "{name}");
    for path in original {
        let rel = path.strip_prefix(examples().join(name)).unwrap();
        assert_eq!(
            fs::read(project.join(rel)).unwrap(),
            fs::read(&path).unwrap(),
            "{name}/{}",
            rel.display()
        );
    }
}

#[test]
fn project_readme_commands_run() {
    assert_readme_reads_only("project");
}

#[test]
fn route_by_complexity_readme_commands_run() {
    assert_readme_reads_only("route-by-complexity");
}

/// `decree <args>` in `project`, which must succeed; its stdout.
fn decree_in(project: &Path, args: &[&str]) -> String {
    let out = common::decree_at(project).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "decree {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The id and final state (empty while it waits) of each run of `machine`, oldest first.
fn runs_of(project: &Path, machine: &str) -> Vec<(String, String)> {
    let mut runs: Vec<(String, String)> = fs::read_dir(project.join(".decree/runs"))
        .unwrap()
        .filter_map(|e| {
            let dir = e.unwrap().path();
            let text = fs::read_to_string(dir.join("message.md")).unwrap();
            let key = |k: &str| {
                text.lines()
                    .find_map(|l| l.strip_prefix(k))
                    .unwrap_or_default()
                    .to_string()
            };
            (key("machine: ") == machine).then(|| {
                let id = dir.file_name().unwrap().to_string_lossy().into_owned();
                (id, key("state: "))
            })
        })
        .collect();
    runs.sort();
    runs
}

/// The backup is whole, old ones go only past `keep`, and one that cannot be made deletes
/// nothing.
#[test]
fn backup_readme_commands_run() {
    let dir = run_readme("backup", ":");
    let project = dir.path().join("my-backup");
    let archives = || {
        let mut names: Vec<String> = fs::read_dir(project.join("backups"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    let first = archives();
    assert_eq!(first.len(), 1, "{first:?}");
    let restored = dir.path().join("restored");
    fs::create_dir(&restored).unwrap();
    assert!(Command::new("tar")
        .arg("-xzf")
        .arg(project.join("backups").join(&first[0]))
        .arg("-C")
        .arg(&restored)
        .status()
        .unwrap()
        .success());
    assert_eq!(
        fs::read_to_string(restored.join("note.txt")).unwrap(),
        "keep me\n"
    );

    for old in [
        "20200101T020000.000000Z-00000a.tar.gz",
        "20200102T020000.000000Z-00000b.tar.gz",
        "mine.txt",
    ] {
        fs::write(project.join("backups").join(old), "").unwrap();
    }
    decree_in(&project, &["run", "backup", "--param", "keep=3"]);
    let kept = archives();
    assert_eq!(kept.len(), 4, "{kept:?}");
    assert!(!kept.contains(&"20200101T020000.000000Z-00000a.tar.gz".to_string()));
    assert!(kept.contains(&"mine.txt".to_string()));

    // An empty folder makes an archive that holds nothing: no old one goes for it.
    fs::remove_file(project.join("documents/note.txt")).unwrap();
    let out = common::decree_at(&project)
        .args(["run", "backup", "--param", "keep=1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    for name in kept {
        assert!(archives().contains(&name), "{name} was deleted");
    }
}

/// A deploy waits for a person, ships what they approved, and one that fails its smoke test
/// puts back what was live.
#[test]
fn deploy_readme_commands_run() {
    let dir = run_readme("deploy", ":");
    let project = dir.path().join("my-site");
    // With no terminal to ask in, the first release waits. The second, broken, went back to
    // nothing, since nothing was live.
    let runs = runs_of(&project, "deploy");
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(
        [runs[0].1.as_str(), runs[1].1.as_str()],
        ["approval", "rolled_back"]
    );
    let current = project.join("live/current");
    assert!(fs::symlink_metadata(&current).is_err());

    // What ships is what was built, not what site/ holds by now.
    decree_in(&project, &["reply", &runs[0].0, "approve"]);
    decree_in(&project, &["daemon", "--once"]);
    assert_eq!(runs_of(&project, "deploy")[0].1, "done");
    let live = || fs::read_to_string(current.join("index.html")).unwrap();
    assert_eq!(live(), "<h1>Hello</h1>\n");

    decree_in(&project, &["run", "deploy", "Still an empty page"]);
    let third = runs_of(&project, "deploy")[2].0.clone();
    decree_in(&project, &["reply", &third, "approve"]);
    decree_in(&project, &["daemon", "--once"]);
    assert_eq!(runs_of(&project, "deploy")[2].1, "rolled_back");
    assert_eq!(live(), "<h1>Hello</h1>\n");
}
