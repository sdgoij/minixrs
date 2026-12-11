// RISC-V64 kernel boot entry code, shared by the normal/boot-test/
// integration-test bins. The crate-level attributes live in the wrapper
// bins (riscv64_main.rs / riscv64_boot.rs / riscv64_test.rs).

#[cfg(not(test))]
use core::panic::PanicInfo;

use core::arch::global_asm;
use kernel_boot::boot_abort;
#[cfg(feature = "integration-tests")]
use kernel_boot::serial_putc;
use kernel_boot::serial_write;
#[cfg(not(feature = "integration-tests"))]
use kernel_boot::serial_write_u64_dec;

// _start entry point — called by QEMU/OpenSBI.
// a0 = hart ID, a1 = DTB pointer.
global_asm!(
    r#"
.section .text.boot, "ax"
.globl _start

_start:
    # Set up the boot/trap kernel stack (64 KiB reserved at the start of
    # .bss, so it is in RAM for any guest size). The old fixed 0x8FC00000
    # sat at 252 MiB and faulted before any output below 256 MiB RAM.
    la      sp, __boot_stack_top

    # Clear BSS
    la      t0, __bss_start
    la      t1, __bss_end
    bge     t0, t1, 2f
1:
    sd      zero, 0(t0)
    addi    t0, t0, 8
    blt     t0, t1, 1b
2:

    # Call kmain(hart_id, dtb_ptr)
    mv      a0, a0
    mv      a1, a1
    call    kmain

    # Should never reach here
    wfi
    j       _start
"#
);

// BSS and initramfs symbols are defined by the custom linker script
// (tools/minix-raw-riscv64.ld).

/// Kernel stack tops for the application processors, one per logical CPU and
/// filled by the BSP before `sbi_hart_start`.
///
/// The AP entry reads this table with paging still disabled, so the address of
/// the array is its link (physical) address and the stored tops are physical
/// addresses from the frame allocator. QEMU virt maps RAM starting at 2 GiB
/// identity, which the boot page table carries as a 1 GiB leaf.
#[cfg(not(feature = "integration-tests"))]
static AP_STACK_TOP: [core::sync::atomic::AtomicU64; arch_riscv64::cpulocals::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; arch_riscv64::cpulocals::MAX_CPUS];

/// Entry point SBI's HSM `hart_start` jumps to.
///
/// SBI enters here in S-mode with `a0 = hart id`, `a1 = opaque` (the logical id
/// the BSP passed), the MMU off and `sstatus.SIE = 0`. It must not run `_start`,
/// which clears BSS, so it installs this logical CPU's stack from
/// [`AP_STACK_TOP`] as the first instruction that touches memory.
#[cfg(not(feature = "integration-tests"))]
#[unsafe(no_mangle)]
#[unsafe(naked)]
unsafe extern "C" fn ap_entry() -> ! {
    core::arch::naked_asm!(
        "la      t0, {stacks}",
        "slli    t1, a1, 3",
        "add     t0, t0, t1",
        "ld      sp, 0(t0)",
        "call    {main}",
        "1:",
        "wfi",
        "j       1b",
        stacks = sym AP_STACK_TOP,
        main = sym ap_main,
    );
}

/// Per-hart setup an application processor runs before it halts.
///
/// The logical id is authoritative here: S-mode cannot read `mhartid` (an
/// M-mode CSR), and the BSP put the logical id in `opaque` precisely so the AP
/// does not need a hart-to-logical mapping. This hart publishes that id and its
/// kernel-stack top into `PERCPU[logical]` before it marks itself ready.
#[cfg(not(feature = "integration-tests"))]
extern "C" fn ap_main(hart: u64, logical: u64) -> ! {
    // SAFETY: `ap_entry` set `sp` from AP_STACK_TOP before this call, and each
    // operation below is ring-S setup for this hart. The MMU is still off, so
    // this code, its stack and the statics are reached at identity (physical)
    // addresses.
    unsafe {
        let root = arch_riscv64::BOOT_CR3.load(core::sync::atomic::Ordering::Relaxed);
        if root != 0 {
            // The AP shares the BSP's boot page table: kernel text, the physmap
            // and this hart's stack are identity mapped in it.
            arch_riscv64::boot::enable_mmu(root);
        }

        // The trap entry builds its frame below the interrupted SP and reads
        // sscratch to tell a U-mode trap (sscratch = this hart's stack top) from
        // an S-mode one (sscratch = 0). Installing the vector is what lets this
        // hart's own timer and SBI software interrupts reach the handler instead
        // of jumping to address 0.
        let trap_vec = arch_riscv64::trap_asm::trap_vector_addr();
        core::arch::asm!("csrw stvec, {addr}", addr = in(reg) trap_vec, options(nomem, nostack));

        // Publish this hart's identity by explicit index before it is used:
        // `current_cpu_index` finds the logical id from `sp`, so the stack top
        // and hart id have to be in `PERCPU[logical]` first. The top is the
        // AP_STACK_TOP the BSP filled, which `ap_entry` loaded into `sp`.
        let stack_top = AP_STACK_TOP
            .get(logical as usize)
            .map(|s| s.load(core::sync::atomic::Ordering::Relaxed))
            .unwrap_or(0);
        arch_riscv64::cpulocals::publish_identity(logical as usize, hart as u32, stack_top);

        // sscratch is 0 while in S-mode; a U-mode trap re-arms it to the top.
        core::arch::asm!("csrw sscratch, zero", options(nomem, nostack));

        // Arm this hart's own local timer. `stimecmp` and `sie` are per-hart
        // CSRs, so the BSP's boot-time `init_timer` covers only hart 0; each AP
        // must program its own or a CPU-bound process placed here never
        // preempts. `init_timer` also sets `sie.STIE`, which is the half that
        // makes the deadline a real interrupt.
        arch_riscv64::clint::init_timer(100);
    }

    kernel::smp::ap_mark_ready(logical as u32);

    // Enable the supervisor software interrupt (`sie.SSIE`, for the BSP's SBI
    // IPIs) and global interrupts (`sstatus.SIE`). The local timer armed above
    // already set `sie.STIE`, so both the timer and the software interrupt can
    // wake this hart. The IPI is latched in `sip.SSIP`, so one that arrives just
    // before this still delivers once SIE flips.
    // SAFETY: ring-S CSR writes for this hart, whose trap vector is installed
    // above; enabling interrupts only lets the registered timer and IPI handlers
    // run.
    unsafe {
        core::arch::asm!("csrs sie, 2", options(nomem, nostack)); // SSIE
        core::arch::asm!("csrs sstatus, 2", options(nomem, nostack)); // SIE
    }

    // Run the scheduler loop, the same shape as x86's and aarch64's `ap_main`:
    // hold the BKL while picking, and enter whatever is queued on this CPU or
    // stolen from the BSP with `switch_to_user`, which releases the whole lock
    // depth and never returns. Once a process runs, its own post-syscall and
    // fault exits pick the next one. Idle with the BKL released and SIE on, so
    // either the SBI software interrupt or the local timer tick can wake it;
    // `bkl_release_all` restores the SIE=1 this hart set above.
    unsafe {
        kernel::hal::bkl_enter();
    }
    // Whether SATP already holds the boot page table. Set when this hart first
    // goes idle, so the write (and its `sfence.vma`) happens once and not once
    // per timer tick while the hart stays idle.
    let mut on_boot = false;
    loop {
        match unsafe { kernel::sched::pick_next_or_steal() } {
            Some(next) => unsafe {
                crate::serial_write("SMP: AP user entry\r\n");
                arch_riscv64::cpulocals::set_current_proc(next as u64);
                kernel::fpu::restore(next);
                arch_riscv64::switch::switch_to_user(next as *const u8)
            },
            None => {
                let me = unsafe { kernel::smp::cpu_id() };
                unsafe {
                    // An idle hart must not keep a user address space in SATP.
                    // The process this hart last ran can exit while it sleeps,
                    // and VM then frees and reuses its page tables; the next
                    // tick would fault on the trap vector through a
                    // live-but-emptied SATP and loop in the trap handler
                    // (KNOWN_ISSUES item 99). The boot page table maps every
                    // kernel address and is never freed.
                    if !on_boot {
                        let boot = kernel::hal::boot_cr3();
                        if boot != 0 {
                            kernel::hal::write_cr3(boot);
                        }
                        on_boot = true;
                    }
                    kernel::hal::sched_set_cpu_idle(me, true);
                    kernel::hal::bkl_release_all();
                    // SIE is on here (this hart enabled it above and
                    // `bkl_release_all` restores that state), so `wfi` sleeps
                    // until the SBI software interrupt wakes it (or the local
                    // timer tick, before the idle-stop flag is set).
                    let stopped = kernel::smp::idle_timer_stop();
                    core::arch::asm!("wfi", options(nomem, nostack));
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
/// `hw_ids[logical]` is each CPU's hart id, with index 0 the BSP. Each AP gets
/// a 64 KiB kernel stack from the frame allocator, then `sbi_hart_start` enters
/// [`ap_entry`] on it. A hart that cannot be started, or does not mark itself
/// ready before the bounded timeout, is skipped so the boot continues on the
/// CPUs that did come up.
#[cfg(not(feature = "integration-tests"))]
fn start_aps(ncpus: u32, hw_ids: &[u64]) -> u32 {
    /// 16 pages = 64 KiB, matching the BSP's boot stack.
    const STACK_PAGES: usize = 16;
    /// QEMU virt's timebase is 10 MHz (the assumption `clint::init_timer`
    /// encodes), so this is a five-second bound: a hart that has not marked
    /// itself ready by then is not going to.
    const READY_TIMEOUT_TICKS: u64 = 50_000_000;

    let mut online = 1u32;

    for cpu in 1..ncpus {
        let Some(&hart) = hw_ids.get(cpu as usize) else {
            continue;
        };

        let Some(stack) = arch_riscv64::alloc::alloc_phys_contig(STACK_PAGES) else {
            serial_write("SMP: cpu ");
            serial_write_u64_dec(cpu as u64);
            serial_write(" stack unavailable; skipping\n");
            continue;
        };
        // The caller clamps `ncpus` to MAX_CPUS, so `cpu` is in bounds. The
        // stored top is a physical address, which the BSP's identity map also
        // makes the address `ap_entry` reads with the AP's MMU off.
        AP_STACK_TOP[cpu as usize].store(
            stack + (STACK_PAGES as u64) * 4096,
            core::sync::atomic::Ordering::Release,
        );
        // Publish the stack top before the hart can be entered.
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);

        let entry = ap_entry as *const () as u64;
        // SAFETY: `entry` is this kernel's own `ap_entry` at its link (physical)
        // address, and `hart` came from the device tree's enabled CPU list.
        if let Err(err) = unsafe { arch_riscv64::sbi::hart_start(hart, entry, cpu as u64) } {
            serial_write("SMP: hart ");
            serial_write_u64_dec(hart);
            serial_write(" did not start (SBI ");
            serial_write_u64_dec(err);
            serial_write("); skipping\n");
            continue;
        }

        let start = arch_riscv64::clint::read_time();
        let mut ready = false;
        while arch_riscv64::clint::read_time().wrapping_sub(start) < READY_TIMEOUT_TICKS {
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

/// Poll the global schedule-IPI acknowledgement counter until at least
/// `expected` IPIs have been taken, or the spin budget runs out.
///
/// The counter is global because S-mode cannot read `mhartid`, so this chunk
/// proves an AP reaches its trap handler without attributing the ack to a
/// particular hart; a per-CPU counter arrives with the per-CPU identity in M5.
/// Returns the number acknowledged, capped at `expected` so a stray IPI cannot
/// inflate the count the caller prints.
#[cfg(not(feature = "integration-tests"))]
fn wait_ipi_global(expected: u32) -> u32 {
    // The same bound the x86 schedule-IPI poll uses: long enough for an AP still
    // in its bring-up tail, short enough that a dead AP fails quickly.
    const SPIN_LIMIT: u32 = 200_000_000;
    let mut spins = 0u32;
    while spins < SPIN_LIMIT {
        if kernel::smp::smp_ipi_alive_global_count() >= expected {
            return expected;
        }
        spins += 1;
        core::hint::spin_loop();
    }
    kernel::smp::smp_ipi_alive_global_count().min(expected)
}

/// RISC-V64 kernel main entry.
///
/// # Safety
///
/// Must be called once on the boot hart in S-mode, with a0=hart_id and a1=dtb_ptr.
#[cfg(not(test))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn kmain(hart_id: u64, dtb_ptr: u64) -> ! {
    // Only hart 0 proceeds
    if hart_id != 0 {
        loop {
            unsafe {
                core::arch::asm!("wfi", options(nomem, nostack));
            }
        }
    }

    #[cfg(feature = "integration-tests")]
    let _ = dtb_ptr;

    // Parse FDT for memory information
    // (skip FDT parsing for integration tests — uses fixed 256MB fallback)
    #[cfg(not(feature = "integration-tests"))]
    let (mem_base, mem_size) =
        if let Some(info) = unsafe { arch_riscv64::boot::parse_fdt_memory(dtb_ptr as *const u8) } {
            info
        } else {
            // Fallback: assume standard QEMU virt layout with 256MB RAM
            (0x80000000u64, 256 * 1024 * 1024)
        };
    #[cfg(feature = "integration-tests")]
    let (mem_base, mem_size) = (0x80000000u64, 256 * 1024 * 1024);

    // Cap at the boot identity map (32 GiB of 1 GiB huge pages); anything the
    // FDT reports above that isn't mapped and would fault on access.
    let mem_size = mem_size.min(0x8_0000_0000 - mem_base);

    // Page-aligned end-of-kernel: the embedded initramfs/minixfs can be
    // tens of MiB (the root image), so a fixed pad would hand the allocator
    // pages inside the kernel image. minix-raw-riscv64.ld places __kernel_end
    // right after the .minixfs section; the allocator must not touch below it.
    unsafe extern "C" {
        static __kernel_end: u8;
    }
    let kernel_end = core::ptr::addr_of!(__kernel_end) as u64;
    let kernel_end = kernel_end.div_ceil(4096) * 4096;

    let mut mmap = arch_riscv64::alloc::PhysicalMemoryMap::new();
    if kernel_end < mem_base + mem_size {
        mmap.add(kernel_end, mem_base + mem_size);
    }
    unsafe {
        arch_riscv64::alloc::init_allocator(&mmap);
    }

    kernel_boot::print_memory_banner(mem_size, mmap.total_available());

    // Set up STVEC to point to the trap vector
    let trap_vec = arch_riscv64::trap_asm::trap_vector_addr();
    unsafe {
        core::arch::asm!("csrw stvec, {addr}", addr = in(reg) trap_vec, options(nomem, nostack));
    }

    // Initialize sscratch to 0 BEFORE enabling any interrupts. The trap entry
    // treats a nonzero sscratch as a U-mode kernel-stack top, so a stray S-mode
    // trap before the identity is published must find 0 here rather than
    // whatever OpenSBI left.
    unsafe {
        core::arch::asm!("csrw sscratch, zero", options(nomem, nostack));
    }

    // Initialize per-CPU data (tp) and publish this hart's logical id and
    // kernel-stack top by explicit index. `tp` points at CPU 0's block, but
    // `current_cpu_index` finds the CPU from `sp`, so the kernel-stack top has
    // to be written here.
    unsafe extern "C" {
        static __boot_stack_top: u8;
    }
    unsafe {
        arch_riscv64::cpulocals::init_cpulocals();
        let boot_stack_top = core::ptr::addr_of!(__boot_stack_top) as u64;
        arch_riscv64::cpulocals::publish_identity(0, hart_id as u32, boot_stack_top);
        kernel::panic::mark_cpulocals_ready();
    }

    serial_write("\nHello MINIX/RISC-V!\n");

    // Initialize kernel subsystems
    kernel::init();

    // Initialize the process table, kernel call handlers, and IPC syscalls.
    // These mirror x86_64's boot_init sequence (main.rs).
    unsafe {
        kernel::table::proc_init();
        kernel::system::system_init();
        // IPC syscalls are already registered by init_basic_syscalls below.
    }

    // Initialize basic userspace syscall handlers
    unsafe {
        kernel::syscall::init_basic_syscalls();
    }
    #[cfg(feature = "boot-test")]
    unsafe {
        kernel::syscall::register_basic_syscall(60, kernel_boot::boot_test_syscall_handler);
    }
    unsafe {
        // Wrap the kernel dispatcher to supply the caller from CPU locals.
        unsafe fn riscv_syscall_handler(nr: usize, args: &[u64; 6]) -> i64 {
            let caller = arch_riscv64::hal::current_proc();
            unsafe {
                kernel::syscall::dispatch_basic_syscall(caller as *mut kernel::proc::Proc, nr, args)
            }
        }
        arch_riscv64::trap::register_syscall_handler(riscv_syscall_handler);
    }
    unsafe {
        // Post-syscall hook: if current process is blocked (e.g., on IPC),
        // pick a new runnable process and overwrite the trap frame.
        unsafe fn riscv_post_syscall(frame: &mut [u8; 296]) {
            let caller = arch_riscv64::hal::current_proc() as *mut kernel::proc::Proc;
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
                    // Copy caller's (new) p_reg into the trap frame.
                    core::ptr::copy_nonoverlapping(
                        &raw const (*caller).p_reg as *const u8,
                        frame.as_mut_ptr(),
                        256,
                    );
                    // Restore t6 (x31) from its dedicated slot.
                    frame[248..256].copy_from_slice(&(*caller).p_t6.to_ne_bytes());
                    let p_reg = &raw const (*caller).p_reg;
                    let sepc_bytes = core::ptr::read(p_reg as *const [u8; 8]);
                    frame[256..264].copy_from_slice(&sepc_bytes);
                    let sst_bytes = core::ptr::read(p_reg.add(248) as *const [u8; 8]);
                    frame[264..272].copy_from_slice(&sst_bytes);
                    // Load new page table
                    let new_cr3 = (*caller).p_seg.p_cr3;
                    if new_cr3 != 0 {
                        kernel::hal::write_cr3(new_cr3);
                    }
                    // Clear the flag
                    (*caller).p_misc_flags.fetch_and(
                        !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                        core::sync::atomic::Ordering::SeqCst,
                    );
                    // An exec'd image must not start with the replaced image's registers.
                    kernel::fpu::restore(caller);
                }
                return;
            }

            // Deferred quantum-expiry notify. On riscv64 the timer tick runs
            // inside this trap handler, so `kernel::clock::context_stop` only
            // zeroes `p_cpu_time_left` there rather than calling
            // `notify_scheduler` mid-syscall, where the kernel's send would race
            // an in-flight `mini_send`/`mini_receive` for the process's SENDING
            // slot. Do it here, at the syscall/trap-exit boundary, where the
            // process has no IPC in flight: the riscv64 equivalent of C's
            // `switch_to_user` proc_no_time call. `proc_no_time` renews the
            // quantum for a kernel-scheduled process and notifies SCHED for a
            // preemptible user process (setting NO_QUANTUM and dequeuing it),
            // so the `rts` read below then picks a new process.
            let caller_rts = unsafe {
                (*caller)
                    .p_rts_flags
                    .load(core::sync::atomic::Ordering::Relaxed)
            };
            if caller_rts == 0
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
            // Handle PREEMPTED: clear the flag and re-enqueue if no other
            // blocking flags remain (matching x86-64 syscall return path).
            if rts & kernel::proc::RtsFlags::PREEMPTED.bits() != 0 {
                let cleared = rts & !kernel::proc::RtsFlags::PREEMPTED.bits();
                unsafe {
                    (*caller)
                        .p_rts_flags
                        .store(cleared, core::sync::atomic::Ordering::Relaxed);
                }
                if cleared == 0 {
                    // Use remove_from_queue first to avoid double-enqueue
                    // when the process was already in the run queue (e.g.,
                    // PREEMPTED set by proc_no_time while the process was
                    // still in the queue).
                    unsafe {
                        kernel::sched::remove_from_queue(caller);
                        kernel::sched::enqueue(caller);
                    };
                }
                // Fall through to pick a new process.
            }
            if rts != 0 {
                // Current process blocked or preempted — pick a new one.
                // Keep its live FP registers first: the frame copy below is only
                // the integer half of the state, and the process chosen further
                // down will overwrite the registers this one left there.
                unsafe { kernel::fpu::save(caller) };
                // FIRST: save current process's registers from the trap frame
                // to its p_reg.  The trap frame holds the register state at
                // the time of the ecall; without saving it, the current
                // process loses its register state (including syscall args
                // like a1=buffer pointer) when we overwrite the frame below.
                //
                // CRITICAL: p_reg layout differs from trap frame layout:
                //   frame[x]   = RISC-V GPRs x0..x31 (offsets 0..248)
                //                + sepc (256) + sstatus (264) + scause (272)
                //   p_reg[x]   = sepc (0), ra (8), ..., sstatus (248)
                //
                // We must save each field carefully:
                // 1. frame[0..256] (GPRs x0..x31) → p_reg[0..256]
                //    But frame[0..8] = x0 (0), which overwrites p_reg sepc!
                //    Fixed below.
                // 2. frame[248..256] = t6 (x31) overwrites p_reg[248..256] (sstatus!)
                //    Fixed below — t6 is kept in the dedicated p_t6 slot.
                // 3. frame[256..264] = sepc → p_reg[0..8]
                // 4. frame[264..272] = sstatus → p_reg[248..256]
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        frame.as_ptr(),
                        &raw mut (*caller).p_reg as *mut u8,
                        256,
                    );
                    // Save t6 (x31) — p_reg[248..256] holds sstatus, not t6.
                    (*caller).p_t6 = u64::from_ne_bytes(frame[248..256].try_into().unwrap());
                    // Save sepc from frame[256..264] into p_reg[0..8]
                    core::ptr::copy_nonoverlapping(
                        frame.as_ptr().add(256),
                        &raw mut (*caller).p_reg as *mut u8,
                        8,
                    );
                    // Save sstatus from frame[264..272] into p_reg[248..256],
                    // whatever mode the trap came from. This must NOT be gated
                    // on SPP: an S-mode trap here is a user page fault taken
                    // inside the kernel's own copy (the kernel walks the
                    // current page table, so a not-yet-resident user page
                    // faults in S-mode), and that process has to be resumed in
                    // S-mode with its own SPP=1 sstatus. Leaving the user's
                    // sstatus in place instead makes the trap exit return the
                    // process to U-mode at a kernel address.
                    core::ptr::copy_nonoverlapping(
                        frame.as_ptr().add(264),
                        (&raw mut (*caller).p_reg as *mut u8).add(248),
                        8,
                    );
                }

                if let Some(next_proc) = unsafe { kernel::sched::pick_proc() } {
                    unsafe {
                        // Deliver any pending IPC message to the target
                        // process's user buffer before switching to it.
                        let mf = (*next_proc)
                            .p_misc_flags
                            .load(core::sync::atomic::Ordering::Relaxed);
                        if mf & kernel::proc::MiscFlags::DELIVERMSG.bits() != 0 {
                            kernel::ipc::delivermsg(next_proc);
                            // Set a0 (return value) to source endpoint.
                            // Use hal::write_retval which knows the arch-
                            // specific offset (a0 at +80 on RISC-V, rax
                            // at +0 on x86_64).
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

                        // Copy new process's p_reg into frame[0..256]
                        core::ptr::copy_nonoverlapping(
                            &raw const (*next_proc).p_reg as *const u8,
                            frame.as_mut_ptr(),
                            256,
                        );
                        // Restore t6 (x31) from its dedicated slot.
                        frame[248..256].copy_from_slice(&(*next_proc).p_t6.to_ne_bytes());
                        // Copy sepc from p_reg[0..8] to frame[256..264]
                        let p_reg = &raw const (*next_proc).p_reg;
                        let sepc_bytes = core::ptr::read(p_reg as *const [u8; 8]);
                        frame[256..264].copy_from_slice(&sepc_bytes);
                        // Copy sstatus from p_reg[248..256] to frame[264..272]
                        let sst_bytes = core::ptr::read(p_reg.add(248) as *const [u8; 8]);
                        frame[264..272].copy_from_slice(&sst_bytes);
                        // Consume CONTEXT_SET: loading the exec'd p_reg into
                        // the frame fulfills it. If left set, the exec'd
                        // process's first syscall re-loads p_reg (sepc = entry)
                        // and restarts, re-running that syscall.
                        (*next_proc).p_misc_flags.fetch_and(
                            !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                            core::sync::atomic::Ordering::SeqCst,
                        );
                        // Load new process's page table
                        let new_cr3 = (*next_proc).p_seg.p_cr3;
                        if new_cr3 != 0 {
                            kernel::hal::write_cr3(new_cr3);
                        }
                        // Update current process pointer
                        arch_riscv64::cpulocals::set_current_proc(next_proc as u64);
                        kernel::fpu::restore(next_proc);
                    }
                } else {
                    // No runnable processes — all blocked on IPC.
                    // First save current process's registers (same reason as above).
                    // Must also save sstatus from frame[264..272] to p_reg[248..256].
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            frame.as_ptr(),
                            &raw mut (*caller).p_reg as *mut u8,
                            256,
                        );
                        // Save t6 (x31) — p_reg[248..256] holds sstatus, not t6.
                        (*caller).p_t6 = u64::from_ne_bytes(frame[248..256].try_into().unwrap());
                        // Save sepc from frame[256..264] into p_reg[0..8] (x0 slot)
                        core::ptr::copy_nonoverlapping(
                            frame.as_ptr().add(256),
                            &raw mut (*caller).p_reg as *mut u8,
                            8,
                        );
                        // Save sstatus from frame[264..272] into p_reg[248..256]
                        // unconditionally — see the note in the branch above for
                        // why gating this on SPP breaks an S-mode resume.
                        core::ptr::copy_nonoverlapping(
                            frame.as_ptr().add(264),
                            (&raw mut (*caller).p_reg as *mut u8).add(248),
                            8,
                        );
                    }

                    // All processes are blocked — idle until an interrupt
                    // makes one runnable (matching x86's sti; hlt; cli and
                    // the AArch64 post-syscall loop). Do NOT notify PM here:
                    // that self-wakeup makes PM spin on GETKSIG notifications
                    // while real IPC messages (e.g. VFS_PM_FORK_REPLY) sit
                    // undelivered, livelocking the system.
                    //
                    // Leave the caller's address space before sleeping: the
                    // caller can be torn down (VM frees its page tables) while
                    // this hart is halted, and the next tick would then fault on
                    // the trap vector through a live-but-emptied SATP and loop
                    // in the trap handler (KNOWN_ISSUES item 99). The boot page
                    // table maps every kernel address and is never freed;
                    // picking a process below loads its CR3 before the sret.
                    let boot = kernel::hal::boot_cr3();
                    if boot != 0 {
                        unsafe { kernel::hal::write_cr3(boot) };
                    }
                    let me = unsafe { kernel::smp::cpu_id() };
                    loop {
                        // Drop the BKL while sleeping so another CPU can enter
                        // the kernel, then reacquire it before resuming kernel
                        // work. Publish this CPU as idle before releasing the
                        // lock, so a cross-CPU enqueue can wake it with a
                        // schedule IPI; after the wake, look for locally queued
                        // work and then steal (pick_next_or_steal) before
                        // sleeping again.
                        unsafe {
                            kernel::hal::sched_set_cpu_idle(me, true);
                            kernel::hal::bkl_release_all();
                            let stopped = kernel::smp::idle_timer_stop();
                            arch_riscv64::hal::cpu_idle();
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
                                    kernel::hal::write_retval(
                                        &mut (*next_proc).p_reg,
                                        src_ep as u64,
                                    );
                                    (*next_proc).p_misc_flags.fetch_and(
                                        !kernel::proc::MiscFlags::DELIVERMSG.bits(),
                                        core::sync::atomic::Ordering::Relaxed,
                                    );
                                }
                                core::ptr::copy_nonoverlapping(
                                    &raw const (*next_proc).p_reg as *const u8,
                                    frame.as_mut_ptr(),
                                    256,
                                );
                                // Restore t6 (x31) from its dedicated slot.
                                frame[248..256].copy_from_slice(&(*next_proc).p_t6.to_ne_bytes());
                                let p_reg = &raw const (*next_proc).p_reg;
                                let sepc_bytes = core::ptr::read(p_reg as *const [u8; 8]);
                                frame[256..264].copy_from_slice(&sepc_bytes);
                                let sst_bytes = core::ptr::read(p_reg.add(248) as *const [u8; 8]);
                                frame[264..272].copy_from_slice(&sst_bytes);
                                (*next_proc).p_misc_flags.fetch_and(
                                    !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                                    core::sync::atomic::Ordering::SeqCst,
                                );
                                let new_cr3 = (*next_proc).p_seg.p_cr3;
                                if new_cr3 != 0 {
                                    kernel::hal::write_cr3(new_cr3);
                                }
                                arch_riscv64::cpulocals::set_current_proc(next_proc as u64);
                                kernel::fpu::restore(next_proc);
                            }
                            break;
                        }
                    }
                }
            } else {
                // Caller stayed runnable — flush any message this syscall
                // staged in p_delivermsg (mini_receive's try_async path
                // sets DELIVERMSG and returns OK). x86's syscall_handler_c
                // delivers to a still-runnable caller; without this, the
                // message sits staged forever (observed: VFS never saw
                // VFS_PM_FORK and the shell's fork hung).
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
                        // Overwrite the syscall's OK return in a0 (x10 at
                        // frame offset 80) with the source endpoint.
                        let ret = src_ep as u64;
                        frame[80..88].copy_from_slice(&ret.to_ne_bytes());
                        (*caller).p_misc_flags.fetch_and(
                            !kernel::proc::MiscFlags::DELIVERMSG.bits(),
                            core::sync::atomic::Ordering::Relaxed,
                        );
                    }
                }
            }
        }
        arch_riscv64::trap::register_post_syscall_hook(riscv_post_syscall);
    }
    // Register UART input callback: pushes received bytes to ser_input.
    unsafe {
        unsafe fn uart_input_cb(byte: u8) {
            unsafe { kernel::ser_input::push_byte(byte) };
        }
        arch_riscv64::trap::register_uart_input_callback(uart_input_cb);
    }
    // Register timer callback for preemptive scheduling.
    unsafe {
        unsafe fn riscv_timer_callback(frame: &mut [u8; 296]) {
            // Per-tick accounting, whichever mode the tick arrived in:
            // monotonic/realtime, virtual timers, load average and quantum
            // accounting via context_stop → proc_no_time → notify_scheduler,
            // matching x86's timer_int_handler.
            //
            // This used to sit behind the SPP check below, i.e. it ran only for
            // a tick taken in U-mode — and on this port that is never. Measured
            // here, sampling the 1st, 100th, 1000th and 10000th tick: every one
            // arrived with SPP=1. They are taken while a trap handler runs,
            // because `trap_asm.rs` runs a U-mode trap's handler with SIE=1 (so
            // interrupt-driven input keeps draining), and the effect of the
            // accounting's absence was a clock that never advanced: a wall
            // clock frozen at 0, `alarm` never expiring, and `just test-boot
            // riscv64` failing because `kernel::bootwatch` — which counts ticks
            // and is armed 500 of them — never reached its deadline.
            unsafe { kernel::clock::timer_int_handler() };
            // The SPP check still decides whether the tick may *switch*. A
            // nested (S-mode) tick leaves the frame alone, so the syscall it
            // interrupted runs to its own end and this callback never loads
            // another process's state over a half-finished kernel frame. That
            // is also why the save below is skipped for it.
            let sstatus = u64::from_ne_bytes(frame[264..272].try_into().unwrap());
            if (sstatus >> 8) & 1 != 0 {
                return; // SPP=1: interrupted kernel processing, no switch
            }
            let caller = arch_riscv64::hal::current_proc() as *mut kernel::proc::Proc;
            if caller.is_null() {
                return;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(
                    frame.as_ptr(),
                    &raw mut (*caller).p_reg as *mut u8,
                    256,
                );
                // Save t6 (x31) — p_reg[248..256] holds sstatus, not t6.
                (*caller).p_t6 = u64::from_ne_bytes(frame[248..256].try_into().unwrap());
                core::ptr::copy_nonoverlapping(
                    frame.as_ptr().add(256),
                    &raw mut (*caller).p_reg as *mut u8,
                    8,
                );
                core::ptr::copy_nonoverlapping(
                    frame.as_ptr().add(264),
                    (&raw mut (*caller).p_reg as *mut u8).add(248),
                    8,
                );
            }
            // User-mode interrupt and the caller is still the best runnable
            // process: rotate it to its queue's tail so other runnable
            // processes in the same queue (e.g. the input server's
            // SYS_SETALARM poll, woken behind a spinning console reader)
            // get a turn on the next tick instead of waiting for the
            // quantum to expire (the cycle-based quantum is ~5 s at the
            // 10 MHz CLINT timebase). Kernel-mode interrupts are skipped
            // above, so this rotation never touches a mid-syscall frame.
            if let Some(next_proc) = unsafe { kernel::sched::pick_proc() } {
                if next_proc != caller {
                    unsafe {
                        // This tick preempts `caller`: capture its live FP
                        // registers before the process below can run and
                        // overwrite them.
                        kernel::fpu::save(caller);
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
                            256,
                        );
                        // Restore t6 (x31) from its dedicated slot.
                        frame[248..256].copy_from_slice(&(*next_proc).p_t6.to_ne_bytes());
                        let p_reg = &raw const (*next_proc).p_reg;
                        let sepc_bytes = core::ptr::read(p_reg as *const [u8; 8]);
                        frame[256..264].copy_from_slice(&sepc_bytes);
                        let sst_bytes = core::ptr::read(p_reg.add(248) as *const [u8; 8]);
                        frame[264..272].copy_from_slice(&sst_bytes);
                        (*next_proc).p_misc_flags.fetch_and(
                            !kernel::proc::MiscFlags::CONTEXT_SET.bits(),
                            core::sync::atomic::Ordering::SeqCst,
                        );
                        let new_cr3 = (*next_proc).p_seg.p_cr3;
                        if new_cr3 != 0 {
                            kernel::hal::write_cr3(new_cr3);
                        }
                        arch_riscv64::cpulocals::set_current_proc(next_proc as u64);
                        kernel::fpu::restore(next_proc);
                    }
                } else {
                    // Caller is the best runnable: round-robin within its
                    // own queue (no-op when it is the only entry).
                    unsafe {
                        kernel::sched::remove_from_queue(caller);
                        kernel::sched::enqueue(caller);
                    }
                }
            }
        }
        arch_riscv64::trap::register_timer_callback(riscv_timer_callback);
    }
    // Register page fault handler for COW / demand paging forwarding to VM.
    unsafe {
        unsafe fn riscv_pf_handler(fault_addr: u64, error_code: u32) -> i32 {
            unsafe { kernel::vm::handle_page_fault(fault_addr, error_code) }
        }
        arch_riscv64::trap::register_page_fault_handler(riscv_pf_handler);
    }
    // Register the supervisor software-interrupt handler. riscv64 has one
    // software interrupt, shared by the schedule IPI and the TLB shootdown: the
    // sender posts a bit in `IPI_PENDING` before it rings the hart, and this
    // reads and clears the bits to dispatch. The schedule path keeps the
    // existing global acknowledgement so the `smp-ipi` gate still sees delivery;
    // the TLB path flushes this hart's TLB and credits the per-CPU ack. It runs
    // under the trap handler's single BKL entry, which is exactly why the
    // shootdown sender drops the BKL before it waits: a target must never block
    // on a lock the sender holds while waiting for that target's ack.
    unsafe {
        unsafe extern "C" fn riscv_sw_intr_handler() {
            // SAFETY: the trap entry has published this hart's identity, and an
            // IPI can only arrive after the arch entry brought the CPU up.
            let cpu = unsafe { kernel::smp::cpu_id() };
            let tasks = kernel::smp::smp_ipi_take(cpu);
            if tasks & kernel::smp::IPI_SCHED != 0 {
                kernel::smp::smp_ipi_alive_global();
            }
            if tasks & kernel::smp::IPI_TLB != 0 {
                // Flush before the ack: the sender may reuse the unmapped frame
                // as soon as it sees this CPU's count advance.
                unsafe { arch_riscv64::hal::tlb_flush() };
                kernel::smp::smp_tlb_ack(cpu);
            }
        }
        arch_riscv64::trap::set_sw_intr_handler(riscv_sw_intr_handler);
    }

    #[cfg(feature = "integration-tests")]
    {
        // Enable SV39 paging so copy_from_user / delivermsg perform real
        // page-table walks (BOOT_CR3 non-zero) instead of silently skipping
        // the copy. This unblocks the SENDREC payload assertions
        // (sendrec_direct, sendrec_reply_cycle) on RISC-V.
        serial_write("  enabling SV39 paging...\n");
        unsafe {
            if let Some(boot_pt) = create_boot_page_table() {
                arch_riscv64::BOOT_CR3.store(boot_pt, core::sync::atomic::Ordering::Relaxed);
                kernel::hal::write_cr3(boot_pt);
                // The window goes in before the next line of output: with paging on, everything from
                // here that reaches a frame or a device register needs it, and taking it this early
                // is what lets the boot path stop leaning on the identity map (`.notes/physmap.md` P4).
                kernel_boot::boot_init::install_physmap_in_boot_tables();
                serial_write("  SV39 enabled\n");
            } else {
                boot_abort("boot page table");
            }
        }

        serial_write("Running RISC-V integration tests...\n");
        let mut failures = kernel::tests::run_all();
        failures += unsafe { test_clint_timer() };
        failures += unsafe { test_sbi_console() };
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
        // Shutdown QEMU via SBI
        arch_riscv64::sbi::system_reset(true);
    }

    #[cfg(not(feature = "integration-tests"))]
    {
        // Set CPU frequency so clock::ms_2_cpu_time converts ms to rdtime
        // cycles (QEMU virt CLINT timebase = 10 MHz). Without a non-zero
        // frequency, p_cpu_time_left stays 0 after SYS_SCHEDULE and the
        // first timer tick calls proc_no_time → notify_scheduler on every
        // tick.
        kernel::glo::cpu_set_freq(0, 10_000_000);

        // Initialize timer (100 Hz)
        unsafe {
            arch_riscv64::clint::init_timer(100);
        }

        // Enable S-mode interrupts (timer + external)
        unsafe {
            let mut sie_val: u64;
            core::arch::asm!("csrr {val}, sie", val = out(reg) sie_val, options(nomem, nostack));
            sie_val |= (1u64 << 5) | (1u64 << 9); // STIE | SEIE
            core::arch::asm!("csrw sie, {val}", val = in(reg) sie_val, options(nomem, nostack));
        }

        // Initialize PLIC
        unsafe {
            arch_riscv64::plic::init_plic();
        }

        serial_write("  enabling SV39 paging...\n");
        unsafe {
            if let Some(boot_pt) = create_boot_page_table() {
                // Save boot CR3 for delivermsg and other kernel code
                // that needs to switch to the identity-mapped page table.
                arch_riscv64::BOOT_CR3.store(boot_pt, core::sync::atomic::Ordering::Relaxed);
                kernel::hal::write_cr3(boot_pt);
                // Before the UART and PLIC setup below, and before the next line of output: with
                // paging on, everything from here that reaches a frame or a device register needs the
                // window (`.notes/physmap.md` P4).
                kernel_boot::boot_init::install_physmap_in_boot_tables();
                // Enable UART FIFO for piped input support
                arch_riscv64::uart::init_uart();
                // Enable UART RX interrupts: the 16550 must raise IRQ 10
                // on received data (IER bit 0) and the PLIC must forward
                // it, so a piped burst drains into the ser_input ring
                // promptly instead of overrunning the 16-byte FIFO between
                // timer ticks. Done after init_uart() (UART configured)
                // and write_cr3() (device MMIO mapped by the boot table).
                arch_riscv64::uart::enable_rx_interrupt();
                arch_riscv64::plic::enable_irq(arch_riscv64::plic::UART_IRQ);
                serial_write("  SV39 enabled\n");
            } else {
                boot_abort("boot page table");
            }
        }

        // Bring up the other harts. Discovery is the device tree's /cpus node
        // and the start mechanism is the SBI HSM extension; any missing piece
        // leaves the system on the BSP rather than waiting for a hart that
        // will never start. The BSP is the hart `kmain` received, which holds
        // logical id 0.
        {
            let bsp_hart = hart_id;
            let mut ncpus: u32 = 1;
            let mut hw_ids = [bsp_hart; arch_riscv64::cpulocals::MAX_CPUS];

            // A platform without HSM cannot start a secondary hart. Asking for
            // the BSP's own status is the cheapest availability test and starts
            // nothing.
            if arch_riscv64::sbi::hart_status(bsp_hart).is_err() {
                serial_write("SMP: SBI HSM unavailable; running uniprocessor\n");
            } else {
                // SAFETY: `dtb_ptr` is the FDT pointer OpenSBI handed `kmain`;
                // its header and `totalsize` bytes are still readable here.
                let parsed =
                    unsafe { arch_common::fdt::parse_fdt_cpus_ptr(dtb_ptr as *const u8) };
                if let Some(cpus) = parsed {
                    let cap =
                        arch_riscv64::cpulocals::MAX_CPUS.min(kernel::smp::CONFIG_MAX_CPUS);
                    let mut extras = 0usize;
                    for cpu in cpus.cpus.iter().take(cpus.count) {
                        if !cpu.enabled || cpu.hw_id == bsp_hart {
                            continue;
                        }
                        if 1 + extras >= cap {
                            break;
                        }
                        hw_ids[1 + extras] = cpu.hw_id;
                        extras += 1;
                    }
                    if extras == 0 {
                        serial_write(
                            "SMP: device tree advertises no additional CPUs; running uniprocessor\n",
                        );
                    } else {
                        ncpus = (1 + extras) as u32;
                    }
                } else {
                    serial_write("SMP: no device tree; running uniprocessor\n");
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
                // SAFETY: same BSP-only, before-AP precondition as above.
                if unsafe { kernel::smp::smp_init_with(1, 0) }.is_err() {
                    serial_write("SMP: uniprocessor init failed\n");
                }
            }

            // Publish each logical CPU's hart id so the generic `smp_schedule`
            // can address it. Hart ids are u64 but fit u32 on every target this
            // port runs, which is the width the generic table stores.
            for cpu in 0..ncpus {
                let hart = hw_ids.get(cpu as usize).copied().unwrap_or(0) as u32;
                kernel::smp::set_hw_id(cpu, hart);
            }

            let online = start_aps(ncpus, &hw_ids);

            serial_write("SMP: ");
            serial_write_u64_dec(online as u64);
            serial_write("/");
            serial_write_u64_dec(ncpus as u64);
            serial_write(" CPUs online\n");
            if online != ncpus {
                serial_write("SMP: WARNING: not all CPUs came online; continuing on the BSP\n");
            }

            // Send one schedule IPI to every AP that came online and wait for
            // the acknowledgements. S-mode cannot read `mhartid`, so the AP has
            // no per-CPU identity yet; a single global counter proves delivery,
            // not which hart answered. `smp_schedule` resolves each logical CPU
            // to the hart id published above.
            let started = online.saturating_sub(1);
            let mut sent = 0u32;
            for cpu in 1..ncpus {
                if !kernel::smp::cpu_is_ready(cpu) {
                    continue;
                }
                // SAFETY: the BSP holds the BKL here; `smp_schedule` resolves
                // `cpu` to its hart id and no-ops for an unready target.
                unsafe { kernel::smp::smp_schedule(cpu) };
                sent += 1;
            }
            let acked = wait_ipi_global(sent);
            serial_write("SMP: ipi ");
            serial_write_u64_dec(acked as u64);
            serial_write("/");
            serial_write_u64_dec(started as u64);
            serial_write(" CPUs acked\n");

            // Self-check the TLB-shootdown path before userland starts. Ringing
            // every ready AP's software interrupt again exercises the shared
            // vector's pending-bit dispatch, the local flush and the bounded
            // BKL-drop wait. The ack count is read back from `TLB_ACK` so a
            // missed delivery shows up here instead of only under a later unmap.
            let mut tlb_mask = 0u32;
            let mut tlb_sent = 0u32;
            let mut tlb_before = [0u32; kernel::smp::CONFIG_MAX_CPUS];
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
                unsafe { arch_riscv64::hal::bkl_enter() };
                // SAFETY: the BKL is held at depth one and the trap vector is up.
                unsafe { kernel::smp::smp_tlb_shootdown(tlb_mask) };
                unsafe { arch_riscv64::hal::bkl_exit() };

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
            // armed its own `stimecmp` and enabled `sie.STIE` before it marked
            // itself ready, so a tick must reach the same trap handler that
            // preempts a user process on that hart. Poll without the BKL: the
            // AP's timer trap takes it, so holding it here would starve the very
            // tick being waited for. A hart whose count never advances is
            // reported with the value it reached so the failure is visible.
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
                // Bounded so a hart whose timer never fires fails the check
                // instead of hanging the boot. At 100 Hz on QEMU virt's 10 MHz
                // timebase a tick lands well inside this budget.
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

        let boot_cfg = kernel_boot::boot_init::BootProcessConfig {
            procs: kernel_boot::boot_procs(),
            map_low_gb_dev_user: false,
            map_virtio_bars: false,
            map_virtio_mmio: true, // RISC-V: virtio-mmio device window
        };

        let first_proc = unsafe { kernel_boot::boot_init::load_and_prepare_all(&boot_cfg) };

        let next_proc = unsafe { kernel_boot::boot_init::enqueue_and_start(&boot_cfg, first_proc) };

        // The first process has no image yet: `restore` gives it zeroed registers
        // instead of whatever the kernel's own last use of the FP unit left behind.
        unsafe {
            kernel::fpu::restore(next_proc);
            // Publish the BSP's current process before entering it: `steal_proc`
            // on an AP skips whoever is running here, and `enqueue`'s preemption
            // check needs a current.
            arch_riscv64::cpulocals::set_current_proc(next_proc as u64);
            // The boot layout is fixed until now; from here user processes may be
            // balanced across CPUs. The boot and kernel suites assert a
            // deterministic single-CPU userspace (and their marker is written
            // from the BSP while an AP could be printing), so placement stays off
            // in those builds; the `smp-exec` gate covers it in the real image.
            #[cfg(not(any(feature = "boot-test", feature = "integration-tests")))]
            kernel::sched::enable_placement();
        }

        serial_write("  switching to userspace...\n");
        unsafe {
            arch_riscv64::switch::switch_to_user(next_proc as *const u8);
        }
    }
}

/// RISC-V hardware tests: CLINT timer + SBI console.
///
/// Runs inside the integration build after the shared kernel suite. These go
/// straight at the CSRs and SBI calls the port's timer and console paths are
/// built on, rather than through the hal wrappers the shared tests use.

/// CLINT timer: rdtime (the `time` CSR — the architectural view of the CLINT
/// mtime) must advance, and the SSTC stimecmp CSR (0x14D) must accept and
/// return a programmed deadline. These are the S-mode timer interfaces the
/// port actually uses (clint::read_time / init_timer) — the hardware-level
/// equivalent of monotonic_advances / timer_set_and_expire.
#[cfg(feature = "integration-tests")]
unsafe fn test_clint_timer() -> u32 {
    unsafe {
        // rdtime (the `time` CSR) is the architectural view of the CLINT
        // mtime — it must advance. (The CLINT MMIO mtime at 0x0200BFF8 is
        // not accessible from S-mode on this QEMU build: it raises a load
        // access fault, cause 5, hence the port uses rdtime + SSTC.)
        let t1 = arch_riscv64::clint::read_time();
        let mut t2 = t1;
        let mut spins = 0usize;
        while t2 == t1 && spins < 1_000_000 {
            core::hint::spin_loop();
            t2 = arch_riscv64::clint::read_time();
            spins += 1;
        }
        if t2 <= t1 {
            serial_write("  FAIL: rdtime should advance\n");
            return 1;
        }

        // SSTC stimecmp (CSR 0x14D): write a next-tick deadline and read it
        // back — the S-mode timer-programming path clint::init_timer uses.
        let now = arch_riscv64::clint::read_time();
        let deadline = now + arch_riscv64::clint::DEFAULT_TIMER_INTERVAL;
        core::arch::asm!("csrw 0x14D, {v}", v = in(reg) deadline, options(nomem, nostack));
        let read_back: u64;
        core::arch::asm!("csrr {v}, 0x14D", v = out(reg) read_back, options(nomem, nostack));
        if read_back != deadline {
            serial_write("  FAIL: stimecmp readback mismatch\n");
            return 1;
        }
        serial_write("  OK CLINT timer (rdtime + SSTC stimecmp)\n");
    }
    0
}

/// SBI console: legacy putchar (used by every serial_write on RISC-V) and
/// getchar (must return cleanly with no input). The DBCN buffer-write
/// extension is NOT exercised: on this QEMU/OpenSBI build, console_write
/// faults inside OpenSBI reading address == num_bytes, suggesting its
/// handler consumes (len, addr) in the swapped order — the port correctly
/// avoids DBCN and uses legacy putchar everywhere.
#[cfg(feature = "integration-tests")]
unsafe fn test_sbi_console() -> u32 {
    arch_riscv64::sbi::console_putchar(b'~');
    // Must return cleanly; with no console input this is None.
    let _ = arch_riscv64::sbi::console_getchar();
    serial_write("  OK SBI console (legacy putchar/getchar)\n");
    0
}

/// Create a boot page table for SV39 paging.
///
/// Maps physical 1..32 GiB identity with 1GB huge pages: RAM (kernel code at
/// 0x80200000 and up) and the empty span below it.
///
/// The low 1 GiB is deliberately **not** mapped. That range holds the user
/// window (exec image, DSOs, loader, heap, mmap, stack) and, below it, the
/// devices the port uses — the UART at 0x10000000, the PLIC at 0x0C000000 and
/// the sifive test finisher at 0x10_0000. A kernel identity mapping over the
/// window is the overlap `.notes/physmap.md` P4 removes; the kernel reaches those
/// devices through the physmap instead.
///
/// Returns the physical address of the root page table.
///
/// # Safety
///
/// Must be called after the physical allocator is initialized, before any
/// virtual memory is active. The kernel must be running in Bare mode.
#[cfg(target_arch = "riscv64")]
unsafe fn create_boot_page_table() -> Option<u64> {
    unsafe {
        // Try to allocate from the physical allocator first.
        // If it fails (e.g., allocator not yet initialized), use a
        // hardcoded page in the gap between kernel data end and
        // the allocator-managed region.
        let root_phys = match arch_riscv64::alloc::alloc_phys_page() {
            Some(pa) => pa,
            None => {
                // Fallback: page at 0x8FF00000 is in RAM but outside
                // PMP protected ranges (0x80000000-0x8004FFFF).
                0x8FF00000u64
            }
        };
        core::ptr::write_bytes(root_phys as *mut u8, 0, 4096);

        // SV39 PTE flags for supervisor identity-mapped 1GB pages:
        // - V=1 (valid), R=1 (read), W=1 (write), X=1 (execute)
        // - No U bit (supervisor-only), no G bit
        let flags = arch_riscv64::pte::PTE_V
            | arch_riscv64::pte::PTE_R
            | arch_riscv64::pte::PTE_W
            | arch_riscv64::pte::PTE_X;

        // Map 1 GiB huge pages at L2, identity 1..32 GiB:
        // - L2[i] covers VA [i<<30, (i+1)<<30) → PA i<<30.
        // Entry 0 (0..1 GiB) is left out: it is the user window, and the
        // kernel reaches the devices inside it through the physmap
        // (`.notes/physmap.md` P4).
        // Per-process tables copy these supervisor-only entries, so the
        // kernel keeps identity access to all of RAM under any page table.
        let root = root_phys as *mut u64;
        for i in 1..32u64 {
            // build_pte encodes PPN = pa >> 12 correctly for SV39
            let pte = arch_riscv64::hal::build_pte(i << 30, flags);
            core::ptr::write(root.add(i as usize), pte);
        }

        Some(root_phys)
    }
}

/// Panic handler.
#[cfg(not(test))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    kernel::panic::handle(info)
}
