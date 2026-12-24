//! Native Rust/ASM/Freestanding-C AOT Runtime (`aot_runner`) for FFFF-OS M3.
//!
//! Loads `pie-meta.bin` from `/rw/factorio/aot/`, demand-maps `guest0..N.page.bin` at `0x1000_0000+`
//! and `pie-code.bin` at `0x4000_0000` via `SYS_VM_MAP_FILE`, resolves all 437 imports statically
//! (zero glibc / zero `dlsym`), and executes Factorio 2.1.24 Headless directly on FFFF-OS!

#![no_std]
#![no_main]
#![allow(static_mut_refs)]

extern crate alloc;

mod abi;
mod allocator;
mod format;
mod imports;
mod math;
mod net;
mod strings;
mod sync;
mod sys;
mod time;
mod vfs;

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::ptr;

use abi::{
    AotImage, AotState, PieMetaHeader, PieMetaImport, PieMetaLoad, AOT_CACHE_SLOTS, AOT_CODE_BASE,
    AOT_IMPORT_BASE, AOT_UNCACHED,
};
use allocator::{alloc_aligned, free_ptr};
use sys::{
    sys_close, sys_exit, sys_open, sys_read, sys_stat, sys_vm_map_file, sys_vm_mmap, sys_vm_stats,
    sys_vm_unmap, OsFileStat, VmMapFileReq, MAP_FILE_PRIVATE, O_RDONLY, PROT_EXEC, PROT_READ,
    PROT_WRITE,
};

const GUEST_STACK_SIZE: usize = 16 * 1024 * 1024; // 16 MiB lazy demand-paged guest stack

extern "C" {
    fn aot_enter(s: *mut AotState, host_target: *const u8);
    fn aot_helper(s: *mut AotState, word: u32, pc: u64);
}

/// Read by `aot/runtime/entry.S` on every `aot_enter`! Populated from `pie-meta.bin` at startup.
#[no_mangle]
pub static mut aot_cached_gprs: [u8; AOT_CACHE_SLOTS] = [AOT_UNCACHED; AOT_CACHE_SLOTS];

static mut AOT_IMAGE: AotImage = AotImage {
    lo: 0,
    count: 0,
    map_offset: 0,
    rx_size: 0,
    main: 0,
    init: 0,
    init_array: 0,
    init_count: 0,
    fini: 0,
    fini_array: 0,
    fini_count: 0,
    tls_addr: 0,
    tls_init: 0,
    tls_size: 0,
    tls_align: 0,
    phdr: 0,
    phnum: 0,
    import_count: 0,
    hot_bytes: 0,
};

static mut CODE_BASE: u64 = AOT_CODE_BASE;

pub fn get_image() -> AotImage {
    unsafe { AOT_IMAGE }
}

unsafe fn host_pc(s: *mut AotState, pc: u64) -> *const u8 {
    let img = AOT_IMAGE;
    let base = CODE_BASE;
    if pc >= base && pc - base < img.map_offset {
        return pc as *const u8;
    }
    let off = pc.wrapping_sub(img.lo);
    if (off & 3) != 0 || (off / 4) >= img.count {
        imports::fault_unmapped(s, pc);
        sys_exit(126);
    }
    let map = (base + img.map_offset) as *const u32;
    let rel = *map.add((off / 4) as usize) as u64;
    (base + rel) as *const u8
}

pub unsafe fn invoke(s: &mut AotState, pc: u64) {
    let img = AOT_IMAGE;
    if pc >= AOT_IMPORT_BASE && pc - AOT_IMPORT_BASE < img.import_count {
        imports::native_import_dispatch(s as *mut AotState, (pc - AOT_IMPORT_BASE) as usize);
        return;
    }
    s.x[30] = 0;
    let tl = sync::get_tl();
    let prior = tl.current;
    tl.current = s as *mut AotState;
    let target = host_pc(s as *mut AotState, pc);
    aot_enter(s as *mut AotState, target);
    tl.current = prior;
}

pub unsafe fn callback(pc: u64, a: u64, b: u64, c: u64) -> u64 {
    let tl = sync::get_tl();
    let parent = if !tl.current.is_null() {
        tl.current
    } else {
        tl.thread_root
    };
    if parent.is_null() {
        rprintln!("aot: callback without active guest state");
        sys_exit(126);
    }
    let mut guest = *parent;
    guest.x[0] = a;
    guest.x[1] = b;
    guest.x[2] = c;
    invoke(&mut guest, pc);
    guest.x[0]
}

pub unsafe fn init_guest_state(s: &mut AotState) {
    s.helper = Some(aot_helper);
    s.import = Some(imports::native_import_dispatch);
    s.fault = Some(imports::fault_unmapped);
    s.integer_imports = imports::INTEGER_IMPORTS.as_mut_ptr();
    s.audio_resample = ptr::null(); // Frozen v1.1 offset-872 zero slot

    // 16 MiB lazy demand-paged guest stack (only touched pages consume Buddy frames!)
    let stack = sys_vm_mmap(0, GUEST_STACK_SIZE, PROT_READ | PROT_WRITE);
    if stack < 0 {
        rprintln!("aot: failed to mmap 16 MiB guest stack: errno={}", stack);
        sys_exit(126);
    }
    s.x[31] = (stack as u64) + (GUEST_STACK_SIZE as u64) - 4096;

    // Guest AArch64 TLS block (tpidr_el0)
    let img = AOT_IMAGE;
    let align = (img.tls_align as usize).max(16);
    let total_tls = align + (img.tls_size as usize);
    let tls = alloc_aligned(total_tls, align);
    if tls.is_null() {
        rprintln!("aot: failed to allocate guest TLS ({} bytes)", total_tls);
        sys_exit(126);
    }
    ptr::write_bytes(tls, 0, total_tls);
    if img.tls_init > 0 {
        strings::aot_memcpy(
            tls.add(align),
            img.tls_addr as *const u8,
            img.tls_init as usize,
        );
    }
    s.tpidr = tls as u64;
}

pub unsafe fn cleanup_guest_state(s: &AotState) {
    let stack_base = s.x[31] + 4096 - (GUEST_STACK_SIZE as u64);
    let _ = sys_vm_unmap(stack_base, GUEST_STACK_SIZE);
    if s.tpidr != 0 {
        free_ptr(s.tpidr as *mut u8);
    }
}

fn read_file_bytes(path: &str) -> Result<Vec<u8>, isize> {
    let mut st = OsFileStat::default();
    let r = sys_stat(path, &mut st);
    if r < 0 {
        return Err(r);
    }
    let fd = sys_open(path, O_RDONLY, 0);
    if fd < 0 {
        return Err(fd);
    }
    let mut out = vec![0u8; st.size as usize];
    let mut off = 0usize;
    while off < out.len() {
        let chunk = (out.len() - off).min(65536);
        let n = sys_read(fd as i32, &mut out[off..off + chunk]);
        if n <= 0 {
            let _ = sys_close(fd as i32);
            return Err(if n < 0 { n } else { -5 });
        }
        off += n as usize;
    }
    let _ = sys_close(fd as i32);
    Ok(out)
}

unsafe fn run_main(argc: usize, argv: *const *const u8) -> i32 {
    sync::init_main_thread_local();
    vfs::init_stdio();

    // Parse optional `--aot-dir <dir>` prefix before guest args; default `/rw/factorio/aot`.
    let mut aot_dir = "/rw/factorio/aot";
    let mut guest_argv: Vec<*const u8> = Vec::new();
    let mut i = 1usize;
    while i < argc {
        let arg_p = *argv.add(i);
        if let Some(s) = vfs::cstr_to_str(arg_p) {
            if s == "--aot-dir" && i + 1 < argc {
                if let Some(d) = vfs::cstr_to_str(*argv.add(i + 1)) {
                    aot_dir = d;
                }
                i += 2;
                continue;
            }
        }
        break;
    }

    // Guest argv[0] = virtual executable path so Factorio locates `../../data` cleanly!
    static VIRTUAL_ARGV0: &[u8] = b"/rw/factorio/bin/arm64/factorio\0";
    guest_argv.push(VIRTUAL_ARGV0.as_ptr());
    while i < argc {
        guest_argv.push(*argv.add(i));
        i += 1;
    }
    let guest_argc = guest_argv.len();
    guest_argv.push(ptr::null());

    let meta_path = format!("{}/pie-meta.bin", aot_dir);
    let meta_bytes = match read_file_bytes(&meta_path) {
        Ok(b) => b,
        Err(e) => {
            rprintln!("[aot_runner] failed to read {}: errno={}", meta_path, e);
            return 126;
        }
    };
    if meta_bytes.len() < core::mem::size_of::<PieMetaHeader>() {
        rprintln!(
            "[aot_runner] truncated pie-meta.bin ({} bytes)",
            meta_bytes.len()
        );
        return 126;
    }
    let hdr = ptr::read_unaligned(meta_bytes.as_ptr() as *const PieMetaHeader);
    if &hdr.magic != b"AOTMETA1" || hdr.version != 1 {
        rprintln!("[aot_runner] invalid pie-meta.bin magic/version");
        return 126;
    }

    AOT_IMAGE = hdr.image;
    CODE_BASE = hdr.code_base;
    aot_cached_gprs = hdr.cached_gprs;

    rprintln!(
        "[aot_runner] loaded pie-meta.bin: loads={} imports={} rx={} MiB main={:#x}",
        hdr.load_count,
        hdr.import_count,
        hdr.image.rx_size / (1024 * 1024),
        hdr.image.main
    );

    // 1. Demand-map guest LOAD segments (guest0..N.page.bin) at exact page_vaddr via SYS_VM_MAP_FILE!
    for seg_idx in 0..(hdr.load_count as usize) {
        let off = (hdr.loads_offset as usize) + seg_idx * core::mem::size_of::<PieMetaLoad>();
        let seg = ptr::read_unaligned(meta_bytes.as_ptr().add(off) as *const PieMetaLoad);
        let seg_path = format!("{}/guest{}.page.bin", aot_dir, seg_idx);
        let writable = (seg.flags & 2) != 0; // PF_W
                                             // Guest segments are never executed as RV64 code; RO segments stay clean & evictable!
        let prot = if writable {
            PROT_READ | PROT_WRITE
        } else {
            PROT_READ
        };
        let map_len = (seg.page_offset as u64) + seg.memsz;
        let req = VmMapFileReq {
            va_hint: seg.page_vaddr,
            len: map_len,
            file_off: 0,
            file_bytes: seg.page_file_bytes,
            prot,
            flags: if writable { MAP_FILE_PRIVATE } else { 0 },
        };
        let mapped = sys_vm_map_file(&seg_path, &req);
        if mapped < 0 || (mapped as u64) != seg.page_vaddr {
            rprintln!(
                "[aot_runner] vm_map_file {} @ {:#x} failed: {}",
                seg_path,
                seg.page_vaddr,
                mapped
            );
            return 126;
        }
    }

    // 2. Demand-map AOT RV64 translated code (RX) + PC Map (R) at CODE_BASE (0x4000_0000)!
    let code_path = format!("{}/pie-code.bin", aot_dir);
    let code_req = VmMapFileReq {
        va_hint: hdr.code_base,
        len: hdr.image.rx_size,
        file_off: 0,
        file_bytes: hdr.image.rx_size,
        prot: PROT_READ | PROT_EXEC,
        flags: 0, // Clean immutable RX -> eligible for Clock reclamation under 512 MiB!
    };
    let code_va = sys_vm_map_file(&code_path, &code_req);
    if code_va < 0 || (code_va as u64) != hdr.code_base {
        rprintln!(
            "[aot_runner] vm_map_file {} @ {:#x} failed: {}",
            code_path,
            hdr.code_base,
            code_va
        );
        return 126;
    }

    // 3. Initialize C++ unwind descriptor & static 437-import binding table (patches 6 data slots!)
    imports::init_unwind(hdr.image.phdr, hdr.image.phnum);
    let str_base = hdr.strings_offset as usize;
    let mut parsed_imports: Vec<(u64, &str)> = Vec::with_capacity(hdr.import_count as usize);
    for idx in 0..(hdr.import_count as usize) {
        let ioff = (hdr.imports_offset as usize) + idx * core::mem::size_of::<PieMetaImport>();
        let imp = ptr::read_unaligned(meta_bytes.as_ptr().add(ioff) as *const PieMetaImport);
        let s_start = str_base + (imp.name_off as usize);
        let s_end = s_start + (imp.name_len as usize);
        let name = core::str::from_utf8(&meta_bytes[s_start..s_end]).unwrap_or("");
        parsed_imports.push((imp.slot, name));
    }
    if imports::build_static_bindings(&parsed_imports).is_err() {
        return 126;
    }

    let st_pre = sys_vm_stats();
    rprintln!(
        "[aot_runner] demand-mapped ready: free_frames={}/{} (before init_array)",
        st_pre.free_frames,
        st_pre.total_frames
    );

    // 4. Initialize main guest AotState, run .init / .init_array, then guest main()!
    let mut guest = AotState::zeroed();
    init_guest_state(&mut guest);
    sync::get_tl().thread_root = &mut guest as *mut AotState;

    let envp = imports::environ as u64;
    let ctors = hdr.image.init_array as *const u64;
    for k in 0..=(hdr.image.init_count as usize) {
        let pc = if k == 0 {
            hdr.image.init
        } else {
            *ctors.add(k - 1)
        };
        if pc == 0 {
            continue;
        }
        guest.x[0] = guest_argc as u64;
        guest.x[1] = guest_argv.as_ptr() as u64;
        guest.x[2] = envp;
        invoke(&mut guest, pc);
    }

    guest.x[0] = guest_argc as u64;
    guest.x[1] = guest_argv.as_ptr() as u64;
    guest.x[2] = envp;
    invoke(&mut guest, hdr.image.main);
    let result = guest.x[0] as i32;

    // 5. Run .fini_array / .fini and registered atexit callbacks
    let dtors = hdr.image.fini_array as *const u64;
    let mut k = hdr.image.fini_count as usize;
    while k > 0 {
        k -= 1;
        let pc = *dtors.add(k);
        if pc != 0 {
            invoke(&mut guest, pc);
        }
    }
    if hdr.image.fini != 0 {
        invoke(&mut guest, hdr.image.fini);
    }
    imports::run_atexit_and_flush();

    let st_post = sys_vm_stats();
    rprintln!(
        "[AOT-EXIT] code={} free_frames={}/{} file_faults={} reclaimed={} clean_resident={}",
        result,
        st_post.free_frames,
        st_post.total_frames,
        st_post.file_faults,
        st_post.reclaimed_file_pages,
        st_post.clean_file_pages
    );
    result
}

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn _start(argc: usize, argv: *const *const u8) -> ! {
    let code = unsafe { run_main(argc, argv) };
    sys_exit(code)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    rprintln!("[AOT-PANIC] {}", info);
    sys_exit(101)
}
