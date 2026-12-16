/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

include!("export_parser.rs");

fn find_and_copy_dll(dll_name: &str, src_dir: &Path, dest_dir: &Path) -> bool {
    fn scan_dir(dll_name: &str, src_dir: &Path, dest_dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(src_dir) else {
            return false;
        };

        let paths = entries.filter_map(|entry| entry.ok().map(|entry| entry.path()));

        for path in paths {
            if path.is_dir() {
                if scan_dir(dll_name, &path, dest_dir) {
                    return true;
                }
            } else if path
                .file_name()
                .is_some_and(|file_name| file_name == dll_name)
            {
                let dest = dest_dir.join(dll_name);
                fs::copy(&path, &dest)
                    .unwrap_or_else(|e| panic!("error when copying {}: {}", dll_name, e));
                eprintln!("'copied '{}' to '{}'", path.display(), dest.display());
                return true;
            }
        }

        false
    }

    if !scan_dir(dll_name, src_dir, dest_dir) {
        eprintln!("DLL '{dll_name}' not found in {}", src_dir.display());
        return false;
    }

    true
}

fn main() {
    let crate_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR should be set by cargo"),
    );
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR should be set by cargo"));

    // Re-run the build script whenever any crate in the workspace changes
    // since `cargo cinstall` depends on `servo_capi` and transitive deps
    // like `servo`, `script`, etc. A better approach would be to use Cargo's
    // [artifact dependencies][1] once that feature is stabilized.
    // [1]: https://doc.rust-lang.org/nightly/cargo/reference/unstable.html#artifact-dependencies
    let root_dir = crate_dir.parent().unwrap().parent().unwrap();
    for input in [
        "Cargo.toml",
        "Cargo.lock",
        ".cargo",
        "components",
        "ffi",
        "third_party",
        "tests/capi/c",
    ] {
        println!("cargo:rerun-if-changed={}", root_dir.join(input).display());
    }
    for variable in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CFLAGS",
        "CXXFLAGS",
        "CC",
        "CXX",
        "CARGO_TARGET_DIR",
    ] {
        println!("cargo:rerun-if-env-changed={variable}");
    }

    let target = env::var("TARGET").expect("TARGET should be set by cargo");
    let profile = env::var("PROFILE").expect("PROFILE should be set by cargo");
    // `cargo cinstall` disallows the profile name 'debug' and requires us
    // to pass `dev` instead. The name of the directory inside `./target` is still `debug`.
    // So we need to map cargo's PROFILE to the output directory name and the
    // profile name `cargo cinstall` expects.
    let (profile_dir, profile_name) = match profile.as_str() {
        "release" => ("release", "release"),
        // Keep the unwind table of the macOS dylib within the linker's 24-bit offset limit.
        "debug" if target.ends_with("-apple-darwin") => ("medium", "medium"),
        _ => ("debug", "dev"),
    };
    let root = crate_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("servo_capi_tests is not under workspace root");

    // This build script is about to execute a nested cargo instance. The outer cargo
    // instance that is running the current build script is already holding a lock
    // on the `target/debug` or `target/release` directory. So we specify our own
    // directory for `cargo cinstall` to use.
    //
    // Derive the real target directory from Cargo-provided `OUT_DIR`
    // (`<target_dir>[/<target_triple>]/<profile>/build/<crate>-<hash>/out`)
    // instead of re-interpreting `CARGO_TARGET_DIR` relative to the workspace
    // root: this also works for relative `CARGO_TARGET_DIR` values, `--target-dir`,
    // `[build] target-dir` config, and invocations from subdirectories.
    //
    // NOTE: This is deliberately not inside `OUT_DIR` to avoid hitting the MAX_PATH
    // limit on Windows when building mozangle.
    let mut target_dir = out_dir
        .ancestors()
        .nth(4)
        .expect("OUT_DIR should be inside Cargo's target directory")
        .to_path_buf();
    if target_dir.file_name().and_then(|name| name.to_str()) == Some(target.as_str()) {
        target_dir = target_dir
            .parent()
            .expect("target directory should have a parent")
            .to_path_buf();
    }
    let cinstall_target_dir = target_dir.join("cinstall");
    // Sanitizer builds pass `-Zbuild-std` to the outer cargo invocation; forward
    // it to the nested cinstall so the cdylib instruments the standard library
    // as well.
    let rustflags = format!(
        "{} {}",
        env::var("RUSTFLAGS").unwrap_or_default(),
        env::var("CARGO_ENCODED_RUSTFLAGS")
            .unwrap_or_default()
            .replace('\u{1f}', " ")
    );
    let sanitizer_build = rustflags.contains("sanitizer=");
    eprintln!(
        "Running: cargo cinstall --locked -p servo-capi{} --features testbinding --target {target} --profile {profile_name} --target-dir {} --destdir {} --prefix /",
        if sanitizer_build { " -Zbuild-std" } else { "" },
        cinstall_target_dir.display(),
        out_dir.display()
    );

    // Run `cargo cinstall` to build and install servo_capi library and headers into OUT_DIR.
    // Child processes inherit RUSTFLAGS/CFLAGS/CXXFLAGS, so sanitizer builds apply
    // the same instrumentation to the cdylib and C tests (the CI sanitizer job
    // sets CFLAGS/CXXFLAGS as well as RUSTFLAGS).
    let mut cinstall_command = Command::new("cargo");
    cinstall_command.current_dir(&root);
    cinstall_command.args(["cinstall", "--locked", "-p", "servo-capi"]);
    if sanitizer_build {
        cinstall_command.arg("-Zbuild-std");
    }
    let cinstall_status = cinstall_command
        .args(["--features", "testbinding"])
        .args(["--target", &target])
        .args(["--profile", profile_name])
        .args(["--library-type", "cdylib"])
        .args(["--target-dir".as_ref(), cinstall_target_dir.as_os_str()])
        .args(["--destdir".as_ref(), out_dir.as_os_str()])
        .args(["--prefix", "/"])
        // `--meson-paths` is needed to ensure importlib is `servo_capi.lib`
        // instead of `servo_capi.dll.lib`
        .arg("--meson-paths")
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .expect("failed to run cargo cinstall");

    if !cinstall_status.success() {
        panic!("cargo cinstall failed with status: {cinstall_status}");
    }
    eprintln!("cargo cinstall completed");

    if target.contains("windows") {
        // On Windows, the DLL is copied to `OUT_DIR/bin/` but it needs to be
        // in the same directory as the test binary at runtime.
        // Assuming OUT_DIR is `<target>/<profile>/build/<crate>-<hash>/out`,
        // going up 3 levels should give us the final binary directory.
        let bin_dir = out_dir.join("bin");
        let test_binary_dir = out_dir
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .expect("failed to derive test binary directory");

        let paths = fs::read_dir(&bin_dir)
            .expect("unable to read OUT_DIR/bin")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()));
        for path in paths {
            if path
                .extension()
                .is_some_and(|ext| ext.to_str() == Some("dll"))
            {
                let dest = test_binary_dir.join(path.file_name().unwrap());
                fs::copy(&path, &dest).expect("failed to copy DLL");
                eprintln!("'{}' copied to '{}'", path.display(), dest.display());
            }
        }

        // Windows also needs the ANGLE DLLs to be present in the test binary directory.
        let search_dir = cinstall_target_dir
            .join(&target)
            .join(profile_dir)
            .join("build");
        eprintln!("Searching for ANGLE DLLs in {}:", search_dir.display());
        let copied = if search_dir.exists() {
            ["libEGL.dll", "libGLESv2.dll"]
                .iter()
                .all(|dll_name| find_and_copy_dll(dll_name, &search_dir, &test_binary_dir))
        } else {
            panic!("cargo cinstall's build directory not found");
        };

        if !copied {
            panic!("Unable to copy required DLLs");
        }
    }

    // Link the test code with the C FFI cdylib.
    let lib_dir = out_dir.join("lib");
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=servo_capi");

    // cargo cinstall installs headers under "<prefix>/include/servo".
    // See [package.metadata.capi.header] in servo_capi/Cargo.toml.
    let include_dir = out_dir.join("include");

    // Packaging/install-layout regression checks (IMP-13): header, shared
    // library, soname symlink and pkg-config metadata must all be installed.
    let header_path = include_dir.join("servo").join("servo_capi.h");
    let header = fs::read_to_string(&header_path).unwrap_or_else(|error| {
        panic!(
            "missing installed header {}: {error}",
            header_path.display()
        )
    });
    assert!(!header.trim().is_empty(), "installed C header is empty");

    let pkg_config_path = lib_dir.join("pkgconfig").join("servo_capi.pc");
    let pkg_config = fs::read_to_string(&pkg_config_path).unwrap_or_else(|error| {
        panic!(
            "missing pkg-config metadata {}: {error}",
            pkg_config_path.display()
        )
    });
    let expected_version = format!("Version: {}", env!("CARGO_PKG_VERSION"));
    for expected in [
        "Name: servo_capi",
        expected_version.as_str(),
        "Libs: -L${libdir} -lservo_capi",
        "Cflags: -I${includedir}/servo",
    ] {
        assert!(
            pkg_config.contains(expected),
            "pkg-config metadata missing {expected:?}:\n{pkg_config}"
        );
    }

    let library_installed = if target.contains("windows") {
        [lib_dir.clone(), out_dir.join("bin")]
            .into_iter()
            .any(|dir| {
                fs::read_dir(dir).is_ok_and(|entries| {
                    entries.filter_map(|entry| entry.ok()).any(|entry| {
                        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                        name.contains("servo_capi") && name.ends_with(".dll")
                    })
                })
            })
    } else if target.contains("apple-darwin") {
        lib_dir.join("libservo_capi.dylib").exists()
    } else {
        lib_dir.join("libservo_capi.so").exists()
    };
    assert!(
        library_installed,
        "cargo cinstall did not install the servo_capi shared library into {}",
        lib_dir.display()
    );

    // Header/export drift gate: every exported `servo_*` function must have a
    // declaration in the generated public header.
    let mut exported_names = BTreeSet::new();
    for entry in fs::read_dir(root_dir.join("ffi").join("capi")).expect("read ffi/capi") {
        let path = entry.expect("read ffi/capi entry").path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let source = fs::read_to_string(&path).expect("read ffi/capi source");
        exported_names.extend(exported_functions(&source, &path.display().to_string()));
    }
    assert!(
        !exported_names.is_empty(),
        "no C API exports found in ffi/capi"
    );
    let exported_names: Vec<String> = exported_names.into_iter().collect();
    let declaration_lines: Vec<&str> = header
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with('*') && !trimmed.starts_with("//") && !trimmed.starts_with("/*")
        })
        .collect();
    let missing_declarations: Vec<&str> = exported_names
        .iter()
        .map(String::as_str)
        .filter(|name| {
            !declaration_lines
                .iter()
                .any(|line| line.contains(&format!("{name}(")))
        })
        .collect();
    assert!(
        missing_declarations.is_empty(),
        "generated header is missing export declarations: {missing_declarations:?}"
    );

    let mut source_files: Vec<PathBuf> = fs::read_dir(crate_dir.join("c"))
        .expect("failed to read tests/capi/c")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("test_") && name.ends_with(".c"))
        })
        .collect();
    source_files.sort();
    assert!(!source_files.is_empty(), "no C API test sources found");

    for source_file in source_files {
        let output = source_file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("C test file has a UTF-8 stem")
            .trim_start_matches("test_")
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>();
        let output = format!("c_{output}_tests");
        cc::Build::new()
            .file(&source_file)
            .std("c11")
            .flag_if_supported("/experimental:c11atomics")
            .flag_if_supported("-Werror=incompatible-pointer-types")
            .flag_if_supported("-Werror=incompatible-function-pointer-types")
            .flag_if_supported("-Werror=implicit-function-declaration")
            .include(&include_dir)
            .compile(&output);
    }

    // Header compatibility regression checks: the generated public header must
    // compile as C11, C17 and C++17, and callback parameters must be complete
    // function pointer types rather than opaque `Option_*` structs.
    let header_check_c = crate_dir.join("c").join("header_check.c");
    for (std, output) in [("c11", "header_check_c11"), ("c17", "header_check_c17")] {
        cc::Build::new()
            .file(&header_check_c)
            .std(std)
            .flag_if_supported("-Wall")
            .flag_if_supported("-Wextra")
            .flag_if_supported("-Werror")
            .flag_if_supported("-Werror=incompatible-pointer-types")
            .flag_if_supported("-Werror=incompatible-function-pointer-types")
            .flag_if_supported("-Werror=implicit-function-declaration")
            .include(&include_dir)
            .compile(output);
    }
    cc::Build::new()
        .cpp(true)
        .file(crate_dir.join("c").join("header_check.cpp"))
        .std("c++17")
        .flag_if_supported("-Wall")
        .flag_if_supported("-Wextra")
        .flag_if_supported("-Werror")
        .flag_if_supported("-Werror=implicit-function-declaration")
        .include(&include_dir)
        .compile("header_check_cpp17");

    // Objective-C header compatibility check on Apple platforms (IMP-13).
    if target.contains("apple-darwin") || target.contains("apple-ios") {
        cc::Build::new()
            .file(crate_dir.join("c").join("header_check.m"))
            .flag("-x")
            .flag("objective-c")
            .flag_if_supported("-Wall")
            .flag_if_supported("-Wextra")
            .flag_if_supported("-Werror")
            .flag_if_supported("-Werror=incompatible-pointer-types")
            .flag_if_supported("-Werror=incompatible-function-pointer-types")
            .flag_if_supported("-Werror=implicit-function-declaration")
            .include(&include_dir)
            .compile("header_check_objc");
    }
}
