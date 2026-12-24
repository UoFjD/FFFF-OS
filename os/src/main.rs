//! FFFF-OS Rust `no_std` monolithic kernel entrypoint (M0 self-test + M1 general-purpose OS).

#![no_std]
#![no_main]

#[cfg(not(feature = "m0-selftest"))]
extern crate alloc;

mod arch;
mod bootinfo;
mod bsp;
mod drivers;
#[cfg(not(feature = "m0-selftest"))]
mod elf;
mod errno;
#[cfg(not(feature = "m0-selftest"))]
mod fs;
mod mm;
#[cfg(not(feature = "m0-selftest"))]
mod net;
#[cfg(feature = "m0-selftest")]
mod selftest;
#[cfg(not(feature = "m0-selftest"))]
mod shell;
#[cfg(not(feature = "m0-selftest"))]
mod shell_parse;
#[cfg(not(feature = "m0-selftest"))]
mod sync;
#[cfg(not(feature = "m0-selftest"))]
mod syscall;
#[cfg(not(feature = "m0-selftest"))]
mod task;
#[cfg(not(feature = "m0-selftest"))]
mod userptr;

use core::panic::PanicInfo;

use crate::arch::mcall_shutdown;
use crate::drivers::uart;
use crate::mm::sv39;

/// High-half S-mode entry jumped to from `_s_boot_entry` after bootstrap Sv39 is enabled.
#[no_mangle]
pub extern "C" fn kernel_main(
    hartid: usize,
    raw_boot_arg: u64,
    pmp_supported: usize,
    m_ctx_pa: u64,
) -> ! {
    arch::set_m_ctx_pa(m_ctx_pa);
    arch::write_scounteren(0x7);

    // Initialize early UART over the bootstrap linear direct map before parsing BootInfo.
    uart::init(bsp::UART_BASE);

    #[cfg(feature = "m0-selftest")]
    {
        kprintln!(
            "[M0] FFFF-OS kernel_main hart={} profile={} m_ctx_pa={:#x}",
            hartid,
            bsp::PROFILE,
            m_ctx_pa
        );
        let info = bootinfo::init(raw_boot_arg, pmp_supported != 0);
        if info.uart_base != bsp::UART_BASE {
            uart::init(info.uart_base);
        }
        let mut space = sv39::build_kernel_space(info);
        let ok = selftest::run_m0_suite(info, &mut space);
        mcall_shutdown(if ok { 0 } else { 1 });
    }

    #[cfg(not(feature = "m0-selftest"))]
    {
        kprintln!(
            "[M1] FFFF-OS kernel_main hart={} profile={} m_ctx_pa={:#x}",
            hartid,
            bsp::PROFILE,
            m_ctx_pa
        );
        kprintln!("[M1] build: id={}", env!("FFFF_BUILD_ID"));

        let info = bootinfo::init(raw_boot_arg, pmp_supported != 0);
        if info.uart_base != bsp::UART_BASE {
            uart::init(info.uart_base);
        }
        let pmp_str = if (info.flags & bootinfo::FLAG_PMP_SUPPORTED) != 0 {
            "enabled"
        } else {
            "skipped"
        };
        kprintln!(
            "[M1] bootinfo: platform={} ram={:#x}+{:#x} mtime_hz={} uart_irq={} pmp={}",
            info.platform_name(),
            info.ram_base,
            info.ram_size,
            info.mtime_hz,
            info.uart_irq,
            pmp_str
        );

        // 1. Initialize 512 MiB Buddy physical frame allocator & verify split/coalesce.
        let bstats = mm::buddy::init(info);
        assert!(
            mm::buddy::self_test(),
            "Buddy frame allocator self-test failed"
        );
        kprintln!(
            "[M1] buddy: ok total_pages={} reserved={} free={} ram_mib={}",
            bstats.total_pages,
            bstats.reserved_pages,
            bstats.free_pages,
            bstats.ram_size / (1024 * 1024)
        );

        // 2. Verify Kernel Slab/Heap `#[global_allocator]` (`alloc`).
        assert!(mm::heap::self_test(), "Kernel Slab/Heap self-test failed");
        kprintln!("[M1] heap: ok slab_classes=7");

        // 3. Build fine-grained Buddy-backed Sv39 kernel address space, audit A/D bits, activate.
        let space = sv39::build_kernel_space(info);
        let (leaves, ad_bad) = space.audit_ad_bits();
        assert!(ad_bad == 0 && leaves > 0, "Sv39 A/D invariant violation");
        space.activate();
        arch::fence_i();
        kprintln!(
            "[M1] sv39: ok satp={:#x} leaves={} ad_violations=0 high_half={:#x} phys_map={:#x}",
            arch::read_satp(),
            leaves,
            bsp::KERNEL_VA_BASE,
            bsp::PHYS_MAP_BASE
        );

        // 4. Initialize PLIC + UART RX IRQ + 4 ms preemptive timer tick.
        drivers::plic::init(info.plic_base, info.uart_irq);
        arch::trap::set_uart_irq(info.uart_irq);
        uart::enable_rx_irq();
        arch::set_sie_bits(arch::SIE_SEIE | arch::SIE_STIE);

        let slice_ticks = task::slice_ticks();
        arch::trap::start_periodic_timer(slice_ticks);
        kprintln!(
            "[M1] timer: ok slice_ms=4 slice_ticks={} uart_irq={}",
            slice_ticks,
            info.uart_irq
        );

        // 5. Mount in-memory RamOverlay at /rw (seeded with README + embedded user ELFs).
        let bin_count = fs::ram_overlay::init_and_mount();
        kprintln!(
            "[M1] vfs: ok mount=/rw backend=RamOverlay embedded_bins={}",
            bin_count
        );

        // 6. Probe network device (VirtIO-Net MMIO v2 on QEMU or Minisys ETH on FPGA).
        let net_up = net::init(info);
        if net_up {
            let ns = net::stats();
            kprintln!(
                "[M2] net: ok dev={} irq={} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ip={}.{}.{}.{} host={}.{}.{}.{}",
                ns.dev_name,
                ns.irq,
                ns.mac[0], ns.mac[1], ns.mac[2], ns.mac[3], ns.mac[4], ns.mac[5],
                ns.local_ip[0], ns.local_ip[1], ns.local_ip[2], ns.local_ip[3],
                ns.host_ip[0], ns.host_ip[1], ns.host_ip[2], ns.host_ip[3],
            );
        }

        // 7. Initialize preemptive scheduler, spawn netd (if NIC present) & serial shell, enter idle loop.
        task::init();
        if net_up {
            task::spawn_kernel("netd", net::netd_task_entry, 0).expect("failed to spawn netd task");
        }
        task::spawn_kernel("shell", shell::shell_task_entry, 0)
            .expect("failed to spawn shell task");
        task::run_idle_loop();
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    kprintln!("[S-PANIC] {}", info);
    mcall_shutdown(3);
}
