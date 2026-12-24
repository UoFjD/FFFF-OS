use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn extract_const_hex(src: &str, name: &str) -> String {
    let prefix = format!("pub const {name}: u64 = ");
    for line in src.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            if let Some(val) = rest.strip_suffix(';') {
                return val.trim().to_string();
            }
        }
    }
    panic!("Failed to find `{prefix}...;` in generated bsp_gen.rs");
}

fn emit_embedded_user_bins(manifest_dir: &Path, out_dir: &Path) {
    println!("cargo:rerun-if-env-changed=FFFF_USER_BINS_DIR");
    let bins_dir = match env::var("FFFF_USER_BINS_DIR") {
        Ok(val) if !val.is_empty() => Some(PathBuf::from(val)),
        _ => {
            let default_dir = manifest_dir.join("../build/os/user");
            if default_dir.is_dir() {
                Some(default_dir)
            } else {
                None
            }
        }
    };

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    if let Some(dir) = bins_dir {
        println!("cargo:rerun-if-changed={}", dir.display());
        if let Ok(rd) = fs::read_dir(&dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("elf") {
                    if let Some(stem) = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_string())
                    {
                        let canon = fs::canonicalize(&p).unwrap_or(p);
                        println!("cargo:rerun-if-changed={}", canon.display());
                        entries.push((stem, canon));
                    }
                }
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut code = String::from("pub static EMBEDDED_USER_BINS: &[(&str, &[u8])] = &[\n");
    for (name, path) in entries {
        code.push_str(&format!(
            "    ({:?}, include_bytes!({:?})),\n",
            name,
            path.display().to_string()
        ));
    }
    code.push_str("];\n");
    fs::write(out_dir.join("embedded_user_bins.rs"), code)
        .expect("Failed to write OUT_DIR/embedded_user_bins.rs");
}

fn generate_abi_bindings(manifest_dir: &Path, out_dir: &Path) {
    let repo = manifest_dir.parent().unwrap_or(manifest_dir);
    let script = repo.join("tools/abi_gen.py");
    let abi_json = repo.join("abi/ffff_abi.json");
    println!("cargo:rerun-if-changed={}", abi_json.display());
    println!("cargo:rerun-if-changed={}", script.display());
    let python = env::var("PYTHON").unwrap_or_else(|_| "python3".to_string());
    let status = std::process::Command::new(&python)
        .arg("-B")
        .arg(&script)
        .arg("--out")
        .arg(out_dir)
        .current_dir(repo)
        .status()
        .unwrap_or_else(|e| panic!("failed to run {python} tools/abi_gen.py: {e}"));
    if !status.success() {
        panic!(
            "tools/abi_gen.py failed to generate ABI bindings into {}",
            out_dir.display()
        );
    }
    assert!(
        out_dir.join("ffff_abi.rs").is_file(),
        "generated ffff_abi.rs missing from OUT_DIR"
    );
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    generate_abi_bindings(&manifest_dir, &out_dir);

    // Build identity: prefer an explicit reproducible id, else the local git commit.
    let build_id = match env::var("FFFF_BUILD_ID") {
        Ok(v) if !v.is_empty() => v,
        _ => std::process::Command::new("git")
            .args(["rev-parse", "--short=12", "HEAD"])
            .current_dir(&manifest_dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string()),
    };
    println!("cargo:rustc-env=FFFF_BUILD_ID={}", build_id);
    println!("cargo:rerun-if-env-changed=FFFF_BUILD_ID");

    let gen_dir = match env::var("FFFF_GEN_DIR") {
        Ok(val) if !val.is_empty() => PathBuf::from(val),
        _ => manifest_dir.join("../build/gen/minisys_v1"),
    };

    let bsp_src_path = gen_dir.join("bsp_gen.rs");
    let linker_tpl_path = manifest_dir.join("linker.ld.in");

    println!("cargo:rerun-if-env-changed=FFFF_GEN_DIR");
    println!("cargo:rerun-if-changed={}", bsp_src_path.display());
    println!("cargo:rerun-if-changed={}", linker_tpl_path.display());

    if !bsp_src_path.is_file() {
        panic!(
            "Missing generated BSP file: {}\nRun `make gen` from the repository root first.",
            bsp_src_path.display()
        );
    }

    let bsp_src = fs::read_to_string(&bsp_src_path)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", bsp_src_path.display()));
    fs::write(out_dir.join("bsp_gen.rs"), &bsp_src).expect("Failed to write OUT_DIR/bsp_gen.rs");

    let ddr_base = extract_const_hex(&bsp_src, "DDR_BASE");
    let reset_vector = extract_const_hex(&bsp_src, "RESET_VECTOR");
    let bootinfo_pa = extract_const_hex(&bsp_src, "BOOTINFO_PA");

    let linker_tpl = fs::read_to_string(&linker_tpl_path)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", linker_tpl_path.display()));
    let linker_rendered = linker_tpl
        .replace("@DDR_BASE@", &ddr_base)
        .replace("@RESET_VECTOR@", &reset_vector)
        .replace("@BOOTINFO_PA@", &bootinfo_pa);

    let linker_out = out_dir.join("linker.ld");
    fs::write(&linker_out, linker_rendered).expect("Failed to write OUT_DIR/linker.ld");

    // Ensure cargo links with the generated linker script.
    let canonical = fs::canonicalize(&linker_out).unwrap_or(linker_out);
    assert!(Path::new(&canonical).is_file());
    println!("cargo:rustc-link-arg=-T{}", canonical.display());

    emit_embedded_user_bins(&manifest_dir, &out_dir);
}
