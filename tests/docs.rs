//! The docs site must keep up with the code: every option and every kind of
//! finding gdtypecheck has is named on the page that documents it.

use std::{fs, process::Command};

fn read(path: &str) -> String {
    fs::read_to_string(format!("{}/{path}", env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .replace("\r\n", "\n")
}

/// The long options declared in a help text, without `--help` and `--version`.
fn long_options(help: &str) -> Vec<String> {
    help.lines()
        .map(str::trim_start)
        .filter_map(|line| {
            let line = if line.starts_with("--") {
                line
            } else {
                line.strip_prefix('-')?.split_once(", ")?.1
            };
            let name: String = line
                .strip_prefix("--")?
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            Some(name)
        })
        .filter(|name| !name.is_empty() && name != "help" && name != "version")
        .collect()
}

#[test]
fn every_option_is_in_the_cli_reference() {
    let docs = read("docs/content/docs/cli-reference.mdx");
    let output = Command::new(env!("CARGO_BIN_EXE_gdtypecheck"))
        .arg("--help")
        .output()
        .unwrap();
    let options = long_options(&String::from_utf8(output.stdout).unwrap());
    assert!(options.len() >= 5, "found only {options:?} in the help");
    for option in options {
        assert!(
            docs.contains(&format!("--{option}")),
            "docs/content/docs/cli-reference.mdx does not mention --{option}"
        );
    }
}

/// The rules the checker reports, from its `_add(file, line, "severity", "rule"` calls.
fn reported_rules() -> Vec<String> {
    let checker = read("src/checker.gd");
    let mut rules: Vec<String> = checker
        .split("_add(")
        .skip(1)
        .filter_map(|call| {
            let mut quoted = call.split('"').skip(1).step_by(2);
            let first = quoted.next()?;
            // The file may itself be a string, as in `_add("res://project.godot", ...`.
            let severity = if first.starts_with("res://") {
                quoted.next()?
            } else {
                first
            };
            matches!(severity, "error" | "warning").then(|| quoted.next().map(str::to_string))?
        })
        .collect();
    rules.sort();
    rules.dedup();
    rules
}

#[test]
fn every_finding_is_documented_and_in_sarif() {
    let docs = read("docs/content/docs/what-it-reports.mdx");
    let lib = read("src/lib.rs");
    let sarif = lib
        .split("const SARIF_RULES")
        .nth(1)
        .and_then(|rest| rest.split("];").next())
        .expect("src/lib.rs has SARIF_RULES");
    let rules = reported_rules();
    assert!(rules.len() >= 5, "found only {rules:?} in checker.gd");
    for rule in rules {
        assert!(
            docs.contains(&format!("| `{rule}` |")),
            "the Rules table of what-it-reports.mdx has no row for `{rule}`"
        );
        assert!(
            sarif.contains(&format!("\"{rule}\"")),
            "SARIF_RULES in src/lib.rs has no entry for `{rule}`"
        );
    }
}
