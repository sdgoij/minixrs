//! GICv2 distributor and CPU-interface access for AArch64.
//!
//! Only the registers this port needs: the software-generated interrupt (SGI)
//! used for cross-CPU wakeups, and the acknowledge/end pair the IRQ handler
//! drives. The distributor is shared by every PE and enabled once by the BSP;
//! the CPU interface is banked per PE, so each CPU enables its own.
//!
//! The base addresses are QEMU `virt`'s, and the registers are reached through
//! the physmap. The low 1 GiB is the user window, so a raw physical address is
//! not a kernel pointer (`.notes/physmap.md`).

#![cfg(target_arch = "aarch64")]

use crate::hal::phys_to_virt;

/// Distributor physical base (QEMU `virt`).
const GICD_BASE: u64 = 0x0800_0000;
/// CPU-interface physical base (QEMU `virt`).
const GICC_BASE: u64 = 0x0801_0000;

/// `GICD_ISENABLER0`: set-enable bits for interrupt lines 0..31.
const GICD_ISENABLER0: u64 = 0x100;
/// `GICD_SGIR`: software-generated interrupt control.
const GICD_SGIR: u64 = 0xF00;

/// `GICC_CTLR`: CPU-interface control.
const GICC_CTLR: u64 = 0x000;
/// `GICC_PMR`: priority mask.
const GICC_PMR: u64 = 0x004;
/// `GICC_IAR`: interrupt acknowledge.
const GICC_IAR: u64 = 0x00C;
/// `GICC_EOIR`: end of interrupt.
///
/// GICv2 places it at 0x10. The 0x18 slot is `GICC_HPPIR` (read-only), so a
/// write there would leave the interrupt active and silence its line after the
/// first delivery.
const GICC_EOIR: u64 = 0x010;

/// Address of a distributor register through the physmap.
fn gicd(offset: u64) -> *mut u32 {
    phys_to_virt(GICD_BASE + offset) as *mut u32
}

/// Address of a CPU-interface register through the physmap.
fn gicc(offset: u64) -> *mut u32 {
    phys_to_virt(GICC_BASE + offset) as *mut u32
}

/// Enable software interrupt `intid` (0..15) in the distributor.
///
/// `GICD_ISENABLER0` is banked per PE, so the BSP's write covers only the BSP;
/// an AP sets the bit again for itself. Writing a bit a PE already has set is a
/// no-op.
///
/// # Safety
///
/// The MMU must be on and the physmap must map the distributor, which holds for
/// every CPU that has finished its per-CPU bring-up.
pub unsafe fn enable_sgi(intid: u32) {
    // SAFETY: `intid` is an SGI in the 0..15 bank, and GICD_ISENABLER0 covers
    // exactly those lines; the physmap maps the distributor.
    unsafe {
        core::ptr::write_volatile(gicd(GICD_ISENABLER0), 1 << intid);
    }
}

/// Enable PPI `intid` (16..31) in the distributor.
///
/// PPIs share `GICD_ISENABLER0` with the SGIs, and that register is banked per
/// PE: the BSP's write in `enable_gic` enables the timer PPI (30) for the BSP
/// only, so each AP must set the bit for its own bank or the tick is never
/// delivered to it. Writing a bit a PE already has set is a no-op.
///
/// # Safety
///
/// The MMU must be on and the physmap must map the distributor, which holds for
/// every CPU that has finished its per-CPU bring-up.
pub unsafe fn enable_ppi(intid: u32) {
    // SAFETY: `intid` is a PPI in the 16..31 range that GICD_ISENABLER0 covers;
    // the physmap maps the distributor.
    unsafe {
        core::ptr::write_volatile(gicd(GICD_ISENABLER0), 1 << intid);
    }
}

/// Enable this CPU's interface and unmask every priority.
///
/// `GICC_CTLR` and `GICC_PMR` are banked per PE, so each CPU calls this for
/// itself.
///
/// # Safety
///
/// The MMU must be on and the physmap must map the CPU interface.
pub unsafe fn enable_cpu_interface() {
    // SAFETY: the physmap maps the banked CPU-interface registers of the
    // calling PE; writing Enable and the lowest priority mask is its init.
    unsafe {
        core::ptr::write_volatile(gicc(GICC_CTLR), 1);
        core::ptr::write_volatile(gicc(GICC_PMR), 0xFF);
    }
}

/// Send software interrupt `intid` to `target_cpu`'s CPU interface.
///
/// Uses the one-CPU target list (bits [25:24] = 0), mapping logical CPU `cpu`
/// to target-list bit `cpu`. On QEMU `virt` with `-smp N` each PE takes the bit
/// matching its MPIDR affinity, which is the logical id the BSP assigned it.
///
/// # Safety
///
/// `target_cpu` must be below [`crate::cpulocals::MAX_CPUS`] and name a PE the
/// GIC actually routes the target-list bit to.
pub unsafe fn send_sgi(intid: u32, target_cpu: u32) {
    let target_list = 1u32 << target_cpu;
    // Bits [3:0] intid, [23:16] target list, [25:24] = 0 (use the list).
    let value = (intid & 0xF) | (target_list << 16);
    // SAFETY: the physmap maps GICD_SGIR; `dsb ish` completes the write before
    // the target PE can observe the interrupt.
    unsafe {
        core::ptr::write_volatile(gicd(GICD_SGIR), value);
        core::arch::asm!("dsb ish", options(nostack));
    }
}

/// Read `GICC_IAR`, acknowledging the highest-priority pending interrupt.
///
/// The low 10 bits are the INTID; 1023 is the spurious marker, which has no
/// active interrupt to end.
pub fn iar() -> u32 {
    // SAFETY: the physmap maps GICC_IAR. Reading it acknowledges the interrupt
    // this CPU is about to handle, so it is safe only from the IRQ handler.
    unsafe { core::ptr::read_volatile(gicc(GICC_IAR)) }
}

/// Write `GICC_EOIR` to retire `intid`.
///
/// # Safety
///
/// `intid` must be one this CPU acknowledged with [`iar`] and has not already
/// retired; 1023 must not be passed.
pub unsafe fn eoir(intid: u32) {
    // SAFETY: the physmap maps GICC_EOIR; the caller guarantees `intid` is the
    // active interrupt read from the IAR.
    unsafe {
        core::ptr::write_volatile(gicc(GICC_EOIR), intid);
    }
}
