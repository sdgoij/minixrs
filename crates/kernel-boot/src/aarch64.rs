// AArch64 kernel boot entry code, shared by the normal/boot-test/
// integration-test bins. The crate-level attributes live in the wrapper
// bins (aarch64_main.rs / aarch64_boot.rs / aarch64_test.rs).

#[cfg(not(test))]
use core::panic::PanicInfo;

use core::arch::global_asm;
#[cfg(not(feature = "integration-tests"))]
use kernel_boot::boot_abort;
#[cfg(feature = "integration-tests")]
use kernel_boot::serial_putc;
use kernel_boot::serial_write;
#[cfg(not(feature = "integration-tests"))]
use kernel_boot::serial_write_u64_dec;

// _start entry point — called by QEMU on virt machine.
// The kernel image is loaded at the start of RAM (0x40000000) by QEMU's
// -kernel flag. The linker script places .text.boot first.
global_asm!(
    r#"
.section .text.boot, "ax"
.globl _start

_start:
    // Preserve the DTB pointer (x0) from QEMU; x0/x1 are clobbered below.
    mov     x19, x0

    // Set up a stack near the top of RAM (256MB QEMU virt, top at 0x50000000).
    ldr     x0, =__stack_top
    mov     sp, x0

    // Clear BSS
    ldr     x0, =__bss_start
    ldr     x1, =__bss_end
    cmp     x0, x1
    b.ge    2f
1:
    str     xzr, [x0], #8
    cmp     x0, x1
    b.lt    1b
2:

    // Call kmain(dtb_ptr)
    mov     x0, x19
    bl      kmain

    // Should never reach here
    wfi
    b       _start
"#
);

// Symbols defined by the linker script.
unsafe extern "C" {
    static __bss_start: u8;
    static __bss_end: u8;
    static __stack_top: u8;
}

/// Boot page table root physical address (`TTBR0_EL1` on the BSP).
///
/// [`enable_mmu`] publishes it once the root is built; each application
/// processor loads it into its own `TTBR0_EL1` so the two share one address
/// space. It holds a physical (table) address, which the 1..32 GiB identity
/// window also makes a valid virtual address.
static BOOT_PGD: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Where an application processor starts and which logical CPU it is.
///
/// PSCI `CPU_ON` passes the physical address of one of these as the AP's `x0`
/// (the PSCI `context` argument), so the fields are read before the AP has any
/// Rust state of its own. `stack_top` is consumed by [`ap_entry`], `logical` by
/// [`ap_main`].
#[cfg(not(feature = "integration-tests"))]
#[repr(C)]
#[derive(Clone, Copy)]
struct ApContext {
    stack_top: u64,
    logical: u64,
}

/// One entry per logical CPU, zeroed and filled by the BSP in [`start_aps`]
/// before it powers the CPU on.
///
/// The AP entry reads it with the MMU off, so its address is the array's link
/// (physical) address. RAM starts at 1 GiB, which the boot page table maps
/// identity, so the same address resolves before and after the AP turns its MMU
/// on.
#[cfg(not(feature = "integration-tests"))]
static mut AP_CONTEXT: [ApContext; arch_aarch64::cpulocals::MAX_CPUS] = [ApContext {
    stack_top: 0,
    logical: 0,
}; arch_aarch64::cpulocals::MAX_CPUS];

/// Entry point PSCI `CPU_ON` jumps an application processor to.
///
/// PSCI enters here at EL1 with `x0` = the `context` the BSP passed (the
/// address of this CPU's [`ApContext`]), the MMU off and interrupts masked. It
/// must not run `_start`, which would clear BSS; it installs this CPU's stack
/// from the context before any Rust code touches memory, then hands the context
/// to [`ap_main`].
#[cfg(not(feature = "integration-tests"))]
#[unsafe(no_mangle)]
#[unsafe(naked)]
unsafe extern "C" fn ap_entry() -> ! {
    core::arch::naked_asm!(
        "ldr x1, [x0]",   // x1 = ctx.stack_top
        "mov sp, x1",
        "b   {main}",     // ap_main(ctx); x0 still points at the context
        "1:",             // unreachable: ap_main never returns
        "wfe",
        "b   1b",
        main = sym ap_main,
    );
}

/// Per-CPU setup an application processor runs before it halts.
///
/// The logical id comes from the [`ApContext`] the BSP published, not from the
/// hardware: in this milestone the AP does not run the scheduler, so it only
/// needs the id the BSP assigned it for the ready handshake.
/// `cpulocals::current_cpu_index()` stays 0 until M5 reads the per-CPU identity
/// back.
#[cfg(not(feature = "integration-tests"))]
unsafe extern "C" fn ap_main(ctx: *const ApContext) -> ! {
    // SAFETY: `ctx` is the address of one entry in the static `AP_CONTEXT`
    // array, which the BSP filled before powering this CPU on and which lives
    // for the rest of the boot. It is read with the MMU off at its physical
    // (identity) address.
    let logical = unsafe { core::ptr::read_volatile(core::ptr::addr_of!((*ctx).logical)) };

    // PSCI enters the AP at the EL the caller used, which is EL1 here, so the
    // EL2 drop is defensive. It mirrors `kmain`'s sequence; the extra `sp_el1`
    // carry-over keeps the stack `ap_entry` installed if the AP really did start
    // at EL2 (SP_EL2 and SP_EL1 are banked registers).
    unsafe {
        core::arch::asm!(
            "mrs {tmp}, CurrentEL",
            "cmp {tmp}, #8",
            "b.ne 2f",
            "mov {sp_tmp}, sp",
            "msr sp_el1, {sp_tmp}",
            "mov {tmp}, #0x3C5", // EL1h, AArch64, DAIF masked
            "msr spsr_el2, {tmp}",
            "adr {tmp}, 2f",
            "msr elr_el2, {tmp}",
            "eret",
            "2:",
            tmp = out(reg) _,
            sp_tmp = out(reg) _,
        );
    }

    // FP/SIMD, memory attributes and the exception vectors: the same values the
    // BSP set before `enable_mmu`, on this PE's own copies.
    unsafe {
        core::arch::asm!("msr cpacr_el1, {v}", v = in(reg) (3u64 << 20), options(nomem, nostack));
        core::arch::asm!("msr mair_el1, {v}", v = in(reg) 0x44FFu64, options(nomem, nostack));
        let vbar = arch_aarch64::exception::vector_table_addr();
        core::arch::asm!("msr vbar_el1, {v}", v = in(reg) vbar, options(nomem, nostack));
    }

    // The translation regime `arch_aarch64::init` built is per-PE, so this AP
    // needs its own TCR_EL1 before it can walk the shared table. The value
    // matches that function: 48-bit VA, 4 KiB granule, inner-shareable,
    // write-back walks, 40-bit physical addresses.
    let tcr: u64 = 16
        | (16 << 16)
        | (1 << 23)
        | (0b10 << 30)
        | (0b11 << 12)
        | (0b11 << 28)
        | (0b01 << 10)
        | (0b01 << 8)
        | (0b01 << 26)
        | (0b01 << 24)
        | (4 << 32);
    unsafe {
        core::arch::asm!("msr tcr_el1, {v}", v = in(reg) tcr, options(nomem, nostack));
    }

    // Adopt the BSP's boot page table, then enable the MMU exactly as
    // `enable_mmu` does: every kernel address the AP touches is identity-mapped
    // in it, so the switch changes no address. The boot firmware's cache bits in
    // SCTLR are inherited; only the M bit is added.
    let pgd = BOOT_PGD.load(core::sync::atomic::Ordering::Acquire);
    unsafe {
        core::arch::asm!(
            "dsb sy",
            "msr ttbr0_el1, {pgd}",
            "isb",
            "tlbi vmalle1is",
            "dsb ish",
            "isb",
            pgd = in(reg) pgd,
        );
        core::arch::asm!(
            "mrs {tmp}, sctlr_el1",
            "orr {tmp}, {tmp}, #1",
            "msr sctlr_el1, {tmp}",
            "dsb sy",
            "isb",
            tmp = out(reg) _,
        );
    }

    // Point TPIDR_EL1 at this CPU's storage and stamp the logical id, so
    // `current_cpu_index()` (and every accessor built on it) resolves to this
    // CPU. TPIDR_EL0 stays the user thread pointer.
    // SAFETY: `logical` is below MAX_CPUS (the BSP clamped the count), so
    // `percpu` is non-null.
    let storage = unsafe { arch_aarch64::cpulocals::percpu(logical as usize) };
    unsafe {
        core::arch::asm!("msr tpidr_el1, {v}", v = in(reg) storage as u64, options(nomem, nostack));
    }
    // SAFETY: TPIDR_EL1 now points at this CPU's storage, and `logical` is in
    // range, so this stamps its own id.
    unsafe {
        arch_aarch64::cpulocals::set_cpu_id(logical as usize);
    }

    // The CPU interface is banked per PE, so this AP enables its own before it
    // can take an SGI. `GICD_ISENABLER0` is banked too: the BSP's `enable_gic`
    // set SGI 0 and PPI 30 only for the BSP's bank, so this AP must set both
    // bits again for itself or its SGIs and its timer tick never arrive.
    // SAFETY: the AP has the boot page table live, so the physmap maps the GIC.
    unsafe {
        arch_aarch64::gic::enable_cpu_interface();
        arch_aarch64::gic::enable_sgi(0);
        arch_aarch64::gic::enable_ppi(30);
    }

    // Arm this core's generic timer. `CNTP_CVAL_EL0` and `CNTP_CTL_EL0` are
    // banked per PE, so each AP programs its own PPI 30 tick.
    // SAFETY: the CPU interface is enabled and IRQs stay masked until idle.
    unsafe {
        arch_aarch64::timer::init_timer();
    }

    // Publish this CPU before it can take the schedule IPI, so the BSP does not
    // send one until this AP is ready. A pending SGI is queued in the GIC.
    kernel::smp::ap_mark_ready(logical as u32);

    // Run the scheduler loop with IRQs masked except around the idle wait, the
    // same shape as x86's `ap_main` (`bkl_enter` requires interrupts masked).
    // Anything placed on this CPU's queue, or pulled from the BSP's with
    // `steal_proc`, is entered here; `switch_to_user` releases the whole BKL
    // depth and never returns, so this loop runs only until the AP first enters
    // a process. That process's own syscall and fault exits pick the next one,
    // and this CPU's armed timer preempts it at the tick rate.
    unsafe {
        kernel::hal::bkl_enter();
    }
    // Whether TTBR0 already holds the boot page table. Set when this CPU first
    // goes idle, so the write (and its broadcast `tlbi`) happens once and not
    // once per timer tick while the CPU stays idle.
    let mut on_boot = false;
    loop {
        match unsafe { kernel::sched::pick_next_or_steal() } {
            Some(next) => {
                crate::serial_write("SMP: AP user entry\r\n");
                unsafe {
                    arch_aarch64::cpulocals::set_current_proc(next as u64);
                    kernel::fpu::restore(next);
                    arch_aarch64::switch::switch_to_user(next as *const u8)
                }
            }
            None => {
                let me = unsafe { kernel::smp::cpu_id() };
                unsafe {
                    // An idle CPU must not keep a user address space in TTBR0.
                    // The process this CPU last ran can exit while it sleeps,
                    // and VM then frees and reuses its page tables; the next
                    // tick would fetch the exception vector through a
                    // live-but-emptied TTBR0 and livelock at EL1 with no vector
                    // to enter (KNOWN_ISSUES item 99). The boot page table maps
                    // every kernel address and is never freed.
                    if !on_boot {
                        let boot = kernel::hal::boot_cr3();
                        if boot != 0 {
                            kernel::hal::write_cr3(boot);
                        }
                        on_boot = true;
                    }
                    kernel::hal::sched_set_cpu_idle(me, true);
                    kernel::hal::bkl_release_all();
                    // Unmask IRQ (leave FIQ/SError masked) only while waiting.
                    // In steady state the schedule SGI (SGI 0) wakes `wfe`.
                    // This AP's local timer also wakes it until the idle-stop
                    // flag is set; after that the timer stops before the wait.
                    let stopped = kernel::smp::idle_timer_stop();
                    core::arch::asm!("msr daifclr, #2", options(nomem, nostack));
                    core::arch::asm!("wfe", options(nomem, nostack));
                    core::arch::asm!("msr daifset, #2", options(nomem, nostack));
                    if stopped {
                        kernel::smp::idle_timer_rearm();
                    }
                    kernel::hal::bkl_enter();
                    kernel::hal::sched_set_cpu_idle(me, false);
                }
            }
        }
    }
}

/// Start the discovered application processors and return how many CPUs are
/// online, counting the BSP.
///
/// `mpidrs[logical]` is each CPU's MPIDR, with index 0 the BSP. Each AP gets a
/// 64 KiB kernel stack from the frame allocator and a slot in [`AP_CONTEXT`],
/// then PSCI `CPU_ON` enters [`ap_entry`] on it. A CPU that PSCI refuses, or one
/// that does not mark itself ready before the bounded spin, is skipped so the
/// boot continues on the CPUs that did come up.
#[cfg(not(feature = "integration-tests"))]
fn start_aps(ncpus: u32, mpidrs: &[u64], method: arch_common::fdt::PsciMethod) -> u32 {
    /// 16 pages = 64 KiB, matching the BSP's boot stack.
    const STACK_PAGES: usize = 16;
    /// A bounded spin, not a timer: the AP marks itself ready after a few dozen
    /// instructions, so a couple hundred million spins is generous while still
    /// letting a missing core fail the boot in seconds rather than hang.
    const READY_TIMEOUT_SPINS: u32 = 200_000_000;

    let mut online = 1u32;

    for cpu in 1..ncpus {
        let Some(&mpidr) = mpidrs.get(cpu as usize) else {
            continue;
        };

        let Some(base) = arch_aarch64::alloc::alloc_phys_contig(STACK_PAGES) else {
            serial_write("SMP: cpu ");
            serial_write_u64_dec(cpu as u64);
            serial_write(" stack unavailable; skipping\n");
            continue;
        };

        // SAFETY: `cpu < ncpus <= MAX_CPUS` (the BSP clamps `ncpus`), so the
        // index is in bounds. The BSP is the only writer here, before the CPU
        // is powered on; the AP reads the slot with the MMU off at its physical
        // (identity) address. The stack top is a physical address in the
        // identity window.
        unsafe {
            core::ptr::write(
                core::ptr::addr_of_mut!(AP_CONTEXT[cpu as usize]),
                ApContext {
                    stack_top: base + (STACK_PAGES as u64) * 4096,
                    logical: cpu as u64,
                },
            );
        }
        // Publish the context before PSCI can enter the AP.
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);

        let entry = ap_entry as *const () as u64;
        // SAFETY: `AP_CONTEXT` is a mutable static; taking its address does not
        // create a reference, and this slot was just written by this CPU.
        let ctx = unsafe { core::ptr::addr_of!(AP_CONTEXT[cpu as usize]) } as u64;
        // SAFETY: `entry` is this kernel's own `ap_entry` at its link
        // (physical) address, and `ctx` points at the static slot just filled;
        // both sit in the identity window the AP runs in before its MMU is on.
        let status = unsafe { arch_aarch64::psci::cpu_on(method, mpidr, entry, ctx) };
        if status != 0 {
            serial_write("SMP: mpidr ");
            serial_write_u64_dec(mpidr);
            serial_write(" did not start (PSCI ");
            serial_write_u64_dec(status);
            serial_write("); skipping\n");
            continue;
        }

        let mut ready = false;
        for _ in 0..READY_TIMEOUT_SPINS {
            if kernel::smp::cpu_is_ready(cpu) {
                ready = true;
                break;
            }
            core::hint::spin_loop();
        }
        if ready {
            online += 1;
        } else {
            serial_write("SMP: cpu ");
            serial_write_u64_dec(cpu as u64);
            serial_write(" did not come online\n");
        }
    }

    online
}

/// Poll `smp_ipi_alive_count(cpu)` until the AP has taken the schedule IPI or
/// the spin budget runs out. Bounded so a CPU that never acknowledges fails the
/// gate instead of hanging the boot.
#[cfg(not(feature = "integration-tests"))]
fn wait_ipi_alive(cpu: u32) -> bool {
    // A couple hundred million spin iterations: long enough for an AP still in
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

/// Cap on the boot device tree this kernel will copy. QEMU reports a padded
/// `totalsize` (a megabyte) but only the structure and strings blocks are
/// meaningful, and a real tree is a few KiB; a tree that does not fit falls back
/// to uniprocessor rather than being parsed with a wrong bound.
#[cfg(not(feature = "integration-tests"))]
const BOOT_DTB_MAX: usize = 64 * 1024;

#[cfg(not(feature = "integration-tests"))]
static mut BOOT_DTB: [u8; BOOT_DTB_MAX] = [0; BOOT_DTB_MAX];

/// Copy the boot FDT staged at physical `base` into [`BOOT_DTB`] and return it.
///
/// QEMU's aarch64 `virt` stages the tree at physical address 0 and passes that
/// address in `x0`, but 0 is also the "no DTB" sentinel and cannot begin a Rust
/// slice, so the tree is copied into a buffer this kernel owns and parsed from
/// there. The copy also frees the topology from the allocator reusing the frames
/// the original blob occupies. When the header's padded `totalsize` exceeds the
/// buffer, the copied header is clamped to the buffer size; the parser only
/// reads the header, the structure block and the strings block.
#[cfg(not(feature = "integration-tests"))]
unsafe fn copy_boot_dtb(base: u64) -> Option<&'static [u8]> {
    // SAFETY: `base` names the FDT QEMU staged; the header words are readable at
    // that physical address (0 is a mapped ROM region on QEMU aarch64 virt).
    let magic = unsafe { u32::from_be(core::ptr::read_unaligned(base as *const u32)) };
    if magic != 0xD00D_FEED {
        return None;
    }
    // SAFETY: same base, the second header word is `totalsize`.
    let totalsize =
        unsafe { u32::from_be(core::ptr::read_unaligned((base + 4) as *const u32)) } as usize;
    if totalsize < 40 {
        return None;
    }
    let copy = totalsize.min(BOOT_DTB_MAX);
    // SAFETY: the source is the mapped FDT and the destination is this CPU's
    // static buffer; boot is single-threaded here and nothing else reads it yet.
    unsafe {
        let dst = core::ptr::addr_of_mut!(BOOT_DTB) as *mut u8;
        core::ptr::copy_nonoverlapping(base as *const u8, dst, copy);
        if totalsize > BOOT_DTB_MAX {
            let clamped = (BOOT_DTB_MAX as u32).to_be_bytes();
            core::ptr::copy_nonoverlapping(clamped.as_ptr(), dst.add(4), 4);
        }
        // SAFETY: `dst` points at `copy` initialised bytes in the static buffer,
        // which outlives every reader for the rest of the boot.
        let p = core::ptr::addr_of!(BOOT_DTB) as *const u8;
        Some(core::slice::from_raw_parts(p, copy))
    }
}

/// AArch64 kernel main entry.
///
/// # Safety
///
/// Must be called once on the boot CPU in EL1 (or EL2), with MMU disabled.
#[cfg(not(test))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kmain(arg_dtb: u64) -> ! {
    // QEMU virt hands the device tree in x0, which is `arg_dtb`. Keep it as a
    // Rust value across the EL2 drop below, which clobbers x0 and x1.
    let dtb_ptr: u64 = arg_dtb;
    // QEMU virt may start in EL2. Drop to EL1 if needed.
    unsafe {
        core::arch::asm!(
            "mrs x0, CurrentEL",
            "cmp x0, #8",       // Check if EL2 (0b1000 = 8)
            "b.ne 1f",
            // Drop from EL2 to EL1.
            "mov x1, #0x3C5",   // EL1h, AArch64, DAIF masked
            "msr spsr_el2, x1",
            "adr x1, 1f",
            "msr elr_el2, x1",
            "eret",
            "1:",
            out("x0") _,
            out("x1") _,
        );
    }

    // Enable FP/SIMD before any Rust code (compiler may use NEON for memcpy).
    unsafe {
        core::arch::asm!("msr cpacr_el1, {val}", val = in(reg) (3u64 << 20), options(nomem, nostack));
    }

    // Detect RAM from the DTB (QEMU virt passes it in x0); cap at the boot
    // identity map, which covers 0..32 GiB (32 one-GiB blocks in enable_mmu),
    // so RAM at 0x40000000 is detectable up to 31 GiB.
    #[cfg(not(feature = "integration-tests"))]
    let (mem_base, mem_size) =
        if let Some(info) = unsafe { arch_common::fdt::parse_fdt_memory(dtb_ptr as *const u8) } {
            info
        } else {
            // Fallback: assume standard QEMU virt layout with 256MB RAM
            (0x40000000u64, 256 * 1024 * 1024)
        };
    #[cfg(feature = "integration-tests")]
    let (mem_base, mem_size) = (0x40000000u64, 256 * 1024 * 1024);
    let _ = dtb_ptr;
    let mem_size = mem_size.min(0x8_0000_0000u64.saturating_sub(mem_base));

    // Read the CPU topology and the PSCI method before the allocator and the
    // process loads can reach the memory the device tree occupies. QEMU's
    // aarch64 `virt` stages the tree at physical 0 and hands `kmain` that
    // address, so it is copied into a static buffer first (see `copy_boot_dtb`).
    // The results are consumed by the SMP bring-up once the MMU is on.
    #[cfg(not(feature = "integration-tests"))]
    // SAFETY: `dtb_ptr` is what QEMU handed `kmain`; `copy_boot_dtb` validates
    // the magic before reading the rest and copies into a kernel-owned buffer.
    let (boot_cpus, boot_psci) = match unsafe { copy_boot_dtb(dtb_ptr) } {
        Some(dtb) => (
            arch_common::fdt::parse_fdt_cpus(dtb),
            arch_common::fdt::parse_fdt_psci_method(dtb),
        ),
        None => (None, None),
    };

    // Page-aligned end-of-kernel: the embedded initramfs/minixfs can be
    // tens of MiB (the root image), so a fixed pad would hand the allocator
    // pages inside the kernel image. minix-raw-aarch64.ld places __kernel_end
    // right after the .minixfs section; the allocator must not touch below it.
    unsafe extern "C" {
        static __kernel_end: u8;
    }
    let kernel_end = core::ptr::addr_of!(__kernel_end) as u64;
    let kernel_end = kernel_end.div_ceil(4096) * 4096;

    // Initialize physical memory allocator.
    serial_write("initializing allocator...\n");
    let mut mmap = arch_aarch64::alloc::PhysicalMemoryMap::new();
    if kernel_end < mem_base + mem_size {
        mmap.add(kernel_end, mem_base + mem_size);
    }
    unsafe {
        arch_aarch64::alloc::init_allocator(&mmap);
    }
    // Cache the allocator geometry for the low-GB alias window: the kernel
    // builds the per-process alias tables from these values, and VM's
    // teardown walks must use the same window (VM's own copy of the arch
    // allocator is never initialized, so it queries this via kernel call
    // 62 / VM_PAGING_MEMINFO).
    arch_aarch64::alloc::set_alias_window(
        arch_aarch64::alloc::base(),
        arch_aarch64::alloc::usable_size(),
    );
    kernel_boot::print_memory_banner(mem_size, mmap.total_available());
    serial_write("allocator ready\n");

    // Set up VBAR_EL1 (exception vector table).
    let vbar = arch_aarch64::exception::vector_table_addr();
    unsafe {
        core::arch::asm!("msr vbar_el1, {vbar}", vbar = in(reg) vbar, options(nomem, nostack));
    }

    // Initialize per-CPU data.
    unsafe {
        arch_aarch64::cpulocals::init_cpulocals();
        kernel::panic::mark_cpulocals_ready();
    }

    serial_write("\nHello MINIX/AArch64!\n");

    // Initialize kernel subsystems.
    kernel::init();

    // Initialize the process table, kernel call handlers, and IPC syscalls.
    serial_write("  initializing boot processes...\n");
    unsafe {
        kernel::table::proc_init();
        kernel::system::system_init();
    }

    // Register the Proc.p_tls offset so switch_to_user loads each thread's
    // tpidr_el0 (TLS thread pointer) on context switch.
    unsafe {
        arch_aarch64::switch::set_tls_tpidr_offset(
            core::mem::offset_of!(kernel::proc::Proc, p_tls) as u64,
        );
    }

    // Initialize basic userspace syscall handlers.
    unsafe {
        kernel::syscall::init_basic_syscalls();
    }
    #[cfg(feature = "boot-test")]
    unsafe {
        kernel::syscall::register_basic_syscall(60, kernel_boot::boot_test_syscall_handler);
    }

    // Register syscall handler.
    unsafe fn aarch64_syscall_handler(nr: usize, args: &[u64; 6]) -> i64 {
        let caller = arch_aarch64::hal::current_proc();
        unsafe {
            kernel::syscall::dispatch_basic_syscall(caller as *mut kernel::proc::Proc, nr, args)
        }
    }
    arch_aarch64::exception::register_syscall_handler(aarch64_syscall_handler);

    // Register post-syscall hook for scheduler context switch.
    unsafe fn aarch64_post_syscall(frame: &mut [u8; 288]) {
        let caller = arch_aarch64::hal::current_proc() as *mut kernel::proc::Proc;
        if caller.is_null() {
            return;
        }
        // Check if process context was replaced (e.g., by exec).
        let mf = unsafe {
            (*caller)
                .p_misc_flags
                .load(core::sync::atomic::Ordering::Relaxed)
        };
        if mf & kernel::proc::MiscFlags::CONTEXT_SET.bits() != 0 {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    &raw const (*caller).p_reg as *const u8,
                    frame.as_mut_ptr(),
                    288,
                );
                // An exec'd image must not start with the replaced image's FP state.
                kernel::fpu::reset(caller);
                kernel::fpu::frame_load(caller, frame.as_mut_ptr());
                let new_cr3 = (*caller).p_seg.p_cr3;
                if new_cr3 != 0 {
                    kernel::hal::write_cr3(new_cr3);
                }
                (*caller).p_misc_flags.fetch_and(
                    !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                    core::sync::atomic::Ordering::SeqCst,
                );
            }
            return;
        }

        // Deferred quantum-expiry notify for a kernel-mode tick that landed while
        // the syscall was in flight. The timer callback returns without
        // notifying in kernel mode (SPSR != EL0t) because the syscall's IPC may
        // be mid-flight; the trap-exit boundary here is where C's
        // `switch_to_user` does it, and the process has no IPC in flight now.
        let rts0 = unsafe {
            (*caller)
                .p_rts_flags
                .load(core::sync::atomic::Ordering::Relaxed)
        };
        if rts0 == 0
            && !kernel::table::is_kernel_nr(unsafe { (*caller).p_nr })
            && unsafe { (*caller).p_cpu_time_left } == 0
        {
            unsafe { kernel::sched::proc_no_time(caller) };
        }

        let rts = unsafe {
            (*caller)
                .p_rts_flags
                .load(core::sync::atomic::Ordering::Relaxed)
        };
        // Handle PREEMPTED.
        if rts & kernel::proc::RtsFlags::PREEMPTED.bits() != 0 {
            let cleared = rts & !kernel::proc::RtsFlags::PREEMPTED.bits();
            unsafe {
                (*caller)
                    .p_rts_flags
                    .store(cleared, core::sync::atomic::Ordering::Relaxed);
            }
            if cleared == 0 {
                unsafe {
                    kernel::sched::remove_from_queue(caller);
                    kernel::sched::enqueue(caller);
                };
            }
        }

        if rts != 0 {
            // Save current process's registers from frame to p_reg.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    frame.as_ptr(),
                    &raw mut (*caller).p_reg as *mut u8,
                    288,
                );
            }
            // The frame's SIMD block is this process's FP state for the resumed frame;
            // a switch must swap it too, or the next process runs with these registers
            // (KNOWN_ISSUES item 42).
            unsafe { kernel::fpu::frame_save(caller, frame.as_ptr()) };

            if let Some(next_proc) = unsafe { kernel::sched::pick_proc() } {
                unsafe {
                    let mf = (*next_proc)
                        .p_misc_flags
                        .load(core::sync::atomic::Ordering::Relaxed);
                    if mf & kernel::proc::MiscFlags::DELIVERMSG.bits() != 0 {
                        kernel::ipc::delivermsg(next_proc);
                        let src_ep = i32::from_le_bytes([
                            (*next_proc).p_delivermsg[0],
                            (*next_proc).p_delivermsg[1],
                            (*next_proc).p_delivermsg[2],
                            (*next_proc).p_delivermsg[3],
                        ]);
                        kernel::hal::write_retval(&mut (*next_proc).p_reg, src_ep as u64);
                        (*next_proc).p_misc_flags.fetch_and(
                            !kernel::proc::MiscFlags::DELIVERMSG.bits(),
                            core::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    core::ptr::copy_nonoverlapping(
                        &raw const (*next_proc).p_reg as *const u8,
                        frame.as_mut_ptr(),
                        288,
                    );
                    kernel::fpu::frame_load(next_proc, frame.as_mut_ptr());
                    // tpidr_el0 is not part of the trap frame: reload the
                    // new thread's thread pointer on every switch so its
                    // TLS accesses land in its own block (matches x86's
                    // FS_BASE reload in restore() and RISC-V's tp in the
                    // frame). Skipped when unset, mirroring switch_to_user.
                    let tls = (*next_proc).p_tls;
                    if tls != 0 {
                        arch_aarch64::hal::set_tls_current(tls);
                    }
                    (*next_proc).p_misc_flags.fetch_and(
                        !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                        core::sync::atomic::Ordering::SeqCst,
                    );
                    let new_cr3 = (*next_proc).p_seg.p_cr3;
                    if new_cr3 != 0 {
                        kernel::hal::write_cr3(new_cr3);
                    }
                    arch_aarch64::cpulocals::set_current_proc(next_proc as u64);
                }
            } else {
                // All processes are blocked — idle until an interrupt makes
                // one runnable (matching x86's sti; hlt; cli; continue).
                // Do NOT notify PM here: that self-wakeup makes PM spin on
                // notifications (GETKSIG) while real IPC messages — such as
                // PM_FORK — sit undelivered, livelocking the system.
                //
                // Leave the caller's address space before sleeping: the caller
                // can be torn down (VM frees its page tables) while this CPU is
                // halted, and the next tick would then fetch the exception
                // vector through a live-but-emptied TTBR0 and livelock at EL1
                // (KNOWN_ISSUES item 99). The boot page table maps every kernel
                // address and is never freed; picking a process below loads its
                // CR3 before the eret.
                let boot = kernel::hal::boot_cr3();
                if boot != 0 {
                    unsafe { kernel::hal::write_cr3(boot) };
                }
                let me = unsafe { kernel::smp::cpu_id() };
                loop {
                    // Drop the BKL while sleeping so another CPU can enter the
                    // kernel, then reacquire it before resuming kernel work.
                    // Publish this CPU as idle before releasing the lock, so a
                    // cross-CPU enqueue can wake it with a schedule IPI; after
                    // the wake, look for locally queued work and then steal
                    // (pick_next_or_steal) before sleeping again.
                    unsafe {
                        kernel::hal::sched_set_cpu_idle(me, true);
                        kernel::hal::bkl_release_all();
                        // Unmask IRQ so wfi sleeps until an interrupt, then
                        // re-mask before resuming kernel work.
                        let stopped = kernel::smp::idle_timer_stop();
                        core::arch::asm!("msr daifclr, #2", options(nomem, nostack));
                        arch_aarch64::hal::hlt();
                        core::arch::asm!("msr daifset, #2", options(nomem, nostack));
                        if stopped {
                            kernel::smp::idle_timer_rearm();
                        }
                        kernel::hal::bkl_enter();
                        kernel::hal::sched_set_cpu_idle(me, false);
                    }
                    if let Some(next_proc) = unsafe { kernel::sched::pick_next_or_steal() } {
                        unsafe {
                            let mf = (*next_proc)
                                .p_misc_flags
                                .load(core::sync::atomic::Ordering::Relaxed);
                            if mf & kernel::proc::MiscFlags::DELIVERMSG.bits() != 0 {
                                kernel::ipc::delivermsg(next_proc);
                                let src_ep = i32::from_le_bytes([
                                    (*next_proc).p_delivermsg[0],
                                    (*next_proc).p_delivermsg[1],
                                    (*next_proc).p_delivermsg[2],
                                    (*next_proc).p_delivermsg[3],
                                ]);
                                kernel::hal::write_retval(&mut (*next_proc).p_reg, src_ep as u64);
                                (*next_proc).p_misc_flags.fetch_and(
                                    !kernel::proc::MiscFlags::DELIVERMSG.bits(),
                                    core::sync::atomic::Ordering::Relaxed,
                                );
                            }
                            core::ptr::copy_nonoverlapping(
                                &raw const (*next_proc).p_reg as *const u8,
                                frame.as_mut_ptr(),
                                288,
                            );
                            kernel::fpu::frame_load(next_proc, frame.as_mut_ptr());
                            let tls = (*next_proc).p_tls;
                            if tls != 0 {
                                arch_aarch64::hal::set_tls_current(tls);
                            }
                            (*next_proc).p_misc_flags.fetch_and(
                                !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                                core::sync::atomic::Ordering::SeqCst,
                            );
                            let new_cr3 = (*next_proc).p_seg.p_cr3;
                            if new_cr3 != 0 {
                                kernel::hal::write_cr3(new_cr3);
                            }
                            arch_aarch64::cpulocals::set_current_proc(next_proc as u64);
                        }
                        break;
                    }
                }
            }
        } else {
            // Caller stayed runnable — flush any message this syscall
            // staged in p_delivermsg (mini_receive's try_async path sets
            // DELIVERMSG and returns OK). x86's syscall_handler_c delivers
            // to a still-runnable caller; without this, the message sits
            // staged forever (observed: VFS never saw VFS_PM_FORK and the
            // shell's fork hung).
            let mf = unsafe {
                (*caller)
                    .p_misc_flags
                    .load(core::sync::atomic::Ordering::Relaxed)
            };
            if mf & kernel::proc::MiscFlags::DELIVERMSG.bits() != 0 {
                unsafe {
                    kernel::ipc::delivermsg(caller);
                    let src_ep = i32::from_le_bytes([
                        (*caller).p_delivermsg[0],
                        (*caller).p_delivermsg[1],
                        (*caller).p_delivermsg[2],
                        (*caller).p_delivermsg[3],
                    ]);
                    // Overwrite the syscall's OK return in x0 (offset 0)
                    // with the source endpoint.
                    let ret = src_ep as u64;
                    frame[0..8].copy_from_slice(&ret.to_ne_bytes());
                    (*caller).p_misc_flags.fetch_and(
                        !kernel::proc::MiscFlags::DELIVERMSG.bits(),
                        core::sync::atomic::Ordering::Relaxed,
                    );
                }
            }
        }
    }
    arch_aarch64::exception::register_post_syscall_hook(aarch64_post_syscall);

    // Register UART input callback.
    unsafe fn uart_input_cb(byte: u8) {
        unsafe { kernel::ser_input::push_byte(byte) };
    }
    arch_aarch64::exception::register_uart_input_callback(uart_input_cb);

    // Register timer callback for preemptive scheduling.
    unsafe fn aarch64_timer_callback(frame: &mut [u8; 288]) {
        // Full per-tick accounting (monotonic/realtime, virtual timers, load
        // average, quantum accounting) in BOTH kernel and user mode, matching
        // x86's timer_int_handler. On aarch64 `context_stop` only zeroes
        // `p_cpu_time_left`; the notify itself is issued at a safe boundary (see
        // below for a user-mode tick and `aarch64_post_syscall` for a kernel-mode
        // one), because a kernel-mode tick can land mid-syscall and would race
        // the interrupted syscall's own IPC for the process's SENDING slot.
        unsafe { kernel::clock::timer_int_handler() };

        // Timer already acknowledged by IRQ handler via timer_irq_ack().

        // Only a user-mode tick may switch here (SPSR_EL1 M[3:0] = 0 means EL0t).
        // A kernel-mode tick (EL1) can occur mid-syscall, where a context switch
        // would abandon a half-finished kernel frame; it leaves the frame alone
        // and the syscall reaches `aarch64_post_syscall`, which issues the
        // deferred quantum notify and picks the next process.
        let spsr = u64::from_ne_bytes(frame[264..272].try_into().unwrap());
        if (spsr & 0xF) != 0 {
            return;
        }

        let caller = arch_aarch64::hal::current_proc() as *mut kernel::proc::Proc;
        if caller.is_null() {
            return;
        }
        // Deferred quantum-expiry notify for a user-mode tick. This tick is safe
        // here: the interrupted process is in user mode, so it has no IPC in
        // flight. Kernel-mode ticks are handled at the syscall boundary in
        // `aarch64_post_syscall`; both exist because `kernel::clock::context_stop`
        // only zeroes `p_cpu_time_left` on aarch64 (a kernel-mode tick can land
        // mid-syscall, where notifying would race the syscall's own IPC).
        let rts0 = unsafe {
            (*caller)
                .p_rts_flags
                .load(core::sync::atomic::Ordering::Relaxed)
        };
        if rts0 == 0
            && !kernel::table::is_kernel_nr(unsafe { (*caller).p_nr })
            && unsafe { (*caller).p_cpu_time_left } == 0
        {
            unsafe { kernel::sched::proc_no_time(caller) };
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                frame.as_ptr(),
                &raw mut (*caller).p_reg as *mut u8,
                288,
            );
        }
        // The frame's SIMD block is this process's FP state for the resumed frame;
        // a switch must swap it too (KNOWN_ISSUES item 42).
        unsafe { kernel::fpu::frame_save(caller, frame.as_ptr()) };
        if let Some(next_proc) = unsafe { kernel::sched::pick_proc() } {
            if next_proc != caller {
                unsafe {
                    let mf = (*next_proc)
                        .p_misc_flags
                        .load(core::sync::atomic::Ordering::Relaxed);
                    if mf & kernel::proc::MiscFlags::DELIVERMSG.bits() != 0 {
                        kernel::ipc::delivermsg(next_proc);
                        let src_ep = i32::from_le_bytes([
                            (*next_proc).p_delivermsg[0],
                            (*next_proc).p_delivermsg[1],
                            (*next_proc).p_delivermsg[2],
                            (*next_proc).p_delivermsg[3],
                        ]);
                        kernel::hal::write_retval(&mut (*next_proc).p_reg, src_ep as u64);
                        (*next_proc).p_misc_flags.fetch_and(
                            !kernel::proc::MiscFlags::DELIVERMSG.bits(),
                            core::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    core::ptr::copy_nonoverlapping(
                        &raw const (*next_proc).p_reg as *const u8,
                        frame.as_mut_ptr(),
                        288,
                    );
                    kernel::fpu::frame_load(next_proc, frame.as_mut_ptr());
                    let tls = (*next_proc).p_tls;
                    if tls != 0 {
                        arch_aarch64::hal::set_tls_current(tls);
                    }
                    (*next_proc).p_misc_flags.fetch_and(
                        !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                        core::sync::atomic::Ordering::SeqCst,
                    );
                    let new_cr3 = (*next_proc).p_seg.p_cr3;
                    if new_cr3 != 0 {
                        kernel::hal::write_cr3(new_cr3);
                    }
                    arch_aarch64::cpulocals::set_current_proc(next_proc as u64);
                }
            } else {
                // User-mode interrupt and the caller is still the best
                // runnable process: rotate it to its queue's tail so other
                // runnable processes in the same queue (e.g. the input
                // server's SYS_SETALARM poll, woken behind a spinning
                // console reader) get a turn on the next tick instead of
                // waiting for the cycle-based quantum (~5 s at the 10 MHz
                // generic timer) to expire. EL1 interrupts are skipped
                // above, so this never touches a mid-syscall frame.
                unsafe {
                    kernel::sched::remove_from_queue(caller);
                    kernel::sched::enqueue(caller);
                }
            }
        }
    }
    arch_aarch64::exception::register_timer_callback(aarch64_timer_callback);

    // Schedule-IPI body: SGI 0 arrives on the target AP, whose GIC dispatch
    // credits that AP's slot through `smp_ipi_alive`. The IRQ handler retires
    // the GIC interrupt after this returns.
    unsafe fn aarch64_sched_ipi_handler() {
        kernel::smp::smp_ipi_alive();
    }
    // SAFETY: registered once on the BSP before any AP is started; the handler
    // only touches the per-CPU IPI counter.
    unsafe {
        arch_aarch64::exception::set_sched_ipi_handler(aarch64_sched_ipi_handler);
    }

    // Register page fault handler.
    unsafe fn aarch64_pf_handler(fault_addr: u64, error_code: u32) -> i32 {
        unsafe { kernel::vm::handle_page_fault(fault_addr, error_code) }
    }
    arch_aarch64::exception::register_page_fault_handler(aarch64_pf_handler);

    #[cfg(feature = "integration-tests")]
    {
        // Enable the MMU so copy_from_user / delivermsg perform real
        // page-table walks (BOOT_CR3 non-zero) instead of silently skipping
        // the copy. This unblocks the SENDREC payload assertions
        // (sendrec_direct, sendrec_reply_cycle) on AArch64.
        serial_write("  enabling MMU...\n");
        unsafe {
            enable_mmu();
            let boot_ttbr0: u64;
            core::arch::asm!("mrs {v}, ttbr0_el1", v = out(reg) boot_ttbr0, options(nomem, nostack));
            arch_aarch64::BOOT_CR3.store(
                boot_ttbr0 & 0x0000_FFFF_FFFF_F000,
                core::sync::atomic::Ordering::Relaxed,
            );
            // Before the next line of output: the MMU is on, so everything from here that reaches a
            // frame or a device register needs the window (`.notes/physmap.md` P4).
            kernel_boot::boot_init::install_physmap_in_boot_tables();
        }
        serial_write("  MMU enabled\n");

        serial_write("Running AArch64 integration tests...\n");
        let mut failures = kernel::tests::run_all();
        failures += unsafe { test_cntpct_advances() };
        failures += unsafe { test_pl011_output() };
        serial_write("\n");
        if failures == 0 {
            serial_write("ALL TESTS PASSED\n");
        } else {
            serial_write("FAILURES: ");
            // Print failure count as decimal digits
            let tens = failures / 10;
            let ones = failures % 10;
            if tens > 0 {
                serial_putc(b'0' + (tens as u8));
            }
            serial_putc(b'0' + (ones as u8));
            serial_write("\n");
        }
        // Exit QEMU via PSCI SYSTEM_OFF (HVC conduit); the exit code is
        // always 0, so the recipe checks the serial log for the result.
        arch_aarch64::hal::qemu_exit(failures);
    }

    #[cfg(not(feature = "integration-tests"))]
    {
        serial_write("  enabling MMU...\n");
        unsafe {
            enable_mmu();
            let boot_ttbr0: u64;
            core::arch::asm!("mrs {v}, ttbr0_el1", v = out(reg) boot_ttbr0, options(nomem, nostack));
            arch_aarch64::BOOT_CR3.store(
                boot_ttbr0 & 0x0000_FFFF_FFFF_F000,
                core::sync::atomic::Ordering::Relaxed,
            );
            // Before the next line of output: the MMU is on, so everything from here that reaches a
            // frame or a device register needs the window (`.notes/physmap.md` P4).
            kernel_boot::boot_init::install_physmap_in_boot_tables();
        }
        serial_write("  MMU enabled\n");

        // Set CPU frequency so clock::ms_2_cpu_time converts ms to cntpct_el0
        // cycles (QEMU virt generic timer = 62.5 MHz, matching
        // arch_aarch64::timer::TIMER_FREQ_HZ). Without a non-zero frequency,
        // p_cpu_time_left stays 0 after SYS_SCHEDULE and the first timer
        // tick calls proc_no_time → notify_scheduler on every tick.
        kernel::glo::cpu_set_freq(0, 62_500_000);

        // Initialize timer (uses CNTP system registers, no GIC needed).
        unsafe {
            arch_aarch64::timer::init_timer();
        }

        let boot_cfg = kernel_boot::boot_init::BootProcessConfig {
            procs: kernel_boot::boot_procs(),
            map_low_gb_dev_user: true, // AArch64: EL0 virtio-mmio window
            map_virtio_bars: false,
            map_virtio_mmio: false,
        };

        let first_proc = unsafe { kernel_boot::boot_init::load_and_prepare_all(&boot_cfg) };

        // The boot PUD[0] identity block this used to restore is gone: PUD[0] is left unmapped so
        // the user window is not covered, and the GIC is reached through the physmap.

        // Enable GIC (needed for timer PPI routing, even though the
        // timer ISR acknowledges via system registers).
        unsafe {
            enable_gic();
        }

        // Bring up the other CPUs. Discovery is the device tree's `/cpus` node
        // and `/psci` method; the start mechanism is PSCI CPU_ON. A missing
        // piece leaves the system on the BSP rather than waiting for a core that
        // will never start. The BSP is the CPU `kmain` runs on, which holds
        // logical id 0.
        {
            let raw_mpidr: u64;
            // SAFETY: MPIDR_EL1 is readable at EL1 and names this CPU.
            unsafe {
                core::arch::asm!("mrs {v}, mpidr_el1", v = out(reg) raw_mpidr, options(nomem, nostack));
            }
            // Strip the U (bit 31) and MT (bit 24) flags so the value compares
            // against a device-tree `reg`, which lists only the affinity.
            const MPIDR_FLAGS: u64 = (1 << 31) | (1 << 24);
            let bsp_mpidr = raw_mpidr & !MPIDR_FLAGS;

            let mut ncpus: u32 = 1;
            let mut mpidrs = [0u64; arch_aarch64::cpulocals::MAX_CPUS];
            mpidrs[0] = bsp_mpidr;
            let mut method = None;

            match (boot_cpus, boot_psci) {
                (Some(cpus), Some(psci_method)) => {
                    let enabled = cpus.cpus[..cpus.count]
                        .iter()
                        .filter(|c| c.enabled)
                        .count();
                    if enabled < 2 {
                        serial_write(
                            "SMP: device tree advertises no additional CPUs; running uniprocessor\n",
                        );
                    } else {
                        let cap = arch_aarch64::cpulocals::MAX_CPUS
                            .min(kernel::smp::CONFIG_MAX_CPUS);
                        let mut extras = 0usize;
                        for cpu in cpus.cpus[..cpus.count].iter() {
                            if !cpu.enabled || (cpu.hw_id & !MPIDR_FLAGS) == bsp_mpidr {
                                continue;
                            }
                            if 1 + extras >= cap {
                                break;
                            }
                            mpidrs[1 + extras] = cpu.hw_id;
                            extras += 1;
                        }
                        if extras == 0 {
                            serial_write(
                                "SMP: device tree lists no startable CPUs; running uniprocessor\n",
                            );
                        } else {
                            ncpus = (1 + extras) as u32;
                            method = Some(psci_method);
                        }
                    }
                }
                (Some(_), None) => {
                    serial_write("SMP: device tree has no /psci method; running uniprocessor\n");
                }
                (None, _) => {
                    serial_write("SMP: no usable device tree; running uniprocessor\n");
                }
            }

            serial_write("SMP: discovered ");
            serial_write_u64_dec(ncpus as u64);
            serial_write(" CPUs\n");

            // SAFETY: called once on the BSP during boot, before any AP runs;
            // `ncpus` was clamped to MAX_CPUS above.
            if unsafe { kernel::smp::smp_init_with(ncpus, 0) }.is_err() {
                serial_write("SMP: init failed; running uniprocessor\n");
                ncpus = 1;
                method = None;
                // SAFETY: same BSP-only, before-AP precondition as above.
                if unsafe { kernel::smp::smp_init_with(1, 0) }.is_err() {
                    serial_write("SMP: uniprocessor init failed\n");
                }
            }

            // Publish each logical CPU's GIC target index (which equals its
            // logical id) so the generic `smp_schedule` can address it.
            for cpu in 0..ncpus {
                kernel::smp::set_hw_id(cpu, cpu);
            }

            let online = match method {
                Some(m) if ncpus > 1 => start_aps(ncpus, &mpidrs, m),
                _ => 1,
            };

            serial_write("SMP: ");
            serial_write_u64_dec(online as u64);
            serial_write("/");
            serial_write_u64_dec(ncpus as u64);
            serial_write(" CPUs online\n");
            if online != ncpus {
                serial_write("SMP: WARNING: not all CPUs came online; continuing on the BSP\n");
            }

            // Send one schedule IPI to every AP that came online and wait for
            // each to take it. This proves the per-CPU identity (TPIDR_EL1),
            // the GICv2 SGI route and the IAR/EOIR dispatch before the
            // scheduler puts real work behind SGI 0.
            let started = online.saturating_sub(1);
            let mut acked = 0u32;
            for cpu in 1..ncpus {
                if !kernel::smp::cpu_is_ready(cpu) {
                    continue;
                }
                // SAFETY: the BSP holds the BKL here and the GIC is enabled;
                // `smp_schedule` resolves `cpu` to its target-list index.
                unsafe {
                    kernel::smp::smp_schedule(cpu);
                }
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

            // Self-check that each ready AP took a local timer tick. Every AP
            // armed its own CNTP and enabled PPI 30 in its own distributor bank
            // in `ap_main`, so a tick reaches the same IRQ handler that preempts
            // a user process on that CPU. The BSP holds no BKL here (this path
            // never calls `bkl_enter`), so the AP's IRQ handler can take the free
            // BKL while this poll spins; a CPU whose count never advances is
            // reported with the value it reached.
            let mut timer_mask = 0u32;
            let mut timer_sent = 0u32;
            let mut timer_before = [0u32; kernel::smp::CONFIG_MAX_CPUS];
            for cpu in 1..ncpus {
                if !kernel::smp::cpu_is_ready(cpu) {
                    continue;
                }
                timer_mask |= 1u32 << cpu;
                timer_before[cpu as usize] = kernel::smp::smp_timer_ticks(cpu);
                timer_sent += 1;
            }
            if timer_sent != 0 {
                // Bounded so a CPU whose timer never fires fails the check
                // instead of hanging the boot. At 100 Hz a tick lands well
                // inside this budget.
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

        // Enable the PL011 RX interrupt so piped bursts drain into the
        // ser_input ring promptly (via el1_irq_handler_c) instead of
        // overrunning the RX FIFO between timer ticks.
        arch_aarch64::hal::enable_rx_interrupt();

        let next_proc = unsafe { kernel_boot::boot_init::enqueue_and_start(&boot_cfg, first_proc) };

        // Enable interrupt routing.
        unsafe {
            core::arch::asm!("msr daifclr, #2", options(nomem, nostack)); // Unmask IRQ
        }

        // Invalidate entire I-cache to handle VIPT aliasing between
        // identity VA used for code loading and runtime VA (0x1000000+).
        unsafe {
            core::arch::asm!("ic ialluis", options(nostack));
            core::arch::asm!("dsb ish", options(nostack));
            core::arch::asm!("isb", options(nostack));
        }

        serial_write("  switching to userspace...\n");
        unsafe {
            // The process entered here has no saved FP image yet; restoring it
            // gives it a zeroed one rather than whatever the boot code left in the
            // hardware q registers. Later entries go through the post-syscall
            // hook, which swaps the frame's SIMD block itself.
            kernel::fpu::restore(next_proc as *mut kernel::proc::Proc);
            // Publish the BSP's current process before entering it: `steal_proc`
            // on an AP skips whoever is running here, and `enqueue`'s preemption
            // check needs a current.
            arch_aarch64::cpulocals::set_current_proc(next_proc as u64);
            // The boot layout is fixed until now; from here user processes may be
            // balanced across CPUs. The boot and kernel suites assert a
            // deterministic single-CPU userspace (and their marker is written
            // from the BSP while an AP could be printing), so placement stays off
            // in those builds; the `smp-exec` gate covers it in the real image.
            #[cfg(not(any(feature = "boot-test", feature = "integration-tests")))]
            kernel::sched::enable_placement();
            arch_aarch64::switch::switch_to_user(next_proc as *const u8);
        }
        // switch_to_user never returns — we should never reach here.
        #[allow(unreachable_code)]
        {
            boot_abort("switch_to_user returned");
        }
    }
}

/// AArch64 hardware tests: generic timer (CNTP) + PL011 UART.
///
/// Runs inside the integration build after the shared kernel suite. These
/// probe the actual device/register paths (via the MMU identity map) rather
/// than the hal wrappers the shared tests use.

/// Generic timer: cntpct_el0 must advance and cntfrq_el0 must report a sane
/// frequency — the hardware-level equivalent of monotonic_advances.
#[cfg(feature = "integration-tests")]
unsafe fn test_cntpct_advances() -> u32 {
    unsafe {
        let freq: u64;
        core::arch::asm!("mrs {v}, cntfrq_el0", v = out(reg) freq, options(nomem, nostack));
        if freq < 1_000_000 || freq > 1_000_000_000 {
            serial_write("  FAIL: cntfrq_el0 unexpected frequency\n");
            return 1;
        }
        let t1 = arch_aarch64::hal::read_cycles(); // cntpct_el0
        let mut t2 = t1;
        let mut spins = 0usize;
        while t2 == t1 && spins < 1_000_000 {
            core::hint::spin_loop();
            t2 = arch_aarch64::hal::read_cycles();
            spins += 1;
        }
        if t2 <= t1 {
            serial_write("  FAIL: cntpct_el0 should advance\n");
            return 1;
        }
        serial_write("  OK generic timer cntpct_el0 advances\n");
    }
    0
}

/// PL011 UART: direct register access (bypassing hal) — the FR register must
/// read as a valid device (not all-ones), and the TX FIFO must accept a byte.
#[cfg(feature = "integration-tests")]
unsafe fn test_pl011_output() -> u32 {
    // Through the physmap: this runs after `install_physmap_in_boot_tables`, and the low 1 GiB is
    // not identity-mapped any more.
    let dr = kernel::hal::phys_to_virt(0x0900_0000) as *mut u8;
    let fr = kernel::hal::phys_to_virt(0x0900_0018) as *const u32;
    const FR_TXFF: u32 = 1 << 5;
    unsafe {
        if core::ptr::read_volatile(fr) == 0xFFFF_FFFF {
            serial_write("  FAIL: PL011 not present\n");
            return 1;
        }
        let mut spins = 0usize;
        while core::ptr::read_volatile(fr) & FR_TXFF != 0 && spins < 100_000 {
            spins += 1;
        }
        core::ptr::write_volatile(dr, b'@');
        serial_write("  OK PL011 output\n");
    }
    0
}

/// Enable the MMU with a minimal identity-mapped page table.
/// Uses 1GB blocks at PUD level — 32 descriptors covering 0..32 GiB.
#[cfg(target_arch = "aarch64")]
unsafe fn enable_mmu() {
    const TABLE_DESC: u64 = 0x3;
    const BLOCK_FLAGS: u64 = 0b01u64 | (0b11 << 8) | (1 << 10);

    // Configure MAIR_EL1 so Attr0 is normal cacheable memory.
    unsafe {
        core::arch::asm!("msr mair_el1, {v}", v = in(reg) 0x44FFu64, options(nostack));
    }

    // Configure MAIR_EL1: memory attribute indirection register.
    // Attr0 = 0xFF: Normal memory, Inner/Outer WB/WA, non-transient, R/W allocate.
    // Attr1 = 0x44: Normal memory, Inner/Outer non-cacheable.
    // Attr2 = 0x00: Device-nGnRnE.
    unsafe {
        core::arch::asm!("msr mair_el1, {v}", v = in(reg) 0x44FFu64, options(nostack));
    }

    let pgd = arch_aarch64::alloc::alloc_phys_page().expect("PGD alloc");
    let pud = arch_aarch64::alloc::alloc_phys_page().expect("PUD alloc");

    // Zero both tables.
    for i in 0..512 {
        unsafe {
            core::ptr::write_volatile((pgd as *mut u64).add(i), 0);
            core::ptr::write_volatile((pud as *mut u64).add(i), 0);
        }
    }

    // PGD[0] → PUD.
    unsafe {
        core::ptr::write_volatile(pgd as *mut u64, pud | TABLE_DESC);
    }

    // PUD[i] = 1 GB normal-memory block at PA i<<30, covering 1..32 GiB — the kernel's identity
    // window, which also bounds the physical memory the allocator can hand out (`pte_is_valid_phys`
    // checks it).
    //
    // PUD[0] (0..1 GiB) is deliberately left unmapped. That range *is* the AArch64 user window
    // (`MAX_USER_ADDRESS` is the RAM base), so a kernel identity block over it is exactly the
    // overlap `.notes/physmap.md` P4 removes. It was needed only because `kernel-boot`'s own
    // `serial_write`/`serial_putc` wrote the PL011 at its physical address (0x0900_0000 /
    // 0x0900_0018) on every print, so the first message after the MMU came on took a translation
    // fault at 0x0900_0018 once the block went — a `-d int` trace names it (ESR 0x96000005). Those
    // two now go through `arch_aarch64::hal::serial_write_byte`, which is raw while the MMU is off
    // and physmap-based after, so the block can go. The GIC (`enable_gic`) and this file's PL011
    // test take the same route.
    for i in 1..32u64 {
        unsafe {
            core::ptr::write_volatile((pud as *mut u64).add(i as usize), (i << 30) | BLOCK_FLAGS);
        }
    }

    // Publish the finished root for the APs; `ap_main` loads it with Acquire.
    // `pgd` is a page-aligned physical (table) address, which the identity
    // window also makes a valid virtual address.
    BOOT_PGD.store(pgd, core::sync::atomic::Ordering::Release);

    // Barriers + TLB invalidation + set TTBR0 + enable MMU.
    unsafe {
        core::arch::asm!(
            "dsb  sy",
            "msr  ttbr0_el1, {pgd}",
            "isb",
            "tlbi vmalle1is",
            "dsb  ish",
            "isb",
            pgd = in(reg) pgd,
        );
    }

    unsafe {
        core::arch::asm!(
            "mrs  {tmp}, sctlr_el1",
            "orr  {tmp}, {tmp}, #1",
            "msr  sctlr_el1, {tmp}",
            "isb",
            tmp = out(reg) _,
        );
    }

    unsafe {
        core::arch::asm!("ic   ialluis", "dsb  sy", "isb",);
    }
}

/// Enable GICv2 for timer (PPI 30) and UART (SPI 33) interrupts.
#[cfg(not(feature = "integration-tests"))]
unsafe fn enable_gic() {
    // Through the physmap. The GIC is below the RAM base, and the low 1 GiB is not identity-mapped
    // in the boot tables any more — that range *is* the AArch64 user window (`.notes/physmap.md` P4). This
    // runs after `install_physmap_in_boot_tables`, so the window is there.
    let gicd_base = kernel::hal::phys_to_virt(0x0800_0000) as *mut u32;
    let gicc_base = kernel::hal::phys_to_virt(0x0801_0000) as *mut u32;

    // Enable GIC distributor.
    unsafe {
        core::ptr::write_volatile(gicd_base, 1); // GICD_CTLR = Enable
    }

    // Enable CPU interface.
    unsafe {
        core::ptr::write_volatile(gicc_base, 1); // GICC_CTLR = Enable
    }

    // Set priority mask to allow all interrupts.
    unsafe {
        core::ptr::write_volatile(gicc_base.add(0x04 / 4), 0xFF); // GICC_PMR
    }

    // Enable PPI 30 (timer) in GICD_ISENABLER0.
    unsafe {
        core::ptr::write_volatile(gicd_base.add(0x100 / 4), 1 << 30);
    }

    // Enable SPI 33 (UART) in GICD_ISENABLER1.
    unsafe {
        core::ptr::write_volatile(gicd_base.add(0x104 / 4), 1 << 1); // SPI 33 = bit 1 of word 1
    }

    // Enable SGI 0 (schedule IPI) in the distributor. One write covers every
    // PE; each AP enables its own banked CPU interface in `ap_main`.
    // SAFETY: the distributor is enabled above and the physmap maps it.
    unsafe {
        arch_aarch64::gic::enable_sgi(0);
    }
}

/// Panic handler.
#[cfg(not(test))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    kernel::panic::handle(info)
}
