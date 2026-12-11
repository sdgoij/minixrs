//! Boot binary crate.
//! Breaks circular dependency between kernel and arch-x86_64.
//!
//! The `kernel-boot` bin is feature-gated behind `x86` (like the
//! riscv64/aarch64 bins) so a plain host `cargo build` skips this no_main
//! kernel image; build it for the minix target via `just build-x86`
//! (`cargo xtask image mkboot` passes the `x86` feature) or directly with
//! `cargo build -p kernel-boot --features x86 --target x86_64-pc-minix`.

#![cfg_attr(not(test), no_std)]
#![cfg_attr(not(test), no_main)]

#[cfg(not(test))]
use core::panic::PanicInfo;

#[cfg(not(test))]
#[cfg(not(feature = "integration-tests"))]
use kernel_boot::boot_init;

#[cfg(not(test))]
use kernel_boot::print_memory_banner;
#[cfg(not(test))]
use kernel_boot::serial_write;
#[cfg(not(test))]
use kernel_boot::serial_write_u64_dec;

/// Dummy entry point to prevent --gc-sections from discarding all code.
/// The actual entry is through the multiboot trampoline which jumps
/// directly to kmain.
#[cfg(not(test))]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Never reached on the normal boot path (the trampoline jumps to `kmain`
    // directly); (0, 0) selects the conservative memory fallback.
    kmain_body(0, 0)
}

// Linker symbol: byte just past the end of the kernel binary
// (after the `.initramfs` section, page-aligned in minix-raw.ld).
#[cfg(not(test))]
unsafe extern "C" {
    static __kernel_end: u8;
}

/// Physical memory detection (x86_64).
///
/// The trampoline's identity map covers 0..32 GiB (32 × 512 × 2 MiB PD
/// entries), so detected memory is capped there. QEMU's multiboot loader
/// reports the size via `mem_upper` (KiB above 1 MiB) always, and an
/// E820-style map when the trampoline header requests it (flag bit 1, see
/// `trampoline.S`).
const IDENTITY_MAP_TOP: u64 = 0x8_0000_0000; // 32 GiB
/// Used when no valid multiboot info is available (e.g. tests or exotic
/// loaders): conservative 256 MiB, matching the historic default.
const FALLBACK_MEM_TOP: u64 = 0x1000_0000;
/// QEMU reserves a window near the top of a 1 GiB guest for ACPI tables,
/// PIIX4 PM registers and PCI config space. Only applied on the `mem_upper`
/// fallback path — the memory map already marks it reserved.
const FALLBACK_ACPI_CUT_START: u64 = 0x3FE0_0000;
const FALLBACK_ACPI_CUT_END: u64 = 0x3FF0_0000;
const MAX_MMAP_ENTRIES: usize = 32;

/// Detect usable RAM from the multiboot info and build the physical map.
/// Returns `(detected, top_of_ram, map)`: `detected` is the sum of the
/// available regions (the RAM the guest was given), `top` the highest
/// usable address; the map is never empty (it always contains at least the
/// fallback range so `init_allocator` can be called unconditionally).
fn build_memory_map(
    magic: u32,
    info_ptr: u32,
    kernel_end: u64,
) -> (u64, u64, arch_x86_64::alloc::PhysicalMemoryMap) {
    let mut mmap = arch_x86_64::alloc::PhysicalMemoryMap::new();
    let (detected, top, have_regions) =
        if magic == arch_x86_64::multiboot::MULTIBOOT_BOOTLOADER_MAGIC && info_ptr != 0 {
            // SAFETY: a compliant bootloader passes a valid multiboot info
            // structure in low (identity-mapped) memory.
            let info = unsafe { &*(info_ptr as *const arch_x86_64::multiboot::MultibootInfo) };
            let flags = unsafe { core::ptr::read_volatile(&info.flags) };
            if flags & arch_x86_64::multiboot::MULTIBOOT_INFO_MEM_MAP != 0 {
                let len = unsafe { core::ptr::read_volatile(&info.mmap_length) } as usize;
                let base = unsafe { core::ptr::read_volatile(&info.mmap_addr) } as u64;
                let mut entries = [arch_x86_64::multiboot::MultibootMmapEntry {
                    size: 0,
                    addr: 0,
                    len: 0,
                    typ: 0,
                }; MAX_MMAP_ENTRIES];
                let n = copy_mmap_entries(base, len, &mut entries);
                let (top, detected) = apply_mmap_entries(&entries[..n], kernel_end, &mut mmap);
                (detected, top, top != 0)
            } else if flags & arch_x86_64::multiboot::MULTIBOOT_INFO_MEMORY != 0 {
                let mem_upper = unsafe { core::ptr::read_volatile(&info.mem_upper) } as u64;
                let top = mem_upper_top(mem_upper);
                if kernel_end < top {
                    mmap.add(kernel_end, top);
                }
                // Without the map we don't know the reserved holes; fall back
                // to the known QEMU 1 GiB window.
                mmap.cut(FALLBACK_ACPI_CUT_START, FALLBACK_ACPI_CUT_END);
                (top, top, true)
            } else {
                (FALLBACK_MEM_TOP, FALLBACK_MEM_TOP, false)
            }
        } else {
            (FALLBACK_MEM_TOP, FALLBACK_MEM_TOP, false)
        };
    if !have_regions && kernel_end < top {
        mmap.add(kernel_end, top);
    }
    (detected, top, mmap)
}

/// Top of RAM from the multiboot `mem_upper` field (KiB above 1 MiB), capped
/// at the identity-map limit.
fn mem_upper_top(mem_upper: u64) -> u64 {
    mem_upper
        .saturating_add(1024)
        .saturating_mul(1024)
        .min(IDENTITY_MAP_TOP)
}

/// Copy the bootloader's mmap entries into a fixed buffer (volatile reads
/// from low physical memory). Returns the entry count.
///
/// The multiboot spec packs each entry as `size, base_low, base_high,
/// len_low, len_high, type` (six u32s); `MultibootMmapEntry` is the parsed
/// form, so the raw fields are read here.
fn copy_mmap_entries(
    base: u64,
    len: usize,
    out: &mut [arch_x86_64::multiboot::MultibootMmapEntry],
) -> usize {
    let mut cur = base;
    let limit = base + len as u64;
    let mut n = 0;
    while cur + 4 <= limit && n < out.len() {
        // SAFETY: `cur` stays within the bootloader's mmap region in low
        // identity-mapped memory.
        let p = cur as *const u8;
        let size = unsafe { core::ptr::read_volatile(p as *const u32) };
        if size < 20 {
            break; // malformed entry
        }
        if cur + 4 + size as u64 > limit {
            break;
        }
        let read32 = |off: usize| unsafe { core::ptr::read_volatile(p.add(off) as *const u32) };
        let base_low = read32(4) as u64;
        let base_high = read32(8) as u64;
        let len_low = read32(12) as u64;
        let len_high = read32(16) as u64;
        out[n] = arch_x86_64::multiboot::MultibootMmapEntry {
            size,
            addr: (base_high << 32) | base_low,
            len: (len_high << 32) | len_low,
            typ: read32(20),
        };
        n += 1;
        // `size` counts the fields after `size` itself.
        cur += 4 + size as u64;
    }
    n
}

/// Add available mmap entries (intersected with `[kernel_end, cap)`) to the
/// map and return the highest usable address and the detected RAM total (the
/// sum of the available region spans, capped at the identity map).
fn apply_mmap_entries(
    entries: &[arch_x86_64::multiboot::MultibootMmapEntry],
    kernel_end: u64,
    mmap: &mut arch_x86_64::alloc::PhysicalMemoryMap,
) -> (u64, u64) {
    let mut top = 0;
    let mut detected = 0;
    for e in entries {
        if e.typ != arch_x86_64::multiboot::MULTIBOOT_MEMORY_AVAILABLE {
            continue;
        }
        let end = e.addr.saturating_add(e.len).min(IDENTITY_MAP_TOP);
        if end > e.addr {
            detected += end - e.addr;
        }
        let start = e.addr.max(kernel_end);
        if start < end {
            mmap.add(start, end);
            top = top.max(end);
        }
    }
    (top, detected)
}

/// Asm entry point: adjust RSP by 8 for the jmp-entry ABI mismatch. The
/// trampoline passes the multiboot magic in EDI and the info pointer in ESI;
/// both flow through unchanged into `kmain_body`'s arguments.
#[cfg(not(test))]
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn kmain() -> ! {
    core::arch::naked_asm!("sub rsp, 8", "jmp kmain_body",);
}

/// Schedule-IPI handler body for the x86 local APIC.
///
/// Runs on the CPU that took the IPI with GS already pointing at that CPU's
/// per-CPU record, so `smp_ipi_alive` credits the right logical CPU. It records
/// the IPI for the scheduler increment and always EOIs the LAPIC: the IPI came
/// from the LAPIC, so the 8259 EOI inside `eoi()` would not acknowledge it.
#[cfg(all(not(test), target_os = "minix", target_arch = "x86_64"))]
unsafe extern "C" fn sched_ipi_c_handler() {
    // The IPI arrives with interrupts off. Hold the BKL across the accounting
    // and EOI so the scheduler state it touches is serialized on every CPU.
    // This handler always returns, so enter here and exit before returning.
    unsafe { arch_x86_64::hal::bkl_enter() };
    kernel::smp::smp_ipi_alive();
    // SAFETY: called from the LAPIC schedule-IPI handler in ring 0.
    unsafe { arch_x86_64::apic::eoi_lapic() };
    unsafe { arch_x86_64::hal::bkl_exit() };
}

/// TLB-shootdown handler body for the x86 local APIC.
///
/// Runs on the CPU that took the IPI with GS already pointing at that CPU's
/// per-CPU record. It credits this CPU's acknowledgement, flushes the local TLB
/// and EOIs the LAPIC. It deliberately does not take the BKL: the sender may be
/// holding it while it waits for this ack, so a handler that blocked on the BKL
/// would deadlock the shootdown.
#[cfg(all(not(test), target_os = "minix", target_arch = "x86_64"))]
unsafe extern "C" fn tlb_ipi_c_handler() {
    let cpu = kernel::hal::current_cpu_id();
    // SAFETY: called from the LAPIC TLB-IPI handler in ring 0; reloading the
    // current CR3 flushes this CPU's non-global TLB entries.
    //
    // Flush before crediting the ack: the sender may reuse the unmapped frame
    // as soon as it sees the count advance, so the local TLB must already be
    // invalidated by then.
    unsafe { arch_x86_64::asm::tlb_flush() };
    kernel::smp::smp_tlb_ack(cpu);
    // SAFETY: the IPI came from the LAPIC, so acknowledge it there.
    unsafe { arch_x86_64::apic::eoi_lapic() };
}

/// Poll `smp_ipi_alive_count(cpu)` until the AP has taken the schedule IPI or
/// the spin budget runs out. Bounded so a CPU that never acknowledges fails the
/// gate instead of hanging the boot.
#[cfg(all(not(test), target_os = "minix", target_arch = "x86_64"))]
fn wait_ipi_alive(cpu: u32) -> bool {
    // A few hundred million `pause` iterations: long enough for an AP still in
    // its bring-up tail, short enough that a dead AP fails quickly.
    const SPIN_LIMIT: u32 = 200_000_000;
    for _ in 0..SPIN_LIMIT {
        if kernel::smp::smp_ipi_alive_count(cpu) >= 1 {
            return true;
        }
        core::hint::spin_loop();
    }
    kernel::smp::smp_ipi_alive_count(cpu) >= 1
}

/// Kernel main entry point.
#[cfg(not(test))]
#[unsafe(no_mangle)]
pub extern "C" fn kmain_body(magic: u32, info_ptr: u32) -> ! {
    // Enable SSE (required by compiler_builtins memset/memcpy which use
    // SSE instructions like movdqa). CR4.OSFXSR = bit 9, OSXMMEXCPT = bit 10.
    unsafe {
        let cr4 = arch_x86_64::asm::read_cr4();
        arch_x86_64::asm::write_cr4(cr4 | (1 << 9) | (1 << 10));
    }

    // Initialize subsystems
    kernel::init();

    // Initialize basic userspace syscall handlers
    unsafe {
        kernel::syscall::init_basic_syscalls();
    }

    #[cfg(feature = "boot-test")]
    unsafe {
        // Register the boot-complete syscall (60) that VFS calls after
        // mount_root succeeds.  The handler runs verification tests.
        kernel::syscall::register_basic_syscall(60, kernel_boot::boot_test_syscall_handler);
    }

    fn dma_alloc(pages: usize) -> Option<(*mut u8, u64)> {
        let alloc = arch_x86_64::alloc::global_allocator();
        if alloc.is_null() {
            return None;
        }
        let phys = unsafe { (*alloc).alloc_contig(pages) }?;
        Some((phys as *mut u8, phys))
    }
    fn dma_free(virt: *mut u8, pages: usize) {
        let alloc = arch_x86_64::alloc::global_allocator();
        if alloc.is_null() {
            return;
        }
        unsafe { (*alloc).free_contig(virt as u64, pages) };
    }
    unsafe {
        drivers::storage::dma::register_allocator(dma_alloc, dma_free);
    }

    // Initialize serial FIRST before any serial_write calls.
    init_serial();

    // Initialize the physical memory allocator.
    serial_write("initializing allocator...\n");
    {
        // Use the linker-provided __kernel_end symbol to compute where the
        // kernel binary ends in physical memory. This is page-aligned in
        // minix-raw.ld (ALIGN(4096) after .initramfs).
        let kernel_end = core::ptr::addr_of!(__kernel_end) as u64;

        // Everything BELOW kernel_end is occupied and must stay out of the
        // free pool:
        //
        //   0x000000 - 0x09FFFF   Conventional (640 KB) — may contain
        //                          real-mode IVT/BDA/EBDA from SeaBIOS
        //   0x0A0000 - 0x0FFFFF   Reserved (VGA, BIOS, option ROMs)
        //   0x100000 - 0x10XXXX   32-bit trampoline (linked at 0x100000).
        //                          Its .bss holds the ACTIVE identity-
        //                          mapped page tables (PML4/PDP/PD at
        //                          ~0x101000) that CR3 still points to.
        //                          Overwriting these causes a triple fault.
        //   0x200000 - kernel_end  Kernel binary (loaded by -device loader).
        //
        // The free pool starts at kernel_end (after all occupied ranges).

        // Detect physical memory from the multiboot info (QEMU provides
        // mem_upper + an E820-style map; the trampoline passes the pointer
        // through kmain). The identity map covers 0..32 GiB, so anything the
        // bootloader reports above that is capped away.
        let (detected, _mem_top, mmap) = build_memory_map(magic, info_ptr, kernel_end);
        arch_x86_64::alloc::init_allocator(&mmap);

        // Report both the guest-detected RAM total and the usable
        // (allocatable) amount. A 4 GiB guest splits into a sub-4 GiB region
        // plus a high region above the PCI hole, so the highest region end
        // reads ~5 GiB while usable RAM is ~4 GiB; `detected` sums the
        // available regions instead of the region end.
        print_memory_banner(detected, mmap.total_available());

        // `kernel::vm`'s own bitmap is deliberately NOT initialised here. It is
        // not what kernel call 62 allocates from (`do_vm_paging_handler` uses
        // `hal::alloc_phys_contig`, as does every other frame user), and giving it
        // the whole `[kernel_end, mem_top)` range meant two live allocators owned
        // the same RAM: either could hand out a frame the other had already given
        // to a page table or a process (`KNOWN_ISSUES` item 18). The only user is
        // the in-kernel test suite, which carves itself a reserved chunk through
        // `test_runner::init_vm_allocator`.
    }
    serial_write("allocator ready\n");

    // The physmap goes in as soon as the allocator can hand out the page it needs on this arch, and
    // before anything walks a page table: the walk helpers reach every table through the window
    // (`.notes/physmap.md` D4). Paging itself is already on — the trampoline enabled it.
    unsafe {
        kernel_boot::boot_init::install_physmap_in_boot_tables();
    }

    // Print banner via serial
    serial_write("Hello MINIX!\n");

    // Initialize the PIT timer interrupt.
    unsafe {
        // 1. Remap the PIC to avoid overlap with CPU exceptions.
        arch_x86_64::apic::remap_pic(
            arch_x86_64::interrupt::PIC_MASTER_BASE,
            arch_x86_64::interrupt::PIC_SLAVE_BASE,
        );

        // 2. Mask timer IRQ — SeaBIOS may leave IRQ0 unmasked.
        arch_x86_64::apic::mask_timer_irq();

        // 3. Register the timer ISR handler and install the IDT entry
        //    BEFORE programming the PIT, to avoid a window where a timer
        //    interrupt hits a null handler (init_idt sets all entries to
        //    handler=0, which would jump to address 0 on interrupt).
        unsafe extern "C" fn timer_callback() {
            unsafe {
                // Save the interrupted process's FPU/SIMD state before `timer_int_handler` (and
                // everything below it) runs: nothing else preserves it, and this is the first Rust
                // reached on the timer path.
                kernel::fpu::save(
                    arch_x86_64::cpulocals::get_cpulocal_proc_ptr() as *mut kernel::proc::Proc
                );
                kernel::clock::timer_int_handler();
                // Drain the UART on every BSP tick (matching AArch64's
                // el1_irq_handler_c, which polls the UART on every IRQ) so
                // piped bursts are captured even when the shell is busy and
                // no serial IRQ is pending. Only the BSP owns the console
                // consumer: an AP tick draining the same FIFO would race it.
                if arch_x86_64::apic::apic_is_bsp() {
                    drain_uart_input();
                }
            }
        }
        arch_x86_64::apic::set_timer_isr_handler(timer_callback);

        #[cfg(target_os = "minix")]
        {
            let handler_addr = arch_x86_64::apic::timer_isr_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(
                arch_x86_64::interrupt::VECTOR_TIMER as usize,
                handler_addr,
                0, // IST
                0, // DPL (kernel only)
            );
        }

        // 4. Program the PIT at 100 Hz, mode 3 (square wave).
        //    The timer is still masked at the PIC; it will be unmasked
        //    just before the scheduler starts (after enqueuing).
        arch_x86_64::apic::init_pit(100);

        // 5. Timer IRQ is unmasked just before the scheduler starts,
        //    after all boot processes are initialized and running.

        // 6. Configure COM1 for interrupt-driven input.
        // C callback called on every serial interrupt.
        unsafe extern "C" fn serial_callback() {
            unsafe {
                kernel::fpu::save(
                    arch_x86_64::cpulocals::get_cpulocal_proc_ptr() as *mut kernel::proc::Proc
                );
                drain_uart_input();
            }
        }
        arch_x86_64::apic::set_serial_isr_handler(serial_callback);

        // 7. Install the serial ISR in the IDT (IRQ 4 → vector 0x24).
        #[cfg(target_os = "minix")]
        {
            let serial_handler_addr = arch_x86_64::apic::serial_isr_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(
                arch_x86_64::interrupt::irq_vector(4) as usize,
                serial_handler_addr,
                0, // IST
                0, // DPL (kernel only)
            );
        }

        // 8. Enable COM1 receive interrupts and unmask IRQ 4.
        // The serial ISR is a context-switch point like the timer: in
        // user mode it saves the interrupted context and restores the
        // next runnable process; in kernel mode it returns via ret.
        arch_x86_64::apic::enable_com1_interrupts();
        arch_x86_64::apic::unmask_serial_irq();

        // 8b. PS/2 keyboard (IRQ 1). The input server registers an IRQ
        // hook via SYS_IRQCTL and is notified on every key event; the PIC
        // line is unmasked here (before any keypress can be injected) and
        // the ISR is a context-switch point like the serial one.
        unsafe extern "C" fn kbd_callback() {
            unsafe {
                // First Rust on this IRQ's path: keep the preempted process's vector registers.
                kernel::fpu::save(
                    arch_x86_64::cpulocals::get_cpulocal_proc_ptr() as *mut kernel::proc::Proc
                );
                kernel::interrupt::irq_handle(1)
            };
        }
        arch_x86_64::apic::set_kbd_isr_handler(kbd_callback);
        #[cfg(target_os = "minix")]
        {
            let kbd_handler_addr = arch_x86_64::apic::kbd_isr_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(
                arch_x86_64::interrupt::irq_vector(1) as usize,
                kbd_handler_addr,
                0, // IST
                0, // DPL (kernel only)
            );
        }
        arch_x86_64::apic::unmask_kbd_irq();

        // 8c. PS/2 mouse (IRQ 12). Same shape as the keyboard: the input
        // server registers an IRQ hook via SYS_IRQCTL and is notified on
        // mouse packets; the slave-PIC line is unmasked here.
        unsafe extern "C" fn mouse_callback() {
            unsafe {
                kernel::fpu::save(
                    arch_x86_64::cpulocals::get_cpulocal_proc_ptr() as *mut kernel::proc::Proc
                );
                kernel::interrupt::irq_handle(12)
            };
        }
        arch_x86_64::apic::set_mouse_isr_handler(mouse_callback);
        #[cfg(target_os = "minix")]
        {
            let mouse_handler_addr = arch_x86_64::apic::mouse_isr_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(
                arch_x86_64::interrupt::irq_vector(12) as usize,
                mouse_handler_addr,
                0, // IST
                0, // DPL (kernel only)
            );
        }
        arch_x86_64::apic::unmask_mouse_irq();
    }

    // 9. Initialize the wall clock: read the CMOS RTC and store the
    // boot time (seconds since epoch) so PM's CLOCK_GETTIME/GETTIMEOFDAY
    // return real wall-clock time instead of the epoch. QEMU defaults to
    // `-rtc base=utc`, so the RTC time is treated as UTC. Also record the
    // actual tick rate — the PIT above was programmed at 100 Hz, while
    // SYSTEM_HZ defaults to 60, which would make tick-based time run fast.
    unsafe {
        if let Ok(rtc_time) = drivers::clock::rtc::rtc_get_time() {
            kernel::clock::set_boottime(rtc_time.to_epoch());
        }
        kernel::clock::set_system_hz(100);
    }

    #[cfg(feature = "integration-tests")]
    {
        serial_write("Running integration tests...\n");
        // This never returns — calls qemu_exit_success/failure
        kernel_boot::test_runner::run_integration_tests();
    }

    #[cfg(not(feature = "integration-tests"))]
    {
        serial_write("  initializing boot processes...\n");

        unsafe {
            kernel::table::proc_init();
            kernel::system::system_init();
            kernel::ipc::register_ipc_syscalls();

            // Set CPU frequency so clock::ms_2_cpu_time works for all
            // processes (including child processes created via fork).
            // Without this, cpu_get_freq(0) returns 0, ms_2_cpu_time
            // returns 0, and every SYS_SCHEDULE gives forked children
            // p_cpu_time_left = 0. That causes the first timer tick to
            // call proc_no_time → notify_scheduler → RTS_NO_QUANTUM,
            // and the child hangs forever because the SCHED server
            // has no message loop to handle SCHEDULING_NO_QUANTUM.
            kernel::glo::cpu_set_freq(0, 2_500_000_000);
        }

        // Boot processes in startup order: (path, proc_nr). The list is
        // shared across arches in kernel_boot::boot_procs(); VFS must come
        // before MFS so VFS's SENDREC is queued and processed when MFS
        // later runs.
        let boot_cfg = boot_init::BootProcessConfig {
            procs: kernel_boot::boot_procs(),
            map_low_gb_dev_user: false,
            map_virtio_bars: true, // x86: identity-map virtio PCI BARs
            map_virtio_mmio: false,
        };

        let first_proc = unsafe { boot_init::load_and_prepare_all(&boot_cfg) };

        #[cfg(target_os = "minix")]
        unsafe {
            arch_x86_64::asm::syscall_abi::set_syscall_handler(syscall_handler_c);
            let entry = arch_x86_64::asm::syscall_abi::syscall_entry as *const () as u64;
            arch_x86_64::arch_syscall::setup_syscall_msrs(entry);
            arch_x86_64::cpulocals::init_cpulocals();
            kernel::panic::mark_cpulocals_ready();
            // Set up TSS and GDT for ring-3 interrupts and exception handlers.
            arch_x86_64::init_tss_for_boot();

            // Register the Proc.p_tls offset so restore() loads each thread's
            // FS base (TLS thread pointer) on context switch.
            arch_x86_64::asm::set_tls_fs_base_offset(core::mem::offset_of!(
                kernel::proc::Proc,
                p_tls
            ) as u64);

            // Register `Proc.p_seg.fpu_state`'s offset so `restore` reloads each process's
            // FPU/SIMD state on the way back to user mode (see `kernel::fpu`).
            arch_x86_64::asm::set_fpu_state_offset(kernel::fpu::state_offset() as u64);

            // Install exception handlers: page fault, GPF, double fault.
            // These use IST stacks for reliability. #UD/#DB get plain
            // entries that print and halt — without them init_idt leaves
            // the vectors at offset 0, so the CPU vectors to address 0.
            let pf_entry = arch_x86_64::asm::exception_page_fault_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(14, pf_entry, 1, 0);
            let gpf_entry = arch_x86_64::asm::exception_gpf_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(13, gpf_entry, 0, 0);
            let df_entry = arch_x86_64::asm::exception_double_fault_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(8, df_entry, 2, 0);
            let ud_entry = arch_x86_64::asm::exception_ud_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(6, ud_entry, 0, 0);
            let db_entry = arch_x86_64::asm::exception_db_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(1, db_entry, 0, 0);

            // The local APIC is enabled for INIT/SIPI, so an accidental IPI
            // (0xF1-0xF3) or the spurious vector (0xFF) can be delivered.
            // Vector 0xF1 is the real schedule IPI and 0xF3 is the real TLB
            // shootdown: register each handler body and install the
            // swapgs-aware entry. The halt vector and the spurious vector still
            // point at a no-op `iretq` so an uninitialised entry cannot send the
            // CPU to address 0.
            //
            // SAFETY: ring 0, before any AP is started, with the LAPIC up for
            // IPI delivery; the handlers are the kernel's own C bodies.
            arch_x86_64::apic::set_sched_ipi_handler(sched_ipi_c_handler);
            let sched_entry = arch_x86_64::apic::sched_ipi_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(
                arch_x86_64::apic::IPI_VECTOR_SCHED as usize,
                sched_entry,
                0,
                0,
            );
            arch_x86_64::apic::set_tlb_ipi_handler(tlb_ipi_c_handler);
            let tlb_entry = arch_x86_64::apic::tlb_ipi_entry as *const () as u64;
            (*arch_x86_64::idt::IDT.get()).set_handler(
                arch_x86_64::apic::IPI_VECTOR_TLB as usize,
                tlb_entry,
                0,
                0,
            );
            let ipi_noop = arch_x86_64::asm::ipi_noop_entry as *const () as u64;
            for vector in [arch_x86_64::apic::IPI_VECTOR_HALT, 0xFF] {
                (*arch_x86_64::idt::IDT.get()).set_handler(vector as usize, ipi_noop, 0, 0);
            }
        }

        // Bring up any application processors the firmware advertised. The
        // local APIC is enabled for IPI/INIT/SIPI only; the PIC still delivers
        // the timer and serial IRQs, so `APIC_ENABLED` stays false. Any failure
        // falls back to running on the BSP alone rather than hanging.
        #[cfg(all(target_os = "minix", target_arch = "x86_64"))]
        {
            let cap = arch_x86_64::cpulocals::MAX_CPUS.min(kernel::smp::CONFIG_MAX_CPUS);
            let mut hw_ids = [0u32; 32];
            let mut ncpus: u32 = 1;

            if unsafe { arch_x86_64::apic::enable_local_apic_for_ipi() } {
                let bsp_hw = unsafe { arch_x86_64::apic::apic_id() };
                hw_ids[0] = bsp_hw;
                let mut extras = 0usize;
                if let Some(topo) = unsafe { arch_x86_64::acpi::discover() } {
                    for entry in topo.cpus.iter().take(topo.cpu_count) {
                        if entry.apic_id == bsp_hw {
                            continue;
                        }
                        if 1 + extras >= cap || 1 + extras >= hw_ids.len() {
                            break;
                        }
                        hw_ids[1 + extras] = entry.apic_id;
                        extras += 1;
                    }
                }
                if extras == 0 {
                    serial_write("SMP: ACPI advertised no additional CPUs; running uniprocessor\n");
                } else {
                    ncpus = (1 + extras) as u32;
                }
            } else {
                serial_write("SMP: local APIC unavailable; running uniprocessor\n");
            }

            serial_write("SMP: discovered ");
            serial_write_u64_dec(ncpus as u64);
            serial_write(" CPUs\n");

            if unsafe { kernel::smp::smp_init_with(ncpus, 0) }.is_err() {
                serial_write("SMP: init failed; running uniprocessor\n");
                ncpus = 1;
                if unsafe { kernel::smp::smp_init_with(1, 0) }.is_err() {
                    serial_write("SMP: uniprocessor init failed\n");
                }
            }

            // Publish each logical CPU's APIC id so the generic `smp_schedule`
            // can address it without re-deriving the mapping.
            for cpu in 0..ncpus {
                let addr = hw_ids.get(cpu as usize).copied().unwrap_or(0);
                kernel::smp::set_hw_id(cpu, addr);
            }

            // Calibrate the LAPIC timer once on the BSP against PIT channel 2 and
            // share the periodic count so every AP programs the same period. The
            // LAPIC is enabled for IPI delivery and the PIT is initialised, so the
            // reference interval completes here. A zero count means calibration
            // failed: the APs then keep their timer masked instead of arming a bad
            // one, so a failed calibration degrades to today's behavior rather
            // than breaking the boot.
            let lapic_count = unsafe { arch_x86_64::apic::calibrate_lapic_timer(100) };
            arch_x86_64::apic::set_lapic_periodic_count(lapic_count);
            if lapic_count != 0 {
                serial_write("SMP: lapic timer ");
                serial_write_u64_dec(lapic_count as u64);
                serial_write("\n");
            } else {
                serial_write("SMP: lapic calibration failed; AP timers disabled\n");
            }

            let online = kernel_boot::ap_trampoline::start_aps(ncpus, &hw_ids);

            serial_write("SMP: ");
            serial_write_u64_dec(online as u64);
            serial_write("/");
            serial_write_u64_dec(ncpus as u64);
            serial_write(" CPUs online\n");
            if online != ncpus {
                serial_write("SMP: WARNING: not all CPUs came online; continuing on the BSP\n");
            }

            // Send one schedule IPI to every AP that came online and wait for
            // each to take it. This proves the swapgs-aware entry, the handler
            // registration and the LAPIC EOI path work before the scheduler
            // increment puts real work behind the vector.
            let started = online.saturating_sub(1);
            let mut acked = 0u32;
            for cpu in 1..ncpus {
                if !kernel::smp::cpu_is_ready(cpu) {
                    continue;
                }
                // SAFETY: the BSP holds the BKL here and the LAPIC is enabled
                // for IPI delivery; `smp_schedule` resolves `cpu` to its APIC id.
                unsafe { kernel::smp::smp_schedule(cpu) };
                if wait_ipi_alive(cpu) {
                    acked += 1;
                } else {
                    serial_write("SMP: cpu ");
                    serial_write_u64_dec(cpu as u64);
                    serial_write(" did not acknowledge the schedule IPI\n");
                }
            }
            serial_write("SMP: ipi ");
            serial_write_u64_dec(acked as u64);
            serial_write("/");
            serial_write_u64_dec(started as u64);
            serial_write(" CPUs acked\n");

            // Self-check the TLB-shootdown path before userland starts. Ringing
            // every ready AP's TLB vector exercises the swapgs-aware entry, the
            // flush and the bounded BKL-drop wait. The ack count is read back
            // from `TLB_ACK` so a missed delivery shows up here instead of only
            // under a later unmap.
            let mut tlb_mask = 0u32;
            let mut tlb_sent = 0u32;
            let mut tlb_before = [0u32; 32];
            for cpu in 1..ncpus {
                if !kernel::smp::cpu_is_ready(cpu) {
                    continue;
                }
                tlb_mask |= 1u32 << cpu;
                tlb_before[cpu as usize] = kernel::smp::smp_tlb_ack_count(cpu);
                tlb_sent += 1;
            }
            if tlb_sent != 0 {
                // Hold the BKL: `smp_tlb_shootdown` drops and reacquires it
                // around the wait, and it requires a depth-one caller.
                unsafe { arch_x86_64::hal::bkl_enter() };
                // SAFETY: the BKL is held at depth one and the LAPIC is up.
                unsafe { kernel::smp::smp_tlb_shootdown(tlb_mask) };
                unsafe { arch_x86_64::hal::bkl_exit() };

                let mut tlb_acked = 0u32;
                for cpu in 1..ncpus {
                    if tlb_mask & (1u32 << cpu) == 0 {
                        continue;
                    }
                    if kernel::smp::smp_tlb_ack_count(cpu) != tlb_before[cpu as usize] {
                        tlb_acked += 1;
                    } else {
                        serial_write("SMP: cpu ");
                        serial_write_u64_dec(cpu as u64);
                        serial_write(" did not acknowledge the TLB IPI\n");
                    }
                }
                serial_write("SMP: tlb ack ");
                serial_write_u64_dec(tlb_acked as u64);
                serial_write("/");
                serial_write_u64_dec(tlb_sent as u64);
                serial_write("\n");
            }

            // Self-check that each ready AP took a local timer tick. Every AP
            // armed its own periodic LAPIC timer at the shared calibration count
            // before it marked itself ready, so a tick must reach the same IDT
            // vector 0x20 that preempts a user process on that CPU. Poll with the
            // BKL free: the AP's timer ISR takes the BKL, so holding it here would
            // starve the tick being waited for. A CPU whose count never advances is
            // reported with the value it reached.
            let mut timer_mask = 0u32;
            let mut timer_sent = 0u32;
            let mut timer_before = [0u32; 32];
            for cpu in 1..ncpus {
                if !kernel::smp::cpu_is_ready(cpu) {
                    continue;
                }
                timer_mask |= 1u32 << cpu;
                timer_before[cpu as usize] = kernel::smp::smp_timer_ticks(cpu);
                timer_sent += 1;
            }
            if timer_sent != 0 {
                // Bounded so a CPU whose timer never fires fails the check instead
                // of hanging the boot. At 100 Hz a tick lands well inside this
                // budget.
                const TIMER_SPIN_LIMIT: u32 = 10_000_000;
                let mut spins = 0u32;
                loop {
                    let mut advanced = 0u32;
                    for cpu in 1..ncpus {
                        if timer_mask & (1u32 << cpu) == 0 {
                            continue;
                        }
                        if kernel::smp::smp_timer_ticks(cpu) != timer_before[cpu as usize] {
                            advanced += 1;
                        }
                    }
                    if advanced == timer_sent || spins >= TIMER_SPIN_LIMIT {
                        break;
                    }
                    spins += 1;
                    core::hint::spin_loop();
                }
                let mut ticked = 0u32;
                for cpu in 1..ncpus {
                    if timer_mask & (1u32 << cpu) == 0 {
                        continue;
                    }
                    let now = kernel::smp::smp_timer_ticks(cpu);
                    if now != timer_before[cpu as usize] {
                        ticked += 1;
                    } else {
                        serial_write("SMP: cpu ");
                        serial_write_u64_dec(cpu as u64);
                        serial_write(" took no timer tick (");
                        serial_write_u64_dec(now as u64);
                        serial_write(")\n");
                    }
                }
                serial_write("SMP: AP timer ");
                serial_write_u64_dec(ticked as u64);
                serial_write("/");
                serial_write_u64_dec(timer_sent as u64);
                serial_write("\n");
                // Every AP has now taken a tick, so idle APs may stop their
                // local timers. Verify each one does: the flag takes effect the
                // next time the AP re-enters its idle loop, which its last armed
                // tick still wakes. Bounded like the tick wait above.
                if ticked == timer_sent {
                    kernel::smp::allow_ap_timer_idle_stop();
                    const IDLE_STOP_SPIN_LIMIT: u32 = 10_000_000;
                    let mut spins = 0u32;
                    loop {
                        let mut stopped = 0u32;
                        for cpu in 1..ncpus {
                            if timer_mask & (1u32 << cpu) == 0 {
                                continue;
                            }
                            if kernel::smp::idle_timer_stops(cpu) != 0 {
                                stopped += 1;
                            }
                        }
                        if stopped == timer_sent || spins >= IDLE_STOP_SPIN_LIMIT {
                            break;
                        }
                        spins += 1;
                        core::hint::spin_loop();
                    }
                    let mut stopped = 0u32;
                    for cpu in 1..ncpus {
                        if timer_mask & (1u32 << cpu) == 0 {
                            continue;
                        }
                        if kernel::smp::idle_timer_stops(cpu) != 0 {
                            stopped += 1;
                        } else {
                            serial_write("SMP: cpu ");
                            serial_write_u64_dec(cpu as u64);
                            serial_write(" did not stop its idle timer\n");
                        }
                    }
                    serial_write("SMP: AP idle timer ");
                    serial_write_u64_dec(stopped as u64);
                    serial_write("/");
                    serial_write_u64_dec(timer_sent as u64);
                    serial_write("\n");
                }
            }
        }

        let next_proc = unsafe { boot_init::enqueue_and_start(&boot_cfg, first_proc) };

        // Jump to the first process via restore().
        // The timer IRQ is masked at the START of restore() and unmasked
        // right before iretq, ensuring the entire swapgs → iretq sequence
        // is covered. The timer can only fire in user mode after iretq.
        //
        // Publish the BSP's current process first: stealing skips a CPU's
        // current process, so a stale pointer here would let an AP take the
        // process this CPU is about to run.
        unsafe {
            arch_x86_64::cpulocals::set_cpulocal_proc_ptr(
                next_proc as *mut core::ffi::c_void,
            );
            // The boot layout is fixed until now; from here user processes may be
            // balanced across CPUs. The boot and kernel suites assert a
            // deterministic single-CPU userspace (and their marker is written
            // from the BSP while an AP could be printing), so placement stays off
            // in those builds; the `smp-exec` gate covers it in the real image.
            #[cfg(not(any(feature = "boot-test", feature = "integration-tests")))]
            kernel::sched::enable_placement();
            arch_x86_64::asm::restore(next_proc as *const u8);
        }
    }
}

/// Drain all available UART RX bytes into the ser_input ring.
///
/// Called from the serial ISR and from every timer tick. The serial ISR
/// alone misses bursts that arrive while the CPU is in kernel mode with
/// IF=0 (no serial IRQ can fire); draining on the 100 Hz tick too matches
/// AArch64's el1_irq_handler_c (poll the UART on every IRQ) and keeps the
/// 16-byte UART FIFO from overflowing on piped input bursts.
///
/// # Safety
///
/// Must be called from interrupt-disabled context (ISR or syscall).
unsafe fn drain_uart_input() {
    const COM1_DATA: u16 = 0x3F8;
    unsafe {
        loop {
            let lsr: u8;
            core::arch::asm!(
                "in al, dx",
                out("al") lsr,
                in("dx") COM1_DATA + 5,
                options(nomem, nostack)
            );
            if lsr & 0x01 == 0 {
                break; // no data ready
            }
            let byte: u8;
            core::arch::asm!(
                "in al, dx",
                out("al") byte,
                in("dx") COM1_DATA,
                options(nomem, nostack)
            );
            kernel::ser_input::push_byte(byte);
        }
    }
}

/// Save the current process's register state from the kernel-stack save
/// area into its Proc::p_reg TrapFrame, so a later restore() can resume it.
///
/// The save area layout (14 × u64 pushed by syscall_entry naked asm):
///   [0]=rax, [1]=rbx, [2]=rcx(=RIP), [3]=rdx, [4]=rsi, [5]=rdi,
///   [6]=r8, [7]=r9, [8]=r10, [9]=r11(=RFLAGS), [10]=r12,
///   [11]=r13, [12]=r14, [13]=r15
///
/// The original user RSP is read from this CPU's `saved_user_rsp` field
/// (written by syscall_entry before switching to the kernel stack).
///
/// # Safety
///
/// `saved` must point to a valid kernel-stack save area pushed by
/// `syscall_entry`. `rp` must point to a valid `Proc`.
unsafe fn save_proc_regs(rp: *mut kernel::proc::Proc, saved: *const u64) {
    // syscall_entry push order (bottom of stack = RSP after last push):
    //   push rbp → saved[14] (highest address, pushed first)
    //   push r15 → saved[13]
    //   push r14 → saved[12]
    //   push r13 → saved[11]
    //   push r12 → saved[10]
    //   push r11 → saved[9]   ← user RFLAGS from syscall/sysenter
    //   push r10 → saved[8]
    //   push r9  → saved[7]
    //   push r8  → saved[6]
    //   push rdi → saved[5]
    //   push rsi → saved[4]
    //   push rdx → saved[3]
    //   push rcx → saved[2]   ← user RIP from syscall/sysenter
    //   push rbx → saved[1]
    //   push rax → saved[0]   (RSP points here, pushed last)
    //
    // p_reg TrapFrame byte offsets (matching restore() iretq layout):
    //   0=rax, 8=rbx, 16=rcx, 24=rdx, 32=rsi, 40=rdi,
    //   48=r8, 56=r9, 64=r10, 72=r11, 80=r12,
    //   88=r13, 96=r14, 104=r15, 112=rbp, 160=rip, 168=rsp, 176=rflags,
    //   184=resume CS (user 0x1B), 192=saved user RSP (kernel-fault resume).
    //   The syscall convention stores user RIP in the rcx slot (16) and user
    //   RFLAGS in the r11 slot (72) — the `syscall` instruction does the same
    //   — so restore() loads rcx/r11 from those slots, while iretq reads the
    //   dedicated rip/rflags slots (160/176).
    let frame = unsafe { &mut (*rp).p_reg };
    unsafe {
        let regs = [
            (0usize, *saved.add(0)),    // rax = saved[0]  (pushed last, at RSP)
            (8usize, *saved.add(1)),    // rbx = saved[1]
            (16usize, *saved.add(2)),   // rcx = saved[2]  ← user RIP (syscall convention)
            (24usize, *saved.add(3)),   // rdx = saved[3]
            (32usize, *saved.add(4)),   // rsi = saved[4]
            (40usize, *saved.add(5)),   // rdi = saved[5]
            (48usize, *saved.add(6)),   // r8  = saved[6]
            (56usize, *saved.add(7)),   // r9  = saved[7]
            (64usize, *saved.add(8)),   // r10 = saved[8]
            (72usize, *saved.add(9)),   // r11 = saved[9]  ← user RFLAGS (syscall convention)
            (80usize, *saved.add(10)),  // r12 = saved[10]
            (88usize, *saved.add(11)),  // r13 = saved[11]
            (96usize, *saved.add(12)),  // r14 = saved[12]
            (104usize, *saved.add(13)), // r15 = saved[13] (pushed second, highest addr after rbp)
            (112usize, *saved.add(14)), // rbp = saved[14] (pushed first, highest addr)
            (160usize, *saved.add(2)),  // dedicated rip slot = user RIP (syscall return address)
            (176usize, *saved.add(9)),  // dedicated rflags slot = user RFLAGS
            (184usize, 0x001B), // resume CS = user code (restore() picks the mode from its RPL)
        ];
        for (offset, val) in regs {
            let bytes = val.to_ne_bytes();
            for (i, b) in bytes.iter().enumerate() {
                core::ptr::write_volatile(frame.as_mut_ptr().add(offset + i), *b);
            }
        }
        // RSP = this CPU's saved_user_rsp (written by syscall_entry naked asm
        // before switching to kernel stack, so it reflects the exact
        // user RSP at the time of syscall).
        // Use cfg guard: kernel and host test builds take different arms.
        #[cfg(target_os = "minix")]
        let rsp = arch_x86_64::asm::syscall_abi::saved_user_rsp();
        #[cfg(not(target_os = "minix"))]
        let rsp: u64 = 0;
        for (i, b) in rsp.to_ne_bytes().iter().enumerate() {
            core::ptr::write_volatile(frame.as_mut_ptr().add(168 + i), *b);
        }
    }
}

/// Save the faulting user context from the IST-stack frame into the current
/// process's p_reg, so a later restore() resumes at the faulting instruction
/// after VM resolves the fault.
///
/// The frame is pushed by `exception_page_fault_entry` (naked asm) in the
/// syscall_entry order (15 registers), followed by the CPU's #PF frame:
///   frame[0]=rax, [1]=rbx, [2]=rcx(user), [3]=rdx, [4]=rsi, [5]=rdi,
///   [6]=r8, [7]=r9, [8]=r10, [9]=r11(user), [10]=r12, [11]=r13,
///   [12]=r14, [13]=r15, [14]=rbp, [15]=errcode, [16]=faulting RIP,
///   [17]=CS, [18]=faulting RFLAGS, [19]=user RSP, [20]=SS
///
/// p_reg TrapFrame byte offsets (matching restore() iretq layout):
///   0=rax, 8=rbx, 16=rcx, 24=rdx, 32=rsi, 40=rdi,
///   48=r8, 56=r9, 64=r10, 72=r11, 80=r12,
///   88=r13, 96=r14, 104=r15, 112=rbp, 160=rip, 168=rsp, 176=rflags,
///   184=resume CS (user 0x1B / kernel 0x08 — restore() picks the resume
///   mode from its RPL), 192=saved user RSP (kernel-fault resume — the
///   interrupted syscall's user RSP, written back by restore()).
///   Unlike the syscall path, rcx (16) and r11 (72) hold the user's REAL
///   registers (a #PF does not clobber them); the faulting RIP/RFLAGS go in
///   the dedicated 160/176 slots.
///
/// # Safety
///
/// `frame` must point to the valid IST-stack frame built by
/// `exception_page_fault_entry`. The current process must be the faulting
/// process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn save_fault_context(frame: *const u64) {
    unsafe {
        let rp = arch_x86_64::cpulocals::get_cpulocal_proc_ptr() as *mut kernel::proc::Proc;
        if rp.is_null() {
            return;
        }
        // The faulting process's vector registers are still live, and everything below — VM's
        // work on this fault among it — is SSE code that would overwrite them.
        kernel::fpu::save(rp);
        // fault RIP/RFLAGS/user RSP live in the CPU-pushed portion of the
        // frame (after the 15 GPR pushes), not in the GPR slots.
        let regs = [
            (0usize, *frame.add(0)),    // rax
            (8usize, *frame.add(1)),    // rbx
            (16usize, *frame.add(2)),   // rcx = real user rcx (NOT the RIP)
            (24usize, *frame.add(3)),   // rdx
            (32usize, *frame.add(4)),   // rsi
            (40usize, *frame.add(5)),   // rdi
            (48usize, *frame.add(6)),   // r8
            (56usize, *frame.add(7)),   // r9
            (64usize, *frame.add(8)),   // r10
            (72usize, *frame.add(9)),   // r11 = real user r11 (NOT the RFLAGS)
            (80usize, *frame.add(10)),  // r12
            (88usize, *frame.add(11)),  // r13
            (96usize, *frame.add(12)),  // r14
            (104usize, *frame.add(13)), // r15
            (112usize, *frame.add(14)), // rbp
            (160usize, *frame.add(16)), // dedicated rip slot = faulting RIP (CPU frame)
            (168usize, *frame.add(19)), // user RSP (CPU frame)
            (176usize, *frame.add(18)), // dedicated rflags slot = faulting RFLAGS (CPU frame)
            (184usize, *frame.add(17)), // resume CS = faulting CS (user 0x1B / kernel 0x08 — restore() picks the mode from its RPL)
        ];
        let p_reg = &mut (*rp).p_reg;
        for (offset, val) in regs {
            let bytes = val.to_ne_bytes();
            for (i, b) in bytes.iter().enumerate() {
                core::ptr::write_volatile(p_reg.as_mut_ptr().add(offset + i), *b);
            }
        }
        // Preserve the interrupted syscall's user RSP at p_reg[192]. At
        // fault time this CPU's saved_user_rsp is still the faulting process's
        // own user RSP (no other process has run since its syscall entry);
        // restore()'s kernel-mode resume writes it back before the syscall
        // exits, because another process's syscall on this CPU overwrites the
        // field while this process is blocked on the page fault.
        #[cfg(target_os = "minix")]
        let user_rsp = arch_x86_64::asm::syscall_abi::saved_user_rsp();
        #[cfg(not(target_os = "minix"))]
        let user_rsp: u64 = 0;
        for (i, b) in user_rsp.to_ne_bytes().iter().enumerate() {
            core::ptr::write_volatile(p_reg.as_mut_ptr().add(192 + i), *b);
        }
    }
}

/// Save an interrupted user context from a timer/serial ISR frame into the
/// current process's p_reg, so the ISR can context-switch via `restore()`.
///
/// The ISR pushes 15 GPRs (rax,rcx,rdx,rbx,rbp,rsi,rdi,r8,r9,r10,r11,r12,
/// r13,r14,r15) then the CPU's ring-3 frame, so with r15 at frame[0]:
///   frame[0]=r15 [1]=r14 [2]=r13 [3]=r12 [4]=r11 [5]=r10 [6]=r9 [7]=r8
///   frame[8]=rdi [9]=rsi [10]=rbp [11]=rbx [12]=rdx [13]=rcx [14]=rax
///   frame[15]=RIP [16]=CS [17]=RFLAGS [18]=user RSP [19]=SS
///
/// p_reg writes (TrapFrame byte offsets matching `restore()`):
///   rax←[14], rbx←[11], rcx←[13], rdx←[12], rsi←[9], rdi←[8], r8←[7],
///   r9←[6], r10←[5], r11←[4], r12←[3], r13←[2], r14←[1], r15←[0],
///   rbp←[10], rip←[15], rsp←[18], rflags←[17].
/// rcx/r11 in the frame are the user's REAL registers (like
/// `save_fault_context`); the dedicated 160/176 slots carry RIP/RFLAGS.
///
/// Returns the interrupted process pointer (or null), so the caller can
/// fall back to resuming it when `pick_proc_raw()` returns null.
///
/// # Safety
///
/// `frame` must point to the valid ISR frame built by `timer_isr_entry` /
/// `serial_isr_entry`. The current process must be the interrupted process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn save_timer_context(frame: *const u64) -> *mut core::ffi::c_void {
    unsafe {
        let rp = arch_x86_64::cpulocals::get_cpulocal_proc_ptr() as *mut kernel::proc::Proc;
        if rp.is_null() {
            return core::ptr::null_mut();
        }
        let regs = [
            (0usize, *frame.add(14)),   // rax
            (8usize, *frame.add(11)),   // rbx
            (16usize, *frame.add(13)),  // rcx = real user rcx (NOT the RIP)
            (24usize, *frame.add(12)),  // rdx
            (32usize, *frame.add(9)),   // rsi
            (40usize, *frame.add(8)),   // rdi
            (48usize, *frame.add(7)),   // r8
            (56usize, *frame.add(6)),   // r9
            (64usize, *frame.add(5)),   // r10
            (72usize, *frame.add(4)),   // r11 = real user r11 (NOT the RFLAGS)
            (80usize, *frame.add(3)),   // r12
            (88usize, *frame.add(2)),   // r13
            (96usize, *frame.add(1)),   // r14
            (104usize, *frame.add(0)),  // r15
            (112usize, *frame.add(10)), // rbp
            (160usize, *frame.add(15)), // dedicated rip slot = interrupted RIP (CPU frame)
            (168usize, *frame.add(18)), // user RSP (CPU frame)
            (176usize, *frame.add(17)), // dedicated rflags slot = interrupted RFLAGS (CPU frame)
            (184usize, 0x001B), // resume CS = user code (timer ISR only switches from user mode)
        ];
        let p_reg = &mut (*rp).p_reg;
        for (offset, val) in regs {
            let bytes = val.to_ne_bytes();
            for (i, b) in bytes.iter().enumerate() {
                core::ptr::write_volatile(p_reg.as_mut_ptr().add(offset + i), *b);
            }
        }
        rp as *mut core::ffi::c_void
    }
}

/// Deliver any staged message to the process the timer/serial ISR is
/// switching to, mirroring the RISC-V/AArch64 timer callbacks
/// (riscv64.rs `riscv_timer_callback`). Without this the picked process
/// resumes with the message stuck in `p_delivermsg` until its next
/// syscall return.
///
/// # Safety
///
/// `next` must point to a valid `Proc` that is about to be restored.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn isr_deliver_msg(next: *mut kernel::proc::Proc) {
    unsafe {
        deliver_msg(next);
    }
}

/// Pick a process for a handler that has just blocked the running one, idling
/// (with the BKL released) until one is available.
///
/// The page-fault and #GP entries call this with the BKL held and `restore` the
/// result, which releases it. Unlike `pick_proc_raw`, this never returns null:
/// a null return used to send the entry into a `cli; hlt` spin that held the
/// BKL forever, so on an AP whose only process had just blocked the whole
/// machine deadlocked. It also steals from another CPU when this one is out of
/// work, so a process the faulting CPU cannot run moves here instead.
///
/// # Safety
///
/// Must be called with the BKL held, from a context that can idle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pick_or_idle_raw() -> *mut kernel::proc::Proc {
    loop {
        if let Some(next) = unsafe { kernel::sched::pick_next_or_steal() } {
            return next;
        }
        let me = unsafe { kernel::smp::cpu_id() };
        unsafe { kernel::hal::sched_set_cpu_idle(me, true) };
        // SAFETY: a documented idle point; drop the lock so another CPU can
        // enter, sleep until an interrupt, then reacquire before retrying.
        unsafe { arch_x86_64::hal::bkl_release_all() };
        let stopped = unsafe { kernel::smp::idle_timer_stop() };
        // SAFETY: the CPU is idle with the BKL released; enable interrupts,
        // halt until one arrives, then disable them again on wake.
        unsafe { core::arch::asm!("sti", "hlt", "cli", options(nomem, nostack)) };
        if stopped {
            unsafe { kernel::smp::idle_timer_rearm() };
        }
        unsafe { arch_x86_64::hal::bkl_enter() };
        unsafe { kernel::hal::sched_set_cpu_idle(me, false) };
    }
}

/// C handler for syscall entry — called from arch-x86_64's naked asm.
/// Dispatches the syscall, then attempts round-robin context switch
/// by saving the current process's state, re-enqueuing it, and picking
/// the next runnable process via the scheduler.
///
/// Holds the BKL for the whole syscall. Syscall entry clears IF (SFMASK), so
/// the lock is taken with interrupts off. The switch path calls `restore`,
/// which never returns here and releases the BKL itself.
///
/// # Safety
///
/// `saved` must point to a valid register save area on the kernel stack.
/// The current CPU local storage must have a valid process pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn syscall_handler_c(saved: *const u64) {
    // SAFETY: entry has interrupts off and `saved` is a valid kernel-stack
    // frame; the CPU does not already hold the lock at syscall entry.
    unsafe { arch_x86_64::hal::bkl_enter() };
    // SAFETY: same contract as this wrapper.
    unsafe { syscall_handler_body(saved) };
    // SAFETY: the body ran to completion on a returning path, so it holds
    // exactly one BKL depth to release.
    unsafe { arch_x86_64::hal::bkl_exit() };
}

/// Syscall dispatch and scheduling, run with the BKL held by
/// `syscall_handler_c`. Returns normally on the same-process path; the switch
/// path calls `restore`, which never returns.
///
/// # Safety
///
/// Same as `syscall_handler_c`.
unsafe fn syscall_handler_body(saved: *const u64) {
    #[allow(unused_unsafe)]
    unsafe {
        let nr = core::ptr::read_volatile(saved) as usize;
        let rp = arch_x86_64::cpulocals::get_cpulocal_proc_ptr() as *mut kernel::proc::Proc;
        if rp.is_null() {
            core::ptr::write_volatile(saved as *mut u64, 0);
            return;
        }
        // First Rust on the syscall path: keep the caller's vector registers across everything
        // below, which is SSE code.
        kernel::fpu::save(rp);
        // Drain the UART FIFO into the ser_input ring on every syscall so
        // piped bursts are captured promptly even when no serial IRQ is
        // pending (the syscall runs with IF=0). Syscalls are far more
        // frequent than the 100 Hz timer tick, so the 16-byte FIFO never
        // sits full long enough to overflow.
        drain_uart_input();

        let args = [
            core::ptr::read_volatile(saved.add(5)),
            core::ptr::read_volatile(saved.add(4)),
            core::ptr::read_volatile(saved.add(3)),
            core::ptr::read_volatile(saved.add(8)),
            core::ptr::read_volatile(saved.add(6)),
            core::ptr::read_volatile(saved.add(7)),
        ];
        // Save registers BEFORE dispatch for all syscalls. The timer ISR
        // can preempt any syscall and trigger a context switch. When the
        // process is restored, p_reg must have the CURRENT syscall's
        // registers (RIP pointing to the return from this syscall), not
        // stale state from a previous blocking syscall.
        save_proc_regs(rp, saved);

        let result = kernel::syscall::dispatch_basic_syscall(rp, nr, &args);
        core::ptr::write_volatile(saved as *mut u64, result as u64);

        kernel::hal::write_retval(&mut (*rp).p_reg, result as u64);

        // If the current process is still runnable (not blocked) and not
        // preempted, continue running it — matching C MINIX switch_to_user.
        // Only pick a new process when the current process has blocked.
        let rts = (*rp)
            .p_rts_flags
            .load(core::sync::atomic::Ordering::Relaxed);
        if rts & kernel::proc::RtsFlags::PREEMPTED.bits() != 0 {
            // Preempted: clear flag and re-enqueue, then pick another.
            let cleared = rts & !kernel::proc::RtsFlags::PREEMPTED.bits();
            (*rp)
                .p_rts_flags
                .store(cleared, core::sync::atomic::Ordering::Relaxed);
            // Always enqueue at tail after preemption (round-robin).
            // Matching C: preempted processes go to tail so other
            // processes at the same priority get a chance to run.
            if cleared == 0 {
                // remove_from_queue first: pick_proc does not dequeue, and
                // the proc may still be linked if it was re-enqueued between
                // the PREEMPTED marking and this syscall return (e.g. by
                // SYS_SCHEDULE). A plain enqueue would then link it twice and
                // corrupt the queue into cycles. No-op when not linked
                // (matching RISC-V riscv_post_syscall).
                kernel::sched::remove_from_queue(rp);
                kernel::sched::enqueue(rp);
            }
            // A message delivered during this syscall (e.g. a deferred
            // async delivery in RECEIVE) must reach the user buffer even
            // though the process is being rescheduled. Skipping
            // deliver_msg here strands it in p_delivermsg while the
            // source's async table entry is already marked done — a lost
            // wakeup (observed: VFS's VFS_PM_EXIT stranded, so the pipe
            // write end was never closed and the reader spun on EAGAIN).
            let delivered = unsafe { deliver_msg(rp) };
            if delivered >= 0 {
                core::ptr::write_volatile(saved as *mut u64, delivered as u64);
            }
        } else if rts == 0 {
            // Still runnable — continue with same process.
            let delivered = unsafe { deliver_msg(rp) };
            // Same-process return: syscall_entry pops RAX from saved[0],
            // NOT from p_reg[0].  If deliver_msg set a return value, write
            // it to the kernel stack so the pop chain returns it correctly.
            if delivered >= 0 {
                core::ptr::write_volatile(saved as *mut u64, delivered as u64);
            }
            return;
        }

        // Current process is blocked or preempted — pick a new one. If this
        // CPU has nothing runnable, pull a user process from another CPU before
        // halting, so work spreads across CPUs instead of stacking on one.
        let next = loop {
            if let Some(candidate) = kernel::sched::pick_next_or_steal() {
                if (*candidate).is_preempted() {
                    let old = (*candidate).p_rts_flags.fetch_and(
                        !kernel::proc::RtsFlags::PREEMPTED.bits(),
                        core::sync::atomic::Ordering::Relaxed,
                    );
                    // If no other blocking flags remain, re-enqueue. Remove
                    // first — pick_proc only scans the queue, so a preempted
                    // candidate is still linked; enqueue_head/enqueue without
                    // unlinking would add it a second time (queue cycle).
                    if (old & !kernel::proc::RtsFlags::PREEMPTED.bits()) == 0 {
                        kernel::sched::remove_from_queue(candidate);
                        if (*candidate).p_cpu_time_left > 0 {
                            kernel::sched::enqueue_head(candidate);
                        } else {
                            kernel::sched::enqueue(candidate);
                        }
                    }
                    continue;
                }
                break candidate;
            } else {
                // No runnable processes — halt CPU until interrupt.
                // To keep real hardware compatibility, enable interrupts
                // before hlt and disable after.
                // Publish the idle state so a CPU that gains work can IPI this
                // one, release the BKL so another CPU can enter while this one
                // sleeps, and reacquire on wake.
                let me = kernel::smp::cpu_id();
                kernel::hal::sched_set_cpu_idle(me, true);
                unsafe { arch_x86_64::hal::bkl_release_all() };
                let stopped = kernel::smp::idle_timer_stop();
                core::arch::asm!("sti", "hlt", "cli", options(nomem, nostack));
                if stopped {
                    kernel::smp::idle_timer_rearm();
                }
                unsafe { arch_x86_64::hal::bkl_enter() };
                kernel::hal::sched_set_cpu_idle(me, false);
                // Retry after interrupt
                continue;
            }
        };

        // D4: scheduler switch
        if next != rp {
            // Deliver any message this process's syscall produced before
            // switching away (same lost-wakeup concern as the preempted
            // case above). No-op if there is no pending message.
            let _ = unsafe { deliver_msg(rp) };
            let delivered_next = unsafe { deliver_msg(next) };
            let _ = delivered_next;
            arch_x86_64::cpulocals::set_cpulocal_proc_ptr(next as *mut core::ffi::c_void);
            arch_x86_64::asm::restore(next as *const u8);
        } else {
            // The scheduler returned this CPU's own `rp`: it blocked here and
            // a wake on another CPU made it runnable again (or it was
            // preempted and re-picked). `p_reg` is authoritative. Whoever
            // woke it wrote the syscall's answer there (`mini_send`'s direct
            // delivery stores the sender endpoint, `mini_notify` stores 0);
            // if nothing woke it, `p_reg` still holds this call's dispatch
            // result. `saved[0]` does not: for a RECEIVE that blocked it is
            // OK, which names PM as the sender, so a server resuming through
            // the pop chain would answer PM and the real client would wait
            // forever (KNOWN_ISSUES item 97b). Exec's replaced frame needs
            // `restore` for the same reason: only `p_reg`/`p_cr3` carry the
            // new entry.
            let _ = unsafe { deliver_msg(rp) };
            (*rp).p_misc_flags.fetch_and(
                !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                core::sync::atomic::Ordering::Relaxed,
            );
            arch_x86_64::asm::restore(rp as *const u8);
        }
    }
}

/// Deliver any pending IPC message to a process's user-space buffer.
///
/// If the `DELIVERMSG` flag is set on the process, this calls
/// `kernel::ipc::delivermsg` to copy the contents of `p_delivermsg`
/// to the user-space virtual address stored in `p_delivermsg_vir`.
///
/// After delivery, RAX is set to the source endpoint from the message
/// header (bytes 0-3).
///
/// # Safety
///
/// `rp` must point to a valid `Proc`.
/// Deliver any pending IPC message to a process's user-space buffer.
///
/// If the `DELIVERMSG` flag is set on the process, this calls
/// `kernel::ipc::delivermsg` to copy the contents of `p_delivermsg`
/// to the user-space virtual address stored in `p_delivermsg_vir`.
///
/// After delivery, RAX is set to the source endpoint from the message
/// header (bytes 0-3).  Returns the source endpoint if delivery was
/// performed, or -1 if there was no pending message.
///
/// # Safety
///
/// `rp` must point to a valid `Proc`.
unsafe fn deliver_msg(rp: *mut kernel::proc::Proc) -> i32 {
    unsafe {
        let has_deliver = (*rp)
            .p_misc_flags
            .load(core::sync::atomic::Ordering::Relaxed)
            & kernel::proc::MiscFlags::DELIVERMSG.bits()
            != 0;
        if has_deliver {
            let result = kernel::ipc::delivermsg(rp);
            let _ = result;
            let src_ep_bytes =
                core::ptr::read_unaligned((*rp).p_delivermsg.as_ptr() as *const [u8; 4]);
            let src_ep = i32::from_ne_bytes(src_ep_bytes);
            kernel::hal::write_retval(&mut (*rp).p_reg, src_ep as u64);
            (*rp).p_misc_flags.fetch_and(
                !kernel::proc::MiscFlags::DELIVERMSG.bits(),
                core::sync::atomic::Ordering::Relaxed,
            );
            return src_ep;
        }
    }
    -1
}

// Serial I/O — available in all build modes (no-op in test mode)

/// Initialize COM1 serial port (115200 baud, 8N1).
#[cfg(not(test))]
fn init_serial() {
    unsafe {
        let port = 0x3F8u16;
        core::arch::asm!("out dx, al", in("dx") port + 1, in("al") 0x00u8, options(nomem, nostack));
        core::arch::asm!("out dx, al", in("dx") port + 3, in("al") 0x80u8, options(nomem, nostack));
        core::arch::asm!("out dx, al", in("dx") port, in("al") 0x01u8, options(nomem, nostack));
        core::arch::asm!("out dx, al", in("dx") port + 1, in("al") 0x00u8, options(nomem, nostack));
        core::arch::asm!("out dx, al", in("dx") port + 3, in("al") 0x03u8, options(nomem, nostack));
        // FIFO trigger at 14 bytes (bits 7-6 = 11). The serial ISR drains
        // the full FIFO on the trigger; the timer-tick drain (drain_uart_input)
        // and read_blocking's poll_console cover sub-trigger contents.
        core::arch::asm!("out dx, al", in("dx") port + 2, in("al") 0xC7u8, options(nomem, nostack));
        core::arch::asm!("out dx, al", in("dx") port + 4, in("al") 0x0Bu8, options(nomem, nostack));
    }
}

// serial_write, serial_putc, and print! macro are now in kernel_boot lib crate

/// Panic handler.
#[cfg(not(test))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    kernel::panic::handle(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arch_x86_64::alloc::PhysicalMemoryMap;
    use arch_x86_64::multiboot::MultibootMmapEntry;

    #[test]
    fn mem_upper_top_matches_guest_sizes() {
        // 256 MiB guest: mem_upper = 261120 KiB above 1 MiB.
        assert_eq!(mem_upper_top(261120), 0x1000_0000);
        // 1 GiB guest: mem_upper = 1023 MiB in KiB.
        assert_eq!(mem_upper_top(1024 * 1024 - 1024), 0x4000_0000);
        // 4 GiB guest: mem_upper = 4095 MiB in KiB.
        assert_eq!(mem_upper_top(4 * 1024 * 1024 - 1024), 0x1_0000_0000);
    }

    #[test]
    fn mem_upper_top_caps_at_identity_limit() {
        assert_eq!(mem_upper_top(u64::MAX - 4096), IDENTITY_MAP_TOP);
    }

    #[test]
    fn apply_mmap_entries_adds_available_only() {
        let mut mmap = PhysicalMemoryMap::new();
        let entries = [
            MultibootMmapEntry {
                size: 20,
                addr: 0x100000,
                len: 0xF00000,
                typ: 1,
            },
            // Reserved hole between the two available ranges.
            MultibootMmapEntry {
                size: 20,
                addr: 0x1000000,
                len: 0x1000,
                typ: 2,
            },
            MultibootMmapEntry {
                size: 20,
                addr: 0x1001000,
                len: 0xFFF000,
                typ: 1,
            },
        ];
        let (top, detected) = apply_mmap_entries(&entries, 0x300000, &mut mmap);
        assert_eq!(top, 0x2000000);
        assert_eq!(mmap.highest_phys(), 0x2000000);
        // Detected counts the full available spans (no kernel-end clip).
        assert_eq!(detected, 0xF00000 + 0xFFF000);
        // [3 MiB, 16 MiB) + [16 MiB + 4 KiB, 32 MiB) — the reserved hole is
        // not merged away.
        assert_eq!(mmap.total_available(), 0xD00000 + 0xFFF000);
    }

    #[test]
    fn apply_mmap_entries_clips_below_kernel_end_and_caps() {
        let mut mmap = PhysicalMemoryMap::new();
        let entries = [
            // Entirely below the kernel: clipped away.
            MultibootMmapEntry {
                size: 20,
                addr: 0x100000,
                len: 0x100000,
                typ: 1,
            },
            // Above the identity-map cap: truncated.
            MultibootMmapEntry {
                size: 20,
                addr: IDENTITY_MAP_TOP - 0x200000,
                len: 0x400000,
                typ: 1,
            },
        ];
        let (top, detected) = apply_mmap_entries(&entries, 0x300000, &mut mmap);
        assert_eq!(top, IDENTITY_MAP_TOP);
        // The first entry is below the kernel end: not allocatable, but it is
        // RAM, so it still counts toward the detected total; the second is
        // truncated at the identity-map cap.
        assert_eq!(detected, 0x100000 + 0x200000);
        assert_eq!(mmap.total_available(), 0x200000);
    }

    #[test]
    fn build_memory_map_falls_back_without_info() {
        for (magic, info_ptr) in [
            (0, 0),
            (0, 1),
            (arch_x86_64::multiboot::MULTIBOOT_BOOTLOADER_MAGIC, 0),
        ] {
            let (detected, top, mmap) = build_memory_map(magic, info_ptr, 0x300000);
            assert_eq!(top, FALLBACK_MEM_TOP);
            assert_eq!(detected, FALLBACK_MEM_TOP);
            assert_eq!(mmap.total_available(), FALLBACK_MEM_TOP - 0x300000);
        }
    }

    #[test]
    fn copy_mmap_entries_parses_spec_packed_layout() {
        // The multiboot spec packs entries as six u32s: size, base_low,
        // base_high, len_low, len_high, type. Regression: the repr(C) struct
        // places `addr: u64` at offset 8, which does NOT match this layout.
        let mut buf = Vec::new();
        for (base_low, len_low, typ) in
            [(0x100000u32, 0xF00000u32, 1u32), (0x2000000, 0x1000000, 1)]
        {
            buf.extend_from_slice(&20u32.to_le_bytes()); // size
            buf.extend_from_slice(&base_low.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes()); // base_high
            buf.extend_from_slice(&len_low.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes()); // len_high
            buf.extend_from_slice(&typ.to_le_bytes());
        }
        let mut out = [MultibootMmapEntry {
            size: 0,
            addr: 0,
            len: 0,
            typ: 0,
        }; 8];
        let n = copy_mmap_entries(buf.as_ptr() as u64, buf.len(), &mut out);
        assert_eq!(n, 2);
        assert_eq!(
            (out[0].addr, out[0].len, out[0].typ),
            (0x100000, 0xF00000, 1)
        );
        assert_eq!(
            (out[1].addr, out[1].len, out[1].typ),
            (0x2000000, 0x1000000, 1)
        );

        let mut mmap = PhysicalMemoryMap::new();
        let (top, detected) = apply_mmap_entries(&out[..n], 0x300000, &mut mmap);
        assert_eq!(top, 0x3000000);
        assert_eq!(detected, 0xF00000 + 0x1000000);
    }
}
