//! SMP (Symmetric Multi-Processing) support — adapted from
//! `minix/kernel/smp.c` and `minix/kernel/smp.h`
//!
//! Manages per-CPU state, inter-processor interrupts (IPIs), and the
//! Big Kernel Lock (BKL) synchronization protocol.
//!
//! **Current status:** single-CPU only (CONFIG_SMP = false). All BKL
//! operations are no-ops. Multi-CPU bring-up is planned for a later phase.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::hal::hlt;
use crate::hal::{bkl_lock, bkl_unlock};

use crate::proc::{Proc, RtsFlags};

// Constants

/// Maximum number of CPUs the SMP layer supports.
pub const CONFIG_MAX_CPUS: usize = 32;

/// CPU is fully initialized and ready.
const CPU_IS_READY: u32 = 1;

/// CPU is currently booting.
#[allow(dead_code)]
const CPU_IS_BOOTING: u32 = 2;

// Sched IPI task flags

/// Stop the target process.
const SCHED_IPI_STOP_PROC: u32 = 1;

/// Inhibit the target process from VM operations.
const SCHED_IPI_VM_INHIBIT: u32 = 2;

/// Save the context of the target process.
#[allow(dead_code)]
const SCHED_IPI_SAVE_CTX: u32 = 4;

// Per-CPU information

/// Per-CPU state information.
#[derive(Debug)]
#[repr(C)]
pub struct CpuInfo {
    /// CPU state flags (CPU_IS_READY, CPU_IS_BOOTING).
    pub flags: AtomicU32,
    /// CPU frequency in MHz.
    pub freq: AtomicU32,
}

#[allow(clippy::declare_interior_mutable_const)]
const CPU_INFO_INIT: CpuInfo = CpuInfo {
    flags: AtomicU32::new(0),
    freq: AtomicU32::new(0),
};

/// Per-CPU information array, indexed by logical CPU ID.
pub static CPUS: [CpuInfo; CONFIG_MAX_CPUS] = [CPU_INFO_INIT; CONFIG_MAX_CPUS];

/// Hardware address of each logical CPU, indexed by logical CPU ID.
///
/// The arch boot path records this after discovery so the generic scheduler can
/// address a CPU without asking the arch layer to translate a logical id every
/// time. The value is arch-specific: an APIC id on x86_64, a GIC target-list
/// index (which equals the logical CPU index) on aarch64, and a hart id on
/// riscv64.
static HW_IDS: [AtomicU32; CONFIG_MAX_CPUS] = [const { AtomicU32::new(0) }; CONFIG_MAX_CPUS];

/// Number of CPUs in the system.
pub static NCPUS: AtomicU32 = AtomicU32::new(1);

/// BSP (bootstrap processor) CPU ID.
pub static BSP_CPU_ID: AtomicU32 = AtomicU32::new(0);

/// Number of hyperthreads per core.
pub static HT_PER_CORE: AtomicU32 = AtomicU32::new(1);

/// Per-CPU schedule-IPI acknowledgement counts, indexed by logical CPU id.
///
/// The BSP sends one schedule IPI to each AP after bring-up and polls the
/// target's slot, so a zero means that CPU has not entered the schedule-IPI
/// handler yet. `smp_ipi_alive` is the whole handler body in this milestone;
/// the scheduler increment will replace it with real work.
static IPI_ALIVE: [AtomicU32; CONFIG_MAX_CPUS] = [const { AtomicU32::new(0) }; CONFIG_MAX_CPUS];

/// Total schedule IPIs any CPU has taken.
///
/// riscv64 S-mode cannot read `mhartid`, so an AP has no per-CPU identity in
/// this milestone; `IPI_ALIVE` would credit every ack to logical CPU 0. This
/// global counter proves an AP reached its trap handler without attributing the
/// ack to a particular hart. It is replaced by the per-CPU slot once the AP has
/// a scheduler-visible identity (M5).
static IPI_ALIVE_TOTAL: AtomicU32 = AtomicU32::new(0);

/// Per-CPU TLB-shootdown acknowledgement counts, indexed by logical CPU id.
///
/// A remote shootdown records each target's count before ringing its TLB
/// vector and waits for the slot to advance. The target's IPI handler only
/// bumps this counter, flushes its local TLB and EOIs the LAPIC, so it never
/// takes the BKL: the sender may hold that lock until it has released it for
/// the wait, and a handler that blocked on it would stall the wait.
static TLB_ACK: [AtomicU32; CONFIG_MAX_CPUS] = [const { AtomicU32::new(0) }; CONFIG_MAX_CPUS];

// Per-CPU pending-IPI word.
//
// riscv64 has a single supervisor software interrupt, so its schedule IPI and
// its TLB shootdown share one vector; a per-CPU bitset tells the target what a
// delivery means. The sender posts the bit before it rings the hart, and the
// target swaps the word to zero and dispatches each bit it finds. The other
// arches route the two IPIs to distinct vectors and never read this, but posting
// is harmless there and keeps the send path uniform.

/// A schedule IPI is pending for this CPU.
pub const IPI_SCHED: u32 = 1;

/// A remote TLB shootdown is pending for this CPU.
pub const IPI_TLB: u32 = 2;

static IPI_PENDING: [AtomicU32; CONFIG_MAX_CPUS] = [const { AtomicU32::new(0) }; CONFIG_MAX_CPUS];

// Sched IPI data (per-target-CPU, synchronised via BKL)

/// Per-CPU sched-IPI payload.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct SchedIpiData {
    /// Flags: SCHED_IPI_STOP_PROC | SCHED_IPI_VM_INHIBIT | SCHED_IPI_SAVE_CTX.
    flags: u32,
    /// Opaque payload (cast to `*mut Proc`).
    data: u32,
}

const SCHED_IPI_DATA_INIT: SchedIpiData = SchedIpiData { flags: 0, data: 0 };

struct SchedIpiDataCell(UnsafeCell<[SchedIpiData; CONFIG_MAX_CPUS]>);
unsafe impl Sync for SchedIpiDataCell {}
impl SchedIpiDataCell {
    const fn new(val: [SchedIpiData; CONFIG_MAX_CPUS]) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut [SchedIpiData; CONFIG_MAX_CPUS] {
        self.0.get()
    }
}

/// Pending sched-IPI requests, one slot per target CPU.
///
/// # Safety
///
/// Accessed only while holding the BKL.
static SCHED_IPI_DATA: SchedIpiDataCell =
    SchedIpiDataCell::new([SCHED_IPI_DATA_INIT; CONFIG_MAX_CPUS]);

/// Number of APs that have finished booting.
///
/// # Safety
///
/// Accessed only while holding the BKL (or during early boot before SMP
/// is active).
static AP_CPUS_BOOTED: AtomicU32 = AtomicU32::new(0);

// Helpers

/// Get the current CPU's logical ID.
///
/// This is the logical index used for `CPUS`, the run queues and `p_cpu`, and
/// is what the arch HAL reports through `current_cpu_id()`. It is not the
/// hardware ID (APIC ID, MPIDR or hart ID); the arch layer keeps that for
/// discovery and for `/proc/cpuinfo`.
///
/// # Safety
///
/// The per-CPU storage must be initialized. That holds for the BSP once the
/// HAL has started, and for an AP once its arch entry has set its own id.
#[inline]
pub unsafe fn cpu_id() -> u32 {
    crate::hal::current_cpu_id()
}

/// The logical ID of the bootstrap processor.
#[inline]
pub fn bsp_cpu_id() -> u32 {
    BSP_CPU_ID.load(Ordering::Relaxed)
}

/// Whether the calling CPU is the bootstrap processor.
#[inline]
pub fn cpu_is_bsp() -> bool {
    // SAFETY: the logical CPU identity is available once the HAL has started,
    // which is a precondition for every caller in this milestone.
    let id = unsafe { cpu_id() };
    id == bsp_cpu_id()
}

/// Whether `cpu` has reached `CPU_IS_READY`.
///
/// Returns false for an index outside `CPUS` rather than panicking.
#[inline]
pub fn cpu_is_ready(cpu: u32) -> bool {
    match CPUS.get(cpu as usize) {
        Some(info) => info.flags.load(Ordering::Relaxed) & CPU_IS_READY != 0,
        None => false,
    }
}

/// Number of CPUs discovered by the arch layer.
///
/// Until AP bring-up lands this is 1, set by [`smp_init`].
#[inline]
pub fn cpu_count() -> u32 {
    NCPUS.load(Ordering::Relaxed)
}

/// Number of discovered CPUs that have reached `CPU_IS_READY`.
#[inline]
pub fn online_cpu_count() -> u32 {
    CPUS.iter()
        .take(cpu_count() as usize)
        .filter(|info| info.flags.load(Ordering::Relaxed) & CPU_IS_READY != 0)
        .count() as u32
}

/// Record the architecture's hardware address for logical CPU `cpu`.
///
/// The boot path calls this once per discovered CPU so [`smp_schedule`] can
/// address it. A `cpu` outside `CONFIG_MAX_CPUS` is ignored rather than
/// panicking, so a misconfigured topology cannot take the boot down.
pub fn set_hw_id(cpu: u32, addr: u32) {
    if let Some(slot) = HW_IDS.get(cpu as usize) {
        slot.store(addr, Ordering::Relaxed);
    }
}

/// The architecture's hardware address for logical CPU `cpu`.
///
/// Returns 0 for an index outside `CONFIG_MAX_CPUS`, matching the convention
/// that an out-of-range query yields "no address" instead of panicking.
pub fn hw_id(cpu: u32) -> u32 {
    HW_IDS
        .get(cpu as usize)
        .map(|slot| slot.load(Ordering::Relaxed))
        .unwrap_or(0)
}

// AP boot tracking

/// Wait for all Application Processors to finish booting.
///
/// # Safety
///
/// Must be called on the BSP while holding the BKL.
pub unsafe fn wait_for_aps_to_finish_booting() {
    let n = NCPUS.load(Ordering::Relaxed);
    if n <= 1 {
        // No APs were started; nothing to wait for, and `n - 1` would be a
        // meaningless bound below one CPU.
        return;
    }
    // Count CPUs that are ready
    let mut ready = 0u32;
    for cpu in CPUS.iter().take(n as usize) {
        if cpu.flags.load(Ordering::Relaxed) & CPU_IS_READY != 0 {
            ready += 1;
        }
    }
    if ready != n {
        // TODO: print warning / log mismatch
    }

    // Drop the BKL so APs can acquire it during their boot sequence
    unsafe { bkl_unlock() };

    // Wait for all APs to finish
    while AP_CPUS_BOOTED.load(Ordering::Relaxed) < n - 1 {
        hlt();
    }

    unsafe { bkl_lock() };
}

/// Mark an Application Processor as finished booting.
///
/// # Safety
///
/// Must be called on the AP that just finished booting.
pub unsafe fn ap_boot_finished(_cpu: u32) {
    AP_CPUS_BOOTED.store(
        AP_CPUS_BOOTED.load(Ordering::Relaxed).wrapping_add(1),
        Ordering::Relaxed,
    );
}

/// Mark logical CPU `cpu` ready once its arch entry has finished per-CPU init.
///
/// Called on the AP itself, after it has loaded its GDT/TSS/IDT, set its GS
/// base and programmed its syscall MSRs. The BSP polls `ready` through
/// [`cpu_is_ready`]; this publishes the AP into `CPUS` and bumps the booted
/// counter the BSP waits on. An index outside `CPUS` is ignored rather than
/// panicking, so a misconfigured hardware id cannot take the boot down.
pub fn ap_mark_ready(cpu: u32) {
    if let Some(info) = CPUS.get(cpu as usize) {
        info.flags.fetch_or(CPU_IS_READY, Ordering::Relaxed);
        AP_CPUS_BOOTED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Record that this CPU took a schedule IPI.
///
/// This is the body the BSP registers for the schedule-IPI vector: it runs on
/// the target CPU with interrupts disabled and credits that CPU's slot. The
/// logical id comes from the arch HAL, so a CPU the generic layer does not know
/// (an index outside `CONFIG_MAX_CPUS`) is a no-op rather than a panic.
pub fn smp_ipi_alive() {
    // SAFETY: `current_cpu_id` reads this CPU's per-CPU id; it is valid once the
    // arch entry has brought the CPU up, which is when an IPI can arrive.
    let cpu = unsafe { cpu_id() } as usize;
    if let Some(slot) = IPI_ALIVE.get(cpu) {
        slot.fetch_add(1, Ordering::Relaxed);
    }
}

/// How many schedule IPIs logical CPU `cpu` has taken.
///
/// Returns 0 for an index outside `CONFIG_MAX_CPUS` so a caller polling a CPU
/// that never came online sees "no ack" instead of panicking.
pub fn smp_ipi_alive_count(cpu: u32) -> u32 {
    IPI_ALIVE
        .get(cpu as usize)
        .map(|slot| slot.load(Ordering::Relaxed))
        .unwrap_or(0)
}

/// Record that some CPU took a schedule IPI, without naming which one.
///
/// This is the handler body for an arch whose AP cannot report a per-CPU
/// identity yet (riscv64 S-mode, which cannot read `mhartid`): the BSP proves
/// delivery by watching the total rise, not a per-CPU slot.
pub fn smp_ipi_alive_global() {
    IPI_ALIVE_TOTAL.fetch_add(1, Ordering::Relaxed);
}

/// How many schedule IPIs any CPU has taken in total.
pub fn smp_ipi_alive_global_count() -> u32 {
    IPI_ALIVE_TOTAL.load(Ordering::Relaxed)
}

/// Record a TLB-shootdown acknowledgement for logical CPU `cpu`.
///
/// This is the body the arch registers for the TLB vector. It runs on the
/// target CPU with interrupts disabled and must not take the BKL: the sender
/// drops the BKL only after sending the IPIs, so a handler that blocked on the
/// BKL could stall the very wait it exists to satisfy. The arch handler flushes
/// the local TLB and EOIs the LAPIC around this call.
///
/// An index outside `CONFIG_MAX_CPUS` is ignored rather than panicking.
pub fn smp_tlb_ack(cpu: u32) {
    if let Some(slot) = TLB_ACK.get(cpu as usize) {
        // Release: the arch handler flushes the local TLB before calling this,
        // and the sender's Acquire load must not observe the ack before the
        // flush is complete.
        slot.fetch_add(1, Ordering::Release);
    }
}

/// How many TLB-shootdown IPIs logical CPU `cpu` has taken.
///
/// Returns 0 for an index outside `CONFIG_MAX_CPUS`, so a caller polling a CPU
/// that never came online sees "no ack" instead of panicking.
pub fn smp_tlb_ack_count(cpu: u32) -> u32 {
    TLB_ACK
        .get(cpu as usize)
        .map(|slot| slot.load(Ordering::Acquire))
        .unwrap_or(0)
}

/// Post IPI work `task` for logical CPU `cpu`.
///
/// The bits accumulate, so a second send before the target runs its handler does
/// not lose the first. The arch send path calls this before it rings the target,
/// so the bit is already visible when the interrupt arrives and the target's
/// dispatcher can tell a schedule IPI from a TLB shootdown. An index outside
/// `CONFIG_MAX_CPUS` is ignored rather than panicking.
pub fn smp_ipi_post(cpu: u32, task: u32) {
    if let Some(slot) = IPI_PENDING.get(cpu as usize) {
        // Release: the bit must be visible to the target's take before the arch
        // send makes the interrupt observable.
        slot.fetch_or(task, Ordering::Release);
    }
}

/// Take and clear the pending IPI work for logical CPU `cpu`.
///
/// Returns the bits posted since the last take, or 0 for an index outside
/// `CONFIG_MAX_CPUS`. The swap both reads and clears in one step, so work posted
/// after this take is handled on the next interrupt instead of being lost.
pub fn smp_ipi_take(cpu: u32) -> u32 {
    IPI_PENDING
        .get(cpu as usize)
        .map(|slot| slot.swap(0, Ordering::AcqRel))
        .unwrap_or(0)
}

/// Flush every other ready CPU's TLB after a local mapping change.
///
/// For each target selected by `cpu_mask` this records the target's
/// acknowledgement count, rings its TLB vector, then drops the BKL and enables
/// interrupts while it waits for the counts to advance. Dropping the BKL is the
/// deadlock fix: a target can be spinning for the BKL with interrupts masked,
/// and it cannot take the IPI until it acquires and releases the lock.
/// `bkl_release_all` clears the recursion depth as well, so an interrupt taken
/// during the wait sees a free lock rather than a stale "already held" depth.
/// The wait is bounded: a CPU that never acknowledges stops the wait instead of
/// hanging the boot, and the caller's own count comparison reports the miss.
///
/// # Safety
///
/// Must be called with the BKL held at recursion depth one (a syscall or kernel
/// entry path) and interrupts disabled. `cpu_mask` need not be in range; bits
/// above `NCPUS` and CPUs that are not ready are ignored.
#[cfg(any(feature = "sim", target_arch = "x86_64", target_arch = "riscv64"))]
pub unsafe fn smp_tlb_shootdown(cpu_mask: u32) {
    let ncpus = NCPUS.load(Ordering::Relaxed).min(CONFIG_MAX_CPUS as u32);
    // SAFETY: `cpu_id` reads this CPU's per-CPU logical id.
    let mycpu = unsafe { cpu_id() };
    let mut targets = [0u32; CONFIG_MAX_CPUS];
    let mut before = [0u32; CONFIG_MAX_CPUS];
    let mut sent = 0usize;
    for cpu in 0..ncpus {
        if cpu == mycpu || cpu_mask & (1u32 << cpu) == 0 || !cpu_is_ready(cpu) {
            continue;
        }
        before[sent] = smp_tlb_ack_count(cpu);
        targets[sent] = cpu;
        sent += 1;
        // Publish the TLB work bit before the send. riscv64's single software
        // interrupt carries both the schedule IPI and this shootdown, and the
        // target's dispatcher reads the bit to decide to flush and ack.
        smp_ipi_post(cpu, IPI_TLB);
        // SAFETY: the caller holds the BKL and the IPI subsystem is up; this
        // only rings the target's TLB vector.
        unsafe { crate::hal::arch_send_tlb_ipi(hw_id(cpu)) };
    }
    if sent == 0 {
        return;
    }

    // SAFETY: the caller holds the BKL. Clear its depth and unlock so a target
    // spinning for the BKL can take the IPI, then let interrupts through so
    // this CPU can service a pending one while it waits.
    unsafe { crate::hal::bkl_release_all() };
    unsafe { crate::hal::arch_enable_irqs() };

    // Bounded: a few hundred million `pause` iterations is longer than any IPI
    // round trip and still finite, so a dead CPU reports a miss instead of
    // hanging the boot.
    const SPIN_LIMIT: u32 = 200_000_000;
    for _ in 0..SPIN_LIMIT {
        let mut acked = 0usize;
        for i in 0..sent {
            if smp_tlb_ack_count(targets[i]) != before[i] {
                acked += 1;
            }
        }
        if acked == sent {
            break;
        }
        core::hint::spin_loop();
    }

    // Reacquire with interrupts off so the depth-one invariant the caller
    // expects is restored before it resumes.
    unsafe { crate::hal::arch_disable_irqs() };
    // SAFETY: the depth is zero here (release_all above) and interrupts are
    // off, so `bkl_enter` takes the lock and restores depth one.
    unsafe { crate::hal::bkl_enter() };
}

// SMP initialisation

/// Errors from [`smp_init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmpError {
    /// The architecture reported no usable CPUs.
    NoCpus,
    /// The architecture reported more CPUs than `CONFIG_MAX_CPUS` can store.
    TooManyCpus,
    /// The logical id of the current (bootstrap) CPU is outside the discovered
    /// range.
    BspOutOfRange,
}

/// Initialise the generic SMP core for the CPUs the arch layer discovered.
///
/// This records the discovered CPU count and logical BSP id, clears the per-CPU
/// flags, and marks only the BSP ready. Starting APs, the IPI paths, the BKL and
/// the clock split are the arch entry and later chunks; see the tracker in
/// `.notes/smp_workplan.md`.
///
/// `smp_init()` is the single-CPU case; an arch that discovered more than one
/// CPU calls [`smp_init_with`] with the count and the BSP's logical id.
///
/// # Safety
///
/// Mutates kernel globals. Must be called once from the BSP during boot,
/// before any other CPU is started.
pub unsafe fn smp_init() -> Result<u32, SmpError> {
    // SAFETY: the arch HAL reports the logical id of the running CPU; the
    // caller guarantees this runs on the BSP during boot.
    unsafe { smp_init_with(1, crate::hal::current_cpu_id()) }
}

/// Initialise the generic SMP core for `ncpus` discovered CPUs.
///
/// Same guards as [`smp_init`] plus the discovered count: the count must be
/// non-zero, must fit `CPUS` and the arch's CPU storage, and `bsp` must be one
/// of those CPUs. On success only `bsp` is marked ready; each AP marks itself
/// ready via [`ap_mark_ready`] as it comes up.
///
/// # Safety
///
/// Mutates kernel globals. Must be called once from the BSP during boot,
/// before any other CPU is started.
pub unsafe fn smp_init_with(ncpus: u32, bsp: u32) -> Result<u32, SmpError> {
    let max = crate::hal::max_cpus();
    if max == 0 {
        return Err(SmpError::NoCpus);
    }
    // This is the guard that keeps later arch code from overrunning `CPUS`.
    if max > CONFIG_MAX_CPUS {
        return Err(SmpError::TooManyCpus);
    }
    if ncpus == 0 {
        return Err(SmpError::NoCpus);
    }
    if ncpus as usize > max || ncpus as usize > CONFIG_MAX_CPUS {
        return Err(SmpError::TooManyCpus);
    }
    if bsp as usize >= ncpus as usize {
        return Err(SmpError::BspOutOfRange);
    }

    for cpu in CPUS.iter() {
        cpu.flags.store(0, Ordering::Relaxed);
    }
    AP_CPUS_BOOTED.store(0, Ordering::Relaxed);
    NCPUS.store(ncpus, Ordering::Relaxed);
    BSP_CPU_ID.store(bsp, Ordering::Relaxed);
    // `bsp < ncpus <= CONFIG_MAX_CPUS`, so this index is in bounds.
    CPUS[bsp as usize]
        .flags
        .store(CPU_IS_READY, Ordering::Relaxed);

    let machine = crate::glo::MACHINE.get();
    unsafe {
        (*machine).processors_count = ncpus;
        (*machine).bsp_id = bsp;
    }

    Ok(ncpus)
}

// IPI handlers

/// Halt handler — stop the current CPU.
///
/// Invoked when another CPU sends a halt IPI (e.g., during shutdown).
pub fn smp_ipi_halt_handler() {
    // TODO: ipi_ack(), stop_local_timer(), arch_smp_halt_cpu()
    // These are arch-specific and will be implemented when the APIC
    // interrupt subsystem is ready.
    todo!("smp_ipi_halt_handler: arch-specific halt IPI sequence; see porting tracker");
}

/// Send a schedule IPI to another CPU.
///
/// The caller holds the BKL (or has otherwise established the ordering that
/// makes the target's run queue visible), so this send takes no lock of its
/// own: it looks up `cpu`'s hardware address and rings it. A `cpu` at or beyond
/// `NCPUS`, or one that has not reached `CPU_IS_READY`, is a harmless no-op.
///
/// # Safety
///
/// The caller must hold the BKL or have established the ordering described
/// above. `cpu` need not be in range; an out-of-range id is ignored.
pub unsafe fn smp_schedule(cpu: u32) {
    if cpu < NCPUS.load(Ordering::Relaxed) && cpu_is_ready(cpu) {
        // Publish the work bit before the send: on riscv64 the schedule IPI and
        // the TLB shootdown share one vector, so the target reads this word to
        // tell them apart. Harmless on arches with a dedicated schedule vector.
        smp_ipi_post(cpu, IPI_SCHED);
        // SAFETY: the caller guarantees the BKL/ordering contract above; the
        // arch HAL only touches this machine's interrupt controller.
        unsafe { crate::hal::arch_send_smp_schedule_ipi(hw_id(cpu)) };
    }
}

/// Handle a schedule IPI's payload on the receiving CPU.
///
/// Reads the pending flags and data for the current CPU and applies
/// them to the target process.
///
/// # Safety
///
/// Must be called with interrupts disabled, holding the BKL.
pub unsafe fn smp_sched_handler() {
    let cpu = unsafe { cpu_id() as usize };
    let flgs = unsafe { (*SCHED_IPI_DATA.get())[cpu].flags };
    if flgs != 0 {
        let p = unsafe { (*SCHED_IPI_DATA.get())[cpu].data } as *mut Proc;
        if flgs & SCHED_IPI_STOP_PROC != 0 {
            unsafe {
                (*p).p_rts_flags
                    .fetch_or(RtsFlags::PROC_STOP.bits(), Ordering::Relaxed);
            }
        }
        if flgs & SCHED_IPI_VM_INHIBIT != 0 {
            unsafe {
                (*p).p_rts_flags
                    .fetch_or(RtsFlags::VMINHIBIT.bits(), Ordering::Relaxed);
            }
        }
        unsafe {
            (*SCHED_IPI_DATA.get())[cpu].flags = 0;
        }
    }
}

/// Acknowledge a schedule IPI and mark the current process as preempted.
///
/// # Safety
///
/// Must be called on the receiving CPU with interrupts disabled.
pub unsafe fn smp_ipi_sched_handler() {
    // TODO: ipi_ack() — acknowledge the IPI at the APIC level.

    let curr = crate::hal::smp_proc_ptr() as *mut Proc;
    if !curr.is_null() && unsafe { (*curr).p_endpoint != arch_common::com::IDLE } {
        unsafe {
            (*curr)
                .p_rts_flags
                .fetch_or(RtsFlags::PREEMPTED.bits(), Ordering::Relaxed);
        }
    }
}

// Sched IPI helpers (send side)

/// Schedule a stop-process IPI for `p`.
///
/// If the process is runnable, sends an IPI to its CPU. Otherwise sets
/// PROC_STOP directly.
///
/// # Safety
///
/// `p` must point to a valid `Proc` in the process table.
pub unsafe fn smp_schedule_stop_proc(p: *mut Proc) {
    if unsafe { (*p).is_runnable() } {
        unsafe { smp_schedule_sync(p, SCHED_IPI_STOP_PROC) };
    } else {
        unsafe {
            (*p).p_rts_flags
                .fetch_or(RtsFlags::PROC_STOP.bits(), Ordering::Relaxed);
        }
    }
}

/// Schedule a VM-inhibit IPI for `p`.
///
/// If the process is runnable, sends an IPI to its CPU. Otherwise sets
/// VMINHIBIT directly.
///
/// # Safety
///
/// `p` must point to a valid `Proc` in the process table.
pub unsafe fn smp_schedule_vminhibit(p: *mut Proc) {
    if unsafe { (*p).is_runnable() } {
        unsafe { smp_schedule_sync(p, SCHED_IPI_VM_INHIBIT) };
    } else {
        unsafe {
            (*p).p_rts_flags
                .fetch_or(RtsFlags::VMINHIBIT.bits(), Ordering::Relaxed);
        }
    }
}

/// Internal: send a synchronous sched IPI to the CPU that `p` is on,
/// and wait for the remote CPU to process it.
///
/// # Safety
///
/// `p` must point to a valid `Proc`. Must be called while holding the
/// BKL. The target CPU must be different from the current CPU.
unsafe fn smp_schedule_sync(p: *mut Proc, task: u32) {
    let cpu = unsafe { (*p).p_cpu as usize };
    let mycpu = unsafe { cpu_id() as usize };

    // Must not target ourselves
    assert!(cpu != mycpu, "smp_schedule_sync: target CPU == current CPU");

    // Phase 1: wait for any previous IPI to this target
    if unsafe { (*SCHED_IPI_DATA.get())[cpu].flags != 0 } {
        unsafe { bkl_unlock() };
        while unsafe { (*SCHED_IPI_DATA.get())[cpu].flags != 0 } {
            // Service our own IPI queue while we wait
            if unsafe { (*SCHED_IPI_DATA.get())[mycpu].flags != 0 } {
                unsafe { bkl_lock() };
                unsafe { smp_sched_handler() };
                unsafe { bkl_unlock() };
            }
            core::hint::spin_loop();
        }
        unsafe { bkl_lock() };
    }

    // Phase 2: post the IPI
    unsafe {
        (*SCHED_IPI_DATA.get())[cpu].data = p as u32;
        (*SCHED_IPI_DATA.get())[cpu].flags |= task;
    }

    // TODO: arch_send_smp_schedule_ipi(cpu as u32)
    //       — send the actual IPI via APIC.

    // Phase 3: wait for the remote CPU to clear the flags
    unsafe { bkl_unlock() };
    while unsafe { (*SCHED_IPI_DATA.get())[cpu].flags != 0 } {
        // Service our own IPI queue while we wait
        if unsafe { (*SCHED_IPI_DATA.get())[mycpu].flags != 0 } {
            unsafe { bkl_lock() };
            unsafe { smp_sched_handler() };
            unsafe { bkl_unlock() };
        }
        core::hint::spin_loop();
    }
    unsafe { bkl_lock() };
}

// CPU frequency tracking

/// Set the frequency for a given CPU.
pub fn cpu_set_freq(cpu: u32, freq: u32) {
    if (cpu as usize) < CONFIG_MAX_CPUS {
        CPUS[cpu as usize].freq.store(freq, Ordering::Relaxed);
    }
}

/// Get the frequency of a given CPU.
pub fn cpu_get_freq(cpu: u32) -> u32 {
    if (cpu as usize) < CONFIG_MAX_CPUS {
        CPUS[cpu as usize].freq.load(Ordering::Relaxed)
    } else {
        0
    }
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ncpus_defaults_to_one() {
        assert_eq!(NCPUS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_bsp_cpu_id_defaults_to_zero() {
        assert_eq!(BSP_CPU_ID.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_ht_per_core_default() {
        assert_eq!(HT_PER_CORE.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_bkl_lock_unlock_does_not_crash() {
        unsafe {
            bkl_lock();
            bkl_unlock();
        }
    }

    #[test]
    fn test_cpu_set_get_freq_roundtrip() {
        cpu_set_freq(0, 2400);
        assert_eq!(cpu_get_freq(0), 2400);

        cpu_set_freq(1, 3200);
        assert_eq!(cpu_get_freq(1), 3200);
    }

    #[test]
    fn test_cpu_get_freq_out_of_range_returns_zero() {
        assert_eq!(cpu_get_freq(CONFIG_MAX_CPUS as u32), 0);
    }

    #[test]
    fn test_cpu_set_freq_out_of_range_is_noop() {
        cpu_set_freq(CONFIG_MAX_CPUS as u32, 9999);
        // Should not panic; result is irrelevant
    }

    #[test]
    fn test_smp_sched_handler_zero_flags_is_noop() {
        unsafe {
            // With no pending flags, smp_sched_handler should do nothing
            // and not crash.
            smp_sched_handler();
        }
    }

    #[test]
    fn test_ap_boot_finished_increments_counter() {
        unsafe {
            let before = AP_CPUS_BOOTED.load(Ordering::Relaxed);
            ap_boot_finished(1);
            let after = AP_CPUS_BOOTED.load(Ordering::Relaxed);
            assert_eq!(after, before.wrapping_add(1));
            // Reset for other tests
            AP_CPUS_BOOTED.store(before, Ordering::Relaxed);
        }
    }

    #[test]
    fn test_smp_ipi_sched_handler_null_proc_ptr() {
        unsafe {
            // When proc_ptr is null, smp_ipi_sched_handler must not crash.
            // We save and restore the proc_ptr to be safe.
            let saved = crate::hal::smp_proc_ptr();
            crate::hal::smp_set_proc_ptr(core::ptr::null_mut());
            smp_ipi_sched_handler();
            crate::hal::smp_set_proc_ptr(saved);
        }
    }

    #[test]
    fn test_cpu_id_is_logical() {
        unsafe {
            // `cpu_id` reports the logical id from the arch HAL, not the
            // hardware id, so it must match `current_cpu_id` exactly.
            let id = cpu_id();
            assert_eq!(id, crate::hal::current_cpu_id());
            assert!(
                (id as usize) < CONFIG_MAX_CPUS,
                "cpu_id {} out of range",
                id
            );
        }
    }

    #[test]
    fn test_cpu_is_ready_out_of_range_is_false() {
        assert!(!cpu_is_ready(CONFIG_MAX_CPUS as u32));
        assert!(!cpu_is_ready(u32::MAX));
    }

    #[test]
    fn test_set_hw_id_roundtrip() {
        set_hw_id(0, 0xDEAD_BEEF);
        set_hw_id(1, 0x1234);
        assert_eq!(hw_id(0), 0xDEAD_BEEF);
        assert_eq!(hw_id(1), 0x1234);
        // Restore the default so a sibling test sees a clean table.
        set_hw_id(0, 0);
        set_hw_id(1, 0);
    }

    #[test]
    fn test_set_hw_id_out_of_range_is_noop() {
        set_hw_id(CONFIG_MAX_CPUS as u32, 7);
        set_hw_id(u32::MAX, 9);
        assert_eq!(hw_id(CONFIG_MAX_CPUS as u32), 0);
        assert_eq!(hw_id(u32::MAX), 0);
    }

    #[test]
    fn test_smp_schedule_not_ready_cpu_is_noop() {
        reset_smp_globals();
        // CPU 1 is discovered (below `NCPUS`) but has not marked itself ready,
        // so the readiness check must suppress the send rather than let the HAL
        // try to ring it.
        NCPUS.store(2, Ordering::Relaxed);
        unsafe {
            smp_schedule(1);
            // Out-of-range ids are ignored too, without panicking.
            smp_schedule(CONFIG_MAX_CPUS as u32);
            smp_schedule(u32::MAX);
        }
        assert!(!cpu_is_ready(1));
        reset_smp_globals();
    }

    #[test]
    fn test_smp_schedule_ready_cpu_reaches_hal() {
        // On host builds the HAL send is a no-op, so this only proves the
        // readiness check admits a ready target and the call does not panic.
        reset_smp_globals();
        NCPUS.store(2, Ordering::Relaxed);
        ap_mark_ready(1);
        assert!(cpu_is_ready(1));
        unsafe { smp_schedule(1) };
        reset_smp_globals();
    }

    #[test]
    fn test_wait_for_aps_one_cpu_returns() {
        let saved_ncpus = NCPUS.load(Ordering::Relaxed);
        let saved_booted = AP_CPUS_BOOTED.load(Ordering::Relaxed);
        NCPUS.store(1, Ordering::Relaxed);
        AP_CPUS_BOOTED.store(0, Ordering::Relaxed);
        // SAFETY: single CPU, and this test only touches the SMP globals.
        unsafe { wait_for_aps_to_finish_booting() };
        NCPUS.store(saved_ncpus, Ordering::Relaxed);
        AP_CPUS_BOOTED.store(saved_booted, Ordering::Relaxed);
    }

    #[test]
    fn test_smp_init_single_cpu() {
        // Reset through safe atomics so the assertions below cannot be satisfied
        // by leftover state from a sibling test.
        for cpu in CPUS.iter() {
            cpu.flags.store(0, Ordering::Relaxed);
        }
        NCPUS.store(1, Ordering::Relaxed);
        BSP_CPU_ID.store(0, Ordering::Relaxed);
        AP_CPUS_BOOTED.store(0, Ordering::Relaxed);

        let bsp = crate::hal::current_cpu_id();
        // SAFETY: single-threaded host test; no APs exist and only this test
        // touches the globals at a time.
        let result = unsafe { smp_init() };
        assert_eq!(result, Ok(1));
        assert_eq!(cpu_count(), 1);
        assert_eq!(bsp_cpu_id(), bsp);
        assert!(cpu_is_ready(0));
        assert!(!cpu_is_ready(1));
        assert_eq!(online_cpu_count(), 1);

        let machine = crate::glo::MACHINE.get();
        assert_eq!(unsafe { (*machine).processors_count }, 1);
        assert_eq!(unsafe { (*machine).bsp_id }, bsp);

        // Restore the defaults the other tests expect; the module's tests share
        // this global state and run single-threaded in an unspecified order.
        unsafe {
            for cpu in CPUS.iter() {
                cpu.flags.store(0, Ordering::Relaxed);
            }
            NCPUS.store(1, Ordering::Relaxed);
            BSP_CPU_ID.store(0, Ordering::Relaxed);
            AP_CPUS_BOOTED.store(0, Ordering::Relaxed);
            (*machine).processors_count = 1;
            (*machine).bsp_id = 0;
        }
    }

    #[test]
    fn test_smp_init_with_two_cpus() {
        // Reset through safe atomics so the assertions below cannot be satisfied
        // by leftover state from a sibling test.
        reset_smp_globals();

        // SAFETY: single-threaded host test; no APs exist and only this test
        // touches the globals at a time. `smp_init_with` publishes what the
        // BSP discovered: two CPUs, with CPU 0 the bootstrap processor.
        let result = unsafe { smp_init_with(2, 0) };
        assert_eq!(result, Ok(2));
        assert_eq!(cpu_count(), 2);
        assert!(cpu_is_ready(0), "the BSP must be marked ready");
        assert!(!cpu_is_ready(1), "an AP is not ready until it says so");
        assert_eq!(online_cpu_count(), 1);

        let machine = crate::glo::MACHINE.get();
        assert_eq!(unsafe { (*machine).processors_count }, 2);

        reset_smp_globals();
    }

    #[test]
    fn test_ap_mark_ready_brings_the_second_cpu_online() {
        reset_smp_globals();
        // SAFETY: see `test_smp_init_with_two_cpus`.
        unsafe { smp_init_with(2, 0) }.expect("two-CPU init succeeds");

        // The AP marks itself ready from its own entry path.
        ap_mark_ready(1);
        assert!(cpu_is_ready(1));
        assert_eq!(online_cpu_count(), 2);

        reset_smp_globals();
    }

    #[test]
    fn test_ap_mark_ready_out_of_range_is_noop() {
        reset_smp_globals();
        let before = AP_CPUS_BOOTED.load(Ordering::Relaxed);

        // Neither an out-of-table index nor `u32::MAX` may panic or bump the
        // booted counter; an unresolvable hardware id must not stall the boot.
        ap_mark_ready(CONFIG_MAX_CPUS as u32);
        ap_mark_ready(u32::MAX);
        assert_eq!(AP_CPUS_BOOTED.load(Ordering::Relaxed), before);
        assert!(!cpu_is_ready(CONFIG_MAX_CPUS as u32));

        reset_smp_globals();
    }

    #[test]
    fn test_smp_ipi_alive_counts_this_cpu() {
        // Host builds report a single logical CPU; crediting the handler body
        // must land in that CPU's slot and be visible through the reader.
        // SAFETY: single-threaded host test; `current_cpu_id` is in range.
        let cpu = unsafe { cpu_id() };
        let before = smp_ipi_alive_count(cpu);
        smp_ipi_alive();
        assert_eq!(smp_ipi_alive_count(cpu), before + 1);
    }

    #[test]
    fn test_smp_ipi_alive_count_out_of_range_is_zero() {
        assert_eq!(smp_ipi_alive_count(CONFIG_MAX_CPUS as u32), 0);
        assert_eq!(smp_ipi_alive_count(u32::MAX), 0);
    }

    #[test]
    fn test_smp_ipi_alive_global_increments() {
        // The global counter is never reset and tests share it, so assert the
        // delta rather than an absolute value.
        let before = smp_ipi_alive_global_count();
        smp_ipi_alive_global();
        assert_eq!(smp_ipi_alive_global_count(), before.wrapping_add(1));
    }

    #[test]
    fn test_smp_tlb_ack_increments_and_counts() {
        reset_smp_globals();
        let cpu = 3u32;
        let before = smp_tlb_ack_count(cpu);
        smp_tlb_ack(cpu);
        assert_eq!(smp_tlb_ack_count(cpu), before.wrapping_add(1));
        // A second ack for a different CPU must not touch this one's slot.
        smp_tlb_ack(4);
        assert_eq!(smp_tlb_ack_count(cpu), before.wrapping_add(1));
        reset_smp_globals();
    }

    #[test]
    fn test_smp_tlb_ack_out_of_range_is_noop() {
        reset_smp_globals();
        // Neither an out-of-table index nor `u32::MAX` may panic or credit a
        // slot; a target the generic layer cannot name is a silent miss.
        smp_tlb_ack(CONFIG_MAX_CPUS as u32);
        smp_tlb_ack(u32::MAX);
        assert_eq!(smp_tlb_ack_count(CONFIG_MAX_CPUS as u32), 0);
        assert_eq!(smp_tlb_ack_count(u32::MAX), 0);
        reset_smp_globals();
    }

    #[test]
    fn test_smp_ipi_post_take_roundtrip() {
        reset_smp_globals();
        // Posting sets the bits and taking returns and clears them in one step.
        smp_ipi_post(2, IPI_SCHED | IPI_TLB);
        assert_eq!(smp_ipi_take(2), IPI_SCHED | IPI_TLB);
        // A second take sees nothing: the swap cleared the word.
        assert_eq!(smp_ipi_take(2), 0);
        // Work posted between takes survives to the next one, so a send that
        // lands after the handler's take is not dropped.
        smp_ipi_post(2, IPI_TLB);
        assert_eq!(smp_ipi_take(2), IPI_TLB);
        reset_smp_globals();
    }

    #[test]
    fn test_smp_ipi_post_out_of_range_is_noop() {
        reset_smp_globals();
        // Neither an out-of-table index nor `u32::MAX` may panic or store a bit.
        smp_ipi_post(CONFIG_MAX_CPUS as u32, IPI_TLB);
        smp_ipi_post(u32::MAX, IPI_SCHED);
        assert_eq!(smp_ipi_take(CONFIG_MAX_CPUS as u32), 0);
        assert_eq!(smp_ipi_take(u32::MAX), 0);
        reset_smp_globals();
    }

    /// Restore the SMP globals the module's tests share and run single-threaded
    /// in an unspecified order. Safe only because the host test harness is
    /// pinned to one thread by `.cargo/config.toml`.
    fn reset_smp_globals() {
        for cpu in CPUS.iter() {
            cpu.flags.store(0, Ordering::Relaxed);
        }
        NCPUS.store(1, Ordering::Relaxed);
        BSP_CPU_ID.store(0, Ordering::Relaxed);
        AP_CPUS_BOOTED.store(0, Ordering::Relaxed);
        for slot in TLB_ACK.iter() {
            slot.store(0, Ordering::Relaxed);
        }
        for slot in IPI_PENDING.iter() {
            slot.store(0, Ordering::Relaxed);
        }
        let machine = crate::glo::MACHINE.get();
        // SAFETY: single-threaded test harness; no other test runs concurrently.
        unsafe {
            (*machine).processors_count = 1;
            (*machine).bsp_id = 0;
        }
    }

    #[test]
    fn test_cpu_info_init() {
        // Verify CpuInfo initial state.
        for cpu in CPUS.iter().take(CONFIG_MAX_CPUS) {
            assert_eq!(cpu.flags.load(Ordering::Relaxed), 0);
            assert_eq!(cpu.freq.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn test_cpu_info_flags_operations() {
        let flags_val = CPU_IS_READY | CPU_IS_BOOTING;
        CPUS[0].flags.store(flags_val, Ordering::Relaxed);
        assert_eq!(CPUS[0].flags.load(Ordering::Relaxed), flags_val);
        CPUS[0].flags.store(0, Ordering::Relaxed);
        assert_eq!(CPUS[0].flags.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_config_max_cpus() {
        const {
            assert!(CONFIG_MAX_CPUS >= 1);
        }
        const {
            assert!(CONFIG_MAX_CPUS <= 32);
        }
    }
}
