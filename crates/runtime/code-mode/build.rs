use std::{env, fs, io, path::PathBuf, process::Command};

fn main() -> io::Result<()> {
    let wasm = env::var("TARGET").as_deref() == Ok("wasm32-unknown-unknown");
    if wasm && env::var_os("CARGO_FEATURE_LOCAL_CELLS").is_none() {
        return Ok(());
    }
    let builtins = !wasm || env::var_os("CARGO_FEATURE_LOCAL_CELLS_BUILTINS").is_some();
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("OUT_DIR"))?);
    let root = env::var_os("DEP_ZEMBED_ROOT").ok_or_else(|| io::Error::other("DEP_ZEMBED_ROOT"))?;
    let mut script = String::from("(() => {\n'use strict';\n");
    if !builtins {
        for file in ["utf8", "console"] {
            let path = PathBuf::from(&root).join(format!("src/lib/{file}.js"));
            script.push_str(&fs::read_to_string(path)?);
            script.push('\n');
        }
    }
    for file in ["values", "copy", "install", "journal", "start"] {
        script.push_str(&fs::read_to_string(format!("src/engine/image/{file}.js"))?);
        script.push('\n');
    }
    script.push_str("})();\n");
    let image = out.join("nanocode.js");
    fs::write(&image, script)?;
    let mut zig = Command::new("zig");
    zig.current_dir(&root).args([
        "build",
        "core",
        "-Dcore-interpreters=none",
        "-Dimage-contract=nanocode",
    ]);
    if builtins {
        zig.arg("-Dlib=node");
    }
    // Native builds defer Zembed's Intl until a cell first touches it: runtime.js holds the
    // polyfill's remaining constructors and Temporal, and native.js binds Zembed's native
    // formatter, which Zembed links when a script path ends in lib/intl/native.js. Wasm
    // builds leave Intl out, as djs's Wasm build does.
    if builtins && !wasm {
        fs::create_dir_all(out.join("lib/intl"))?;
        for file in ["runtime", "native"] {
            let path = PathBuf::from(&root).join(format!("src/lib/intl/{file}.js"));
            println!("cargo:rerun-if-changed={}", path.display());
            let source = fs::read_to_string(path)?;
            let path = out.join(format!("lib/intl/{file}.js"));
            fs::write(&path, format!("// Deferred initializer.\n{source}"))?;
            zig.arg(format!("-Dimage-script={}", path.display()));
        }
        let path = fs::canonicalize("src/engine/image/locales.js")?;
        zig.arg(format!("-Dimage-script={}", path.display()));
    }
    if wasm {
        zig.args([
            "-Dtarget=wasm32-freestanding",
            "-Dcore-cache-init",
            "-Dcore-host-blocks",
            "-Doptimize=ReleaseFast",
        ]);
    } else {
        zig.args(["-Dcpu=baseline", "-Doptimize=ReleaseSafe"]);
        let target = env::var("TARGET").map_err(io::Error::other)?;
        if env::var("HOST").map_err(io::Error::other)? != target {
            let zig_target = match target.as_str() {
                "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu",
                "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu",
                "x86_64-apple-darwin" => "x86_64-macos.11.0",
                "aarch64-apple-darwin" => "aarch64-macos.11.0",
                "x86_64-pc-windows-msvc" => "x86_64-windows-msvc",
                "aarch64-pc-windows-msvc" => "aarch64-windows-msvc",
                _ => {
                    return Err(io::Error::other(format!(
                        "no Zig target for Zembed's core on {target}"
                    )));
                }
            };
            zig.arg(format!("-Dtarget={zig_target}"));
        }
    }
    let status = zig
        .arg(format!("-Dimage-script={}", image.display()))
        .arg("--prefix")
        .arg(&out)
        .status()?;
    if !status.success() {
        return Err(io::Error::other("could not build Nanocode's zembed image"));
    }
    println!("cargo:rerun-if-changed=src/engine/image");
    for path in ["src", "build.zig", "include"] {
        println!("cargo:rerun-if-changed={}", PathBuf::from(&root).join(path).display());
    }
    println!(
        "cargo:rustc-link-search=native={}",
        out.join("lib").display()
    );
    println!("cargo:rustc-link-lib=static=zembedcore");
    Ok(())
}
