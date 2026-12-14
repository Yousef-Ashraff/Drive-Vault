use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app_icon.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_path = manifest_dir.join("assets").join("app.rc");
    let obj_path = out_dir.join("app_icon.o");

    if !rc_path.exists() {
        return;
    }

    // Try GNU windres (WinLibs MinGW-w64) first, then llvm-windres
    for tool in ["windres", "x86_64-w64-mingw32-windres", "llvm-windres"] {
        let status = Command::new(tool)
            .arg("-i")
            .arg(&rc_path)
            .arg("-o")
            .arg(&obj_path)
            .arg("-O")
            .arg("coff")
            .current_dir(manifest_dir.join("assets"))
            .status();
        if let Ok(s) = status {
            if s.success() && obj_path.exists() {
                println!("cargo:rustc-link-arg={}", obj_path.display());
                return;
            }
        }
    }
}
