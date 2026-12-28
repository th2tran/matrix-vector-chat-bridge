use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=vector-worker/Cargo.toml");
    println!("cargo:rerun-if-changed=vector-worker/Cargo.lock");
    println!("cargo:rerun-if-changed=vector-worker/src");
    println!("cargo:rerun-if-changed=src/protocol.rs");
    println!("cargo:rerun-if-changed=src/emoji.rs");

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let worker = root.join("vector-worker");
    let target_dir = worker.join("target");
    let profile = env::var("PROFILE").unwrap();
    let mut cargo = Command::new(env::var_os("CARGO").unwrap());
    cargo
        .arg("build")
        .arg("--locked")
        .arg("--manifest-path")
        .arg(worker.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target_dir);
    if profile == "release" {
        cargo.arg("--release");
    }
    let status = cargo.status().expect("failed to start Vector worker build");
    assert!(status.success(), "Vector worker build failed");

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let binary = format!("vector-bridge-worker{}", env::consts::EXE_SUFFIX);
    let dest = out
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "build"))
        .and_then(|path| path.parent())
        .expect("could not locate Cargo profile directory")
        .join(&binary);
    let staging = dest.with_extension(format!("tmp-{}", std::process::id()));
    fs::copy(target_dir.join(&profile).join(binary), &staging)
        .expect("failed to install Vector worker beside bridge binary");
    fs::rename(staging, dest).expect("failed to replace Vector worker");
}
