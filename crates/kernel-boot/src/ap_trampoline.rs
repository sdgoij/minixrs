//! The application-processor startup trampoline, assembled by `build.rs`.
//!
//! The binary is linked at physical 0x8000. The AP start path (SMP-014b) copies
//! it there and sends INIT followed by SIPI. Owning the blob here keeps the
//! clang/objcopy build off the host test/clippy path and the userland build,
//! which pull in `arch-x86_64` but not this crate.

static AP_TRAMPOLINE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ap_trampoline.bin"));

/// The raw AP trampoline bytes, linked for physical 0x8000.
pub fn ap_trampoline_blob() -> &'static [u8] {
    AP_TRAMPOLINE
}

/// Frequency used to convert a microsecond delay into TSC ticks when the clock
/// frequency is not published yet. QEMU's default TSC is close enough that the
/// generous INIT/SIPI delays stay correct; a wrong value only widens a delay,
/// and the ready poll is bounded either way.
const FALLBACK_TSC_HZ: u64 = 2_500_000_000;

/// The TSC frequency the boot path publishes via `cpu_set_freq(0, ..)`, or
/// [`FALLBACK_TSC_HZ`] when it has not been set.
fn tsc_hz() -> u64 {
    match kernel::glo::cpu_get_freq(0) {
        0 => FALLBACK_TSC_HZ,
        hz => hz,
    }
}

/// Busy-wait for approximately `us` microseconds, measured on the TSC.
///
/// The AP start protocol needs bounded wall-clock gaps (at least 10 ms between
/// INIT and the first SIPI, at least 200 us between the two SIPIs). The BSP has
/// interrupts off here and no timer is running, so a TSC spin is the only clock
/// available.
fn delay_tsc_us(us: u64) {
    let ticks = tsc_hz().saturating_mul(us) / 1_000_000;
    let start = arch_x86_64::hal::read_tsc();
    while arch_x86_64::hal::read_tsc().wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

/// 64-bit kernel entry the trampoline `retfq`s to.
///
/// The blob enters long mode with a 16-byte-aligned stack top and SSE/EFER
/// already set, then `retfq`s here with `CS = 0x08`, `rsp = stack_top` and
/// `rdi = cpu_index`. A plain `call` from this naked wrapper then gives the Rust
/// callee the System V entry alignment (`rsp % 16 == 8`).
#[cfg(all(target_os = "minix", target_arch = "x86_64"))]
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn ap_entry() -> ! {
    core::arch::naked_asm!("call {main}", main = sym ap_main);
}

/// Per-CPU initialisation an application processor runs before it idles.
///
/// Loads this CPU's GDT/TSS/IST stacks and GS base, points its syscall MSRs at
/// the shared entry, brings up its local APIC for IPIs and, when the BSP
/// calibrated it, starts a periodic local timer so this CPU drives its own clock
/// and preempts a CPU-bound process just like the BSP. Then it publishes
/// readiness to the generic core and the BSP mailbox and enters the scheduler
/// loop.
#[cfg(all(target_os = "minix", target_arch = "x86_64"))]
extern "C" fn ap_main(cpu: u64) -> ! {
    // SAFETY: the trampoline has entered long mode with a valid stack and the
    // boot page tables; every call below is ring-0 setup for this CPU.
    unsafe {
        // This CPU's own GDT (with its TSS descriptor), TSS targets and GS
        // base. Kept first so later Rust runs on the per-CPU state.
        arch_x86_64::init_tss_for_cpu(cpu as usize);

        let entry = arch_x86_64::asm::syscall_abi::syscall_entry as *const () as u64;
        arch_x86_64::arch_syscall::setup_syscall_msrs(entry);

        // Bring this CPU's LAPIC up for IPIs (the BSP already chose the mode)
        // and, when the BSP calibrated it, start a periodic local timer on the
        // shared count so this CPU preempts a CPU-bound process just like the
        // BSP. A zero count (calibration failed) leaves the timer masked, so a
        // failed calibration degrades to APs not driving the clock.
        arch_x86_64::apic::setup_svr();
        let count = arch_x86_64::apic::lapic_periodic_count();
        if count != 0 {
            arch_x86_64::apic::start_lapic_timer(
                arch_x86_64::interrupt::VECTOR_TIMER,
                count,
                true,
            );
        }
    }

    kernel::smp::ap_mark_ready(cpu as u32);
    // SAFETY: same ring-0, physmap-live context; this stamps the mailbox the
    // BSP is polling.
    unsafe { arch_x86_64::ap_trampoline::write_ready(cpu as u32) };

    // Run the scheduler loop. Anything placed on this CPU's queue (by the
    // placement policy or a cross-CPU wakeup) is restored here; with no work the
    // queue is empty and the CPU halts with its idle flag set so another CPU can
    // see it has nothing to do. Interrupts are on while halted so a schedule IPI
    // (vector 0xF1) wakes this CPU; device IRQs stay routed to the BSP, but this
    // CPU's LAPIC timer fires so a CPU-bound process running here is preempted
    // at the same rate as on the BSP. The timer is stopped on entry to the idle
    // wait and rearmed on wake.
    //
    // The BKL is held while picking and released around the halt. `restore`
    // releases the whole depth itself and never returns, so the loop does not run
    // after entering a process; that process's own syscall and timer exits pick
    // the next one.
    unsafe {
        arch_x86_64::hal::bkl_enter();
        loop {
            let me = kernel::smp::cpu_id();
            match kernel::sched::pick_next_or_steal() {
                Some(next) => {
                    crate::serial_write("SMP: AP user entry\r\n");
                    arch_x86_64::cpulocals::set_cpulocal_proc_ptr(
                        next as *mut core::ffi::c_void,
                    );
                    arch_x86_64::asm::restore(next as *const u8);
                }
                None => {
                    arch_x86_64::hal::sched_set_cpu_idle(me, true);
                    arch_x86_64::hal::bkl_release_all();
                    let stopped = kernel::smp::idle_timer_stop();
                    core::arch::asm!("sti", "hlt", "cli", options(nomem, nostack));
                    if stopped {
                        kernel::smp::idle_timer_rearm();
                    }
                    arch_x86_64::hal::bkl_enter();
                    arch_x86_64::hal::sched_set_cpu_idle(me, false);
                }
            }
        }
    }
}

/// Start the application processors for the discovered CPUs and return how many
/// are online, counting the BSP.
///
/// `hw_ids[logical]` is each CPU's hardware APIC id, with index 0 the BSP. For
/// each AP this allocates its kernel and IST stacks from the frame allocator,
/// copies the trampoline, fills the mailbox, sends INIT and two SIPIs, then polls
/// the mailbox `ready` stamp with a bounded timeout so a CPU that never starts
/// cannot hang the boot. The return value is 1 on a UP boot or when the
/// trampoline cannot be placed.
#[cfg(all(target_os = "minix", target_arch = "x86_64"))]
pub fn start_aps(ncpus: u32, hw_ids: &[u32]) -> u32 {
    let blob = ap_trampoline_blob();
    // SAFETY: the physmap is installed before this runs and `[0x8000, 0x8F00)`
    // is unused low memory (the kernel and its trampoline live above 1 MiB).
    if !unsafe { arch_x86_64::ap_trampoline::copy_to_low_memory(blob) } {
        return 1;
    }

    let cr3 = arch_x86_64::hal::boot_cr3();
    let entry = ap_entry as *const () as u64;
    let mut online = 1u32;

    for cpu in 1..ncpus {
        // The AP's kernel and IST stacks come from the frame allocator, not from
        // static arrays, so the BSP's `.bss` stays at its pre-SMP size. Skip a
        // CPU whose frames cannot be supplied rather than starting it with no
        // stack.
        if !arch_x86_64::prepare_ap_stacks(cpu as usize) {
            crate::serial_write("SMP: cpu ");
            crate::serial_write_u64_dec(cpu as u64);
            crate::serial_write(" stacks unavailable; skipping\n");
            continue;
        }
        let Some(stack) = arch_x86_64::kstack_top(cpu as usize) else {
            continue;
        };
        let Some(gdt) = arch_x86_64::boot_gdt_base(cpu as usize) else {
            continue;
        };
        let Some(&hw) = hw_ids.get(cpu as usize) else {
            continue;
        };

        // SAFETY: ring 0 with the physmap live; the stack and GDT belong to this
        // logical CPU and the entry is the kernel's own `ap_entry`.
        unsafe {
            arch_x86_64::ap_trampoline::write_mailbox(cpu, cr3, stack, entry, gdt);
        }
        // Publish the mailbox before the IPI so the AP cannot read a stale one.
        // SAFETY: a fence has no memory or stack requirements.
        unsafe {
            core::arch::asm!("mfence", options(nostack, preserves_flags));
        }

        // SAFETY: the local APIC is enabled in this path and `hw` is a valid
        // hardware id from the MADT.
        if !unsafe { arch_x86_64::apic::send_init_ipi(hw) } {
            continue;
        }
        // Intel requires at least 10 ms between INIT and the first SIPI.
        delay_tsc_us(10_000);
        if !unsafe { arch_x86_64::apic::send_sipi(hw, 0x08) } {
            continue;
        }
        // A second SIPI is harmless: the CPU ignores it if the first already
        // started it, and it recovers the AP if the first was lost.
        delay_tsc_us(200);
        unsafe { arch_x86_64::apic::send_sipi(hw, 0x08) };

        if wait_ready(cpu) {
            online += 1;
        } else {
            crate::serial_write("SMP: cpu ");
            crate::serial_write_u64_dec(cpu as u64);
            crate::serial_write(" did not come online\n");
        }
    }

    online
}

/// Poll the mailbox `ready` stamp for `cpu` until it reads `cpu + 1` or about
/// five seconds of TSC time pass. Bounded so a missing AP fails rather than
/// hanging the boot.
#[cfg(all(target_os = "minix", target_arch = "x86_64"))]
fn wait_ready(cpu: u32) -> bool {
    const TIMEOUT_US: u64 = 5_000_000;
    let limit = tsc_hz().saturating_mul(TIMEOUT_US) / 1_000_000;
    let start = arch_x86_64::hal::read_tsc();
    let want = cpu as u64 + 1;
    loop {
        // SAFETY: ring 0 with the physmap live; `read_ready` only reads the
        // mailbox the BSP wrote.
        if unsafe { arch_x86_64::ap_trampoline::read_ready() } == want {
            return true;
        }
        if arch_x86_64::hal::read_tsc().wrapping_sub(start) >= limit {
            return false;
        }
        core::hint::spin_loop();
    }
}
