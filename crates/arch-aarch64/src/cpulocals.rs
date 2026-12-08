//! Per-CPU local storage for AArch64.
//!
//! The storage is an array indexed by logical CPU id. Each CPU points TPIDR_EL1
//! at its own entry, and [`current_cpu_index`] reads the logical id back from
//! that entry, so every accessor here resolves to the calling CPU's block.

#![cfg(target_arch = "aarch64")]

use core::cell::UnsafeCell;
use core::sync::atomic::AtomicU32;

pub const NR_SCHED_QUEUES: usize = 16;

/// Maximum number of CPUs with per-CPU storage.
pub const MAX_CPUS: usize = 8;

/// Per-CPU storage structure.
#[repr(C)]
pub struct PerCpuStorage {
    /// Current process pointer.
    pub current_proc: u64,
    /// Kernel stack top.
    pub kernel_stack_top: u64,
    /// CPU ID.
    ///
    /// The array repeat gives every element the same initial zero; per-CPU init
    /// stamps the logical id once AP bring-up exists (M4).
    pub cpu_id: u32,
    _pad: u32,
    /// TSC/cycle counter at context switch.
    pub tsc_ctr_switch: u64,
    /// Billable process pointer.
    pub bill_proc: u64,
    /// Ready list head pointers.
    pub run_q_head: [*mut core::ffi::c_void; NR_SCHED_QUEUES],
    /// Ready list tail pointers.
    pub run_q_tail: [*mut core::ffi::c_void; NR_SCHED_QUEUES],
    /// Non-zero while this CPU runs its idle loop (atomic: read across CPUs).
    pub cpu_is_idle: AtomicU32,
    /// Big kernel lock recursion depth on this CPU.
    ///
    /// Zero means the lock is not held; a nested kernel entry (an IRQ taken
    /// while this CPU already holds the BKL) increments it instead of relocking,
    /// so a same-CPU interrupt cannot deadlock against the lock it interrupted.
    /// Only this CPU reads or writes it, with interrupts off, so a relaxed
    /// atomic is enough.
    pub bkl_depth: AtomicU32,
}

pub struct BootCpuStorageCell(UnsafeCell<PerCpuStorage>);
unsafe impl Sync for BootCpuStorageCell {}
impl BootCpuStorageCell {
    const fn new(val: PerCpuStorage) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut PerCpuStorage {
        self.0.get()
    }
}

/// One storage block per CPU; index 0 belongs to the boot CPU.
pub static PERCPU: [BootCpuStorageCell; MAX_CPUS] = [const {
    BootCpuStorageCell::new(PerCpuStorage {
        current_proc: 0,
        kernel_stack_top: 0,
        cpu_id: 0,
        _pad: 0,
        tsc_ctr_switch: 0,
        bill_proc: 0,
        run_q_head: [core::ptr::null_mut(); NR_SCHED_QUEUES],
        run_q_tail: [core::ptr::null_mut(); NR_SCHED_QUEUES],
        cpu_is_idle: AtomicU32::new(0),
        bkl_depth: AtomicU32::new(0),
    })
}; MAX_CPUS];

/// Read the per-CPU storage pointer from TPIDR_EL1.
///
/// The register is 0 before [`init_cpulocals`] runs on the boot CPU, so the
/// caller must treat 0 as "not yet stamped".
fn tpidr_el1() -> u64 {
    let value: u64;
    // SAFETY: TPIDR_EL1 is readable at EL1 and holds either 0 or a pointer this
    // crate installed into `PERCPU`.
    unsafe {
        core::arch::asm!("mrs {v}, tpidr_el1", v = out(reg) value, options(nomem, nostack));
    }
    value
}

/// Logical index of the calling CPU.
///
/// Reads TPIDR_EL1, which points at this CPU's [`PerCpuStorage`], and returns
/// the `cpu_id` stamped there. Before the boot CPU runs [`init_cpulocals`] the
/// register is 0, so this returns 0 (the boot CPU).
pub fn current_cpu_index() -> usize {
    let storage = tpidr_el1();
    if storage == 0 {
        return 0;
    }
    // SAFETY: TPIDR_EL1 was set to a `PERCPU` entry by `init_cpulocals` on the
    // BSP or by `ap_main` on an AP, so it is a valid `PerCpuStorage`. Volatile
    // because the owning CPU may stamp `cpu_id` concurrently.
    let cpu_id = unsafe {
        core::ptr::read_volatile(core::ptr::addr_of!((*(storage as *const PerCpuStorage)).cpu_id))
    };
    cpu_id as usize
}

/// Stamp logical CPU `cpu`'s id into its [`PerCpuStorage`].
///
/// Called once per CPU during init, after TPIDR_EL1 points at that entry, so
/// [`current_cpu_index`] returns the right id from then on.
///
/// # Safety
///
/// Must be called on the CPU that owns `cpu`'s storage, with `cpu` below
/// [`MAX_CPUS`]; an out-of-range id is ignored.
pub unsafe fn set_cpu_id(cpu: usize) {
    // SAFETY: `percpu` is the same block TPIDR_EL1 addresses; a null result
    // means `cpu` is out of range and is ignored rather than dereferenced.
    let storage = unsafe { percpu(cpu) };
    if storage.is_null() {
        return;
    }
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*storage).cpu_id), cpu as u32);
    }
}

/// Pointer to the storage for `cpu`, or null when `cpu` is out of range.
///
/// # Safety
///
/// The pointer aliases shared storage: no caller may hold a reference to it
/// while another CPU may write through the same pointer.
pub unsafe fn percpu(cpu: usize) -> *mut PerCpuStorage {
    match PERCPU.get(cpu) {
        Some(cell) => cell.get(),
        None => core::ptr::null_mut(),
    }
}

/// Storage for the calling CPU.
fn current_storage() -> *mut PerCpuStorage {
    // SAFETY: current_cpu_index() is below MAX_CPUS, so percpu is non-null.
    unsafe { percpu(current_cpu_index()) }
}

pub fn run_q_head_ptr() -> *mut [*mut core::ffi::c_void; NR_SCHED_QUEUES] {
    let storage = current_storage();
    unsafe { core::ptr::addr_of_mut!((*storage).run_q_head) }
}

pub fn run_q_tail_ptr() -> *mut [*mut core::ffi::c_void; NR_SCHED_QUEUES] {
    let storage = current_storage();
    unsafe { core::ptr::addr_of_mut!((*storage).run_q_tail) }
}

/// Initialize per-CPU storage for the boot CPU.
///
/// Points TPIDR_EL1 at CPU 0's entry and stamps its id, so the identity is
/// available before any interrupt or IPC path reads it. At `-smp 1` this is the
/// only CPU that reaches it, and the BSP keeps returning 0.
///
/// # Safety
///
/// Must be called exactly once on the boot CPU, before any accessor that reads
/// the current CPU's identity.
pub unsafe fn init_cpulocals() {
    // SAFETY: CPU 0 is always in range, so `percpu(0)` is non-null.
    let storage = unsafe { percpu(0) };
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*storage).cpu_id), 0);
        core::arch::asm!("msr tpidr_el1, {v}", v = in(reg) storage as u64, options(nomem, nostack));
    }
}

/// Set the current process pointer.
///
/// # Safety
///
/// `proc` must point to a valid Proc or be 0.
pub unsafe fn set_current_proc(proc: u64) {
    unsafe {
        core::ptr::write_volatile(&raw mut (*current_storage()).current_proc, proc);
    }
}

/// Get the current process pointer.
pub fn current_proc() -> u64 {
    unsafe { core::ptr::read_volatile(&raw const (*current_storage()).current_proc) }
}

/// Get the billable process pointer.
pub fn bill_proc() -> u64 {
    unsafe { core::ptr::read_volatile(&raw const (*current_storage()).bill_proc) }
}

/// Set the billable process pointer.
///
/// # Safety
///
/// `proc` must point to a valid Proc or be 0.
pub unsafe fn set_bill_proc(proc: u64) {
    unsafe {
        core::ptr::write_volatile(&raw mut (*current_storage()).bill_proc, proc);
    }
}

/// Get the cycle counter value at the last context switch (quantum
/// accounting timestamp).
pub fn tsc_ctr_switch() -> u64 {
    unsafe { core::ptr::read_volatile(&raw const (*current_storage()).tsc_ctr_switch) }
}

/// Set the cycle counter value at the last context switch.
///
/// # Safety
///
/// Caller must ensure no concurrent access.
pub unsafe fn set_tsc_ctr_switch(val: u64) {
    unsafe {
        core::ptr::write_volatile(&raw mut (*current_storage()).tsc_ctr_switch, val);
    }
}

/// This CPU's big kernel lock recursion depth, zero when the lock is not held.
///
/// Resolved through [`current_cpu_index`], so it reads the calling CPU's own
/// block. Interrupts are off on every path that calls this, so a relaxed load
/// cannot race a write from the same CPU.
pub fn bkl_depth() -> u32 {
    // SAFETY: `current_storage()` is a valid `PERCPU` entry for this CPU.
    unsafe {
        (*current_storage())
            .bkl_depth
            .load(core::sync::atomic::Ordering::Relaxed)
    }
}

/// Store this CPU's big kernel lock recursion depth.
///
/// # Safety
///
/// Must be called on the CPU that owns the storage, with interrupts disabled so
/// a nested entry cannot change the depth underneath the write.
pub unsafe fn set_bkl_depth(depth: u32) {
    // SAFETY: `current_storage()` is a valid `PERCPU` entry for this CPU.
    unsafe {
        (*current_storage())
            .bkl_depth
            .store(depth, core::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::Ordering;

    #[test]
    fn test_max_cpus() {
        // Compile-time check: the array must hold at least the boot CPU.
        const { assert!(MAX_CPUS >= 1) };
    }

    #[test]
    fn test_storage_initialized() {
        unsafe {
            assert_eq!((*percpu(0)).current_proc, 0);
            assert_eq!((*percpu(0)).cpu_id, 0);
            assert_eq!((*percpu(0)).cpu_is_idle.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn test_percpu_blocks_are_non_null_and_distinct() {
        let cpu0 = unsafe { percpu(0) };
        let cpu1 = unsafe { percpu(1) };
        assert!(!cpu0.is_null());
        assert!(!cpu1.is_null());
        assert_ne!(cpu0 as usize, cpu1 as usize);
    }

    #[test]
    fn test_percpu_out_of_range_is_null() {
        assert!(unsafe { percpu(MAX_CPUS) }.is_null());
    }

    #[test]
    fn test_bkl_depth_roundtrip() {
        unsafe {
            let before = bkl_depth();
            set_bkl_depth(before + 1);
            assert_eq!(bkl_depth(), before + 1);
            set_bkl_depth(before);
        }
    }

    #[test]
    fn test_cpu1_write_leaves_cpu0_untouched() {
        const MARKER: u64 = 0xDEAD_BEEF;
        unsafe {
            let cpu0 = percpu(0);
            let cpu1 = percpu(1);
            let saved = (*cpu0).tsc_ctr_switch;
            (*cpu1).tsc_ctr_switch = MARKER;
            assert_eq!((*cpu0).tsc_ctr_switch, saved);
            assert_eq!((*cpu1).tsc_ctr_switch, MARKER);
            (*cpu1).tsc_ctr_switch = 0;
        }
    }
}
