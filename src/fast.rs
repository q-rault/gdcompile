//! `--fast`: what the Godot check reports, found without Godot.
//!
//! - GDScript errors, by gdanalyzer, a port of Godot's GDScript analyzer: a
//!   script's first syntax error, or every error of its analysis.
//! - Shader syntax errors, by gdsyntax's port of Godot's shader parser, and
//!   `#include`s of files that don't exist.
//! - Missing files: a scene's or resource's `ext_resource`, a `load()` of a
//!   literal path, an autoload or the main scene.
//! - A scene's signal connected to a method its target node doesn't have.
//!
//! - GDScript warnings, by gdanalyzer, with the project's warning settings:
//!   a warning set to "error" is an error, as in Godot.
//!
//! It reports less than Godot, never an error Godot doesn't: what it misses
//! (shader types, some warnings...) is left to a full check.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gdanalyzer::project::Project;
use gdanalyzer::warning::Level;
use regex::Regex;

use crate::{Diagnostic, Severity};

/// The Godot version whose analyzer and engine API gdanalyzer follows.
pub(crate) const GODOT_VERSION: &str = "4.8";

/// The warnings the full check reports only with --strict (as
/// `unsafe-access`), which `--fast` doesn't take.
const UNSAFE_ACCESS: [&str; 2] = ["UNSAFE_PROPERTY_ACCESS", "UNSAFE_METHOD_ACCESS"];

/// Folders at the project root skipped unless named as a target, as in
/// `checker.gd`.
const SKIPPED_ROOT_DIRS: [&str; 1] = ["addons"];

/// Scenes and resources whose dependencies are checked, as in `checker.gd`.
const RESOURCE_EXTENSIONS: [&str; 2] = ["tscn", "tres"];

/// The files of the targets, by kind.
#[derive(Default)]
struct Files {
    scripts: Vec<PathBuf>,
    shaders: Vec<PathBuf>,
    resources: Vec<PathBuf>,
}

/// Returns how many scripts were checked, and the problems found.
pub(crate) fn check(root: &Path, targets: &[String]) -> (usize, Vec<Diagnostic>) {
    let checked = check_judging(root, targets);
    (checked.files_checked, checked.diagnostics)
}

/// What [`check_judging`] found.
pub(crate) struct Checked {
    pub files_checked: usize,
    pub diagnostics: Vec<Diagnostic>,
    /// The `res://` paths of what gdanalyzer and gdsyntax can't fully judge:
    /// scripts with an expression of a type gdanalyzer doesn't know (it
    /// checks nothing that involves one), and shaders (only their syntax is
    /// checked). `--hybrid` asks Godot about these.
    pub uncertain: Vec<String>,
}

/// [`check`], also telling what it can't fully judge.
pub(crate) fn check_judging(root: &Path, targets: &[String]) -> Checked {
    let mut uncertain = Vec::new();
    let mut files = Files::default();
    for target in targets {
        let relative = target.strip_prefix("res://").unwrap_or(target);
        collect(&root.join(relative), relative.is_empty(), &mut files);
    }
    for list in [&mut files.scripts, &mut files.shaders, &mut files.resources] {
        list.sort();
        list.dedup();
    }
    let res = |path: &Path| {
        let relative = path.strip_prefix(root).unwrap_or(path);
        format!("res://{}", relative.to_string_lossy().replace('\\', "/"))
    };
    let mut found = Found::default();
    let resolver = Resolver::new(root);

    // Before the scripts, as in checker.gd.
    for path in &files.shaders {
        check_shader(path, &res(path), &resolver, &mut found);
        uncertain.push(res(path));
    }

    let project = Project::open(root);
    let settings = project.warning_settings().clone();
    // The full check runs Godot 4.8's linter in a pass of its own, which
    // keeps the first of its warnings on a line beside the other passes'.
    let has_linter = project.godot_version().rules().linter_pass;
    let mut warning_errors = Vec::new();
    for path in &files.scripts {
        let res = res(path);
        let Some(source) = project.source(&res) else {
            continue;
        };
        let (script, parsed) = project.analyze_source(&source, &res);
        // A script that doesn't parse gets the same first error from Godot.
        if parsed && has_unknown_types(&script) {
            uncertain.push(res.clone());
        }
        // Godot's loader prints a script's first syntax error only.
        let errors = if parsed {
            &script.errors[..]
        } else {
            &script.errors[..script.errors.len().min(1)]
        };
        for error in errors {
            found.add(
                &res,
                error.start_line.max(0) as u32,
                "gdscript",
                &error.message,
                Some("gdscript-error"),
            );
        }
        // Godot reports no warning for a script that doesn't parse.
        if parsed && !settings.ignores_script(&res) {
            for warning in &script.warnings {
                let message = gdanalyzer::warning::message(warning.code, &warning.symbols);
                let code = warning.code.to_ascii_lowercase().replace('_', "-");
                let line = warning.start_line.max(0) as u32;
                match settings.level(warning.code) {
                    Level::Ignore => {}
                    // After the analysis errors, as Godot pushes them.
                    Level::Error => warning_errors.push((res.clone(), line, message, code)),
                    // As the full check without --strict: unsafe accesses
                    // are only reported on project classes, with --strict.
                    Level::Warn if UNSAFE_ACCESS.contains(&warning.code) => {}
                    Level::Warn => {
                        let setting = format!("debug/gdscript/warnings/{}", code.replace('-', "_"));
                        let linter =
                            has_linter && crate::LINTER_SETTINGS.contains(&setting.as_str());
                        found.warn(&res, line, &message, &code, linter);
                    }
                }
            }
        }
        for (file, line, message, code) in warning_errors.drain(..) {
            found.add(&file, line, "gdscript", &message, Some(&code));
        }
        check_string_references(&res, &source, &resolver, &mut found);
    }

    for path in &files.resources {
        check_resource(path, &res(path), &resolver, &mut found);
        check_connections(path, &res(path), &project, &mut found);
    }
    // As checker.gd, when the whole project is checked.
    if targets == ["res://"] {
        check_project_settings(root, &resolver, &mut found);
    }

    // Scripts only, as checker.gd counts.
    Checked {
        files_checked: files.scripts.len(),
        diagnostics: found.diagnostics,
        uncertain,
    }
}

/// Whether an expression of the script has a type gdanalyzer doesn't know,
/// so it may have skipped a check Godot makes. A method call's callee
/// (`$Music.play`) doesn't count: neither Godot nor gdanalyzer types it,
/// the call is.
fn has_unknown_types(script: &gdanalyzer::script::ParsedScript) -> bool {
    let nodes = &script.tree.nodes;
    let callees: HashSet<u32> = nodes
        .iter()
        .filter_map(|n| match &n.kind {
            gdanalyzer::ast::Kind::Call {
                callee: Some(callee),
                ..
            } => Some(callee.0),
            _ => None,
        })
        .collect();
    nodes.iter().enumerate().any(|(index, n)| {
        n.is_expression() && n.datatype.unknown && !callees.contains(&(index as u32))
    })
}

/// The problems found, kept as checker.gd keeps them: Godot often explains
/// one mistake twice on the same line, so only the first problem of a line
/// and rule is kept; missing files are kept one per message.
#[derive(Default)]
struct Found {
    diagnostics: Vec<Diagnostic>,
    seen: HashSet<String>,
}

impl Found {
    fn add(&mut self, file: &str, line: u32, rule: &str, message: &str, code: Option<&str>) {
        let key = if rule == "missing-resource" {
            format!("{file}:{line}:{message}")
        } else {
            format!("{file}:{line}:{rule}")
        };
        if !self.seen.insert(key) {
            return;
        }
        self.diagnostics.push(Diagnostic {
            file: file.to_string(),
            line,
            severity: Severity::Error,
            rule: rule.into(),
            message: message.to_string(),
            code: code.map(Into::into),
        });
    }

    /// A warning of a rule of gdcompile's own, once per file, line and rule.
    fn warn_rule(&mut self, file: &str, line: u32, rule: &str, message: &str) {
        if !self.seen.insert(format!("{file}:{line}:{rule}")) {
            return;
        }
        self.diagnostics.push(Diagnostic {
            file: file.to_string(),
            line,
            severity: Severity::Warning,
            rule: rule.into(),
            message: message.to_string(),
            code: None,
        });
    }

    /// A warning, kept as checker.gd keeps them: the first one of a line,
    /// in each pass of the full check (`linter`: Godot 4.8's linter pass).
    fn warn(&mut self, file: &str, line: u32, message: &str, code: &str, linter: bool) {
        let pass = if linter { ":linter" } else { "" };
        if !self
            .seen
            .insert(format!("{file}:{line}:gdscript-warning{pass}"))
        {
            return;
        }
        self.diagnostics.push(Diagnostic {
            file: file.to_string(),
            line,
            severity: Severity::Warning,
            rule: "gdscript-warning".into(),
            message: message.to_string(),
            code: Some(code.into()),
        });
    }
}

/// Tells whether a `res://` path or `uid://` id names a file of the project,
/// as `ResourceLoader.exists` does.
struct Resolver {
    root: PathBuf,
    uids: HashMap<String, String>,
}

impl Resolver {
    fn new(root: &Path) -> Resolver {
        let mut uids = HashMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                if path.is_dir() {
                    if !name.starts_with('.') {
                        stack.push(path);
                    }
                    continue;
                }
                let Some(extension) = path.extension().and_then(|e| e.to_str()) else {
                    continue;
                };
                if !matches!(extension, "uid" | "import" | "tscn" | "tres") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(relative) = path.strip_prefix(root) else {
                    continue;
                };
                let res = format!("res://{}", relative.to_string_lossy().replace('\\', "/"));
                let uid = match extension {
                    // `a.gd.uid` holds the uid of `a.gd`.
                    "uid" => Some(text.trim().to_string()),
                    // `icon.png.import`'s `[remap]` holds the uid of `icon.png`.
                    "import" => gdsyntax::resource::parse_config(text.as_str())
                        .file()
                        .section("remap")
                        .and_then(|s| s.property("uid"))
                        .and_then(|v| v.as_str()),
                    _ => gdsyntax::resource::parse(text.as_str())
                        .file()
                        .sections()
                        .next()
                        .and_then(|s| s.field_str("uid")),
                };
                if let Some(uid) = uid.filter(|u| u.starts_with("uid://")) {
                    let target = match extension {
                        "uid" => res.trim_end_matches(".uid").to_string(),
                        "import" => res.trim_end_matches(".import").to_string(),
                        _ => res,
                    };
                    uids.insert(uid, target);
                }
            }
        }
        Resolver {
            root: root.to_path_buf(),
            uids,
        }
    }

    fn exists(&self, path: &str) -> bool {
        if path.starts_with("uid://") {
            return self.uids.get(path).is_some_and(|res| self.exists(res));
        }
        let Some(relative) = path.strip_prefix("res://") else {
            // Not a project path: not ours to judge.
            return true;
        };
        let file = self.root.join(relative);
        file.exists() || {
            // Imported resources and remapped files.
            let mut import = file.clone().into_os_string();
            import.push(".import");
            let mut remap = file.into_os_string();
            remap.push(".remap");
            Path::new(&import).exists() || Path::new(&remap).exists()
        }
    }
}

/// What `--watch` compares to see a change: the path, size and time of
/// every file `--fast` reads.
pub(crate) fn project_state(root: &Path) -> Vec<(PathBuf, u64, Option<std::time::SystemTime>)> {
    let mut state = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if !entry.file_name().to_string_lossy().starts_with('.') {
                    stack.push(path);
                }
                continue;
            }
            let watched = matches!(
                path.extension().and_then(|e| e.to_str()),
                Some(
                    "gd" | "gdshader"
                        | "gdshaderinc"
                        | "tscn"
                        | "tres"
                        | "uid"
                        | "import"
                        | "godot"
                )
            );
            if watched && let Ok(metadata) = entry.metadata() {
                state.push((path, metadata.len(), metadata.modified().ok()));
            }
        }
    }
    state.sort();
    state
}

/// `ShaderLanguage::get_shader_type`: Godot compiles a shader only when its
/// first statement names a type it knows; otherwise it reports nothing.
fn shader_type(code: &str) -> &str {
    let mut rest = code;
    loop {
        let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        if let Some(comment) = trimmed.strip_prefix("//") {
            match comment.find('\n') {
                Some(end) => rest = &comment[end + 1..],
                None => return "",
            }
        } else if let Some(comment) = trimmed.strip_prefix("/*") {
            match comment.find("*/") {
                Some(end) => rest = &comment[end + 2..],
                None => return "",
            }
        } else {
            rest = trimmed;
            break;
        }
    }
    let statement = rest.split(';').next().unwrap_or("");
    let mut words = statement
        .split(|c: char| (c as u32) <= 32)
        .filter(|w| !w.is_empty());
    match (words.next(), words.next()) {
        // A type ends at a space or at the `;`.
        (Some("shader_type"), Some(kind)) => kind,
        _ => "",
    }
}

const SHADER_TYPES: [&str; 6] = [
    "spatial",
    "canvas_item",
    "particles",
    "sky",
    "fog",
    "texture_blit",
];

fn check_shader(path: &Path, res: &str, resolver: &Resolver, found: &mut Found) {
    let Ok(source) = std::fs::read_to_string(path) else {
        return;
    };
    // checker.gd looks for a missing include first: Godot reports it as an
    // unknown character at the `#`.
    static INCLUDE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^\s*#include\s+"([^"]+)""#).unwrap());
    let mut missing = false;
    for (index, line) in source.split('\n').enumerate() {
        if let Some(include) = INCLUDE.captures(line).map(|c| c[1].to_string()) {
            let resolved = if include.starts_with("res://") {
                include.clone()
            } else {
                let base = res.rsplit_once('/').map_or("res:/", |(base, _)| base);
                normalize(&format!("{base}/{include}"))
            };
            if !resolver.exists(&resolved) {
                found.add(
                    res,
                    index as u32 + 1,
                    "missing-resource",
                    &format!("\"{include}\" does not exist"),
                    None,
                );
                missing = true;
            }
        }
    }
    if missing || !SHADER_TYPES.contains(&shader_type(&source)) {
        return;
    }
    let tree = gdsyntax::shader::parse(source.as_str());
    if let Some(error) = tree.errors().into_iter().next() {
        // Godot runs the preprocessor first; at run time it prints nothing
        // for the preprocessor's errors.
        if error.message == "Block comment mismatch" {
            return;
        }
        found.add(
            res,
            error.start.line as u32,
            "shader",
            &error.message,
            Some("shader-error"),
        );
    }
}

/// `res://a/../b` → `res://b`, as Godot's `simplify_path`.
fn normalize(path: &str) -> String {
    let rest = path.strip_prefix("res://").unwrap_or(path);
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("res://{}", parts.join("/"))
}

/// A `load()` of a literal path only fails when the line runs, so Godot's
/// compiler says nothing about it: checked as checker.gd does.
fn check_string_references(res: &str, source: &str, resolver: &Resolver, found: &mut Found) {
    static LOAD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\b(?:load|change_scene_to_file|ResourceLoader\.load)\(\s*"(res://[^"]+)""#)
            .unwrap()
    });
    for (index, line) in source.split('\n').enumerate() {
        let comment = line.find('#');
        for captures in LOAD.captures_iter(line) {
            let whole = captures.get(0).unwrap();
            if comment.is_some_and(|c| c < whole.start()) {
                continue;
            }
            let target = &captures[1];
            if !resolver.exists(target) {
                found.add(
                    res,
                    index as u32 + 1,
                    "missing-resource",
                    &format!("\"{target}\" does not exist"),
                    None,
                );
            }
        }
    }
}

/// A scene's or resource's `ext_resource`s: a uid that still resolves wins
/// over the path saved next to it, which goes stale when a file moves.
fn check_resource(path: &Path, res: &str, resolver: &Resolver, found: &mut Found) {
    let Ok(source) = std::fs::read_to_string(path) else {
        return;
    };
    let tree = gdsyntax::resource::parse(source.as_str());
    for section in tree.file().sections() {
        if section.name().as_deref() != Some("ext_resource") {
            continue;
        }
        if section
            .field_str("uid")
            .is_some_and(|uid| uid.starts_with("uid://") && resolver.exists(&uid))
        {
            continue;
        }
        let Some(target) = section.field_str("path").filter(|p| !p.is_empty()) else {
            continue;
        };
        if !resolver.exists(&target) {
            found.add(
                res,
                0,
                "missing-resource",
                &format!("references \"{target}\", which does not exist"),
                None,
            );
        }
    }
}

/// The `[connection]`s of a scene whose method the target node doesn't have,
/// as checker.gd finds them. Only nodes the scene itself declares count,
/// with their own script or type: a node of an instanced or inherited scene
/// is left out, and so is a script whose methods can't all be known.
fn check_connections(path: &Path, res: &str, project: &Project, found: &mut Found) {
    let Ok(source) = std::fs::read_to_string(path) else {
        return;
    };
    let tree = gdsyntax::resource::parse(source.as_str());
    let mut scripts: HashMap<String, String> = HashMap::new();
    // Node path, from the scene's root (`.`) → its script's path or its
    // native type; None when unknown.
    let mut nodes: HashMap<String, Option<NodeKind>> = HashMap::new();
    let mut connections = Vec::new();
    for section in tree.file().sections() {
        match section.name().as_deref() {
            Some("ext_resource") => {
                if section.field_str("type").as_deref() == Some("Script")
                    && let (Some(id), Some(target)) =
                        (section.field_str("id"), section.field_str("path"))
                {
                    scripts.insert(id, target);
                }
            }
            Some("node") => {
                let Some(name) = section.field_str("name") else {
                    continue;
                };
                let node_path = match section.field_str("parent").as_deref() {
                    None => ".".to_string(),
                    Some(".") => name,
                    Some(parent) => format!("{parent}/{name}"),
                };
                let script = section
                    .property("script")
                    .and_then(|value| value.ext_resource_id())
                    .map(|id| scripts.get(&id).cloned());
                let kind = match script {
                    Some(Some(script)) => Some(NodeKind::Script(script)),
                    // A script that isn't a file of the project (a built-in one).
                    Some(None) => None,
                    None if section.field("instance").is_some() => None,
                    None => section.field_str("type").map(NodeKind::Native),
                };
                nodes.insert(node_path, kind);
            }
            Some("connection") => {
                let line = source[..section_offset(&source, &section)]
                    .matches('\n')
                    .count() as u32
                    + 1;
                if let (Some(signal), Some(to), Some(method)) = (
                    section.field_str("signal"),
                    section.field_str("to"),
                    section.field_str("method"),
                ) {
                    connections.push((line, signal, to, method));
                }
            }
            _ => {}
        }
    }
    let engine = gdanalyzer::engine::engine_for(project.godot_version());
    for (line, signal, to, method) in connections {
        let Some(Some(kind)) = nodes.get(&to) else {
            continue;
        };
        let has = match kind {
            NodeKind::Native(class) => native_has_method(engine, class, &method),
            NodeKind::Script(script) => script_has_method(project, engine, script, &method, 0),
        };
        if has == Some(false) {
            let node = if to == "." {
                "the scene's root".to_string()
            } else {
                format!("\"{to}\"")
            };
            found.warn_rule(
                res,
                line,
                "missing-method",
                &format!("the signal \"{signal}\" is connected to the method \"{method}\" of {node}, which doesn't have it"),
            );
        }
    }
}

enum NodeKind {
    Script(String),
    Native(String),
}

/// Where `section` starts in `source`.
fn section_offset(source: &str, section: &gdsyntax::resource::Section) -> usize {
    use gdsyntax::resource::AstNode;
    usize::from(section.syntax().text_range().start()).min(source.len())
}

/// Whether the native class `class`, or a class it inherits, has `method`;
/// None when the class is unknown.
fn native_has_method(
    engine: &gdanalyzer::engine::Engine,
    class: &str,
    method: &str,
) -> Option<bool> {
    let mut current = engine.classes.get(class)?;
    loop {
        if current.methods.contains_key(method) {
            return Some(true);
        }
        if current.inherits.is_empty() {
            return Some(false);
        }
        current = engine.classes.get(&current.inherits)?;
    }
}

/// Whether the script at `path` (a `res://` path), its base scripts or its
/// native base has `method`; None when one of them can't be read.
fn script_has_method(
    project: &Project,
    engine: &gdanalyzer::engine::Engine,
    path: &str,
    method: &str,
    depth: usize,
) -> Option<bool> {
    static FUNC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^(?:static\s+)?func\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    });
    static EXTENDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)^(?:@tool\s+)?(?:class_name\s+\w+\s+)?extends\s+("[^"]+"|'[^']+'|[A-Za-z_][\w.]*)"#)
            .unwrap()
    });
    if depth > 16 {
        return None;
    }
    let source = project.source(path)?;
    if FUNC.captures_iter(&source).any(|c| &c[1] == method) {
        return Some(true);
    }
    let base = EXTENDS.captures(&source)?.get(1)?.as_str();
    if let Some(quoted) = base.strip_prefix(['"', '\'']) {
        let target = gdanalyzer::project::resolve_path(path, &quoted[..quoted.len() - 1]);
        return script_has_method(project, engine, &target, method, depth + 1);
    }
    if base.contains('.') {
        return None;
    }
    if let Some(class_path) = project.class_path(base) {
        let class_path = class_path.to_string();
        return script_has_method(project, engine, &class_path, method, depth + 1);
    }
    native_has_method(engine, base, method)
}

/// The autoloads and the main scene of `project.godot`.
fn check_project_settings(root: &Path, resolver: &Resolver, found: &mut Found) {
    let Ok(text) = std::fs::read_to_string(root.join("project.godot")) else {
        return;
    };
    let tree = gdsyntax::resource::parse_config(text.as_str());
    let file = tree.file();
    if let Some(autoloads) = file.section("autoload") {
        for property in autoloads.properties() {
            let Some(target) = property.value().and_then(|v| v.as_str()) else {
                continue;
            };
            let target = target.trim_start_matches('*');
            if !resolver.exists(target) {
                found.add(
                    "res://project.godot",
                    0,
                    "missing-resource",
                    &format!(
                        "autoload {} points to \"{target}\", which does not exist",
                        property.key()
                    ),
                    None,
                );
            }
        }
    }
    let main_scene = file
        .section("application")
        .and_then(|s| s.property("run/main_scene"))
        .and_then(|v| v.as_str());
    if let Some(main_scene) = main_scene.filter(|s| !s.is_empty())
        && !resolver.exists(&main_scene)
    {
        found.add(
            "res://project.godot",
            0,
            "missing-resource",
            &format!("main scene \"{main_scene}\" does not exist"),
            None,
        );
    }
}

/// The files of `path`, a file or a folder, skipping what `checker.gd`
/// skips: hidden folders, folders with a `.gdignore`, nested projects, and
/// `addons/` when walking the whole project.
fn collect(path: &Path, is_root: bool, files: &mut Files) {
    if path.is_file() {
        match path.extension().and_then(|e| e.to_str()) {
            Some("gd") => files.scripts.push(path.to_path_buf()),
            Some("gdshader") => files.shaders.push(path.to_path_buf()),
            Some(e) if RESOURCE_EXTENSIONS.contains(&e) => files.resources.push(path.to_path_buf()),
            _ => {}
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
        collect(&child, false, files);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_types_as_godot_reads_them() {
        assert_eq!(shader_type("shader_type spatial;"), "spatial");
        assert_eq!(
            shader_type("// c\n/* d */ shader_type  canvas_item ;"),
            "canvas_item"
        );
        assert_eq!(shader_type("uniform float x;"), "");
        assert_eq!(shader_type("/* open"), "");
    }

    #[test]
    fn watch_sees_scripts_change() {
        let dir = std::env::temp_dir().join(format!("gdcompile-watch-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".godot")).unwrap();
        std::fs::write(dir.join("a.gd"), "extends Node\n").unwrap();
        let before = project_state(&dir);
        // Godot's own folder and other files are not watched.
        std::fs::write(dir.join(".godot/cache.gd"), "x").unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        assert_eq!(project_state(&dir), before);
        std::fs::write(dir.join("a.gd"), "extends Node2D\n").unwrap();
        assert_ne!(project_state(&dir), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paths_are_simplified() {
        assert_eq!(
            normalize("res://a/b/../c.gdshaderinc"),
            "res://a/c.gdshaderinc"
        );
        assert_eq!(normalize("res://./x"), "res://x");
    }
}
