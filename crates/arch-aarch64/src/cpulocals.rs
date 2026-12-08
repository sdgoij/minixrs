//! Per-CPU local storage for AArch64.
//!
//! The storage is an array indexed by logical CPU id. Milestone M0 keeps every
//! access on logical CPU 0, the boot CPU; the TPIDR_EL1 lookup and the AP
//! bring-up that gives each core its own entry arrive in milestone M4.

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
    })
}; MAX_CPUS];

/// Logical index of the calling CPU.
///
/// Milestone M4 replaces this constant with the TPIDR_EL1 to logical id
/// mapping.
pub fn current_cpu_index() -> usize {
    0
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

/// Initialize per-CPU storage (no-op on uniprocessor).
pub unsafe fn init_cpulocals() {}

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
