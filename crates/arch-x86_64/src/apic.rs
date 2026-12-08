//! Local APIC and I/O APIC initialization.
//!
//! Implements APIC detection, xAPIC/x2APIC mode handling, I/O APIC RTE
//! configuration, LINT0 reprogramming, and spurious interrupt vector setup.
//!
//! **All MMIO-accessing functions are `unsafe`** because they perform
//! volatile reads/writes at physical addresses (0xFEE00000 for Local APIC,
//! 0xFEC00000 for I/O APIC). These addresses must be identity-mapped and
//! accessible at the point of use. On bare metal this holds (PD3 covers
//! the 3-4 GB range); on host test binaries these calls will fault.

use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::asm;

/// IA32_APIC_BASE MSR.
const IA32_APIC_BASE_MSR: u32 = 0x1B;

const APIC_ID_OFF: u32 = 0x20;
const APIC_VERSION_OFF: u32 = 0x30;
#[allow(unused)]
const APIC_TASK_PRIORITY_OFF: u32 = 0x80;
const APIC_SPURIOUS_OFF: u32 = 0xF0;
const APIC_EOI_OFF: u32 = 0xB0;
const APIC_LINT0_OFF: u32 = 0x350;
#[allow(unused)]
const APIC_LINT1_OFF: u32 = 0x360;
#[allow(unused)]
const APIC_ERROR_OFF: u32 = 0x370;
/// LVT timer entry (xAPIC offset; also the x2APIC LVT timer MSR after shifting).
const APIC_TIMER_OFF: u32 = 0x320;
const APIC_TIMER_INITCNT_OFF: u32 = 0x380;
const APIC_TIMER_CURRCNT_OFF: u32 = 0x390;
const APIC_TIMER_DIV_OFF: u32 = 0x3E0;

/// Interrupt command register halves: separate MMIO words in xAPIC, the two
/// halves of one MSR in x2APIC.
const APIC_ICR_LOW_OFF: u32 = 0x300;
const APIC_ICR_HIGH_OFF: u32 = 0x310;

const IOAPIC_IOREGSEL: u64 = 0x00;
const IOAPIC_IOWIN: u64 = 0x10;
#[allow(unused)]
const IOAPIC_ID: u32 = 0x00;
const IOAPIC_VERSION: u32 = 0x01;
#[allow(unused)]
const IOAPIC_ARB: u32 = 0x02;
const IOAPIC_REDIR_TBL: u32 = 0x10; // first RTE index

/// Local APIC physical base address (typical).
pub const DEFAULT_APIC_BASE: u64 = 0xFEE00000;

/// I/O APIC physical base address (typical).
pub const DEFAULT_IOAPIC_BASE: u64 = 0xFEC00000;

const APIC_SVR_ENABLE: u32 = 0x100; // bit 8
const APIC_SPURIOUS_VECTOR: u32 = 0xFF;

/// The detected operating mode of the system's interrupt controllers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApicMode {
    /// Legacy 8259A PIC only (APIC disabled or not present).
    PicOnly,
    /// xAPIC mode (MMIO-based register access).
    XApic,
    /// x2APIC mode (MSR-based register access).
    X2Apic,
}

/// APIC mode cell (wraps UnsafeCell for safe global access).
struct ApicModeCell(UnsafeCell<ApicMode>);
unsafe impl Sync for ApicModeCell {}
impl ApicModeCell {
    const fn new(val: ApicMode) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut ApicMode {
        self.0.get()
    }
}

static APIC_BASE: AtomicU64 = AtomicU64::new(0);
static IOAPIC_BASE: AtomicU64 = AtomicU64::new(0);
static APIC_MODE: ApicModeCell = ApicModeCell::new(ApicMode::PicOnly);
static APIC_ENABLED: AtomicBool = AtomicBool::new(false);
/// Periodic count for the LAPIC timer, calibrated once on the BSP and shared
/// with every AP so they all program the same period.
static LAPIC_PERIODIC_COUNT: AtomicU32 = AtomicU32::new(0);

/// Translate an APIC register offset to its x2APIC MSR address.
///
/// The x2APIC MSR bank starts at 0x800 and each register occupies one MSR, so
/// the MMIO offset is shifted right by 4 (the xAPIC register stride).
fn x2apic_msr(offset: u32) -> u32 {
    0x800 + (offset >> 4)
}

/// Read the low 32 bits of an x2APIC register.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC in x2APIC mode.
unsafe fn x2apic_read(offset: u32) -> u32 {
    unsafe { asm::rdmsr(x2apic_msr(offset)) as u32 }
}

/// Write the low 32 bits of an x2APIC register, with the high half zero.
///
/// That is correct for every register used here except the ICR, whose high
/// half carries the destination and is written as one 64-bit value.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC in x2APIC mode.
unsafe fn x2apic_write(offset: u32, val: u32) {
    unsafe { asm::wrmsr(x2apic_msr(offset), val as u64) }
}

/// Read a local APIC register in the active mode.
///
/// PIC-only systems have no APIC, so the read yields zero rather than touching
/// an unmapped window.
///
/// # Safety
///
/// Must be called in ring 0. In xAPIC mode `APIC_BASE` must hold the physical
/// base and the physmap must be installed.
unsafe fn apic_read(offset: u32) -> u32 {
    unsafe {
        match *APIC_MODE.get() {
            ApicMode::X2Apic => x2apic_read(offset),
            ApicMode::XApic => xapic_read(offset),
            ApicMode::PicOnly => 0,
        }
    }
}

/// Write a local APIC register in the active mode.
///
/// PIC-only systems ignore the write.
///
/// # Safety
///
/// Must be called in ring 0. In xAPIC mode `APIC_BASE` must hold the physical
/// base and the physmap must be installed.
unsafe fn apic_write(offset: u32, val: u32) {
    unsafe {
        match *APIC_MODE.get() {
            ApicMode::X2Apic => x2apic_write(offset, val),
            ApicMode::XApic => xapic_write(offset, val),
            ApicMode::PicOnly => {}
        }
    }
}

/// Read an APIC MMIO register (xAPIC mode only).
///
/// # Safety
///
/// `APIC_BASE` must be set to the APIC's physical base address, and the physmap
/// installed. Calling this before the window exists produces UB.
unsafe fn xapic_read(offset: u32) -> u32 {
    unsafe {
        // The base is a physical address, and the registers are reached through the physmap rather
        // than through the identity address the kernel also happens to have, the one P4 shrinks
        // away (`.notes/physmap.md` P3c).
        let addr = crate::hal::phys_to_virt(APIC_BASE.load(Ordering::Relaxed) + offset as u64)
            as *const u32;
        ptr::read_volatile(addr)
    }
}

/// Write an APIC MMIO register (xAPIC mode only).
///
/// # Safety
///
/// `APIC_BASE` must be set to the APIC's physical base address, and the physmap
/// installed. Calling this before the window exists produces UB.
unsafe fn xapic_write(offset: u32, val: u32) {
    unsafe {
        let addr =
            crate::hal::phys_to_virt(APIC_BASE.load(Ordering::Relaxed) + offset as u64) as *mut u32;
        ptr::write_volatile(addr, val);
    }
}

/// Read an I/O APIC register via its index/data register pair.
///
/// # Safety
///
/// `IOAPIC_BASE` must be set to the I/O APIC's *physical* base address, and the physmap
/// installed. Calling before the window exists produces UB.
unsafe fn ioapic_read(reg: u32) -> u32 {
    unsafe {
        let base = crate::hal::phys_to_virt(IOAPIC_BASE.load(Ordering::Relaxed));
        let sel_addr = (base + IOAPIC_IOREGSEL) as *mut u32;
        let win_addr = (base + IOAPIC_IOWIN) as *mut u32;
        ptr::write_volatile(sel_addr, reg);
        ptr::read_volatile(win_addr)
    }
}

/// Write an I/O APIC register via its index/data register pair.
///
/// # Safety
///
/// `IOAPIC_BASE` must be set to the I/O APIC's *physical* base address, and the physmap
/// installed. Calling before the window exists produces UB.
unsafe fn ioapic_write(reg: u32, val: u32) {
    unsafe {
        let base = crate::hal::phys_to_virt(IOAPIC_BASE.load(Ordering::Relaxed));
        let sel_addr = (base + IOAPIC_IOREGSEL) as *mut u32;
        let win_addr = (base + IOAPIC_IOWIN) as *mut u32;
        ptr::write_volatile(sel_addr, reg);
        ptr::write_volatile(win_addr, val);
    }
}

/// Detect Local APIC base address from the IA32_APIC_BASE MSR.
///
/// # Safety
///
/// Must be called in ring 0 (executes `rdmsr`).
pub unsafe fn detect_apic_base() -> u64 {
    unsafe {
        let msr_val = asm::rdmsr(IA32_APIC_BASE_MSR);
        msr_val & 0xFFFFFF000 // bits 12-35
    }
}

/// Check whether the APIC is globally enabled (IA32_APIC_BASE bit 11).
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn apic_is_enabled() -> bool {
    unsafe {
        let msr_val = asm::rdmsr(IA32_APIC_BASE_MSR);
        msr_val & (1 << 11) != 0
    }
}

/// Check whether this CPU is the BSP (IA32_APIC_BASE bit 8).
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn apic_is_bsp() -> bool {
    unsafe {
        let msr_val = asm::rdmsr(IA32_APIC_BASE_MSR);
        msr_val & (1 << 8) != 0
    }
}

/// Check whether x2APIC mode is active (IA32_APIC_BASE bit 10).
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn apic_is_x2apic() -> bool {
    unsafe {
        let msr_val = asm::rdmsr(IA32_APIC_BASE_MSR);
        msr_val & (1 << 10) != 0
    }
}

/// Version information from the APIC version register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApicVersionInfo {
    /// APIC version number (low byte).
    pub version: u8,
    /// Maximum LVT entry index (bits 16-23).
    pub max_lvt: u8,
}

/// Read the APIC version register.
///
/// # Safety
///
/// Must be called in ring 0 with a mapped local APIC.
pub unsafe fn read_apic_version() -> ApicVersionInfo {
    unsafe {
        let ver = apic_read(APIC_VERSION_OFF);
        ApicVersionInfo {
            version: (ver & 0xFF) as u8,
            max_lvt: ((ver >> 16) & 0xFF) as u8,
        }
    }
}

/// Read an arbitrary LVT entry (e.g. LINT0, LINT1, Error, Timer).
///
/// # Safety
///
/// Must be called in ring 0 with a mapped local APIC.
pub unsafe fn read_lvt_entry(offset: u32) -> u32 {
    unsafe { apic_read(offset) }
}

/// Check whether an LVT entry value has NMI delivery mode.
///
/// NMI delivery mode is encoded in bits 8-10 as `100b` (value 4).
pub fn lvt_is_nmi(lvt_val: u32) -> bool {
    // Delivery mode field is bits 8-10; NMI = 100b = 4.
    (lvt_val >> 8) & 0x7 == 4
}

/// Reprogram LINT0 if it is configured for NMI or ExtINT delivery.
///
/// On some systems LINT0 is pre-configured for ExtINT (legacy PIC mode)
/// or NMI delivery.  This function reprograms it to masked Fixed so the
/// I/O APIC can take over interrupt routing.
///
/// # Safety
///
/// Must be called in ring 0 with a mapped local APIC.
pub unsafe fn reprogram_lint0() {
    unsafe {
        let lvt = apic_read(APIC_LINT0_OFF);
        if lvt_is_nmi(lvt) || (lvt & 0x700) == 0x700
        /* ExtINT */
        {
            // Reprogram to Fixed, masked
            apic_write(APIC_LINT0_OFF, 0x10000); // mask=1, Fixed delivery
        }
    }
}

/// Enable the local APIC and set the spurious interrupt vector.
///
/// # Safety
///
/// Must be called in ring 0 with a mapped local APIC.
pub unsafe fn setup_svr() {
    unsafe {
        let svr = apic_read(APIC_SPURIOUS_OFF);
        apic_write(
            APIC_SPURIOUS_OFF,
            (svr & !0xFF) | APIC_SPURIOUS_VECTOR | APIC_SVR_ENABLE,
        );
    }
}

/// Initialize the I/O APIC: mask all redirection table entries.
///
/// Returns the maximum RTE index.
///
/// # Safety
///
/// Must be called in ring 0 with a mapped I/O APIC.
pub unsafe fn init_ioapic() -> u32 {
    unsafe {
        let ver = ioapic_read(IOAPIC_VERSION);
        let max_rte = (ver >> 16) & 0xFF; // max RTE entry index

        // Mask all RTEs
        for i in 0..=max_rte {
            let reg = IOAPIC_REDIR_TBL + i * 2;
            ioapic_write(reg, 0x10000); // low: masked (bit 16)
            ioapic_write(reg + 1, 0); // high: 0
        }

        max_rte
    }
}

/// Configure I/O APIC RTE 0 (IRQ 0, PIT timer) with the given vector.
///
/// # Safety
///
/// Must be called in ring 0 with a mapped I/O APIC.
pub unsafe fn setup_pit_irq(vector: u8) {
    unsafe {
        let reg = IOAPIC_REDIR_TBL; // IRQ 0
        let low = vector as u32; // Fixed, edge, active high, unmasked
        let high = 0; // physical destination, APIC ID 0
        ioapic_write(reg, low);
        ioapic_write(reg + 1, high);
    }
}

/// Signal end-of-interrupt to the local APIC (or PIC fallback).
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn eoi() {
    unsafe {
        if APIC_ENABLED.load(Ordering::Relaxed) {
            apic_write(APIC_EOI_OFF, 0);
        } else {
            // PIC mode: EOI the master PIC. Without it the ISR bit for
            // IRQ 0 stays set and the timer (and serial IRQ 4) stop
            // firing after the first interrupt.
            use crate::asm;
            asm::outb(crate::interrupt::PIC_MASTER_CMD, crate::interrupt::PIC_EOI);
        }
    }
}

/// Signal end-of-interrupt to the local APIC unconditionally.
///
/// Unlike [`eoi`], this always writes the LAPIC EOI register. It exists for the
/// IPI handlers: an IPI is delivered by the local APIC, and acknowledging it in
/// the 8259 does not clear the LAPIC's in-service bit. That bit must be cleared
/// even though device IRQs still arrive through the 8259 and `APIC_ENABLED` is
/// false, so `eoi` cannot be used here. In x2APIC mode the write is MSR `0x80B`,
/// in xAPIC mode MMIO offset `0x0B0`.
///
/// # Safety
///
/// Must be called in ring 0 from a handler that took a LAPIC-delivered vector.
pub unsafe fn eoi_lapic() {
    // `apic_write` dispatches on APIC_MODE: X2Apic writes MSR 0x80B, XApic
    // writes the MMIO EOI register, and PicOnly is a no-op because there is no
    // LAPIC to acknowledge.
    unsafe { apic_write(APIC_EOI_OFF, 0) }
}

/// Function pointer type for the schedule-IPI handler.
pub type SchedIpiFn = unsafe extern "C" fn();

struct SchedIpiCell(UnsafeCell<Option<SchedIpiFn>>);
unsafe impl Sync for SchedIpiCell {}
impl SchedIpiCell {
    const fn new(val: Option<SchedIpiFn>) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut Option<SchedIpiFn> {
        self.0.get()
    }
}

/// Registered schedule-IPI handler, called by [`sched_ipi_entry`].
#[used]
static SCHED_IPI_HANDLER: SchedIpiCell = SchedIpiCell::new(None);

/// Register the function to call when a schedule IPI arrives.
///
/// # Safety
///
/// Must be called before the local APIC can deliver `IPI_VECTOR_SCHED`, and the
/// handler must be safe to run on any CPU in interrupt context.
pub unsafe fn set_sched_ipi_handler(handler: SchedIpiFn) {
    unsafe {
        core::ptr::write(SCHED_IPI_HANDLER.get(), Some(handler));
    }
}

/// Schedule-IPI entry point, installed at `IPI_VECTOR_SCHED` (0xF1).
///
/// The handler runs on the interrupted CPU with GS already pointing at that
/// CPU's per-CPU record, so `current_cpu_id()` (which reads GS) is the CPU that
/// took the IPI. The conditional `swapgs` mirrors the timer ISR: an IPI taken
/// from the AP's kernel `hlt` loop must not swap (CS.RPL 0), while one taken
/// from user mode must, because GS then still holds the user base.
///
/// Only caller-saved registers are pushed: the C handler is ABI-bound to
/// preserve the callee-saved set, and it touches only the per-CPU counter and
/// the LAPIC EOI register.
///
/// # Safety
///
/// Must be installed in the IDT at `IPI_VECTOR_SCHED` with DPL 0.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
pub unsafe extern "C" fn sched_ipi_entry() {
    core::arch::naked_asm!(
        // Conditional swapgs: an IPI taken from user mode still has the user GS
        // base, so swap to the kernel GS before the handler reads per-CPU state;
        // taken in kernel mode (the AP `hlt` loop) GS already points at this
        // CPU's record and must not swap.
        "test   qword ptr [rsp + 8], 3",
        "jz     3f",
        "swapgs",
        "3:",
        // Save the caller-saved registers the handler may clobber.
        "push rax",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",

        // Call the registered handler if one is installed.
        "lea    rax, [rip + {handler}]",
        "mov    rax, [rax]",
        "test   rax, rax",
        "jz     4f",
        "call   rax",
        "4:",

        // Restore the caller-saved registers in reverse order.
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop rax",

        // Matching conditional swapgs before returning.
        "test   qword ptr [rsp + 8], 3",
        "jz     5f",
        "swapgs",
        "5:",
        "iretq",
        handler = sym SCHED_IPI_HANDLER,
    )
}

/// Registered TLB-shootdown handler, called by [`tlb_ipi_entry`].
#[used]
static TLB_IPI_HANDLER: SchedIpiCell = SchedIpiCell::new(None);

/// Register the function to call when a TLB-shootdown IPI arrives.
///
/// # Safety
///
/// Must be called before the local APIC can deliver `IPI_VECTOR_TLB`, and the
/// handler must be safe to run on any CPU in interrupt context. It must flush
/// the local TLB, credit the acknowledgement and EOI the LAPIC, but it must not
/// take the BKL: the sender may hold that lock while it waits for the ack.
pub unsafe fn set_tlb_ipi_handler(handler: SchedIpiFn) {
    unsafe {
        core::ptr::write(TLB_IPI_HANDLER.get(), Some(handler));
    }
}

/// TLB-shootdown entry point, installed at `IPI_VECTOR_TLB` (0xF3).
///
/// Mirrors [`sched_ipi_entry`]: the conditional `swapgs` makes the handler read
/// the interrupted CPU's per-CPU record whether the IPI arrived in user or
/// kernel mode, and only the caller-saved registers are pushed because the
/// registered handler is ABI-bound to preserve the rest. The handler runs with
/// interrupts off and returns here; it does not take the BKL.
///
/// # Safety
///
/// Must be installed in the IDT at `IPI_VECTOR_TLB` with DPL 0.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
pub unsafe extern "C" fn tlb_ipi_entry() {
    core::arch::naked_asm!(
        // Conditional swapgs: an IPI taken from user mode still has the user GS
        // base, so swap to the kernel GS before the handler reads per-CPU state;
        // taken in kernel mode GS already points at this CPU's record.
        "test   qword ptr [rsp + 8], 3",
        "jz     3f",
        "swapgs",
        "3:",
        // Save the caller-saved registers the handler may clobber.
        "push rax",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",

        // Call the registered handler if one is installed.
        "lea    rax, [rip + {handler}]",
        "mov    rax, [rax]",
        "test   rax, rax",
        "jz     4f",
        "call   rax",
        "4:",

        // Restore the caller-saved registers in reverse order.
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop rax",

        // Matching conditional swapgs before returning.
        "test   qword ptr [rsp + 8], 3",
        "jz     5f",
        "swapgs",
        "5:",
        "iretq",
        handler = sym TLB_IPI_HANDLER,
    )
}

/// Detect APIC mode and perform full initialization.
///
/// Reads the IA32_APIC_BASE MSR, determines xAPIC vs x2APIC vs PIC-only
/// mode, reprograms LINT0, enables the SVR, and masks all I/O APIC RTEs.
///
/// # Safety
///
/// Must be called in ring 0.  The identity map must cover the APIC and
/// I/O APIC MMIO regions (0xFEE00000 and 0xFEC00000).
pub unsafe fn detect_and_init() {
    unsafe {
        // SAFETY: caller guarantees ring 0.
        let base = detect_apic_base();
        if base == 0 || !apic_is_enabled() {
            *APIC_MODE.get() = ApicMode::PicOnly;
            return;
        }

        APIC_BASE.store(base, Ordering::Relaxed);

        if apic_is_x2apic() {
            *APIC_MODE.get() = ApicMode::X2Apic;
            // x2APIC uses MSR-based access, not MMIO
        } else {
            *APIC_MODE.get() = ApicMode::XApic;
        }

        // Initialize I/O APIC
        IOAPIC_BASE.store(DEFAULT_IOAPIC_BASE, Ordering::Relaxed);

        // Reprogram LINT0 if needed
        reprogram_lint0();

        // Set up SVR
        setup_svr();

        // Mask all I/O APIC RTEs
        init_ioapic();

        APIC_ENABLED.store(true, Ordering::Relaxed);
    }
}

/// Choose the local-APIC access mode to use for IPI delivery from the values
/// read out of `IA32_APIC_BASE`.
///
/// Returns `None` when the base is zero or the APIC is globally disabled, so
/// the caller knows there is no LAPIC to program. Factored out of
/// [`enable_local_apic_for_ipi`] so the decision is host-testable without the
/// MSR reads.
fn local_apic_ipi_mode(base: u64, enabled: bool, x2apic: bool) -> Option<ApicMode> {
    if base == 0 || !enabled {
        return None;
    }
    Some(if x2apic {
        ApicMode::X2Apic
    } else {
        ApicMode::XApic
    })
}

/// Enable the local APIC for IPI/INIT/SIPI delivery without switching device
/// IRQ acknowledgement to the APIC.
///
/// The 8259 PIC still delivers the timer and serial interrupts, so
/// `APIC_ENABLED` stays false and [`eoi`] keeps sending PIC EOIs. This only
/// brings the LAPIC up far enough to send INIT/SIPI to the APs and to accept an
/// IPI or spurious vector once the stubs are installed; migrating device IRQs to
/// the I/O APIC is a later milestone. Returns false when no usable LAPIC is
/// present, which keeps the caller on the uniprocessor path.
///
/// # Safety
///
/// Must be called in ring 0 with the identity map or physmap covering the APIC
/// window. Executes `rdmsr`/`wrmsr` and, in xAPIC mode, MMIO writes.
pub unsafe fn enable_local_apic_for_ipi() -> bool {
    unsafe {
        let base = detect_apic_base();
        let Some(mode) = local_apic_ipi_mode(base, apic_is_enabled(), apic_is_x2apic()) else {
            return false;
        };

        APIC_BASE.store(base, Ordering::Relaxed);
        *APIC_MODE.get() = mode;

        // Enabling the SVR lets the LAPIC accept IPIs and the spurious vector;
        // LINT0 stays as firmware left it (ExtINT), so PIC IRQs keep arriving.
        setup_svr();

        // Intentionally leave APIC_ENABLED false: device IRQs are acknowledged
        // through the PIC, and an APIC EOI for a PIC-delivered IRQ wedges the
        // timer.
        true
    }
}

/// IPI vectors reserved for SMP control. The IDT entries that deliver them are
/// installed with the AP bring-up path, not here.
pub const IPI_VECTOR_SCHED: u8 = 0xF1;
pub const IPI_VECTOR_HALT: u8 = 0xF2;
pub const IPI_VECTOR_TLB: u8 = 0xF3;

/// ICR low bit for an asserted level. Fixed delivery, physical destination and
/// edge trigger are all encoded as zero, so only the level bit is set.
const ICR_LEVEL_ASSERT: u32 = 1 << 14;
/// Destination shorthand field position in the ICR low word.
const ICR_SHORTHAND_SHIFT: u32 = 18;
/// "All excluding self" shorthand, needed for TLB shootdown.
const ICR_SHORTHAND_ALL_BUT_SELF: u32 = 3;
/// Delivery-status bit in the ICR low word; set while a send is in flight.
const ICR_DELIVERY_STATUS: u32 = 1 << 12;
/// Bound on delivery-status polls. A LAPIC that never clears the bit must not
/// wedge the CPU, so the caller sees failure instead.
const ICR_POLL_LIMIT: u32 = 1_000_000;

/// Read the current CPU's local APIC id.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled.
pub unsafe fn apic_id() -> u32 {
    unsafe { apic_id_from_reg(*APIC_MODE.get(), apic_read(APIC_ID_OFF)) }
}

/// Extract the APIC id from a raw id-register value for a given mode.
///
/// xAPIC packs the 8-bit id into bits 24-31, x2APIC exposes the full id in the
/// low 32 bits, and a PIC-only system has no APIC id.
pub fn apic_id_from_reg(mode: ApicMode, reg: u32) -> u32 {
    match mode {
        ApicMode::X2Apic => reg,
        ApicMode::XApic => (reg >> 24) & 0xFF,
        ApicMode::PicOnly => 0,
    }
}

/// Build the low half of the ICR for a fixed, edge-triggered, physical
/// destination IPI with the level line asserted.
///
/// `dest_shorthand` is 0 for the destination field, 1 for self, 2 for all CPUs
/// including self, or 3 for all CPUs excluding self.
pub fn icr_low(dest_shorthand: u32, vector: u8) -> u32 {
    let vector = vector as u32 & 0xFF;
    let shorthand = (dest_shorthand & 0x3) << ICR_SHORTHAND_SHIFT;
    vector | shorthand | ICR_LEVEL_ASSERT
}

/// Build the xAPIC ICR high half: the 8-bit destination id in bits 24-31.
pub fn icr_high(dest_apic_id: u32) -> u32 {
    (dest_apic_id & 0xFF) << 24
}

/// Build the low half of the x2APIC ICR. Same fixed fields as [`icr_low`], for
/// a single physical destination.
pub fn x2apic_icr_low(vector: u8) -> u32 {
    (vector as u32 & 0xFF) | ICR_LEVEL_ASSERT
}

/// Build the x2APIC ICR high half: the full 32-bit destination id.
pub fn x2apic_icr_high(dest_apic_id: u32) -> u32 {
    dest_apic_id
}

/// Spin until the ICR delivery-status bit clears, bounded by [`ICR_POLL_LIMIT`].
unsafe fn wait_for_ipi_delivery(read_icr: unsafe fn(u32) -> u32, offset: u32) -> bool {
    let mut spins = 0u32;
    unsafe {
        while read_icr(offset) & ICR_DELIVERY_STATUS != 0 {
            spins += 1;
            if spins >= ICR_POLL_LIMIT {
                return false;
            }
            core::hint::spin_loop();
        }
    }
    true
}

/// Send a fixed-delivery IPI to one physical destination.
///
/// Returns false in PIC-only mode or if the delivery-status bit never clears.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled.
pub unsafe fn send_ipi(dest_apic_id: u32, vector: u8) -> bool {
    unsafe {
        match *APIC_MODE.get() {
            ApicMode::X2Apic => {
                let icr = ((x2apic_icr_high(dest_apic_id) as u64) << 32)
                    | x2apic_icr_low(vector) as u64;
                asm::wrmsr(x2apic_msr(APIC_ICR_LOW_OFF), icr);
                wait_for_ipi_delivery(x2apic_read, APIC_ICR_LOW_OFF)
            }
            ApicMode::XApic => {
                apic_write(APIC_ICR_HIGH_OFF, icr_high(dest_apic_id));
                apic_write(APIC_ICR_LOW_OFF, icr_low(0, vector));
                wait_for_ipi_delivery(apic_read, APIC_ICR_LOW_OFF)
            }
            ApicMode::PicOnly => false,
        }
    }
}

/// Send a fixed-delivery IPI to every CPU except the caller.
///
/// Uses the all-excluding-self shorthand, so no destination id is written. The
/// TLB shootdown path will use this.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled.
pub unsafe fn send_ipi_broadcast_excluding_self(vector: u8) -> bool {
    unsafe {
        match *APIC_MODE.get() {
            ApicMode::X2Apic => {
                let low = x2apic_icr_low(vector)
                    | (ICR_SHORTHAND_ALL_BUT_SELF << ICR_SHORTHAND_SHIFT);
                // The destination field is ignored under the shorthand.
                asm::wrmsr(x2apic_msr(APIC_ICR_LOW_OFF), low as u64);
                wait_for_ipi_delivery(x2apic_read, APIC_ICR_LOW_OFF)
            }
            ApicMode::XApic => {
                let low = icr_low(ICR_SHORTHAND_ALL_BUT_SELF, vector);
                apic_write(APIC_ICR_LOW_OFF, low);
                wait_for_ipi_delivery(apic_read, APIC_ICR_LOW_OFF)
            }
            ApicMode::PicOnly => false,
        }
    }
}

/// Position of the delivery-mode field in the ICR low word.
const ICR_DELIVERY_MODE_SHIFT: u32 = 8;
/// INIT delivery mode (bits 8-10 = 101).
const ICR_DELIVERY_INIT: u32 = 5;
/// STARTUP (SIPI) delivery mode (bits 8-10 = 110).
const ICR_DELIVERY_STARTUP: u32 = 6;
/// Level-triggered bit in the ICR low word.
const ICR_TRIGGER_LEVEL: u32 = 1 << 15;

/// Build the ICR low word for an INIT to a single physical destination.
///
/// INIT is level-triggered with the level asserted and no shorthand; the
/// vector field is ignored, so it is left zero. A matching deassert is not
/// sent: the INIT delivery mode releases the line itself.
pub fn icr_init_low() -> u32 {
    (ICR_DELIVERY_INIT << ICR_DELIVERY_MODE_SHIFT) | ICR_TRIGGER_LEVEL | ICR_LEVEL_ASSERT
}

/// Build the ICR low word for a STARTUP (SIPI) to a single physical
/// destination.
///
/// STARTUP is edge-triggered with no shorthand; the vector field carries the
/// target page number (physical address >> 12), which for `0x8000` is `0x08`.
pub fn icr_startup_low(page: u8) -> u32 {
    (ICR_DELIVERY_STARTUP << ICR_DELIVERY_MODE_SHIFT) | (page as u32 & 0xFF)
}

/// Pack an x2APIC ICR value: the 32-bit destination id in the high half and the
/// low word built by [`icr_init_low`] or [`icr_startup_low`] in the low half.
pub fn x2apic_icr64(dest_apic_id: u32, low: u32) -> u64 {
    ((dest_apic_id as u64) << 32) | low as u64
}

/// Send an INIT to one physical destination.
///
/// Returns false in PIC-only mode or if the delivery-status bit never clears.
/// The caller is responsible for the INIT-to-SIPI delay.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled.
pub unsafe fn send_init_ipi(dest_apic_id: u32) -> bool {
    unsafe {
        match *APIC_MODE.get() {
            ApicMode::X2Apic => {
                let icr = x2apic_icr64(dest_apic_id, icr_init_low());
                asm::wrmsr(x2apic_msr(APIC_ICR_LOW_OFF), icr);
                wait_for_ipi_delivery(x2apic_read, APIC_ICR_LOW_OFF)
            }
            ApicMode::XApic => {
                apic_write(APIC_ICR_HIGH_OFF, icr_high(dest_apic_id));
                apic_write(APIC_ICR_LOW_OFF, icr_init_low());
                wait_for_ipi_delivery(apic_read, APIC_ICR_LOW_OFF)
            }
            ApicMode::PicOnly => false,
        }
    }
}

/// Send a STARTUP (SIPI) to one physical destination, targeting the page at
/// `page << 12`.
///
/// Returns false in PIC-only mode or if the delivery-status bit never clears.
/// For the trampoline at `0x8000`, `page` is `0x08`. The caller sends the two
/// SIPIs and honours the inter-SIPI delay.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled.
pub unsafe fn send_sipi(dest_apic_id: u32, page: u8) -> bool {
    unsafe {
        let low = icr_startup_low(page);
        match *APIC_MODE.get() {
            ApicMode::X2Apic => {
                asm::wrmsr(x2apic_msr(APIC_ICR_LOW_OFF), x2apic_icr64(dest_apic_id, low));
                wait_for_ipi_delivery(x2apic_read, APIC_ICR_LOW_OFF)
            }
            ApicMode::XApic => {
                apic_write(APIC_ICR_HIGH_OFF, icr_high(dest_apic_id));
                apic_write(APIC_ICR_LOW_OFF, low);
                wait_for_ipi_delivery(apic_read, APIC_ICR_LOW_OFF)
            }
            ApicMode::PicOnly => false,
        }
    }
}

/// LAPIC timer divide configuration for a divide-by-16 prescaler (value 0b0011).
const APIC_TIMER_DIV_16: u32 = 0x3;

/// Build an LVT timer entry: vector, optional periodic mode (bit 17) and mask
/// (bit 16). Delivery mode stays Fixed (bits 8-10 zero).
pub fn lvt_timer_value(vector: u8, periodic: bool, masked: bool) -> u32 {
    let mut value = vector as u32 & 0xFF;
    if periodic {
        value |= 1 << 17;
    }
    if masked {
        value |= 1 << 16;
    }
    value
}

/// Store the periodic LAPIC count calibrated on the BSP.
///
/// A value of 0 means calibration failed; dependents treat it as "do not arm a
/// local timer". Release ordering pairs with [`lapic_periodic_count`] so an AP
/// observes the count before it programs its timer.
pub fn set_lapic_periodic_count(n: u32) {
    LAPIC_PERIODIC_COUNT.store(n, Ordering::Release);
}

/// The calibrated periodic LAPIC count, or 0 if calibration has not run or
/// failed.
pub fn lapic_periodic_count() -> u32 {
    LAPIC_PERIODIC_COUNT.load(Ordering::Acquire)
}

/// Program and start the local APIC timer with the divide-by-16 prescaler.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled.
pub unsafe fn start_lapic_timer(vector: u8, initial_count: u32, periodic: bool) {
    unsafe {
        apic_write(APIC_TIMER_DIV_OFF, APIC_TIMER_DIV_16);
        apic_write(APIC_TIMER_OFF, lvt_timer_value(vector, periodic, false));
        apic_write(APIC_TIMER_INITCNT_OFF, initial_count);
    }
}

/// Mask the local APIC timer and zero its initial count.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled.
pub unsafe fn stop_lapic_timer() {
    unsafe {
        apic_write(APIC_TIMER_OFF, lvt_timer_value(0, false, true));
        apic_write(APIC_TIMER_INITCNT_OFF, 0);
    }
}

/// Remaining count of the local APIC timer, or 0 once it has fired.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled.
pub unsafe fn lapic_timer_current() -> u32 {
    unsafe { apic_read(APIC_TIMER_CURRCNT_OFF) }
}

/// Scale a measured LAPIC tick count to the initial count for `target_hz`.
///
/// `elapsed_ticks` is how many LAPIC ticks elapsed over `elapsed_us`
/// microseconds. The result is the count for one period of `target_hz`,
/// saturated to 32 bits. A zero input yields zero instead of a divide by zero.
pub fn calibrate_lapic_timer_from_elapsed(
    elapsed_ticks: u32,
    elapsed_us: u32,
    target_hz: u32,
) -> u32 {
    if elapsed_us == 0 || target_hz == 0 {
        return 0;
    }
    let numerator = elapsed_ticks as u64 * 1_000_000;
    let denominator = elapsed_us as u64 * target_hz as u64;
    (numerator / denominator).min(u32::MAX as u64) as u32
}

/// PIT channel 2 gate and status port: bit 0 gates the channel, bit 1 enables
/// the speaker, bit 5 reflects the channel's output.
const PIT_CH2_GATE_PORT: u16 = 0x61;
const PIT_CH2_GATE: u8 = 1 << 0;
const PIT_CH2_SPEAKER: u8 = 1 << 1;
const PIT_CH2_OUT: u8 = 1 << 5;
/// PIT channel 2 data port.
const PIT_DATA2: u16 = 0x42;
/// Channel 2, lobyte/hibyte access, mode 0 (output goes high on terminal count).
const PIT_CH2_MODE0: u8 = 0xB0;
/// About 10 ms at `PIT_BASE_FREQ`, long enough to measure and well inside the
/// 16-bit counter's 54 ms maximum.
const PIT_CH2_COUNT: u16 = 11_932;
/// Bound on output polling; each iteration is one port read.
const PIT_CALIBRATION_POLL_LIMIT: u32 = 1_000_000;

/// Calibrate the local APIC timer against PIT channel 2.
///
/// Boot-only. It must run once on the BSP with the LAPIC enabled and PIT
/// channel 2 otherwise idle. It starts the LAPIC timer one-shot and masked with
/// a full count, waits for the PIT reference interval, and scales the elapsed
/// count for `target_hz`. Returns 0 if the interval never completes. The PIT
/// gate and speaker state are restored before returning.
///
/// # Safety
///
/// Must be called in ring 0 with the local APIC enabled. Programs PIT channel 2
/// directly, so it must not race a live channel 2 user.
pub unsafe fn calibrate_lapic_timer(target_hz: u32) -> u32 {
    unsafe {
        let saved = asm::inb(PIT_CH2_GATE_PORT);
        // Gate the channel off and silence the speaker while it is repurposed.
        asm::outb(PIT_CH2_GATE_PORT, saved & !(PIT_CH2_GATE | PIT_CH2_SPEAKER));
        asm::outb(PIT_CMD, PIT_CH2_MODE0);
        asm::outb(PIT_DATA2, (PIT_CH2_COUNT & 0xFF) as u8);
        asm::outb(PIT_DATA2, (PIT_CH2_COUNT >> 8) as u8);

        // One-shot, masked, full count, so the counter cannot wrap during the
        // reference interval.
        apic_write(APIC_TIMER_DIV_OFF, APIC_TIMER_DIV_16);
        apic_write(APIC_TIMER_OFF, lvt_timer_value(0, false, true));
        apic_write(APIC_TIMER_INITCNT_OFF, 0xFFFF_FFFF);

        // Opening the gate starts the count; the output rises on terminal
        // count.
        asm::outb(PIT_CH2_GATE_PORT, (saved & !PIT_CH2_SPEAKER) | PIT_CH2_GATE);
        let mut completed = false;
        for _ in 0..PIT_CALIBRATION_POLL_LIMIT {
            if asm::inb(PIT_CH2_GATE_PORT) & PIT_CH2_OUT != 0 {
                completed = true;
                break;
            }
            core::hint::spin_loop();
        }

        let remaining = apic_read(APIC_TIMER_CURRCNT_OFF);
        apic_write(APIC_TIMER_INITCNT_OFF, 0);
        asm::outb(PIT_CH2_GATE_PORT, saved);

        if !completed {
            return 0;
        }
        let elapsed_ticks = 0xFFFF_FFFFu32.wrapping_sub(remaining);
        let elapsed_us = (PIT_CH2_COUNT as u64 * 1_000_000 / PIT_BASE_FREQ as u64) as u32;
        calibrate_lapic_timer_from_elapsed(elapsed_ticks, elapsed_us, target_hz)
    }
}

/// I/O port delays for PIC programming (short I/O delay via `jmp`).
///
/// # Safety
///
/// Must be called with I/O privileges.
unsafe fn io_delay() {
    unsafe {
        core::arch::asm!("jmp 2f", "2:", options(nomem, nostack, preserves_flags));
    }
}

/// Return the PIC IMR data port for a given IRQ line.
///
/// IRQs 0-7 map to the master PIC (port 0x21), IRQs 8-15 to slave (0xA1).
pub fn pic_imr_port(irq: u32) -> u16 {
    if irq < 8 {
        crate::interrupt::PIC_MASTER_DATA // 0x21
    } else {
        crate::interrupt::PIC_SLAVE_DATA // 0xA1
    }
}

/// Return the IMR bit mask for a given IRQ line.
///
/// IRQ N maps to bit N in the IMR, modulo 8.
pub fn pic_imr_bit(irq: u32) -> u8 {
    1u8 << (irq % 8)
}

/// Return the I/O APIC RTE register index for a given IRQ line.
pub fn ioapic_rte_index(irq: u32) -> u32 {
    IOAPIC_REDIR_TBL + irq * 2
}

/// Remap the 8259A PIC to the given vector bases.
///
/// Programs ICW1–ICW4 to relocate the master PIC to `master_base` and
/// the slave PIC to `slave_base` (typically 0x20 and 0x28).  After
/// remapping, hardware IRQs 0-15 will deliver vectors
/// `master_base..master_base+7` and `slave_base..slave_base+7`.
///
/// This must be done before enabling interrupts to avoid spurious
/// interrupts from the PIC at the BIOS-default vectors (8 and 0x70).
///
/// # Safety
///
/// Must be called in ring 0.  Should be called once during boot before
/// `sti`.
pub unsafe fn remap_pic(master_base: u8, slave_base: u8) {
    use crate::asm;

    unsafe {
        let mask_master = asm::inb(pic_imr_port(0));
        io_delay();
        let mask_slave = asm::inb(pic_imr_port(8));
        io_delay();

        // ICW1: begin initialization (edge triggered, cascade, ICW4)
        asm::outb(crate::interrupt::PIC_MASTER_CMD, 0x11);
        io_delay();
        asm::outb(crate::interrupt::PIC_SLAVE_CMD, 0x11);
        io_delay();

        // ICW2: vector base addresses
        asm::outb(crate::interrupt::PIC_MASTER_DATA, master_base);
        io_delay();
        asm::outb(crate::interrupt::PIC_SLAVE_DATA, slave_base);
        io_delay();

        // ICW3: cascade identity
        asm::outb(crate::interrupt::PIC_MASTER_DATA, 0x04);
        io_delay();
        asm::outb(crate::interrupt::PIC_SLAVE_DATA, 0x02);
        io_delay();

        // ICW4: 8086 mode, automatic EOI off
        asm::outb(crate::interrupt::PIC_MASTER_DATA, 0x01);
        io_delay();
        asm::outb(crate::interrupt::PIC_SLAVE_DATA, 0x01);
        io_delay();

        // Restore saved masks
        asm::outb(crate::interrupt::PIC_MASTER_DATA, mask_master);
        io_delay();
        asm::outb(crate::interrupt::PIC_SLAVE_DATA, mask_slave);
        io_delay();
    }
}

/// Enable the APIC (public alias for `detect_and_init`).
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn enable_apic() {
    unsafe { detect_and_init() }
}

/// Set the IRQ vector for a given IRQ line.
///
/// When the APIC is active, configures the I/O APIC RTE.  When not
/// active, this is a no-op (PIC handles vector assignment via `remap_pic`).
///
/// # Safety
///
/// Must be called in ring 0 with a mapped I/O APIC.
pub unsafe fn set_irq_vector(irq: u32, vector: u8) {
    unsafe {
        if !APIC_ENABLED.load(Ordering::Relaxed) {
            return;
        }
        let reg = ioapic_rte_index(irq);
        ioapic_write(reg, vector as u32);
        ioapic_write(reg + 1, 0);
    }
}

/// Mask (disable) a specific IRQ line.
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn mask_irq(irq: u32) {
    use crate::asm;

    unsafe {
        if APIC_ENABLED.load(Ordering::Relaxed) {
            let reg = ioapic_rte_index(irq);
            let val = ioapic_read(reg);
            ioapic_write(reg, val | 0x10000);
        } else {
            let port = pic_imr_port(irq);
            let bit = pic_imr_bit(irq);
            let imr = asm::inb(port);
            asm::outb(port, imr | bit);
        }
    }
}

/// Unmask (enable) a specific IRQ line.
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn unmask_irq(irq: u32) {
    use crate::asm;

    unsafe {
        if APIC_ENABLED.load(Ordering::Relaxed) {
            let reg = ioapic_rte_index(irq);
            let val = ioapic_read(reg);
            ioapic_write(reg, val & !0x10000);
        } else {
            let port = pic_imr_port(irq);
            let bit = pic_imr_bit(irq);
            let imr = asm::inb(port);
            asm::outb(port, imr & !bit);
        }
    }
}

/// Get the current APIC mode.
pub fn current_apic_mode() -> ApicMode {
    unsafe { *APIC_MODE.get() }
}

/// Get whether the APIC is currently enabled.
pub fn is_apic_enabled() -> bool {
    APIC_ENABLED.load(Ordering::Relaxed)
}

/// PIT I/O ports.
pub const PIT_DATA0: u16 = 0x40;
pub const PIT_CMD: u16 = 0x43;

/// PIT base frequency (1.19318 MHz).
pub const PIT_BASE_FREQ: u32 = 1_193_182;

/// Program PIT channel 0 in mode 3 (square wave) at the given frequency.
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn init_pit(freq: u32) {
    use crate::asm;
    unsafe {
        let divisor = (PIT_BASE_FREQ / freq) as u16;
        // Mode 3 (square wave), channel 0, lo/hi access
        asm::outb(PIT_CMD, 0x36);
        asm::outb(PIT_DATA0, (divisor & 0xFF) as u8);
        asm::outb(PIT_DATA0, (divisor >> 8) as u8);
    }
}

/// Function pointer type for the timer interrupt handler.
pub type TimerIsrFn = unsafe extern "C" fn();

struct TimerIsrCell(UnsafeCell<Option<TimerIsrFn>>);
unsafe impl Sync for TimerIsrCell {}
impl TimerIsrCell {
    const fn new(val: Option<TimerIsrFn>) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut Option<TimerIsrFn> {
        self.0.get()
    }
}

/// Registered timer ISR handler.  Called by the assembly trampoline.
#[used]
static TIMER_ISR_HANDLER: TimerIsrCell = TimerIsrCell::new(None);

/// Register the function to call on each timer tick.
///
/// # Safety
///
/// Must be called once during boot.  The function is called from
/// interrupt context and must be re-entrant safe.
pub unsafe fn set_timer_isr_handler(handler: TimerIsrFn) {
    unsafe {
        core::ptr::write(TIMER_ISR_HANDLER.get(), Some(handler));
    }
}

/// CMOS I/O index port.
const RTC_INDEX_PORT: u16 = 0x70;
/// CMOS I/O data port.
const RTC_DATA_PORT: u16 = 0x71;

/// RTC register A address.
const RTC_REGA_ADDR: u8 = 0x0A;
/// RTC register B address.
const RTC_REGB_ADDR: u8 = 0x0B;
/// RTC register C address.
const RTC_REGC_ADDR: u8 = 0x0C;

/// RTC rate select mask.
const RTC_A_RS: u8 = 0x0F;
/// Normal divider value.
const RTC_A_DV_OK: u8 = 0x20;
/// Periodic interrupt enable.
const RTC_B_PIE: u8 = 0x40;

/// RTC IRQ number.
const RTC_IRQ: u32 = 8;

/// Initialize the profiling clock using the RTC (CMOS) periodic interrupt.
///
/// Programs the RTC to generate periodic interrupts at `freq` rate.
/// `freq` is an RTC rate select code (see RTC_A_RS).
/// Returns the IRQ number (typically 8) on success, or a negative error.
///
/// # Safety
///
/// Must be called after interrupt system initialization, with interrupts disabled.
pub unsafe fn arch_init_profile_clock(freq: u8) -> i32 {
    unsafe {
        // Read current RTC register A.
        asm::outb(RTC_INDEX_PORT, RTC_REGA_ADDR);
        let _reg_a = asm::inb(RTC_DATA_PORT);

        // Set rate select bits in register A.
        asm::outb(RTC_INDEX_PORT, RTC_REGA_ADDR);
        asm::outb(RTC_DATA_PORT, RTC_A_DV_OK | (freq & RTC_A_RS));

        // Enable periodic interrupt in register B.
        asm::outb(RTC_INDEX_PORT, RTC_REGB_ADDR);
        let reg_b = asm::inb(RTC_DATA_PORT);
        asm::outb(RTC_INDEX_PORT, RTC_REGB_ADDR);
        asm::outb(RTC_DATA_PORT, reg_b | RTC_B_PIE);

        // Read register C to clear any pending interrupt.
        asm::outb(RTC_INDEX_PORT, RTC_REGC_ADDR);
        let _reg_c = asm::inb(RTC_DATA_PORT);
        let _ = _reg_c;

        RTC_IRQ as i32
    }
}

/// Stop the profiling clock — disable RTC periodic interrupts.
///
/// # Safety
///
/// Must be called with interrupts disabled.
pub unsafe fn arch_stop_profile_clock() {
    unsafe {
        // Disable periodic interrupt in register B.
        asm::outb(RTC_INDEX_PORT, RTC_REGB_ADDR);
        let reg_b = asm::inb(RTC_DATA_PORT);
        asm::outb(RTC_INDEX_PORT, RTC_REGB_ADDR);
        asm::outb(RTC_DATA_PORT, reg_b & !RTC_B_PIE);
    }
}

/// Acknowledge the profile clock interrupt — read RTC register C.
///
/// # Safety
///
/// Must be called from the profile clock interrupt handler.
pub unsafe fn arch_ack_profile_clock() {
    unsafe {
        asm::outb(RTC_INDEX_PORT, RTC_REGC_ADDR);
        let _reg_c = asm::inb(RTC_DATA_PORT);
        let _ = _reg_c;
    }
}

/// Function pointer type for the profile clock interrupt handler.
pub type ProfileClockFn = unsafe extern "C" fn();

struct ProfileClockCell(UnsafeCell<Option<ProfileClockFn>>);
unsafe impl Sync for ProfileClockCell {}
impl ProfileClockCell {
    const fn new(val: Option<ProfileClockFn>) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut Option<ProfileClockFn> {
        self.0.get()
    }
}

/// Registered profile clock ISR handler.
#[used]
static PROFILE_CLOCK_HANDLER: ProfileClockCell = ProfileClockCell::new(None);

/// Register the function to call on each profile clock tick.
///
/// # Safety
///
/// Must be called once during boot.
pub unsafe fn set_profile_clock_handler(handler: ProfileClockFn) {
    unsafe {
        core::ptr::write(PROFILE_CLOCK_HANDLER.get(), Some(handler));
    }
}

/// Profile clock interrupt trampoline.
///
/// 1. Calls the registered `PROFILE_CLOCK_HANDLER`
/// 2. Acknowledges the RTC interrupt (reads reg C)
/// 3. Sends EOI to the slave PIC (IRQ 8 is on slave)
/// 4. Returns via iretq
///
/// # Safety
///
/// Must be set as an interrupt gate in the IDT at vector 0x28 (IRQ 8).
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn profile_clock_isr_entry() {
    core::arch::naked_asm!(
        "push rax",
        "push rcx",
        "push rdx",
        "push rdi",
        "push rsi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",

        // Call the registered handler.
        "lea rax, [rip + {handler}]",
        "mov rax, [rax]",
        "test rax, rax",
        "jz 2f",
        "call rax",
        "2:",

        // Acknowledge RTC interrupt (read register C).
        "mov al, 0x0C",
        "out 0x70, al",
        "in al, 0x71",

        // Send EOI to slave PIC (IRQ 8-15).
        "mov al, 0x20",
        "out 0xA0, al",
        // Also send EOI to master PIC (cascade).
        "out 0x20, al",

        // Restore caller-saved registers.
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rsi",
        "pop rdi",
        "pop rdx",
        "pop rcx",
        "pop rax",

        "iretq",
        handler = sym PROFILE_CLOCK_HANDLER,
    );
}

/// NMI statistical profiling handler trampoline.
///
/// Called when the APIC LVT timer is configured in NMI delivery mode.
/// Saves registers, calls the registered NMI handler, and returns via iretq.
///
/// # Safety
///
/// Must be called from NMI context.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nmi_profile_entry() {
    core::arch::naked_asm!(
        "push rax",
        "push rcx",
        "push rdx",
        "push rdi",
        "push rsi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",

        // Call the registered NMI handler.
        "lea rax, [rip + {handler}]",
        "mov rax, [rax]",
        "test rax, rax",
        "jz 2f",
        "call rax",
        "2:",

        // Restore caller-saved registers.
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rsi",
        "pop rdi",
        "pop rdx",
        "pop rcx",
        "pop rax",

        "iretq",
        handler = sym NMI_PROFILE_HANDLER,
    );
}

/// NMI profile handler function pointer type.
pub type NmiProfileFn = unsafe extern "C" fn();

struct NmiProfileCell(UnsafeCell<Option<NmiProfileFn>>);
unsafe impl Sync for NmiProfileCell {}
impl NmiProfileCell {
    const fn new(val: Option<NmiProfileFn>) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut Option<NmiProfileFn> {
        self.0.get()
    }
}

/// Registered NMI profile handler.
#[used]
static NMI_PROFILE_HANDLER: NmiProfileCell = NmiProfileCell::new(None);

/// Register the function to call on each NMI profile tick.
///
/// # Safety
///
/// Must be called once during boot.
pub unsafe fn set_nmi_profile_handler(handler: NmiProfileFn) {
    unsafe {
        core::ptr::write(NMI_PROFILE_HANDLER.get(), Some(handler));
    }
}

/// Timer interrupt trampoline address — set this in the IDT entry.
///
/// This naked asm trampoline:
/// 1. Calls the registered `TIMER_ISR_HANDLER`
/// 2. Sends EOI to the master PIC (port 0x20)
/// 3. Returns via iretq
///
/// # Safety
///
/// Call the registered timer handler and perform EOI.
///
/// This is called from the assembly `timer_isr_entry`. The assembly saves
/// all registers before calling this, so we can freely use C-registers.
///
/// # Safety
///
/// Must be called from the timer ISR with interrupts disabled.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn timer_isr_c_handler() {
    unsafe {
        // Call the registered handler if any.
        let ptr = TIMER_ISR_HANDLER.get();
        if let Some(handler) = *ptr {
            handler();
        }
        // Acknowledge on this CPU. The BSP's timer is the PIT/8259 line, so it
        // needs the PIC EOI that `eoi` sends; an AP's tick is its own LAPIC
        // timer, so it must write the LAPIC EOI (an AP has no PIC line in
        // service).
        if apic_is_bsp() {
            eoi();
        } else {
            eoi_lapic();
        }
    }
}

/// Timer interrupt entry point — installed in the IDT.
///
/// Assembly trampoline that:
/// 1. Saves ALL GPRs
/// 2. Calls `timer_isr_c_handler()` which calls the handler + EOI
/// 3. Checks if we interrupted kernel mode (CS.RPL) or user mode
/// 4. For kernel mode: restores GPRs, clears IF in saved RFLAGS, ret
/// 5. For user mode: context-switches — saves the interrupted context
///    into the current process's p_reg, picks the next runnable process,
///    and restores it (C MINIX `apic_hwint` → `switch_to_user`)
///
/// # Safety
///
/// Must be installed in the IDT as an interrupt gate for the timer
/// vector. Called from hardware interrupt context with interrupts
/// disabled. Must be called in ring 0.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
pub unsafe extern "C" fn timer_isr_entry() {
    core::arch::naked_asm!(
        // Conditional swapgs: an interrupt taken from user mode still has the
        // user GS base, so swap to the kernel GS before any handler reads
        // per-CPU state; an interrupt taken in kernel mode already has it and
        // must not swap. This is the pair for the user-mode resume through
        // `restore`, which swaps back to the user GS on the way to iretq. The
        // kernel-mode return below does not swap.
        "test   qword ptr [rsp + 8], 3",
        "jz     3f",
        "swapgs",
        "3:",
        // Save ALL general-purpose registers (15 pushes = 120 bytes).
        "push rax",
        "push rcx",
        "push rdx",
        "push rbx",
        "push rbp",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push   r15",

        // Take the BKL for the handler. Interrupts are off on entry; the
        // user-mode path reaches `restore`, which releases the whole depth.
        "call   {bkl_enter}",

        // Call the C handler (timer callback + EOI).
        "call   {c_handler}",

        // Check CS.RPL with GPRs still pushed — CS is at [rsp+128]
        // (15 pushes = 120 bytes; CS is the 2nd slot of the CPU frame).
        "mov    rdx, [rsp + 128]",
        "and    rdx, 3",
        "cmp    rdx, 0",
        "je     1f",                    // kernel mode (RPL=0)

        // User mode — this ISR is a context-switch point (C MINIX
        // apic_hwint → switch_to_user): save the interrupted context
        // into the current process's p_reg, pick the next runnable
        // process, and restore it. Never iretq from the frame directly.
        "mov    rdi, rsp",              // frame = ISR frame (15 GPRs + CPU frame)
        "call   save_timer_context",   // rax = current proc
        "add    rsp, 160",             // discard 15 GPRs + 40-byte CPU frame
        "test   rax, rax",
        "jz     2f",                    // no current proc: halt
        "mov    r15, rax",             // r15 = current (callee-saved)
        "call   pick_proc_raw",        // rax = next runnable or null
        "test   rax, rax",
        "cmovz  rax, r15",             // rax = next if runnable, else current
        "mov    r12, rax",             // r12 = effective next (callee-saved)
        "cmp    rax, r15",
        "je     4f",                   // switching to the same process: skip
        "mov    rdi, rax",
        "call   isr_deliver_msg",
        "4:",
        "mov    rdi, r12",
        "call   set_cpulocal_proc_asm",
        "mov    rdi, rax",
        "call   restore",              // never returns
        "2:",
        "cli",
        "hlt",
        "jmp    2b",

        // Kernel mode: restore the 15 GPRs, clear IF in the saved RFLAGS
        // (the interrupted kernel code had IF=1; do not re-enter the ISR
        // before the next scheduling point), and ret. QEMU TCG pushes a
        // 40-byte frame even for same-ring interrupts, so the frame is
        // [RIP, CS, RFLAGS, old_RSP, old_SS] with old_RSP at [rsp+24].
        //
        // The return is built purely on the stack — no GPR is clobbered.
        // (The previous code popped RIP into rcx and RFLAGS into r11 to
        // rebuild the return, corrupting rcx/r11 for the interrupted
        // kernel code. With the console-read halt (IF=1 in kernel mode) a
        // serial IRQ can fire mid-loop, and the clobbered rcx — which held
        // the read buffer pointer — made try_read's store write the byte
        // into kernel text at the interrupted RIP, corrupting code and
        // causing an observed ud2 at RIP=0x13.)
        "1:",
        // Kernel-mode return: drop the recursion this ISR took.
        "call   {bkl_exit}",
        "pop    r15",
        "pop    r14",
        "pop    r13",
        "pop    r12",
        "pop    r11",
        "pop    r10",
        "pop    r9",
        "pop    r8",
        "pop    rdi",
        "pop    rsi",
        "pop    rbp",
        "pop    rbx",
        "pop    rdx",
        "pop    rcx",
        "pop    rax",
        "and    qword ptr [rsp + 16], 0xfffffffffffffdff",
        "push   qword ptr [rsp + 16]",
        "popfq",
        "mov    rsp, [rsp + 24]",
        "push   qword ptr [rsp - 40]",
        "ret",

        c_handler = sym timer_isr_c_handler,
        bkl_enter = sym crate::hal::bkl_enter,
        bkl_exit = sym crate::hal::bkl_exit,
    )
}

// Serial (COM1) interrupt handler

/// Function pointer type for the serial interrupt handler.
pub type SerialIsrFn = unsafe extern "C" fn();

struct SerialIsrCell(UnsafeCell<Option<SerialIsrFn>>);
unsafe impl Sync for SerialIsrCell {}
impl SerialIsrCell {
    const fn new(val: Option<SerialIsrFn>) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut Option<SerialIsrFn> {
        self.0.get()
    }
}

/// Registered serial ISR handler. Called by the assembly trampoline.
#[used]
static SERIAL_ISR_HANDLER: SerialIsrCell = SerialIsrCell::new(None);

/// Register the function to call on each serial port interrupt.
///
/// # Safety
///
/// Must be called before enabling serial interrupts.
pub unsafe fn set_serial_isr_handler(handler: SerialIsrFn) {
    unsafe {
        core::ptr::write(SERIAL_ISR_HANDLER.get(), Some(handler));
    }
}

/// Assembly entry point for COM1 serial interrupt (IRQ 4 → vector 0x24).
///
/// 1. Calls the registered `SERIAL_ISR_HANDLER`
/// 2. Sends EOI to the master PIC (port 0x20)
/// 3. Checks if we interrupted kernel mode (CS.RPL) or user mode
/// 4. For kernel mode: restores GPRs, clears IF in saved RFLAGS, ret
/// 5. For user mode: context-switches like the timer ISR — every
///    interrupt is a context-switch point in C MINIX (`apic_hwint`)
///
/// # Safety
///
/// Must be installed in the IDT at vector 0x24 with DPL 0.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
pub unsafe extern "C" fn serial_isr_entry() {
    core::arch::naked_asm!(
        // Conditional swapgs: an interrupt taken from user mode still has the
        // user GS base, so swap to the kernel GS before any handler reads
        // per-CPU state; an interrupt taken in kernel mode already has it and
        // must not swap. This is the pair for the user-mode resume through
        // `restore`, which swaps back to the user GS on the way to iretq. The
        // kernel-mode return below does not swap.
        "test   qword ptr [rsp + 8], 3",
        "jz     5f",
        "swapgs",
        "5:",
        // Save ALL general-purpose registers (15 pushes = 120 bytes).
        "push rax",
        "push rcx",
        "push rdx",
        "push rbx",
        "push rbp",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",

        // Take the BKL for the handler. Interrupts are off on entry; the
        // user-mode path reaches `restore`, which releases the whole depth.
        "call   {bkl_enter}",

        // Call the registered C handler.
        "lea    rax, [rip + {handler}]",
        "mov    rax, [rax]",
        "test   rax, rax",
        "jz     3f",
        "call   rax",
        "3:",

        // Send EOI to master PIC (IRQ 0-7).
        "mov    al, 0x20",
        "out    0x20, al",

        // Check CS.RPL with GPRs still pushed — CS is at [rsp+128]
        // (15 pushes = 120 bytes; CS is the 2nd slot of the CPU frame).
        "mov    rdx, [rsp + 128]",
        "and    rdx, 3",
        "cmp    rdx, 0",
        "je     1f",                    // kernel mode (RPL=0)

        // User mode — context-switch point, same as the timer ISR.
        "mov    rdi, rsp",              // frame = ISR frame (15 GPRs + CPU frame)
        "call   save_timer_context",   // rax = current proc
        "add    rsp, 160",             // discard 15 GPRs + 40-byte CPU frame
        "test   rax, rax",
        "jz     2f",                    // no current proc: halt
        "mov    r15, rax",             // r15 = current (callee-saved)
        "call   pick_proc_raw",        // rax = next runnable or null
        "test   rax, rax",
        "cmovz  rax, r15",             // rax = next if runnable, else current
        "mov    r12, rax",             // r12 = effective next (callee-saved)
        // Deliver any staged message to the picked process before switching
        // (mirrors the RISC-V/AArch64 timer callbacks). Without this a
        // picked process resumes with the message stuck in p_delivermsg
        // until its next syscall return.
        "cmp    rax, r15",
        "je     4f",                   // switching to the same process: skip
        "mov    rdi, rax",
        "call   isr_deliver_msg",
        "4:",
        "mov    rdi, r12",
        "call   set_cpulocal_proc_asm",
        "mov    rdi, rax",
        "call   restore",              // never returns
        "2:",
        "cli",
        "hlt",
        "jmp    2b",

        // Kernel mode: restore the 15 GPRs, clear IF in the saved RFLAGS,
        // and ret without clobbering any GPR (same rationale as the timer
        // ISR: QEMU TCG same-ring frames are 40 bytes, and the return is
        // built on the stack so rcx/r11 survive for the interrupted kernel
        // code).
        "1:",
        // Kernel-mode return: drop the recursion this ISR took.
        "call   {bkl_exit}",
        "pop    r15",
        "pop    r14",
        "pop    r13",
        "pop    r12",
        "pop    r11",
        "pop    r10",
        "pop    r9",
        "pop    r8",
        "pop    rdi",
        "pop    rsi",
        "pop    rbp",
        "pop    rbx",
        "pop    rdx",
        "pop    rcx",
        "pop    rax",
        "and    qword ptr [rsp + 16], 0xfffffffffffffdff",
        "push   qword ptr [rsp + 16]",
        "popfq",
        "mov    rsp, [rsp + 24]",
        "push   qword ptr [rsp - 40]",
        "ret",

        handler = sym SERIAL_ISR_HANDLER,
        bkl_enter = sym crate::hal::bkl_enter,
        bkl_exit = sym crate::hal::bkl_exit,
    )
}

/// Configure COM1 for interrupt-driven receive.
/// Sets IER bit 0 (received data available interrupt) and enables
/// the modem control register's OUT2 bit (needed for interrupt delivery
/// on some hardware).
///
/// # Safety
///
/// Must be called in ring 0 after `init_serial()` has configured the
/// port for 115200 8N1.
pub unsafe fn enable_com1_interrupts() {
    use crate::asm;
    const COM1: u16 = 0x3F8;
    unsafe {
        // Enable receiver interrupt: set IER bit 0.
        let ier = asm::inb(COM1 + 1);
        asm::outb(COM1 + 1, ier | 0x01);
        // Ensure OUT2 is set in MCR (required for interrupt delivery).
        let mcr = asm::inb(COM1 + 4);
        asm::outb(COM1 + 4, mcr | 0x08);
    }
}

/// Unmask IRQ 4 (COM1) at the PIC master.
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn unmask_serial_irq() {
    use crate::asm;
    unsafe {
        let mask = asm::inb(crate::interrupt::PIC_MASTER_DATA);
        asm::outb(crate::interrupt::PIC_MASTER_DATA, mask & !0x10);
    }
}

// PS/2 keyboard (IRQ 1) interrupt handler

/// Function pointer type for the keyboard interrupt handler.
pub type KbdIsrFn = unsafe extern "C" fn();

struct KbdIsrCell(UnsafeCell<Option<KbdIsrFn>>);
unsafe impl Sync for KbdIsrCell {}
impl KbdIsrCell {
    const fn new(val: Option<KbdIsrFn>) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut Option<KbdIsrFn> {
        self.0.get()
    }
}

/// Registered keyboard ISR handler. Called by the assembly trampoline.
#[used]
static KBD_ISR_HANDLER: KbdIsrCell = KbdIsrCell::new(None);

/// Register the function to call on each PS/2 keyboard interrupt.
///
/// # Safety
///
/// Must be called before unmasking IRQ 1.
pub unsafe fn set_kbd_isr_handler(handler: KbdIsrFn) {
    unsafe {
        core::ptr::write(KBD_ISR_HANDLER.get(), Some(handler));
    }
}

/// Assembly entry point for the PS/2 keyboard interrupt (IRQ 1 → vector
/// 0x21). Same shape as [`serial_isr_entry`]: calls the registered
/// `KBD_ISR_HANDLER`, sends EOI to the master PIC, and splits on the
/// interrupted mode (kernel: restore + ret; user: context switch).
///
/// # Safety
///
/// Must be installed in the IDT at vector 0x21 with DPL 0.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
pub unsafe extern "C" fn kbd_isr_entry() {
    core::arch::naked_asm!(
        // Conditional swapgs: an interrupt taken from user mode still has the
        // user GS base, so swap to the kernel GS before any handler reads
        // per-CPU state; an interrupt taken in kernel mode already has it and
        // must not swap. This is the pair for the user-mode resume through
        // `restore`, which swaps back to the user GS on the way to iretq. The
        // kernel-mode return below does not swap.
        "test   qword ptr [rsp + 8], 3",
        "jz     5f",
        "swapgs",
        "5:",
        "push rax",
        "push rcx",
        "push rdx",
        "push rbx",
        "push rbp",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",

        // Take the BKL for the handler. Interrupts are off on entry; the
        // user-mode path reaches `restore`, which releases the whole depth.
        "call   {bkl_enter}",

        // Call the registered C handler.
        "lea    rax, [rip + {handler}]",
        "mov    rax, [rax]",
        "test   rax, rax",
        "jz     3f",
        "call   rax",
        "3:",

        // Send EOI to master PIC (IRQ 0-7).
        "mov    al, 0x20",
        "out    0x20, al",

        // Check CS.RPL with GPRs still pushed — CS is at [rsp+128]
        // (15 pushes = 120 bytes; CS is the 2nd slot of the CPU frame).
        "mov    rdx, [rsp + 128]",
        "and    rdx, 3",
        "cmp    rdx, 0",
        "je     1f",                    // kernel mode (RPL=0)

        // User mode — context-switch point, same as the serial ISR.
        "mov    rdi, rsp",              // frame = ISR frame (15 GPRs + CPU frame)
        "call   save_timer_context",   // rax = current proc
        "add    rsp, 160",             // discard 15 GPRs + 40-byte CPU frame
        "test   rax, rax",
        "jz     2f",                    // no current proc: halt
        "mov    r15, rax",             // r15 = current (callee-saved)
        "call   pick_proc_raw",        // rax = next runnable or null
        "test   rax, rax",
        "cmovz  rax, r15",             // rax = next if runnable, else current
        "mov    r12, rax",             // r12 = effective next (callee-saved)
        "cmp    rax, r15",
        "je     4f",                   // switching to the same process: skip
        "mov    rdi, rax",
        "call   isr_deliver_msg",
        "4:",
        "mov    rdi, r12",
        "call   set_cpulocal_proc_asm",
        "mov    rdi, rax",
        "call   restore",              // never returns
        "2:",
        "cli",
        "hlt",
        "jmp    2b",

        "1:",
        // Kernel-mode return: drop the recursion this ISR took.
        "call   {bkl_exit}",
        "pop    r15",
        "pop    r14",
        "pop    r13",
        "pop    r12",
        "pop    r11",
        "pop    r10",
        "pop    r9",
        "pop    r8",
        "pop    rdi",
        "pop    rsi",
        "pop    rbp",
        "pop    rbx",
        "pop    rdx",
        "pop    rcx",
        "pop    rax",
        "and    qword ptr [rsp + 16], 0xfffffffffffffdff",
        "push   qword ptr [rsp + 16]",
        "popfq",
        "mov    rsp, [rsp + 24]",
        "push   qword ptr [rsp - 40]",
        "ret",

        handler = sym KBD_ISR_HANDLER,
        bkl_enter = sym crate::hal::bkl_enter,
        bkl_exit = sym crate::hal::bkl_exit,
    )
}

/// Unmask IRQ 1 (PS/2 keyboard) at the PIC master.
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn unmask_kbd_irq() {
    use crate::asm;
    unsafe {
        let mask = asm::inb(crate::interrupt::PIC_MASTER_DATA);
        asm::outb(crate::interrupt::PIC_MASTER_DATA, mask & !0x02);
    }
}

// PS/2 mouse (IRQ 12) interrupt handler

/// Function pointer type for the mouse interrupt handler.
pub type MouseIsrFn = unsafe extern "C" fn();

struct MouseIsrCell(UnsafeCell<Option<MouseIsrFn>>);
unsafe impl Sync for MouseIsrCell {}
impl MouseIsrCell {
    const fn new(val: Option<MouseIsrFn>) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut Option<MouseIsrFn> {
        self.0.get()
    }
}

/// Registered mouse ISR handler. Called by the assembly trampoline.
#[used]
static MOUSE_ISR_HANDLER: MouseIsrCell = MouseIsrCell::new(None);

/// Register the function to call on each PS/2 mouse interrupt.
///
/// # Safety
///
/// Must be called before unmasking IRQ 12.
pub unsafe fn set_mouse_isr_handler(handler: MouseIsrFn) {
    unsafe {
        core::ptr::write(MOUSE_ISR_HANDLER.get(), Some(handler));
    }
}

/// Assembly entry point for the PS/2 mouse interrupt (IRQ 12 → vector
/// 0x2C). Same shape as [`kbd_isr_entry`] — calls the registered
/// `MOUSE_ISR_HANDLER`, sends EOI to the slave PIC then the master PIC
/// (IRQ 12 is a slave line; the master needs the cascade EOI too), and
/// splits on the interrupted mode (kernel: restore + ret; user: context
/// switch).
///
/// # Safety
///
/// Must be installed in the IDT at vector 0x2C with DPL 0.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
pub unsafe extern "C" fn mouse_isr_entry() {
    core::arch::naked_asm!(
        // Conditional swapgs: an interrupt taken from user mode still has the
        // user GS base, so swap to the kernel GS before any handler reads
        // per-CPU state; an interrupt taken in kernel mode already has it and
        // must not swap. This is the pair for the user-mode resume through
        // `restore`, which swaps back to the user GS on the way to iretq. The
        // kernel-mode return below does not swap.
        "test   qword ptr [rsp + 8], 3",
        "jz     5f",
        "swapgs",
        "5:",
        "push rax",
        "push rcx",
        "push rdx",
        "push rbx",
        "push rbp",
        "push rsi",
        "push rdi",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",

        // Take the BKL for the handler. Interrupts are off on entry; the
        // user-mode path reaches `restore`, which releases the whole depth.
        "call   {bkl_enter}",

        // Call the registered C handler.
        "lea    rax, [rip + {handler}]",
        "mov    rax, [rax]",
        "test   rax, rax",
        "jz     3f",
        "call   rax",
        "3:",

        // Send EOI to slave PIC (IRQ 8-15) then master (cascade line).
        "mov    al, 0x20",
        "out    0xA0, al",
        "out    0x20, al",

        // Check CS.RPL with GPRs still pushed — CS is at [rsp+128]
        // (15 pushes = 120 bytes; CS is the 2nd slot of the CPU frame).
        "mov    rdx, [rsp + 128]",
        "and    rdx, 3",
        "cmp    rdx, 0",
        "je     1f",                    // kernel mode (RPL=0)

        // User mode — context-switch point, same as the timer ISR.
        "mov    rdi, rsp",              // frame = ISR frame (15 GPRs + CPU frame)
        "call   save_timer_context",   // rax = current proc
        "add    rsp, 160",             // discard 15 GPRs + 40-byte CPU frame
        "test   rax, rax",
        "jz     2f",                    // no current proc: halt
        "mov    r15, rax",             // r15 = current (callee-saved)
        "call   pick_proc_raw",        // rax = next runnable or null
        "test   rax, rax",
        "cmovz  rax, r15",             // rax = next if runnable, else current
        "mov    r12, rax",             // r12 = effective next (callee-saved)
        "cmp    rax, r15",
        "je     4f",                   // switching to the same process: skip
        "mov    rdi, rax",
        "call   isr_deliver_msg",
        "4:",
        "mov    rdi, r12",
        "call   set_cpulocal_proc_asm",
        "mov    rdi, rax",
        "call   restore",              // never returns
        "2:",
        "cli",
        "hlt",
        "jmp    2b",

        "1:",
        // Kernel-mode return: drop the recursion this ISR took.
        "call   {bkl_exit}",
        "pop    r15",
        "pop    r14",
        "pop    r13",
        "pop    r12",
        "pop    r11",
        "pop    r10",
        "pop    r9",
        "pop    r8",
        "pop    rdi",
        "pop    rsi",
        "pop    rbp",
        "pop    rbx",
        "pop    rdx",
        "pop    rcx",
        "pop    rax",
        "and    qword ptr [rsp + 16], 0xfffffffffffffdff",
        "push   qword ptr [rsp + 16]",
        "popfq",
        "mov    rsp, [rsp + 24]",
        "push   qword ptr [rsp - 40]",
        "ret",

        handler = sym MOUSE_ISR_HANDLER,
        bkl_enter = sym crate::hal::bkl_enter,
        bkl_exit = sym crate::hal::bkl_exit,
    )
}

/// Unmask IRQ 12 (the PS/2 mouse, on the slave PIC) at the hardware.
///
/// # Safety
///
/// Must be called in ring 0 after the IDT entry is installed.
pub unsafe fn unmask_mouse_irq() {
    use crate::asm;
    unsafe {
        let mask = asm::inb(crate::interrupt::PIC_SLAVE_DATA);
        asm::outb(crate::interrupt::PIC_SLAVE_DATA, mask & !0x10);
    }
}

/// Mask IRQ 4 (COM1) at the PIC master.
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn mask_serial_irq() {
    use crate::asm;
    unsafe {
        let mask = asm::inb(crate::interrupt::PIC_MASTER_DATA);
        asm::outb(crate::interrupt::PIC_MASTER_DATA, mask | 0x10);
    }
}

/// Unmask IRQ 0 at the PIC master.
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn unmask_timer_irq() {
    use crate::asm;
    unsafe {
        let mask = asm::inb(crate::interrupt::PIC_MASTER_DATA);
        asm::outb(crate::interrupt::PIC_MASTER_DATA, mask & !0x01);
    }
}

/// Mask IRQ 0 at the PIC master.
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn mask_timer_irq() {
    use crate::asm;
    unsafe {
        let mask = asm::inb(crate::interrupt::PIC_MASTER_DATA);
        asm::outb(crate::interrupt::PIC_MASTER_DATA, mask | 0x01);
    }
}

/// QEMU smoke test for PIC remap. Called from kernel-tests (ring 0).
///
/// Performs a standard PIC remap (master IRQ base 0x08, slave base 0x70)
/// and asserts no panic. This requires ring 0 privileges and real PIC
/// hardware (or QEMU's emulated one).
///
/// # Safety
///
/// Must be called from ring 0 with PIC hardware present (or QEMU emulation).
/// Incorrect call context may cause system instability.
pub unsafe fn test_remap_pic_qemu() {
    unsafe {
        remap_pic(0x08, 0x70);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apic_mode_enum_values() {
        assert_eq!(ApicMode::PicOnly as u8, 0u8);
        assert_eq!(ApicMode::XApic as u8, 1u8);
        assert_eq!(ApicMode::X2Apic as u8, 2u8);
    }

    #[test]
    fn test_apic_mode_discriminant() {
        // Verify the enum is repr sensible — compare via pattern matching
        match ApicMode::PicOnly {
            ApicMode::PicOnly => {}
            _ => panic!("unexpected variant"),
        }
        match ApicMode::XApic {
            ApicMode::XApic => {}
            _ => panic!("unexpected variant"),
        }
        match ApicMode::X2Apic {
            ApicMode::X2Apic => {}
            _ => panic!("unexpected variant"),
        }
    }

    #[test]
    fn test_apic_mode_clone_eq() {
        let a = ApicMode::XApic;
        let b = a;
        assert_eq!(a, b);
        assert_ne!(a, ApicMode::PicOnly);
    }

    #[test]
    fn test_lvt_is_nmi_true() {
        // LVT_DELIVERY_NMI = 0x400 → bits 8-10 = 100b = 4
        assert!(lvt_is_nmi(0x400));
    }

    #[test]
    fn test_lvt_is_nmi_false_fixed() {
        // Fixed delivery (0x000)
        assert!(!lvt_is_nmi(0x000));
    }

    #[test]
    fn test_lvt_is_nmi_false_extint() {
        // ExtINT (0x700 → bits 8-10 = 111b = 7)
        assert!(!lvt_is_nmi(0x700));
    }

    #[test]
    fn test_lvt_is_nmi_false_smi() {
        // SMI (0x200 → bits 8-10 = 010b = 2)
        assert!(!lvt_is_nmi(0x200));
    }

    #[test]
    fn test_lvt_is_nmi_false_init() {
        // INIT (0x500 → bits 8-10 = 101b = 5)
        assert!(!lvt_is_nmi(0x500));
    }

    #[test]
    fn test_lvt_is_nmi_masked_still_nmi() {
        // Masked NMI: bit 16 set, delivery mode still NMI
        assert!(lvt_is_nmi(0x10400));
    }

    #[test]
    fn test_lvt_is_nmi_vector_ignored() {
        // NMI with vector bits set — delivery mode determines NMI
        assert!(lvt_is_nmi(0x400 | 0x2F));
    }

    #[test]
    fn test_apic_version_info_construction() {
        let info = ApicVersionInfo {
            version: 0x14,
            max_lvt: 6,
        };
        assert_eq!(info.version, 0x14);
        assert_eq!(info.max_lvt, 6);
    }

    #[test]
    fn test_apic_version_info_fields() {
        let info = ApicVersionInfo {
            version: 0x14,
            max_lvt: 6,
        };
        assert_eq!(info.version, 0x14);
        assert_eq!(info.max_lvt, 6);
    }

    #[test]
    fn test_ia32_apic_base_msr() {
        assert_eq!(IA32_APIC_BASE_MSR, 0x1B);
    }

    #[test]
    fn test_default_apic_bases() {
        assert_eq!(DEFAULT_APIC_BASE, 0xFEE00000);
        assert_eq!(DEFAULT_IOAPIC_BASE, 0xFEC00000);
    }

    #[test]
    fn test_apic_svr_enable_bit() {
        assert_eq!(APIC_SVR_ENABLE, 0x100);
    }

    #[test]
    fn test_apic_spurious_vector() {
        assert_eq!(APIC_SPURIOUS_VECTOR, 0xFF);
    }

    #[test]
    fn test_apic_register_offsets() {
        assert_eq!(APIC_ID_OFF, 0x20);
        assert_eq!(APIC_VERSION_OFF, 0x30);
        assert_eq!(APIC_TASK_PRIORITY_OFF, 0x80);
        assert_eq!(APIC_SPURIOUS_OFF, 0xF0);
        assert_eq!(APIC_EOI_OFF, 0xB0);
        assert_eq!(APIC_LINT0_OFF, 0x350);
        assert_eq!(APIC_LINT1_OFF, 0x360);
        assert_eq!(APIC_ERROR_OFF, 0x370);
        assert_eq!(APIC_TIMER_OFF, 0x320);
        assert_eq!(APIC_TIMER_INITCNT_OFF, 0x380);
        assert_eq!(APIC_TIMER_CURRCNT_OFF, 0x390);
        assert_eq!(APIC_TIMER_DIV_OFF, 0x3E0);
    }

    #[test]
    fn test_ioapic_register_offsets() {
        assert_eq!(IOAPIC_IOREGSEL, 0x00);
        assert_eq!(IOAPIC_IOWIN, 0x10);
        assert_eq!(IOAPIC_ID, 0x00);
        assert_eq!(IOAPIC_VERSION, 0x01);
        assert_eq!(IOAPIC_ARB, 0x02);
        assert_eq!(IOAPIC_REDIR_TBL, 0x10);
    }

    #[test]
    fn test_detect_apic_base_mask() {
        // Verify the mask: bits 12-35 are preserved, rest zeroed.
        // We can't call detect_apic_base() from usermode (rdmsr traps);
        // instead we test that the masking logic matches the spec.
        //
        // The mask 0xFFFFFF000 covers bits 12-39 (7 hex Fs × 4 bits = 28 bits).
        // Bits 0-11 are zeroed (3 trailing hex zeros).
        let test_val: u64 = 0xFFFF_FFFF_FFFF_FFFF;
        let masked = test_val & 0xFFFFFF000;
        // All bits 0-11 must be zero.
        assert_eq!(masked & 0xFFF, 0);
        // Some bits above bit 35 may also be kept (mask extends to bit 39).
        // Verify the mask preserves at minimum bits 12-35.
        let bits_12_35: u64 = 0xFFFFF000;
        assert_eq!(masked & bits_12_35, bits_12_35);
    }

    #[test]
    fn test_apic_is_enabled_mask() {
        // Bit 11 indicates APIC enable.
        let bit11: u64 = 1 << 11;
        assert_eq!(bit11, 0x800);
        assert_eq!(bit11 & bit11, bit11);
    }

    #[test]
    fn test_apic_is_bsp_mask() {
        // Bit 8 indicates BSP.
        assert_eq!(1u64 << 8, 0x100);
    }

    #[test]
    fn test_apic_is_x2apic_mask() {
        // Bit 10 indicates x2APIC enable.
        assert_eq!(1u64 << 10, 0x400);
    }

    #[test]
    fn test_apic_version_info_from_raw() {
        // Simulate raw register: version=0x14, max_lvt=6
        let raw: u32 = 0x14 | (6 << 16);
        let info = ApicVersionInfo {
            version: (raw & 0xFF) as u8,
            max_lvt: ((raw >> 16) & 0xFF) as u8,
        };
        assert_eq!(info.version, 0x14);
        assert_eq!(info.max_lvt, 6);
    }

    #[test]
    fn test_apic_version_info_zero() {
        let raw: u32 = 0;
        let info = ApicVersionInfo {
            version: (raw & 0xFF) as u8,
            max_lvt: ((raw >> 16) & 0xFF) as u8,
        };
        assert_eq!(info.version, 0);
        assert_eq!(info.max_lvt, 0);
    }

    #[test]
    fn test_global_state_defaults() {
        // We can't safely read mutable statics in tests; verify the initial
        // values of the constants instead.
        assert_eq!(DEFAULT_APIC_BASE, 0xFEE00000);
        assert_eq!(DEFAULT_IOAPIC_BASE, 0xFEC00000);
    }

    #[test]
    fn test_current_apic_mode_default() {
        assert_eq!(current_apic_mode(), ApicMode::PicOnly);
    }

    #[test]
    fn test_is_apic_enabled_default() {
        assert!(!is_apic_enabled());
    }

    #[test]
    fn test_local_apic_ipi_mode_rejects_missing_apic() {
        assert_eq!(local_apic_ipi_mode(0, true, false), None);
        assert_eq!(local_apic_ipi_mode(DEFAULT_APIC_BASE, false, false), None);
    }

    #[test]
    fn test_local_apic_ipi_mode_picks_xapic_or_x2apic() {
        assert_eq!(
            local_apic_ipi_mode(DEFAULT_APIC_BASE, true, false),
            Some(ApicMode::XApic)
        );
        assert_eq!(
            local_apic_ipi_mode(DEFAULT_APIC_BASE, true, true),
            Some(ApicMode::X2Apic)
        );
    }

    #[test]
    fn test_pic_imr_port_irq0_is_master() {
        assert_eq!(pic_imr_port(0), crate::interrupt::PIC_MASTER_DATA);
    }

    #[test]
    fn test_pic_imr_port_irq7_is_master() {
        assert_eq!(pic_imr_port(7), crate::interrupt::PIC_MASTER_DATA);
    }

    #[test]
    fn test_pic_imr_port_irq8_is_slave() {
        assert_eq!(pic_imr_port(8), crate::interrupt::PIC_SLAVE_DATA);
    }

    #[test]
    fn test_pic_imr_port_irq15_is_slave() {
        assert_eq!(pic_imr_port(15), crate::interrupt::PIC_SLAVE_DATA);
    }

    #[test]
    fn test_pic_imr_port_boundary() {
        // IRQ 7 → master, IRQ 8 → slave (boundary at 8)
        assert_eq!(pic_imr_port(7), 0x21);
        assert_eq!(pic_imr_port(8), 0xA1);
        assert_ne!(pic_imr_port(7), pic_imr_port(8));
    }

    #[test]
    fn test_pic_imr_bit_irq0() {
        assert_eq!(pic_imr_bit(0), 0x01);
    }

    #[test]
    fn test_pic_imr_bit_irq1() {
        assert_eq!(pic_imr_bit(1), 0x02);
    }

    #[test]
    fn test_pic_imr_bit_irq7() {
        assert_eq!(pic_imr_bit(7), 0x80);
    }

    #[test]
    fn test_pic_imr_bit_irq8_maps_to_bit0() {
        // IRQ 8 is bit 0 on the slave PIC (8 % 8 == 0)
        assert_eq!(pic_imr_bit(8), 0x01);
    }

    #[test]
    fn test_pic_imr_bit_irq15_maps_to_bit7() {
        // IRQ 15 is bit 7 on the slave PIC (15 % 8 == 7)
        assert_eq!(pic_imr_bit(15), 0x80);
    }

    #[test]
    fn test_pic_imr_bit_all_unique_master() {
        let mut seen = 0u8;
        for irq in 0..8 {
            let bit = pic_imr_bit(irq);
            assert!(bit & seen == 0, "bit {} already used", irq);
            seen |= bit;
        }
        assert_eq!(seen, 0xFF); // all 8 bits set
    }

    #[test]
    fn test_ioapic_rte_index_irq0() {
        assert_eq!(ioapic_rte_index(0), IOAPIC_REDIR_TBL);
    }

    #[test]
    fn test_ioapic_rte_index_irq1() {
        assert_eq!(ioapic_rte_index(1), IOAPIC_REDIR_TBL + 2);
    }

    #[test]
    fn test_ioapic_rte_index_irq15() {
        assert_eq!(ioapic_rte_index(15), IOAPIC_REDIR_TBL + 30);
    }

    #[test]
    fn test_ioapic_rte_index_even_is_low() {
        for irq in 0..16u32 {
            assert_eq!(ioapic_rte_index(irq) % 2, 0);
        }
    }

    #[test]
    fn test_set_irq_vector_noop_when_apic_disabled() {
        // APIC is disabled by default in tests.
        // set_irq_vector should return immediately without touching hardware.
        unsafe {
            set_irq_vector(0, 0x20);
            set_irq_vector(4, 0x24);
            set_irq_vector(15, 0x2F);
        }
        // No assertion needed — if we reach here, the no-op path works.
    }

    #[test]
    fn test_apic_mode_debug() {
        fn assert_debug<T: core::fmt::Debug>(_: &T) {}
        assert_debug(&ApicMode::PicOnly);
        assert_debug(&ApicMode::XApic);
        assert_debug(&ApicMode::X2Apic);
    }

    #[test]
    fn test_apic_mode_copy() {
        let a = ApicMode::XApic;
        let _b = a;
        let _c = a;
    }

    #[test]
    fn test_icr_low_fixed_fields() {
        let low = icr_low(0, IPI_VECTOR_SCHED);
        assert_eq!(low & 0xFF, IPI_VECTOR_SCHED as u32);
        assert_eq!((low >> 8) & 0x7, 0, "delivery mode is Fixed");
        assert_eq!((low >> 11) & 0x1, 0, "physical destination");
        assert_eq!((low >> 14) & 0x1, 1, "level asserted");
        assert_eq!((low >> 15) & 0x1, 0, "edge triggered");
        assert_eq!((low >> 18) & 0x3, 0, "no shorthand");
        assert_eq!(low, 0x4000 | IPI_VECTOR_SCHED as u32);
    }

    #[test]
    fn test_icr_low_shorthand() {
        let low = icr_low(3, IPI_VECTOR_TLB);
        assert_eq!((low >> 18) & 0x3, 3);
        assert_eq!(low & 0xFF, IPI_VECTOR_TLB as u32);
        assert_eq!((low >> 14) & 0x1, 1);
        assert_eq!((low >> 15) & 0x1, 0);
    }

    #[test]
    fn test_icr_high_destination() {
        assert_eq!(icr_high(0x0A), 0x0A00_0000);
        assert_eq!(icr_high(0xFF), 0xFF00_0000);
        // Only bits 24-31 are used; a wider id is truncated.
        assert_eq!(icr_high(0x1_23), 0x2300_0000);
    }

    #[test]
    fn test_x2apic_icr_fields() {
        let low = x2apic_icr_low(IPI_VECTOR_HALT);
        assert_eq!(low & 0xFF, IPI_VECTOR_HALT as u32);
        assert_eq!((low >> 8) & 0x7, 0);
        assert_eq!((low >> 11) & 0x1, 0);
        assert_eq!((low >> 14) & 0x1, 1);
        assert_eq!((low >> 15) & 0x1, 0);
        assert_eq!((low >> 18) & 0x3, 0);
        assert_eq!(x2apic_icr_high(0xDEAD_BEEF), 0xDEAD_BEEF);
    }

    #[test]
    fn test_lvt_timer_value() {
        assert_eq!(lvt_timer_value(0x40, false, false), 0x40);
        assert_eq!(lvt_timer_value(0x40, true, false), 0x40 | (1 << 17));
        assert_eq!(lvt_timer_value(0x40, false, true), 0x40 | (1 << 16));
        assert_eq!(
            lvt_timer_value(0x40, true, true),
            0x40 | (1 << 16) | (1 << 17)
        );
        // Delivery mode stays Fixed.
        assert_eq!((lvt_timer_value(0x40, true, true) >> 8) & 0x7, 0);
        // The vector is truncated to its low byte.
        assert_eq!(lvt_timer_value(0xFF, false, false), 0xFF);
    }

    #[test]
    fn test_apic_id_from_reg_xapic() {
        assert_eq!(apic_id_from_reg(ApicMode::XApic, 0x0A00_0000), 0x0A);
        assert_eq!(apic_id_from_reg(ApicMode::XApic, 0xFF00_0000), 0xFF);
        // Bits below 24 are ignored in xAPIC mode.
        assert_eq!(apic_id_from_reg(ApicMode::XApic, 0x0000_00FF), 0);
    }

    #[test]
    fn test_apic_id_from_reg_x2apic() {
        assert_eq!(apic_id_from_reg(ApicMode::X2Apic, 0x1234_5678), 0x1234_5678);
        assert_eq!(apic_id_from_reg(ApicMode::X2Apic, 0x0000_000A), 0x0A);
    }

    #[test]
    fn test_apic_id_from_reg_pic_only() {
        assert_eq!(apic_id_from_reg(ApicMode::PicOnly, 0xFFFF_FFFF), 0);
    }

    #[test]
    fn test_x2apic_msr_offsets() {
        assert_eq!(x2apic_msr(APIC_ID_OFF), 0x802);
        assert_eq!(x2apic_msr(APIC_EOI_OFF), 0x80B);
        assert_eq!(x2apic_msr(APIC_SPURIOUS_OFF), 0x80F);
        assert_eq!(x2apic_msr(APIC_ICR_LOW_OFF), 0x830);
        assert_eq!(x2apic_msr(APIC_TIMER_OFF), 0x832);
        assert_eq!(x2apic_msr(APIC_TIMER_INITCNT_OFF), 0x838);
        assert_eq!(x2apic_msr(APIC_TIMER_CURRCNT_OFF), 0x839);
        assert_eq!(x2apic_msr(APIC_TIMER_DIV_OFF), 0x83E);
    }

    #[test]
    fn test_calibrate_from_elapsed_scale() {
        // 100_000 ticks in 10_000 us is 10 ticks per us. A 100 Hz target is
        // one period per 10_000 us, so the initial count is 100_000.
        assert_eq!(
            calibrate_lapic_timer_from_elapsed(100_000, 10_000, 100),
            100_000
        );
        // A 1 kHz target is a tenth of that interval.
        assert_eq!(
            calibrate_lapic_timer_from_elapsed(100_000, 10_000, 1_000),
            10_000
        );
    }

    #[test]
    fn test_calibrate_from_elapsed_zero_guard() {
        assert_eq!(calibrate_lapic_timer_from_elapsed(100_000, 0, 100), 0);
        assert_eq!(calibrate_lapic_timer_from_elapsed(100_000, 10_000, 0), 0);
    }

    #[test]
    fn test_icr_init_low_fields() {
        let low = icr_init_low();
        assert_eq!((low >> 8) & 0x7, ICR_DELIVERY_INIT, "INIT delivery mode");
        assert_eq!((low >> 15) & 0x1, 1, "level triggered");
        assert_eq!((low >> 14) & 0x1, 1, "level asserted");
        assert_eq!((low >> 11) & 0x1, 0, "physical destination");
        assert_eq!((low >> 18) & 0x3, 0, "no shorthand");
        assert_eq!(low & 0xFF, 0, "vector is ignored for INIT");
    }

    #[test]
    fn test_icr_startup_low_fields() {
        let low = icr_startup_low(0x08);
        assert_eq!(
            (low >> 8) & 0x7,
            ICR_DELIVERY_STARTUP,
            "STARTUP delivery mode"
        );
        assert_eq!((low >> 15) & 0x1, 0, "edge triggered");
        assert_eq!((low >> 14) & 0x1, 0, "level not asserted");
        assert_eq!((low >> 11) & 0x1, 0, "physical destination");
        assert_eq!((low >> 18) & 0x3, 0, "no shorthand");
        assert_eq!(low & 0xFF, 0x08, "vector is the page number");
    }

    #[test]
    fn test_icr_startup_low_max_page() {
        // The vector byte holds the page number unchanged and does not spill
        // into the delivery-mode field.
        assert_eq!(icr_startup_low(0xFF) & 0xFF, 0xFF);
        assert_eq!((icr_startup_low(0xFF) >> 8) & 0x7, ICR_DELIVERY_STARTUP);
    }

    #[test]
    fn test_x2apic_icr64_packing() {
        let low = icr_startup_low(0x08);
        let icr = x2apic_icr64(0x1_2A, low);
        assert_eq!((icr >> 32) as u32, 0x1_2A, "destination in the high half");
        assert_eq!(icr as u32, low, "delivery word in the low half");

        let init = x2apic_icr64(0xFFFF_FFFF, icr_init_low());
        assert_eq!((init >> 32) as u32, 0xFFFF_FFFF);
        assert_eq!(init as u32, icr_init_low());
    }
}
