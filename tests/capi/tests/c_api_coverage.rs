/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Mechanical coverage gate for the exported C API.
//!
//! Every `#[unsafe(no_mangle)]`, `#[unsafe(export_name = "servo_...")]`
//! exported function in `ffi/capi` must be called by at least one C test in
//! `tests/capi/c` (comments and string literals are ignored and identifiers
//! must match as whole tokens). Every delegate callback field must be assigned
//! by a C test, and the contract appendix must match the exports in both
//! directions.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

mod export_parser {
    include!("../export_parser.rs");
}

fn collect_files(dir: &Path, predicate: &mut dyn FnMut(&Path) -> bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", dir.display()));
    for entry in entries {
        let path = entry.expect("failed to read directory entry").path();
        if path.is_dir() {
            files.extend(collect_files(&path, predicate));
        } else if predicate(&path) {
            files.push(path);
        }
    }
    files.sort();
    files
}

fn rust_sources(dir: &Path) -> Vec<PathBuf> {
    collect_files(dir, &mut |path| {
        path.extension().is_some_and(|extension| extension == "rs")
    })
}

fn c_test_sources(dir: &Path) -> Vec<PathBuf> {
    collect_files(dir, &mut |path| {
        let is_test = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("test_"));
        let extension = path.extension().and_then(|extension| extension.to_str());
        is_test && matches!(extension, Some("c" | "cpp" | "m" | "h"))
    })
}

/// Removes C/C++/Objective-C comments and string/character literals while
/// preserving newlines and token boundaries.
fn strip_c_comments_and_literals(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut stripped = String::with_capacity(source.len());
    let mut index = 0usize;
    while index < chars.len() {
        let character = chars[index];
        if character == '/' && chars.get(index + 1) == Some(&'/') {
            index += 2;
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            stripped.push(' ');
            continue;
        }
        if character == '/' && chars.get(index + 1) == Some(&'*') {
            index += 2;
            while index + 1 < chars.len() && !(chars[index] == '*' && chars[index + 1] == '/') {
                if chars[index] == '\n' {
                    stripped.push('\n');
                }
                index += 1;
            }
            index = (index + 2).min(chars.len());
            stripped.push(' ');
            continue;
        }
        if character == '"' || character == '\'' {
            let quote = character;
            index += 1;
            while index < chars.len() {
                if chars[index] == '\\' {
                    index += 2;
                    continue;
                }
                if chars[index] == quote {
                    index += 1;
                    break;
                }
                if chars[index] == '\n' {
                    stripped.push('\n');
                }
                index += 1;
            }
            stripped.push(' ');
            continue;
        }
        stripped.push(character);
        index += 1;
    }
    stripped
}

fn is_ident_character(character: char) -> bool {
    character == '_' || character.is_ascii_alphanumeric()
}

fn contains_function_call(code: &str, name: &str) -> bool {
    let trimmed = name.trim();
    let mut offset = 0usize;
    while let Some(relative) = code[offset..].find(trimmed) {
        let start = offset + relative;
        let end = start + trimmed.len();
        let before = code[..start].chars().next_back();
        let after = code[end..].chars().next();
        let is_whole_token = before.is_none_or(|character| !is_ident_character(character))
            && after.is_none_or(|character| !is_ident_character(character));
        if is_whole_token {
            let rest = code[end..].trim_start();
            if rest.starts_with('(') {
                return true;
            }
        }
        offset = end.max(start + 1);
    }
    false
}

fn contains_field_assignment(code: &str, field: &str) -> bool {
    let mut offset = 0usize;
    while let Some(relative) = code[offset..].find(field) {
        let start = offset + relative;
        let end = start + field.len();
        let before = code[..start].chars().next_back();
        let after = code[end..].chars().next();
        let is_whole_token = before.is_none_or(|character| !is_ident_character(character))
            && after.is_none_or(|character| !is_ident_character(character));
        if is_whole_token {
            let before_trimmed = code[..start].trim_end();
            let member_access = before_trimmed.ends_with('.') || before_trimmed.ends_with("->");
            let rest = code[end..].trim_start();
            let assignment = rest.starts_with('=') && !rest.starts_with("==");
            if member_access && assignment {
                return true;
            }
        }
        offset = end.max(start + 1);
    }
    false
}

fn strip_rust_comments(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut stripped = String::with_capacity(source.len());
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '/' && chars.get(index + 1) == Some(&'/') {
            index += 2;
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            stripped.push(' ');
            continue;
        }
        if chars[index] == '/' && chars.get(index + 1) == Some(&'*') {
            index += 2;
            let mut depth = 1usize;
            while index + 1 < chars.len() && depth > 0 {
                if chars[index] == '/' && chars[index + 1] == '*' {
                    depth += 1;
                    index += 2;
                } else if chars[index] == '*' && chars[index + 1] == '/' {
                    depth -= 1;
                    index += 2;
                } else {
                    if chars[index] == '\n' {
                        stripped.push('\n');
                    }
                    index += 1;
                }
            }
            stripped.push(' ');
            continue;
        }
        stripped.push(chars[index]);
        index += 1;
    }
    stripped
}

fn struct_callback_fields(source: &str, struct_name: &str) -> BTreeSet<String> {
    let source = strip_rust_comments(source);
    let marker = format!("pub struct {struct_name}");
    let Some(start) = source.find(&marker) else {
        panic!("struct {struct_name} not found");
    };
    let after_name = &source[start + marker.len()..];
    let Some(open_relative) = after_name.find('{') else {
        panic!("struct {struct_name} is not a braced struct");
    };
    let body_start = open_relative + 1;
    let mut depth = 0usize;
    let mut body_end = None;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, character) in after_name[body_start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' if depth == 0 => {
                body_end = Some(body_start + offset);
                break;
            },
            '}' => depth -= 1,
            _ => {},
        }
    }
    let body = &after_name[body_start..body_end.unwrap_or_else(|| {
        panic!("struct {struct_name} has no closing brace");
    })];
    let mut fields = BTreeSet::new();
    let words: Vec<&str> = body
        .split(|character: char| !is_ident_character(character) && character != ':')
        .filter(|word| !word.is_empty())
        .collect();
    let mut index = 0usize;
    while index < words.len() {
        if words[index] == "pub" {
            if let Some(field) = words.get(index + 1) {
                let field = field.trim_end_matches(':');
                if !field.is_empty()
                    && field.chars().all(is_ident_character)
                    && body.contains(&format!("pub {field}:"))
                {
                    fields.insert(field.to_owned());
                }
            }
        }
        index += 1;
    }
    fields
}

#[test]
fn every_exported_c_api_function_is_tested() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(|path| path.parent())
        .expect("tests/capi must be nested under the workspace root");

    let mut exported = BTreeSet::new();
    for file in rust_sources(&root.join("ffi").join("capi")) {
        let source = fs::read_to_string(&file).expect("failed to read ffi/capi source");
        exported.extend(export_parser::exported_functions(
            &source,
            &file.display().to_string(),
        ));
    }
    assert!(
        !exported.is_empty(),
        "coverage gate did not find any exported C API functions"
    );

    let mut c_tests = String::new();
    for file in c_test_sources(&manifest_dir.join("c")) {
        let source = fs::read_to_string(&file).expect("failed to read C test source");
        c_tests.push_str(&strip_c_comments_and_literals(&source));
        c_tests.push('\n');
    }

    let missing: Vec<String> = exported
        .into_iter()
        .filter(|function| !contains_function_call(&c_tests, function))
        .collect();
    assert!(
        missing.is_empty(),
        "exported C API functions missing a real call in tests/capi/c:\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn delegate_callback_fields_are_referenced_by_c_tests() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(|path| path.parent())
        .expect("tests/capi must be nested under the workspace root");
    let mut c_tests = String::new();
    for file in c_test_sources(&manifest_dir.join("c")) {
        let source = fs::read_to_string(&file).expect("failed to read C test source");
        c_tests.push_str(&strip_c_comments_and_literals(&source));
        c_tests.push('\n');
    }
    let mut missing = Vec::new();
    for (file, struct_name) in [
        ("webview_delegate.rs", "ServoWebViewDelegate"),
        ("servo_delegate.rs", "ServoServoDelegate"),
    ] {
        let source = fs::read_to_string(root.join("ffi").join("capi").join(file))
            .expect("failed to read delegate source");
        let fields = struct_callback_fields(&source, struct_name);
        assert!(
            !fields.is_empty(),
            "no callback fields found in {struct_name}"
        );
        for field in fields {
            if !contains_field_assignment(&c_tests, &field) {
                missing.push(format!("{struct_name}.{field}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "delegate callback fields not assigned by tests/capi/c:\n  {}",
        missing.join("\n  ")
    );
}

#[test]
fn embedder_contract_inventory_matches_exported_functions() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(|path| path.parent())
        .expect("tests/capi must be nested under the workspace root");
    let mut exported = BTreeSet::new();
    for file in rust_sources(&root.join("ffi").join("capi")) {
        let source = fs::read_to_string(&file).expect("failed to read ffi/capi source");
        exported.extend(export_parser::exported_functions(
            &source,
            &file.display().to_string(),
        ));
    }
    let contract_path = root.join("docs").join("EMBEDDER-CONTRACT.md");
    let contract = fs::read_to_string(&contract_path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", contract_path.display()));
    let Some(inventory_start) = contract.find("## Appendix: exported C API inventory") else {
        panic!(
            "{} lacks the exported C API inventory appendix",
            contract_path.display()
        );
    };
    let inventory = &contract[inventory_start..];

    let mut documented = BTreeSet::new();
    let mut offset = 0usize;
    while let Some(relative) = inventory[offset..].find('`') {
        let start = offset + relative + 1;
        let Some(close_relative) = inventory[start..].find('`') else {
            panic!("unbalanced backtick in contract inventory");
        };
        let entry = &inventory[start..start + close_relative];
        if entry.starts_with("servo_")
            && entry
                .chars()
                .all(|character| character == '_' || character.is_ascii_alphanumeric())
        {
            assert!(
                documented.insert(entry.to_owned()),
                "duplicate contract inventory entry {entry}"
            );
        }
        offset = start + close_relative + 1;
    }

    let missing: Vec<&String> = exported.difference(&documented).collect();
    let stale: Vec<&String> = documented.difference(&exported).collect();
    assert!(
        missing.is_empty(),
        "docs/EMBEDDER-CONTRACT.md inventory missing exported functions:\n  {}",
        missing
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
    assert!(
        stale.is_empty(),
        "docs/EMBEDDER-CONTRACT.md inventory lists non-exported functions:\n  {}",
        stale
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
            .join("\n  ")
    );
}

#[test]
fn export_parser_recognizes_export_name_and_rejects_macro_exports() {
    let source = r#"
        #[unsafe(export_name = "servo_explicit_alias")]
        pub unsafe extern "C" fn internal_name() {}
        #[unsafe(no_mangle)]
        pub extern "C" fn servo_plain() {}
    "#;
    let exports = export_parser::exported_functions(source, "test");
    assert!(exports.contains("servo_explicit_alias"));
    assert!(exports.contains("servo_plain"));
    assert_eq!(exports.len(), 2);

    let macro_source = r#"
        macro_rules! export {
            () => { #[unsafe(no_mangle)] pub extern "C" fn servo_hidden() {} };
        }
    "#;
    assert!(
        std::panic::catch_unwind(|| {
            export_parser::exported_functions(macro_source, "macro-test");
        })
        .is_err()
    );
}
