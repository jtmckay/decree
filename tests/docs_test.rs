//! The documentation holds together: relative Markdown links resolve, the machine examples
//! in `docs/reference/machines.md` are the machines of `examples/project/`'s plugins (but for `release`,
//! which composes them), nothing points at the
//! removed implementation spec, `CHANGELOG.md` has the 0.5.0 entry and links the
//! versioning rule, the SchemaStore entry in `docs/editors.md` names the machine schema, and `SECURITY.md` states the permission mode the official plugins use. Reads this repository's files only; writes nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

mod common;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every file under `dir`, recursively, skipping the directories in `skip` (paths relative
/// to the repository root).
fn files_under(dir: &Path, skip: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        let rel = path.strip_prefix(repo()).unwrap();
        if skip.iter().any(|s| rel == Path::new(s)) {
            continue;
        }
        if path.is_dir() {
            files_under(&path, skip, out);
        } else {
            out.push(path);
        }
    }
}

/// The Markdown files whose links must resolve: `README.md`, `SECURITY.md`, `docs/`,
/// `examples/*/README.md`. (The decree skill's files are in `plugins/decree_skill.md`; its links are
/// to the repository on GitHub.)
fn markdown_files() -> Vec<PathBuf> {
    let root = repo();
    let mut all = vec![root.join("README.md"), root.join("SECURITY.md")];
    for entry in std::fs::read_dir(root.join("examples")).unwrap() {
        let readme = entry.unwrap().path().join("README.md");
        if readme.is_file() {
            all.push(readme);
        }
    }
    files_under(&root.join("docs"), &[], &mut all);
    all.retain(|p| p.extension().is_some_and(|e| e == "md"));
    all.sort();
    all
}

/// The lines of `text` outside fenced code blocks, with their line numbers.
fn prose_lines(text: &str) -> Vec<(usize, &str)> {
    let mut fence: Option<&str> = None;
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let marker = ["````", "```", "~~~"]
            .into_iter()
            .find(|m| trimmed.starts_with(m));
        match (fence, marker) {
            (None, Some(m)) => fence = Some(m),
            (Some(f), Some(m)) if m == f && trimmed.trim_end() == f => fence = None,
            (None, None) => out.push((i + 1, line)),
            _ => {}
        }
    }
    out
}

/// `line` with inline code spans removed.
fn without_code_spans(line: &str) -> String {
    let mut out = String::new();
    let mut parts = line.split('`');
    if let Some(first) = parts.next() {
        out.push_str(first);
    }
    for (i, part) in parts.enumerate() {
        if i % 2 == 1 {
            out.push_str(part);
        }
    }
    out
}

/// The targets of the inline links `[text](target)` in `line`.
fn link_targets(line: &str) -> Vec<String> {
    let line = without_code_spans(line);
    let mut targets = Vec::new();
    let mut rest = line.as_str();
    while let Some(i) = rest.find("](") {
        let after = &rest[i + 2..];
        let Some(end) = after.find(')') else { break };
        let target = match after.strip_prefix('<').and_then(|a| a.split_once('>')) {
            Some((t, _)) => t,
            None => {
                let t = after[..end].trim();
                t.split_once(' ').map_or(t, |(t, _)| t)
            }
        };
        targets.push(target.to_string());
        rest = &after[end..];
    }
    targets
}

/// GitHub's anchor for a heading: lowercase, drop everything but letters, digits, `-`,
/// `_` and spaces, then spaces to `-`.
fn slug(heading: &str) -> String {
    heading
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// The heading anchors of a Markdown file, with GitHub's `-1`, `-2` suffixes for repeats.
fn anchors(text: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    for (_, line) in prose_lines(text) {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if !(1..=6).contains(&hashes) || !line[hashes..].starts_with(' ') {
            continue;
        }
        let base = slug(&line[hashes..].replace('`', ""));
        let mut anchor = base.clone();
        let mut n = 0;
        while seen.contains(&anchor) {
            n += 1;
            anchor = format!("{base}-{n}");
        }
        seen.insert(anchor);
    }
    seen
}

/// The files whose relative links and anchors must resolve: the Markdown files above,
/// `CHANGELOG.md`, and the body of each official plugin in `plugins/` (its frontmatter is the
/// plugin's files, which links on GitHub from wherever they are installed).
fn linked_files() -> Vec<PathBuf> {
    let root = repo();
    let mut all = markdown_files();
    all.push(root.join("CHANGELOG.md"));
    for entry in std::fs::read_dir(root.join("plugins")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "md") {
            all.push(path);
        }
    }
    all.sort();
    all
}

/// The text of `file` whose links are checked, with each line's number unchanged: a plugin's
/// body, its frontmatter blanked; any other file whole.
fn linked_text(file: &Path) -> String {
    let text = std::fs::read_to_string(file).unwrap();
    if !file.starts_with(repo().join("plugins")) {
        return text;
    }
    let mut dashes = 0;
    text.lines()
        .map(|line| {
            if dashes < 2 {
                if line == "---" {
                    dashes += 1;
                }
                ""
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// AC (A16): every relative link and `#anchor` in `README.md`, `SECURITY.md`, `CHANGELOG.md`,
/// `docs/`, the examples' READMEs and the official plugins' bodies resolves.
#[test]
fn relative_markdown_links_resolve() {
    let root = repo();
    let mut broken = Vec::new();
    let files = linked_files();
    assert!(files.len() > 30, "found only {files:?}");
    for file in &files {
        let text = linked_text(file);
        for (line_no, line) in prose_lines(&text) {
            for target in link_targets(line) {
                if target.is_empty() || target.contains("://") || target.starts_with("mailto:") {
                    continue;
                }
                let (path, anchor) = match target.split_once('#') {
                    Some((p, a)) => (p, Some(a)),
                    None => (target.as_str(), None),
                };
                let resolved = if path.is_empty() {
                    file.clone()
                } else {
                    file.parent().unwrap().join(path)
                };
                let where_ = format!(
                    "{}:{line_no}: {target}",
                    file.strip_prefix(&root).unwrap().display()
                );
                if !resolved.exists() {
                    broken.push(format!("{where_}: no such file"));
                    continue;
                }
                if let Some(anchor) = anchor {
                    let ok = resolved.extension().is_some_and(|e| e == "md")
                        && anchors(&std::fs::read_to_string(&resolved).unwrap()).contains(anchor);
                    if !ok {
                        broken.push(format!("{where_}: no such heading"));
                    }
                }
            }
        }
    }
    assert!(broken.is_empty(), "broken links:\n{}", broken.join("\n"));
}

/// The body of each fenced code block in `text` whose info string is `lang`.
fn code_blocks<'a>(text: &'a str, lang: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut block: Option<Vec<&'a str>> = None;
    for line in text.lines() {
        match block.as_mut() {
            None if line == format!("```{lang}") => block = Some(Vec::new()),
            Some(lines) if line == "```" => {
                out.push(lines.join("\n"));
                block = None;
            }
            Some(lines) => lines.push(line),
            None => {}
        }
    }
    out
}

/// The SchemaStore catalog entry in `docs/editors.md` is valid JSON with the keys the catalog
/// takes, matches machine files by path, and its `url` is the machine schema's `$id`; the VS
/// Code setting maps the same schema.
#[test]
fn the_schemastore_entry_names_the_machine_schema() {
    let root = repo();
    let text = std::fs::read_to_string(root.join("docs/editors.md")).unwrap();
    let blocks: Vec<serde_json::Value> = code_blocks(&text, "json")
        .iter()
        .map(|b| serde_json::from_str(b).unwrap_or_else(|e| panic!("{e}:\n{b}")))
        .collect();
    assert_eq!(
        blocks.len(),
        2,
        "the SchemaStore entry and the VS Code setting"
    );
    let schema: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("schema/v1/machine.schema.json")).unwrap(),
    )
    .unwrap();
    let id = schema["$id"].as_str().unwrap();
    assert_eq!(
        id,
        "https://raw.githubusercontent.com/jtmckay/decree/main/schema/v1/machine.schema.json"
    );

    let entry = blocks[0].as_object().unwrap();
    let mut keys: Vec<&str> = entry.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["description", "fileMatch", "name", "url"]);
    assert_eq!(entry["name"], "decree machine");
    assert!(entry["description"].as_str().is_some_and(|d| !d.is_empty()));
    assert_eq!(
        entry["fileMatch"],
        serde_json::json!(["**/.decree/machines/*/machine.yml"])
    );
    assert_eq!(entry["url"], id);

    assert_eq!(
        blocks[1]["yaml.schemas"][id],
        serde_json::json!([".decree/machines/*/machine.yml"])
    );
}

#[test]
fn machine_examples_are_the_project_example_machines() {
    let root = repo();
    let text = std::fs::read_to_string(root.join("docs/reference/machines.md")).unwrap();
    let mut examples = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in text.lines() {
        match &mut block {
            None if line == "```yaml" => block = Some(Vec::new()),
            Some(lines) if line == "```" => {
                let name = lines
                    .iter()
                    .find(|l| !l.trim().is_empty() && !l.starts_with('#'))
                    .and_then(|l| l.strip_prefix("name: "))
                    .map(str::trim);
                if let Some(name) = name {
                    examples.push((name.to_string(), format!("{}\n", lines.join("\n"))));
                }
                block = None;
            }
            Some(lines) => lines.push(line),
            None => {}
        }
    }
    let names: Vec<&str> = examples.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["hello", "develop", "deploy", "release"]);
    // `release` is the reference's own; `docs_api_test.rs` checks it with `decree check`.
    // The example's machines are plugins, `examples/project/.decree/plugins/<name>.md`; the
    // docs show them with comments, so they are compared as YAML.
    for (name, example) in examples.iter().filter(|(n, _)| n != "release") {
        let file = format!("examples/project/.decree/plugins/{name}.md");
        let machine: serde_norway::Value =
            serde_norway::from_str(&common::plugin_machine(&file)).unwrap();
        let shown: serde_norway::Value = serde_norway::from_str(example).unwrap();
        assert_eq!(
            shown, machine,
            "docs/reference/machines.md example `{name}` differs from the machine {file} installs"
        );
    }
}

/// The repository's files as git sees them: tracked, plus untracked ones not ignored, so
/// `target/`, `.decree/inbox/`, `.decree/runs/` and other ignored local state are left out.
/// Without git (a source tarball), every file except `.git/` and `target/`.
fn repository_files() -> Vec<PathBuf> {
    let root = repo();
    let listed = std::process::Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(&root)
        .output()
        .ok()
        .filter(|o| o.status.success());
    match listed {
        Some(out) => String::from_utf8(out.stdout)
            .unwrap()
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(|p| root.join(p))
            .filter(|p| p.is_file())
            .collect(),
        None => {
            let mut files = Vec::new();
            files_under(&root, &[".git", "target"], &mut files);
            files
        }
    }
}

#[test]
fn nothing_mentions_the_removed_spec() {
    let root = repo();
    // Migrations are immutable, so theirs stay.
    let history = root.join(".decree/machines/develop/order");
    let needle = concat!("0.5", "-spec").as_bytes();
    let hits: Vec<String> = repository_files()
        .iter()
        .filter(|f| !f.starts_with(&history))
        .filter(|f| {
            std::fs::read(f).is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
        })
        .map(|f| f.strip_prefix(&root).unwrap().display().to_string())
        .collect();
    assert!(
        hits.is_empty(),
        "files that mention the removed spec: {hits:?}"
    );
}

/// Messages describe the outcome, not the steps: no file outside the recorded history (the
/// repository's order files and runs, and the test fixtures) has a `## Requirements` heading.
#[test]
fn no_message_has_a_requirements_heading() {
    let root = repo();
    let kept = [
        root.join(".decree/machines/develop/order"),
        root.join(".decree/runs"),
        root.join("tests/fixtures"),
    ];
    let hits: Vec<String> = repository_files()
        .iter()
        .filter(|f| !kept.iter().any(|k| f.starts_with(k)))
        .filter(|f| {
            std::fs::read_to_string(f)
                .is_ok_and(|text| text.lines().any(|l| l.starts_with("## Requirements")))
        })
        .map(|f| f.strip_prefix(&root).unwrap().display().to_string())
        .collect();
    assert!(hits.is_empty(), "files with `## Requirements`: {hits:?}");
}

/// The reference docs carry the rule beside "one concern per migration", the body's shape and
/// migration 110's step rewritten as an outcome.
#[test]
fn the_messages_reference_says_describe_the_outcome_not_the_steps() {
    let text = std::fs::read_to_string(repo().join("docs/reference/messages.md")).unwrap();
    let section = text
        .split("## Writing a message")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    for want in [
        "**One concern per message**",
        "**Describe the outcome, not the steps.**",
        "if a different correct implementation would fail it, it is a step",
        "`## Overview` (why), `## Outcome` (what is true afterwards), `## Constraints`",
        "**Step:** The warning has its own rule id, following the existing warnings.",
        "**Outcome:** `decree check` shows this warning and still exits 0, in text, JSON and SARIF.",
    ] {
        assert!(section.contains(want), "{want:?} not in:\n{section}");
    }
}

#[test]
fn slugs_follow_github() {
    assert_eq!(
        slug("Invoke: the state's function"),
        "invoke-the-states-function"
    );
    assert_eq!(slug("events.jsonl"), "eventsjsonl");
    assert_eq!(
        slug("D27: Q1: the processed.md ledger"),
        "d27-q1-the-processedmd-ledger"
    );
    assert_eq!(
        link_targets("see [a](x.md#y) and `[b](no.md)` and [c](<z w.md>)"),
        ["x.md#y", "z w.md"]
    );
}

/// `CHANGELOG.md` follows Keep a Changelog, has a 0.5.0 entry, and links the versioning
/// rule (docs/reference/README.md, Versioning), whose anchor exists.
#[test]
fn the_changelog_has_the_0_5_0_entry_and_links_the_versioning_rule() {
    let changelog = std::fs::read_to_string(repo().join("CHANGELOG.md")).unwrap();
    assert!(changelog.starts_with("# Changelog\n"));
    assert!(changelog.contains("https://keepachangelog.com/en/1.1.0/"));
    assert!(changelog.lines().any(|l| l.starts_with("## [0.5.0]")));
    assert!(changelog.contains("(docs/reference/README.md#versioning)"));
    let reference = std::fs::read_to_string(repo().join("docs/reference/README.md")).unwrap();
    assert!(anchors(&reference).contains("versioning"));
    assert!(reference.contains("(../../CHANGELOG.md)"));
}

/// The value of `KEY="${KEY:-value}"` in a shell script.
fn shell_default(script: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=\"${{{key}:-");
    script
        .lines()
        .find_map(|l| l.trim().strip_prefix(&prefix)?.strip_suffix("}\""))
        .map(str::to_string)
}

/// `SECURITY.md` has the usual sections, and says what the official plugins' `ai.sh` does:
/// Claude runs with `--permission-mode auto` unless `CLAUDE_PERMISSION_MODE` says otherwise.
#[test]
fn the_security_policy_matches_the_claude_script() {
    let root = repo();
    let policy = std::fs::read_to_string(root.join("SECURITY.md")).unwrap();
    let headings = anchors(&policy);
    for heading in [
        "supported-versions",
        "reporting-a-vulnerability",
        "the-security-model",
        "recommendations",
    ] {
        assert!(headings.contains(heading), "SECURITY.md has no {heading}");
    }
    assert!(policy.contains("Report a vulnerability"));
    assert!(policy.contains("`--permission-mode auto`"));
    assert!(policy.contains("`CLAUDE_PERMISSION_MODE`"));
    for dir in ["`.decree/inbox/`", "`cron/`", "`order/`"] {
        assert!(policy.contains(dir), "{dir}");
    }

    let script = common::plugin_script("plugins/decree_ai.md", "ai.sh");
    assert_eq!(
        shell_default(&script, "CLAUDE_PERMISSION_MODE").as_deref(),
        Some("auto"),
        "ai.sh's default permission mode changed; update SECURITY.md"
    );
    assert!(script.contains("--permission-mode \"${CLAUDE_PERMISSION_MODE}\""));
}

/// The README links `SECURITY.md` and the changelog, and says there is no upgrade path
/// from 0.4.
#[test]
fn the_readme_links_the_security_policy_and_the_0_4_note() {
    let readme = std::fs::read_to_string(repo().join("README.md")).unwrap();
    assert!(readme.contains("(SECURITY.md)"));
    assert!(readme.contains("no upgrade path"));
    assert!(readme.contains("(CHANGELOG.md#050---"));
}

/// The removed statement of work is gone, and nothing points at it.
#[test]
fn nothing_mentions_the_removed_statement_of_work() {
    let root = repo();
    // Migrations are immutable, so theirs stay.
    let history = root.join(".decree/machines/develop/order");
    let needle = concat!("S", "OW.md").as_bytes();
    assert!(!root.join(concat!("S", "OW.md")).exists());
    let hits: Vec<String> = repository_files()
        .iter()
        .filter(|f| !f.starts_with(&history))
        .filter(|f| {
            std::fs::read(f).is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
        })
        .map(|f| f.strip_prefix(&root).unwrap().display().to_string())
        .collect();
    assert!(hits.is_empty(), "files that mention it: {hits:?}");
}

/// The hold file `.decree/attention/` replaced is gone (docs/decisions.md, D67): no file git
/// tracks or would track names it as a word, as `rg '\bHOLD\b'` would find it, but the
/// order files and runs that record its history, the changelog and the decision log.
#[test]
fn hold_is_named_only_in_history() {
    let out = std::process::Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .current_dir(repo())
        .output()
        .unwrap();
    assert!(out.status.success());
    let word = regex::Regex::new(r"\bHOLD\b").unwrap();
    let history = |f: &str| {
        f.starts_with(".decree/machines/develop/order/")
            || f.starts_with(".decree/runs/")
            || f == "CHANGELOG.md"
            || f == "docs/decisions.md"
    };
    let mut named = Vec::new();
    for file in String::from_utf8(out.stdout).unwrap().split('\0') {
        if file.is_empty() || history(file) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(repo().join(file)) else {
            continue;
        };
        for (n, line) in text.lines().enumerate() {
            if word.is_match(line) {
                named.push(format!("{file}:{}", n + 1));
            }
        }
    }
    assert_eq!(named, Vec::<String>::new());
}

/// AC (A08): no file is under a `.decree/lib/` outside `tests/fixtures/`, and the docs never
/// mention `DECREE_LIB` or `.decree/lib`, nor `lib` at all (`lib.rs` aside) but for the one
/// line in the scripts reference and the step that converts a 0.5 project's `lib/` (A16);
/// `CHANGELOG.md` and `docs/decisions.md` keep the history.
#[test]
fn lib_is_gone_from_the_repository_and_the_docs() {
    let root = repo();
    let under_lib: Vec<String> = repository_files()
        .iter()
        .map(|p| {
            p.strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|p| !p.starts_with("tests/fixtures/"))
        .filter(|p| p.starts_with(".decree/lib/") || p.contains("/.decree/lib/"))
        .collect();
    assert!(under_lib.is_empty(), "{under_lib:?}");

    let word = regex::Regex::new(r"(^|[^\w./])lib(/|[^\w.]|$)").unwrap();
    let mut docs = markdown_files();
    docs.push(root.join("src/templates/help.txt"));
    docs.push(root.join("src/templates/synopsis.md"));
    let mut found = Vec::new();
    for file in docs {
        let rel = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if rel == "docs/decisions.md" {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        for line in text.lines() {
            if line.contains("DECREE_LIB") || line.contains(".decree/lib") || word.is_match(line) {
                found.push(format!("{rel}: {line}"));
            }
        }
    }
    assert_eq!(
        found,
        [
            "docs/reference/plugins.md: 1. Move each `machines/<name>.yml` to \
             `machines/<name>/machine.yml`, `scripts/<name>/` to `machines/<name>/scripts/` (a flat \
             `scripts/<file>` into each machine that runs it), `store/<name>/` to \
             `machines/<name>/state/` (and `store:` to `state_files:`), each cron file to \
             `machines/<machine>/cron/`, and each file in `lib/` beside the scripts that use it, \
             changing each path to it to its new path from the project root; delete `graph/` \
             (`decree graph` writes each machine's `graph.md`).",
            "docs/reference/scripts.md: A project may keep code its machines share in any folder \
             it likes (`lib/`, `tools/`); decree does not look at it. To share it as decree files, \
             make it a library machine ([Resolution](#resolution)).",
        ],
        "{}",
        found.join("\n")
    );
}

/// AC (B06): the filesystem notice's link resolves, and "Where decree runs" gives the
/// local-disk layout, the backup advice and containers sharing a volume.
#[test]
fn where_decree_runs_answers_the_filesystem_notice() {
    let source = std::fs::read_to_string(repo().join("src/filesystem.rs")).unwrap();
    let link = "docs/reference/cli.md#where-decree-runs";
    assert!(source.contains(link), "the notice links {link}");
    let cli = std::fs::read_to_string(repo().join("docs/reference/cli.md")).unwrap();
    assert!(anchors(&cli).contains("where-decree-runs"));
    let start = cli.find("\n## Where decree runs\n").unwrap();
    let section = &cli[start + 1..];
    let section = &section[..section[1..].find("\n## ").map_or(section.len(), |i| i + 1)];
    for needle in [
        "Keep `.decree/` on a local disk",
        "rsync",
        "restic",
        "snapshot",
        "Never run a second daemon against the copy",
        "bind mount or a volume",
        "the socket works across them",
        "Several hosts each need their own project folder",
        "locks across hosts are not guaranteed there",
    ] {
        assert!(
            section.contains(needle),
            "Where decree runs lacks {needle:?}"
        );
    }
}
