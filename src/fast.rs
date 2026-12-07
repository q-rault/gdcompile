//! `--fast`: the GDScript errors of a project, found by gdanalyzer, a port of
//! Godot's GDScript analyzer, instead of a headless Godot. It reports what
//! Godot's script loader reports: a script's first syntax error, or every
//! error of its analysis. gdanalyzer reports less than Godot, never an error
//! Godot doesn't, so what it misses is left to a full check.

use std::path::{Path, PathBuf};

use gdanalyzer::project::Project;

use crate::{Diagnostic, Severity};

/// The Godot version whose analyzer and engine API gdanalyzer follows.
pub(crate) const GODOT_VERSION: &str = "4.7.2";

/// Folders at the project root skipped unless named as a target, as in
/// `checker.gd`.
const SKIPPED_ROOT_DIRS: [&str; 1] = ["addons"];

/// Returns how many scripts were checked, and their errors.
pub(crate) fn check(root: &Path, targets: &[String]) -> (usize, Vec<Diagnostic>) {
    let project = Project::open(root);
    let mut scripts = Vec::new();
    for target in targets {
        let relative = target.strip_prefix("res://").unwrap_or(target);
        collect(&root.join(relative), relative.is_empty(), &mut scripts);
    }
    scripts.sort();
    scripts.dedup();
    let mut diagnostics = Vec::new();
    for path in &scripts {
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let res = format!("res://{}", relative.to_string_lossy().replace('\\', "/"));
        let Some(source) = project.source(&res) else {
            continue;
        };
        let (script, parsed) = project.analyze_source(&source, &res);
        // Godot's loader prints a script's first syntax error only.
        let errors = if parsed {
            &script.errors[..]
        } else {
            &script.errors[..script.errors.len().min(1)]
        };
        // As checker.gd does: Godot often explains one mistake twice on the
        // same line, so only the first error of a line is kept.
        let mut lines = std::collections::HashSet::new();
        for error in errors {
            if !lines.insert(error.start_line) {
                continue;
            }
            diagnostics.push(Diagnostic {
                file: res.clone(),
                line: error.start_line.max(0) as u32,
                severity: Severity::Error,
                rule: "gdscript".into(),
                message: error.message.clone(),
                code: Some("gdscript-error".into()),
            });
        }
    }
    (scripts.len(), diagnostics)
}

/// The scripts of `path`, a file or a folder, skipping what `checker.gd`
/// skips: hidden folders, folders with a `.gdignore`, nested projects, and
/// `addons/` when walking the whole project.
fn collect(path: &Path, is_root: bool, scripts: &mut Vec<PathBuf>) {
    if path.is_file() {
        if path.extension().is_some_and(|e| e == "gd") {
            scripts.push(path.to_path_buf());
        }
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let skipped = name.starts_with('.')
            || (is_root && SKIPPED_ROOT_DIRS.contains(&name.as_str()))
            || child.join(".gdignore").exists()
            || child.join("project.godot").exists();
        if child.is_dir() && skipped {
            continue;
        }
        collect(&child, false, scripts);
    }
}
