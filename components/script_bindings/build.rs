/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;
use std::{env, fmt};

use phf_shared::{self, FmtConst};
use serde_json::{self, Value};

fn main() {
    let start = Instant::now();

    let style_out_dir = PathBuf::from(env::var_os("DEP_SERVO_STYLE_CRATE_OUT_DIR").unwrap());
    let css_properties_json = style_out_dir.join("css-properties.json");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());

    println!("cargo:out_dir={}", out_dir.display());

    println!("cargo::rerun-if-changed=webidls");
    println!("cargo::rerun-if-changed=codegen");
    println!("cargo::rerun-if-changed={}", css_properties_json.display());
    println!("cargo::rerun-if-changed=third_party/WebIDL/parser/WebIDL.py");
    println!("cargo::rerun-if-changed=third_party/ply");

    let status = find_python()
        .arg("codegen/run.py")
        .arg(&css_properties_json)
        .arg(&out_dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .status()
        .unwrap();
    if !status.success() {
        std::process::exit(1)
    }

    println!("Binding generation completed in {:?}", start.elapsed());

    let json = out_dir.join("InterfaceObjectMapData.json");
    let json: Value = serde_json::from_reader(File::open(json).unwrap()).unwrap();
    let mut map = phf_codegen::Map::new();
    for (key, value) in json.as_object().unwrap() {
        let parts = value.as_array().unwrap();
        map.entry(
            Bytes(key),
            format!(
                "Interface {{ define: {}, enabled: {} }}",
                parts[0].as_str().unwrap(),
                parts[1].as_str().unwrap()
            ),
        );
    }
    let phf = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("InterfaceObjectMapPhf.rs");
    let contents = format!(
        "pub(crate) static MAP: phf::Map<&'static [u8], Interface> = {};\n",
        map.build()
    );
    if std::fs::read_to_string(&phf).ok().as_deref() != Some(contents.as_str()) {
        let mut phf = File::create(phf).unwrap();
        phf.write_all(contents.as_bytes()).unwrap();
    }
}

#[derive(Eq, Hash, PartialEq)]
struct Bytes<'a>(&'a str);

impl FmtConst for Bytes<'_> {
    fn fmt_const(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "b\"{}\"", self.0)
    }
}

impl phf_shared::PhfHash for Bytes<'_> {
    fn phf_hash<H: std::hash::Hasher>(&self, hasher: &mut H) {
        self.0.as_bytes().phf_hash(hasher)
    }
}

/// Prefer the locked project environment. Standalone Cargo builds can also use
/// a system interpreter that satisfies the Python requirement in pyproject.toml.
fn find_python() -> Command {
    let candidates: [(&str, &[&str]); 3] = [
        ("uv", &["run", "--frozen", "python"]),
        ("python3", &[]),
        ("python", &[]),
    ];
    let mut errors = Vec::new();
    for (program, args) in candidates {
        let probe = Command::new(program)
            .args(args)
            .args(["-c", "import sys; sys.exit(0 if sys.version_info >= (3, 11) else 'Python 3.11 or later is required')"])
            .stdin(Stdio::null())
            .output();
        let reason = match probe {
            Ok(output) if output.status.success() => {
                let mut command = Command::new(program);
                command.args(args);
                return command;
            },
            Ok(output) => format!(
                "{} ({})",
                String::from_utf8_lossy(&output.stderr).trim(),
                output.status
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => error.to_string(),
        };
        let message = format!("{program} {args:?}: {reason}");
        if program == "uv" {
            println!("cargo:warning=Could not use the locked Python environment: {message}");
        }
        errors.push(message);
    }
    panic!(
        "No suitable Python 3.11+ found via uv, python3, or python. {}",
        errors.join("; ")
    );
}
