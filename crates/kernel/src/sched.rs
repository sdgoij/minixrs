//! Scheduler — adapted from `minix/kernel/proc.c`
//!
//! Multi-level priority queue scheduling with 16 priority levels,
//! quantum-based preemption, and user-space scheduler notification.
//!
//! Run queues are per-CPU. Queue operations route to `rp->p_cpu`'s queues; only
//! the current CPU is scheduled today, and every process still has `p_cpu == 0`.

use core::sync::atomic::Ordering;

use crate::proc::*;

// Helpers: cast per-CPU run queue pointers to *mut Proc array

type RunQArray = [*mut Proc; NR_SCHED_QUEUES];

/// Get a pointer to `cpu`'s run_q_head array as `*mut [*mut Proc; 16]`.
unsafe fn run_q_head_array_for(cpu: u32) -> *mut RunQArray {
    crate::hal::sched_run_q_head_cpu(cpu) as *mut RunQArray
}

/// Get a pointer to `cpu`'s run_q_tail array as `*mut [*mut Proc; 16]`.
unsafe fn run_q_tail_array_for(cpu: u32) -> *mut RunQArray {
    crate::hal::sched_run_q_tail_cpu(cpu) as *mut RunQArray
}

/// Get a pointer to the current CPU's run_q_head array as `*mut [*mut Proc; 16]`.
unsafe fn run_q_head_array() -> *mut RunQArray {
    run_q_head_array_for(crate::hal::current_cpu_id())
}

/// Get a pointer to the current CPU's run_q_tail array as `*mut [*mut Proc; 16]`.
unsafe fn run_q_tail_array() -> *mut RunQArray {
    run_q_tail_array_for(crate::hal::current_cpu_id())
}

/// Get current process pointer cast to *mut Proc.
unsafe fn current_proc() -> *mut Proc {
    crate::hal::sched_current_proc() as *mut Proc
}

// enqueue

/// Add `rp` to one of the run queues.
///
/// The process is inserted at the tail of its priority queue. If its
/// priority is higher than the currently running process (and the
/// current process is preemptible), the current process is marked
/// `RTS_PREEMPTED`.
///
/// # Safety
///
/// `rp` must point to a valid `Proc` in the process table, must be
/// runnable (`p_rts_flags == 0`).
pub unsafe fn enqueue(rp: *mut Proc) {
    unsafe {
        assert!((*rp).is_runnable());

        let q = (*rp).p_priority as usize;
        assert!(q < NR_SCHED_QUEUES);

        let cpu = (*rp).p_cpu;
        let max_cpus = crate::hal::max_cpus();
        assert!(
            (cpu as usize) < max_cpus,
            "p_cpu {} out of range (max_cpus {})",
            cpu,
            max_cpus
        );

        let head = run_q_head_array_for(cpu);
        let tail = run_q_tail_array_for(cpu);

        if (*head)[q].is_null() {
            // Empty queue — create new
            (*head)[q] = rp;
            (*tail)[q] = rp;
            (*rp).p_nextready = core::ptr::null_mut();
        } else {
            // Add to tail
            (*(*tail)[q]).p_nextready = rp;
            (*tail)[q] = rp;
            (*rp).p_nextready = core::ptr::null_mut();
        }
        // Preemption only applies when `rp` is queued on this CPU: a process
        // waking on another CPU cannot preempt the one running here.
        if cpu == crate::hal::current_cpu_id() {
            let current = current_proc();
            if !current.is_null() {
                let cur_priority = (*current).p_priority;
                let rp_priority = (*rp).p_priority;
                if rp_priority < cur_priority {
                    // rp has higher priority (lower number = higher priority)
                    if !(*current).p_priv.is_null() {
                        let flags = (*(*current).p_priv).s_flags;
                        if flags.contains(crate::r#priv::PrivFlags::PREEMPTIBLE) {
                            // Mark current as preempted
                            let rts_flag = RtsFlags::PREEMPTED;
                            let old_flags = (*current).p_rts_flags.load(Ordering::Relaxed);
                            (*current)
                                .p_rts_flags
                                .store(old_flags | rts_flag.bits(), Ordering::Relaxed);
                            if old_flags == 0 && !(*current).is_runnable() {
                                dequeue(current);
                            }
                        }
                    }
                }
            }
        }

        // A newly runnable user process that landed on a busy CPU is work an
        // idle CPU can take. Wake one so it can steal; services stay on the BSP.
        if is_migratable(rp) {
            wake_idle_cpus();
        }
    }
}

/// Report whether `rp` may be placed on a CPU other than the BSP.
///
/// Only a runtime-created user process is migratable. Boot-image processes
/// (including init and the system servers) and anything with `SYS_PROC` stay on
/// the BSP: their startup ordering and device IRQ routing assume it.
///
/// # Safety
///
/// `rp` must point into the process table.
unsafe fn is_migratable(rp: *const Proc) -> bool {
    unsafe {
        if rp.is_null() || crate::table::is_kernel_proc(rp) {
            return false;
        }
        if (*rp).p_priv.is_null() {
            return false;
        }
        if (*(*rp).p_priv)
            .s_flags
            .contains(crate::r#priv::PrivFlags::SYS_PROC)
        {
            return false;
        }
        !is_boot_proc(rp)
    }
}

/// Report whether `rp` is one of the processes in the boot image.
///
/// # Safety
///
/// `rp` must point into the process table.
unsafe fn is_boot_proc(rp: *const Proc) -> bool {
    unsafe {
        let nr = (*rp).p_nr;
        crate::table::BOOT_IMAGE.iter().any(|b| b.proc_nr == nr)
    }
}

/// What a scheduler CPU hint should do to a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuPlacement {
    /// The process stays on its current CPU.
    Keep,
    /// Change `p_cpu` only; the process is not linked in any run queue.
    SetOnly(u32),
    /// Unlink from the old run queue, change `p_cpu`, and enqueue on the new one.
    Migrate(u32),
}

/// Resolve a scheduler's CPU hint (pure; the caller performs the move).
///
/// `requested` is the hint from `SYS_SCHEDULE`/`SYS_SCHEDCTL`; `-1` means "no
/// change". Only a migratable process may leave the BSP, and only for a started
/// CPU; anything else (a system or boot process, an out-of-range or offline CPU)
/// falls back to the BSP. `queued` says whether the process is linked in a run
/// queue, which is what decides between relinking and only setting `p_cpu`.
pub fn resolve_cpu_hint(
    requested: i32,
    current: u32,
    migratable: bool,
    cpus: u32,
    ready: impl Fn(u32) -> bool,
    queued: bool,
) -> CpuPlacement {
    if requested < 0 {
        return CpuPlacement::Keep;
    }
    let want = requested as u32;
    let target = if migratable && want < cpus && ready(want) {
        want
    } else {
        0
    };
    if target == current {
        CpuPlacement::Keep
    } else if queued {
        CpuPlacement::Migrate(target)
    } else {
        CpuPlacement::SetOnly(target)
    }
}

/// Whether `rp` is linked in a run queue.
///
/// A process is linked when it is runnable, or when it is only marked PREEMPTED
/// (the preempt path deliberately leaves it linked for the next pick). A blocked
/// process and one out of quantum are dequeued.
///
/// # Safety
///
/// `rp` must point into the process table.
unsafe fn in_run_queue(rp: *const Proc) -> bool {
    unsafe {
        let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);
        rts & !RtsFlags::PREEMPTED.bits() == 0
    }
}

/// Honour a scheduler CPU hint: validate it and move the process if needed.
///
/// Called with the BKL held, because it relinks a run queue when the process is
/// linked. A blocked process needs only `p_cpu` set; a linked one is unlinked
/// from its old CPU's queue before `p_cpu` changes, so the queue it came from
/// stays consistent.
///
/// # Safety
///
/// `rp` must point into the process table.
pub unsafe fn apply_cpu_hint(rp: *mut Proc, requested: i32) {
    unsafe {
        if rp.is_null() {
            return;
        }
        let placement = resolve_cpu_hint(
            requested,
            (*rp).p_cpu,
            is_migratable(rp),
            crate::hal::max_cpus() as u32,
            crate::smp::cpu_is_ready,
            in_run_queue(rp),
        );
        match placement {
            CpuPlacement::Keep => {}
            CpuPlacement::SetOnly(cpu) => (*rp).p_cpu = cpu,
            CpuPlacement::Migrate(cpu) => {
                // `enqueue` requires a runnable process. A linked process that
                // is not runnable is only PREEMPTED; clearing that re-enqueues
                // it the same way the preempt path does.
                if !(*rp).is_runnable() {
                    (*rp)
                        .p_rts_flags
                        .fetch_and(!RtsFlags::PREEMPTED.bits(), Ordering::Relaxed);
                }
                remove_from_queue(rp);
                (*rp).p_cpu = cpu;
                enqueue(rp);
            }
        }
    }
}

/// Whether placement may move work between CPUs.
///
/// Off until the BSP enters user mode: during boot the process layout is
/// deliberately deterministic and moving a boot process would race the boot
/// test. The boot jump enables it once the first process is about to run.
static PLACEMENT_ENABLED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Enable cross-CPU placement. Called once the BSP is about to enter user mode.
pub fn enable_placement() {
    PLACEMENT_ENABLED.store(true, Ordering::Relaxed);
}

/// Ring every ready CPU that is currently idle with a schedule IPI.
///
/// Called with the BKL held right after a user process becomes runnable. The
/// idle CPU wakes, finds its own queue empty, and pulls the new work with
/// [`steal_proc`]. Fire and forget: the sender does not wait.
///
/// # Safety
///
/// Must be called with the BKL held.
unsafe fn wake_idle_cpus() {
    if !PLACEMENT_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let ncpus = crate::hal::max_cpus().min(crate::smp::CONFIG_MAX_CPUS);
    if ncpus <= 1 {
        return;
    }
    let me = crate::hal::current_cpu_id();
    for cpu in 0..ncpus as u32 {
        if cpu != me && crate::smp::cpu_is_ready(cpu) && crate::hal::sched_cpu_is_idle(cpu) {
            // SAFETY: `cpu` is ready, and the caller holds the BKL.
            unsafe { crate::smp::smp_schedule(cpu) };
        }
    }
}

/// Remove a process from the run queue without the `!is_runnable()` assertion.
/// Used to move the current process to the tail for round-robin fairness.
///
/// # Safety
///
/// `rp` must be in the run queue.
pub unsafe fn remove_from_queue(rp: *mut Proc) {
    unsafe {
        let q = (*rp).p_priority as usize;
        assert!(q < NR_SCHED_QUEUES);

        let cpu = (*rp).p_cpu;
        let max_cpus = crate::hal::max_cpus();
        assert!(
            (cpu as usize) < max_cpus,
            "p_cpu {} out of range (max_cpus {})",
            cpu,
            max_cpus
        );

        let head = run_q_head_array_for(cpu);
        let tail = run_q_tail_array_for(cpu);

        let mut prev: *mut Proc = core::ptr::null_mut();
        let mut curr = (*head)[q];

        while !curr.is_null() {
            if curr == rp {
                let next = (*curr).p_nextready;
                if prev.is_null() {
                    (*head)[q] = next;
                } else {
                    (*prev).p_nextready = next;
                }
                if rp == (*tail)[q] {
                    (*tail)[q] = prev;
                }
                break;
            }
            prev = curr;
            curr = (*curr).p_nextready;
        }
    }
}

// enqueue_head

/// Insert `rp` at the front of its run queue.
///
/// Used for preempted processes that should go back to the front
/// of their queue rather than the tail.
///
/// # Safety
///
/// `rp` must be runnable and have quantum remaining.
pub unsafe fn enqueue_head(rp: *mut Proc) {
    unsafe {
        assert!((*rp).is_runnable());
        assert!((*rp).p_cpu_time_left > 0);

        let q = (*rp).p_priority as usize;
        assert!(q < NR_SCHED_QUEUES);

        let cpu = (*rp).p_cpu;
        let max_cpus = crate::hal::max_cpus();
        assert!(
            (cpu as usize) < max_cpus,
            "p_cpu {} out of range (max_cpus {})",
            cpu,
            max_cpus
        );

        let head = run_q_head_array_for(cpu);
        let tail = run_q_tail_array_for(cpu);

        if (*head)[q].is_null() {
            // Empty queue
            (*head)[q] = rp;
            (*tail)[q] = rp;
            (*rp).p_nextready = core::ptr::null_mut();
        } else {
            // Insert at head
            (*rp).p_nextready = (*head)[q];
            (*head)[q] = rp;
        }

        // Accounting
        (*rp).p_accounting.dequeues = (*rp).p_accounting.dequeues.wrapping_sub(1);
        (*rp).p_accounting.preempted = (*rp).p_accounting.preempted.wrapping_add(1);
    }
}

// dequeue

/// Remove `rp` from the run queues.
///
/// Walks the linked list to find and unlink the process. Updates
/// accounting (dequeue count, time in queue).
///
/// # Safety
///
/// `rp` must point to a valid `Proc` in the process table.
pub unsafe fn dequeue(rp: *mut Proc) {
    unsafe {
        assert!(!(*rp).is_runnable());

        let q = (*rp).p_priority as usize;
        assert!(q < NR_SCHED_QUEUES);

        let cpu = (*rp).p_cpu;
        let max_cpus = crate::hal::max_cpus();
        assert!(
            (cpu as usize) < max_cpus,
            "p_cpu {} out of range (max_cpus {})",
            cpu,
            max_cpus
        );

        let head = run_q_head_array_for(cpu);
        let tail = run_q_tail_array_for(cpu);

        // Walk the linked list starting from head
        let mut prev: *mut Proc = core::ptr::null_mut();
        let mut curr = (*head)[q];

        while !curr.is_null() {
            if curr == rp {
                // Found it — unlink
                let next = (*curr).p_nextready;
                if prev.is_null() {
                    // Removing the head
                    (*head)[q] = next;
                } else {
                    (*prev).p_nextready = next;
                }
                if rp == (*tail)[q] {
                    (*tail)[q] = prev;
                }
                break;
            }
            prev = curr;
            curr = (*curr).p_nextready;
        }

        // Accounting
        (*rp).p_accounting.dequeues = (*rp).p_accounting.dequeues.wrapping_add(1);

        if (*rp).p_accounting.enter_queue != 0 {
            #[cfg(not(test))]
            {
                let _tsc = crate::hal::read_tsc();
            }
            (*rp).p_accounting.enter_queue = 0;
        }
    }
}

// pick_proc

/// Debug dump: iterate the run queue and call a callback for each entry.
///
/// # Safety
///
/// Must be called with exclusive access to the scheduler.
pub unsafe fn dump_queues(mut cb: impl FnMut(i32)) {
    unsafe {
        let head = run_q_head_array();
        for q in 0..NR_SCHED_QUEUES {
            let mut rp = (*head)[q];
            while !rp.is_null() {
                cb((*rp).p_endpoint);
                rp = (*rp).p_nextready;
            }
        }
    }
}

/// Select the next process to run.
///
/// Scans all 16 priority queues from highest (0) to lowest (15) and
/// returns the first runnable process. If a billable process is selected,
/// records it in `bill_ptr`.
///
/// Returns `None` if no process is ready (should switch to idle).
///
/// # Safety
///
/// The run queue state must be accessible (not concurrently modified).
pub unsafe fn pick_proc() -> Option<*mut Proc> {
    unsafe {
        let head = run_q_head_array();

        for q in 0..NR_SCHED_QUEUES {
            // Walk the linked list within this queue — the head may be
            // non-runnable (e.g., blocked on RECEIVE) while other processes
            // deeper in the list are runnable.
            let mut rp = (*head)[q];
            while !rp.is_null() {
                if (*rp).is_runnable() || (*rp).is_preempted() {
                    // Check if billable
                    if !(*rp).p_priv.is_null() {
                        let flags = (*(*rp).p_priv).s_flags;
                        if flags.contains(crate::r#priv::PrivFlags::BILLABLE) {
                            crate::hal::sched_set_bill_proc(rp as *mut core::ffi::c_void);
                        }
                    }

                    return Some(rp);
                }
                rp = (*rp).p_nextready;
            }
        }
        None
    }
}

/// FFI-safe wrapper for `pick_proc` — callable from assembly.
/// Returns null if no runnable process exists.
///
/// # Safety
///
/// The run queue state must be accessible (not concurrently modified).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pick_proc_raw() -> *mut Proc {
    unsafe { pick_proc().unwrap_or_default() }
}

/// Append `rp` to its CPU's queue tail without the `enqueue` preemption check.
///
/// Used by [`steal_proc`]: the thief is idle, so there is no running process to
/// consider preempting, and marking a blocked process `PREEMPTED` would leave a
/// stray flag behind.
///
/// # Safety
///
/// `rp` must be runnable and not already linked in any run queue.
unsafe fn enqueue_tail_only(rp: *mut Proc) {
    unsafe {
        let q = (*rp).p_priority as usize;
        assert!(q < NR_SCHED_QUEUES);
        let head = run_q_head_array_for((*rp).p_cpu);
        let tail = run_q_tail_array_for((*rp).p_cpu);
        if (*head)[q].is_null() {
            (*head)[q] = rp;
            (*tail)[q] = rp;
        } else {
            (*(*tail)[q]).p_nextready = rp;
            (*tail)[q] = rp;
        }
        (*rp).p_nextready = core::ptr::null_mut();
    }
}

/// Move one runnable user process from another CPU's queue onto this CPU's.
///
/// Called by a CPU that has nothing to run, with the BKL held. The victim's
/// current process is skipped (it is the process that CPU is running), and only
/// fully runnable user processes are taken; services and blocked processes stay
/// where they are. Returns the stolen process, or `None` when no CPU has spare
/// user work.
///
/// # Safety
///
/// Must be called with the BKL held, on the CPU that will run the result.
pub unsafe fn steal_proc() -> Option<*mut Proc> {
    unsafe {
        if !PLACEMENT_ENABLED.load(Ordering::Relaxed) {
            return None;
        }
        let me = crate::hal::current_cpu_id();
        let ncpus = crate::hal::max_cpus().min(crate::smp::CONFIG_MAX_CPUS) as u32;
        for victim in 0..ncpus {
            if victim == me || !crate::smp::cpu_is_ready(victim) {
                continue;
            }
            let running = crate::hal::sched_current_proc_cpu(victim) as *mut Proc;
            let head = run_q_head_array_for(victim);
            for q in 0..NR_SCHED_QUEUES {
                let mut rp = (*head)[q];
                while !rp.is_null() {
                    let next = (*rp).p_nextready;
                    if rp != running && (*rp).is_runnable() && is_migratable(rp) {
                        // Unlink from the victim while `p_cpu` still names it,
                        // then requeue on this CPU and hand it to the caller.
                        remove_from_queue(rp);
                        (*rp).p_cpu = me;
                        enqueue_tail_only(rp);
                        return Some(rp);
                    }
                    rp = next;
                }
            }
        }
        None
    }
}

/// Pick a process on this CPU, or pull one from another CPU when this one is
/// out of work. Called with the BKL held.
///
/// # Safety
///
/// Must be called with the BKL held on the CPU that will run the result.
pub unsafe fn pick_next_or_steal() -> Option<*mut Proc> {
    unsafe {
        match pick_proc() {
            Some(rp) => Some(rp),
            None => steal_proc(),
        }
    }
}

/// FFI-safe wrapper for [`pick_next_or_steal`].
///
/// # Safety
///
/// Must be called with the BKL held; the run queues are not otherwise safe to
/// walk or modify.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pick_or_steal_raw() -> *mut Proc {
    unsafe { pick_next_or_steal().unwrap_or_default() }
}

// notify_scheduler

/// Undo a quantum-expiry notify that could not be delivered.
///
/// `notify_scheduler` sets `NO_QUANTUM` (which makes `p` non-runnable) and, when
/// `was_dequeued`, removes `p` from its run queue before it builds the message.
/// If the send then fails, `p` would be left non-runnable with no message in
/// flight and nothing would ever reschedule it: the original stranding bug. Put
/// it back as "runnable with a fresh quantum" so it runs another slice and
/// retries the notify on its next expiry, the same degradation the
/// non-preemptible path takes.
///
/// `was_dequeued` is whether the caller actually removed `p` from the queue, so a
/// process that was already non-runnable is not linked a second time.
///
/// # Safety
///
/// `p` must point into the process table.
unsafe fn restore_after_failed_notify(p: *mut Proc, was_dequeued: bool) {
    unsafe {
        (*p)
            .p_rts_flags
            .fetch_and(!RtsFlags::NO_QUANTUM.bits(), Ordering::Relaxed);
        (*p).p_cpu_time_left = ms_2_cpu_time((*p).p_quantum_size_ms);
        if was_dequeued && (*p).is_runnable() {
            // `dequeue` unlinked it, so a plain tail enqueue links it exactly
            // once (a fresh slice, round-robin).
            enqueue(p);
        }
        reset_proc_accounting(p);
    }
}

/// Notify a process's user-space scheduler that it has run out of quantum.
///
/// Sets `RTS_NO_QUANTUM` (which dequeues the process) and sends a
/// `SCHEDULING_NO_QUANTUM` message to the scheduler. If the send cannot be
/// delivered, the process is restored to runnable with a fresh quantum rather
/// than being stranded (see [`restore_after_failed_notify`]).
///
/// # Safety
///
/// `p` must have a non-kernel scheduler.
pub unsafe fn notify_scheduler(p: *mut Proc) {
    unsafe {
        assert!(!(*p).kernel_scheduler());

        // Dequeue by setting RTS_NO_QUANTUM
        let rts_flag = RtsFlags::NO_QUANTUM;
        let old_flags = (*p).p_rts_flags.load(Ordering::Relaxed);
        (*p).p_rts_flags
            .store(old_flags | rts_flag.bits(), Ordering::Relaxed);
        let dequeued = old_flags == 0 && !(*p).is_runnable();
        if dequeued {
            dequeue(p);
        }

        // Build and send SCHEDULING_NO_QUANTUM message
        let mut msg = [0u8; crate::proc::MESSAGE_SIZE];
        // m_type at offset 4 (C: m_no_quantum.m_type = SCHEDULING_NO_QUANTUM)
        let mtype = arch_common::com::SCHEDULING_NO_QUANTUM as i32;
        msg[4..8].copy_from_slice(&mtype.to_ne_bytes());
        // m_source at offset 0 (C: m_no_quantum.m_source = p->p_endpoint)
        msg[0..4].copy_from_slice(&(*p).p_endpoint.to_ne_bytes());
        // The scheduler endpoint is at p->p_scheduler->p_endpoint
        let sched_ep = (*(*p).p_scheduler).p_endpoint;
        let result = crate::ipc::mini_send(p, sched_ep, msg.as_mut_ptr(), crate::ipc::FROM_KERNEL);
        // The send can fail even though `p_scheduler` points at SCHED: the
        // endpoint may be recycled or invalid (`EDEADSRCDST`), or the send can be
        // refused because it would close an IPC cycle (`ELOCKED`). C panics here
        // (`kernel/proc.c` notify_scheduler), but a failed notify must not crash
        // the kernel: `p` is currently non-runnable with no message in flight, so
        // restore it to run another slice and retry rather than strand it. A real
        // scheduler drains the queue, so the retry converges.
        if result != crate::ipc::OK {
            restore_after_failed_notify(p, dequeued);
            return;
        }

        // Reset accounting
        reset_proc_accounting(p);
    }
}

// proc_no_time

/// Handle quantum expiry for process `p`.
///
/// For preemptible processes with a user-space scheduler: notify the
/// scheduler. For non-preemptible processes: simply renew the quantum.
///
/// # Safety
///
/// `p` must point to a valid `Proc`.
pub unsafe fn proc_no_time(p: *mut Proc) {
    unsafe {
        let has_user_sched = !(*p).kernel_scheduler();
        let is_preemptible = if !(*p).p_priv.is_null() {
            (*(*p).p_priv)
                .s_flags
                .contains(crate::r#priv::PrivFlags::PREEMPTIBLE)
        } else {
            false
        };

        if has_user_sched && is_preemptible {
            notify_scheduler(p);
        } else {
            // Non-preemptible (kernel-scheduled): C only renews the
            // quantum (proc.c `proc_no_time` L1837) — the process keeps
            // running and "bypasses scheduling". Setting RTS_PREEMPTED
            // and dequeuing strands the process: pick_proc only walks
            // the run queue, so a dequeued process is never picked again
            // to clear the flag and re-enqueue — the queue drains and
            // the system deadlocks (observed: boot hangs at init's
            // execve with an empty run queue).
            (*p).p_cpu_time_left = ms_2_cpu_time((*p).p_quantum_size_ms);
        }
    }
}

// reset_proc_accounting

/// Clear all scheduling accounting fields for process `p`.
///
/// # Safety
///
/// `p` must point to a valid `Proc`.
pub unsafe fn reset_proc_accounting(p: *mut Proc) {
    unsafe {
        (*p).p_accounting.preempted = 0;
        (*p).p_accounting.ipc_sync = 0;
        (*p).p_accounting.ipc_async = 0;
        (*p).p_accounting.dequeues = 0;
        (*p).p_accounting.time_in_queue = 0;
        (*p).p_accounting.enter_queue = 0;
    }
}

// is_idle_proc

/// Check if `rp` is the idle process.
///
/// The idle process is identified by its endpoint value (`IDLE = -4`).
///
/// # Safety
///
/// `rp` must point to a valid `Proc`.
pub unsafe fn is_idle_proc(rp: *mut Proc) -> bool {
    unsafe { (*rp).p_endpoint == -4 }
}

// runqueues_ok — sanity checker

/// Run queue sanity check (3-pass validation).
///
/// Returns `true` if all queues are consistent:
/// 1. Head/tail pointers are consistent (both null or both non-null for empty).
/// 2. Tail is reachable from head by following `p_nextready`.
/// 3. All processes on queues are actually runnable.
///
/// # Safety
///
/// The run queue state must be accessible (not concurrently modified).
pub unsafe fn runqueues_ok() -> bool {
    unsafe {
        let head = run_q_head_array();
        let tail = run_q_tail_array();

        for q in 0..NR_SCHED_QUEUES {
            let h = (*head)[q];
            let t = (*tail)[q];

            // Pass 1: head and tail consistency
            if h.is_null() && !t.is_null() {
                return false;
            }
            if !h.is_null() && t.is_null() {
                return false;
            }
            if h.is_null() {
                continue;
            }

            // Pass 2: tail reachable from head. Bounded walk: a valid queue
            // holds at most NR_PROCS_TOTAL procs (one link per proc), so
            // visiting more distinct nodes than that means the queue contains
            // a cycle (self-loop, 2-cycle, or longer). Without this bound the
            // naive `while !walk.is_null()` would follow the cycle forever.
            let mut found_tail = false;
            let mut walk = h;
            let mut steps = 0usize;
            while !walk.is_null() {
                if steps >= NR_PROCS_TOTAL {
                    return false; // cycle — corrupt queue
                }
                if walk == t {
                    found_tail = true;
                }
                walk = (*walk).p_nextready;
                steps += 1;
            }
            if !found_tail {
                return false;
            }

            // Pass 3: all processes runnable (same cycle bound).
            let mut walk2 = h;
            let mut steps2 = 0usize;
            while !walk2.is_null() {
                if steps2 >= NR_PROCS_TOTAL {
                    return false;
                }
                if !(*walk2).is_runnable() {
                    return false;
                }
                walk2 = (*walk2).p_nextready;
                steps2 += 1;
            }
        }
        true
    }
}

// Utility: ms to CPU time conversion (placeholder)

/// Convert milliseconds to CPU time (TSC cycles).
/// This is a placeholder — real implementation uses TSC frequency.
fn ms_2_cpu_time(ms: u32) -> u64 {
    // Approximate: 1ms ≈ 2.5 million cycles at 2.5 GHz
    (ms as u64) * 2_500_000
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::proc_init;
    use core::sync::atomic::AtomicBool;

    /// Serialization lock for sched tests — all share static mut state
    /// (cpu locals, proc table) and cannot run concurrently.
    static SCHED_TEST_LOCK: AtomicBool = AtomicBool::new(false);

    /// Acquire the serialization lock.
    struct SchedTestLock;
    impl SchedTestLock {
        fn acquire() -> Self {
            while SCHED_TEST_LOCK
                .compare_exchange(
                    false,
                    true,
                    core::sync::atomic::Ordering::SeqCst,
                    core::sync::atomic::Ordering::SeqCst,
                )
                .is_err()
            {
                core::hint::spin_loop();
            }
            Self
        }
    }
    impl Drop for SchedTestLock {
        fn drop(&mut self) {
            SCHED_TEST_LOCK.store(false, core::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Helper: clear all run queues for test isolation.
    /// Must be called after init_cpulocals() (done by make_test_proc).
    unsafe fn clear_run_queues() {
        unsafe {
            crate::hal::init_cpulocals();
            // Clear every CPU's storage: a test that leaves a process on a
            // remote CPU must not leak it into the next test.
            for cpu in 0..crate::hal::max_cpus() {
                let head = run_q_head_array_for(cpu as u32);
                let tail = run_q_tail_array_for(cpu as u32);
                if head.is_null() || tail.is_null() {
                    continue;
                }
                for q in 0..NR_SCHED_QUEUES {
                    (*head)[q] = core::ptr::null_mut();
                    (*tail)[q] = core::ptr::null_mut();
                }
            }
        }
    }

    /// Helper: create a minimal process for testing
    unsafe fn make_test_proc(nr: i32, priority: i8) -> *mut Proc {
        unsafe {
            // Initialize cpulocals if not already done
            crate::hal::init_cpulocals();
            let rp = crate::table::proc_addr(nr);
            if !rp.is_null() {
                (*rp).p_rts_flags.store(0, Ordering::Relaxed); // runnable
                (*rp).p_nr = nr;
                (*rp).p_priority = priority;
                (*rp).p_cpu_time_left = 1000;
                (*rp).p_nextready = core::ptr::null_mut();
                (*rp).p_cpu = 0;
                (*rp).p_magic = PMAGIC;
            }
            rp
        }
    }

    /// Resolve a hint for a process that is not linked in a run queue.
    fn resolve_not_queued(
        requested: i32,
        current: u32,
        migratable: bool,
        cpus: u32,
        ready: &[u32],
    ) -> CpuPlacement {
        resolve_cpu_hint(requested, current, migratable, cpus, |c| ready.contains(&c), false)
    }

    #[test]
    fn test_cpu_hint_no_change() {
        assert_eq!(resolve_not_queued(-1, 0, true, 2, &[0, 1]), CpuPlacement::Keep);
    }

    #[test]
    fn test_cpu_hint_sets_a_blocked_process() {
        assert_eq!(resolve_not_queued(1, 0, true, 2, &[0, 1]), CpuPlacement::SetOnly(1));
    }

    #[test]
    fn test_cpu_hint_migrates_a_queued_process() {
        assert_eq!(
            resolve_cpu_hint(1, 0, true, 2, |c| c < 2, true),
            CpuPlacement::Migrate(1)
        );
    }

    #[test]
    fn test_cpu_hint_pins_a_non_migratable_process() {
        // System and boot processes may not leave the BSP.
        assert_eq!(resolve_not_queued(1, 0, false, 2, &[0, 1]), CpuPlacement::Keep);
        // Even if one were somehow off the BSP, a hint pulls it back.
        assert_eq!(resolve_not_queued(1, 1, false, 2, &[0, 1]), CpuPlacement::SetOnly(0));
    }

    #[test]
    fn test_cpu_hint_offline_cpu_falls_back_to_bsp() {
        // CPU 1 was discovered but is not ready: stay on the BSP.
        assert_eq!(resolve_not_queued(1, 0, true, 2, &[0]), CpuPlacement::Keep);
        // A process on CPU 1 that asks for an offline CPU comes back to 0.
        assert_eq!(resolve_not_queued(3, 1, true, 2, &[0, 1]), CpuPlacement::SetOnly(0));
    }

    #[test]
    fn test_cpu_hint_out_of_range_falls_back_to_bsp() {
        assert_eq!(resolve_not_queued(99, 0, true, 2, &[0, 1]), CpuPlacement::Keep);
        assert_eq!(resolve_not_queued(99, 1, true, 2, &[0, 1]), CpuPlacement::SetOnly(0));
    }

    #[test]
    fn test_apply_cpu_hint_moves_a_runnable_user_process() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            // Mark CPU 1 ready so the hint is accepted (the simulator has slots
            // for it but reports one online CPU until this is called).
            crate::smp::ap_mark_ready(1);

            let rp = make_test_proc(200, 5);
            // A user-like privilege: not SYS_PROC, so `is_migratable` allows it.
            let mut privs = crate::r#priv::Priv::default();
            (*rp).p_priv = &mut privs;
            enqueue(rp);
            assert_eq!((*rp).p_cpu, 0);

            apply_cpu_hint(rp, 1);
            assert_eq!((*rp).p_cpu, 1);

            // It is linked in CPU 1's queue and gone from CPU 0's.
            let q = (*rp).p_priority as usize;
            let in_queue = |cpu: u32| {
                let head = run_q_head_array_for(cpu);
                let mut cur = (*head)[q];
                while !cur.is_null() {
                    if cur == rp {
                        return true;
                    }
                    cur = (*cur).p_nextready;
                }
                false
            };
            assert!(in_queue(1));
            assert!(!in_queue(0));

            // Leave the tables as the next test expects them.
            remove_from_queue(rp);
            (*rp).p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            (*rp).p_priv = core::ptr::null_mut();
            let _ = crate::smp::smp_init_with(1, 0);
        }
    }

    #[test]
    fn test_apply_cpu_hint_leaves_a_boot_process_on_the_bsp() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            crate::smp::ap_mark_ready(1);

            let rp = make_test_proc(201, 5);
            // SYS_PROC, the flag `is_migratable` refuses to move.
            let mut privs = crate::r#priv::Priv::default();
            privs.s_flags = crate::r#priv::PrivFlags::SYS_PROC;
            (*rp).p_priv = &mut privs;
            enqueue(rp);

            apply_cpu_hint(rp, 1);
            assert_eq!((*rp).p_cpu, 0);

            remove_from_queue(rp);
            (*rp).p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            (*rp).p_priv = core::ptr::null_mut();
            let _ = crate::smp::smp_init_with(1, 0);
        }
    }

    #[test]
    fn test_enqueue_dequeue_single() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp = make_test_proc(0, 0);
            assert!(runqueues_ok());

            enqueue(rp);
            let head = run_q_head_array();
            assert_eq!((*head)[0], rp);
            assert!(runqueues_ok());

            (*rp)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            dequeue(rp);
            assert!((*head)[0].is_null());
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_enqueue_two_processes() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let rp1 = make_test_proc(1, 0);

            enqueue(rp0);
            enqueue(rp1);

            let head = run_q_head_array();
            assert_eq!((*head)[0], rp0);
            assert_eq!((*rp0).p_nextready, rp1);
            assert!((*rp1).p_nextready.is_null());
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_enqueue_head_inserts_at_front() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let _rp1 = make_test_proc(1, 0);

            enqueue(rp0);
            // Dequeue rp0 (mark non-runnable first, then make runnable and enqueue_head)
            (*rp0)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            dequeue(rp0);
            (*rp0).p_rts_flags.store(0, Ordering::Relaxed);
            (*rp0).p_cpu_time_left = 1000;
            enqueue_head(rp0);

            let head = run_q_head_array();
            assert_eq!((*head)[0], rp0);
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_pick_proc_priority_ordering() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp_low = make_test_proc(0, 10);
            let rp_high = make_test_proc(1, 0);

            enqueue(rp_low);
            enqueue(rp_high);

            let picked = pick_proc();
            assert!(picked.is_some());
            assert_eq!(picked.unwrap(), rp_high);

            (*rp_high)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            dequeue(rp_high);
            (*rp_low)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            dequeue(rp_low);
        }
    }

    #[test]
    fn test_pick_proc_empty_returns_none() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            assert!(pick_proc().is_none());
        }
    }

    #[test]
    fn test_dequeue_middle_of_queue() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let rp1 = make_test_proc(1, 0);
            let rp2 = make_test_proc(2, 0);

            enqueue(rp0);
            enqueue(rp1);
            enqueue(rp2);

            (*rp1)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            dequeue(rp1);

            let head = run_q_head_array();
            assert_eq!((*head)[0], rp0);
            assert_eq!((*rp0).p_nextready, rp2);
            assert!((*rp2).p_nextready.is_null());
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_remove_from_queue_head() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let rp1 = make_test_proc(1, 0);

            enqueue(rp0);
            enqueue(rp1);

            // Remove head (rp0) while still runnable
            remove_from_queue(rp0);

            let head = run_q_head_array();
            assert_eq!((*head)[0], rp1, "head should be rp1 after removing rp0");
            assert!((*rp1).p_nextready.is_null(), "rp1 should be tail");
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_remove_from_queue_middle() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let rp1 = make_test_proc(1, 0);
            let rp2 = make_test_proc(2, 0);

            enqueue(rp0);
            enqueue(rp1);
            enqueue(rp2);

            // Remove middle (rp1) while still runnable
            remove_from_queue(rp1);

            let head = run_q_head_array();
            assert_eq!((*head)[0], rp0);
            assert_eq!((*rp0).p_nextready, rp2);
            assert!((*rp2).p_nextready.is_null());
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_remove_from_queue_tail() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let rp1 = make_test_proc(1, 0);

            enqueue(rp0);
            enqueue(rp1);

            // Remove tail (rp1) while still runnable
            remove_from_queue(rp1);

            let head = run_q_head_array();
            assert_eq!((*head)[0], rp0);
            assert!((*rp0).p_nextready.is_null());
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_remove_from_queue_not_present() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let rp1 = make_test_proc(1, 0);

            enqueue(rp0);

            // Remove rp1 which is not in the queue — should not crash
            remove_from_queue(rp1);

            let head = run_q_head_array();
            assert_eq!((*head)[0], rp0);
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_enqueue_dequeue_balance() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let ps: [*mut Proc; 4] = [
                make_test_proc(0, 0),
                make_test_proc(1, 1),
                make_test_proc(2, 2),
                make_test_proc(3, 3),
            ];

            for &p in &ps {
                enqueue(p);
            }

            for &p in &ps {
                (*p).p_rts_flags
                    .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
                dequeue(p);
            }

            let head = run_q_head_array();
            for q in 0..NR_SCHED_QUEUES {
                assert!((*head)[q].is_null(), "Queue {} not empty", q);
            }
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_runqueues_ok_detects_corrupted() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            assert!(runqueues_ok());

            // Corrupt: set a tail without head
            let tail = run_q_tail_array();
            let dummy = make_test_proc(0, 0);
            (*tail)[0] = dummy;
            assert!(!runqueues_ok());

            // Clean up
            (*tail)[0] = core::ptr::null_mut();
        }
    }

    #[test]
    fn test_runqueues_ok_detects_two_cycle() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let rp1 = make_test_proc(1, 0);

            // Build a 2-cycle A→B→A (e.g. a double-enqueue). The walk must
            // terminate and report the queue corrupt instead of spinning.
            let head = run_q_head_array();
            let tail = run_q_tail_array();
            (*head)[0] = rp0;
            (*tail)[0] = rp1;
            (*rp0).p_nextready = rp1;
            (*rp1).p_nextready = rp0;
            assert!(!runqueues_ok());

            // Also verify a self-loop is caught by the same bound.
            (*head)[0] = rp0;
            (*tail)[0] = rp0;
            (*rp0).p_nextready = rp0;
            assert!(!runqueues_ok());

            // Clean up
            (*head)[0] = core::ptr::null_mut();
            (*tail)[0] = core::ptr::null_mut();
            (*rp0).p_nextready = core::ptr::null_mut();
            (*rp1).p_nextready = core::ptr::null_mut();
        }
    }

    #[test]
    fn test_reset_proc_accounting_clears() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            let rp = make_test_proc(0, 0);
            (*rp).p_accounting.dequeues = 5;
            (*rp).p_accounting.preempted = 3;
            (*rp).p_accounting.time_in_queue = 1000;

            reset_proc_accounting(rp);
            assert_eq!((*rp).p_accounting.dequeues, 0);
            assert_eq!((*rp).p_accounting.preempted, 0);
            assert_eq!((*rp).p_accounting.time_in_queue, 0);
        }
    }

    #[test]
    fn test_is_idle_proc() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            let idle_rp = crate::table::proc_addr(-4);
            assert!(!idle_rp.is_null());
            assert!(is_idle_proc(idle_rp));
        }
    }

    #[test]
    fn test_notify_scheduler_sends_message() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            let rp = make_test_proc(0, 0);
            let sched_rp = make_test_proc(1, 0);
            (*sched_rp).p_endpoint = crate::table::make_endpoint(0, 1);
            (*rp).p_scheduler = sched_rp;
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            (*sched_rp)
                .p_rts_flags
                .store(RtsFlags::RECEIVING.bits(), Ordering::Relaxed);
            (*sched_rp).p_getfrom_e = crate::system::NONE;

            notify_scheduler(rp);

            let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert!(
                rts & RtsFlags::NO_QUANTUM.bits() != 0,
                "RTS_NO_QUANTUM should be set"
            );
            assert_eq!((*rp).p_accounting.dequeues, 0);
        }
    }

    #[test]
    fn test_notify_scheduler_dequeues_runnable_proc() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp = make_test_proc(0, 0);
            let sched_rp = make_test_proc(1, 0);
            (*sched_rp).p_endpoint = crate::table::make_endpoint(0, 1);
            (*rp).p_scheduler = sched_rp;
            (*rp).p_rts_flags.store(0, Ordering::Relaxed);
            (*sched_rp)
                .p_rts_flags
                .store(RtsFlags::RECEIVING.bits(), Ordering::Relaxed);
            (*sched_rp).p_getfrom_e = crate::system::NONE;

            // The running proc is linked in its queue; quantum expiry must
            // dequeue it (old_flags == 0 && !is_runnable() after NO_QUANTUM).
            enqueue(rp);
            assert_eq!(pick_proc(), Some(rp));

            notify_scheduler(rp);

            let rts = (*rp).p_rts_flags.load(Ordering::Relaxed);
            assert!(
                rts & RtsFlags::NO_QUANTUM.bits() != 0,
                "RTS_NO_QUANTUM should be set"
            );
            // The proc must be gone from the queue (the woken scheduler is
            // now the only entry).
            let head = run_q_head_array();
            assert_ne!((*head)[0], rp, "preempted proc must be dequeued");
            let mut cur = (*head)[0];
            while !cur.is_null() {
                assert_ne!(cur, rp, "preempted proc must not be linked");
                cur = (*cur).p_nextready;
            }
            assert!(runqueues_ok());
        }
    }

    #[test]
    fn test_notify_scheduler_failure_restores_runnable() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp = make_test_proc(0, 0);
            (*rp).p_quantum_size_ms = 100;

            // The running proc is linked; a failed notify must put it back so it
            // can run another slice, not strand it non-runnable. Reproduce the
            // pre-send state notify_scheduler leaves on the failure branch:
            // NO_QUANTUM set and the proc dequeued.
            enqueue(rp);
            (*rp)
                .p_rts_flags
                .store(RtsFlags::NO_QUANTUM.bits(), Ordering::Relaxed);
            dequeue(rp);
            (*rp).p_cpu_time_left = 0;
            assert!(pick_proc().is_none(), "the stranded proc must not be runnable");

            restore_after_failed_notify(rp, true);

            assert_eq!(
                (*rp).p_rts_flags.load(Ordering::Relaxed),
                0,
                "a failed notify must clear NO_QUANTUM"
            );
            assert_eq!(
                (*rp).p_cpu_time_left,
                ms_2_cpu_time(100),
                "a failed notify must renew the quantum"
            );
            assert_eq!(pick_proc(), Some(rp), "the proc must be re-enqueued");
            assert!(runqueues_ok());

            // Clean up.
            (*rp)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            dequeue(rp);
        }
    }

    #[test]
    fn test_preempted_re_enqueue_no_double_link() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();
            let rp0 = make_test_proc(0, 0);
            let rp1 = make_test_proc(1, 0);
            enqueue(rp0);
            enqueue(rp1);

            // Stale state: rp1 is linked AND has PREEMPTED set (e.g. it was
            // re-enqueued by SYS_SCHEDULE between the PREEMPTED marking and
            // the syscall return). pick_proc does not dequeue, so the
            // syscall-return PREEMPTED handling must remove_from_queue before
            // enqueue — a plain enqueue would link rp1 a second time.
            (*rp1)
                .p_rts_flags
                .store(RtsFlags::PREEMPTED.bits(), Ordering::Relaxed);
            remove_from_queue(rp1);
            (*rp1).p_rts_flags.store(0, Ordering::Relaxed);
            enqueue(rp1);

            // Queue must be consistent and hold each proc exactly once.
            assert!(runqueues_ok());
            let head = run_q_head_array();
            assert!(!(*head)[0].is_null());
            let mut count = 0usize;
            let mut cur = (*head)[0];
            while !cur.is_null() {
                count += 1;
                cur = (*cur).p_nextready;
            }
            assert_eq!(count, 2, "each proc linked exactly once");
        }
    }

    #[test]
    fn test_enqueue_honours_p_cpu() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();

            let rp = make_test_proc(0, 5);
            assert!(!rp.is_null(), "proc_addr(0) must return a proc");
            let q = 5usize;

            // Route this process to CPU 1 while the test itself runs on CPU 0.
            (*rp).p_cpu = 1;

            enqueue(rp);

            let head0 = crate::hal::sched_run_q_head_cpu(0) as *mut RunQArray;
            let head1 = crate::hal::sched_run_q_head_cpu(1) as *mut RunQArray;
            assert!(!head0.is_null(), "hal returned a null run-q head for CPU 0");
            assert!(!head1.is_null(), "hal returned a null run-q head for CPU 1");

            assert!(
                (*head0)[q].is_null(),
                "CPU 0's queue must stay empty when p_cpu is 1"
            );
            assert_eq!(
                (*head1)[q], rp,
                "enqueue must place the process on CPU 1's queue"
            );

            // The only runnable process sits on CPU 1, so this CPU (0) has
            // nothing to run.
            assert!(pick_proc().is_none());

            // dequeue routes by `p_cpu`, not the calling CPU.
            (*rp)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            dequeue(rp);
            assert!(
                (*head1)[q].is_null(),
                "dequeue must remove the process from CPU 1's queue"
            );

            // Leave no state behind for the next test.
            (*rp).p_cpu = 0;
            (*rp).p_nextready = core::ptr::null_mut();
        }
    }

    #[test]
    fn test_steal_proc_moves_user_work_to_idle_cpu() {
        unsafe {
            let _lock = SchedTestLock::acquire();
            proc_init();
            clear_run_queues();

            let saved_ncpus = crate::smp::NCPUS.load(Ordering::Relaxed);
            crate::smp::NCPUS.store(2, Ordering::Relaxed);
            crate::smp::ap_mark_ready(1);
            enable_placement();

            let a = make_test_proc(25, 5);
            let b = make_test_proc(26, 5);
            assert!(!a.is_null() && !b.is_null());
            let user_priv = crate::r#priv::priv_addr(crate::r#priv::USER_PRIV_ID) as *const _
                as *mut crate::r#priv::Priv;
            (*a).p_priv = user_priv;
            (*b).p_priv = user_priv;
            (*a).p_cpu = 1;
            (*b).p_cpu = 1;
            enqueue(a);
            enqueue(b);

            let stolen = steal_proc();
            assert!(stolen.is_some(), "steal_proc must take spare user work");
            let s = stolen.unwrap();
            assert_eq!((*s).p_cpu, 0, "the stolen process now belongs to CPU 0");

            // It moved to CPU 0's queue and exactly one process remains on CPU 1.
            let head0 = run_q_head_array_for(0);
            let mut found = false;
            let mut rp = (*head0)[5];
            while !rp.is_null() {
                if rp == s {
                    found = true;
                }
                rp = (*rp).p_nextready;
            }
            assert!(found, "stolen process must be linked on CPU 0");

            let head1 = run_q_head_array_for(1);
            let mut remaining = 0;
            let mut rp = (*head1)[5];
            while !rp.is_null() {
                remaining += 1;
                rp = (*rp).p_nextready;
            }
            assert_eq!(remaining, 1, "the other process stays on CPU 1");

            // Leave no state behind for the next test.
            (*a).p_cpu = 0;
            (*b).p_cpu = 0;
            (*a).p_nextready = core::ptr::null_mut();
            (*b).p_nextready = core::ptr::null_mut();
            (*a)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            (*b)
                .p_rts_flags
                .store(RtsFlags::SLOT_FREE.bits(), Ordering::Relaxed);
            clear_run_queues();
            crate::smp::NCPUS.store(saved_ncpus, Ordering::Relaxed);
        }
    }
}
