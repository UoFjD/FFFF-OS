use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo = manifest.join("../../..");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let script = repo.join("tools/abi_gen.py");
    let abi = repo.join("abi/ffff_abi.json");
    println!("cargo:rerun-if-changed={}", script.display());
    println!("cargo:rerun-if-changed={}", abi.display());
    let status = Command::new("python3")
        .arg("-B")
        .arg(&script)
        .arg("--out")
        .arg(&out)
        .current_dir(&repo)
        .status()
        .expect("failed to run tools/abi_gen.py");
    if !status.success() {
        panic!(
            "tools/abi_gen.py failed to generate host-test ABI into {}",
            out.display()
        );
    }
}
