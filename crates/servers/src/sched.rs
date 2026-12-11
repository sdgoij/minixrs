//! SCHED server — process scheduler and priority management.
//!
//! Ported from `.refs/minix-3.3.0/minix/servers/sched/`
//!
//! The SCHED server manages scheduling parameters for user processes:
//! priority queues, time slice enforcement, CPU affinity, and periodic
//! queue rebalancing.

#![allow(dead_code, unexpected_cfgs, clippy::missing_safety_doc)]
//!
//! # Message handling
//!
//! | Message type | Handler | Source |
//! |---|---|---|
//! | `SCHEDULING_START` / `SCHEDULING_INHERIT` | `do_start_scheduling` | PM |
//! | `SCHEDULING_STOP` | `do_stop_scheduling` | PM |
//! | `SCHEDULING_SET_NICE` | `do_nice` | PM |
//! | `SCHEDULING_NO_QUANTUM` | `do_noquantum` | Kernel |
//!
//! The IPC message loop is deferred (Phase 12 — SEF/server framework).
//! All scheduling logic is fully implemented and tested.

use core::sync::atomic::{AtomicU32, Ordering};

// Constants

/// Number of process slots.
pub const NR_PROCS: usize = 256; // matches kernel NR_PROCS

/// Number of scheduling queues.
pub const NR_SCHED_QUEUES: usize = 16;

/// Default user time slice in ticks.
pub const DEFAULT_USER_TIME_SLICE: u32 = 200;

/// User queue base priority.
pub const USER_Q: u32 = 5;

/// Minimum user queue priority.
pub const MIN_USER_Q: u32 = 7;

/// Balance interval in seconds.
pub const BALANCE_TIMEOUT: u32 = 5;

/// Maximum number of CPUs.
pub const CONFIG_MAX_CPUS: usize = 8;

const SCHEDULE_CHANGE_PRIO: u32 = 0x1;
const SCHEDULE_CHANGE_QUANTUM: u32 = 0x2;
const SCHEDULE_CHANGE_CPU: u32 = 0x4;
const SCHEDULE_CHANGE_ALL: u32 =
    SCHEDULE_CHANGE_PRIO | SCHEDULE_CHANGE_QUANTUM | SCHEDULE_CHANGE_CPU;

const OK: i32 = 0;
const EPERM: i32 = -1;
const EINVAL: i32 = -22;
const EBADEPT: i32 = -66;
const EDEADEPT: i32 = -67;
const ENOSYS: i32 = -71;

// Message types (from com.h).
// NOTE: these match arch_common::com values: SCHEDULING_BASE = 0xF00
const SCHEDULING_NO_QUANTUM: i32 = 0xF01;
pub const SCHEDULING_START: i32 = 0xF02;
pub const SCHEDULING_STOP: i32 = 0xF03;
const SCHEDULING_SET_NICE: i32 = 0xF04;
pub const SCHEDULING_INHERIT: i32 = 0xF05;
const SCHEDULING_NO_QUANTUM_NONBLOCK: i32 = 0xF06;
/// Diagnostic placement query (this port only): the caller asks SCHED which CPU
/// `pick_cpu` recorded for a given endpoint. See `arch_common::com::SCHEDULING_QUERY`.
pub const SCHEDULING_QUERY: i32 = arch_common::com::SCHEDULING_QUERY as i32;

// Types

/// Per-process scheduling information.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct SchedProc {
    pub endpoint: i32,
    pub parent: i32,
    pub flags: u32,
    pub max_priority: u32,
    pub priority: u32,
    pub time_slice: u32,
    pub cpu: u32,
    pub cpu_mask: [u64; CONFIG_MAX_CPUS.div_ceil(64)],
}

impl Default for SchedProc {
    fn default() -> Self {
        Self {
            endpoint: 0,
            parent: 0,
            flags: 0,
            max_priority: 0,
            priority: 0,
            time_slice: 0,
            cpu: 0,
            cpu_mask: [0u64; CONFIG_MAX_CPUS.div_ceil(64)],
        }
    }
}

impl SchedProc {
    const fn zeroed() -> Self {
        Self {
            endpoint: 0,
            parent: 0,
            flags: 0,
            max_priority: 0,
            priority: 0,
            time_slice: 0,
            cpu: 0,
            cpu_mask: [0u64; CONFIG_MAX_CPUS.div_ceil(64)],
        }
    }
}

/// Flag values for SchedProc.flags.
pub const IN_USE: u32 = 0x0001;

// Static state

use core::cell::UnsafeCell;

struct SchedTableRaw(UnsafeCell<[SchedProc; NR_PROCS]>);
unsafe impl Sync for SchedTableRaw {}
impl SchedTableRaw {
    const fn new() -> Self {
        Self(UnsafeCell::new([const { SchedProc::zeroed() }; NR_PROCS]))
    }
    fn as_ptr(&self) -> *mut SchedProc {
        self.0.get() as *mut SchedProc
    }
}

static SCHED_PROC: SchedTableRaw = SchedTableRaw::new();

/// CPUs the kernel reported as started, queried once. 0 means "not asked yet".
///
/// `pick_cpu` must not iterate `CONFIG_MAX_CPUS` slots as if they were all
/// real: on a two-CPU boot the rest are offline, and the kernel rejects a
/// placement there. The count comes from `GET_MACHINE` (the same field
/// `/proc/cpuinfo` renders) and is only a bound, not a guarantee: the kernel
/// still validates each chosen CPU with `cpu_is_ready` and falls back to the
/// BSP, so a discovered-but-failed AP cannot host a process.
static CPU_COUNT: AtomicU32 = AtomicU32::new(0);

/// Balance timeout in ticks.
static BALANCE_TIMEOUT_TICKS: AtomicU32 = AtomicU32::new(0);

// Helpers

/// Check if a process endpoint is valid and its slot is in use.
pub unsafe fn sched_isokendpt(endpoint: i32) -> Result<usize, i32> {
    let proc_nr = _endpoint_p(endpoint);
    if proc_nr < 0 || proc_nr as usize >= NR_PROCS {
        return Err(EBADEPT);
    }
    let proc_nr = proc_nr as usize;
    let base = SCHED_PROC.as_ptr();
    let rmp = unsafe { &*base.add(proc_nr) };
    if rmp.endpoint != endpoint {
        return Err(EDEADEPT);
    }
    if rmp.flags & IN_USE == 0 {
        return Err(EDEADEPT);
    }
    Ok(proc_nr)
}

/// Check if a process endpoint is valid and its slot is empty.
pub unsafe fn sched_isemtyendpt(endpoint: i32) -> Result<usize, i32> {
    let proc_nr = _endpoint_p(endpoint);
    if proc_nr < 0 || proc_nr as usize >= NR_PROCS {
        return Err(EBADEPT);
    }
    let proc_nr = proc_nr as usize;
    let base = SCHED_PROC.as_ptr();
    let rmp = unsafe { &*base.add(proc_nr) };
    if rmp.flags & IN_USE != 0 {
        return Err(EDEADEPT);
    }
    Ok(proc_nr)
}

/// Extract process number from an endpoint.
fn _endpoint_p(endpoint: i32) -> i32 {
    endpoint & 0x7FFF
}

/// Check if a message source is allowed (PM or RS only).
pub fn accept_message(source: i32) -> bool {
    source == arch_common::com::PM_PROC_NR || source == arch_common::com::RS_PROC_NR
}

/// Returns true if the process is a system process (parent is RS).
fn is_system_proc(rmp: &SchedProc) -> bool {
    rmp.parent == arch_common::com::RS_PROC_NR
}

// Scheduling operations

/// Handle a process running out of quantum: reschedule it.
///
/// C's default policy lowers `priority` by one each time a process exhausts its
/// quantum and relies on `balance_queues` (a CLOCK timer every `BALANCE_TIMEOUT`
/// seconds) to pull it back up. This port cannot use that policy: every server
/// here runs at the same queue as init and its children (`SRV_Q == USER_Q`), and
/// the console pump wakes the tty server every couple of ticks, so a user
/// process demoted below the servers is repeatedly preempted by a server that is
/// always ready and starves (measured: aarch64 `coreutils-minix` hung
/// intermittently under full ownership while demoting, and passed 4/4 with the
/// demotion removed). Keeping the process at its `max_priority` gives fair
/// round-robin among equal-priority user processes without that starvation. A
/// process that has not yet been balanced up (`priority > max_priority`) is also
/// restored here, so a stale demotion from an earlier `do_nice` cannot linger.
pub unsafe fn do_noquantum(source: i32) -> Result<(), i32> {
    let proc_nr = unsafe { sched_isokendpt(source)? };
    let base = SCHED_PROC.as_ptr();
    let rmp = unsafe { &mut *base.add(proc_nr) };

    // Restore any demotion left over from a previous policy so the process
    // stays at its max priority; a quantum expiry is then a plain round-robin
    // reschedule at that priority (see the doc comment for why this port does
    // not demote).
    rmp.priority = rmp.max_priority.min(NR_SCHED_QUEUES as u32 - 1);

    unsafe { schedule_process_local(rmp) }
}

/// The priority and time slice a forked child inherits.
///
/// A parent this server tracks hands down its own values. A parent it has never been told about
/// gets the defaults PM carries in the `SCHEDULING_INHERIT` message: C's rule for a parent a
/// scheduler cannot know is to use init's settings, and those are exactly what PM asks for here.
/// C's `sched_start_user` guarantees a non-PRIV parent is one SCHED tracks, so an unknown one is
/// a PM bug there. This port has one reachable exception: the wasm loader creates a user process
/// without PM forking it (`minix_proc_spawn_user`), and by the time that process forks, init may
/// have exited and been stopped here too. Failing the fork would make `fork()` unusable from such
/// a process, which is why the defaults are used instead.
fn inherited_schedule(parent: i32, max_priority: u32, quantum: u32) -> (u32, u32) {
    match unsafe { sched_isokendpt(parent) } {
        Ok(parent_nr) => {
            let parent_rmp = unsafe { sched_proc(parent_nr) };
            (parent_rmp.priority, parent_rmp.time_slice)
        }
        Err(_) => (max_priority, quantum),
    }
}

/// Start scheduling a process (SCHEDULING_START or SCHEDULING_INHERIT).
pub unsafe fn do_start_scheduling(
    msg_type: i32,
    endpoint: i32,
    parent: i32,
    max_priority: u32,
    quantum: u32,
    source: i32,
) -> Result<i32, i32> {
    if !accept_message(source) {
        return Err(EPERM);
    }

    // Resolve the endpoint to a slot. A fresh process gets an empty slot. Until
    // SCHEDULING_STOP exists (milestone 4), a slot can still be marked IN_USE by
    // a process that has exited; the kernel gives a reused slot a fresh
    // generation, so an IN_USE slot with a different endpoint is stale. Take it
    // over rather than leaking the new child's slot.
    let proc_nr = match unsafe { sched_isemtyendpt(endpoint) } {
        Ok(n) => n,
        Err(e) if e == EDEADEPT && msg_type == SCHEDULING_INHERIT => {
            let n = _endpoint_p(endpoint);
            if n < 0 || n as usize >= NR_PROCS {
                return Err(EBADEPT);
            }
            n as usize
        }
        Err(e) => return Err(e),
    };
    let base = SCHED_PROC.as_ptr();
    let rmp = unsafe { &mut *base.add(proc_nr) };

    // Clear any stale IN_USE before pick_cpu so its load scan does not count the
    // dead process on its old CPU; every field is repopulated below.
    rmp.flags = 0;

    // Populate process slot.
    rmp.endpoint = endpoint;
    rmp.parent = parent;
    rmp.max_priority = max_priority;

    if rmp.max_priority >= NR_SCHED_QUEUES as u32 {
        return Err(EINVAL);
    }

    if rmp.endpoint == rmp.parent {
        // Special case for init (first process, parent of itself).
        rmp.priority = USER_Q;
        rmp.time_slice = DEFAULT_USER_TIME_SLICE;
        rmp.cpu = 0;
    }

    match msg_type {
        t if t == SCHEDULING_START => {
            // System processes get explicit priority/quantum.
            rmp.priority = rmp.max_priority;
            rmp.time_slice = quantum;
        }
        t if t == SCHEDULING_INHERIT => {
            let (priority, time_slice) = inherited_schedule(parent, rmp.max_priority, quantum);
            rmp.priority = priority;
            rmp.time_slice = time_slice;
        }
        _ => return Err(EINVAL),
    }

    // Choose the CPU before marking the slot in use so the scan behind
    // `pick_cpu` does not count this process as load on the BSP. A system
    // process (or init) is allowed only the BSP; a user process may use any
    // started CPU, and the kernel validates the result.
    rmp.cpu_mask = allowed_mask(rmp, cpu_count());
    pick_cpu(rmp);
    rmp.flags = IN_USE;

    // Schedule the process.
    unsafe { schedule_process(rmp, SCHEDULE_CHANGE_ALL)? };

    Ok(OK)
}

/// Report the CPU `pick_cpu` recorded for `endpoint`.
///
/// Only PM/RS may ask (the same sources that drive scheduling); a user process
/// reaches this through `PM_GETEPINFO` on itself, since the kernel's call policy
/// does not let a user call SCHED directly. The value is SCHED's own placement
/// (from `SCHEDULING_START` or `SCHEDULING_INHERIT`), not the kernel's current
/// `p_cpu`, which pull-steal may have changed since. This is the diagnostic
/// `diag placehint` reads.
pub unsafe fn do_query(endpoint: i32, source: i32) -> Result<u32, i32> {
    if !accept_message(source) {
        return Err(EPERM);
    }
    let proc_nr = unsafe { sched_isokendpt(endpoint)? };
    let base = SCHED_PROC.as_ptr();
    let rmp = unsafe { &*base.add(proc_nr) };
    Ok(rmp.cpu)
}

/// The SCHED server's own process number, which is also its boot endpoint.
pub const SCHED_PROC_NR: i32 = arch_common::com::SCHED_PROC_NR;

/// Stop scheduling a process.
pub unsafe fn do_stop_scheduling(endpoint: i32, source: i32) -> Result<(), i32> {
    if !accept_message(source) {
        return Err(EPERM);
    }

    let proc_nr = unsafe { sched_isokendpt(endpoint)? };
    let base = SCHED_PROC.as_ptr();
    let rmp = unsafe { &mut *base.add(proc_nr) };

    rmp.flags = 0;
    Ok(())
}

/// Change the nice value (priority) of a process.
pub unsafe fn do_nice(endpoint: i32, new_priority: u32, source: i32) -> Result<(), i32> {
    if !accept_message(source) {
        return Err(EPERM);
    }

    let proc_nr = unsafe { sched_isokendpt(endpoint)? };
    let base = SCHED_PROC.as_ptr();
    let rmp = unsafe { &mut *base.add(proc_nr) };

    if new_priority >= NR_SCHED_QUEUES as u32 {
        return Err(EINVAL);
    }

    let old_q = rmp.priority;
    let old_max_q = rmp.max_priority;

    rmp.max_priority = new_priority;
    rmp.priority = new_priority;

    if let Err(e) = unsafe { schedule_process_local(rmp) } {
        // Rollback.
        rmp.priority = old_q;
        rmp.max_priority = old_max_q;
        return Err(e);
    }

    Ok(())
}

/// Initialize scheduling — called once during startup.
pub fn init_scheduling(hz: u32) {
    BALANCE_TIMEOUT_TICKS.store(BALANCE_TIMEOUT * hz, Ordering::Relaxed);
}

// Internal scheduling helpers

/// The CPUs the kernel started, queried from `GET_MACHINE` once.
///
/// A count of 1 is the safe answer when the kernel cannot be asked (host
/// tests) or the machine is uniprocessor.
fn cpu_count() -> u32 {
    let cached = CPU_COUNT.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let count = minix_rt::sys_getmachine_processor_count()
        .unwrap_or(1)
        .clamp(1, CONFIG_MAX_CPUS as u32);
    CPU_COUNT.store(count, Ordering::Relaxed);
    count
}

/// Per-CPU counts of the processes SCHED owns, computed from the table.
///
/// The table is small and `pick_cpu` runs only when scheduling starts, so a
/// scan is cheaper than keeping a counter in step with every path that frees a
/// slot (`do_stop_scheduling`, and a slot reused after a process exits). The
/// entry being scheduled is not yet marked `IN_USE`, so it is not counted as
/// load on its own CPU.
fn cpu_loads() -> [u32; CONFIG_MAX_CPUS] {
    let mut loads = [0u32; CONFIG_MAX_CPUS];
    let base = SCHED_PROC.as_ptr();
    for i in 0..NR_PROCS {
        let rmp = unsafe { &*base.add(i) };
        if rmp.flags & IN_USE != 0
            && let Some(slot) = loads.get_mut(rmp.cpu as usize)
        {
            *slot += 1;
        }
    }
    loads
}

/// The CPUs `rmp` may be placed on.
///
/// A system process and init are pinned to the BSP; anything else may run on
/// any CPU the kernel started. A mask with no bit set makes `pick_cpu_with`
/// fall back to the BSP.
fn allowed_mask(rmp: &SchedProc, ncpus: u32) -> [u64; CONFIG_MAX_CPUS.div_ceil(64)] {
    let mut mask = [0u64; CONFIG_MAX_CPUS.div_ceil(64)];
    if is_system_proc(rmp) || rmp.endpoint == rmp.parent {
        mask[0] = 1;
        return mask;
    }
    for cpu in 0..ncpus.min(CONFIG_MAX_CPUS as u32) {
        mask[(cpu / 64) as usize] |= 1u64 << (cpu % 64);
    }
    mask
}

/// Pick the CPU for `rmp` from the per-CPU `loads` (the pure policy).
///
/// Returns the least-loaded CPU that `rmp`'s `cpu_mask` allows and `ncpus`
/// bounds. Ties go to the lowest-numbered CPU, so the BSP is preferred when
/// nothing else is loaded. A system process, a uniprocessor, or a mask with no
/// allowed CPU falls back to the BSP (0).
fn pick_cpu_with(rmp: &SchedProc, loads: &[u32; CONFIG_MAX_CPUS], ncpus: u32) -> u32 {
    if ncpus <= 1 || is_system_proc(rmp) {
        return 0;
    }
    let mut best: Option<(u32, u32)> = None;
    for cpu in 0..ncpus.min(CONFIG_MAX_CPUS as u32) {
        if rmp.cpu_mask[(cpu / 64) as usize] & (1u64 << (cpu % 64)) == 0 {
            continue;
        }
        let load = loads[cpu as usize];
        if best.is_none_or(|(_, best_load)| load < best_load) {
            best = Some((cpu, load));
        }
    }
    best.map_or(0, |(cpu, _)| cpu)
}

/// Pick the best CPU for a process and store it in `rmp.cpu`.
fn pick_cpu(rmp: &mut SchedProc) {
    let loads = cpu_loads();
    rmp.cpu = pick_cpu_with(rmp, &loads, cpu_count());
}

/// Schedule a process with the kernel (update priority/quantum/CPU).
unsafe fn schedule_process(rmp: &SchedProc, flags: u32) -> Result<(), i32> {
    let new_prio = if flags & SCHEDULE_CHANGE_PRIO != 0 {
        rmp.priority as i32
    } else {
        -1i32
    };

    let new_quantum = if flags & SCHEDULE_CHANGE_QUANTUM != 0 {
        rmp.time_slice as i32
    } else {
        -1i32
    };

    let new_cpu = if flags & SCHEDULE_CHANGE_CPU != 0 {
        rmp.cpu as i32
    } else {
        -1i32
    };

    // Take over scheduling the process (p_scheduler = SCHED), then apply the
    // parameters. C splits this: `do_start_scheduling` calls sys_schedctl once
    // and `schedule_process` only calls sys_schedule. Doing both here is
    // idempotent (SYS_SCHEDCTL with flags 0 only writes p_scheduler) and also
    // covers the do_noquantum/do_nice reschedules. With p_scheduler set,
    // `proc_no_time` notifies SCHED on a quantum expiry; the kernel defers that
    // notify to the trap-exit boundary so it cannot collide with the process's
    // own IPC (see `kernel::clock::context_stop`).
    let ctl_r = sys_schedctl(rmp.endpoint, 0, 0, 0);
    if ctl_r != 0 {
        return Err(ctl_r);
    }

    let schedule_r = sys_schedule(rmp.endpoint, new_prio, new_quantum, new_cpu);
    if schedule_r != 0 {
        return Err(schedule_r);
    }
    Ok(())
}

/// Invoke SYS_SCHEDCTL (kernel call 54) to register this process as the
/// scheduler for the target. Sets p->p_scheduler = caller on the kernel
/// Proc struct, which enables do_schedule_handler's caller check.
/// Matching C: do_schedctl.c lines 41-42.
fn sys_schedctl(endpoint: i32, priority: i32, quantum: i32, cpu: i32) -> i32 {
    let mut msg = [0u8; 64];
    // Message layout matching do_schedctl_handler offsets.
    // NOTE: kernel_call overwrites msg[0..8] with call_nr + src_ep,
    // so all payload fields MUST be placed at offset 8+.
    // flags = 0 means caller becomes the scheduler
    msg[8..12].copy_from_slice(&0i32.to_le_bytes()); // flags = 0 (caller = sched), at SCHEDCTL_FLAGS_OFF=8
    msg[12..16].copy_from_slice(&endpoint.to_le_bytes()); // SCHEDCTL_ENDPT_OFF=12
    msg[16..20].copy_from_slice(&priority.to_le_bytes()); // SCHEDCTL_PRIORITY_OFF=16
    msg[20..24].copy_from_slice(&quantum.to_le_bytes()); // SCHEDCTL_QUANTUM_OFF=20
    msg[24..28].copy_from_slice(&cpu.to_le_bytes()); // SCHEDCTL_CPU_OFF=24
    minix_rt::kernel_call(54, &mut msg)
}

/// Invoke SYS_SCHEDULE (kernel call 3) to update a process's scheduling
/// parameters in the kernel. Clears RTS_NO_QUANTUM and re-enqueues.
fn sys_schedule(endpoint: i32, priority: i32, quantum: i32, cpu: i32) -> i32 {
    let mut msg = [0u8; 64];
    // Message layout matching do_schedule_handler offsets:
    //   [8..12] = endpoint (SCHEDULE_ENDPT_OFF)
    //   [12..16] = quantum (SCHEDULE_QUANTUM_OFF)
    //   [16..20] = priority (SCHEDULE_PRIORITY_OFF)
    //   [20..24] = cpu (SCHEDULE_CPU_OFF)
    msg[8..12].copy_from_slice(&endpoint.to_le_bytes());
    msg[12..16].copy_from_slice(&quantum.to_le_bytes());
    msg[16..20].copy_from_slice(&priority.to_le_bytes());
    msg[20..24].copy_from_slice(&cpu.to_le_bytes());
    minix_rt::kernel_call(3, &mut msg)
}

/// Shortcut for local priority+quantum changes.
unsafe fn schedule_process_local(rmp: &SchedProc) -> Result<(), i32> {
    unsafe { schedule_process(rmp, SCHEDULE_CHANGE_PRIO | SCHEDULE_CHANGE_QUANTUM) }
}

/// Rebalance scheduling queues — restore priorities that were lowered
/// by do_noquantum back toward their max_priority.
pub unsafe fn balance_queues() {
    let base = SCHED_PROC.as_ptr();
    for i in 0..NR_PROCS {
        let rmp = unsafe { &mut *base.add(i) };
        if rmp.flags & IN_USE != 0 && rmp.priority > rmp.max_priority {
            rmp.priority -= 1; // increase priority
            let _ = unsafe { schedule_process_local(rmp) };
        }
    }
}

/// Get a mutable reference to a SchedProc entry.
///
/// # Safety
///
/// Caller must ensure exclusive access.
pub unsafe fn sched_proc_mut(proc_nr: usize) -> &'static mut SchedProc {
    unsafe { &mut *SCHED_PROC.as_ptr().add(proc_nr) }
}

/// Get a shared reference to a SchedProc entry.
///
/// # Safety
///
/// Caller must ensure no concurrent mutable access.
pub unsafe fn sched_proc(proc_nr: usize) -> &'static SchedProc {
    unsafe { &*SCHED_PROC.as_ptr().add(proc_nr) }
}

// Server main loop (stub — see Phase 12 wiring)

/// SCHED server main loop.
///
/// Receives messages from PM/RS/kernel and dispatches scheduling requests.
/// On host builds (testing), this is a no-op — the scheduling logic is
/// exercised through unit tests directly.
pub fn sched_server_main() {
    #[cfg(target_os = "minix")]
    {
        // Syscall numbers for IPC.
        const RECEIVE_CALL: u64 = 47;
        const SEND_CALL: u64 = 46;
        const ANY: i32 = 0x0000ffff;

        // Notification message type (matching C MINIX NOTIFY_MESSAGE = 0x1000).
        const NOTIFY_MTYPE: i32 = arch_common::com::NOTIFY_MESSAGE as i32;

        loop {
            let mut msg = arch_common::ipc::Message {
                m_source: 0,
                m_type: 0,
                m_payload: unsafe { core::mem::zeroed() },
            };

            // Receive a message from any sender.
            // syscall2(RECEIVE_CALL=47, src=ANY, msg_ptr) → sender endpoint
            let src = unsafe {
                minix_rt::syscall2(
                    RECEIVE_CALL,
                    ANY as u64,
                    &mut msg as *mut arch_common::ipc::Message as u64,
                )
            };
            if src < 0 {
                continue;
            }
            let src_ep = src as i32;

            // Handle notifications (m_type == NOTIFY_MESSAGE = -10).
            // Just continue without replying — the kernel does not expect one.
            if msg.m_type == NOTIFY_MTYPE {
                continue;
            }

            // Dispatch the scheduling call.
            let status = match msg.m_type {
                SCHEDULING_NO_QUANTUM => {
                    // Kernel sends this — the source IS the endpoint of
                    // the process that ran out of quantum. C's SCHED does the
                    // work and `continue`s without replying (`is_ipc_notify` /
                    // IPC_FLG_MSG_FROM_KERNEL branch in servers/sched/main.c).
                    // A reply here would be a spurious message delivered into a
                    // process that may be blocked in `receive(ANY)`; the sender
                    // is never waiting for one, so do not send it. A failed
                    // do_noquantum is a slot-table inconsistency, not a reason
                    // to deliver a message the target did not ask for.
                    match unsafe { do_noquantum(src_ep) } {
                        Ok(()) => {}
                        Err(_e) => {
                            // SCHED has no slot for the endpoint, which should
                            // not happen for a started process. C prints a
                            // warning and continues; there is no reply to send.
                        }
                    }
                    continue;
                }
                SCHEDULING_START | SCHEDULING_INHERIT => {
                    match unsafe {
                        do_start_scheduling(
                            msg.m_type,
                            msg.m_payload.m2.m2i1,
                            msg.m_payload.m2.m2i2,
                            msg.m_payload.m2.m2i3 as u32,
                            msg.m_payload.m2.m2l1 as u32,
                            src_ep,
                        )
                    } {
                        Ok(_) => {
                            // The reply names the scheduler that took the
                            // process over in its first field, overlaying the
                            // request's schedulee endpoint (C's
                            // m_sched_lsys_scheduling_start.scheduler).
                            msg.m_payload.m2.m2i1 = SCHED_PROC_NR;
                            OK
                        }
                        Err(e) => e,
                    }
                }
                SCHEDULING_STOP => {
                    match unsafe { do_stop_scheduling(msg.m_payload.m2.m2i1, src_ep) } {
                        Ok(()) => OK,
                        Err(e) => e,
                    }
                }
                SCHEDULING_QUERY => {
                    // The reply carries the CPU in m1i1. The target endpoint is in
                    // m2i1 (the caller is PM or RS); a process SCHED was never
                    // told about (no START/INHERIT) has no slot, so this fails:
                    // that is what makes `diag placehint` depend on the fork
                    // wiring.
                    match unsafe { do_query(msg.m_payload.m2.m2i1, src_ep) } {
                        Ok(cpu) => {
                            msg.m_payload.m1.m1i1 = cpu as i32;
                            OK
                        }
                        Err(e) => e,
                    }
                }
                SCHEDULING_SET_NICE => {
                    match unsafe {
                        do_nice(msg.m_payload.m2.m2i1, msg.m_payload.m2.m2i3 as u32, src_ep)
                    } {
                        Ok(()) => OK,
                        Err(e) => e,
                    }
                }
                _ => {
                    // Unknown message type.
                    ENOSYS
                }
            };

            // Send the reply with a plain SEND. The receive half of a reply
            // SENDREC would swallow the caller's next request, which is the
            // crossed-sendrec deadlock at boot; C's reply() uses ipc_send.
            msg.m_type = status;
            unsafe {
                minix_rt::syscall2(
                    SEND_CALL,
                    src_ep as u64,
                    &mut msg as *mut arch_common::ipc::Message as u64,
                );
            }
        }
    }
    #[cfg(not(target_os = "minix"))]
    {
        // No-op on host builds — dispatch is tested directly
    }
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicBool, Ordering};

    static TEST_LOCK: AtomicBool = AtomicBool::new(false);

    struct TestLockGuard;

    impl TestLockGuard {
        fn acquire() -> Self {
            while TEST_LOCK.swap(true, Ordering::SeqCst) {
                core::hint::spin_loop();
            }
            Self
        }
    }

    impl Drop for TestLockGuard {
        fn drop(&mut self) {
            TEST_LOCK.store(false, Ordering::SeqCst);
        }
    }

    fn setup() -> TestLockGuard {
        let guard = TestLockGuard::acquire();
        unsafe {
            let base = SCHED_PROC.as_ptr();
            for i in 0..NR_PROCS {
                (*base.add(i)) = SchedProc::zeroed();
            }
        }
        guard
    }

    #[test]
    fn test_constants() {
        assert_eq!(NR_SCHED_QUEUES, 16);
        assert_eq!(DEFAULT_USER_TIME_SLICE, 200);
        assert_eq!(USER_Q, 5);
        assert_eq!(MIN_USER_Q, 7);
        assert_eq!(IN_USE, 0x0001);
    }

    #[test]
    fn test_endpoint_p() {
        assert_eq!(_endpoint_p(0), 0);
        assert_eq!(_endpoint_p(1), 1);
        assert_eq!(_endpoint_p(0x7FFF), 0x7FFF);
        // High bit is generation, not part of proc_nr.
        assert_eq!(_endpoint_p(0x8000), 0);
        assert_eq!(_endpoint_p(0x8001), 1);
    }

    #[test]
    fn test_accept_message() {
        assert!(accept_message(arch_common::com::PM_PROC_NR));
        assert!(accept_message(arch_common::com::RS_PROC_NR));
        assert!(!accept_message(arch_common::com::DS_PROC_NR));
        assert!(!accept_message(-3)); // CLOCK, not PM
        assert!(!accept_message(-4)); // IDLE, not RS
        assert!(!accept_message(1));
    }

    #[test]
    fn test_do_query_reports_recorded_cpu_and_rejects_users() {
        let _g = setup();
        unsafe {
            // Simulate a placed process at slot 5, endpoint 5, on CPU 1.
            let rmp = sched_proc_mut(5);
            rmp.endpoint = 5;
            rmp.cpu = 1;
            rmp.flags = IN_USE;

            // PM (the fork wiring's source) may read it: this is the placement
            // `diag placehint` reports.
            assert_eq!(do_query(5, arch_common::com::PM_PROC_NR), Ok(1));
            // A user process may not query SCHED directly.
            assert_eq!(do_query(5, 5), Err(EPERM));
            // A process SCHED was never told about has no slot.
            assert_eq!(
                do_query(9, arch_common::com::PM_PROC_NR),
                Err(EDEADEPT)
            );
        }
    }

    #[test]
    fn test_sched_isokendpt_empty_slot_fails() {
        let _g = setup();
        unsafe {
            // Slot 0 is empty (not IN_USE).
            assert_eq!(sched_isokendpt(0), Err(EDEADEPT));
        }
    }

    #[test]
    fn test_sched_isemtyendpt_empty_slot_succeeds() {
        let _g = setup();
        unsafe {
            assert!(sched_isemtyendpt(0).is_ok());
        }
    }

    #[test]
    fn test_sched_isokendpt_out_of_range() {
        unsafe {
            assert_eq!(sched_isokendpt(NR_PROCS as i32), Err(EBADEPT));
            assert_eq!(sched_isokendpt(-1), Err(EBADEPT));
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_start_and_stop_scheduling() {
        let _g = setup();
        unsafe {
            let ep = 5; // process endpoint 5, slot 5
            let result = do_start_scheduling(
                SCHEDULING_START,
                ep,
                -4,  // parent = RS
                10,  // max_priority
                100, // quantum
                -3,  // source = PM
            );
            assert!(result.is_ok());

            // Verify slot is populated.
            let rmp = sched_proc(5);
            assert!(rmp.flags & IN_USE != 0);
            assert_eq!(rmp.endpoint, 5);
            assert_eq!(rmp.priority, 10);
            assert_eq!(rmp.time_slice, 100);

            // Stop scheduling.
            assert!(do_stop_scheduling(ep, -3).is_ok());
            let rmp = sched_proc(5);
            assert_eq!(rmp.flags & IN_USE, 0);
        }
    }

    #[test]
    fn test_inherit_falls_back_to_the_message_defaults_for_an_unknown_parent() {
        let _g = setup();
        unsafe {
            // A tracked parent hands its own settings down.
            let parent = sched_proc_mut(20);
            parent.endpoint = 20;
            parent.priority = 3;
            parent.time_slice = 42;
            parent.flags = IN_USE;
        }
        assert_eq!(inherited_schedule(20, 8, 100), (3, 42));

        // The wasm loader creates a user process that PM never forked, so its
        // child's parent can be a slot this server was never told about (slot 23
        // there), and init may have exited by then too. The child gets the
        // requested defaults rather than a failed fork.
        assert_eq!(inherited_schedule(23, 8, 100), (8, 100));
        assert_eq!(inherited_schedule(21, 7, 200), (7, 200));
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_start_scheduling_rejects_non_pm_rs() {
        let _g = setup();
        unsafe {
            let result = do_start_scheduling(
                SCHEDULING_START,
                5,
                -4,
                10,
                100,
                1, // source = process 1
            );
            assert_eq!(result, Err(EPERM));
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_start_scheduling_inherit() {
        let _g = setup();
        unsafe {
            // First create a parent process.
            do_start_scheduling(SCHEDULING_START, 10, -4, 8, 50, -3).unwrap();

            // Child inherits from parent.
            let result = do_start_scheduling(
                SCHEDULING_INHERIT,
                11, // child endpoint
                10, // parent endpoint
                8,  // max_priority
                0,  // quantum (ignored for inherit)
                -3,
            );
            assert!(result.is_ok());

            let child = sched_proc(11);
            assert_eq!(child.priority, 8);
            assert_eq!(child.time_slice, 50);
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_do_nice() {
        let _g = setup();
        unsafe {
            do_start_scheduling(SCHEDULING_START, 7, -4, 10, 100, -3).unwrap();
            // Change priority.
            assert!(do_nice(7, 3, -3).is_ok());
            let rmp = sched_proc(7);
            assert_eq!(rmp.priority, 3);
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_do_nice_rejects_non_pm_rs() {
        let _g = setup();
        unsafe {
            do_start_scheduling(SCHEDULING_START, 7, -4, 10, 100, -3).unwrap();
            assert_eq!(do_nice(7, 3, 1), Err(EPERM));
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_do_nice_out_of_range() {
        let _g = setup();
        unsafe {
            do_start_scheduling(SCHEDULING_START, 7, -4, 10, 100, -3).unwrap();
            assert_eq!(do_nice(7, NR_SCHED_QUEUES as u32, -3), Err(EINVAL));
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_noquantum_keeps_priority() {
        let _g = setup();
        unsafe {
            do_start_scheduling(
                SCHEDULING_START,
                3,
                arch_common::com::RS_PROC_NR,
                USER_Q,
                100,
                arch_common::com::PM_PROC_NR,
            )
            .unwrap();

            do_noquantum(3).unwrap();
            let rmp = sched_proc(3);
            // This port reschedules at the same priority instead of demoting.
            assert_eq!(rmp.priority, USER_Q);
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_noquantum_does_not_demote() {
        let _g = setup();
        unsafe {
            do_start_scheduling(
                SCHEDULING_START,
                3,
                arch_common::com::RS_PROC_NR,
                USER_Q,
                100,
                arch_common::com::PM_PROC_NR,
            )
            .unwrap();

            for _ in 0..5 {
                let _ = do_noquantum(3);
            }
            let rmp = sched_proc(3);
            // A quantum expiry never lowers the priority below max_priority.
            assert_eq!(rmp.priority, USER_Q);
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_balance_queues_restores_priority() {
        let _g = setup();
        unsafe {
            do_start_scheduling(
                SCHEDULING_START,
                4,
                arch_common::com::RS_PROC_NR,
                USER_Q,
                100,
                arch_common::com::PM_PROC_NR,
            )
            .unwrap();

            // Simulate a demotion (this port does not demote, but balance must
            // still restore a priority that is below max_priority).
            sched_proc_mut(4).priority = USER_Q + 1;

            balance_queues();
            let rmp = sched_proc(4);
            assert_eq!(rmp.priority, USER_Q);
        }
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_stop_scheduling_rejects_non_pm_rs() {
        let _g = setup();
        unsafe {
            do_start_scheduling(SCHEDULING_START, 6, -4, 10, 100, -3).unwrap();
            assert_eq!(do_stop_scheduling(6, 1), Err(EPERM));
        }
    }

    #[test]
    fn test_sched_proc_default() {
        let p = SchedProc::default();
        assert_eq!(p.flags, 0);
        assert_eq!(p.endpoint, 0);
        assert_eq!(p.priority, 0);
    }

    #[test]
    fn test_init_scheduling() {
        init_scheduling(100);
        assert_eq!(
            BALANCE_TIMEOUT_TICKS.load(Ordering::Relaxed),
            BALANCE_TIMEOUT * 100
        );
    }

    #[test]
    fn test_sched_server_main_callable() {
        sched_server_main();
    }

    #[test]
    fn test_pick_cpu_default() {
        let mut p = SchedProc::default();
        pick_cpu(&mut p);
        assert_eq!(p.cpu, 0);
    }

    /// A process with `parent`/`endpoint` and the given allowed CPU set.
    fn proc_on(parent: i32, endpoint: i32, allowed: &[u32]) -> SchedProc {
        let mut cpu_mask = [0u64; CONFIG_MAX_CPUS.div_ceil(64)];
        for &cpu in allowed {
            cpu_mask[(cpu / 64) as usize] |= 1u64 << (cpu % 64);
        }
        SchedProc {
            parent,
            endpoint,
            cpu_mask,
            ..SchedProc::default()
        }
    }

    #[test]
    fn test_pick_cpu_keeps_system_proc_on_bsp() {
        // A system process (parent RS) gets a BSP-only mask from
        // `allowed_mask`, and the policy returns the BSP even on a loaded AP.
        let mut p = proc_on(arch_common::com::RS_PROC_NR, 10, &[]);
        p.cpu_mask = allowed_mask(&p, 4);
        let mut loads = [0u32; CONFIG_MAX_CPUS];
        loads[1] = 0; // an idle AP must still not take it
        assert_eq!(pick_cpu_with(&p, &loads, 4), 0);
    }

    #[test]
    fn test_pick_cpu_only_allowed_cpus() {
        // CPU 1 is the least loaded but is not in the mask, so CPU 2 wins.
        let mut loads = [0u32; CONFIG_MAX_CPUS];
        loads[1] = 0;
        loads[2] = 4;
        let p = proc_on(0, 10, &[2]);
        assert_eq!(pick_cpu_with(&p, &loads, 3), 2);
    }

    #[test]
    fn test_pick_cpu_least_loaded_allowed_cpu() {
        let mut loads = [0u32; CONFIG_MAX_CPUS];
        loads[0] = 3;
        loads[1] = 1;
        loads[2] = 2;
        let p = proc_on(0, 10, &[0, 1, 2]);
        assert_eq!(pick_cpu_with(&p, &loads, 3), 1);
    }

    #[test]
    fn test_pick_cpu_ties_go_to_lowest_cpu() {
        let loads = [0u32; CONFIG_MAX_CPUS];
        let p = proc_on(0, 10, &[0, 1]);
        assert_eq!(pick_cpu_with(&p, &loads, 2), 0);
    }

    #[test]
    fn test_pick_cpu_empty_mask_falls_back_to_bsp() {
        let loads = [0u32; CONFIG_MAX_CPUS];
        let p = SchedProc::default();
        assert_eq!(pick_cpu_with(&p, &loads, 4), 0);
    }

    #[test]
    fn test_pick_cpu_uniprocessor_stays_on_bsp() {
        let loads = [0u32; CONFIG_MAX_CPUS];
        let p = proc_on(0, 10, &[0]);
        assert_eq!(pick_cpu_with(&p, &loads, 1), 0);
    }

    #[test]
    fn test_allowed_mask_pins_system_and_init_to_bsp() {
        let system = proc_on(arch_common::com::RS_PROC_NR, 10, &[]);
        assert_eq!(allowed_mask(&system, 4), [0b1]);
        // init: endpoint == parent is the first-scheduled special case.
        let init = proc_on(1, 1, &[]);
        assert_eq!(allowed_mask(&init, 4), [0b1]);
    }

    #[test]
    fn test_allowed_mask_user_covers_started_cpus() {
        let user = proc_on(5, 10, &[]);
        assert_eq!(allowed_mask(&user, 3), [0b111]);
        assert_eq!(allowed_mask(&user, 1), [0b1]);
    }

    #[test]
    #[ignore = "requires kernel_call (ring 0)"]
    fn test_init_self_parented() {
        let _g = setup();
        unsafe {
            // init-like process: endpoint == parent
            let result =
                do_start_scheduling(SCHEDULING_START, 1, 1, USER_Q, DEFAULT_USER_TIME_SLICE, -3);
            assert!(result.is_ok());
            let rmp = sched_proc(1);
            assert_eq!(rmp.priority, USER_Q);
            assert_eq!(rmp.time_slice, DEFAULT_USER_TIME_SLICE);
        }
    }
}
