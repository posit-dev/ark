//
// options_documented.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

use std::collections::BTreeSet;
use std::path::Path;

use regex::Regex;
use walkdir::WalkDir;

/// Options that ark sets and reads for itself. Users never set them, so they
/// need no entry in `doc/configuration.md`.
const INTERNAL_OPTIONS: &[&str] = &[
    // Set by ark when it runs under its own test suite
    "ark.testing",
];

/// Every `ark.*` or `positron.*` R option that ark reads must have an entry in
/// `doc/configuration.md`, and every entry must have a `Positron setting:`
/// line. The line names the Positron setting, or says why there is none.
#[test]
fn test_every_r_option_is_documented() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = options_read_in_sources(&manifest_dir.join("src"));
    let doc = std::fs::read_to_string(manifest_dir.join("../../doc/configuration.md")).unwrap();
    let sections = doc_sections(&doc);

    let documented: BTreeSet<&str> = sections
        .iter()
        .flat_map(|section| section.options.iter().map(String::as_str))
        .collect();
    let undocumented: Vec<&str> = read
        .iter()
        .map(String::as_str)
        .filter(|option| !documented.contains(option))
        .collect();
    assert_eq!(undocumented, Vec::<&str>::new());

    let without_setting_line: Vec<&str> = sections
        .iter()
        .filter(|section| !section.has_setting_line)
        .flat_map(|section| section.options.iter().map(String::as_str))
        .collect();
    assert_eq!(without_setting_line, Vec::<&str>::new());
}

/// Find option names passed as a string literal to an option reader, in R
/// (`getOption("ark.foo")`) and in Rust (`harp::get_option("ark.foo")`,
/// `r_option_positive_f64("ark.foo")`). Skips [`INTERNAL_OPTIONS`] and
/// options under `ark.test.`, which only tests use.
fn options_read_in_sources(dir: &Path) -> BTreeSet<String> {
    let reader = Regex::new(
        r#"(?:getOption|get_option\w*|r_option_\w+)\(\s*["']((?:ark|positron)\.[\w.]+)["']"#,
    )
    .unwrap();

    WalkDir::new(dir)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            let extension = entry.path().extension().and_then(|ext| ext.to_str());
            matches!(extension, Some("rs" | "R"))
        })
        .flat_map(|entry| {
            let contents = std::fs::read_to_string(entry.path()).unwrap();
            reader
                .captures_iter(&contents)
                .map(|captures| captures[1].to_string())
                .collect::<Vec<_>>()
        })
        .filter(|option| !option.starts_with("ark.test."))
        .filter(|option| !INTERNAL_OPTIONS.contains(&option.as_str()))
        .collect()
}

struct DocSection {
    /// Option names in backticks in the `##` heading, e.g. two for
    /// "## `ark.plot.width` and `ark.plot.height`".
    options: Vec<String>,
    has_setting_line: bool,
}

/// Split the doc at `##` headings and keep the sections whose heading names
/// an `ark.*` or `positron.*` option.
fn doc_sections(doc: &str) -> Vec<DocSection> {
    let option_in_heading = Regex::new(r"`((?:ark|positron)\.[\w.]+)`").unwrap();

    doc.split("\n## ")
        .skip(1)
        .filter_map(|section| {
            let (heading, body) = section.split_once('\n').unwrap_or((section, ""));
            let options: Vec<String> = option_in_heading
                .captures_iter(heading)
                .map(|captures| captures[1].to_string())
                .collect();
            if options.is_empty() {
                return None;
            }
            let has_setting_line = body
                .lines()
                .any(|line| line.starts_with("Positron setting:"));
            Some(DocSection {
                options,
                has_setting_line,
            })
        })
        .collect()
}
