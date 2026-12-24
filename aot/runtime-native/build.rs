use std::env;
use std::path::PathBuf;
use std::process::Command;

fn run(cmd: &mut Command) {
    let status = cmd.status().expect("failed to spawn toolchain command");
    assert!(status.success(), "command failed: {:?}", cmd);
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let runtime_dir = manifest_dir.join("../runtime");
    let shim_dir = manifest_dir.join("c_shim");

    let rv_cross = env::var("RV_CROSS").unwrap_or_else(|_| "riscv64-buildroot-linux-gnu-".into());
    let gcc = format!("{}gcc", rv_cross);
    let ar = format!("{}ar", rv_cross);

    println!("cargo:rerun-if-changed=aot_runner.ld");
    println!("cargo:rerun-if-changed=../runtime/abi.h");
    println!("cargo:rerun-if-changed=../runtime/decode.h");
    println!("cargo:rerun-if-changed=../runtime/entry.S");
    println!("cargo:rerun-if-changed=../runtime/mem_zbb.h");
    println!("cargo:rerun-if-changed=../runtime/mem_zbb.c");
    println!("cargo:rerun-if-changed=../runtime/crypto.c");
    println!("cargo:rerun-if-changed=../runtime/helpers.c");
    println!("cargo:rerun-if-changed=c_shim/quad_math.c");
    println!("cargo:rerun-if-changed=c_shim/stdio.h");
    println!("cargo:rerun-if-changed=c_shim/stdlib.h");
    println!("cargo:rerun-if-changed=c_shim/string.h");
    println!("cargo:rerun-if-changed=c_shim/math.h");
    println!("cargo:rerun-if-changed=c_shim/signal.h");
    println!("cargo:rerun-if-changed=c_shim/time.h");
    println!("cargo:rerun-if-changed=c_shim/inttypes.h");

    // 1. entry.S (reused verbatim from aot/runtime/entry.S!)
    let entry_o = out_dir.join("entry.o");
    run(Command::new(&gcc).args([
        "-march=rv64gc_zba_zbb_zbs_zicond",
        "-mabi=lp64d",
        "-I",
        runtime_dir.to_str().unwrap(),
        "-c",
        runtime_dir.join("entry.S").to_str().unwrap(),
        "-o",
        entry_o.to_str().unwrap(),
    ]));

    // 2. mem_zbb.c (strict register preservation for translated register cache!)
    let mem_zbb_o = out_dir.join("mem_zbb.o");
    let mut mem_cmd = Command::new(&gcc);
    mem_cmd.args([
        "-std=c11",
        "-O3",
        "-ffreestanding",
        "-fno-stack-protector",
        "-march=rv64gc_zba_zbb_zbs_zicond",
        "-mabi=lp64d",
        "-mstrict-align",
        "-fno-tree-loop-distribute-patterns",
        "-I",
        runtime_dir.to_str().unwrap(),
    ]);
    for r in [
        5, 8, 9, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30,
    ] {
        mem_cmd.arg(format!("-ffixed-x{}", r));
    }
    mem_cmd.args([
        "-c",
        runtime_dir.join("mem_zbb.c").to_str().unwrap(),
        "-o",
        mem_zbb_o.to_str().unwrap(),
    ]);
    run(&mut mem_cmd);

    // 3. crypto.c (freestanding AES/SHA/PMULL/CRC32)
    let crypto_o = out_dir.join("crypto.o");
    run(Command::new(&gcc).args([
        "-std=c11",
        "-O3",
        "-ffreestanding",
        "-nostdinc",
        "-fno-stack-protector",
        "-march=rv64gc_zba_zbb_zbs_zicond",
        "-mabi=lp64d",
        "-isystem",
        shim_dir.to_str().unwrap(),
        "-I",
        runtime_dir.to_str().unwrap(),
        "-c",
        runtime_dir.join("crypto.c").to_str().unwrap(),
        "-o",
        crypto_o.to_str().unwrap(),
    ]));

    // 4. helpers.c (freestanding SIMD/FP/small-atomic helpers via thin c_shim)
    let helpers_o = out_dir.join("helpers.o");
    run(Command::new(&gcc).args([
        "-std=c11",
        "-O3",
        "-ffreestanding",
        "-nostdinc",
        "-fno-stack-protector",
        "-march=rv64gc_zba_zbb_zbs_zicond",
        "-mabi=lp64d",
        "-isystem",
        shim_dir.to_str().unwrap(),
        "-I",
        runtime_dir.to_str().unwrap(),
        "-c",
        runtime_dir.join("helpers.c").to_str().unwrap(),
        "-o",
        helpers_o.to_str().unwrap(),
    ]));

    // 5. quad_math.c (freestanding IEEE binary128 floorl/fmodl/strtold_l)
    let quad_o = out_dir.join("quad_math.o");
    run(Command::new(&gcc).args([
        "-std=c11",
        "-O3",
        "-ffreestanding",
        "-nostdinc",
        "-fno-stack-protector",
        "-march=rv64gc_zba_zbb_zbs_zicond",
        "-mabi=lp64d",
        "-isystem",
        shim_dir.to_str().unwrap(),
        "-I",
        runtime_dir.to_str().unwrap(),
        "-c",
        shim_dir.join("quad_math.c").to_str().unwrap(),
        "-o",
        quad_o.to_str().unwrap(),
    ]));

    let lib_a = out_dir.join("libaot_c_leaves.a");
    run(Command::new(&ar).args([
        "rcs",
        lib_a.to_str().unwrap(),
        entry_o.to_str().unwrap(),
        mem_zbb_o.to_str().unwrap(),
        crypto_o.to_str().unwrap(),
        helpers_o.to_str().unwrap(),
        quad_o.to_str().unwrap(),
    ]));

    // Locate compiler's freestanding libgcc.a (for RV64 binary128 tf soft-fp intrinsics).
    let libgcc_out = Command::new(&gcc)
        .args([
            "-march=rv64gc_zba_zbb_zbs_zicond",
            "-mabi=lp64d",
            "-print-libgcc-file-name",
        ])
        .output()
        .expect("failed to query libgcc path");
    assert!(libgcc_out.status.success());
    let libgcc_path = PathBuf::from(String::from_utf8(libgcc_out.stdout).unwrap().trim());
    let libgcc_dir = libgcc_path.parent().unwrap();

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-search=native={}", libgcc_dir.display());
    println!("cargo:rustc-link-lib=static=aot_c_leaves");
    println!("cargo:rustc-link-lib=static=gcc");
}
