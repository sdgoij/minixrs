//! RISC-V64 per-CPU data.
//!
//! On RISC-V, `tp` (x4 / thread pointer) is the *user* thread pointer: the trap
//! frame saves and restores it, so kernel code cannot read it to find the
//! current CPU. Per-CPU storage is therefore an array indexed by logical CPU id,
//! and the current CPU comes from [`current_cpu_index`].
//!
//! Milestone M0 keeps every access on logical CPU 0, the boot CPU; the
//! `mhartid` to logical-id mapping and the AP bring-up that fills the other
//! entries arrive in milestone M3.

#![cfg(target_arch = "riscv64")]

use core::cell::UnsafeCell;
use core::sync::atomic::AtomicU32;

/// Maximum number of CPUs with per-CPU storage.
pub const MAX_CPUS: usize = 8;

/// Per-CPU storage structure.
///
/// One instance per CPU. `tp` is the user thread pointer and points here only
/// as a boot-time value; lookups go through [`percpu`], never through `tp`.
#[repr(C)]
pub struct PerCpuStorage {
    /// Current process pointer (opaque, kernel Proc).
    pub current_proc: u64,
    /// Kernel stack top for this hart.
    pub kernel_stack_top: u64,
    /// Hart ID (0 for BSP, 1+ for APs).
    pub hart_id: u32,
    /// TSC context-switch timestamp (used for quantum accounting).
    pub tsc_ctr_switch: u64,
    /// Billable process pointer (for quantum accounting).
    pub bill_proc: u64,
    /// Ready list head pointers (one per priority queue, up to 16).
    pub run_q_head: [*mut core::ffi::c_void; 16],
    /// Ready list tail pointers (one per priority queue, up to 16).
    pub run_q_tail: [*mut core::ffi::c_void; 16],
    /// Non-zero while this CPU runs its idle loop (atomic: read across CPUs).
    pub cpu_is_idle: AtomicU32,
}

impl PerCpuStorage {
    const fn new_zeroed() -> Self {
        Self {
            current_proc: 0,
            kernel_stack_top: 0,
            hart_id: 0,
            tsc_ctr_switch: 0,
            bill_proc: 0,
            run_q_head: [core::ptr::null_mut(); 16],
            run_q_tail: [core::ptr::null_mut(); 16],
            cpu_is_idle: AtomicU32::new(0),
        }
    }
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
pub static PERCPU: [BootCpuStorageCell; MAX_CPUS] =
    [const { BootCpuStorageCell::new(PerCpuStorage::new_zeroed()) }; MAX_CPUS];

/// Logical index of the calling CPU.
///
/// Milestone M3 replaces this constant with the `mhartid` to logical id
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

pub fn run_q_head_ptr() -> *mut [*mut core::ffi::c_void; 16] {
    let storage = unsafe { percpu(current_cpu_index()) };
    unsafe { core::ptr::addr_of_mut!((*storage).run_q_head) }
}

pub fn run_q_tail_ptr() -> *mut [*mut core::ffi::c_void; 16] {
    let storage = unsafe { percpu(current_cpu_index()) };
    unsafe { core::ptr::addr_of_mut!((*storage).run_q_tail) }
}

/// Set the tp register to point to a PerCpuStorage instance.
fn set_tp_pointer(addr: u64) {
    unsafe {
        core::arch::asm!("mv tp, {addr}", addr = in(reg) addr, options(nomem, nostack));
    }
}

/// Initialize per-CPU storage for the boot hart.
///
/// Points `tp` at CPU 0's block. `tp` is the user thread pointer and the trap
/// frame restores it on the way back to user mode, so this value is only the
/// boot-time one; the CPU is found through [`current_cpu_index`], not `tp`.
///
/// # Safety
///
/// Must be called once during early boot on the BSP.
pub unsafe fn init_cpulocals() {
    let ptr = unsafe { percpu(0) } as u64;
    set_tp_pointer(ptr);
}

/// Get the storage for the current CPU.
///
/// WARNING: `tp` may hold a user value (restored from the trap frame), so we
/// CANNOT read it to find the current CPU. It comes from
/// [`current_cpu_index`], which is below `MAX_CPUS`, so the pointer is never
/// null.
fn tp_ptr() -> *mut PerCpuStorage {
    unsafe { percpu(current_cpu_index()) }
}

/// Set the current process pointer for this hart.
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be null.
pub unsafe fn set_current_proc(proc: u64) {
    unsafe {
        // The tp register may hold a user value (restored from the trap frame),
        // so the current CPU comes from current_cpu_index(), never from tp.
        core::ptr::write_volatile(&raw mut (*percpu(current_cpu_index())).current_proc, proc);
    }
}

/// Get the current process pointer for this hart.
pub fn current_proc() -> u64 {
    unsafe {
        // The tp register may hold a user value; do not read it to find the CPU.
        core::ptr::read_volatile(&raw const (*percpu(current_cpu_index())).current_proc)
    }
}

/// Get the billable process pointer for this hart.
pub fn bill_proc() -> u64 {
    unsafe { core::ptr::read_volatile(&raw const (*percpu(current_cpu_index())).bill_proc) }
}

/// Set the billable process pointer for this hart.
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be 0.
pub unsafe fn set_bill_proc(proc: u64) {
    unsafe {
        core::ptr::write_volatile(&raw mut (*percpu(current_cpu_index())).bill_proc, proc);
    }
}

/// Set the kernel stack top for this hart.
///
/// # Safety
///
/// Must be called during stack setup for each hart.
pub unsafe fn set_kernel_stack_top(sp: u64) {
    let storage = tp_ptr();
    unsafe {
        (*storage).kernel_stack_top = sp;
    }
}

/// Get the kernel stack top for this hart.
pub fn kernel_stack_top() -> u64 {
    let storage = tp_ptr();
    unsafe { (*storage).kernel_stack_top }
}

/// Get the hart ID.
pub fn hart_id() -> u32 {
    let storage = tp_ptr();
    unsafe { (*storage).hart_id }
}

/// Set the hart ID.
///
/// # Safety
///
/// Must be called during hart initialization.
pub unsafe fn set_hart_id(id: u32) {
    let storage = tp_ptr();
    unsafe {
        (*storage).hart_id = id;
    }
}

/// Read the TSC context-switch timestamp.
///
/// # Safety
///
/// CPU locals must be initialized.
pub unsafe fn tsc_ctr_switch() -> u64 {
    let storage = tp_ptr();
    unsafe { (*storage).tsc_ctr_switch }
}

/// Write the TSC context-switch timestamp.
///
/// # Safety
///
/// CPU locals must be initialized and no other CPU may access this field.
pub unsafe fn set_tsc_ctr_switch(val: u64) {
    let storage = tp_ptr();
    unsafe {
        (*storage).tsc_ctr_switch = val;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::Ordering;

    #[test]
    fn test_storage_size() {
        // Two 16-pointer run-queue arrays plus the scalar fields put the
        // current layout at 304 bytes; the old 64-byte assertion was stale.
        assert_eq!(core::mem::size_of::<PerCpuStorage>(), 304);
    }

    #[test]
    fn test_max_cpus() {
        const { assert!(MAX_CPUS >= 1) };
    }

    #[test]
    fn test_boot_storage_initialized() {
        unsafe {
            assert_eq!((*percpu(0)).current_proc, 0);
            assert_eq!((*percpu(0)).hart_id, 0);
            assert_eq!((*percpu(0)).tsc_ctr_switch, 0);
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
            let saved = (*cpu0).current_proc;
            (*cpu1).current_proc = MARKER;
            assert_eq!((*cpu0).current_proc, saved);
            assert_eq!((*cpu1).current_proc, MARKER);
            (*cpu1).current_proc = 0;
        }
    }
}
