//! RISC-V64 per-CPU data.
//!
//! On RISC-V, `tp` (x4 / thread pointer) is the *user* thread pointer: the trap
//! frame saves and restores it, so kernel code cannot read it to find the
//! current CPU. Per-CPU storage is therefore an array indexed by logical CPU id,
//! and the current CPU comes from [`current_cpu_index`].
//!
//! The calling CPU is found from the stack pointer: each hart publishes its
//! `kernel_stack_top` at bring-up and [`cpu_for_stack`] maps the running sp
//! back to that slot. `tp` is never read to find the CPU.

#![cfg(target_arch = "riscv64")]

use core::cell::UnsafeCell;
use core::sync::atomic::AtomicU32;

/// Maximum number of CPUs with per-CPU storage.
pub const MAX_CPUS: usize = 8;

/// Size of one hart's kernel stack.
///
/// Matches the linker script's 64 KiB boot stack (`tools/minix-raw-riscv64.ld`
/// reserves `0x10000`) and `start_aps`'s `STACK_PAGES` (16 pages).
pub const STACK_SIZE: u64 = 64 * 1024;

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
    /// Big kernel lock recursion depth for this CPU (0 when the lock is free).
    ///
    /// Only this CPU reads or writes it, with interrupts off, so a relaxed
    /// atomic is enough.
    pub bkl_depth: AtomicU32,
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
            bkl_depth: AtomicU32::new(0),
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

/// Pick the logical CPU that owns `sp`, given each CPU's kernel-stack top.
///
/// A hart's stack is the half-open-below, closed-above range
/// `(top - STACK_SIZE, top]`: the running sp sits strictly above the lower
/// bound, and `top` itself (before any frame is pushed) is included. A zero
/// `top` is an unpublished slot and is skipped. Falls back to CPU 0 when `sp`
/// is in no published range, which is the state during early boot before
/// [`publish_identity`] runs and the safe answer for a stray sp.
///
/// Pure and `#[inline]`: the caller supplies the tops, so the host suite can
/// exercise the range rule without a real stack.
#[inline]
pub fn cpu_for_stack(sp: u64, tops: &[u64]) -> usize {
    for (i, &top) in tops.iter().enumerate() {
        if top != 0 {
            let lower = top.saturating_sub(STACK_SIZE);
            if sp > lower && sp <= top {
                return i;
            }
        }
    }
    0
}

/// Logical index of the calling CPU, derived from the current stack pointer.
///
/// Each hart's `kernel_stack_top` is published by [`publish_identity`] at
/// bring-up, so the running sp falls inside exactly one
/// `(top - STACK_SIZE, top]` range. Before the boot hart publishes its identity
/// every top is 0 and this returns 0, the boot CPU.
#[inline]
pub fn current_cpu_index() -> usize {
    let sp: u64;
    unsafe {
        core::arch::asm!("mv {sp}, sp", sp = out(reg) sp, options(nomem, nostack));
    }
    let mut tops = [0u64; MAX_CPUS];
    for (i, slot) in tops.iter_mut().enumerate() {
        // SAFETY: i < MAX_CPUS, so percpu(i) is non-null. Volatile because
        // another hart publishes its own slot concurrently.
        *slot = unsafe {
            core::ptr::read_volatile(core::ptr::addr_of!((*percpu(i)).kernel_stack_top))
        };
    }
    cpu_for_stack(sp, &tops)
}

/// Publish this hart's logical id, hart id and kernel-stack top into
/// `PERCPU[cpu]`.
///
/// Writes by explicit index, never through [`current_cpu_index`]/`tp`: an AP
/// calls this before its own identity exists, so reading the identity it is
/// about to create would be circular. The release fence orders the field
/// writes before any later reader that observes the stack top.
///
/// # Safety
///
/// `cpu` must be below [`MAX_CPUS`] (an out-of-range index is ignored), and
/// each CPU must publish once during bring-up before it relies on its identity.
pub unsafe fn publish_identity(cpu: usize, hart: u32, stack_top: u64) {
    let storage = unsafe { percpu(cpu) };
    if storage.is_null() {
        return;
    }
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*storage).hart_id), hart);
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!((*storage).kernel_stack_top),
            stack_top,
        );
    }
    core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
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

/// This CPU's big kernel lock recursion depth, zero when the lock is not held.
///
/// Resolved through [`current_cpu_index`], so it reads the calling CPU's own
/// block. Interrupts are off on every path that calls this, so a relaxed load
/// cannot race a write from the same CPU.
pub fn bkl_depth() -> u32 {
    let storage = tp_ptr();
    unsafe { (*storage).bkl_depth.load(core::sync::atomic::Ordering::Relaxed) }
}

/// Store this CPU's big kernel lock recursion depth.
///
/// # Safety
///
/// Must be called on the CPU that owns the storage, with interrupts disabled so
/// a nested entry cannot change the depth underneath the write.
pub unsafe fn set_bkl_depth(depth: u32) {
    let storage = tp_ptr();
    unsafe {
        (*storage)
            .bkl_depth
            .store(depth, core::sync::atomic::Ordering::Relaxed);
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
            assert_eq!((*percpu(0)).bkl_depth.load(Ordering::Relaxed), 0);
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

    #[test]
    fn test_stack_size_is_64_kib() {
        // Must match tools/minix-raw-riscv64.ld's `0x10000` and start_aps's
        // `STACK_PAGES * 4096`.
        assert_eq!(STACK_SIZE, 64 * 1024);
    }

    #[test]
    fn test_cpu_for_stack_empty_table_is_zero() {
        assert_eq!(cpu_for_stack(0x1000, &[]), 0);
    }

    #[test]
    fn test_cpu_for_stack_top_and_last_byte_match() {
        let tops = [0u64, 0x20_0000];
        // sp == top (no frame pushed) matches CPU 1.
        assert_eq!(cpu_for_stack(0x20_0000, &tops), 1);
        // sp == top - 1 is the last byte in range.
        assert_eq!(cpu_for_stack(0x1F_FFFF, &tops), 1);
    }

    #[test]
    fn test_cpu_for_stack_lower_bound_is_exclusive() {
        let tops = [0u64, 0x20_0000];
        let lower = 0x20_0000 - STACK_SIZE;
        // sp == top - STACK_SIZE is the exclusive lower bound: not in range.
        assert_eq!(cpu_for_stack(lower, &tops), 0);
        // One byte above the lower bound is in range.
        assert_eq!(cpu_for_stack(lower + 1, &tops), 1);
    }

    #[test]
    fn test_cpu_for_stack_two_disjoint_ranges() {
        let tops = [0x10_0000u64, 0x30_0000];
        assert_eq!(cpu_for_stack(0x0F_FFF0, &tops), 0);
        assert_eq!(cpu_for_stack(0x10_0000, &tops), 0);
        assert_eq!(cpu_for_stack(0x2F_FFF0, &tops), 1);
        assert_eq!(cpu_for_stack(0x30_0000, &tops), 1);
        // Between the two ranges (above CPU 0's top, below CPU 1's lower
        // bound): falls back to 0.
        assert_eq!(cpu_for_stack(0x20_0000, &tops), 0);
    }

    #[test]
    fn test_cpu_for_stack_out_of_range_is_zero() {
        let tops = [0x10_0000u64, 0x30_0000];
        assert_eq!(cpu_for_stack(0, &tops), 0);
        assert_eq!(cpu_for_stack(0x1000_0000, &tops), 0);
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
    fn test_publish_identity_write_is_isolated() {
        unsafe {
            // Publish to CPU 1 only and confirm CPU 0 is untouched.
            let cpu0 = percpu(0);
            let cpu1 = percpu(1);
            let saved0_hart = (*cpu0).hart_id;
            let saved0_top = (*cpu0).kernel_stack_top;

            publish_identity(1, 7, 0x1234_5000);

            assert_eq!((*cpu1).hart_id, 7);
            assert_eq!((*cpu1).kernel_stack_top, 0x1234_5000);
            assert_eq!((*cpu0).hart_id, saved0_hart);
            assert_eq!((*cpu0).kernel_stack_top, saved0_top);

            // Leave CPU 1 in its initial zero state for the other tests.
            (*cpu1).hart_id = 0;
            (*cpu1).kernel_stack_top = 0;
        }
    }
}
