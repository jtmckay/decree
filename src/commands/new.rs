//! `decree new <name>` (docs/reference/cli.md, New): write a machine that runs as it is, one
//! state and one script, in `.decree/machines/<name>/`, for a person to edit. It writes no
//! plugin file: `decree export <name>` does, once there is something to keep.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::json;

use crate::cli::Format;
use crate::commands::plugin::redraw;
use crate::commands::print_json;
use crate::error::DecreeError;
use crate::layout::{self, DECREE_DIR};
use crate::plugin;

const MACHINE: &str = include_str!("../templates/new/machine.yml");
const SCRIPT: &str = include_str!("../templates/new/work.sh");

/// Run `decree new`. Refuses, writing nothing, a name no machine may have, an official
/// plugin's, or one that is taken.
pub fn run(project_root: &Path, name: &str, format: Format) -> Result<(), DecreeError> {
    let decree_dir = project_root.join(DECREE_DIR);
    let refuse = |why: String| Err(DecreeError::Other(format!("{why}; nothing was written")));
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !valid {
        return refuse(format!("`{name}` does not match ^[a-z][a-z0-9_]*$"));
    }
    if crate::official::get(name).is_some() {
        return refuse(format!(
            "`{name}` is an official plugin: `decree install {name}` adds it"
        ));
    }
    if let Some(why) = plugin::reserved_name(name) {
        return refuse(why);
    }
    let machine_rel = layout::machine_file_rel(name);
    let folder = decree_dir.join(&machine_rel);
    let Some(folder) = folder.parent() else {
        return refuse(format!("`{name}` has no folder"));
    };
    for taken in [
        folder.to_path_buf(),
        decree_dir.join(plugin::plugin_file(name)),
    ] {
        if taken.exists() {
            let taken = taken.strip_prefix(project_root).unwrap_or(&taken).display();
            return refuse(format!("{taken} is there already"));
        }
    }

    let script = folder.join("scripts/work.sh");
    fs::create_dir_all(folder.join("scripts"))?;
    fs::write(&script, SCRIPT.replace("{name}", name))?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    // The machine last: until it is there, a daemon sees no machine.
    crate::message::write_replace(
        &decree_dir.join(&machine_rel),
        MACHINE.replace("{name}", name).as_bytes(),
    )
    .map_err(|(path, e)| DecreeError::Other(format!("{}: {e}", path.display())))?;
    redraw(&decree_dir);

    let files = [
        format!("{DECREE_DIR}/{machine_rel}"),
        format!("{DECREE_DIR}/machines/{name}/scripts/work.sh"),
    ];
    if format == Format::Json {
        return print_json(&json!({ "machine": name, "files": files }));
    }
    for file in &files {
        println!("wrote {file}");
    }
    println!();
    println!("Run it:   decree run {name} \"hello\"");
    println!("Edit both files to make it yours, then run it again.");
    println!("Keep it:  decree export {name}   (writes .decree/plugins/{name}.md, to commit)");
    Ok(())
}
