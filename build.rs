use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn zig_target(target: &str) -> &str {
    match target {
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu",
        "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu",
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl",
        "x86_64-apple-darwin" => "x86_64-macos",
        "aarch64-apple-darwin" => "aarch64-macos",
        other => panic!("unsupported target for libghostty-vt build: {other}"),
    }
}

fn env_bool(name: &str) -> Option<bool> {
    match env::var(name) {
        Ok(value) => match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            other => panic!("invalid boolean value for {name}: {other}"),
        },
        Err(env::VarError::NotPresent) => None,
        Err(err) => panic!("failed to read {name}: {err}"),
    }
}

fn zig_command(manifest_dir: &std::path::Path, zig_version: &str) -> PathBuf {
    if let Ok(zig) = env::var("ZIG") {
        return PathBuf::from(zig);
    }

    let vendored_zig = manifest_dir.join(format!("vendor/zig-{zig_version}/zig"));
    if vendored_zig.exists() {
        return vendored_zig;
    }

    PathBuf::from("zig")
}

fn build_commit(manifest_dir: &std::path::Path) -> String {
    if let Ok(commit) = env::var("GMUX_BUILD_COMMIT") {
        return commit;
    }

    Command::new("git")
        .arg("rev-parse")
        .arg("HEAD")
        .current_dir(manifest_dir)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|commit| commit.trim().to_string())
        .filter(|commit| !commit.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt.vendor.json");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/build.zig");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/build.zig.zon");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/include");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/pkg");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/src");
    println!("cargo:rerun-if-changed=vendor/libghostty-vt/VERSION");
    println!("cargo:rerun-if-changed=vendor/zig-version");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_OPTIMIZE");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_SIMD");
    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_ZIG_SYSTEM_DIR");
    println!("cargo:rerun-if-env-changed=GMUX_BUILD_COMMIT");
    println!("cargo:rerun-if-env-changed=ZIG");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    println!(
        "cargo:rustc-env=GMUX_BUILD_COMMIT={}",
        build_commit(&manifest_dir)
    );
    let zig_version = fs::read_to_string(manifest_dir.join("vendor/zig-version"))
        .expect("failed to read vendor/zig-version")
        .trim()
        .to_string();
    let zig = zig_command(&manifest_dir, &zig_version);
    // Cargo reruns the build script every time when a watched path is missing.
    if zig.exists() {
        println!("cargo:rerun-if-changed={}", zig.display());
    }

    let vendored_dir = manifest_dir.join("vendor/libghostty-vt");
    let optimize = env::var("LIBGHOSTTY_VT_OPTIMIZE").unwrap_or_else(|_| "ReleaseFast".into());
    let simd = env_bool("LIBGHOSTTY_VT_SIMD").unwrap_or(true);
    let target = env::var("TARGET").expect("TARGET");
    let zig_target = zig_target(&target);
    let version_string = fs::read_to_string(vendored_dir.join("VERSION"))
        .expect("failed to read vendored libghostty-vt VERSION")
        .trim()
        .to_string();

    // A separate prefix per build keeps profiles, targets and optimize modes from linking
    // each other's library.
    let prefix = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("libghostty-vt");

    let mut command = Command::new(&zig);
    command
        .arg("build")
        .arg("-Demit-lib-vt")
        .arg(format!("-Doptimize={optimize}"))
        .arg(format!("-Dsimd={simd}"))
        .arg(format!("-Dtarget={zig_target}"))
        .arg(format!("-Dversion-string={version_string}"))
        .arg("-Demit-xcframework=false")
        .arg("--prefix")
        .arg(&prefix);
    if let Ok(system_dir) = env::var("LIBGHOSTTY_VT_ZIG_SYSTEM_DIR") {
        command.arg("--system").arg(system_dir);
    }

    let status = command
        .current_dir(&vendored_dir)
        .status()
        .unwrap_or_else(|err| {
            panic!(
                "failed to run {}: {err}. Run `just bootstrap-zig` to install Zig {zig_version}",
                zig.display()
            )
        });
    assert!(
        status.success(),
        "zig build for vendored libghostty-vt failed: {status} (it needs Zig {zig_version})"
    );

    let lib_dir = prefix.join("lib");
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    if target.contains("apple-darwin") {
        let static_lib = lib_dir.join("libghostty-vt.a");
        println!("cargo:rustc-link-arg={}", static_lib.display());
    } else {
        println!("cargo:rustc-link-lib=static=ghostty-vt");
        // Release binaries keep line tables for backtraces. Compressing them saves more than
        // half of the file, and the standard library can read them.
        if env::var("PROFILE").as_deref() == Ok("release") {
            println!("cargo:rustc-link-arg-bins=-Wl,--compress-debug-sections=zlib");
        }
    }
}
