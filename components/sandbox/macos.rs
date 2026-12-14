/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! macOS Seatbelt sandbox backend.

use std::ffi::{CStr, CString, c_char, c_int};
use std::io;
use std::path::Path;

use crate::SandboxProfile;

const SANDBOX_PROFILE_PROLOGUE: &str = "(version 1)\n(deny default)\n";

pub(crate) fn is_supported() -> bool {
    true
}

pub(crate) fn unsupported_reason() -> Option<&'static str> {
    None
}

pub(crate) fn filesystem_isolation_supported() -> bool {
    true
}

pub(crate) fn activate_in_child(profile: &SandboxProfile) -> io::Result<()> {
    let mut rules = String::from(SANDBOX_PROFILE_PROLOGUE);

    // The content process needs read access to the system fonts and graphics
    // frameworks used by layout and text shaping, the random device, and any
    // resources supplied by the embedder.
    append_path_rule(
        &mut rules,
        "file-read*",
        "literal",
        Path::new("/dev/urandom"),
    )?;
    for path in [
        "/Library/Fonts",
        "/System/Library/Fonts",
        "/System/Library/Frameworks/ApplicationServices.framework",
        "/System/Library/Frameworks/CoreGraphics.framework",
    ] {
        append_path_rule(&mut rules, "file-read*", "subpath", Path::new(path))?;
    }

    for path in ["/dev/null"] {
        append_path_rule(&mut rules, "file-read*", "literal", Path::new(path))?;
        append_path_rule(&mut rules, "file-write*", "literal", Path::new(path))?;
    }

    for path in ["/", "/Library", "/System", "/etc"] {
        append_path_rule(&mut rules, "file-read-metadata", "literal", Path::new(path))?;
    }

    for path in profile.read_only_files() {
        // Seatbelt matches the canonical path, while embedders may pass paths
        // through symlinks (for example `/var` on macOS).
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        append_path_rule(&mut rules, "file-read*", "literal", &path)?;
    }
    for path in profile.read_only_dirs() {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        append_path_rule(&mut rules, "file-read*", "subpath", &path)?;
    }

    rules.push_str("(allow sysctl-read)\n");
    rules.push_str("(allow mach-lookup (global-name \"com.apple.FontServer\"))\n");

    if profile.allows_network() {
        rules.push_str("(allow system-socket)\n(allow network-outbound)\n");
    }

    let profile = CString::new(rules).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "sandbox profile contains an interior NUL",
        )
    })?;
    let mut error = std::ptr::null_mut();
    // SAFETY: `profile` is a valid NUL-terminated string and `error` is a valid
    // out pointer. On failure `sandbox_init` allocates an error string which
    // must be released with `sandbox_free_error`.
    unsafe {
        if sandbox_init(profile.as_ptr(), 0, &mut error) == 0 {
            Ok(())
        } else {
            let message = if error.is_null() {
                "sandbox_init failed".to_owned()
            } else {
                let message = CStr::from_ptr(error).to_string_lossy().into_owned();
                sandbox_free_error(error);
                message
            };
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
    }
}

fn append_path_rule(
    rules: &mut String,
    operation: &str,
    pattern: &str,
    path: &Path,
) -> io::Result<()> {
    let path = path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "sandbox path is not valid UTF-8",
        )
    })?;
    rules.push_str("(allow ");
    rules.push_str(operation);
    rules.push(' ');
    rules.push('(');
    rules.push_str(pattern);
    rules.push(' ');
    append_quoted(rules, path)?;
    rules.push_str("))\n");
    Ok(())
}

/// Append a TinyScheme string literal with escaping. The profile describes the
/// full set of paths accessible to the content process, so any path that could
/// terminate or alter the surrounding rule is rejected rather than escaped.
fn append_quoted(out: &mut String, value: &str) -> io::Result<()> {
    if value
        .chars()
        .any(|character| character == '\0' || character.is_control())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sandbox path contains a NUL or control character",
        ));
    }
    out.push('"');
    for character in value.chars() {
        if character == '"' || character == '\\' {
            out.push('\\');
        }
        out.push(character);
    }
    out.push('"');
    Ok(())
}

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(errorbuf: *mut c_char);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_preserves_utf8_and_escapes_metacharacters() {
        let mut quoted = String::new();
        append_quoted(&mut quoted, "a\"b\\c/шрифт").unwrap();
        assert_eq!(quoted, "\"a\\\"b\\\\c/шрифт\"");
    }

    #[test]
    fn quoting_rejects_control_characters() {
        let mut quoted = String::new();
        assert!(append_quoted(&mut quoted, "a\nb").is_err());
        assert!(append_quoted(&mut quoted, "a\0b").is_err());
    }
}
