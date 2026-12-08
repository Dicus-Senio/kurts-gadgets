//! Build step: compiles res\kurtsgadgets.rc (icon, manifest, version info) with llvm-mingw's
//! windres and links the result into kurtsgadgets.exe.
//!
//! The version comes from Cargo.toml (Kurt, 2026-11-21: "I want to be able to know what
//! version is running different places"), passed in through a generated version.h.
//! Where llvm-mingw lives comes from KG_LLVM_MINGW in .cargo\config.toml (made from
//! .cargo\config.toml.example).
//!
//! History: until 1.3 this file wrote the version resource byte by byte, because the bare
//! Rust GNU toolchain had no resource compiler.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    for f in ["build.rs", "res/kurtsgadgets.rc", "res/kurtsgadgets.manifest", "res/icon/kurtsgadgets.ico"] {
        println!("cargo:rerun-if-changed={f}");
    }
    println!("cargo:rerun-if-env-changed=KG_LLVM_MINGW");

    let ver = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let n: Vec<u32> = ver.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    let part = |i: usize| n.get(i).copied().unwrap_or(0);
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let res = manifest_dir.join("res");
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    let mut header = format!(
        "#define KG_MAJOR {}\n#define KG_MINOR {}\n#define KG_PATCH {}\n#define KG_VERSION_STR \"{ver}\"\n",
        part(0),
        part(1),
        part(2)
    );
    if res.join("icon").join("kurtsgadgets.ico").exists() {
        header.push_str("#define KG_HAVE_ICON 1\n");
    }
    fs::write(out.join("version.h"), header).expect("write version.h");

    let mingw = env::var("KG_LLVM_MINGW")
        .expect("KG_LLVM_MINGW is not set: it names the llvm-mingw folder (copy .cargo\\config.toml.example to .cargo\\config.toml and edit it)");
    let windres = PathBuf::from(&mingw).join("bin").join("x86_64-w64-mingw32-windres.exe");
    assert!(windres.exists(), "llvm-mingw's windres not found at {}", windres.display());

    let obj = out.join("resources.o");
    let status = Command::new(&windres)
        .arg("-I")
        .arg(&out)
        .arg("-I")
        .arg(&res)
        .arg("-O")
        .arg("coff")
        .arg("-i")
        .arg(res.join("kurtsgadgets.rc"))
        .arg("-o")
        .arg(&obj)
        .status()
        .expect("run windres");
    assert!(status.success(), "windres failed on res\\kurtsgadgets.rc");
    println!("cargo:rustc-link-arg-bins={}", obj.display());
}
