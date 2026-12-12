//! Reports what Godot's GDScript compiler and resource files say is wrong with a
//! project, without opening the editor or running the project's code.
//!
//! The analysis happens in `checker.gd`, inside a headless Godot. This program
//! prepares that run and turns its results into stable output.

use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

mod fast;

const CHECKER_SOURCE: &str = include_str!("checker.gd");
const CLASS_CACHE: &str = ".godot/global_script_class_cache.cfg";
const SCHEMA_VERSION: u32 = 1;
const EXIT_PROBLEMS: u8 = 1;
const EXIT_TOOL_FAILURE: u8 = 2;
const MINIMUM_GODOT: (u32, u32) = (4, 5);
/// Godot 4.5 still works, with a warning: gdcompile is tested on 4.6, 4.7 and 4.8.
const SUPPORTED_GODOT: (u32, u32) = (4, 6);
/// Marks an override.cfg, or the part of one, that gdtypecheck 0.2.5 and earlier wrote.
const OVERRIDE_MARKER: &str = "; gdtypecheck temporary settings, safe to delete";
const UNSAFE_ACCESS_SETTINGS: [&str; 2] = [
    "debug/gdscript/warnings/unsafe_method_access",
    "debug/gdscript/warnings/unsafe_property_access",
];

/// The warnings of Godot 4.8's linter, which only runs on a script the
/// analyzer found no error in: the warnings pass, which turns warnings into
/// errors, would hide these behind any other warning of the script.
pub(crate) const LINTER_SETTINGS: [&str; 2] = [
    "debug/gdscript/warnings/confusable_identifier",
    "debug/gdscript/warnings/onready_with_cast",
];

#[derive(Debug, Parser)]
#[command(
    name = "gdcompile",
    version,
    about = "Report GDScript and shader compile errors and broken references in a Godot project",
    after_help = "Exit codes: 0 no problems, 1 problems found, 2 the check could not run."
)]
struct Cli {
    /// Godot project to check.
    #[arg(long, default_value = ".")]
    project_root: PathBuf,
    /// Godot 4.6, 4.7 or 4.8 executable (4.5 is deprecated). Defaults to $GODOT_EXE, then godot on the PATH.
    #[arg(long)]
    godot_exe: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = Format::Text)]
    format: Format,
    /// Also fail on method and property accesses the compiler cannot verify,
    /// such as a method that does not exist on a typed variable.
    #[arg(long)]
    strict: bool,
    /// Do not report warnings.
    #[arg(long, conflicts_with = "warnings_as_errors")]
    no_warnings: bool,
    /// Exit with 1 when there are warnings.
    #[arg(long)]
    warnings_as_errors: bool,
    /// Check without Godot, with gdanalyzer and gdsyntax: milliseconds
    /// instead of seconds. Reports a subset of what Godot does: GDScript
    /// errors and warnings, shader syntax errors and broken references.
    #[arg(long, conflicts_with = "strict")]
    fast: bool,
    /// Check with gdanalyzer first, then with Godot only the scripts it
    /// can't fully judge (an expression of a type it doesn't know) and the
    /// shaders. Godot doesn't start when there are none. Close to the full
    /// check, `--strict`'s warnings aside; keep the full check in CI.
    #[arg(long, conflicts_with_all = ["strict", "fast"])]
    hybrid: bool,
    /// With `--fast`: check again each time a script, shader, scene,
    /// resource or `project.godot` changes, until stopped (Ctrl+C).
    #[arg(long, requires = "fast")]
    watch: bool,
    /// Seconds to wait for each Godot run.
    #[arg(long, default_value_t = 300)]
    timeout: u64,
    /// Files or folders to check, relative to the project root.
    #[arg(value_name = "TARGET", default_value = ".")]
    targets: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, ValueEnum)]
enum Format {
    Text,
    Json,
    /// SARIF 2.1.0, for GitHub code scanning and similar tools.
    Sarif,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct Diagnostic {
    file: String,
    line: u32,
    severity: Severity,
    rule: String,
    message: String,
    /// What exactly Godot reported, within `rule`: the name of a GDScript
    /// warning in kebab-case (`unused-variable`); `gdscript-error` or
    /// `shader-error` for an error, as Godot names none; or `load-error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PassResult {
    files_checked: usize,
    diagnostics: Vec<Diagnostic>,
    warning_settings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct Report<'a> {
    schema_version: u32,
    tool_version: &'a str,
    /// With `--fast`, the Godot version whose analyzer gdanalyzer follows.
    godot_version: &'a str,
    /// What checked the scripts: `godot`, `gdanalyzer` with `--fast` (or
    /// `--hybrid` when Godot wasn't needed), `gdanalyzer+godot` with
    /// `--hybrid`.
    checked_by: &'a str,
    ok: bool,
    files_checked: usize,
    errors: usize,
    warnings: usize,
    duration_ms: u128,
    diagnostics: &'a [Diagnostic],
}

/// Runs the command line `args`, whose first item is the program name.
pub fn run<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = Cli::parse_from(args);
    if cli.watch {
        return match watch(&cli) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("gdcompile: error: {error:#}");
                ExitCode::from(EXIT_TOOL_FAILURE)
            }
        };
    }
    match check(&cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(EXIT_PROBLEMS),
        Err(error) => {
            if cli.format == Format::Json {
                let report = serde_json::json!({
                    "schema_version": SCHEMA_VERSION,
                    "tool_version": env!("CARGO_PKG_VERSION"),
                    "ok": false,
                    "tool_error": format!("{error:#}"),
                });
                println!("{report}");
            } else {
                eprintln!("gdcompile: error: {error:#}");
            }
            ExitCode::from(EXIT_TOOL_FAILURE)
        }
    }
}

/// `--fast --watch`: checks, then checks again after each change, until
/// the process is stopped. Changes are looked for twice a second, without
/// a file watcher, so it works the same everywhere, network drives
/// included.
fn watch(cli: &Cli) -> Result<()> {
    let root = project_root(&cli.project_root)?;
    let mut last = None;
    loop {
        let state = fast::project_state(&root);
        if last.as_ref() != Some(&state) {
            if last.is_some() && cli.format == Format::Text {
                println!();
            }
            check(cli)?;
            use std::io::Write as _;
            std::io::stdout().flush()?;
            last = Some(state);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Returns whether the project passed.
fn check(cli: &Cli) -> Result<bool> {
    let started = Instant::now();
    let root = project_root(&cli.project_root)?;
    if cli.fast {
        let targets = resolve_targets(&root, &cli.targets)?;
        let (files_checked, mut diagnostics) = fast::check(&root, &targets);
        keep_like_godot(cli, &mut diagnostics);
        return report(
            cli,
            started,
            fast::GODOT_VERSION,
            "gdanalyzer",
            files_checked,
            diagnostics,
        );
    }
    if cli.hybrid {
        let targets = resolve_targets(&root, &cli.targets)?;
        let checked = fast::check_judging(&root, &targets);
        let mut diagnostics = checked.diagnostics;
        keep_like_godot(cli, &mut diagnostics);
        if checked.uncertain.is_empty() {
            return report(
                cli,
                started,
                fast::GODOT_VERSION,
                "gdanalyzer",
                checked.files_checked,
                diagnostics,
            );
        }
        // Godot's word replaces gdanalyzer's on what it checks again.
        diagnostics.retain(|d| !checked.uncertain.contains(&d.file));
        let (godot_version, _, found) = godot_check(cli, &root, &checked.uncertain)?;
        diagnostics.extend(found);
        return report(
            cli,
            started,
            &godot_version,
            "gdanalyzer+godot",
            checked.files_checked,
            diagnostics,
        );
    }
    let targets = resolve_targets(&root, &cli.targets)?;
    let (godot_version, files_checked, diagnostics) = godot_check(cli, &root, &targets)?;
    report(
        cli,
        started,
        &godot_version,
        "godot",
        files_checked,
        diagnostics,
    )
}

/// What `--fast` keeps, as the full check: warnings only without
/// `--no-warnings`, and none on a line with an error.
fn keep_like_godot(cli: &Cli, diagnostics: &mut Vec<Diagnostic>) {
    if cli.no_warnings {
        diagnostics.retain(|d| d.severity != Severity::Warning);
    }
    let error_lines: std::collections::HashSet<(String, u32)> = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| (d.file.clone(), d.line))
        .collect();
    diagnostics.retain(|d| {
        d.severity == Severity::Error || !error_lines.contains(&(d.file.clone(), d.line))
    });
}

/// Checks `targets` with Godot: its version, the number of scripts checked
/// and what it found.
fn godot_check(
    cli: &Cli,
    root: &Path,
    targets: &[String],
) -> Result<(String, usize, Vec<Diagnostic>)> {
    let root = root.to_path_buf();
    let targets = targets.to_vec();
    let godot = resolve_godot(cli.godot_exe.as_deref())?;
    let godot_version = godot_version(&godot)?;
    let timeout = Duration::from_secs(cli.timeout);
    remove_leftover_override(&root)?;
    refresh_class_cache_if_stale(&godot, &root, timeout)?;

    let workspace = Workspace::create()?;
    let whole_project = targets == ["res://"];
    let first = workspace.run_pass(
        &godot,
        &root,
        &targets,
        whole_project,
        &[],
        "errors",
        timeout,
    )?;
    let mut diagnostics = first.diagnostics;

    if cli.strict || !cli.no_warnings {
        let (linter, mut settings): (Vec<String>, Vec<String>) =
            first.warning_settings.into_iter().partition(|setting| {
                godot_rules(&godot_version).linter_pass
                    && LINTER_SETTINGS.contains(&setting.as_str())
            });
        settings.extend(UNSAFE_ACCESS_SETTINGS.map(String::from));
        let second = workspace.run_pass(
            &godot, &root, &targets, false, &settings, "warnings", timeout,
        )?;
        let mut found = second.diagnostics;
        if !linter.is_empty() {
            // Alone, so that the analyzer's warnings, still warnings, let the
            // linter run, as in the editor.
            let third =
                workspace.run_pass(&godot, &root, &targets, false, &linter, "linter", timeout)?;
            found.extend(third.diagnostics);
        }
        let warnings = select_warnings(found, cli);
        // What the project already treats as an error shows up in both passes.
        let is_new = |warning: &Diagnostic| {
            !diagnostics
                .iter()
                .any(|error| error.file == warning.file && error.line == warning.line)
        };
        let warnings: Vec<Diagnostic> = warnings.into_iter().filter(is_new).collect();
        diagnostics.extend(warnings);
    }
    Ok((godot_version, first.files_checked, diagnostics))
}

/// Prints the findings in the chosen format and returns whether the project passed.
fn report(
    cli: &Cli,
    started: Instant,
    godot_version: &str,
    checked_by: &str,
    files_checked: usize,
    mut diagnostics: Vec<Diagnostic>,
) -> Result<bool> {
    for diagnostic in &mut diagnostics {
        diagnostic.file = diagnostic
            .file
            .strip_prefix("res://")
            .unwrap_or(&diagnostic.file)
            .to_string();
    }
    diagnostics.sort();
    diagnostics.dedup();

    let errors = count(&diagnostics, Severity::Error);
    let warnings = count(&diagnostics, Severity::Warning);
    let ok = errors == 0 && (warnings == 0 || !cli.warnings_as_errors);
    let report = Report {
        schema_version: SCHEMA_VERSION,
        tool_version: env!("CARGO_PKG_VERSION"),
        godot_version,
        checked_by,
        ok,
        files_checked,
        errors,
        warnings,
        duration_ms: started.elapsed().as_millis(),
        diagnostics: &diagnostics,
    };
    match cli.format {
        Format::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        Format::Sarif => println!("{}", serde_json::to_string_pretty(&sarif_log(&report))?),
        Format::Text => print_text(&report),
    }
    Ok(ok)
}

fn count(diagnostics: &[Diagnostic], severity: Severity) -> usize {
    diagnostics
        .iter()
        .filter(|d| d.severity == severity)
        .count()
}

/// Applies the command line's choices to what the warnings pass found.
fn select_warnings(found: Vec<Diagnostic>, cli: &Cli) -> Vec<Diagnostic> {
    found
        .into_iter()
        .filter_map(|mut diagnostic| {
            if diagnostic.rule == "unsafe-access" {
                if !cli.strict {
                    return None;
                }
                diagnostic.severity = Severity::Error;
            } else if cli.no_warnings {
                return None;
            }
            Some(diagnostic)
        })
        .collect()
}

/// One rule per kind of finding, so that code scanning can group them.
const SARIF_RULES: [(&str, &str); 6] = [
    ("gdscript", "GDScript compile error"),
    ("shader", "Shader compile error"),
    (
        "missing-resource",
        "Reference to a file that does not exist",
    ),
    ("gdscript-warning", "GDScript warning"),
    (
        "missing-method",
        "Signal connected to a method the node doesn't have",
    ),
    ("unsafe-access", "Unknown member of a project class"),
];

fn sarif_log(report: &Report) -> serde_json::Value {
    let rules: Vec<serde_json::Value> = SARIF_RULES
        .iter()
        .map(|(id, description)| {
            serde_json::json!({ "id": id, "shortDescription": { "text": description } })
        })
        .collect();
    let results: Vec<serde_json::Value> = report.diagnostics.iter().map(sarif_result).collect();
    serde_json::json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "gdcompile",
                    "version": report.tool_version,
                    "informationUri": env!("CARGO_PKG_REPOSITORY"),
                    "rules": rules,
                }
            },
            "originalUriBaseIds": { "PROJECTROOT": { "description": { "text": "The Godot project root" } } },
            "results": results,
        }]
    })
}

fn sarif_result(diagnostic: &Diagnostic) -> serde_json::Value {
    let mut location = serde_json::json!({
        "artifactLocation": { "uri": diagnostic.file, "uriBaseId": "PROJECTROOT" }
    });
    if diagnostic.line > 0 {
        location["region"] = serde_json::json!({ "startLine": diagnostic.line });
    }
    let level = match diagnostic.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    serde_json::json!({
        "ruleId": diagnostic.rule,
        "level": level,
        "message": { "text": diagnostic.message },
        "locations": [{ "physicalLocation": location }],
    })
}

fn print_text(report: &Report) {
    for d in report.diagnostics {
        let severity = match d.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let code = d.code.as_deref().unwrap_or(&d.rule);
        if d.line > 0 {
            println!("{}:{}: {severity}[{code}]: {}", d.file, d.line, d.message);
        } else {
            println!("{}: {severity}[{code}]: {}", d.file, d.message);
        }
    }
    let files = report.files_checked;
    let scope = match report.checked_by {
        "gdanalyzer" => ", fast: without Godot",
        "gdanalyzer+godot" => ", hybrid: Godot checked what gdanalyzer couldn't",
        _ => "",
    };
    if report.errors == 0 && report.warnings == 0 {
        println!("gdcompile: ok ({files} scripts{scope})");
    } else {
        println!(
            "gdcompile: {} error(s), {} warning(s) ({files} scripts{scope})",
            report.errors, report.warnings
        );
    }
}

fn project_root(path: &Path) -> Result<PathBuf> {
    let root = fs::canonicalize(path)
        .with_context(|| format!("invalid project root {}", path.display()))?;
    let root = without_verbatim_prefix(root);
    if !root.join("project.godot").is_file() {
        bail!(
            "{} is not a Godot project: no project.godot",
            root.display()
        );
    }
    Ok(root)
}

/// Windows canonicalization yields `\\?\C:\...`, which is noise in messages.
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(stripped) if !stripped.starts_with("UNC") => PathBuf::from(stripped),
        _ => path,
    }
}

fn resolve_godot(cli_override: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = cli_override {
        return which::which(path)
            .with_context(|| format!("Godot not found at {}", path.display()));
    }
    if let Some(path) = env::var_os("GODOT_EXE").filter(|value| !value.is_empty()) {
        return which::which(&path).with_context(|| {
            format!(
                "GODOT_EXE is not executable: {}",
                PathBuf::from(&path).display()
            )
        });
    }
    for name in ["godot", "godot4", "Godot"] {
        if let Ok(path) = which::which(name) {
            return Ok(path);
        }
    }
    for path in [
        r"C:\Program Files\Godot\Godot.exe",
        "/Applications/Godot.app/Contents/MacOS/Godot",
    ] {
        if Path::new(path).is_file() {
            return Ok(PathBuf::from(path));
        }
    }
    Err(anyhow!(
        "could not find Godot; pass --godot-exe or set GODOT_EXE"
    ))
}

fn godot_version(godot: &Path) -> Result<String> {
    let output = Command::new(godot)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run {}", godot.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = stdout
        .lines()
        .rev()
        .find(|line| line.starts_with(|c: char| c.is_ascii_digit()))
        .ok_or_else(|| anyhow!("{} did not report a Godot version", godot.display()))?
        .trim()
        .to_string();
    if !is_supported(&version) {
        bail!(
            "Godot {version} is not supported: {}.{} or later is required",
            MINIMUM_GODOT.0,
            MINIMUM_GODOT.1
        );
    }
    if is_deprecated(&version) {
        eprintln!(
            "gdcompile: warning: Godot {version} is deprecated: gdcompile is tested on Godot 4.6, 4.7 and 4.8, and a later version will require {}.{}",
            SUPPORTED_GODOT.0, SUPPORTED_GODOT.1
        );
    }
    Ok(version)
}

fn major_minor(version: &str) -> (u32, u32) {
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// What the Godot at `version` does differently (gdanalyzer's table): an
/// older series gets the oldest's rules, a newer one the latest's.
fn godot_rules(version: &str) -> gdanalyzer::rules::Rules {
    use gdanalyzer::engine::GodotVersion;
    let (major, minor) = major_minor(version);
    GodotVersion::of_series(&format!("{major}.{minor}"))
        .unwrap_or(if (major, minor) < (4, 6) {
            GodotVersion::V4_6
        } else {
            GodotVersion::LATEST
        })
        .rules()
}

fn is_supported(version: &str) -> bool {
    major_minor(version) >= MINIMUM_GODOT
}

fn is_deprecated(version: &str) -> bool {
    is_supported(version) && major_minor(version) < SUPPORTED_GODOT
}

/// Turns targets into `res://` paths. Checking the root means the whole project.
fn resolve_targets(root: &Path, targets: &[PathBuf]) -> Result<Vec<String>> {
    let mut resolved = BTreeSet::new();
    for target in targets {
        let path = if target.is_absolute() {
            target.clone()
        } else {
            root.join(target)
        };
        let path = fs::canonicalize(&path)
            .with_context(|| format!("target does not exist: {}", target.display()))?;
        let relative = without_verbatim_prefix(path)
            .strip_prefix(root)
            .map_err(|_| anyhow!("target is outside the project: {}", target.display()))?
            .display()
            .to_string()
            .replace('\\', "/");
        resolved.insert(format!("res://{relative}"));
    }
    if resolved.contains("res://") {
        return Ok(vec!["res://".to_string()]);
    }
    Ok(resolved.into_iter().collect())
}

/// Scripts Godot would see: no hidden folders, `.gdignore`d folders or nested projects.
fn project_scripts(root: &Path) -> impl Iterator<Item = PathBuf> {
    let root = root.to_path_buf();
    WalkDir::new(&root)
        .into_iter()
        .filter_entry(move |entry| {
            let path = entry.path();
            if path == root || !entry.file_type().is_dir() {
                return true;
            }
            !entry.file_name().to_string_lossy().starts_with('.')
                && !path.join(".gdignore").exists()
                && !path.join("project.godot").exists()
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "gd"))
}

/// Godot resolves `class_name`s through a cache that only an import updates. On a
/// fresh checkout or after adding a class, valid code would otherwise fail.
fn refresh_class_cache_if_stale(godot: &Path, root: &Path, timeout: Duration) -> Result<()> {
    let declared: BTreeSet<String> = project_scripts(root)
        .filter_map(|path| fs::read_to_string(path).ok())
        .filter_map(|source| declared_class(&source))
        .collect();
    let cache = fs::read_to_string(root.join(CLASS_CACHE)).ok();
    if cache
        .as_deref()
        .is_some_and(|cache| !class_cache_is_stale(cache, &declared, root))
    {
        return Ok(());
    }

    let import_log = env::temp_dir().join(format!("gdcompile-{}-import.log", std::process::id()));
    let status = run_with_timeout(
        Command::new(godot)
            .args(["--headless", "--xr-mode", "off", "--path"])
            .arg(root)
            // Godot logs to the project's user folder by default and keeps 5
            // logs there: the editor's own logs would go.
            .arg("--log-file")
            .arg(&import_log)
            .arg("--import")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        timeout,
    );
    let _ = fs::remove_file(&import_log);
    // Godot can crash on exit after a successful import, so the exit code says
    // nothing. What matters is whether the cache is there now.
    status.context("failed to run the Godot import")?;
    if !declared.is_empty() && !root.join(CLASS_CACHE).is_file() {
        bail!("the Godot import did not produce {CLASS_CACHE}");
    }
    Ok(())
}

fn declared_class(source: &str) -> Option<String> {
    source.lines().find_map(|line| {
        let line = line.trim_start();
        let line = line.strip_prefix("@tool").map_or(line, str::trim_start);
        let name = line.strip_prefix("class_name")?;
        if !name.starts_with([' ', '\t']) {
            return None;
        }
        let name: String = name
            .trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        (!name.is_empty()).then_some(name)
    })
}

fn class_cache_is_stale(cache: &str, declared: &BTreeSet<String>, root: &Path) -> bool {
    let cached_classes = quoted_values(cache, "\"class\": &\"");
    let has_undeclared = declared.iter().any(|class| !cached_classes.contains(class));
    let has_moved = quoted_values(cache, "\"path\": \"").iter().any(|path| {
        path.strip_prefix("res://")
            .is_some_and(|relative| !root.join(relative).exists())
    });
    has_undeclared || has_moved
}

fn quoted_values(text: &str, prefix: &str) -> BTreeSet<String> {
    text.split(prefix)
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .map(String::from)
        .collect()
}

/// Runs Godot with its output sent to a file: Godot 4.6 can crash on Windows when
/// its stderr is a pipe, and the results come through a file anyway.
fn run_with_timeout(command: &mut Command, timeout: Duration) -> Result<()> {
    let mut child = command.spawn().context("failed to start Godot")?;
    let started = Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Godot did not finish within {} seconds", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The temporary folder holding the checker and what it exchanges with this program.
struct Workspace {
    dir: PathBuf,
    checker: PathBuf,
}

impl Workspace {
    fn create() -> Result<Self> {
        let dir = env::temp_dir().join(format!("gdcompile-{}", std::process::id()));
        fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
        let checker = dir.join("checker.gd");
        fs::write(&checker, CHECKER_SOURCE)?;
        Ok(Self { dir, checker })
    }

    /// One Godot run, its files named after `name`. Without `warnings`, it
    /// reports errors; with them, what Godot reports once these warning
    /// settings are errors.
    #[allow(clippy::too_many_arguments)]
    fn run_pass(
        &self,
        godot: &Path,
        root: &Path,
        targets: &[String],
        whole_project: bool,
        warnings: &[String],
        name: &str,
        timeout: Duration,
    ) -> Result<PassResult> {
        let pass = if warnings.is_empty() {
            "errors"
        } else {
            "warnings"
        };
        let result_path = self.dir.join(format!("{name}.json"));
        let log_path = self.dir.join(format!("{name}.log"));
        let request_path = self.dir.join(format!("{name}.request.json"));
        let request = serde_json::json!({
            "targets": targets,
            "pass": pass,
            "warnings": warnings,
            "whole_project": whole_project,
            "output": slash_path(&result_path),
        });
        fs::write(&request_path, request.to_string())?;

        let log = fs::File::create(&log_path)?;
        run_with_timeout(
            Command::new(godot)
                .args(["--headless", "--xr-mode", "off", "--path"])
                .arg(root)
                // Not the project's user folder, where the editor's logs are.
                .arg("--log-file")
                .arg(log_path.with_extension("godot.log"))
                .arg("--script")
                .arg(slash_path(&self.checker))
                .arg("--")
                .arg(slash_path(&request_path))
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log),
            timeout,
        )?;

        // The checker kills its own process once done, so only the result counts.
        let text = fs::read_to_string(&result_path).map_err(|_| {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            let tail: Vec<&str> = log.lines().rev().take(15).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            anyhow!(
                "Godot exited without producing results:\n{}",
                tail.join("\n")
            )
        })?;
        serde_json::from_str(&text).context("the checker produced invalid results")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn slash_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// Versions up to 0.2.5 wrote an override.cfg in the project while they ran, and
/// left it there when they were killed.
fn remove_leftover_override(root: &Path) -> Result<()> {
    let path = root.join("override.cfg");
    let Ok(contents) = fs::read_to_string(&path) else {
        return Ok(());
    };
    let Some(position) = contents.find(OVERRIDE_MARKER) else {
        return Ok(());
    };
    let original = contents[..position].trim_end();
    if original.is_empty() {
        fs::remove_file(&path)?;
    } else {
        fs::write(&path, format!("{original}\n"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_declared_classes() {
        assert_eq!(
            declared_class("class_name Foo\nextends Node"),
            Some("Foo".into())
        );
        assert_eq!(
            declared_class("@tool\nclass_name Foo_2 extends Node"),
            Some("Foo_2".into())
        );
        assert_eq!(declared_class("@tool class_name Foo"), Some("Foo".into()));
        assert_eq!(declared_class("extends Node\nvar class_name_x = 1"), None);
    }

    #[test]
    fn minimum_version_is_enforced() {
        assert!(is_supported("4.5.stable.official.abc"));
        assert!(is_deprecated("4.5.1.stable.official.abc"));
        assert!(!is_deprecated("4.6.2.stable.official.abc"));
        assert!(!is_deprecated("4.7.stable.official.abc"));
        assert!(is_supported("4.7.stable"));
        assert!(is_supported("5.0.stable"));
        assert!(!is_supported("4.4.1.stable"));
        assert!(!is_supported("3.6.stable"));
    }

    #[test]
    fn stale_cache_detection() {
        let cache = r#"list=[{ "base": &"Node", "class": &"Foo", "icon": "", "language": &"GDScript", "path": "res://definitely/not/here.gd" }]"#;
        assert_eq!(
            quoted_values(cache, "\"class\": &\""),
            BTreeSet::from(["Foo".to_string()])
        );
        let root = env::temp_dir();
        let declared = BTreeSet::from(["Foo".to_string()]);
        assert!(
            class_cache_is_stale(cache, &declared, &root),
            "a cached file has moved"
        );
        assert!(
            class_cache_is_stale("", &declared, &root),
            "a class is not cached"
        );
        assert!(!class_cache_is_stale("", &BTreeSet::new(), &root));
    }
}
