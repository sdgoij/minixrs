//! Process Manager types and infrastructure — ported from
//! `minix/servers/pm/` (mproc.h, const.h, signal.h integration).
//!
//! This is a types-and-infrastructure port, **not** the full PM server.
//! The full PM server with IPC dispatch comes in Phase 12.3.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use kernel::r#priv::MinixTimer;

// Constants

/// Number of signals on x86_64.
pub const _NSIG: usize = 128;

// Signal numbers (MINIX 3.3.0 <minix/signal.h>).
pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGQUIT: i32 = 3;
pub const SIGILL: i32 = 4;
pub const SIGTRAP: i32 = 5;
pub const SIGABRT: i32 = 6;
pub const SIGEMT: i32 = 7;
pub const SIGFPE: i32 = 8;
pub const SIGKILL: i32 = 9;
pub const SIGBUS: i32 = 10;
pub const SIGSEGV: i32 = 11;
pub const SIGTERM: i32 = 15;
pub const SIGCHLD: i32 = 18;
pub const SIGSTOP: i32 = 19;
pub const SIGCONT: i32 = 25;
pub const SIGWINCH: i32 = 28;
pub const SIGINFO: i32 = 29;

/// Magic number to verify an `MProc` is valid.
pub const MP_MAGIC: u32 = 0xC0FFEE;

/// Maximum number of processes in the PM table.
pub const NR_PROCS: usize = 256;

/// Number of supported interval timers (real, virtual, prof).
pub const NR_ITIMERS: usize = 3;
pub const ITIMER_REAL: i32 = 0;
pub const ITIMER_VIRTUAL: i32 = 1;
pub const ITIMER_PROF: i32 = 2;

/// Special tracer / parent sentinels.
pub const NO_TRACER: i32 = -1;
pub const NO_PARENT: i32 = -2;

/// ptrace request codes (sys/ptrace.h; the kernel's SYS_TRACE switches on
/// the same values, so requests pass through PM unchanged).
pub const T_STOP: i32 = -1;
pub const T_OK: i32 = 0;
pub const T_GETINS: i32 = 1;
pub const T_GETDATA: i32 = 2;
pub const T_SETINS: i32 = 4;
pub const T_SETDATA: i32 = 5;
pub const T_RESUME: i32 = 7;
pub const T_EXIT: i32 = 8;
pub const T_ATTACH: i32 = 9;
pub const T_DETACH: i32 = 10;
pub const T_SYSCALL: i32 = 14;
pub const T_READB_INS: i32 = 100;
pub const T_WRITEB_INS: i32 = 101;
pub const T_GETUSER: i32 = 102;
pub const T_SETUSER: i32 = 103;
pub const T_STEP: i32 = 104;
pub const T_SETOPT: i32 = 105;
pub const T_GETRANGE: i32 = 106;
pub const T_SETRANGE: i32 = 107;

/// Trace options (sys/ptrace.h): automatically trace forked children,
/// send SIGSTOP on successful exec, or (the attach default) do nothing on
/// exec.
pub const TO_TRACEFORK: u32 = 0x1;
pub const TO_ALTEXEC: u32 = 0x2;
pub const TO_NOEXEC: u32 = 0x4;

/// Trace spaces (sys/ptrace.h) — address-space selector for range ops.
const TS_INS: i32 = 0;
const TS_DATA: i32 = 1;

/// `struct ptrace_range` (sys/ptrace.h) — copied from the caller for
/// T_GETRANGE / T_SETRANGE.
#[repr(C)]
struct PtraceRange {
    pr_space: i32,
    pr_addr: i64,
    pr_ptr: u64,
    pr_size: u64,
}

/// Maximum supplemental groups.
pub const NGROUPS_MAX: usize = 32;

/// Process name length.
pub const PROC_NAME_LEN: usize = 16;

pub const IN_USE: u32 = arch_common::types::PM_PROC_IN_USE;
pub const WAITING: u32 = 0x00002;
pub const ZOMBIE: u32 = arch_common::types::PM_PROC_ZOMBIE;
pub const PROC_STOPPED: u32 = arch_common::types::PM_PROC_STOPPED;
pub const ALARM_ON: u32 = 0x00010;
pub const EXITING: u32 = 0x00020;
pub const TOLD_PARENT: u32 = 0x00040;
pub const TRACE_STOPPED: u32 = 0x00080;
pub const SIGSUSPENDED: u32 = 0x00100;
pub const VFS_CALL: u32 = 0x00400;
pub const NEW_PARENT: u32 = 0x00800;
pub const UNPAUSED: u32 = 0x01000;
pub const PRIV_PROC: u32 = 0x02000;
pub const PARTIAL_EXEC: u32 = 0x04000;
pub const TRACE_EXIT: u32 = 0x08000;
pub const TRACE_ZOMBIE: u32 = 0x10000;
pub const DELAY_CALL: u32 = 0x20000;
pub const TAINTED: u32 = 0x40000;

/// Error codes. C `errno.h`: `_SIGN 78` for `ENOSYS`, not Linux's 38.
pub const ENOSYS: i32 = -78;
pub const EINVAL: i32 = -22;
pub const EAGAIN: i32 = -11;
pub const EPERM: i32 = -1;
pub const EFAULT: i32 = -14;
pub const ESRCH: i32 = -3;
pub const EBUSY: i32 = -16;
pub const EACCES: i32 = -13;

// SigSet — signal set type (sigset_t equivalent)

/// Signal set type (`sigset_t` equivalent). Supports 128 signals on x86_64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct SigSet {
    pub bits: [u128; 1], // 128 bits for up to _NSIG = 128 signals
}

impl SigSet {
    /// Create an empty signal set.
    pub const fn new() -> Self {
        Self { bits: [0u128] }
    }

    /// Create a signal set with all signals set.
    pub const fn full() -> Self {
        Self { bits: [!0u128] }
    }

    /// Clear all signals in the set.
    pub fn sigemptyset(&mut self) {
        self.bits[0] = 0;
    }

    /// Set all signals in the set.
    pub fn sigfillset(&mut self) {
        self.bits[0] = !0;
    }

    /// Add a signal to the set. Returns `true` on success, `false` if the
    /// signal number is invalid (< 1 or >= _NSIG).
    pub fn sigaddset(&mut self, sig: i32) -> bool {
        if sig < 1 || sig as usize >= _NSIG {
            return false;
        }
        self.bits[0] |= 1u128 << ((sig as usize) - 1);
        true
    }

    /// Remove a signal from the set. Returns `true` on success, `false` if
    /// the signal number is invalid (< 1 or >= _NSIG).
    pub fn sigdelset(&mut self, sig: i32) -> bool {
        if sig < 1 || sig as usize >= _NSIG {
            return false;
        }
        self.bits[0] &= !(1u128 << ((sig as usize) - 1));
        true
    }

    /// Check whether a signal is a member of the set.
    ///
    /// Returns `false` for invalid signals (< 1 or >= _NSIG).
    pub fn sigismember(&self, sig: i32) -> bool {
        if sig < 1 || sig as usize >= _NSIG {
            return false;
        }
        (self.bits[0] & (1u128 << ((sig as usize) - 1))) != 0
    }
}

impl Default for SigSet {
    fn default() -> Self {
        Self::new()
    }
}

/// Build a signal set from a list of signal numbers.
const fn sigset_of(sigs: &[i32]) -> SigSet {
    let mut bits = 0u128;
    let mut i = 0;
    while i < sigs.len() {
        bits |= 1u128 << ((sigs[i] as u32) - 1);
        i += 1;
    }
    SigSet { bits: [bits] }
}

/// Signals whose default disposition is to ignore the signal
/// (C: `ign_sigs[]` in pm/main.c: SIGCHLD, SIGWINCH, SIGCONT, SIGINFO).
static IGN_SSET: SigSet = sigset_of(&[SIGCHLD, SIGWINCH, SIGCONT, SIGINFO]);

/// Signals that may not be ignored or blocked when sent by the kernel
/// (C: `noign_sigs[]` in pm/main.c: SIGILL, SIGTRAP, SIGEMT, SIGFPE,
/// SIGBUS, SIGSEGV).
static NOIGN_SSET: SigSet = sigset_of(&[SIGILL, SIGTRAP, SIGEMT, SIGFPE, SIGBUS, SIGSEGV]);

// TimeVal and Itimerval — POSIX interval timer types

/// POSIX `timeval` struct for interval timers.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct TimeVal {
    pub tv_sec: i64,  // seconds
    pub tv_usec: i64, // microseconds
}

/// POSIX `itimerval` struct for `setitimer` / `getitimer`.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct Itimerval {
    pub it_interval: TimeVal, // timer interval
    pub it_value: TimeVal,    // current value
}

// MProc — process manager slot

/// PM process table slot — adapted from `mproc.h`.
///
/// Fields are ordered to match the original C layout for future procfs
/// compatibility. The `mp_sigact` array and `mp_reply` message are omitted
/// here (they will be added in Phase 12.3).
#[derive(Debug, Clone)]
#[repr(C)]
pub struct MProc {
    pub mp_exitstatus: i8,
    pub mp_sigstatus: i8,
    pub mp_pid: i32,
    pub mp_endpoint: i32,
    pub mp_procgrp: i32,
    pub mp_wpid: i32,
    pub mp_parent: i32,
    pub mp_tracer: i32,
    pub mp_child_utime: u64,
    pub mp_child_stime: u64,
    pub mp_realuid: i32,
    pub mp_effuid: i32,
    pub mp_realgid: i32,
    pub mp_effgid: i32,
    pub mp_ngroups: i32,
    pub mp_sgroups: [i32; NGROUPS_MAX],
    pub mp_ignore: SigSet,
    pub mp_catch: SigSet,
    pub mp_sigmask: SigSet,
    pub mp_sigmask2: SigSet,
    pub mp_sigpending: SigSet,
    pub mp_ksigpending: SigSet,
    pub mp_sigtrace: SigSet,
    // mp_sigact[_NSIG] skipped — Phase 12.3
    pub mp_sigreturn: u64,
    /// Sigreturn trampoline address (passed at sigaction, m2l3@40).
    pub mp_sigrestorer: u64,
    pub mp_timer: MinixTimer,
    pub mp_interval: [u64; NR_ITIMERS],
    pub mp_flags: u32,
    pub mp_trace_flags: u32,
    // mp_reply skipped — Phase 12.3
    pub mp_frame_addr: u64,
    pub mp_frame_len: u64,
    pub mp_nice: i32,
    pub mp_scheduler: i32,
    pub mp_name: [i8; PROC_NAME_LEN],
    /// The path `execve` was given, as it was given. `/proc/<pid>/exe` links to
    /// it, and the empty string means "PM has none" (a boot process, or an exec
    /// that has not committed yet).
    pub mp_exec: [u8; PROC_EXEC_LEN],
    pub mp_magic: u32,
}

impl MProc {
    /// Create a zeroed / default process slot.
    pub const fn zeroed() -> Self {
        Self {
            mp_exitstatus: 0,
            mp_sigstatus: 0,
            mp_pid: 0,
            mp_endpoint: 0,
            mp_procgrp: 0,
            mp_wpid: 0,
            mp_parent: 0,
            mp_tracer: 0,
            mp_child_utime: 0,
            mp_child_stime: 0,
            mp_realuid: 0,
            mp_effuid: 0,
            mp_realgid: 0,
            mp_effgid: 0,
            mp_ngroups: 0,
            mp_sgroups: [0; NGROUPS_MAX],
            mp_ignore: SigSet::new(),
            mp_catch: SigSet::new(),
            mp_sigmask: SigSet::new(),
            mp_sigmask2: SigSet::new(),
            mp_sigpending: SigSet::new(),
            mp_ksigpending: SigSet::new(),
            mp_sigtrace: SigSet::new(),
            mp_sigreturn: 0,
            mp_sigrestorer: 0,
            mp_timer: MinixTimer {
                tmr_next: core::ptr::null_mut(),
                tmr_exp_time: 0,
                tmr_func: 0,
                tmr_arg: 0,
            },
            mp_interval: [0; NR_ITIMERS],
            mp_flags: 0,
            mp_trace_flags: 0,
            mp_frame_addr: 0,
            mp_frame_len: 0,
            mp_nice: 0,
            mp_scheduler: 0,
            mp_name: [0; PROC_NAME_LEN],
            mp_exec: [0; PROC_EXEC_LEN],
            mp_magic: 0,
        }
    }

    /// Returns `true` if this slot is in use.
    pub fn in_use(&self) -> bool {
        self.mp_flags & IN_USE != 0
    }

    /// Returns `true` if this slot is a zombie.
    pub fn is_zombie(&self) -> bool {
        self.mp_flags & ZOMBIE != 0
    }

    /// Returns `true` if this slot is stopped.
    pub fn is_stopped(&self) -> bool {
        self.mp_flags & PROC_STOPPED != 0
    }
}

// Process table — wrapped in UnsafeCell + Sync for interior mutability

struct MProcTable(UnsafeCell<[MProc; NR_PROCS]>);

// Safety: All access to the process table must be externally synchronized.
// UnsafeCell provides interior mutability; the unsafe impl Sync allows
// sharing across threads when the caller guarantees exclusion.
unsafe impl Sync for MProcTable {}

impl MProcTable {
    const fn new() -> Self {
        Self(UnsafeCell::new([const { MProc::zeroed() }; NR_PROCS]))
    }

    fn as_ptr(&self) -> *mut MProc {
        self.0.get() as *mut MProc
    }
}

/// PM process table — one slot per process.
static MPROC: MProcTable = MProcTable::new();

/// Number of processes currently in use.
static PROCS_IN_USE: AtomicU32 = AtomicU32::new(0);

/// Allocate a free process slot.
///
/// Scans the process table for a slot with `IN_USE` not set, marks it as in
/// use, and returns its index. Returns `None` if all slots are occupied.
pub fn alloc_proc() -> Option<usize> {
    let base = MPROC.as_ptr();
    for i in 0..NR_PROCS {
        // Safety: `base.add(i)` is valid for `i < NR_PROCS` because the
        // allocation is a contiguous array of NR_PROCS elements.
        let slot = unsafe { &mut *base.add(i) };
        if slot.mp_flags & IN_USE == 0 {
            slot.mp_flags |= IN_USE;
            slot.mp_magic = MP_MAGIC;
            PROCS_IN_USE.fetch_add(1, Ordering::Relaxed);
            return Some(i);
        }
    }
    None
}

/// Free a process slot.
///
/// # Safety
///
/// `slot` must be a valid index (< NR_PROCS) previously returned by
/// `alloc_proc()`. The caller must ensure exclusive access to the process
/// table while this function runs.
pub unsafe fn free_proc(slot: usize) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    // Safety: We checked `slot < NR_PROCS`, so `base.add(slot)` is in bounds.
    // Caller guarantees exclusive access to the process table.
    let slot_ref = unsafe { &mut *base.add(slot) };
    if slot_ref.mp_flags & IN_USE == 0 {
        return;
    }
    *slot_ref = MProc::zeroed();
    PROCS_IN_USE.fetch_sub(1, Ordering::Relaxed);
}

/// The kernel's image table as the ABI lays it out: `struct boot_image`, `GET_IMAGE`'s reply.
#[cfg(target_os = "minix")]
const IMAGE_ENTRY_BYTES: usize = core::mem::size_of::<arch_common::types::BootImage>();

/// Room for one entry per process slot the kernel can have — the most it can ever name.
#[cfg(target_os = "minix")]
const IMAGE_BUF_BYTES: usize = kernel::proc::NR_PROCS_TOTAL * IMAGE_ENTRY_BYTES;

#[cfg(target_os = "minix")]
#[repr(C, align(8))]
struct ImageBufferCell(UnsafeCell<[u8; IMAGE_BUF_BYTES]>);
// Safety: as for the process table — every access is unsafe and exclusion is the caller's.
#[cfg(target_os = "minix")]
unsafe impl Sync for ImageBufferCell {}

/// Where `GET_IMAGE` writes the kernel's image table.
///
/// A buffer of its own rather than the message: the table is kilobytes and a message is 64 bytes.
/// Bytes rather than `[BootImage]` so the kernel has a plain pointer to write through.
#[cfg(target_os = "minix")]
static IMAGE_BUF: ImageBufferCell = ImageBufferCell(UnsafeCell::new([0u8; IMAGE_BUF_BYTES]));

/// Initialize the PM process table.
///
/// Every slot is cleared and nothing is marked in use: which slots are occupied comes from the
/// kernel's image table, next, in `init_boot_procs`. This is C's shape — `sef_cb_init_fresh`
/// zeroes `mproc` and sets `procs_in_use = 0` before it fills anything in — and it is what makes
/// the table's slot numbers the kernel's process numbers rather than an independent allocation.
pub fn init_proc() {
    let base = MPROC.as_ptr();
    for i in 0..NR_PROCS {
        // Safety: `i < NR_PROCS`, so the write is in bounds.
        unsafe {
            *base.add(i) = MProc::zeroed();
        }
    }
    PROCS_IN_USE.store(0, Ordering::Relaxed);
}

/// Register every process the kernel's image table names, at the slot the kernel has it in.
///
/// This is C's `sef_cb_init_fresh` loop over `sys_getimage()`'s reply, and it is the whole of how
/// PM comes to know the processes it did not create. `mproc[ip->proc_nr]` is not an accident of
/// this port's allocator: MINIX's PM is a table indexed by process number, `pm_isokendpt` reads
/// the slot out of the endpoint, and a forked child's slot is one PM chose and the kernel
/// honoured. Registering by index is what keeps those three statements true together.
///
/// The endpoints come from the kernel rather than from `proc_nr`: the generation number is the
/// kernel's, and a slot's endpoint is not always its own number.
///
/// Returns how many slots were registered.
///
/// # Safety
///
/// The caller must ensure exclusive access to the process table.
pub unsafe fn init_boot_procs(entries: &[arch_common::types::BootImage]) -> u32 {
    let base = MPROC.as_ptr();
    let mut registered = 0u32;
    for entry in entries {
        // The image names the kernel tasks too (C's `image[]` does, and PM skips them the same
        // way): they have negative process numbers and PM is not their manager.
        if entry.proc_nr < 0 || entry.proc_nr as usize >= NR_PROCS {
            continue;
        }
        let slot = entry.proc_nr as usize;
        // Safety: `slot < NR_PROCS` checked above. Caller guarantees exclusion.
        let rmp = unsafe { &mut *base.add(slot) };
        if rmp.mp_flags & IN_USE != 0 {
            continue;
        }
        let name_len = core::cmp::min(PROC_NAME_LEN - 1, entry.proc_name.len());
        unsafe {
            core::ptr::copy_nonoverlapping(
                entry.proc_name.as_ptr(),
                rmp.mp_name.as_mut_ptr().cast::<u8>(),
                name_len,
            );
        }
        rmp.mp_name[name_len] = 0;
        rmp.mp_endpoint = entry.endpoint;
        // C's `sef_cb_init_fresh` sets every boot process's parent: INIT is its
        // own father (PM assumes `mp_parent` is always a valid slot), RS's parent
        // is INIT, and every other system process's parent is RS. SCHED's
        // `do_start_scheduling` relies on INIT's parent equalling its endpoint to
        // take it over as the first scheduled process.
        rmp.mp_parent = if entry.proc_nr == arch_common::com::INIT_PROC_NR
            || entry.proc_nr == arch_common::com::RS_PROC_NR
        {
            arch_common::com::INIT_PROC_NR
        } else {
            arch_common::com::RS_PROC_NR
        };
        rmp.mp_pid = slot as i32 + 1;
        // System processes are PRIV_PROC so `sig_proc`/`exit_proc` treat them as such and a signal
        // broadcast cannot terminate them (matching C, and the same rule the placeholder slots
        // used to get). INIT is the first user process and receives ^C.
        rmp.mp_flags = IN_USE
            | if entry.proc_nr < arch_common::com::INIT_PROC_NR {
                PRIV_PROC
            } else {
                0
            };
        rmp.mp_magic = MP_MAGIC;
        registered += 1;
    }
    PROCS_IN_USE.fetch_add(registered, Ordering::Relaxed);
    registered
}

/// Ask the kernel for its image table — C's `sys_getimage()`.
///
/// The kernel's own table is the loader's list (`kernel::table`'s image table), which on wasm is
/// the boot image plus every slot the host declared, so its length is not a constant: the reply
/// carries the entry count at offset 0, and the buffer's own size is what bounds the read.
///
/// Returns an empty slice when the kernel cannot answer, which is the truthful reading — PM then
/// knows no processes at all, rather than a table it made up.
#[cfg(target_os = "minix")]
unsafe fn kernel_image() -> &'static [arch_common::types::BootImage] {
    const SYS_GETINFO: i32 = 26;
    let buf = IMAGE_BUF.0.get();
    let mut msg = [0u8; 64];
    msg[8..12].copy_from_slice(&arch_common::com::GET_IMAGE.to_ne_bytes());
    msg[16..24].copy_from_slice(&(buf as u64).to_ne_bytes());
    msg[24..28].copy_from_slice(&(IMAGE_BUF_BYTES as i32).to_ne_bytes());
    if minix_rt::kernel_call(SYS_GETINFO, &mut msg) != 0 {
        return &[];
    }
    let count = i64::from_ne_bytes(msg[0..8].try_into().unwrap_or([0; 8]));
    let max = (IMAGE_BUF_BYTES / IMAGE_ENTRY_BYTES) as i64;
    if count <= 0 || count > max {
        return &[];
    }
    // Safety: the buffer is `IMAGE_BUF_BYTES` bytes and `align(8)`, which is the entry's
    // alignment, and `count` was just bounded to the entries it holds.
    unsafe {
        core::slice::from_raw_parts(buf.cast::<arch_common::types::BootImage>(), count as usize)
    }
}

/// Look up a process by its index (slot number).
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. The caller must ensure that no other
/// reference to the process table aliases this slot in a conflicting way.
pub unsafe fn get_proc(slot: usize) -> Option<&'static MProc> {
    if slot >= NR_PROCS {
        return None;
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above. Caller guarantees no
    // conflicting mutable reference exists for this slot.
    let rmp = unsafe { &*base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return None;
    }
    Some(rmp)
}

/// Look up a process by its index, returning a mutable reference.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. The caller must ensure exclusive access to
/// the target slot while the returned reference is live.
pub unsafe fn get_proc_mut(slot: usize) -> Option<&'static mut MProc> {
    if slot >= NR_PROCS {
        return None;
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above. Caller guarantees exclusive
    // access to this slot.
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return None;
    }
    Some(rmp)
}

// Alarm management

/// Set the alarm timer for a process slot.
///
/// The alarm fires after `ticks` clock ticks.
pub fn set_alarm(slot: usize, ticks: u64) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above.
    let mp = unsafe { &mut *base.add(slot) };
    if mp.mp_flags & IN_USE == 0 {
        return;
    }
    // Clear any pending alarm first.
    mp.mp_flags &= !ALARM_ON;
    // Safety: `mp` points into the process table; caller ensures no other
    // concurrent access to this slot's timer.
    unsafe {
        kernel::clock::reset_kernel_timer(&mut mp.mp_timer);
    }
    if ticks == 0 {
        return;
    }
    let now = kernel::clock::get_monotonic();
    let exp_time = now.saturating_add(ticks);
    // Use a zero watchdog function pointer — the PM will handle expiry via
    // the timer queue in Phase 12.3.
    // Safety: same as above; caller ensures exclusive access.
    unsafe {
        kernel::clock::set_kernel_timer(&mut mp.mp_timer, exp_time, 0);
    }
    mp.mp_flags |= ALARM_ON;
}

/// Check whether an alarm is currently active for a process slot.
pub fn alarm_is_active(slot: usize) -> bool {
    if slot >= NR_PROCS {
        return false;
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above.
    let mp = unsafe { &*base.add(slot) };
    if mp.mp_flags & IN_USE == 0 {
        return false;
    }
    mp.mp_flags & ALARM_ON != 0
}

/// Cancel an active alarm for a process slot.
pub fn cancel_alarm(slot: usize) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above.
    let mp = unsafe { &mut *base.add(slot) };
    if mp.mp_flags & IN_USE == 0 {
        return;
    }
    mp.mp_flags &= !ALARM_ON;
    // Safety: `mp` points into the process table; caller ensures no other
    // concurrent access to this slot's timer.
    unsafe {
        kernel::clock::reset_kernel_timer(&mut mp.mp_timer);
    }
}

// Compile-time offset verification

/// Compile-time assertion that `MProc` field offsets match the C layout
/// from `mproc.h`.  These verify the `#[repr(C)]` layout is as expected.
const _: () = {
    use core::mem::offset_of;

    // NOTE: The exact offset values depend on `#[repr(C)]` alignment rules.
    // These assertions serve as a regression check against unintentional
    // layout changes.

    let _ = offset_of!(MProc, mp_pid);
    let _ = offset_of!(MProc, mp_endpoint);
    let _ = offset_of!(MProc, mp_parent);
    let _ = offset_of!(MProc, mp_tracer);
    let _ = offset_of!(MProc, mp_flags);
    let _ = offset_of!(MProc, mp_realuid);
    let _ = offset_of!(MProc, mp_effuid);
    let _ = offset_of!(MProc, mp_nice);
    let _ = offset_of!(MProc, mp_scheduler);
    let _ = offset_of!(MProc, mp_name);
    let _ = offset_of!(MProc, mp_magic);

    // Verify that key fields are within expected ranges.
    // mp_pid should be early in the struct (within first 16 bytes on x86_64).
    assert!(offset_of!(MProc, mp_pid) < 16);
    assert!(offset_of!(MProc, mp_endpoint) >= offset_of!(MProc, mp_pid));
    // mp_magic should be at the end of the struct.
    assert!(offset_of!(MProc, mp_magic) > offset_of!(MProc, mp_pid));

    // SigSet size: one u128 = 16 bytes.
    assert!(core::mem::size_of::<SigSet>() == 16);
    assert!(core::mem::align_of::<SigSet>() == 16);

    // TimeVal size: two i64 = 16 bytes.
    assert!(core::mem::size_of::<TimeVal>() == 16);

    // Itimerval size: two TimeVal = 32 bytes.
    assert!(core::mem::size_of::<Itimerval>() == 32);
};

// PID management

/// Next available PID.
static NEXT_PID: AtomicI32 = AtomicI32::new(0);

/// Allocate a new unique PID.
///
/// # Safety
///
/// The caller must ensure exclusive access to the process table while the PID
/// scan is in progress (the scan reads every in-use slot).
pub unsafe fn get_free_pid() -> i32 {
    // Simple incrementing PID allocator.  Wraps around, skipping
    // PIDs that are currently in use by scanning the process table.
    // This matches the C code's approach in `get_free_pid()`.
    'search: loop {
        let next = NEXT_PID.fetch_add(1, Ordering::Relaxed);
        let candidate = if next + 1 < 1 {
            NEXT_PID.store(1, Ordering::Relaxed);
            1
        } else {
            next + 1
        };
        // Check if this PID is already in use.
        let base = MPROC.as_ptr();
        for i in 0..NR_PROCS {
            // Safety: `i < NR_PROCS` holds by loop bound.
            let slot = unsafe { &*base.add(i) };
            if slot.mp_flags & IN_USE != 0 && slot.mp_pid == candidate {
                continue 'search;
            }
        }
        return candidate;
    }
}

// do_fork — create child process

/// Fork the current process — create a child with copied MProc state.
///
/// In the real implementation, this calls `vm_fork()` and `tell_vfs()`.
/// Here we just copy the slot and assign a new PID/endpoint.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS` and refer to a valid in-use process. The
/// caller must ensure exclusive access to the process table.
pub unsafe fn do_fork(slot: usize) -> Result<usize, i32> {
    let base = MPROC.as_ptr();
    let parent_ptr = unsafe { base.add(slot) };
    let parent_flags = unsafe { (*parent_ptr).mp_flags };
    if parent_flags & IN_USE == 0 {
        return Err(EINVAL);
    }
    let child_slot = match alloc_proc() {
        Some(s) => s,
        None => {
            return Err(-11);
        }
    };
    // Safety: `child_slot` was just returned by `alloc_proc()`, so it is
    // a valid index (< NR_PROCS).
    let child_ptr = unsafe { base.add(child_slot) };

    // Copy parent state.
    // Safety: parent_ptr and child_ptr are valid, non-overlapping pointers
    // derived from the same allocation.
    unsafe {
        core::ptr::copy_nonoverlapping(parent_ptr, child_ptr, 1);
    }
    // Safety: `child_ptr` is valid (just allocated).
    unsafe {
        (*child_ptr).mp_parent = slot as i32;
        (*child_ptr).mp_tracer = NO_TRACER;
        (*child_ptr).mp_trace_flags = 0;
        (*child_ptr).mp_child_utime = 0;
        (*child_ptr).mp_child_stime = 0;
        (*child_ptr).mp_exitstatus = 0;
        (*child_ptr).mp_sigstatus = 0;
        (*child_ptr).mp_flags &= IN_USE;
        (*child_ptr).mp_endpoint = child_slot as i32 | 0x8000;
        // Safety: `get_free_pid()` requires exclusive access to the process
        // table, which the caller guarantees.
        (*child_ptr).mp_pid = get_free_pid();
        (*child_ptr).mp_interval = [0u64; NR_ITIMERS];
        (*child_ptr).mp_magic = MP_MAGIC;
    }

    Ok(child_slot)
}

// do_exit + do_waitpid

/// Main exit path — mark the process as exiting, handle children and session.
///
/// Replaces the old `do_exit` with semantics matching C `exit_proc()` in
/// `minix/servers/pm/forkexit.c`.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS` and refer to a valid in-use process. The
/// caller must ensure exclusive access to the process table.
pub unsafe fn exit_proc(slot: usize, exit_status: i32, dump_core: bool) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return;
    }

    // PRIV_PROC processes cannot exit — send SIGKILL and warn.
    if rmp.mp_flags & PRIV_PROC != 0 {
        // Matching C: sys_kill(rmp->mp_endpoint, SIGKILL)
        let _ = unsafe { check_sig(rmp.mp_pid, 0, 9, true) };
        return;
    }

    unsafe { stop_proc(slot) };
    rmp.mp_flags |= EXITING;
    rmp.mp_exitstatus = exit_status as i8;
    // `mp_sigstatus` is not derived from the exit status: C sets it only in
    // `sig_proc_exit` (and VFS's core-dump reply), so a normal exit leaves the
    // value `fork` cleared.
    rmp.mp_ksigpending.sigemptyset();

    // Reparent children to INIT (pid 1) if parent is PM or INIT.
    let parent = rmp.mp_parent;
    for i in 0..NR_PROCS {
        let child = unsafe { &mut *base.add(i) };
        if child.mp_flags & IN_USE == 0 {
            continue;
        }
        if child.mp_parent != slot as i32 {
            continue;
        }
        if parent == 0 || parent == 1 {
            child.mp_parent = 1; // INIT
        } else {
            child.mp_parent = parent;
            child.mp_flags |= NEW_PARENT;
        }
    }

    // If session leader, send SIGHUP to the process group.
    if rmp.mp_pid == rmp.mp_procgrp {
        let _ = unsafe { check_sig(-rmp.mp_procgrp, 0, 1, false) };
    }

    // Tell VFS the process exited so it closes the process's open file
    // descriptors (pipe ends, file locks) before the process is gone.
    // Without this, pipe writer counts never drop and readers spin on
    // EAGAIN instead of seeing EOF. Matching C: exit_proc() sends
    // VFS_PM_EXIT via tell_vfs() (asynsend3). Called from every exit
    // path (direct PM_EXIT, kernel exit notification, signal death) —
    // handle_exit only sees direct PM_EXIT messages, while normal exits
    // arrive via the kernel's SYS_GETKSIG notification loop.
    //
    // Async, fire-and-forget: a blocking SENDREC here can return ELOCKED
    // when the deadlock detector sees a PM→VFS→…→PM chain, silently
    // dropping the notification and leaving VFS's fds (pipe ends) open
    // forever.
    let endpoint = rmp.mp_endpoint;

    // Clear this process from SCHED's placement table (SCHEDULING_STOP), so
    // `pick_cpu`'s per-CPU load counts do not drift as processes die and their
    // slots are reused. Every death passes through here; `exit_restart` and
    // `do_waitpid` complete the exit later and can each run, so this is the one
    // place a stop is sent exactly at the transition. The send is best-effort:
    // SCHED is placement-only, so a missed stop costs one load unit, not
    // correctness, and `mini_send` returns ELOCKED rather than waiting when the
    // deadlock detector sees a cycle.
    let mut stop_msg = Message {
        m_source: 0,
        m_type: crate::sched::SCHEDULING_STOP,
        m_payload: unsafe { core::mem::zeroed() },
    };
    stop_msg.m_payload.m2.m2i1 = endpoint;
    let _ = unsafe {
        minix_rt::syscall2(
            minix_rt::SENDREC_CALL,
            arch_common::com::SCHED_PROC_NR as u64,
            &mut stop_msg as *mut Message as u64,
        )
    };

    let mut vfs_msg = [0u8; 64];
    vfs_msg[VFS_MSG_TYPE_OFF..VFS_MSG_TYPE_OFF + 4]
        .copy_from_slice(&(arch_common::com::VFS_PM_EXIT as i32).to_le_bytes());
    vfs_msg[VFS_M7_I1_OFF..VFS_M7_I1_OFF + 4].copy_from_slice(&endpoint.to_le_bytes());
    let _ = unsafe {
        minix_rt::asynsend3(
            arch_common::com::VFS_PROC_NR,
            vfs_msg.as_ptr(),
            arch_common::ipc::AMF_NOREPLY,
        )
    };

    let _dump = dump_core;
    unsafe { zombify(slot) };

    // This port's init *becomes* the shell (userland's `init` execs /bin/sh), so the
    // exit of INIT is the end of the session and the last moment anything can put
    // the filesystems down. Without it the superblock a read-write mount dirtied
    // stays dirty, and the next boot mounts the disk read-only — which reads fine
    // and refuses to write, so nothing says why.
    //
    // VFS's `pm_reboot` is the reference's shutdown, reached there by reboot(2);
    // here it is VFS_PM_REBOOT, sent after the VFS_PM_EXIT above and never before
    // it: the exit is what closes this process's files, and the busy check in
    // `unmount` is about exactly that (messages from one sender arrive in order,
    // so VFS closes them before it reads this).
    //
    // Not a wait, deliberately. The reference waits for VFS_PM_REBOOT_REPLY only
    // to abort the kernel on it; there is no abort here — the host stops the
    // machine once nothing is runnable, which cannot happen while VFS is still
    // syncing or unmounting, because that work is what keeps VFS runnable.
    if slot == arch_common::com::INIT_PROC_NR as usize {
        let mut reboot_msg = [0u8; 64];
        reboot_msg[VFS_MSG_TYPE_OFF..VFS_MSG_TYPE_OFF + 4]
            .copy_from_slice(&(arch_common::com::VFS_PM_REBOOT as i32).to_le_bytes());
        let _ = unsafe {
            minix_rt::asynsend3(
                arch_common::com::VFS_PROC_NR,
                reboot_msg.as_ptr(),
                arch_common::ipc::AMF_NOREPLY,
            )
        };
    }
}

/// Complete exit after VFS has finished cleanup.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. Caller must ensure exclusive access.
pub unsafe fn exit_restart(slot: usize, dump_core: bool) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return;
    }
    let traced = rmp.mp_flags & TRACE_EXIT != 0;
    let tracer = rmp.mp_tracer;
    let told_parent = rmp.mp_flags & TOLD_PARENT != 0;
    let endpoint = rmp.mp_endpoint;

    // Stop scheduling (SYS_TRACE T_STOP — P_STOP in the kernel).
    let mut data: i64 = 0;
    let _ = minix_rt::sys_trace(T_STOP, endpoint, 0, &mut data);

    if dump_core {
        unsafe { zombify(slot) };
    }

    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & PRIV_PROC == 0 {
        // VM_EXIT — notify VM to free the address space BEFORE SYS_CLEAR
        // zeroes the kernel's p_cr3. VM's vm_destroy resolves the table
        // from the kernel's CR3 (exec replaces it with a fresh root), so
        // the clear must not have run yet. Matching C exit_restart()'s
        // vm_exit() (_taskcall, synchronous) so the notification is never
        // dropped when VM is busy.
        let mut vm_exit_msg = [0u8; 64];
        vm_exit_msg[4..8].copy_from_slice(&(arch_common::com::VM_EXIT as i32).to_le_bytes());
        vm_exit_msg[8..12].copy_from_slice(&endpoint.to_le_bytes());
        let _ = unsafe {
            minix_rt::syscall2(
                minix_rt::SENDREC_CALL,
                arch_common::com::VM_PROC_NR as u64,
                vm_exit_msg.as_mut_ptr() as u64,
            )
        };

        // SYS_CLEAR (kernel call 2) — free kernel Proc entry.
        let mut clear_msg = [0u8; 64];
        clear_msg[8..12].copy_from_slice(&endpoint.to_le_bytes());
        let _ = minix_rt::kernel_call(2, &mut clear_msg);
    }

    if traced {
        // Reply to the tracer with the exit status. mp_tracer is a slot
        // index, so resolve it to the tracer's endpoint first.
        let tracer_ep = if tracer >= 0 && (tracer as usize) < NR_PROCS {
            unsafe { (*base.add(tracer as usize)).mp_endpoint }
        } else {
            0
        };
        let mut reply_msg = Message {
            m_source: 0,
            m_type: OK,
            m_payload: unsafe { core::mem::zeroed() },
        };
        reply_msg.m_payload.m1.m1i1 = rmp.mp_pid;
        reply_msg.m_payload.m1.m1i2 =
            w_exitcode(rmp.mp_exitstatus as i32, rmp.mp_sigstatus as i32 & 0o377);
        let _ = unsafe {
            minix_rt::syscall2(
                minix_rt::SENDNB_CALL,
                tracer_ep as u64,
                &mut reply_msg as *mut Message as u64,
            )
        };
    }

    if told_parent {
        unsafe { cleanup(slot) };
    }
}

/// Finish an exit that `exit_proc` has just begun.
///
/// C runs the second half of an exit — `exit_restart` — when VFS answers the
/// `VFS_PM_EXIT` request that `exit_proc` sent it. This port sends that request
/// fire-and-forget (`AMF_NOREPLY`), so the answer never comes and every exit
/// path has to run `exit_restart` itself, right after `exit_proc`.
///
/// That includes the last step: a slot whose parent was already told
/// (`TOLD_PARENT`, set by `tell_parent` when the parent was blocked in
/// waitpid) is done with, and not freeing it leaks one process slot per
/// command a shell runs.
///
/// `exit_proc` refuses a PRIV_PROC — it signals it and returns without
/// starting an exit — so a slot it did not mark EXITING is left alone.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. The caller must ensure exclusive access to the
/// process table.
unsafe fn complete_exit(slot: usize) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above; the caller guarantees exclusion.
    if unsafe { (*base.add(slot)).mp_flags } & EXITING == 0 {
        return;
    }
    unsafe { exit_restart(slot, false) };
}

/// Compute waitpid exit status from exit code and signal.
const fn w_exitcode(status: i32, sig: i32) -> i32 {
    (status << 8) | sig
}

/// Transition a process to zombie state, handling tracer logic.
///
/// If the process has a tracer (not its parent), sets TRACE_ZOMBIE and
/// notifies the tracer if it's waiting. Otherwise sets ZOMBIE and calls
/// check_parent. Matching C `zombify()` in `forkexit.c`.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. Caller must ensure exclusive access.
pub unsafe fn zombify(slot: usize) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return;
    }
    let tracer = rmp.mp_tracer;
    let parent = rmp.mp_parent;

    if tracer != NO_TRACER && tracer != parent {
        let rmp = unsafe { &mut *base.add(slot) };
        rmp.mp_flags |= TRACE_ZOMBIE;
        // If tracer is waiting, tell it.
        if rmp.mp_flags & WAITING != 0 {
            unsafe { tell_tracer(slot) };
        }
    } else {
        let rmp = unsafe { &mut *base.add(slot) };
        rmp.mp_flags |= ZOMBIE;
        unsafe { check_parent(slot, true) };
    }
}

/// Called when a child exits — handles parent notification.
///
/// If parent is EXITING: no-op. If parent is waiting: call tell_parent.
/// If try_cleanup and parent exists: call cleanup. Otherwise: send SIGCHLD.
///
/// # Safety
///
/// `child_slot` must be < `NR_PROCS`. Caller must ensure exclusive access.
pub unsafe fn check_parent(child_slot: usize, _try_cleanup: bool) {
    if child_slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let child = unsafe { &*base.add(child_slot) };
    if child.mp_flags & IN_USE == 0 {
        return;
    }
    let parent = child.mp_parent;
    if parent < 0 || parent as usize >= NR_PROCS {
        return;
    }
    let parent_rmp = unsafe { &*base.add(parent as usize) };
    if parent_rmp.mp_flags & IN_USE == 0 {
        return;
    }
    if parent_rmp.mp_flags & EXITING != 0 {
        return;
    }

    if unsafe { wait_test(parent as usize, child) } {
        unsafe { tell_parent(parent as usize, child_slot) };
        return;
    }

    // Parent is not waiting: leave the child as a zombie and signal the
    // parent. Matching C check_parent(): the child is only cleaned up when
    // the parent reaps it via waitpid (do_waitpid's free_proc + SYS_CLEAR).
    // Cleaning up here would destroy the zombie before the parent's waitpid
    // can find it, blocking the parent forever (the shell hangs on
    // `echo hi | cat` because echo exited before the shell's waitpid).
    unsafe { sig_proc(parent as usize, SIGCHLD, false, false) };
}

/// Tell a waiting parent that its child has exited.
///
/// Sends a reply to the parent's WAITPID call with the child's pid, its
/// `w_exitcode`-encoded status and its real uid, and marks the child
/// `TOLD_PARENT` (clearing `ZOMBIE`) so it cannot be reported a second time and
/// so `exit_restart` cleans the slot up once VFS replies. That marking is C
/// `tell_parent`'s, and it is what keeps a later `wait` from seeing the same
/// child again.
///
/// # Safety
///
/// `parent` and `child_slot` must be < `NR_PROCS`. The caller must ensure
/// exclusive access to the process table.
pub unsafe fn tell_parent(parent: usize, child_slot: usize) {
    if parent >= NR_PROCS || child_slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let child = unsafe { &*base.add(child_slot) };
    if child.mp_flags & IN_USE == 0 {
        return;
    }
    let pid = child.mp_pid;
    let status = w_exitcode(
        child.mp_exitstatus as i32,
        child.mp_sigstatus as i32 & 0o377,
    );
    let ruid = child.mp_realuid;

    let parent_rmp = unsafe { &mut *base.add(parent) };
    if parent_rmp.mp_flags & IN_USE == 0 {
        return;
    }
    parent_rmp.mp_flags &= !WAITING;
    let parent_ep = parent_rmp.mp_endpoint;

    // C tell_parent: the child is no longer a zombie to its parent.
    let child_mut = unsafe { &mut *base.add(child_slot) };
    child_mut.mp_flags = (child_mut.mp_flags & !ZOMBIE) | TOLD_PARENT;

    let mut reply_msg = Message {
        m_source: 0,
        m_type: OK,
        m_payload: unsafe { core::mem::zeroed() },
    };
    reply_msg.m_payload.m1.m1i1 = pid;
    reply_msg.m_payload.m1.m1i2 = status;
    reply_msg.m_payload.m1.m1i3 = ruid;

    let _ = unsafe {
        minix_rt::syscall2(
            minix_rt::SENDNB_CALL,
            parent_ep as u64,
            &mut reply_msg as *mut Message as u64,
        )
    };
}

/// Test whether a parent is waiting for a specific child.
///
/// # Safety
///
/// `parent` must be < `NR_PROCS`. The caller must ensure that no conflicting
/// mutable reference to the parent slot exists.
pub unsafe fn wait_test(parent: usize, child: &MProc) -> bool {
    if parent >= NR_PROCS {
        return false;
    }
    let base = MPROC.as_ptr();
    let parent_rmp = unsafe { &*base.add(parent) };
    if parent_rmp.mp_flags & IN_USE == 0 {
        return false;
    }
    // Parent must have WAITING flag set AND matching wpid (C wait_test:
    // parent_waiting && right_child — no ZOMBIE gate; a tracer waits on
    // stopped children too).
    if parent_rmp.mp_flags & WAITING == 0 {
        return false;
    }
    let wpid = parent_rmp.mp_wpid;
    wpid == -1 || wpid == child.mp_pid || -wpid == child.mp_procgrp
}

/// Tell the tracer that a traced child exited.
///
/// Sets TOLD_PARENT if child is ZOMBIE, replies to tracer with child PID
/// and w_exitcode(exitstatus, sigstatus&0377), clears WAITING on tracer.
/// Matching C `tell_tracer()` in `forkexit.c`.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. Caller must ensure exclusive access.
pub unsafe fn tell_tracer(slot: usize) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let child = unsafe { &*base.add(slot) };
    if child.mp_flags & IN_USE == 0 {
        return;
    }
    let tracer = child.mp_tracer;
    if tracer < 0 || tracer as usize >= NR_PROCS {
        return;
    }

    // C: rp->mp_flags |= TOLD_PARENT — the tracer was told about this
    // child; a later waitpid must not report it again.
    let child_mut = unsafe { &mut *base.add(slot) };
    child_mut.mp_flags |= TOLD_PARENT;

    let tracer_rmp = unsafe { &mut *base.add(tracer as usize) };
    if tracer_rmp.mp_flags & IN_USE == 0 {
        return;
    }
    tracer_rmp.mp_flags &= !WAITING;

    let mut reply_msg = Message {
        m_source: 0,
        m_type: OK,
        m_payload: unsafe { core::mem::zeroed() },
    };
    reply_msg.m_payload.m1.m1i1 = child.mp_pid;
    reply_msg.m_payload.m1.m1i2 = w_exitcode(
        child.mp_exitstatus as i32,
        child.mp_sigstatus as i32 & 0o377,
    );

    let _ = unsafe {
        minix_rt::syscall2(
            minix_rt::SENDNB_CALL,
            tracer_rmp.mp_endpoint as u64,
            &mut reply_msg as *mut Message as u64,
        )
    };
}

/// Clean up a zombie process slot.
///
/// Zeroes mp_pid, mp_flags, mp_child_utime, mp_child_stime and decrements
/// PROCS_IN_USE. Matching C `cleanup()` in `forkexit.c`.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. Caller must ensure exclusive access.
pub unsafe fn cleanup(slot: usize) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return;
    }
    rmp.mp_pid = 0;
    rmp.mp_flags = 0;
    rmp.mp_child_utime = 0;
    rmp.mp_child_stime = 0;
    PROCS_IN_USE.fetch_sub(1, Ordering::Relaxed);
}

/// Resolve `waitpid`'s pid argument the way C `do_waitpid` does: a pid of 0
/// means "any child in my process group", which is the negated group id.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`.
unsafe fn wait_pidarg(slot: usize, wpid: i32) -> i32 {
    if wpid != 0 {
        return wpid;
    }
    let base = MPROC.as_ptr();
    unsafe { -(*base.add(slot)).mp_procgrp }
}

/// Wait for a child process to exit.
///
/// `wpid` is the child PID to wait for, or -1 for any child. With `options`
/// & WNOHANG set, returns `Err(EAGAIN)` when no zombie child exists instead
/// of blocking (the caller turns a non-WNOHANG miss into a suspended wait).
///
/// On success returns `(pid, wait status, real uid)`. The status is
/// `w_exitcode`-encoded — the form `WIFEXITED`/`WEXITSTATUS` expect — matching
/// C `do_waitpid`, and the uid is the child's real uid, which `waitid` reports
/// as `si_uid` (PM still knows it at reap time).
///
/// # Safety
///
/// `parent` must be < `NR_PROCS` and refer to a valid in-use process. The
/// caller must ensure exclusive access to the process table.
pub unsafe fn do_waitpid(parent: usize, wpid: i32, options: i32) -> Result<(i32, i32, i32), i32> {
    if parent >= NR_PROCS {
        return Err(EINVAL);
    }
    let base = MPROC.as_ptr();
    // Safety: `parent < NR_PROCS` checked above.
    let parent_rmp = unsafe { &*base.add(parent) };
    if parent_rmp.mp_flags & IN_USE == 0 {
        return Err(EINVAL);
    }
    // C do_waitpid: 0 selects the caller's own process group.
    let pidarg = unsafe { wait_pidarg(parent, wpid) };

    // Scan for a waitable child: an exited (zombie) child, or — for a
    // tracer — a traced child that stopped (TRACE_STOPPED + a pending
    // sigtrace) or became a TRACE_ZOMBIE. Matching C do_waitpid().
    for i in 0..NR_PROCS {
        if i == parent {
            continue;
        }
        // Safety: `i < NR_PROCS` holds by loop bound.
        let child = unsafe { &*base.add(i) };
        if child.mp_flags & IN_USE == 0 {
            continue;
        }
        // Already reported to a tracer (C: TOLD_PARENT children are skipped).
        if child.mp_flags & TOLD_PARENT != 0 {
            continue;
        }
        let is_parent = child.mp_parent == parent as i32;
        let is_tracer = child.mp_tracer == parent as i32;
        if !is_parent && !is_tracer {
            continue;
        }
        // A tracer does not collect plain zombies of the real parent.
        if !is_parent && child.mp_flags & ZOMBIE != 0 {
            continue;
        }
        // C do_waitpid's pid test: a positive pid names one child, a value
        // below -1 names a process group, and -1 accepts any child.
        if pidarg > 0 && child.mp_pid != pidarg {
            continue;
        }
        if pidarg < -1 && -pidarg != child.mp_procgrp {
            continue;
        }
        if is_tracer {
            if child.mp_flags & TRACE_ZOMBIE != 0 {
                // Traced child exited: tell_tracer sends the reply, and the
                // real parent is notified like a normal zombie. The caller
                // must not reply again (EDONTREPLY).
                unsafe { tell_tracer(i) };
                unsafe { check_parent(i, true) };
                return Err(EDONTREPLY);
            }
            if child.mp_flags & TRACE_STOPPED != 0 {
                // Traced child stopped on a signal: report W_STOPCODE(sig).
                for sig in 1.._NSIG as i32 {
                    if child.mp_sigtrace.sigismember(sig) {
                        let child_mut = unsafe { &mut *base.add(i) };
                        child_mut.mp_sigtrace.sigdelset(sig);
                        return Ok((child.mp_pid, w_exitcode(sig, 0), child.mp_realuid));
                    }
                }
            }
        }
        if child.mp_flags & ZOMBIE != 0 {
            // Found a zombie child.
            let pid = child.mp_pid;
            let status = w_exitcode(
                child.mp_exitstatus as i32,
                child.mp_sigstatus as i32 & 0o377,
            );
            let ruid = child.mp_realuid;
            let child_ep = child.mp_endpoint;
            // Safety: `free_proc` requires exclusive access to the process
            // table, which the caller guarantees.
            unsafe {
                free_proc(i);
            }
            // Notify VM to free its Vmproc entry BEFORE SYS_CLEAR zeroes
            // the kernel's p_cr3: VM's vm_destroy resolves the table from
            // the kernel's CR3 (exec replaces it with a fresh root), so
            // the clear must not have run yet. Matching C: exit_restart()
            // calls vm_exit() (libsys/vm_exit.c) which uses _taskcall — a
            // synchronous SENDREC, so the notification is never dropped. A
            // SENDNB here fails silently (ENOTREADY) whenever VM is busy
            // mid-request, leaking the child's Vmproc; the next fork that
            // reuses this mproc slot then fails vmproc_alloc and the shell
            // hangs.
            let mut vm_exit_msg = [0u8; 64];
            vm_exit_msg[4..8].copy_from_slice(&(arch_common::com::VM_EXIT as i32).to_le_bytes());
            vm_exit_msg[8..12].copy_from_slice(&child_ep.to_le_bytes());
            let _ = unsafe {
                minix_rt::syscall2(
                    minix_rt::SENDREC_CALL,
                    arch_common::com::VM_PROC_NR as u64,
                    vm_exit_msg.as_mut_ptr() as u64,
                )
            };
            // Call SYS_CLEAR (kernel call 2) to free the kernel Proc entry
            // and page tables.  Matching C: cleanup() in forkexit.c.
            let mut clear_msg = [0u8; 64];
            clear_msg[8..12].copy_from_slice(&child_ep.to_le_bytes());
            let _ = minix_rt::kernel_call(2, &mut clear_msg);
            return Ok((pid, status, ruid));
        }
    }

    // No zombie child found. If WNOHANG was set, return EAGAIN so the
    // caller can keep going; otherwise the caller suspends the process and
    // waits for a child exit (EINTR marks the blocked-wait case).
    if options & WNOHANG != 0 {
        Err(EAGAIN)
    } else {
        Err(-4) // EINTR — no zombie child found
    }
}

// Signal handling

/// Check if a signal can be sent to a process and deliver it.
///
/// # Safety
///
/// The caller must ensure exclusive access to the process table while this
/// function runs.
pub unsafe fn check_sig(proc_id: i32, pgrp_ref: i32, signo: i32, ksig: bool) -> Result<(), i32> {
    let base = MPROC.as_ptr();
    let mut sent = 0;
    for i in 0..NR_PROCS {
        // Safety: `i < NR_PROCS` holds by loop bound.
        let rmp = unsafe { &*base.add(i) };
        if rmp.mp_flags & IN_USE == 0 {
            continue;
        }
        // Do not signal processes that are already exiting — re-entering
        // exit_proc on the same slot corrupts the table. Matching C
        // check_sig(): `if (signo == 0 || (rmp->mp_flags & EXITING)) continue;`.
        if rmp.mp_flags & EXITING != 0 {
            continue;
        }
        // C check_sig() selection:
        //   proc_id > 0  → specific pid
        //   proc_id == 0 → same process group as `pgrp_ref` (the signaled
        //                  process's group, set by process_ksig)
        //   proc_id == -1 → systemwide (PRIV_PROC slots are dropped inside
        //                  sig_proc, so servers are never touched)
        //   proc_id < -1 → -proc_id process group
        if proc_id > 0 && rmp.mp_pid != proc_id {
            continue;
        }
        if proc_id == 0 && rmp.mp_procgrp != pgrp_ref {
            continue;
        }
        if proc_id < -1 && rmp.mp_procgrp != -proc_id {
            continue;
        }
        // A process matched — kill(2) on an existing process succeeds even
        // if the disposition drops the signal. C counts matches and returns
        // OK when count > 0, ESRCH when nothing matched.
        sent += 1;
        // Send the signal. Matching C check_sig(): sig_proc with
        // trace=TRUE so a traced process diverts the signal to its tracer
        // (a kill(2)-triggered stop is how ptrace users stop their target).
        unsafe {
            sig_proc(i, signo, true, ksig);
        }
        // Specific pid: only one process may be signaled.
        if proc_id > 0 {
            break;
        }
    }
    if sent > 0 {
        Ok(())
    } else {
        Err(-3) // ESRCH
    }
}

/// Deliver a signal to a process.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. The caller must ensure exclusive access to
/// the target slot.
pub unsafe fn sig_proc(slot: usize, signo: i32, trace: bool, ksig: bool) {
    unsafe { sig_proc_inner(slot, signo, trace, ksig, 0) }
}

/// The body of `sig_proc`, plus where the handler should run: a non-zero `tid`
/// names one thread of `slot`'s process. Masks, pending and ignore stay per
/// process - only delivery is steerable, because PM never learned about threads.
unsafe fn sig_proc_inner(slot: usize, signo: i32, trace: bool, ksig: bool, tid: i32) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above.
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return;
    }

    if signo < 1 || signo >= _NSIG as i32 {
        return;
    }

    // Matching C sig_proc(): a traced process gets the signal diverted to
    // its tracer first, unless the signal is SIGKILL. The stop also stops
    // the child in the kernel and notifies a waiting tracer (trace_stop).
    if trace && rmp.mp_tracer != NO_TRACER && signo != SIGKILL {
        rmp.mp_sigtrace.sigaddset(signo);
        if rmp.mp_flags & TRACE_STOPPED == 0 {
            unsafe { trace_stop(slot, signo) };
        }
        return;
    }

    // System processes: PM never takes signals (C: "Always skip signals
    // for PM"). Other system processes are routed through the kernel in C
    // (sys_kill / SIGS_SIGNAL_RECEIVED), which this port does not implement;
    // skip them rather than terminate PM or a driver via the user-process
    // path.
    if rmp.mp_flags & PRIV_PROC != 0 {
        return;
    }

    // Kernel-sent signals from noign_sset (SIGILL, SIGSEGV, ...) may not be
    // ignored or blocked even if the process requested it.
    let badignore = ksig
        && NOIGN_SSET.sigismember(signo)
        && (rmp.mp_ignore.sigismember(signo) || rmp.mp_sigmask.sigismember(signo));

    // Explicitly ignored.
    if !badignore && rmp.mp_ignore.sigismember(signo) {
        return;
    }

    // Blocked: pend until unmasked; check_pending() delivers on unblock.
    if !badignore && rmp.mp_sigmask.sigismember(signo) {
        rmp.mp_sigpending.sigaddset(signo);
        if ksig {
            rmp.mp_ksigpending.sigaddset(signo);
        }
        return;
    }

    // Stopped for a debugger: pend (except SIGKILL) until the debugger
    // releases the process.
    if rmp.mp_flags & TRACE_STOPPED != 0 && signo != SIGKILL {
        rmp.mp_sigpending.sigaddset(signo);
        if ksig {
            rmp.mp_ksigpending.sigaddset(signo);
        }
        return;
    }

    // SIGSTOP stops the process.
    if signo == SIGSTOP {
        unsafe { stop_proc(slot) };
        return;
    }

    // Caught: ask the kernel to run the handler.
    if !badignore && rmp.mp_catch.sigismember(signo) {
        // Can't deliver while the process is in a PM→VFS round-trip; pend
        // and let restart_sigs deliver when the VFS reply arrives.
        if rmp.mp_flags & VFS_CALL != 0 {
            rmp.mp_sigpending.sigaddset(signo);
            if ksig {
                rmp.mp_ksigpending.sigaddset(signo);
            }
            return;
        }
        // Interrupt a blocked PM call (waitpid/sigsuspend) — matching C's
        // unpause: the process is stopped and its call released with EINTR.
        rmp.mp_flags &= !(WAITING | SIGSUSPENDED);
        rmp.mp_flags |= PROC_STOPPED;
        if unsafe { sig_send(slot, signo, tid) } {
            // The kernel set up the handler frame and resumed the process;
            // clear PM's stop mark (matching C sig_send → try_resume_proc).
            rmp.mp_flags &= !PROC_STOPPED;
            return;
        }
        // Delivery failed (bad handler address, unwritable stack) — the
        // process cannot catch the signal; fall through and terminate it.
    }

    // Default disposition is to ignore (SIGCHLD, SIGWINCH, SIGCONT, SIGINFO).
    // This is what makes check_parent() safe: a parent that is not waiting
    // gets SIGCHLD, which must be dropped here — pending it would make
    // check_pending() deliver it again, re-pend, and recurse forever.
    if !badignore && IGN_SSET.sigismember(signo) {
        return;
    }

    // Everything else terminates the process (SIGKILL reaches this point:
    // it can never be ignored, blocked, or caught).
    unsafe { sig_proc_exit(slot, signo) };
}

/// Ask the kernel to run a caught signal handler for a process.
///
/// Builds a 48-byte `struct sigmsg` (signo@0, mask@8, handler@24,
/// trampoline@32 — matching the C layout) in PM's space and calls
/// SYS_SIGSEND (kernel call 9). The target must be stopped (PROC_STOPPED);
/// the kernel captures its registers into a sigframe and resumes it at the
/// handler.
///
/// Returns `true` when the handler was set up; on failure the caller
/// terminates the process.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. The caller must ensure exclusive access to
/// the process table.
pub unsafe fn sig_send(slot: usize, signo: i32, tid: i32) -> bool {
    if slot >= NR_PROCS {
        return false;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return false;
    }

    let mut sigmsg = [0u8; arch_common::consts::SIGMSG_SIZE];
    sigmsg[0..4].copy_from_slice(&(signo as u32).to_ne_bytes());
    // Mask to restore on sigreturn: the current mask (the handled signal
    // was added at registration unless SA_NODEFER).
    let mask_bytes: [u8; 16] = rmp.mp_sigmask.bits[0].to_ne_bytes();
    sigmsg[8..24].copy_from_slice(&mask_bytes);
    sigmsg[24..32].copy_from_slice(&rmp.mp_sigreturn.to_ne_bytes());
    sigmsg[32..40].copy_from_slice(&rmp.mp_sigrestorer.to_ne_bytes());

    // The signal is no longer pending once delivered.
    let rmp = unsafe { &mut *base.add(slot) };
    rmp.mp_sigpending.sigdelset(signo);
    rmp.mp_ksigpending.sigdelset(signo);
    let endpoint = rmp.mp_endpoint;

    let mut kmsg = [0u8; 64];
    kmsg[arch_common::consts::SIGCALLS_ENDPT_OFF..arch_common::consts::SIGCALLS_ENDPT_OFF + 4]
        .copy_from_slice(&endpoint.to_ne_bytes());
    kmsg[arch_common::consts::SIGCALLS_SIGCTX_OFF..arch_common::consts::SIGCALLS_SIGCTX_OFF + 8]
        .copy_from_slice(&(sigmsg.as_ptr() as u64).to_ne_bytes());
    // 0 names the process, non-zero that thread of it: the kernel resolves the
    // tid through `find_thread_by_tid` and builds the frame on its registers.
    kmsg[arch_common::consts::SIGCALLS_TID_OFF..arch_common::consts::SIGCALLS_TID_OFF + 4]
        .copy_from_slice(&tid.to_ne_bytes());
    let r = minix_rt::kernel_call(9, &mut kmsg);
    r == 0
}

/// Handle do_kill request.
///
/// # Safety
///
/// The caller must ensure exclusive access to the process table.
pub unsafe fn do_kill(caller_slot: usize, pid: i32, signo: i32) -> Result<(), i32> {
    if signo < 0 || signo >= _NSIG as i32 {
        return Err(EINVAL);
    }

    // Permission check: only root (uid == 0) or the target process
    // owner may send a signal.
    let base = MPROC.as_ptr();
    let caller = unsafe { &*base.add(caller_slot) };
    let caller_uid = caller.mp_effuid;

    if caller_uid != 0 {
        // Non-root: find the target's UID and compare.
        // The target is specified by PID, not slot, so we scan.
        let mut target_uid = -1i32;
        for i in 0..NR_PROCS {
            let rmp = unsafe { &*base.add(i) };
            if rmp.mp_flags & IN_USE != 0 && rmp.mp_pid == pid {
                target_uid = rmp.mp_effuid;
                break;
            }
        }
        if caller_uid != target_uid {
            return Err(-1); // EPERM
        }
    }

    // Safety: caller guarantees exclusive access to the process table.
    unsafe { check_sig(pid, 0, signo, false) }
}

// Signal delivery infrastructure

const SIG_BLOCK: i32 = 0;
const SIG_UNBLOCK: i32 = 1;
const SIG_SETMASK: i32 = 2;
const SIG_INQUIRE: i32 = 3;
pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;
pub const SUSPEND: i32 = -998;
/// WNOHANG for waitpid — return immediately when no child has exited.
pub const WNOHANG: i32 = 1;

/// Terminate a process due to a signal.
///
/// Sets `mp_sigstatus` to the signal and exits with status 0, which is what C
/// `sig_proc_exit` does: the two halves of `w_exitcode` come from different
/// fields, so a signal death must not also land in the exit status.
///
/// The core-dump signals (SIGQUIT=3, SIGILL=4, SIGTRAP=5, SIGABRT=6,
/// SIGFPE=8, SIGSEGV=11) pass `dump_core` through; the flag is not yet
/// reflected in `mp_sigstatus` because VFS core dumps are not wired.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. Caller must ensure exclusive access to the
/// process table.
pub unsafe fn sig_proc_exit(slot: usize, signo: i32) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return;
    }
    rmp.mp_sigstatus = signo as i8;
    let dump_core = matches!(signo, 3 | 4 | 5 | 6 | 8 | 11);
    unsafe { exit_proc(slot, 0, dump_core) };
}

/// Stop a process by setting PROC_STOPPED and sending a SYS_STOP kernel call.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. Caller must ensure exclusive access.
pub unsafe fn stop_proc(slot: usize) {
    if slot >= NR_PROCS {
        return;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return;
    }
    rmp.mp_flags |= PROC_STOPPED;
    let endpoint = rmp.mp_endpoint;
    let mut data: i64 = 0;
    let _ = minix_rt::sys_trace(T_STOP, endpoint, 0, &mut data);
}

/// Deliver pending signals to a process.
///
/// Iterates `mp_sigpending`; for each signal not masked by `mp_sigmask`,
/// deletes it from the pending sets and delivers via `sig_proc`. If a
/// delivery sets VFS_CALL, delivery pauses until the VFS reply triggers
/// restart_sigs. Matching C `check_pending()` in `signal.c` (flat loop,
/// no recursion).
///
/// # Safety
///
/// The caller must ensure exclusive access to the process table.
pub unsafe fn check_pending(rmp: &mut MProc) {
    // Safety: called under exclusive access to process table.
    for signo in 1..(_NSIG as i32) {
        if !rmp.mp_sigpending.sigismember(signo) {
            continue;
        }
        if rmp.mp_sigmask.sigismember(signo) {
            continue;
        }
        // Matching C: preserve the ksig flag and delete from both sets.
        let ksig = rmp.mp_ksigpending.sigismember(signo);
        rmp.mp_sigpending.sigdelset(signo);
        rmp.mp_ksigpending.sigdelset(signo);
        // Deliver the signal. The slot is derived from `rmp`'s position
        // in the table — find it by scanning.
        let slot = {
            let base = MPROC.as_ptr();
            let mut found = NR_PROCS;
            for i in 0..NR_PROCS {
                if core::ptr::eq(unsafe { &*base.add(i) }, rmp) {
                    found = i;
                    break;
                }
            }
            found
        };
        if slot >= NR_PROCS {
            return;
        }
        unsafe { sig_proc(slot, signo, false, ksig) };
        // If the process now has VFS_CALL set, stop — the VFS reply will
        // call restart_sigs to continue delivery.
        if rmp.mp_flags & VFS_CALL != 0 {
            return;
        }
        // No recursion: sig_proc() may re-pend a blocked/traced signal,
        // and the loop re-checks it on a later iteration. Matching C
        // check_pending(), which is a flat loop.
    }
}

/// Check whether a process has any pending (non-masked) signals.
fn has_pending(rmp: &MProc) -> bool {
    for signo in 1..(_NSIG as i32) {
        if rmp.mp_sigpending.sigismember(signo) && !rmp.mp_sigmask.sigismember(signo) {
            return true;
        }
    }
    false
}

/// Restart signal delivery after a VFS/VM reply to an unpause request.
///
/// Delivers any ksigpending signals, then pending signals via check_pending.
/// Clears the VFS_CALL flag.
///
/// # Safety
///
/// The caller must ensure exclusive access to the process table.
pub unsafe fn restart_sigs(rmp: &mut MProc) {
    rmp.mp_flags &= !VFS_CALL;
    // Deliver kernel-signalled pending signals first.
    let slot = {
        let base = MPROC.as_ptr();
        let mut found = NR_PROCS;
        for i in 0..NR_PROCS {
            if core::ptr::eq(unsafe { &*base.add(i) }, rmp) {
                found = i;
                break;
            }
        }
        found
    };
    if slot >= NR_PROCS {
        return;
    }
    // Deliver ksigpending signals.
    for signo in 1..(_NSIG as i32) {
        if rmp.mp_ksigpending.sigismember(signo) {
            rmp.mp_ksigpending.sigdelset(signo);
            unsafe { sig_proc(slot, signo, false, true) };
        }
    }
    // Deliver remaining pending signals.
    if has_pending(rmp) {
        let base = MPROC.as_ptr();
        let rmp2 = unsafe { &mut *base.add(slot) };
        unsafe { check_pending(rmp2) };
    }
}

/// Apply a parsed sigaction (raw handler, mask, flags) to a process's signal
/// state. `SIG_IGN` sets `mp_ignore`, `SIG_DFL` clears both, anything else
/// registers a catch handler (`mp_catch` + `mp_sigreturn`).
///
/// The client's `sa_mask` is NOT applied to `mp_sigmask` at registration:
/// blocking the handled signal here would make it permanently undeliverable
/// (delivery-time masking — sa_mask + signo during the handler — is a
/// follow-up; the mask restores from the sigframe on sigreturn).
fn apply_action(rmp: &mut MProc, signo: i32, handler: u64, _mask_bits: u128, _flags: i32) {
    rmp.mp_ignore.sigdelset(signo);
    rmp.mp_catch.sigdelset(signo);

    if handler == SIG_DFL {
        // Default action — clear catch, keep ignore clear.
    } else if handler == SIG_IGN {
        rmp.mp_ignore.sigaddset(signo);
    } else {
        rmp.mp_catch.sigaddset(signo);
        rmp.mp_sigreturn = handler;
    }
}

/// Handle PM_SIGACTION — set or get signal action.
///
/// Message layout: m1i1=signo, m2l1=nact pointer, m2l2=oact pointer.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn do_sigaction(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let signo = unsafe { msg.m_payload.m1.m1i1 };
    let nact_ptr = unsafe { msg.m_payload.m2.m2l1 };
    let oact_ptr = unsafe { msg.m_payload.m2.m2l2 };
    // The sigreturn trampoline address (m2l3@40), passed by the client so
    // PM can build the sigframe for caught signals.
    let restorer = unsafe { msg.m_payload.m2.m2l3 };

    // SIGKILL and SIGSTOP cannot have their action changed.
    if signo == 9 || signo == 19 {
        return OK;
    }
    if signo < 1 || signo >= _NSIG as i32 {
        return EINVAL;
    }

    let base = MPROC.as_ptr();
    let caller_ep = unsafe { (*base.add(caller_slot)).mp_endpoint };
    let rmp = unsafe { &mut *base.add(caller_slot) };

    // If oact provided, read old action back.
    if oact_ptr != 0 {
        // Build old sigaction struct: handler(u64) + mask(16 bytes) + flags(i32) = 28 bytes
        let old_handler: u64 = if rmp.mp_catch.sigismember(signo) {
            rmp.mp_sigreturn
        } else if rmp.mp_ignore.sigismember(signo) {
            SIG_IGN
        } else {
            SIG_DFL
        };
        let _ = minix_rt::sys_vircopy(
            minix_rt::SELF,
            &old_handler as *const u64 as u64,
            caller_ep,
            oact_ptr as u64,
            8,
        );
        // Copy old mask (16 bytes) to oact_ptr + 8
        let old_mask = rmp.mp_sigmask;
        let _ = minix_rt::sys_vircopy(
            minix_rt::SELF,
            &old_mask as *const SigSet as u64,
            caller_ep,
            (oact_ptr as u64) + 8,
            16,
        );
        // Copy old flags (0 for now) to oact_ptr + 24
        let old_flags: i32 = 0;
        let _ = minix_rt::sys_vircopy(
            minix_rt::SELF,
            &old_flags as *const i32 as u64,
            caller_ep,
            (oact_ptr as u64) + 24,
            4,
        );
    }

    // If nact provided, read and apply new action.
    if nact_ptr != 0 {
        let mut sa_buf = [0u8; 28];
        let copy_r = minix_rt::sys_vircopy(
            caller_ep,
            nact_ptr as u64,
            minix_rt::SELF,
            sa_buf.as_mut_ptr() as u64,
            28,
        );
        if copy_r != 0 {
            return copy_r;
        }
        let handler = u64::from_ne_bytes(sa_buf[0..8].try_into().unwrap());
        let mask_bytes: [u8; 16] = sa_buf[8..24].try_into().unwrap();
        let mask_bits = u128::from_ne_bytes(mask_bytes);
        let flags = i32::from_ne_bytes(sa_buf[24..28].try_into().unwrap());

        apply_action(rmp, signo, handler, mask_bits, flags);
        // The restorer is only meaningful for a caught handler.
        rmp.mp_sigrestorer = restorer as u64;
    }

    OK
}

/// Handle PM_SIGPENDING — return the set of pending signals.
///
/// Message layout: m2l1 = set pointer (user buffer for SigSet).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn do_sigpending(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let set_ptr = unsafe { msg.m_payload.m2.m2l1 };
    if set_ptr == 0 {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let caller_ep = unsafe { (*base.add(caller_slot)).mp_endpoint };
    let rmp = unsafe { &*base.add(caller_slot) };
    let pending = rmp.mp_sigpending;
    // Merge ksigpending into the result — these are also pending signals.
    let mut result_set = pending;
    for signo in 1..(_NSIG as i32) {
        if rmp.mp_ksigpending.sigismember(signo) {
            result_set.sigaddset(signo);
        }
    }
    minix_rt::sys_vircopy(
        minix_rt::SELF,
        &result_set as *const SigSet as u64,
        caller_ep,
        set_ptr as u64,
        16,
    )
}

/// Handle PM_SIGPROCMASK — block, unblock, set, or get the signal mask.
///
/// Message layout: m1i1=how, m2l1=set pointer, m2l2=old_set pointer.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn do_sigprocmask(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let how = unsafe { msg.m_payload.m1.m1i1 };
    let set_ptr = unsafe { msg.m_payload.m2.m2l1 };
    let old_set_ptr = unsafe { msg.m_payload.m2.m2l2 };

    let base = MPROC.as_ptr();
    let caller_ep = unsafe { (*base.add(caller_slot)).mp_endpoint };
    let rmp = unsafe { &mut *base.add(caller_slot) };

    // Save old mask for return.
    let old_mask = rmp.mp_sigmask;

    if old_set_ptr != 0 {
        let _ = minix_rt::sys_vircopy(
            minix_rt::SELF,
            &old_mask as *const SigSet as u64,
            caller_ep,
            old_set_ptr as u64,
            16,
        );
    }

    if how == SIG_INQUIRE {
        return OK;
    }

    if set_ptr == 0 {
        return EINVAL;
    }

    // Read the new mask from caller.
    let mut mask_buf = [0u8; 16];
    let copy_r = minix_rt::sys_vircopy(
        caller_ep,
        set_ptr as u64,
        minix_rt::SELF,
        mask_buf.as_mut_ptr() as u64,
        16,
    );
    if copy_r != 0 {
        return copy_r;
    }
    let set_bits = u128::from_ne_bytes(mask_buf);
    let set = SigSet { bits: [set_bits] };

    match how {
        SIG_BLOCK => {
            // mask |= set
            for signo in 1..(_NSIG as i32) {
                if set.sigismember(signo) {
                    rmp.mp_sigmask.sigaddset(signo);
                }
            }
        }
        SIG_UNBLOCK => {
            // mask &= ~set
            for signo in 1..(_NSIG as i32) {
                if set.sigismember(signo) {
                    rmp.mp_sigmask.sigdelset(signo);
                }
            }
            // Newly unblocked signals may now be deliverable.
            if has_pending(rmp) {
                let slot = caller_slot;
                let base2 = MPROC.as_ptr();
                let rmp2 = unsafe { &mut *base2.add(slot) };
                unsafe { check_pending(rmp2) };
            }
        }
        SIG_SETMASK => {
            rmp.mp_sigmask = set;
            // After changing mask, check for newly deliverable pending signals.
            if has_pending(rmp) {
                let slot = caller_slot;
                let base2 = MPROC.as_ptr();
                let rmp2 = unsafe { &mut *base2.add(slot) };
                unsafe { check_pending(rmp2) };
            }
        }
        _ => return EINVAL,
    }

    OK
}

/// Handle PM_SIGSUSPEND — atomically replace signal mask and suspend.
///
/// Message layout: m2l1 = set pointer (new mask).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn do_sigsuspend(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let set_ptr = unsafe { msg.m_payload.m2.m2l1 };
    if set_ptr == 0 {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let caller_ep = unsafe { (*base.add(caller_slot)).mp_endpoint };
    let rmp = unsafe { &mut *base.add(caller_slot) };

    // Read the new mask from caller.
    let mut mask_buf = [0u8; 16];
    let copy_r = minix_rt::sys_vircopy(
        caller_ep,
        set_ptr as u64,
        minix_rt::SELF,
        mask_buf.as_mut_ptr() as u64,
        16,
    );
    if copy_r != 0 {
        return copy_r;
    }
    let set_bits = u128::from_ne_bytes(mask_buf);
    let set = SigSet { bits: [set_bits] };

    // Atomically: save old mask, set new mask, suspend.
    rmp.mp_sigmask2 = rmp.mp_sigmask;
    rmp.mp_sigmask = set;
    rmp.mp_flags |= SIGSUSPENDED;

    SUSPEND
}

/// Handle PM_SIGRETURN — restore the signal mask and CPU context after a
/// caught handler.
///
/// Message layout: m2l1 = pointer to the sigframe on the caller's stack.
/// PM restores `mp_sigmask` from the frame, then calls SYS_SIGRETURN so the
/// kernel restores the interrupted register state.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn do_sigreturn(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let caller_ep = unsafe { (*base.add(caller_slot)).mp_endpoint };
    let rmp = unsafe { &mut *base.add(caller_slot) };

    // The trampoline passes the sigframe address in m2l1.
    let scp = unsafe { msg.m_payload.m2.m2l1 } as u64;
    if scp == 0 {
        return EINVAL;
    }

    // Restore the signal mask from the frame (mask@SIGFRAME_MASK_OFF).
    let mut mask_buf = [0u8; 16];
    let copy_r = minix_rt::sys_vircopy(
        caller_ep,
        scp + arch_common::consts::sigframe::MASK_OFF as u64,
        minix_rt::SELF,
        mask_buf.as_mut_ptr() as u64,
        16,
    );
    if copy_r != 0 {
        return copy_r;
    }
    rmp.mp_sigmask = SigSet {
        bits: [u128::from_ne_bytes(mask_buf)],
    };
    rmp.mp_sigmask2 = SigSet::new();

    // Tell the kernel to restore the CPU context from the frame
    // (SYS_SIGRETURN = kernel call 10, m_sigcalls: endpt@16, sigctx@24).
    let endpoint = rmp.mp_endpoint;
    let mut kmsg = [0u8; 64];
    kmsg[arch_common::consts::SIGCALLS_ENDPT_OFF..arch_common::consts::SIGCALLS_ENDPT_OFF + 4]
        .copy_from_slice(&endpoint.to_le_bytes());
    kmsg[arch_common::consts::SIGCALLS_SIGCTX_OFF..arch_common::consts::SIGCALLS_SIGCTX_OFF + 8]
        .copy_from_slice(&scp.to_le_bytes());
    let _ = minix_rt::kernel_call(10, &mut kmsg);

    // Deliver any pending signals that are now unmasked.
    if has_pending(rmp) {
        let base = MPROC.as_ptr();
        let rmp2 = unsafe { &mut *base.add(caller_slot) };
        unsafe { check_pending(rmp2) };
    }

    OK
}

/// Process a kernel signal for a given process.
///
/// Called by `pm_server_main`'s NOTIFY_MESSAGE handler when the kernel
/// reports a signal via SYS_GETKSIG.
///
/// Returns the number of processes signaled.
///
/// # Safety
///
/// The caller must ensure exclusive access to the process table.
pub unsafe fn process_ksig(proc_nr_e: i32, signo: i32) -> i32 {
    let mut count = 0;

    match signo {
        2 | 3 | 28 | 29 => {
            // SIGINT, SIGQUIT, SIGWINCH, SIGINFO: the tty's sigchar already
            // targeted the specific reader (SYS_KILL(tty_incaller)), so
            // deliver to that process only. A group broadcast would also
            // hit the shell (no setpgid yet — the child inherits the
            // parent's pgrp), and delivering into the shell's waitpid
            // clears its SENDING/RECEIVING via do_sigsend without
            // completing the syscall, freezing it (observed: sigtest ^C
            // froze the shell mid-waitpid with an empty run queue).
            if let Some(slot) = unsafe { pm_isokendpt(proc_nr_e) } {
                unsafe { sig_proc(slot, signo, false, true) };
                count = 1;
            }
        }
        14 => {
            // SIGALRM: find the process with this endpoint.
            if let Some(slot) = unsafe { pm_isokendpt(proc_nr_e) } {
                unsafe { sig_proc(slot, signo, false, true) };
                count = 1;
            }
        }
        _ => {
            // Other signals (SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT, SIGKILL from the kernel,
            // ...): C `process_ksig` hands every one of them to `sig_proc` with `ksig = TRUE`
            // (`check_sig(id, signo, TRUE)`, `pm/signal.c`), and the only process states it
            // refuses are "gone" ones. This arm used to deliver only signals the kernel had
            // *not* already reported because PM had pended them itself, which dropped every
            // kernel signal that had not been pended first — so a process faulting on an
            // address no region covers was resumed and re-faulted for good (KNOWN_ISSUES 12,
            // measured: 174,215 SIGSEGVs caused, none delivered).
            if let Some(slot) = unsafe { pm_isokendpt(proc_nr_e) } {
                let base = MPROC.as_ptr();
                let rmp = unsafe { &*base.add(slot) };
                if rmp.mp_flags & (IN_USE | EXITING) == IN_USE {
                    unsafe { sig_proc(slot, signo, false, true) };
                    count = 1;
                }
            }
        }
    }

    count
}

/// Process one SYS_GETKSIG reply: deliver the pending signal bits via
/// `process_ksig`. Returns true when the reply is a pure exit (no pending
/// bits) — the caller must then run `exit_proc` with the reply's status.
///
/// The reply's pending bits are set only for signals (`cause_sig`) and the
/// status field only for exits (`sys_exit_handler`); the two never coincide
/// because `do_getksig` clears both in the same reply and a process cannot
/// run `exit()` while SIGNALED. Treating a signal-only reply as an exit
/// kills a process whose signal was ignored (observed with ^C / SIGINT).
///
/// # Safety
///
/// `process_ksig` bounds-checks the endpoint internally.
pub unsafe fn process_ksig_reply(endpt: i32, pending_bits: u128) -> bool {
    if pending_bits != 0 {
        // The kernel's cause_sig sets bit `sig` (1u128 << sig), not C's
        // sigaddset bit sig-1, so decode bit == signo.
        for signo in 1..(_NSIG as i32) {
            if pending_bits & (1u128 << (signo as usize)) != 0 {
                let _ = unsafe { process_ksig(endpt, signo) };
            }
        }
        false
    } else {
        true
    }
}

/// Try to unpause a process.
///
/// If process is WAITING or SIGSUSPENDED: sets PROC_STOPPED, sends
/// SYS_STOP kernel call, clears WAITING/SIGSUSPENDED, returns true.
/// If process has VFS_CALL flag: cannot unpause yet, returns false.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`. Caller must ensure exclusive access.
pub unsafe fn unpause(slot: usize) -> bool {
    if slot >= NR_PROCS {
        return false;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return false;
    }
    if rmp.mp_flags & VFS_CALL != 0 {
        return false;
    }
    if rmp.mp_flags & (WAITING | SIGSUSPENDED) != 0 {
        rmp.mp_flags |= PROC_STOPPED;
        let endpoint = rmp.mp_endpoint;
        let mut data: i64 = 0;
        let _ = minix_rt::sys_trace(T_STOP, endpoint, 0, &mut data);
        rmp.mp_flags &= !(WAITING | SIGSUSPENDED);
        return true;
    }
    false
}

// do_get / do_set — UID, GID, PID

/// Handle PM_GET* requests.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS` and refer to a valid in-use process. The
/// caller must ensure that no conflicting mutable reference exists for
/// this slot.
pub unsafe fn do_get(slot: usize, call_nr: i32) -> Result<i64, i32> {
    if slot >= NR_PROCS {
        return Err(EINVAL);
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above.
    let rmp = unsafe { &*base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return Err(EINVAL);
    }

    match call_nr {
        0 => {
            // PM_GETUID
            let euid = rmp.mp_effuid;
            Ok(((rmp.mp_realuid as i64) << 32) | (euid as i64 & 0xFFFF_FFFF))
        }
        1 => {
            // PM_GETGID
            let egid = rmp.mp_effgid;
            Ok(((rmp.mp_realgid as i64) << 32) | (egid as i64 & 0xFFFF_FFFF))
        }
        2 => {
            // PM_GETPID
            let ppid = if (rmp.mp_parent as usize) < NR_PROCS {
                // Safety: checked `rmp.mp_parent as usize < NR_PROCS` above.
                let pslot = unsafe { &*base.add(rmp.mp_parent as usize) };
                pslot.mp_pid
            } else {
                0
            };
            Ok(((rmp.mp_pid as i64) << 32) | (ppid as i64 & 0xFFFF_FFFF))
        }
        _ => Err(ENOSYS),
    }
}

/// Handle PM_SET* requests.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS` and refer to a valid in-use process. The
/// caller must ensure exclusive access to this slot.
/// Handle PM_SETUID/SETEUID/SETGID/SETEGID with C semantics
/// (`pm/getset.c do_set`): non-root may only set the id to the current
/// real id; root may set anything. PM_SETUID/SETGID change real+effective;
/// PM_SETEUID/SETEGID change effective only. On success returns the
/// `VFS_PM_*` message type the caller must forward to VFS.
pub unsafe fn do_set(slot: usize, call_nr: i32, new_id: i32) -> Result<u32, i32> {
    if slot >= NR_PROCS {
        return Err(EINVAL);
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above.
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return Err(EINVAL);
    }

    match call_nr {
        PM_SETUID | PM_SETEUID => {
            // C: if (mp_realuid != uid && mp_effuid != SUPER_USER) EPERM.
            if rmp.mp_realuid != new_id && rmp.mp_effuid != SUPER_USER {
                return Err(EPERM);
            }
            if call_nr == PM_SETUID {
                rmp.mp_realuid = new_id;
            }
            rmp.mp_effuid = new_id;
            Ok(arch_common::com::VFS_PM_SETUID)
        }
        PM_SETGID | PM_SETEGID => {
            // C: if (mp_realgid != gid && mp_effuid != SUPER_USER) EPERM.
            if rmp.mp_realgid != new_id && rmp.mp_effuid != SUPER_USER {
                return Err(EPERM);
            }
            if call_nr == PM_SETGID {
                rmp.mp_realgid = new_id;
            }
            rmp.mp_effgid = new_id;
            Ok(arch_common::com::VFS_PM_SETGID)
        }
        _ => Err(EINVAL),
    }
}

/// Handle PM_SETGROUPS (C `do_set`): root-only; copies the caller's group
/// list into `mp_sgroups` (gids are i32 in the port; C's gid_t is u16, so
/// values above 0xFFFF are rejected) and returns the `VFS_PM_SETGROUPS`
/// message type to forward.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS` and refer to a valid in-use process. On the
/// minix target, `ptr` must point to a caller-accessible array of
/// `ngroups` i32 gids.
pub unsafe fn do_setgroups(slot: usize, ngroups: i32, ptr: u64) -> Result<u32, i32> {
    if slot >= NR_PROCS {
        return Err(EINVAL);
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above.
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return Err(EINVAL);
    }
    if rmp.mp_effuid != SUPER_USER {
        return Err(EPERM);
    }
    if ngroups > NGROUPS_MAX as i32 || ngroups < 0 {
        return Err(EINVAL);
    }
    if ngroups > 0 && ptr == 0 {
        return Err(EFAULT);
    }
    if ngroups > 0 {
        #[cfg(target_os = "minix")]
        {
            let r = minix_rt::sys_vircopy(
                rmp.mp_endpoint,
                ptr,
                minix_rt::SELF,
                rmp.mp_sgroups.as_mut_ptr() as u64,
                (ngroups as usize) * core::mem::size_of::<i32>(),
            );
            if r != 0 {
                return Err(r);
            }
            for i in 0..ngroups as usize {
                if rmp.mp_sgroups[i] > 0xFFFF {
                    return Err(EINVAL);
                }
            }
        }
        #[cfg(not(target_os = "minix"))]
        {
            return Err(EINVAL); // host tests exercise the ngroups == 0 path
        }
    }
    for i in (ngroups.max(0) as usize)..NGROUPS_MAX {
        rmp.mp_sgroups[i] = 0;
    }
    rmp.mp_ngroups = ngroups.max(0);
    Ok(arch_common::com::VFS_PM_SETGROUPS)
}

// pm_isokendpt

/// Check if a process endpoint is valid, and give the PM slot it names.
///
/// Matching C `pm_isokendpt()` from `minix/servers/pm/utility.c`: the slot comes out of the
/// endpoint, and the slot only holds the sender if its stored endpoint *is* the sender's — the
/// generation check, which is what stops a reused slot's new process being taken for the old one.
///
/// There is no search here, and that is the point: PM's slot numbers are the kernel's process
/// numbers. `init_boot_procs` takes them from the kernel's image, `do_fork` asks the kernel for a
/// child's slot and the kernel honours it, and the kernel's answer is then what PM stores
/// (`handle_fork` records VM's reply, not a guess). A version of this that scanned the table for
/// the endpoint instead — which this was, for as long as the two allocators disagreed — would
/// paper over exactly that disagreement rather than report it, and the slot it returned would be
/// the one thing every other handler in this file is indexing with.
///
/// # Safety
///
/// The caller must ensure that no conflicting mutable reference to the
/// process table exists while this function reads the relevant slot.
pub unsafe fn pm_isokendpt(endpoint: i32) -> Option<usize> {
    let slot = kernel::table::endpoint_slot(endpoint);
    if slot < 0 || slot as usize >= NR_PROCS {
        return None;
    }
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above. Caller guarantees no conflicting mutable
    // reference for this slot.
    unsafe {
        let rmp = &*base.add(slot as usize);
        if rmp.mp_flags & IN_USE == 0 || rmp.mp_endpoint != endpoint {
            return None;
        }
    }
    Some(slot as usize)
}

/// Register a process PM did not create, at the slot its own endpoint names.
///
/// On the shipping arches there is nothing this function is for: PM creates every process it
/// serves (`fork`), and every other process it knows comes from the kernel's image table
/// (`init_boot_procs`, which is C's `sys_getimage` loop). A process the kernel has and the image
/// does not name — a wasm host spawning a program straight into a slot (§7 of
/// `.notes/arch_wasm32.md`) — is invisible to PM, and `PM_FORK` from one is dropped because
/// `pm_isokendpt` cannot place the sender.
///
/// A message from an endpoint is proof its process exists, and the endpoint says where: its
/// process number is the slot the kernel has that process in, which is the slot PM must use.
/// So the sender registers itself by sending, and nothing is asked of the kernel — the fact that
/// the kernel just delivered the message *is* the answer. What is deliberately not registered is
/// a sender whose slot PM already has in use: two processes in one slot is a misalignment, and
/// filling the table in would hide it rather than fix it. Hence `None`, and the caller reports.
///
/// Returns the slot, or `None` if the sender cannot be placed.
///
/// # Safety
///
/// The caller must ensure exclusive access to the process table.
pub unsafe fn pm_register_sender(endpoint: i32) -> Option<usize> {
    let slot = kernel::table::endpoint_slot(endpoint);
    if slot < 0 || slot as usize >= NR_PROCS {
        return None;
    }
    let slot = slot as usize;
    let base = MPROC.as_ptr();
    // Safety: `slot < NR_PROCS` checked above. Caller guarantees exclusion.
    let rmp = unsafe { &mut *base.add(slot) };
    if rmp.mp_flags & IN_USE != 0 {
        return None;
    }
    *rmp = MProc::zeroed();
    rmp.mp_flags = IN_USE
        | if endpoint < arch_common::com::INIT_PROC_NR {
            PRIV_PROC
        } else {
            0
        };
    rmp.mp_endpoint = endpoint;
    rmp.mp_pid = slot as i32 + 1;
    rmp.mp_magic = MP_MAGIC;
    PROCS_IN_USE.fetch_add(1, Ordering::Relaxed);
    Some(slot)
}

// Dispatch table + main loop

use arch_common::ipc::Message;
use arch_common::types::{PROC_EXEC_LEN, ProcTabEntry};

/// `getsysinfo(PM_PROC_NR, SI_PROC_TAB, ...)`, the code C's `do_getsysinfo` answers from PM's
/// table (`minix/sysinfo.h`). VFS answers the same code from its own fproc table
/// (`vfs/misc.rs`); the code is interpreted per server, which is how C's call works too.
const SI_PROC_TAB: i32 = 2;

/// PM call numbers (from `.refs/minix-3.3.0/minix/include/minix/callnr.h`).
pub const PM_BASE: i32 = 0x000;
pub const NR_PM_CALLS: usize = 48;

pub const PM_EXIT: i32 = PM_BASE + 1;
pub const PM_FORK: i32 = PM_BASE + 2;
pub const PM_WAITPID: i32 = PM_BASE + 3;
pub const PM_GETPID: i32 = PM_BASE + 4;
pub const PM_SETUID: i32 = PM_BASE + 5;
pub const PM_GETUID: i32 = PM_BASE + 6;
pub const PM_STIME: i32 = PM_BASE + 7;
pub const PM_PTRACE: i32 = PM_BASE + 8;
pub const PM_SETGROUPS: i32 = PM_BASE + 9;
pub const PM_GETGROUPS: i32 = PM_BASE + 10;
pub const PM_KILL: i32 = PM_BASE + 11;
pub const PM_SETGID: i32 = PM_BASE + 12;
pub const PM_GETGID: i32 = PM_BASE + 13;
pub const PM_EXEC: i32 = PM_BASE + 14;
pub const PM_SETSID: i32 = PM_BASE + 15;
pub const PM_GETPGRP: i32 = PM_BASE + 16;
pub const PM_ITIMER: i32 = PM_BASE + 17;
pub const PM_GETMCONTEXT: i32 = PM_BASE + 18;
pub const PM_SETMCONTEXT: i32 = PM_BASE + 19;
pub const PM_SIGACTION: i32 = PM_BASE + 20;
pub const PM_SIGSUSPEND: i32 = PM_BASE + 21;
pub const PM_SIGPENDING: i32 = PM_BASE + 22;
pub const PM_SIGPROCMASK: i32 = PM_BASE + 23;
pub const PM_SIGRETURN: i32 = PM_BASE + 24;
pub const PM_SYSUNAME: i32 = PM_BASE + 25;
pub const PM_GETPRIORITY: i32 = PM_BASE + 26;
pub const PM_SETPRIORITY: i32 = PM_BASE + 27;
pub const PM_GETTIMEOFDAY: i32 = PM_BASE + 28;
pub const PM_SETEUID: i32 = PM_BASE + 29;
pub const PM_SETEGID: i32 = PM_BASE + 30;
pub const PM_ISSETUGID: i32 = PM_BASE + 31;
pub const PM_GETSID: i32 = PM_BASE + 32;
pub const PM_CLOCK_GETRES: i32 = PM_BASE + 33;
pub const PM_CLOCK_GETTIME: i32 = PM_BASE + 34;
pub const PM_CLOCK_SETTIME: i32 = PM_BASE + 35;
pub const PM_GETRUSAGE: i32 = PM_BASE + 36;
pub const PM_REBOOT: i32 = PM_BASE + 37;
pub const PM_SVRCTL: i32 = PM_BASE + 38;
pub const PM_SPROF: i32 = PM_BASE + 39;
pub const PM_CPROF: i32 = PM_BASE + 40;
pub const PM_SRV_FORK: i32 = PM_BASE + 41;
pub const PM_SRV_KILL: i32 = PM_BASE + 42;
pub const PM_EXEC_NEW: i32 = PM_BASE + 43;
pub const PM_EXEC_RESTART: i32 = PM_BASE + 44;
pub const PM_GETEPINFO: i32 = PM_BASE + 45;
pub const PM_GETPROCNR: i32 = PM_BASE + 46;
pub const PM_GETSYSINFO: i32 = PM_BASE + 47;

/// OK / error constants matching MINIX conventions.
pub const OK: i32 = 0;
pub const EDONTREPLY: i32 = -201;

// M1 field indexes — unused but document the layout for reference
#[allow(dead_code)]
const M1_I1: usize = 0;
#[allow(dead_code)]
const M1_I2: usize = 1;
#[allow(dead_code)]
const M1_I3: usize = 2;
#[allow(dead_code)]
const M1_I4: usize = 3;

/// Type of a PM handler function.
#[allow(dead_code)]
type PmHandler = unsafe fn(caller_slot: usize, msg: &mut Message) -> i32;

/// Default stub for unimplemented PM calls.
///
/// # Safety
///
/// `_caller_slot` must be a valid process slot. `_msg` must point to a
/// valid message buffer.
pub unsafe fn no_sys(_caller_slot: usize, _msg: &mut Message) -> i32 {
    ENOSYS
}

/// Handler for PM_EXIT — terminate the current process.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_exit(caller_slot: usize, msg: &mut Message) -> i32 {
    let status = unsafe { msg.m_payload.m1.m1i1 };
    unsafe { exit_proc(caller_slot, status, false) };

    // The waiting parent is replied to inside exit_proc (zombify →
    // check_parent → tell_parent). A second reply here races with the
    // parent's next SENDREC: the kernel can deliver it into the parent's
    // stale receive buffer (REPLY_PEND set, p_getfrom_e stale), corrupting
    // the parent's stack (observed: shell jumped to garbage after the
    // second sigtest run). Matching C, exit_proc is the single reply path.
    unsafe { complete_exit(caller_slot) };

    EDONTREPLY
}

/// Invoke a kernel call on the SYSTEM task.
///
/// `call_nr` is the kernel call number (0 = SYS_FORK, 1 = SYS_EXEC, etc.).
/// `msg` should have payload fields set in `m_payload`.
/// On success, `msg.m_payload` contains the kernel's reply.
/// Returns 0 on success, negative error code on failure.
pub fn send_kernel_call(call_nr: i32, msg: &mut Message) -> i32 {
    #[cfg(target_os = "minix")]
    unsafe {
        // Message is 56 bytes, but kernel expects 64. Use a proper
        // 64-byte buffer to avoid stack corruption from the size mismatch.
        #[cfg(target_arch = "riscv64")]
        let buf: &mut [u8; 64] = {
            // On RISC-V a stack-local buffer here is clobbered between the
            // kernel_call return and the copy-back: SYS_GETKSIG's reply
            // decoded as zero (PM never saw the pending-signal map), so
            // caught signals were silently dropped. A static buffer is out
            // of the clobbered stack region. x86/aarch64 keep the stack
            // local (x86's reply handling depends on it; a static buffer
            // there broke GETKSIG decode too).
            static mut BUF: [u8; 64] = [0u8; 64];
            &mut *core::ptr::addr_of_mut!(BUF)
        };
        #[cfg(not(target_arch = "riscv64"))]
        let buf: &mut [u8; 64] = &mut [0u8; 64];
        let msg_size = core::mem::size_of::<Message>();
        // Copy Message into 64-byte buffer (first msg_size bytes).
        core::ptr::copy_nonoverlapping(
            msg as *const Message as *const u8,
            buf.as_mut_ptr(),
            msg_size,
        );
        let result = minix_rt::kernel_call(call_nr, buf);
        // Copy back the first msg_size bytes (avoids reading garbage
        // from bytes 56-63 that the kernel may have overwritten).
        core::ptr::copy_nonoverlapping(buf.as_ptr(), msg as *mut Message as *mut u8, msg_size);
        result
    }
    #[cfg(not(target_os = "minix"))]
    {
        let _ = (call_nr, msg);
        -12 // ENOMEM on host builds
    }
}

/// Handler for PM_FORK — create a child process.
///
/// Notifies VFS of the new child so VFS can copy the parent's file
/// descriptor table (Fproc) to the child slot.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
#[allow(unused_unsafe)]
/// Message field offsets for building VFS PM messages via raw buffer.
/// Matches the mess_7 layout: m_type at +4, m7_i1..m7_i5 at +8,+12,+16,+20,+24.
const VFS_MSG_TYPE_OFF: usize = 4;
const VFS_M7_I1_OFF: usize = 8;
const VFS_M7_I2_OFF: usize = 12;
#[allow(dead_code)]
const VFS_M7_I3_OFF: usize = 16;
#[allow(dead_code)]
const VFS_M7_I4_OFF: usize = 20;
#[allow(dead_code)]
const VFS_M7_I5_OFF: usize = 24;

// m7 pointer fields in the packed convention used by `crates/servers/src/vfs/pm.rs`
// (m7p1 @ 28, m7p2 @ 36 — the Rust port does not 8-align pointers after the
// five i32 fields). VFS_PM_EXEC uses these for PATH and FRAME.
const VFS_M7_P1_OFF: usize = 28;
const VFS_M7_P2_OFF: usize = 36;

// VFS_PM_EXEC_REPLY field offsets (VFS→PM, same packed convention):
//   type@4, endpt@8, status@12, partial@16, euid@20, egid@24, pc@28 (u64),
//   newsp@36 (u64)
const EXEC_REPLY_STATUS_OFF: usize = 12;
const EXEC_REPLY_PARTIAL_OFF: usize = 16;
const EXEC_REPLY_EUID_OFF: usize = 20;
const EXEC_REPLY_EGID_OFF: usize = 24;
const EXEC_REPLY_PC_OFF: usize = 28;
const EXEC_REPLY_NEWSP_OFF: usize = 36;

// m_lc_pm_exec (userland → PM) field offsets within the message payload
// (matches `mess_lc_pm_exec` in `.refs/minix-3.3.0/minix/include/minix/ipc.h`):
//   name@8 (u64), namelen@16 (u64), frame@24 (u64), framelen@32 (u64), ps_str@40 (u64)
const LC_EXEC_NAME_OFF: usize = 8;
const LC_EXEC_NAMELEN_OFF: usize = 16;
const LC_EXEC_FRAME_OFF: usize = 24;
const LC_EXEC_FRAMELEN_OFF: usize = 32;
const LC_EXEC_PS_STR_OFF: usize = 40;

/// Handle a PM_FORK request.
///
/// Performs the fork: creates a child MProc slot via `do_fork`, sends
/// VM_FORK to the VM server (which creates the child's kernel Proc entry
/// via SYS_FORK), then notifies VFS and returns the child PID.
///
/// Matching C: `do_fork()` in `minix/servers/pm/forkexit.c` with the
/// VM_FORK call order.
///
/// # Safety
///
/// - `caller_slot` must be a valid, in-use process slot.
/// - `msg` must point to a valid message buffer.
pub unsafe fn handle_fork(caller_slot: usize, msg: &mut Message) -> i32 {
    // The forking thread's tid (m1i2, written by userland fork()) so VM's
    // SYS_FORK can copy that thread's frame deterministically. 0 = main.
    let fork_tid = unsafe { msg.m_payload.m1.m1i2 };
    let result = unsafe { do_fork(caller_slot) };
    match result {
        Ok(child_slot) => {
            let base = MPROC.as_ptr();
            let parent_endpoint = unsafe { (*base.add(caller_slot)).mp_endpoint };
            let child_pid = unsafe { (*base.add(child_slot)).mp_pid };

            // Call VM via IPC to create child page table + kernel Proc entry.
            // Matching C: `vm_fork(rmp->mp_endpoint, next_child, &child_ep)`
            // in forkexit.c. VM's do_fork does deep-copy page table, COW setup,
            // and sys_fork() in kernel.
            let mut vm_msg = [0u8; 64];
            vm_msg[4..8].copy_from_slice(&(arch_common::com::VM_FORK as i32).to_le_bytes());
            vm_msg[8..12].copy_from_slice(&parent_endpoint.to_le_bytes()); // VMF_ENDPOINT
            vm_msg[12..16].copy_from_slice(&(child_slot as i32).to_le_bytes()); // VMF_SLOTNO
            vm_msg[16..20].copy_from_slice(&fork_tid.to_le_bytes()); // VMF_TID
            let vm_reply = unsafe {
                minix_rt::syscall2(
                    minix_rt::SENDREC_CALL,
                    arch_common::com::VM_PROC_NR as u64,
                    vm_msg.as_mut_ptr() as u64,
                )
            };
            // The SENDREC return is the source endpoint (always >= 0); the
            // reply status is m_type at bytes 4-8. Matching C: vm_fork()
            // returns the _taskcall reply type and do_fork() does
            // `if ((s = vm_fork(...)) != OK) return s;`. A failed VM fork
            // leaves m1i1 (= VMF_ENDPOINT, the parent endpoint) untouched,
            // so using it without checking m_type would record a garbage
            // child endpoint (observed: 10 = INIT's endpoint) and hang the
            // parent's waitpid forever.
            let vm_type = i32::from_le_bytes(vm_msg[4..8].try_into().unwrap_or([0; 4]));
            if vm_reply < 0 || vm_type != 0 {
                unsafe { free_proc(child_slot) };
                return if vm_type != 0 { vm_type } else { -1 };
            }
            let child_endpoint = i32::from_le_bytes(vm_msg[8..12].try_into().unwrap_or([0; 4]));
            unsafe {
                let mp = MPROC.as_ptr().add(child_slot);
                (*mp).mp_endpoint = child_endpoint;
            }

            // Notify VFS of the new child (matching C tell_vfs).
            let mut vfs_msg = [0u8; 64];
            vfs_msg[4..8]
                .copy_from_slice(&(arch_common::com::VFS_PM_RQ_BASE as i32 + 7).to_le_bytes());
            vfs_msg[8..12].copy_from_slice(&child_endpoint.to_le_bytes());
            vfs_msg[12..16].copy_from_slice(&parent_endpoint.to_le_bytes());
            vfs_msg[16..20].copy_from_slice(&child_pid.to_le_bytes());
            vfs_msg[20..24].copy_from_slice(&(-1i32).to_le_bytes()); // reuid
            vfs_msg[24..28].copy_from_slice(&(-1i32).to_le_bytes()); // regid
            let asend_result = unsafe {
                minix_rt::asynsend3(
                    arch_common::com::VFS_PROC_NR,
                    vfs_msg.as_ptr(),
                    arch_common::ipc::AMF_NOREPLY,
                )
            };
            if asend_result != 0 {
                unsafe { free_proc(child_slot) };
                return -1;
            }

            unsafe {
                let mp = MPROC.as_ptr().add(child_slot);
                (*mp).mp_flags |= VFS_CALL;
            }

            EDONTREPLY
        }
        Err(_) => -11,
    }
}

/// Handler for PM_WAITPID — wait for a child to exit.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
#[allow(unused_unsafe)]
pub unsafe fn handle_waitpid(caller_slot: usize, msg: &mut Message) -> i32 {
    let wpid = unsafe { msg.m_payload.m1.m1i1 };
    let options = unsafe { msg.m_payload.m1.m1i2 };
    let pidarg = unsafe { wait_pidarg(caller_slot, wpid) };
    match unsafe { do_waitpid(caller_slot, pidarg, options) } {
        Ok((pid, status, ruid)) => {
            unsafe {
                msg.m_payload.m1.m1i1 = pid;
                msg.m_payload.m1.m1i2 = status;
                msg.m_payload.m1.m1i3 = ruid;
            }
            OK
        }
        Err(EDONTREPLY) => EDONTREPLY, // tell_tracer already replied
        Err(EAGAIN) => EAGAIN,
        Err(_) => {
            // No zombie child found. Store the waitpid request and block.
            // Set mp_wpid so do_exit can find us when a child exits.
            let base = MPROC.as_ptr();
            unsafe {
                let rmp = &mut *base.add(caller_slot);
                rmp.mp_flags |= WAITING;
                rmp.mp_wpid = pidarg;
            }
            EDONTREPLY
        }
    }
}

/// Handler for PM_GETPID — return pid via m1i1, ppid via m1i2.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
#[allow(unused_unsafe)]
pub unsafe fn handle_getpid(caller_slot: usize, msg: &mut Message) -> i32 {
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(caller_slot) };
    let ppid = if (rmp.mp_parent as usize) < NR_PROCS {
        let parent = unsafe { &*base.add(rmp.mp_parent as usize) };
        parent.mp_pid
    } else {
        0
    };
    unsafe {
        msg.m_payload.m1.m1i1 = rmp.mp_pid;
        msg.m_payload.m1.m1i2 = ppid;
    }
    OK
}

/// Root uid/gid (C SUPER_USER).
const SUPER_USER: i32 = 0;

/// Forward a successful credential change to VFS (VFS_PM_SETUID/SETGID/
/// SETGROUPS) with the blocking-sendrec pattern PM uses for exec. Message
/// layout matches vfs/pm.rs: type @ 4, endpt @ 8, eid @ 12, rid @ 16 (u64
/// — for SETGROUPS this is the group-array pointer in PM's space).
#[cfg(target_os = "minix")]
unsafe fn forward_cred_to_vfs(msg_type: u32, endpt: i32, eid: i32, rid: u64) {
    let mut vfs_msg = [0u8; 64];
    vfs_msg[4..8].copy_from_slice(&(msg_type as i32).to_le_bytes());
    vfs_msg[8..12].copy_from_slice(&endpt.to_le_bytes());
    vfs_msg[12..16].copy_from_slice(&eid.to_le_bytes());
    vfs_msg[16..24].copy_from_slice(&rid.to_le_bytes());
    let _ = unsafe {
        minix_rt::syscall2(
            minix_rt::SENDREC_CALL,
            arch_common::com::VFS_PROC_NR as u64,
            vfs_msg.as_mut_ptr() as u64,
        )
    };
}

#[cfg(not(target_os = "minix"))]
unsafe fn forward_cred_to_vfs(_msg_type: u32, _endpt: i32, _eid: i32, _rid: u64) {}

/// Common tail for the four set*id handlers: apply `do_set` and forward
/// the VFS update on success.
unsafe fn setid_common(caller_slot: usize, call_nr: i32, new_id: i32) -> i32 {
    match unsafe { do_set(caller_slot, call_nr, new_id) } {
        Ok(fwd) => {
            let base = MPROC.as_ptr();
            let rmp = unsafe { &*base.add(caller_slot) };
            let (eid, rid) = match call_nr {
                PM_SETUID | PM_SETEUID => (rmp.mp_effuid, rmp.mp_realuid as u64),
                _ => (rmp.mp_effgid, rmp.mp_realgid as u64),
            };
            unsafe { forward_cred_to_vfs(fwd, rmp.mp_endpoint, eid, rid) };
            OK
        }
        Err(e) => e,
    }
}

/// Handler for PM_SETUID.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_setuid(caller_slot: usize, msg: &mut Message) -> i32 {
    let uid = unsafe { msg.m_payload.m1.m1i1 };
    unsafe { setid_common(caller_slot, PM_SETUID, uid) }
}

/// Handler for PM_SETEUID — effective uid only.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_seteuid(caller_slot: usize, msg: &mut Message) -> i32 {
    let uid = unsafe { msg.m_payload.m1.m1i1 };
    unsafe { setid_common(caller_slot, PM_SETEUID, uid) }
}

/// Handler for PM_SETGID.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_setgid(caller_slot: usize, msg: &mut Message) -> i32 {
    let gid = unsafe { msg.m_payload.m1.m1i1 };
    unsafe { setid_common(caller_slot, PM_SETGID, gid) }
}

/// Handler for PM_SETEGID — effective gid only.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_setegid(caller_slot: usize, msg: &mut Message) -> i32 {
    let gid = unsafe { msg.m_payload.m1.m1i1 };
    unsafe { setid_common(caller_slot, PM_SETEGID, gid) }
}

/// Handler for PM_SETGROUPS — root-only; the group list comes from the
/// caller's buffer (m1i1 = ngroups, raw[16..24] = pointer; C
/// `m_lc_pm_groups`).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer; on the minix target raw[16..24] must name a
/// caller-accessible group array when ngroups > 0.
pub unsafe fn handle_setgroups(caller_slot: usize, msg: &mut Message) -> i32 {
    let ngroups = unsafe { msg.m_payload.m1.m1i1 };
    let ptr = u64::from_le_bytes(
        unsafe { &msg.m_payload.raw[16..24] }
            .try_into()
            .unwrap_or([0; 8]),
    );
    match unsafe { do_setgroups(caller_slot, ngroups, ptr) } {
        Ok(fwd) => {
            let base = MPROC.as_ptr();
            let rmp = unsafe { &*base.add(caller_slot) };
            unsafe {
                forward_cred_to_vfs(
                    fwd,
                    rmp.mp_endpoint,
                    rmp.mp_ngroups,
                    rmp.mp_sgroups.as_ptr() as u64,
                );
            }
            OK
        }
        Err(e) => e,
    }
}

/// Handler for PM_GETGROUPS — m1i1 = ngroups (0 = count query),
/// raw[16..24] = pointer to the caller's gid array.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot; `msg` must point
/// to a valid message buffer. On the minix target, when `ngroups > 0`,
/// `ptr` must name a caller-accessible gid array large enough for
/// `ngroups` entries.
pub unsafe fn handle_getgroups(caller_slot: usize, msg: &mut Message) -> i32 {
    let ngroups = unsafe { msg.m_payload.m1.m1i1 };
    let ptr = u64::from_le_bytes(
        unsafe { &msg.m_payload.raw[16..24] }
            .try_into()
            .unwrap_or([0; 8]),
    );
    if ngroups > NGROUPS_MAX as i32 || ngroups < 0 {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(caller_slot) };
    if ngroups == 0 {
        // Count query (C: return mp_ngroups).
        msg.m_payload.m1.m1i1 = rmp.mp_ngroups;
        return OK;
    }
    if ngroups < rmp.mp_ngroups {
        return EINVAL; // asking for fewer groups than available
    }
    #[cfg(target_os = "minix")]
    {
        let r = minix_rt::sys_vircopy(
            minix_rt::SELF,
            rmp.mp_sgroups.as_ptr() as u64,
            rmp.mp_endpoint,
            ptr,
            (ngroups as usize) * core::mem::size_of::<i32>(),
        );
        if r != 0 {
            return r;
        }
        msg.m_payload.m1.m1i1 = rmp.mp_ngroups;
        OK
    }
    #[cfg(not(target_os = "minix"))]
    {
        let _ = (ptr, ngroups);
        EINVAL // host tests use the count query
    }
}

/// Handler for PM_GETSID — m1i1 = pid (0 = self); returns the target's
/// process group id.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot; `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_getsid(caller_slot: usize, msg: &mut Message) -> i32 {
    let pid = unsafe { msg.m_payload.m1.m1i1 };
    let base = MPROC.as_ptr();
    let target = if pid != 0 {
        let mut found = None;
        for i in 0..NR_PROCS {
            let p = unsafe { &*base.add(i) };
            if p.mp_flags & IN_USE != 0 && p.mp_pid == pid {
                found = Some(i);
                break;
            }
        }
        found
    } else {
        Some(caller_slot)
    };
    match target {
        Some(i) => {
            unsafe { msg.m_payload.m1.m1i1 = (*base.add(i)).mp_procgrp };
            OK
        }
        None => ESRCH,
    }
}

// ---- PM_SYSUNAME / PM_GETEPINFO / PM_GETPROCNR (J6 info calls) ----

/// uname strings served by PM_SYSUNAME (matching C `uts_tbl` in
/// `servers/pm/misc.c`). The kernel-arch / hostname / bus fields are
/// unsupported, as in C (NULL entries).
///
/// The constants carry their own NUL terminator: Rust byte strings do not
/// append one (unlike C), so `string.len()` below equals C's
/// `strlen(string) + 1`.
#[cfg(target_arch = "x86_64")]
const UTS_ARCH: &[u8] = b"x86_64\0";
#[cfg(target_arch = "riscv64")]
const UTS_ARCH: &[u8] = b"riscv64\0";
#[cfg(target_arch = "aarch64")]
const UTS_ARCH: &[u8] = b"aarch64\0";
#[cfg(target_arch = "wasm32")]
const UTS_ARCH: &[u8] = b"wasm32\0";
const UTS_MACHINE: &[u8] = UTS_ARCH;
const UTS_NODENAME: &[u8] = b"minix\0";
const UTS_RELEASE: &[u8] = b"\0";
const UTS_VERSION: &[u8] = b"\0";
const UTS_SYSNAME: &[u8] = b"Minix\0";

/// `_UTS_*` field indices and request codes (sys/utsname.h).
const UTS_GET: i32 = 0;
const UTS_MAX: usize = 9;

/// The uname string table (C `uts_tbl[]` in misc.c). NULL entries are
/// unsupported fields (kernel arch, hostname, bus).
fn uts_tbl() -> &'static [Option<&'static [u8]>] {
    &[
        Some(UTS_ARCH),     // _UTS_ARCH (0)
        None,               // _UTS_KERNEL (1)
        Some(UTS_MACHINE),  // _UTS_MACHINE (2)
        None,               // _UTS_HOSTNAME (3)
        Some(UTS_NODENAME), // _UTS_NODENAME (4)
        Some(UTS_RELEASE),  // _UTS_RELEASE (5)
        Some(UTS_VERSION),  // _UTS_VERSION (6)
        Some(UTS_SYSNAME),  // _UTS_SYSNAME (7)
        None,               // _UTS_BUS (8)
    ]
}

/// Handler for PM_SYSUNAME — copy one uname string to the caller.
///
/// Matching C: `do_sysuname()` in `servers/pm/misc.c`. Request
/// `mess_lc_pm_sysuname` (payload-relative offsets; the payload starts at
/// message byte 8 after m_source/m_type): req@m1i1, field@m1i2,
/// len@raw[8..16], value@raw[16..24]. Returns the number of bytes copied
/// (the reply m_type); `_UTS_SET` is unsupported (C has it `#if 0`'d too).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot; `msg` must point
/// to a valid message buffer. On the minix target, `value` must name a
/// caller-accessible buffer of at least `len` bytes.
pub unsafe fn handle_sysuname(caller_slot: usize, msg: &mut Message) -> i32 {
    let req = unsafe { msg.m_payload.m1.m1i1 };
    let field = unsafe { msg.m_payload.m1.m1i2 };
    let len = u64::from_le_bytes(
        unsafe { &msg.m_payload.raw[8..16] }
            .try_into()
            .unwrap_or([0; 8]),
    );
    let value = u64::from_le_bytes(
        unsafe { &msg.m_payload.raw[16..24] }
            .try_into()
            .unwrap_or([0; 8]),
    );
    if field < 0 || field as usize >= UTS_MAX {
        return EINVAL;
    }
    let Some(string) = uts_tbl()[field as usize] else {
        return EINVAL; // unsupported field
    };
    if req != UTS_GET {
        return EINVAL; // _UTS_SET not supported (matching C)
    }
    // The constants include their NUL, so n = string.len() matches C's
    // strlen(string) + 1, clamped to the caller's buffer size.
    let n = string.len().min(len as usize);
    let base = MPROC.as_ptr();
    let caller_ep = unsafe { (*base.add(caller_slot)).mp_endpoint };
    #[cfg(target_os = "minix")]
    {
        let r = minix_rt::sys_vircopy(minix_rt::SELF, string.as_ptr() as u64, caller_ep, value, n);
        if r != 0 {
            return r;
        }
    }
    #[cfg(not(target_os = "minix"))]
    {
        let _ = (caller_ep, value); // host tests validate the count path
    }
    n as i32
}

/// Ask SCHED which CPU `pick_cpu` recorded for `ep` (PM -> SCHED). Returns the
/// CPU, or -1 on any failure. PM is an allowed SCHED caller, which is why this
/// relay exists: a user process cannot call SCHED itself.
#[cfg(target_os = "minix")]
unsafe fn sched_cpu_of(ep: i32) -> i32 {
    let mut msg = Message {
        m_source: 0,
        m_type: crate::sched::SCHEDULING_QUERY,
        m_payload: unsafe { core::mem::zeroed() },
    };
    msg.m_payload.m2.m2i1 = ep;
    // SENDREC; SCHED answers with a plain SEND, so PM's receive half does not
    // cross SCHED's next receive.
    let r = unsafe {
        minix_rt::syscall2(
            48, // SYS_SENDREC
            arch_common::com::SCHED_PROC_NR as u64,
            &mut msg as *mut Message as u64,
        )
    } as i32;
    if r < 0 || msg.m_type != OK {
        return -1;
    }
    unsafe { msg.m_payload.m1.m1i1 }
}

/// Handler for PM_GETEPINFO — pid/uid/gid of the process at `endpt`.
///
/// Matching C: `do_getepinfo()` in `servers/pm/misc.c`. Request:
/// endpt@m1i1. Reply: uid@m1i1, gid@m1i2, and the pid as the reply
/// m_type (C returns `rmp->mp_pid`).
///
/// A self-query also carries the CPU SCHED recorded for the caller in
/// m1i3 (`diag placehint` reads it). This port only: a cross-process query
/// leaves it at -1, so existing callers and `eptest` are unchanged.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot; `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_getepinfo(caller_slot: usize, msg: &mut Message) -> i32 {
    let caller_ep = unsafe { (*MPROC.as_ptr().add(caller_slot)).mp_endpoint };
    // `-1` is the "this process" sentinel: a caller that does not know its own
    // endpoint (it cannot call SYS_GETINFO; the user privilege's call mask does
    // not allow it) asks about itself. `diag placehint` uses it.
    let mut ep = unsafe { msg.m_payload.m1.m1i1 };
    if ep == -1 {
        ep = caller_ep;
    }
    match unsafe { pm_isokendpt(ep) } {
        Some(slot) => {
            let rmp = unsafe { &*MPROC.as_ptr().add(slot) };
            msg.m_payload.m1.m1i1 = rmp.mp_effuid;
            msg.m_payload.m1.m1i2 = rmp.mp_effgid;
            // Only a self-query reports the placement: a process may learn its
            // own CPU but not another's, and it keeps eptest's cross queries
            // from each triggering a PM -> SCHED round trip.
            #[cfg(target_os = "minix")]
            let placed = if ep == caller_ep {
                unsafe { sched_cpu_of(ep) }
            } else {
                -1
            };
            #[cfg(not(target_os = "minix"))]
            let placed = {
                let _ = caller_ep;
                -1
            };
            msg.m_payload.m1.m1i3 = placed;
            rmp.mp_pid
        }
        None => ESRCH,
    }
}

/// Handler for PM_GETPROCNR — endpoint of the process with the given pid.
///
/// Matching C: `do_getprocnr()` in `servers/pm/misc.c`. Only RS may call
/// (the per-call ACL C applies to `who_e`). Request: pid@m1i1. Reply:
/// endpt@m1i1.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot; `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_getprocnr(caller_slot: usize, msg: &mut Message) -> i32 {
    let base = MPROC.as_ptr();
    let caller_ep = unsafe { (*base.add(caller_slot)).mp_endpoint };
    if caller_ep != arch_common::com::RS_PROC_NR {
        return EPERM;
    }
    let pid = unsafe { msg.m_payload.m1.m1i1 };
    for i in 0..NR_PROCS {
        let rmp = unsafe { &*base.add(i) };
        if rmp.mp_flags & IN_USE != 0 && rmp.mp_pid == pid {
            msg.m_payload.m1.m1i1 = rmp.mp_endpoint;
            return OK;
        }
    }
    ESRCH
}

/// Handler for PM_GETSYSINFO — hand a reader a table of the processes PM knows.
///
/// Matching C: `do_getsysinfo()` in `servers/pm/misc.c`, which copies the raw `mproc` array for
/// `SI_PROC_TAB`. The record here is `arch_common::types::ProcTabEntry` rather than `MProc`
/// itself: `MProc` lives in this crate, a filesystem server cannot depend on it, and a mirrored
/// copy would drift without anything failing to build. Request: what@12, where@16, size@24
/// (C's `mess_lsys_getsysinfo` union). Reply: OK, or EINVAL/EPERM.
///
/// Root only, as in C, and the size must be exactly one table: a caller that guessed wrong gets
/// an error rather than a truncated table.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot; `msg` must point to a valid message.
pub unsafe fn handle_getsysinfo(caller_slot: usize, msg: &mut Message) -> i32 {
    const WHAT_OFF: usize = 12;
    const WHERE_OFF: usize = 16;
    const SIZE_OFF: usize = 24;

    let base = MPROC.as_ptr();
    let caller = unsafe { &*base.add(caller_slot) };
    if caller.mp_effuid != SUPER_USER {
        return EPERM;
    }

    let raw = msg as *const Message as *const u8;
    let what = unsafe { core::ptr::read_unaligned(raw.add(WHAT_OFF).cast::<i32>()) };
    let where_ = unsafe { core::ptr::read_unaligned(raw.add(WHERE_OFF).cast::<u64>()) };
    let size = unsafe { core::ptr::read_unaligned(raw.add(SIZE_OFF).cast::<u64>()) };

    let len = core::mem::size_of::<ProcTabEntry>() * NR_PROCS;
    if what != SI_PROC_TAB || size != len as u64 {
        return EINVAL;
    }

    // One entry per slot, in slot order, with unused slots left empty (`flags` clear), so the
    // reader can iterate and filter. Built here because the caller's entry layout is not `MProc`'s.
    unsafe {
        let tab = &mut *PROC_TAB_BUF.get();
        for (i, entry) in tab.iter_mut().enumerate() {
            let rmp = &*base.add(i);
            *entry = proc_tab_entry(rmp);
        }
        minix_rt::sys_vircopy(
            minix_rt::SELF,
            tab.as_ptr() as u64,
            caller.mp_endpoint,
            where_,
            len,
        )
    }
}

/// One `MProc` as the table reader sees it.
///
/// `mp_name` is `[i8; PROC_NAME_LEN]` in this port's PM and `[u8; PROC_NAME_LEN]` in the record,
/// so the bytes are copied one at a time; a name that fills the field is not terminated and
/// `ProcTabEntry::name_str` then returns all of it.
fn proc_tab_entry(rmp: &MProc) -> ProcTabEntry {
    let mut name = [0u8; arch_common::types::PROC_NAME_LEN];
    for (k, b) in name.iter_mut().enumerate() {
        *b = rmp.mp_name[k] as u8;
    }
    ProcTabEntry {
        pid: rmp.mp_pid,
        ppid: rmp.mp_parent,
        endpoint: rmp.mp_endpoint,
        euid: rmp.mp_effuid,
        flags: rmp.mp_flags,
        name,
        exec: rmp.mp_exec,
    }
}

/// One table's worth of `ProcTabEntry`, assembled for `PM_GETSYSINFO`.
///
/// Static rather than a local: `NR_PROCS` entries are ~9 KiB, which is more than a server's
/// stack headroom should be asked for.
struct ProcTabBuf(UnsafeCell<[ProcTabEntry; NR_PROCS]>);
unsafe impl Sync for ProcTabBuf {}
impl ProcTabBuf {
    const fn new() -> Self {
        Self(UnsafeCell::new([ProcTabEntry::empty(); NR_PROCS]))
    }
    fn get(&self) -> *mut [ProcTabEntry; NR_PROCS] {
        self.0.get()
    }
}
static PROC_TAB_BUF: ProcTabBuf = ProcTabBuf::new();

// ---- PM_PTRACE (servers/pm/trace.c do_trace) ----

/// Handler for PM_PTRACE — process debugging control.
///
/// Matching C: `do_trace()` in `servers/pm/trace.c`. Request
/// `mess_lc_pm_ptrace`: pid@m1i1, req@m1i2, addr@raw[16..24],
/// data@raw[24..32]. Reply `mess_pm_lc_ptrace`: data@raw[8..16] (the
/// reply m_type is the status).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot; `msg` must point
/// to a valid message buffer. On the minix target, `addr`/`data` must
/// name caller-accessible memory where the request requires.
pub unsafe fn handle_trace(caller_slot: usize, msg: &mut Message) -> i32 {
    let pid = unsafe { msg.m_payload.m1.m1i1 };
    let req = unsafe { msg.m_payload.m1.m1i2 };
    let addr = u64::from_le_bytes(
        unsafe { &msg.m_payload.raw[16..24] }
            .try_into()
            .unwrap_or([0; 8]),
    );
    let mut data = i64::from_le_bytes(
        unsafe { &msg.m_payload.raw[24..32] }
            .try_into()
            .unwrap_or([0; 8]),
    );
    let base = MPROC.as_ptr();
    let who = unsafe { &*base.add(caller_slot) };
    // mp_tracer stores a slot index (C who_p), while IPC/copies need the
    // caller's endpoint.
    let who_ep = who.mp_endpoint;
    let who_slot = caller_slot as i32;

    // find_proc(pid): first in-use slot with that pid (C find_proc()).
    let find_proc = |pid: i32| -> Option<usize> {
        for i in 0..NR_PROCS {
            let p = unsafe { &*base.add(i) };
            if p.mp_flags & IN_USE != 0 && p.mp_pid == pid {
                return Some(i);
            }
        }
        None
    };
    // Write the reply data field (mess_pm_lc_ptrace.data, i64@8).
    let reply_data = |msg: &mut Message, v: i64| unsafe {
        msg.m_payload.raw[8..16].copy_from_slice(&v.to_le_bytes());
    };

    match req {
        T_OK => {
            // Enable tracing by this process's parent (the debugger's
            // pre-exec child).
            if who.mp_tracer != NO_TRACER {
                return EBUSY;
            }
            let who_mut = unsafe { &mut *base.add(caller_slot) };
            who_mut.mp_tracer = who.mp_parent;
            reply_data(msg, 0);
            return OK;
        }
        T_ATTACH => {
            let Some(child_slot) = find_proc(pid) else {
                return ESRCH;
            };
            let child = unsafe { &*base.add(child_slot) };
            if child.mp_flags & EXITING != 0 {
                return ESRCH;
            }
            // Non-root: uid/gid must match and the child must not be
            // setuid-tainted.
            if who.mp_effuid != SUPER_USER
                && (who.mp_effuid != child.mp_effuid
                    || who.mp_effgid != child.mp_effgid
                    || child.mp_effuid != child.mp_realuid
                    || child.mp_effgid != child.mp_realgid)
            {
                return EPERM;
            }
            // Only root may trace system servers.
            if who.mp_effuid != SUPER_USER && child.mp_flags & PRIV_PROC != 0 {
                return EPERM;
            }
            // System servers may not trace anyone (they use sys_trace()).
            if who.mp_flags & PRIV_PROC != 0 {
                return EPERM;
            }
            // Can't trace self, PM or VM.
            if child_slot == caller_slot
                || child.mp_endpoint == arch_common::com::PM_PROC_NR
                || child.mp_endpoint == arch_common::com::VM_PROC_NR
            {
                return EPERM;
            }
            // Can't trace a process that is already being traced.
            if child.mp_tracer != NO_TRACER {
                return EBUSY;
            }
            let child_mut = unsafe { &mut *base.add(child_slot) };
            child_mut.mp_tracer = who_slot;
            child_mut.mp_trace_flags = TO_NOEXEC;
            // SIGSTOP diverts to the tracer and stops the child.
            unsafe { sig_proc(child_slot, SIGSTOP, true, false) };
            reply_data(msg, 0);
            return OK;
        }
        T_STOP => {
            // Not exposed to user programs (C: use kill(2) instead).
            return EINVAL;
        }
        T_READB_INS | T_WRITEB_INS => {
            // Root-only text-segment byte access on any process.
            if who.mp_effuid != SUPER_USER {
                return EPERM;
            }
            let Some(child_slot) = find_proc(pid) else {
                return ESRCH;
            };
            let child = unsafe { &*base.add(child_slot) };
            if child.mp_flags & EXITING != 0 {
                return ESRCH;
            }
            let r = minix_rt::sys_trace(req, child.mp_endpoint, addr, &mut data);
            if r != 0 {
                return r;
            }
            reply_data(msg, data);
            return OK;
        }
        _ => {}
    }

    // All other calls: the child must be a traced, stopped child of the
    // caller.
    let Some(child_slot) = find_proc(pid) else {
        return ESRCH;
    };
    let child = unsafe { &*base.add(child_slot) };
    if child.mp_flags & EXITING != 0 {
        return ESRCH;
    }
    if child.mp_tracer != who_slot {
        return ESRCH;
    }
    if child.mp_flags & TRACE_STOPPED == 0 {
        return EBUSY;
    }

    match req {
        T_EXIT => {
            let child_mut = unsafe { &mut *base.add(child_slot) };
            child_mut.mp_flags |= TRACE_EXIT;
            // Defer the exit if a VFS call is pending; exit_restart runs it
            // when the VFS reply arrives.
            if child_mut.mp_flags & VFS_CALL != 0 {
                child_mut.mp_exitstatus = (data & 0xFF) as i8;
            } else {
                unsafe { exit_proc(child_slot, data as i32, false) };
                unsafe { complete_exit(child_slot) };
            }
            EDONTREPLY // the exit path replies to the tracer later
        }
        T_SETOPT => {
            let child_mut = unsafe { &mut *base.add(child_slot) };
            child_mut.mp_trace_flags = data as u32;
            reply_data(msg, 0);
            OK
        }
        T_GETRANGE | T_SETRANGE => {
            // Copy the ptrace_range struct from the caller, validate it,
            // then copy the range between caller and child.
            let mut pr: PtraceRange = unsafe { core::mem::zeroed() };
            let r = minix_rt::sys_vircopy(
                who_ep,
                addr,
                minix_rt::SELF,
                &mut pr as *mut _ as u64,
                core::mem::size_of::<PtraceRange>(),
            );
            if r != 0 {
                return r;
            }
            if pr.pr_space != TS_INS && pr.pr_space != TS_DATA {
                return EINVAL;
            }
            if pr.pr_size == 0 || pr.pr_size > i64::MAX as u64 {
                return EINVAL;
            }
            let r = if req == T_GETRANGE {
                minix_rt::sys_vircopy(
                    child.mp_endpoint,
                    pr.pr_addr as u64,
                    who_ep,
                    pr.pr_ptr,
                    pr.pr_size as usize,
                )
            } else {
                minix_rt::sys_vircopy(
                    who_ep,
                    pr.pr_ptr,
                    child.mp_endpoint,
                    pr.pr_addr as u64,
                    pr.pr_size as usize,
                )
            };
            if r != 0 {
                return r;
            }
            reply_data(msg, 0);
            OK
        }
        T_DETACH => {
            if data < 0 || data >= _NSIG as i64 {
                return EINVAL;
            }
            let child_mut = unsafe { &mut *base.add(child_slot) };
            child_mut.mp_tracer = NO_TRACER;
            // Let all tracer-pending signals through the filter.
            for i in 1.._NSIG as i32 {
                if child_mut.mp_sigtrace.sigismember(i) {
                    child_mut.mp_sigtrace.sigdelset(i);
                    let _ = unsafe { check_sig(child_mut.mp_pid, 0, i, false) };
                }
            }
            if data > 0 {
                unsafe { sig_proc(child_slot, data as i32, true, false) };
            }
            // Resume the child as if nothing ever happened.
            child_mut.mp_flags &= !TRACE_STOPPED;
            child_mut.mp_trace_flags = 0;
            unsafe { check_pending(child_mut) };
            // Kernel: clear SC_ACTIVE and clear P_STOP (C falls through to
            // the sys_trace tail with req = T_DETACH).
            let r = minix_rt::sys_trace(req, child_mut.mp_endpoint, addr, &mut data);
            if r != 0 {
                return r;
            }
            reply_data(msg, data);
            OK
        }
        T_RESUME | T_STEP | T_SYSCALL => {
            if data < 0 || data >= _NSIG as i64 {
                return EINVAL;
            }
            let child_mut = unsafe { &mut *base.add(child_slot) };
            if data > 0 {
                // Deliver the signal (not diverted — the child is being
                // released from the tracer's control).
                unsafe { sig_proc(child_slot, data as i32, false, false) };
            }
            // If other signals are waiting to be delivered to the tracer,
            // feign a successful resumption (the child stops again).
            let mut pending = false;
            for i in 1.._NSIG as i32 {
                if child_mut.mp_sigtrace.sigismember(i) {
                    pending = true;
                    break;
                }
            }
            if pending {
                reply_data(msg, 0);
                return OK;
            }
            child_mut.mp_flags &= !TRACE_STOPPED;
            unsafe { check_pending(child_mut) };
            // Kernel: resume / single-step / syscall-trace the child.
            let r = minix_rt::sys_trace(req, child_mut.mp_endpoint, addr, &mut data);
            if r != 0 {
                return r;
            }
            reply_data(msg, data);
            OK
        }
        _ => EINVAL,
    }
}

/// A traced process got a signal — stop it in the kernel and notify a
/// waiting tracer. Matching C `trace_stop()` in `servers/pm/trace.c`.
///
/// # Safety
///
/// `slot` must be < `NR_PROCS`; the caller must hold exclusive access to
/// the process table.
pub unsafe fn trace_stop(slot: usize, signo: i32) {
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(slot) };
    let tracer = rmp.mp_tracer;
    #[cfg(target_os = "minix")]
    let endpoint = rmp.mp_endpoint;
    // Kernel-side stop (P_STOP) + clear SC_TRACE/STEP. Host tests only
    // exercise the PM-side state (the kernel is a separate crate).
    #[cfg(target_os = "minix")]
    {
        let mut data: i64 = 0;
        let _ = minix_rt::sys_trace(T_STOP, endpoint, 0, &mut data);
    }
    let rmp = unsafe { &mut *base.add(slot) };
    rmp.mp_flags |= TRACE_STOPPED;
    if tracer >= 0 && (tracer as usize) < NR_PROCS && unsafe { wait_test(tracer as usize, rmp) } {
        rmp.mp_sigtrace.sigdelset(signo);
        let tracer_rmp = unsafe { &mut *base.add(tracer as usize) };
        tracer_rmp.mp_flags &= !WAITING; // tracer is no longer waiting
        // Reply to the tracer: pid@m1i1, W_STOPCODE(signo)@m1i2. Host
        // tests verify the state transitions above only.
        #[cfg(target_os = "minix")]
        {
            let mut reply_msg = Message {
                m_source: 0,
                m_type: OK,
                m_payload: unsafe { core::mem::zeroed() },
            };
            reply_msg.m_payload.m1.m1i1 = rmp.mp_pid;
            reply_msg.m_payload.m1.m1i2 = w_exitcode(signo, 0);
            let _ = unsafe {
                minix_rt::syscall2(
                    minix_rt::SENDNB_CALL,
                    tracer_rmp.mp_endpoint as u64,
                    &mut reply_msg as *mut Message as u64,
                )
            };
        }
    }
}

/// Handler for PM_ISSETUGID — 1 after a setuid/setgid exec (TAINTED).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_issetugid(caller_slot: usize, msg: &mut Message) -> i32 {
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(caller_slot) };
    msg.m_payload.m1.m1i1 = if rmp.mp_flags & TAINTED != 0 { 1 } else { 0 };
    OK
}

/// Handler for PM_GETGID — return real/effective GID.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_getgid(caller_slot: usize, msg: &mut Message) -> i32 {
    match unsafe { do_get(caller_slot, 1) } {
        Ok(val) => {
            let egid = (val & 0xFFFF_FFFF) as i32;
            let rgid = (val >> 32) as i32;
            msg.m_payload.m1.m1i1 = rgid;
            msg.m_payload.m1.m1i2 = egid;
            OK
        }
        Err(e) => e,
    }
}

/// Handler for PM_GETUID — return real/effective UID and GID.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
#[allow(unused_unsafe)]
pub unsafe fn handle_getuid(caller_slot: usize, msg: &mut Message) -> i32 {
    match unsafe { do_get(caller_slot, 0) } {
        Ok(val) => {
            let euid = (val & 0xFFFF_FFFF) as i32;
            let ruid = (val >> 32) as i32;
            unsafe {
                msg.m_payload.m1.m1i1 = ruid;
                msg.m_payload.m1.m1i2 = euid;
            }
            OK
        }
        Err(e) => e,
    }
}

/// Handler for PM_KILL — send a signal to a process.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
#[allow(unused_unsafe)]
pub unsafe fn handle_kill(caller_slot: usize, msg: &mut Message) -> i32 {
    let signo = unsafe { msg.m_payload.m1.m1i1 };
    let target_pid = unsafe { msg.m_payload.m1.m1i2 };
    let tid = unsafe { msg.m_payload.m1.m1i3 };
    // A tid means `pthread_kill`: the target is always a thread of the caller's
    // own process, so there is no pid to resolve and no permission to check.
    if tid != 0 {
        unsafe { sig_proc_inner(caller_slot, signo, false, false, tid) };
        return OK;
    }
    match unsafe { do_kill(caller_slot, target_pid, signo) } {
        Ok(()) => OK,
        Err(e) => e,
    }
}

/// Handler for PM_SIGACTION — set or get signal action.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_sigaction(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_sigaction(caller_slot, msg) }
}

/// Handler for PM_SIGPENDING — return pending signal set.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_sigpending(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_sigpending(caller_slot, msg) }
}

/// Handler for PM_SIGPROCMASK — block/unblock/set/get signal mask.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_sigprocmask(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_sigprocmask(caller_slot, msg) }
}

/// Handler for PM_SIGSUSPEND — replace signal mask and suspend.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_sigsuspend(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_sigsuspend(caller_slot, msg) }
}

/// Handler for PM_SIGRETURN — restore mask and kernel context.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_sigreturn(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_sigreturn(caller_slot, msg) }
}

/// Handler for PM_SETSID — create a new session.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `_msg` must point
/// to a valid message buffer.
#[allow(unused_unsafe)]
pub unsafe fn handle_setsid(caller_slot: usize, _msg: &mut Message) -> i32 {
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }
    if rmp.mp_procgrp == rmp.mp_pid {
        return -1;
    }
    rmp.mp_procgrp = rmp.mp_pid;
    OK
}

/// Slot of the in-use process with `pid`, if any.
///
/// # Safety
///
/// Must be called with exclusive access to the MProc table.
unsafe fn slot_of_pid(pid: i32) -> Option<usize> {
    let base = MPROC.as_ptr();
    for i in 0..NR_PROCS {
        let p = unsafe { &*base.add(i) };
        if p.mp_flags & IN_USE != 0 && p.mp_pid == pid {
            return Some(i);
        }
    }
    None
}

/// Handler for PM_GETPGRP — m1i1 = pid (0 = self); replies with the target's
/// process group in m1i1.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
#[allow(unused_unsafe)]
pub unsafe fn handle_getpgrp(caller_slot: usize, msg: &mut Message) -> i32 {
    let pid = unsafe { msg.m_payload.m1.m1i1 };
    let target = if pid == 0 {
        Some(caller_slot)
    } else {
        unsafe { slot_of_pid(pid) }
    };
    match target {
        Some(slot) => {
            let base = MPROC.as_ptr();
            unsafe {
                msg.m_payload.m1.m1i1 = (*base.add(slot)).mp_procgrp;
            }
            OK
        }
        None => ESRCH,
    }
}

/// `PRIO_PROCESS` — the only selector implemented, as in C `do_getsetpriority`.
const PRIO_PROCESS: i32 = 0;
/// `PRIO_MIN`
const PRIO_MIN: i32 = -20;
/// `PRIO_MAX`
const PRIO_MAX: i32 = 20;

/// Handler for PM_GETPRIORITY and PM_SETPRIORITY — get or set a nice value.
///
/// m1i1 = which, m1i2 = who (0 = self), m1i3 = prio (set only). A get returns
/// `mp_nice - PRIO_MIN`, i.e. the reply itself, which is how C's
/// `do_getsetpriority` answers: the C library subtracts `PRIO_MIN` back, and
/// the offset is what keeps a successful result from looking like an error.
///
/// `mp_nice` is recorded but not handed to the scheduler: the tree's
/// priority/queue mapping is still unwired (see the boot-proc priority note),
/// so this changes what `getpriority` reports, not the dispatch order.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn handle_priority(caller_slot: usize, msg: &mut Message) -> i32 {
    let which = unsafe { msg.m_payload.m1.m1i1 };
    let who = unsafe { msg.m_payload.m1.m1i2 };
    let prio = unsafe { msg.m_payload.m1.m1i3 };
    let is_get = msg.m_type == PM_GETPRIORITY;

    if which != PRIO_PROCESS {
        return EINVAL;
    }

    let target_slot = if who == 0 {
        caller_slot
    } else {
        match unsafe { slot_of_pid(who) } {
            Some(slot) => slot,
            None => return ESRCH,
        }
    };

    let base = MPROC.as_ptr();
    let caller = unsafe { &*base.add(caller_slot) };
    let target = unsafe { &*base.add(target_slot) };

    if caller.mp_effuid != SUPER_USER
        && caller.mp_effuid != target.mp_effuid
        && caller.mp_effuid != target.mp_realuid
    {
        return EPERM;
    }

    if is_get {
        return target.mp_nice - PRIO_MIN;
    }

    // Only root may make a process less nice, i.e. raise its priority.
    if target.mp_nice > prio && caller.mp_effuid != SUPER_USER {
        return EACCES;
    }

    unsafe {
        (*base.add(target_slot)).mp_nice = prio.clamp(PRIO_MIN, PRIO_MAX);
    }
    OK
}

/// Handler for PM_REBOOT — reboot the system.
///
/// # Safety
///
/// `caller_slot` must be a valid process slot. `_msg` must point to
/// a valid message buffer.
pub unsafe fn handle_reboot(_caller_slot: usize, _msg: &mut Message) -> i32 {
    #[cfg(target_os = "minix")]
    unsafe {
        // syscall1(NR_ABORT=27, 1) — kernel do_abort_handler with reboot.
        minix_rt::syscall1(27, 1);
    }
    OK
}

/// Handler for PM_EXEC — forward exec to VFS.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_exec(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_exec(caller_slot, msg) }
}

/// Handler for PM_EXEC_NEW — process exec info after VFS opens binary.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_newexec(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_newexec(caller_slot, msg) }
}

/// Handler for PM_EXEC_RESTART — complete exec with new entry point.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_execrestart(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_execrestart(caller_slot, msg) }
}

/// Handler for PM_GETTIMEOFDAY — return realtime clock.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_time(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_time(caller_slot, msg) }
}

/// Handler for PM_CLOCK_GETTIME — return a clock value (sec/nsec).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_clock_gettime(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_gettime(caller_slot, msg) }
}

/// Handler for PM_GETRUSAGE — return resource usage.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_rusage(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_getrusage(caller_slot, msg) }
}

/// Handler for PM_ITIMER — set/get interval timer.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn handle_itimer(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe { do_itimer(caller_slot, msg) }
}

/// Handler for PM_SRV_KILL — kill a server process.
///
/// # Safety
///
/// `caller_slot` must be a valid process slot.
pub unsafe fn handle_srv_kill(caller_slot: usize, msg: &mut Message) -> i32 {
    let pid = unsafe { msg.m_payload.m1.m1i1 };
    let signo = unsafe { msg.m_payload.m1.m1i2 };
    match unsafe { do_kill(caller_slot, pid, signo) } {
        Ok(()) => OK,
        Err(e) => e,
    }
}

/// Handler for PM_STIME — set system time.
///
/// # Safety
///
/// `_caller_slot` must be a valid process slot.
pub unsafe fn handle_stime(_caller_slot: usize, _msg: &mut Message) -> i32 {
    // Setting system time requires root — simplified stub.
    ENOSYS
}

/// The PM dispatch table.
/// Maps each PM call number to its handler function.
pub fn pm_dispatch(caller_slot: usize, msg: &mut Message) -> i32 {
    // Handle notifications (m_type == NOTIFY_MESSAGE).
    if msg.m_type == arch_common::com::NOTIFY_MESSAGE as i32 {
        // Check for pending process exits and kernel signals
        // via SYS_GETKSIG (kernel call 7).
        loop {
            let mut kmsg = Message {
                m_source: 0,
                m_type: 0,
                m_payload: unsafe { core::mem::zeroed() },
            };
            let result = send_kernel_call(7, &mut kmsg); // SYS_GETKSIG
            if result != 0 {
                break;
            }
            // SYS_GETKSIG reply: endpoint at kernel msg[16] = m1i3,
            // exit status at kernel msg[24] = m1i5.
            let endpt = unsafe { kmsg.m_payload.m1.m1i3 };
            // Kernel writes system::NONE (31743, not arch_common::endpoint::NONE)
            // as the sentinel for "no more pending".  Both -1 and 31743 are checked.
            if endpt == -1 || endpt == 31743 {
                break; // NONE sentinel — no more pending
            }

            // Reconstruct pending signal bitmask from scattered message fields.
            let b0 = (kmsg.m_source as u32) as u128;
            let b1 = (kmsg.m_type as u32) as u128;
            let b2 = (unsafe { kmsg.m_payload.m1.m1i1 } as u32) as u128;
            let b3 = (unsafe { kmsg.m_payload.m1.m1i2 } as u32) as u128;
            let pending_bits: u128 = b0 | (b1 << 32) | (b2 << 64) | (b3 << 96);

            // Process kernel signals from the pending bitmask.
            if pending_bits != 0 {
                // The kernel's cause_sig sets bit `sig` (1u128 << sig), not
                // C's sigaddset bit sig-1, so decode bit == signo.
                for signo in 1..(_NSIG as i32) {
                    if pending_bits & (1u128 << (signo as usize)) != 0 {
                        let _ = unsafe { process_ksig(endpt, signo) };
                    }
                }
            }

            let exit_status = unsafe { kmsg.m_payload.m1.m1i5 };
            // Find the MProc slot for this endpoint.
            if let Some(slot) = unsafe { pm_isokendpt(endpt) } {
                unsafe { exit_proc(slot, exit_status, false) };
                unsafe { complete_exit(slot) };

                // Check if any parent is waiting for this child (waitpid).
                // The parent set mp_wpid in handle_waitpid when returning
                // EDONTREPLY. The waiting parent is replied to inside
                // exit_proc (zombify → check_parent → tell_parent), the
                // single reply path — a second reply here would race with
                // the parent's next SENDREC and corrupt its stale receive
                // buffer (see handle_exit).
            }
        }
        return unsafe { no_sys(caller_slot, msg) };
    }
    let call_nr = msg.m_type;
    let idx = (call_nr - PM_BASE) as usize;
    match idx {
        1 => unsafe { handle_exit(caller_slot, msg) },
        2 => unsafe { handle_fork(caller_slot, msg) },
        3 => unsafe { handle_waitpid(caller_slot, msg) },
        4 => unsafe { handle_getpid(caller_slot, msg) },
        5 => unsafe { handle_setuid(caller_slot, msg) },
        6 => unsafe { handle_getuid(caller_slot, msg) },
        7 => unsafe { handle_stime(caller_slot, msg) }, // PM_STIME
        8 => unsafe { handle_trace(caller_slot, msg) }, // PM_PTRACE
        9 => unsafe { handle_setgroups(caller_slot, msg) }, // PM_SETGROUPS
        10 => unsafe { handle_getgroups(caller_slot, msg) }, // PM_GETGROUPS
        11 => unsafe { handle_kill(caller_slot, msg) },
        12 => unsafe { handle_setgid(caller_slot, msg) }, // PM_SETGID
        13 => unsafe { handle_getgid(caller_slot, msg) }, // PM_GETGID
        14 => unsafe { handle_exec(caller_slot, msg) },
        15 => unsafe { handle_setsid(caller_slot, msg) },
        16 => unsafe { handle_getpgrp(caller_slot, msg) },
        17 => unsafe { handle_itimer(caller_slot, msg) }, // PM_ITIMER
        20 => unsafe { handle_sigaction(caller_slot, msg) },
        21 => unsafe { handle_sigsuspend(caller_slot, msg) },
        22 => unsafe { handle_sigpending(caller_slot, msg) },
        23 => unsafe { handle_sigprocmask(caller_slot, msg) },
        24 => unsafe { handle_sigreturn(caller_slot, msg) },
        25 => unsafe { handle_sysuname(caller_slot, msg) }, // PM_SYSUNAME
        26 => unsafe { handle_priority(caller_slot, msg) }, // PM_GETPRIORITY
        27 => unsafe { handle_priority(caller_slot, msg) }, // PM_SETPRIORITY
        28 => unsafe { handle_time(caller_slot, msg) },     // PM_GETTIMEOFDAY
        29 => unsafe { handle_seteuid(caller_slot, msg) },  // PM_SETEUID
        30 => unsafe { handle_setegid(caller_slot, msg) },  // PM_SETEGID
        31 => unsafe { handle_issetugid(caller_slot, msg) }, // PM_ISSETUGID
        32 => unsafe { handle_getsid(caller_slot, msg) },   // PM_GETSID
        34 => unsafe { handle_clock_gettime(caller_slot, msg) }, // PM_CLOCK_GETTIME
        35 => unsafe { handle_clock_settime(caller_slot, msg) }, // PM_CLOCK_SETTIME
        36 => unsafe { handle_rusage(caller_slot, msg) },   // PM_GETRUSAGE
        37 => unsafe { handle_reboot(caller_slot, msg) },   // PM_REBOOT
        42 => unsafe { handle_srv_kill(caller_slot, msg) }, // PM_SRV_KILL
        43 => unsafe { handle_newexec(caller_slot, msg) },  // PM_EXEC_NEW
        44 => unsafe { handle_execrestart(caller_slot, msg) }, // PM_EXEC_RESTART
        45 => unsafe { handle_getepinfo(caller_slot, msg) }, // PM_GETEPINFO
        46 => unsafe { handle_getprocnr(caller_slot, msg) }, // PM_GETPROCNR
        47 => unsafe { handle_getsysinfo(caller_slot, msg) }, // PM_GETSYSINFO
        _ => unsafe { no_sys(caller_slot, msg) },
    }
}

/// Handle a VFS reply message (VFS_PM_FORK_REPLY, etc.).
///
/// Matching C: `handle_vfs_reply()` in `servers/pm/main.c`.
/// Called from the main loop when a message arrives from VFS_PROC_NR
/// with a type in the VFS_PM_RS range (0x980..0x9BF).
///
/// For VFS_PM_FORK_REPLY, sends OK to the child and PID to the parent,
/// matching the C flow in forkexit.c case VFS_PM_FORK_REPLY.
///
/// # Safety
///
/// - `_vfs_ep` must be VFS_PROC_NR.
/// - `msg` must point to a valid 64-byte message buffer.
/// - Must be called with exclusive access to the MProc table.
pub unsafe fn handle_vfs_reply(_vfs_ep: i32, msg: &mut Message) {
    let call_nr = msg.m_type;

    // The shutdown's reply, not a process's. VFS sends it after its sync and
    // unmount, and what its payload carries is the count of filesystems it could
    // not unmount (C sends a zeroed message here and aborts the kernel on it).
    // Nothing is waiting for it: the shutdown is VFS's, and the process replies
    // below would read that count as the endpoint of a process that has a VFS
    // call in flight.
    if call_nr as u32 == arch_common::com::VFS_PM_REBOOT_REPLY {
        return;
    }

    // Look up the process associated with this reply.
    //
    // Both kinds of reply name it: VFS echoes back the endpoint PM sent it, in `mess_7.m7_i1`
    // (offset 8), so this is the same endpoint lookup every other message goes through.
    //
    // This used to be a scan for whichever process had `VFS_CALL` set, on the grounds that the
    // message was clobbered on the way back by the kernel's x86 `iretq` frame. That is not what
    // happens on this port — the kernel writes the reply into PM's own delivery buffer — and a
    // scan cannot answer the question at all when two processes are mid-round-trip: it takes the
    // *first* slot with the flag, and the `restart_sigs` below then clears the flag on that one.
    // So an exit reply for one process would clear a live fork's flag, and the fork's own reply
    // would find no `VFS_CALL` holder left to reply to: the parent blocks on `fork` forever. The
    // scan stays as the fallback for a reply that names an endpoint PM cannot place.
    let base = MPROC.as_ptr();
    let reply_ep = unsafe { msg.m_payload.m1.m1i1 };
    let proc_n = match unsafe { pm_isokendpt(reply_ep) } {
        Some(n) => Some(n),
        None => (0..NR_PROCS).find(|&i| {
            let rmp = unsafe { &*base.add(i) };
            rmp.mp_flags & VFS_CALL != 0
        }),
    };
    let proc_n = match proc_n {
        Some(n) => n,
        None => return, // no pending VFS call — nothing to do
    };
    // What the child is called. The process's own endpoint, which for a fork reply is the one VFS
    // echoed back: the slot is not enough, because an endpoint carries the generation the *kernel*
    // assigned (`handle_fork` records it from VM's reply) and encoding one from the slot
    // (`slot | 0x8000`) is a guess that is right the first time a slot is used and wrong every
    // time after.
    let proc_e = unsafe { (*base.add(proc_n)).mp_endpoint };

    // Clear VFS_CALL and re-deliver any signals that pended while the
    // process was in a PM→VFS round-trip (matching C: check_pending on the
    // VFS reply). Without the re-delivery, a caught signal that arrived
    // during the fork's VFS window was pended by sig_proc's VFS_CALL guard
    // and never delivered — the child stayed blocked forever (RISC-V ^C
    // on a freshly-forked sigtest hung: K/G/E fired but sigsend never ran).
    let rmp_mut = unsafe { &mut *base.add(proc_n) };
    unsafe { restart_sigs(rmp_mut) };
    let rmp = unsafe { &*base.add(proc_n) };

    match call_nr as u32 {
        arch_common::com::VFS_PM_FORK_REPLY => {
            let parent_slot = rmp.mp_parent;
            let child_pid = rmp.mp_pid;

            // Ask SCHED to schedule the child (C's `sched_start_user`): SCHED
            // inherits the parent's priority and time slice, picks the CPU and
            // applies it with SYS_SCHEDULE. SCHED is placement-only, so it must
            // not also set `p_scheduler`. A system process has no SCHED slot to
            // inherit from, so its child inherits from init instead (C's
            // `sched_start_user` and the `mp_scheduler == SCHED` fix-up for a
            // `PRIV_PROC` parent in `do_fork`).
            let init_e = unsafe { (*base.add(arch_common::com::INIT_PROC_NR as usize)).mp_endpoint };
            let inherit_from = if parent_slot >= 0 && (parent_slot as usize) < NR_PROCS {
                let parent_rmp = unsafe { &*base.add(parent_slot as usize) };
                if parent_rmp.mp_flags & PRIV_PROC != 0 {
                    init_e
                } else {
                    parent_rmp.mp_endpoint
                }
            } else {
                init_e
            };

            let mut sched_msg = Message {
                m_source: 0,
                m_type: crate::sched::SCHEDULING_INHERIT,
                m_payload: unsafe { core::mem::zeroed() },
            };
            sched_msg.m_payload.m2.m2i1 = proc_e;
            sched_msg.m_payload.m2.m2i2 = inherit_from;
            // The child's nice ceiling: the arch user priority, so
            // `balance_queues` never pulls it above the queue it inherited
            // (C passes USER_Q, which equals C's SRV_Q).
            sched_msg.m_payload.m2.m2i3 = arch_common::com::USER_PRIORITY as i32;
            sched_msg.m_payload.m2.m2l1 = crate::sched::DEFAULT_USER_TIME_SLICE as i64;
            // SENDREC, matching C's `_taskcall`. SCHED answers with a plain
            // SEND, so PM's receive half does not cross SCHED's next receive.
            // The call returns the sender endpoint when the send and receive
            // succeed; the status is in the reply's `m_type`, and a negative
            // return is an IPC failure with no reply.
            let send_ret = unsafe {
                minix_rt::syscall2(
                    48, // SYS_SENDREC
                    arch_common::com::SCHED_PROC_NR as u64,
                    &mut sched_msg as *mut Message as u64,
                )
            } as i32;
            let sched_result = if send_ret < 0 { send_ret } else { sched_msg.m_type };

            if sched_result != OK {
                // Scheduling failed: tear the child down and fail the fork (C).
                unsafe { free_proc(proc_n) };
            } else {
                // Wake the child (C: `reply(proc_n, OK)`). It waits in the
                // receive half of the SENDREC it inherited from the parent, and
                // this send is what enqueues it on the CPU SCHED chose.
                #[cfg(not(target_arch = "riscv64"))]
                {
                    let mut child_reply = [0u8; 64];
                    child_reply[VFS_MSG_TYPE_OFF..VFS_MSG_TYPE_OFF + 4]
                        .copy_from_slice(&OK.to_le_bytes());
                    let _child_send_result = unsafe {
                        minix_rt::syscall2(
                            minix_rt::SENDNB_CALL,
                            proc_e as u64,
                            child_reply.as_ptr() as u64,
                        )
                    };
                }
            }

            // Wake the parent last (C replies to the child, then the parent):
            // the pid on success, -1 on failure. The parent is blocked on its
            // fork, so a failed send has nowhere to go.
            if parent_slot >= 0 && (parent_slot as usize) < NR_PROCS {
                let parent_rmp = unsafe { &*base.add(parent_slot as usize) };
                if parent_rmp.mp_flags & IN_USE != 0 {
                    let mut parent_reply = [0u8; 64];
                    let status = if sched_result == OK { OK } else { -1 };
                    parent_reply[VFS_MSG_TYPE_OFF..VFS_MSG_TYPE_OFF + 4]
                        .copy_from_slice(&status.to_le_bytes());
                    let pid = if sched_result == OK { child_pid } else { -1 };
                    parent_reply[VFS_M7_I1_OFF..VFS_M7_I1_OFF + 4]
                        .copy_from_slice(&pid.to_le_bytes());
                    let zero: i32 = 0;
                    parent_reply[VFS_M7_I2_OFF..VFS_M7_I2_OFF + 4]
                        .copy_from_slice(&zero.to_le_bytes());
                    unsafe {
                        minix_rt::syscall2(
                            minix_rt::SENDNB_CALL,
                            parent_rmp.mp_endpoint as u64,
                            parent_reply.as_ptr() as u64,
                        );
                    }
                }
            }
        }

        arch_common::com::VFS_PM_EXEC_REPLY => {
            // The exec's async round-trip is done: apply the setuid/setgid the
            // exec carried (only on success), then finish the exec. On failure
            // `exec_restart` answers the waiting caller itself.
            let raw = unsafe { &msg.m_payload.raw };
            let status = i32::from_le_bytes(
                raw[EXEC_REPLY_STATUS_OFF - 8..EXEC_REPLY_STATUS_OFF - 8 + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            let partial = i32::from_le_bytes(
                raw[EXEC_REPLY_PARTIAL_OFF - 8..EXEC_REPLY_PARTIAL_OFF - 8 + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            ) != 0;
            let euid = i32::from_le_bytes(
                raw[EXEC_REPLY_EUID_OFF - 8..EXEC_REPLY_EUID_OFF - 8 + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            let egid = i32::from_le_bytes(
                raw[EXEC_REPLY_EGID_OFF - 8..EXEC_REPLY_EGID_OFF - 8 + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            let pc = u64::from_le_bytes(
                raw[EXEC_REPLY_PC_OFF - 8..EXEC_REPLY_PC_OFF - 8 + 8]
                    .try_into()
                    .unwrap_or([0; 8]),
            );
            let newsp = u64::from_le_bytes(
                raw[EXEC_REPLY_NEWSP_OFF - 8..EXEC_REPLY_NEWSP_OFF - 8 + 8]
                    .try_into()
                    .unwrap_or([0; 8]),
            );
            if status == OK {
                let rmp_mut = unsafe { &mut *base.add(proc_n) };
                unsafe { apply_exec_creds(rmp_mut, euid, egid) };
            }
            unsafe { exec_restart(proc_n, status, partial, pc, newsp) };
        }

        _ => {
            // Unknown VFS reply — ignore (C panics here)
        }
    }
}

/// Take over scheduling of init for the SCHED server, matching C's
/// `sched_init()` in `servers/pm/schedule.c`.
///
/// At boot the only process that needs a user-space scheduler is init: every
/// other boot process is a system process managed by RS, and every later user
/// process descends from init. So this sends one SCHEDULING_START for init, at
/// the arch's boot priority (`USER_PRIORITY`) and the default user quantum.
/// C's `sched_init` passes `USER_Q`, which equals C's `SRV_Q`, so its boot
/// servers and init share a queue; this port's SCHED `USER_Q` is a different
/// number, so passing it would raise init above the servers. The CPU is SCHED's
/// `pick_cpu`, which pins init to the BSP because init's parent is itself.
///
/// SCHED is placement-only (see `sched.rs::schedule_process`): it applies this
/// priority and picks the CPU, but does not set `p_scheduler`, so the kernel
/// stays the scheduler.
///
/// Uses SENDREC, as C's `_taskcall` does. SCHED answers with a plain SEND, so
/// PM's receive half takes the reply without crossing SCHED's next receive.
///
/// # Safety
///
/// Must be called after the MProc table is populated and IPC is available.
#[cfg(target_os = "minix")]
pub unsafe fn sched_init() {
    let base = MPROC.as_ptr();
    let sched_ep = arch_common::com::SCHED_PROC_NR;
    let sendrec_call: u64 = 48; // SYS_SENDREC

    // Only init. Every other boot process is a system process managed by RS, and
    // every later user process descends from init. A whole-table scan is wrong
    // here: when this runs the boot servers have not yet been marked PRIV_PROC
    // (RS promotes them later), so a `!PRIV_PROC` filter would take over all of
    // them and skew SCHED's per-CPU load counts. C asserts the same shape: the
    // only IN_USE non-PRIV process is init, with itself as parent.
    let slot = arch_common::com::INIT_PROC_NR as usize;
    let rmp = unsafe { &*base.add(slot) };
    if rmp.mp_flags & IN_USE == 0 || rmp.mp_flags & PRIV_PROC != 0 {
        return;
    }

    // init is its own parent; `init_boot_procs` set that (C asserts it).
    let parent_e = rmp.mp_endpoint;

    // SCHEDULING_START with m2i1 = endpoint, m2i2 = parent,
    // m2i3 = max priority, m2l1 = quantum.
    let mut msg = Message {
        m_source: 0,
        m_type: crate::sched::SCHEDULING_START,
        m_payload: unsafe { core::mem::zeroed() },
    };
    msg.m_payload.m2.m2i1 = rmp.mp_endpoint;
    msg.m_payload.m2.m2i2 = parent_e;
    // C passes USER_Q (== SRV_Q) and USER_QUANTUM (== DEFAULT_USER_TIME_SLICE).
    // `USER_PRIORITY` is where this arch's boot processes already run, which
    // is what C's SRV_Q == USER_Q gives it; see the constant's comment.
    msg.m_payload.m2.m2i3 = arch_common::com::USER_PRIORITY as i32;
    msg.m_payload.m2.m2l1 = crate::sched::DEFAULT_USER_TIME_SLICE as i64;

    // Matching C: _taskcall(scheduler_e, SCHEDULING_START, &m).
    unsafe {
        minix_rt::syscall2(
            sendrec_call,
            sched_ep as u64,
            &mut msg as *mut Message as u64,
        );
    }
}

/// PM server main loop entry point.
///
/// Called once from the PM server process. Receives messages via kernel
/// IPC syscalls, dispatches to the appropriate handler, and sends replies.
/// On host builds (testing), this is a no-op — the dispatch logic is
/// exercised through unit tests instead.
pub fn pm_server_main() {
    #[cfg(target_os = "minix")]
    {
        // Initialize PM's process table, then register the kernel's processes from the kernel's
        // own image: PM and the boot servers, RS (endpoint 2) which sends the first boot
        // notification to kickstart the server chain, and every other entry the loader named.
        // Nothing here is a slot PM picked — the kernel's process numbers are PM's slot numbers,
        // which is what `pm_isokendpt` reads back out of an endpoint.
        init_proc();
        unsafe { init_boot_procs(kernel_image()) };

        // Hand init to SCHED (C's `sched_init`): the only non-system boot
        // process, at `USER_PRIORITY`, so a forked child inherits a scheduler
        // and SCHED chooses its CPU. SCHED is placement-only, so the kernel
        // stays the scheduler and the quantum-notify path never runs.
        unsafe { sched_init() };

        // Syscall numbers for IPC (from minix-std):
        //   RECEIVE_CALL = 47: receive(src, &mut msg) → sender endpoint
        const RECEIVE_CALL: u64 = 47;
        const ANY: i32 = 0x0000ffff;

        // Matching C MINIX: PM uses a global `m_in` message buffer.

        loop {
            let mut raw_buf = [0u8; 64];
            let buf_ptr = raw_buf.as_mut_ptr();

            // Receive a message from any sender.
            let src = unsafe { minix_rt::syscall2(RECEIVE_CALL, ANY as u64, buf_ptr as u64) };
            let src_ep = src as i32;
            let msg: &mut Message = unsafe { &mut *(buf_ptr as *mut Message) };

            // Handle notifications FIRST — before endpoint/slot resolution,
            // because notifications can come from kernel tasks with negative
            // endpoints (e.g. SYSTEM = -2) that won't pass pm_isokendpt.
            if msg.m_type == arch_common::com::NOTIFY_MESSAGE as i32 {
                // Check for pending process exits via SYS_GETKSIG (kernel call 7).
                loop {
                    let mut kmsg = Message {
                        m_source: 0,
                        m_type: 0,
                        m_payload: unsafe { core::mem::zeroed() },
                    };
                    let result = send_kernel_call(7, &mut kmsg);
                    if result != 0 {
                        break;
                    }
                    let endpt = unsafe { kmsg.m_payload.m1.m1i3 };
                    // Kernel writes system::NONE (31743) as sentinel.
                    if endpt == -1 || endpt == 31743 {
                        break;
                    }
                    // Skip PM's own endpoint (0) — signal manager signals
                    // itself via send_sig, which is not an exit to process.
                    if endpt == 0 {
                        // Still need SYS_ENDKSIG to clear SIG_PENDING,
                        // even though we skip processing (PM's own signal).
                        kmsg.m_payload.m1.m1i3 = endpt;
                        send_kernel_call(8, &mut kmsg);
                        continue;
                    }

                    // Reconstruct pending signal bitmask from scattered message
                    // fields. The kernel writes the u128 bitmask at offset 0,
                    // but bytes 0-7 are clobbered by the kernel_call trampoline.
                    let b0 = (kmsg.m_source as u32) as u128;
                    let b1 = (kmsg.m_type as u32) as u128;
                    let b2 = (unsafe { kmsg.m_payload.m1.m1i1 } as u32) as u128;
                    let b3 = (unsafe { kmsg.m_payload.m1.m1i2 } as u32) as u128;
                    let pending_bits: u128 = b0 | (b1 << 32) | (b2 << 64) | (b3 << 96);

                    // A pure exit whose slot was found, completed once ENDKSIG has
                    // used the endpoint.
                    let mut exited: Option<usize> = None;

                    // Process kernel signals from the pending bitmask.
                    let is_exit = unsafe { process_ksig_reply(endpt, pending_bits) };
                    if is_exit {
                        // No pending signal bits: this is a pure exit
                        // notification (sys_exit_handler sets
                        // p_signal_received but never p_pending; cause_sig
                        // sets p_pending but never p_signal_received).
                        // Running exit_proc for a signal-only reply kills
                        // the process even when the signal is ignored
                        // (observed with ^C / SIGINT).
                        let exit_status = unsafe { kmsg.m_payload.m1.m1i5 };
                        if let Some(slot) = unsafe { pm_isokendpt(endpt) } {
                            let base = MPROC.as_ptr();
                            let _pid = unsafe { (*base.add(slot)).mp_pid };
                            unsafe { exit_proc(slot, exit_status, false) };
                            exited = Some(slot);
                        }
                    }
                    // Clear SIG_PENDING via SYS_ENDKSIG (kernel call 8),
                    // matching C's end_work() after get_work().
                    kmsg.m_payload.m1.m1i3 = endpt;
                    send_kernel_call(8, &mut kmsg);
                    // Only now complete the exit: SYS_CLEAR inside it clears the
                    // endpoint ENDKSIG still has to name.
                    if let Some(slot) = exited {
                        unsafe { complete_exit(slot) };
                    }
                }
                continue;
            }

            // For non-notifications, resolve the sender's process slot. A sender PM does not
            // have is one the kernel created and the image table did not name — the sender
            // registers itself, which is the only thing that can place it (finding 39).
            let slot = match unsafe { pm_isokendpt(src_ep) } {
                Some(s) => s,
                None => match unsafe { pm_register_sender(src_ep) } {
                    Some(s) => s,
                    None => {
                        // Neither in the table nor placeable by its endpoint: PM and the kernel
                        // disagree about who exists, and the caller is left blocking on a reply
                        // that will not come. Nothing is printed, deliberately — a diagnostic
                        // written from here is a SENDREC to VFS from inside a receive, and VFS
                        // waiting on a reply from PM is just when this would matter, so the write
                        // would deadlock the pair instead of reporting it. Making it loud needs a
                        // channel that is not half of the problem; until then this is the report.
                        continue;
                    }
                },
            };

            // Handle VFS replies: messages from VFS in the VFS_PM_RS range
            // (0x980..0x9BF). These are replies to PM's VFS_PM_FORK etc.
            // Matching C: `if (IS_VFS_PM_RS(call_nr) && who_e == VFS_PROC_NR)`
            if src_ep == arch_common::com::VFS_PROC_NR
                && arch_common::com::is_vfs_pm_rs(msg.m_type as u32)
            {
                unsafe { handle_vfs_reply(src_ep, msg) };
                // VFS messages should NOT receive a reply from PM's main loop —
                // handle_vfs_reply replies to the waiting caller directly.
                continue;
            }

            // RS asks each service it starts to initialise, and PM answers here
            // rather than at startup: the request arrives as a message, so answering
            // it in the loop keeps the handshake ordered by delivery, and RS never
            // sends into a process that is mid-`SENDREC` (see `rs.rs`'s init loop).
            // The shape itself lives in `answer_rs_init` because every service RS
            // asks has to get it right.
            if minix_util::rs::answer_rs_init(msg.m_type, src_ep) {
                continue;
            }

            // Dispatch the call
            let status = pm_dispatch(slot, msg);

            // Send reply if the handler didn't return EDONTREPLY.
            // Use SENDNB (non-blocking) matching C MINIX's reply() which
            // uses ipc_sendnb. If the destination isn't receiving, the
            // send fails gracefully instead of blocking PM forever.
            if status != EDONTREPLY {
                msg.m_type = status;
                unsafe {
                    let send_buf = raw_buf.as_mut_ptr() as u64;
                    minix_rt::syscall2(minix_rt::SENDNB_CALL, src_ep as u64, send_buf);
                }
            }
        }
    }
    #[cfg(not(target_os = "minix"))]
    {
        // No-op on host builds — dispatch is tested directly
    }
}

/// Forward exec to VFS — PM_EXEC handler (call 14).
///
/// Reads path and frame info from the message and sends VFS_PM_EXEC to
/// VFS via a blocking SENDREC (the port's synchronous exec flow — C
/// suspends the request and handles the reply in the main loop). On a
/// successful load the reply carries the setuid/setgid exec ids, which
/// are applied here before the exec is finished.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn do_exec(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }

    // m_lc_pm_exec layout (C `mess_lc_pm_exec`): name, namelen, frame,
    // framelen, ps_str — all vir_bytes/size_t (u64) fields.
    let name_ptr = u64::from_le_bytes(unsafe {
        msg.m_payload.raw[LC_EXEC_NAME_OFF - 8..LC_EXEC_NAME_OFF - 8 + 8]
            .try_into()
            .unwrap_or([0u8; 8])
    });
    let namelen = u64::from_le_bytes(unsafe {
        msg.m_payload.raw[LC_EXEC_NAMELEN_OFF - 8..LC_EXEC_NAMELEN_OFF - 8 + 8]
            .try_into()
            .unwrap_or([0u8; 8])
    }) as usize;
    let frame_ptr = u64::from_le_bytes(unsafe {
        msg.m_payload.raw[LC_EXEC_FRAME_OFF - 8..LC_EXEC_FRAME_OFF - 8 + 8]
            .try_into()
            .unwrap_or([0u8; 8])
    });
    let frame_len = u64::from_le_bytes(unsafe {
        msg.m_payload.raw[LC_EXEC_FRAMELEN_OFF - 8..LC_EXEC_FRAMELEN_OFF - 8 + 8]
            .try_into()
            .unwrap_or([0u8; 8])
    }) as usize;
    let _ps_str = u64::from_le_bytes(unsafe {
        msg.m_payload.raw[LC_EXEC_PS_STR_OFF - 8..LC_EXEC_PS_STR_OFF - 8 + 8]
            .try_into()
            .unwrap_or([0u8; 8])
    });

    if name_ptr == 0 || namelen == 0 {
        return EINVAL;
    }

    let caller_ep = rmp.mp_endpoint;

    // Record the program path for `/proc/<pid>/exe`. This is the path `execve`
    // was given, not a basename, because the link must name the file that
    // resolved. It is cleared first so a failed exec does not leave the previous
    // program's path behind; a path PM cannot read, or one too long to name the
    // right file, stays empty: no link is better than a lying one.
    rmp.mp_exec = [0; PROC_EXEC_LEN];
    if namelen < PROC_EXEC_LEN {
        let copied = minix_rt::sys_vircopy(
            caller_ep,
            name_ptr,
            minix_rt::SELF,
            rmp.mp_exec.as_mut_ptr() as u64,
            namelen,
        );
        if copied == 0 {
            set_prog_name(rmp);
        } else {
            rmp.mp_exec = [0; PROC_EXEC_LEN];
        }
    }

    // Remember the frame for procfs bookkeeping. PARTIAL_EXEC is NOT set
    // here: it must only be set once the old image is actually being
    // replaced (VFS reports that via the reply's partial flag), otherwise a
    // clean failure like ENOENT would kill the caller instead of replying
    // the error (observed: the shell silently dropped unknown commands).
    rmp.mp_frame_addr = frame_ptr;
    rmp.mp_frame_len = frame_len as u64;

    // Forward the exec request to VFS (VFS_PM_EXEC) asynchronously, matching C's
    // `tell_vfs`: `asynsend3` with `AMF_NOREPLY`, `VFS_CALL` set, and the reply
    // handled in the main loop (`handle_vfs_reply`). A blocking SENDREC here
    // deadlocks against VFS's own reply: VFS can be in the send phase of a reply
    // to PM while PM is in the send phase of this request, and neither is then
    // receiving, so the kernel's deadlock detector answers `ELOCKED` and the
    // exec fails. Measured on the first exec after `/bin/session` starts the
    // desktop (KNOWN_ISSUES.md item 50).
    let mut vfs_msg = [0u8; 64];
    vfs_msg[VFS_MSG_TYPE_OFF..VFS_MSG_TYPE_OFF + 4]
        .copy_from_slice(&(arch_common::com::VFS_PM_EXEC as i32).to_le_bytes());
    // Packed m7 convention: endpt@8, path_len@12, frame_len@16, ps_str@24,
    // path@28, frame@36 (see `crates/servers/src/vfs/pm.rs`).
    vfs_msg[VFS_M7_I1_OFF..VFS_M7_I1_OFF + 4].copy_from_slice(&caller_ep.to_le_bytes());
    vfs_msg[VFS_M7_I2_OFF..VFS_M7_I2_OFF + 4].copy_from_slice(&(namelen as i32).to_le_bytes());
    vfs_msg[VFS_M7_I3_OFF..VFS_M7_I3_OFF + 4].copy_from_slice(&(frame_len as i32).to_le_bytes());
    vfs_msg[VFS_M7_I5_OFF..VFS_M7_I5_OFF + 8].copy_from_slice(&_ps_str.to_le_bytes());
    vfs_msg[VFS_M7_P1_OFF..VFS_M7_P1_OFF + 8].copy_from_slice(&name_ptr.to_le_bytes());
    vfs_msg[VFS_M7_P2_OFF..VFS_M7_P2_OFF + 8].copy_from_slice(&frame_ptr.to_le_bytes());
    let asend = unsafe {
        minix_rt::asynsend3(
            arch_common::com::VFS_PROC_NR,
            vfs_msg.as_ptr(),
            arch_common::ipc::AMF_NOREPLY,
        )
    };
    if asend != 0 {
        return asend;
    }
    rmp.mp_flags |= VFS_CALL;
    EDONTREPLY
}

/// Set `mp_name` from the recorded exec path, as C takes it from VFS's
/// `progname`: the last path component, truncated to `PROC_NAME_LEN - 1` bytes
/// and NUL-terminated.
///
/// Called only when the path was read, because a copy that failed leaves PM
/// nothing truthful to name the process with; the name inherited at fork stays
/// rather than being replaced by a guess.
fn set_prog_name(rmp: &mut MProc) {
    let end = rmp.mp_exec.iter().position(|&b| b == 0).unwrap_or(PROC_EXEC_LEN);
    let path = &rmp.mp_exec[..end];
    let base = match path.iter().rposition(|&b| b == b'/') {
        Some(slash) => &path[slash + 1..],
        None => path,
    };
    let mut name = [0i8; PROC_NAME_LEN];
    for (i, &b) in base.iter().take(PROC_NAME_LEN - 1).enumerate() {
        name[i] = b as i8;
    }
    rmp.mp_name = name;
}

/// Finish an exec after VFS has loaded the image — matching C `exec_restart()`
/// in `.refs/minix-3.3.0/minix/servers/pm/exec.c`.
///
/// On success the kernel's SYS_EXEC_LOAD already replaced the image AND made
/// the process runnable at the new entry point, so PM only resets signal
/// state and mproc fields; it deliberately does NOT re-issue SYS_EXEC (the
/// aarch64/riscv64 `arch_proc_init` zero-fills the frame, which would destroy
/// the argc/argv registers set during loading). On failure the caller's
/// SENDREC is answered with the error, or the process is killed if the image
/// was partially replaced.
///
/// Returns EDONTREPLY so the PM main loop does not double-reply.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn exec_restart(
    caller_slot: usize,
    status: i32,
    partial: bool,
    _pc: u64,
    _newsp: u64,
) -> i32 {
    // pc/newsp are used by the C flow's sys_exec; the kernel's SYS_EXEC_LOAD
    // already set the registers when it replaced the image.
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }

    if status != OK {
        if partial {
            // The image was already replaced (VFS tore it down with
            // VM_EXEC_NEWMEM) — the process cannot continue.
            unsafe { sig_proc(caller_slot, 9, false, true) };
        } else {
            // Exec failed before anything was touched — reply the error.
            let mut reply_msg = Message {
                m_source: 0,
                m_type: status,
                m_payload: unsafe { core::mem::zeroed() },
            };
            let ep = rmp.mp_endpoint;
            unsafe {
                minix_rt::syscall2(
                    minix_rt::SENDNB_CALL,
                    ep as u64,
                    &mut reply_msg as *mut Message as u64,
                );
            }
        }
        return EDONTREPLY;
    }

    // Reset caught/ignored signals to default (matching C).
    rmp.mp_catch.sigemptyset();
    rmp.mp_ignore.sigemptyset();

    EDONTREPLY
}

/// Apply the credential change of an exec to `rmp` — shared by the
/// synchronous exec reply path (`do_exec`) and the PM_EXEC_NEW protocol
/// (`do_newexec`).
///
/// C (exec.c do_newexec): clear TAINTED first, then set it only when the
/// exec carries setuid/setgid bits (VFS signals this with a non-(-1)
/// euid/egid) or when the effective and real ids already differ.
///
/// # Safety
///
/// `rmp` must be a valid, in-use mproc slot.
pub unsafe fn apply_exec_creds(rmp: &mut MProc, new_euid: i32, new_egid: i32) {
    // Only apply setuid/setgid if not traced.
    rmp.mp_flags &= !TAINTED;
    let setuid_exec = new_euid != -1 || new_egid != -1;
    if rmp.mp_tracer == NO_TRACER && setuid_exec {
        if new_euid != -1 {
            rmp.mp_effuid = new_euid;
            // C: a setuid exec changes the effective uid only; the real
            // uid stays (POSIX). VFS's fproc keeps its real uid too.
        }
        if new_egid != -1 {
            rmp.mp_effgid = new_egid;
        }
        rmp.mp_flags |= TAINTED;
    } else if rmp.mp_effuid != rmp.mp_realuid || rmp.mp_effgid != rmp.mp_realgid {
        rmp.mp_flags |= TAINTED;
    }
}

/// Handle PM's side after VFS opens the executable — PM_EXEC_NEW handler.
///
/// Reads exec info from VFS reply: new euid, egid, process name.
/// Applies setuid/setgid bits (if not traced), updates mp_effuid,
/// mp_effgid, mp_realuid, mp_name. Sets TAINTED flag.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn do_newexec(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }

    // Read exec info from VFS reply: m1i1=euid, m1i2=egid, name in raw bytes.
    let new_euid = unsafe { msg.m_payload.m1.m1i1 };
    let new_egid = unsafe { msg.m_payload.m1.m1i2 };

    unsafe { apply_exec_creds(rmp, new_euid, new_egid) };

    // Copy process name from VFS reply (bytes at offset 24 in raw payload).
    let raw = unsafe { &msg.m_payload.raw };
    let name_len = PROC_NAME_LEN.min(16);
    for i in 0..name_len {
        rmp.mp_name[i] = raw[24 + i] as i8;
    }

    OK
}

/// Complete exec — PM_EXEC_RESTART handler.
///
/// Reads new entry point and stack pointer from msg. Clears PARTIAL_EXEC.
/// Resets caught signals to SIG_DFL. Sends SYS_EXEC (kernel call 1) to
/// kernel with new entry point and stack. If traced, sends SIGTRAP.
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot.
pub unsafe fn do_execrestart(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &mut *base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }

    let pc = unsafe { msg.m_payload.m1.m1i1 as u64 };
    let newsp = unsafe { msg.m_payload.m1.m1i2 as u64 };

    rmp.mp_flags &= !PARTIAL_EXEC;

    // Reset caught signals to SIG_DFL (clear mp_catch and mp_ignore).
    rmp.mp_catch.sigemptyset();
    rmp.mp_ignore.sigemptyset();

    let endpoint = rmp.mp_endpoint;

    // Send SYS_EXEC (kernel call 1) to set up the new process image.
    let mut kmsg = [0u8; 64];
    kmsg[8..12].copy_from_slice(&endpoint.to_le_bytes()); // EXEC_ENDPT_OFF
    kmsg[16..24].copy_from_slice(&pc.to_le_bytes()); // EXEC_IP_OFF
    kmsg[24..32].copy_from_slice(&newsp.to_le_bytes()); // EXEC_STACK_OFF
    let kresult = minix_rt::kernel_call(1, &mut kmsg);
    if kresult != 0 {
        // Exec failed — kill the process with SIGKILL.
        unsafe { sig_proc(caller_slot, 9, false, true) };
        return kresult;
    }

    // If traced, send SIGTRAP.
    if rmp.mp_tracer != NO_TRACER {
        let tracer = rmp.mp_tracer;
        if tracer >= 0 && (tracer as usize) < NR_PROCS {
            let tracer_rmp = unsafe { &*base.add(tracer as usize) };
            if tracer_rmp.mp_flags & IN_USE != 0 {
                let mut trap_msg = Message {
                    m_source: 0,
                    m_type: OK,
                    m_payload: unsafe { core::mem::zeroed() },
                };
                trap_msg.m_payload.m1.m1i1 = rmp.mp_pid;
                trap_msg.m_payload.m1.m1i2 = 5; // SIGTRAP
                let _ = unsafe {
                    minix_rt::syscall2(
                        minix_rt::SENDNB_CALL,
                        tracer_rmp.mp_endpoint as u64,
                        &mut trap_msg as *mut Message as u64,
                    )
                };
            }
        }
    }

    OK
}

/// Return current realtime clock — PM_GETTIMEOFDAY handler.
///
/// Matching C: `do_time()` in `minix/servers/pm/time.c`. Computes the
/// wall clock from the realtime tick count and replies with the C
/// `mess_pm_lc_time` layout (sec @ payload[0..8], nsec @ payload[8..16]).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn do_time(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }

    let (_ticks, realtime, boottime, hz) = kernel_clock();

    let (sec, nsec) = clock_ticks_to_sec_nsec(realtime, boottime, hz);
    // Reply mess_pm_lc_time (C ipc.h): sec @ payload 0, nsec @ payload 8.
    unsafe {
        msg.m_payload.raw[0..8].copy_from_slice(&sec.to_le_bytes());
        msg.m_payload.raw[8..16].copy_from_slice(&nsec.to_le_bytes());
    }
    OK
}

/// Clock IDs for the PM time calls (matching `minix-std`'s
/// `CLOCK_REALTIME` / `CLOCK_MONOTONIC`).
const CLOCK_REALTIME: i32 = 0;
const CLOCK_MONOTONIC: i32 = 1;

/// Decode the SYS_TIMES reply message. The kernel `do_times_handler`
/// writes: real @ msg[0..8], boot_ticks @ msg[8..16], boottime @
/// msg[16..24], user @ 24, system @ 32, hz @ 40. Bytes 0-7 straddle
/// m_source/m_type and are clobbered by the kernel_call trampoline, so
/// realtime must be reconstructed like the SYS_GETKSIG bitmask.
///
/// Returns (ticks, realtime, boottime, hz).
#[cfg(any(target_os = "minix", test))]
fn parse_times_reply(msg: &Message) -> (u64, u64, i64, u64) {
    let realtime = (msg.m_source as u32 as u64) | ((msg.m_type as u32 as u64) << 32);
    let ticks = unsafe { u64::from_le_bytes(msg.m_payload.raw[0..8].try_into().unwrap_or([0; 8])) };
    let boottime =
        unsafe { i64::from_le_bytes(msg.m_payload.raw[8..16].try_into().unwrap_or([0; 8])) };
    let hz = unsafe {
        u32::from_le_bytes(msg.m_payload.raw[32..36].try_into().unwrap_or([0; 4])) as u64
    };
    (ticks, realtime, boottime, hz)
}

/// Fetch (uptime ticks, realtime ticks, boottime, system_hz) from the
/// kernel via SYS_TIMES (kernel call 25) — matching C `getuptime()`
/// (libsys), which reads the same fields from the SYS_TIMES reply.
/// PM runs in its own address space, so its linked copy of the kernel
/// crate's clock statics is never updated by the timer interrupt;
/// reading them directly would return a frozen zero clock.
///
/// On host builds there is no kernel to ask, so read the kernel crate's
/// clock state directly; tests set it to simulate a booted kernel.
fn kernel_clock() -> (u64, u64, i64, u64) {
    #[cfg(target_os = "minix")]
    {
        let mut kmsg = Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        };
        let result = send_kernel_call(25, &mut kmsg); // SYS_TIMES
        if result != 0 {
            return (0, 0, 0, 0);
        }
        parse_times_reply(&kmsg)
    }
    #[cfg(not(target_os = "minix"))]
    {
        (
            kernel::clock::get_monotonic(),
            kernel::clock::get_realtime(),
            kernel::clock::get_boottime(),
            kernel::glo::SYSTEM_HZ.load(Ordering::Relaxed) as u64,
        )
    }
}

/// Convert a tick count to (sec, nsec) since boot — the pure arithmetic
/// behind both `do_time` and `do_gettime`. Matching C `do_time()` /
/// `do_gettime()` in `minix/servers/pm/time.c`: `sec = boottime +
/// clock/hz` and `nsec = (clock % hz) * 1e9 / hz`.
fn clock_ticks_to_sec_nsec(clock: u64, boottime: i64, hz: u64) -> (i64, i64) {
    (
        boottime + (clock / hz) as i64,
        ((clock % hz) * 1_000_000_000 / hz) as i64,
    )
}

/// Compute the `mess_pm_lc_time` reply values for `do_gettime` — pure
/// logic, host-testable. `CLOCK_REALTIME` is the boot instant on the
/// epoch plus the ticks since boot; `CLOCK_MONOTONIC` is the ticks
/// since boot alone.
///
/// MINIX 3.3.0's `do_gettime` adds `boottime` to *both* clocks
/// (`.refs/minix-3.3.0/minix/servers/pm/time.c`: `sec = boottime +
/// clock / system_hz`). Doing that for `CLOCK_MONOTONIC` is a defect
/// the port does not copy: the value would jump whenever the wall
/// clock is set, and it would sit `boottime` seconds away from the
/// kernel tick timeline that `crate::alarm`/`timerfd`/`select` arm
/// absolute deadlines against. Deliberate deviation — see `.notes/wayland.md`
/// §5.
fn clock_gettime_reply(
    clk_id: i32,
    ticks: u64,
    realtime: u64,
    boottime: i64,
    hz: u64,
) -> Result<(i64, i64), i32> {
    match clk_id {
        // Wall time: the boot instant on the epoch plus the ticks since boot.
        CLOCK_REALTIME => Ok(clock_ticks_to_sec_nsec(realtime, boottime, hz)),
        // Time since boot, with no epoch offset (see the doc note above).
        CLOCK_MONOTONIC => Ok(clock_ticks_to_sec_nsec(ticks, 0, hz)),
        _ => Err(EINVAL),
    }
}

/// Return a clock value — PM_CLOCK_GETTIME handler.
///
/// Matching C: `do_gettime()` in `minix/servers/pm/time.c`. The request
/// carries the C `mess_lc_pm_time` layout (clk_id @ payload[8..12]); the
/// reply is the C `mess_pm_lc_time` layout (sec @ payload[0..8],
/// nsec @ payload[8..16]).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
pub unsafe fn do_gettime(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }

    // mess_lc_pm_time (C ipc.h): sec @ payload 0, clk_id @ payload 8,
    // now @ payload 12, nsec @ payload 16.
    let clk_id =
        unsafe { i32::from_le_bytes(msg.m_payload.raw[8..12].try_into().unwrap_or([0; 4])) };

    let (ticks, realtime, boottime, hz) = kernel_clock();

    let (sec, nsec) = match clock_gettime_reply(clk_id, ticks, realtime, boottime, hz) {
        Ok(v) => v,
        Err(e) => return e,
    };
    // Reply mess_pm_lc_time (C ipc.h): sec @ payload 0, nsec @ payload 8.
    unsafe {
        msg.m_payload.raw[0..8].copy_from_slice(&sec.to_le_bytes());
        msg.m_payload.raw[8..16].copy_from_slice(&nsec.to_le_bytes());
    }
    OK
}

/// Handler for PM_CLOCK_SETTIME — set the realtime clock via SYS_SETTIME.
///
/// Matching C: `do_settime()` in `minix/servers/pm/time.c`. Only root may
/// set the clock and only `CLOCK_REALTIME` is settable (the kernel enforces
/// the latter). The request carries the C `mess_lc_pm_time` layout (sec @ 8,
/// clk_id @ 16, now @ 20, nsec @ 24); it is forwarded to the kernel as
/// `mess_lsys_krn_sys_settime` (SYS_SETTIME, kernel call 40).
///
/// # Safety
///
/// `caller_slot` must be a valid, in-use process slot. `msg` must point
/// to a valid message buffer.
#[allow(unused_unsafe)]
pub unsafe fn handle_clock_settime(caller_slot: usize, msg: &mut Message) -> i32 {
    unsafe {
        if caller_slot >= NR_PROCS {
            return EINVAL;
        }
        let base = MPROC.as_ptr();
        let rmp = &*base.add(caller_slot);
        if rmp.mp_flags & IN_USE == 0 {
            return EINVAL;
        }
        // Only root (uid 0) may set the clock (C: mp->mp_effuid != SUPER_USER).
        if rmp.mp_effuid != 0 {
            return EPERM;
        }

        // mess_lc_pm_time (C ipc.h): sec @ 8, clk_id @ 16, now @ 20, nsec @ 24.
        let sec = i64::from_le_bytes(msg.m_payload.raw[0..8].try_into().unwrap_or([0; 8]));
        let clock_id = i32::from_le_bytes(msg.m_payload.raw[8..12].try_into().unwrap_or([0; 4]));
        let now = i32::from_le_bytes(msg.m_payload.raw[12..16].try_into().unwrap_or([0; 4]));
        let nsec = i64::from_le_bytes(msg.m_payload.raw[16..24].try_into().unwrap_or([0; 8]));

        // SYS_SETTIME (kernel call 40): payload @ 8 — sec, nsec, now, clock_id.
        let mut sys_msg = [0u8; 64];
        sys_msg[8..16].copy_from_slice(&sec.to_le_bytes());
        sys_msg[16..24].copy_from_slice(&nsec.to_le_bytes());
        sys_msg[24..28].copy_from_slice(&now.to_le_bytes());
        sys_msg[28..32].copy_from_slice(&clock_id.to_le_bytes());
        minix_rt::kernel_call(40, &mut sys_msg)
    }
}

/// Return resource usage — PM_GETRUSAGE handler.
///
/// # Safety
///
/// `caller_slot` must be a valid process slot.
pub unsafe fn do_getrusage(caller_slot: usize, msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }

    // Write child_utime/child_stime to msg: m2l1/m2l2.
    msg.m_payload.m2.m2l1 = rmp.mp_child_utime as i64;
    msg.m_payload.m2.m2l2 = rmp.mp_child_stime as i64;
    OK
}

/// Set/get interval timer — PM_ITIMER handler.
///
/// Simplified: returns OK for now.
///
/// # Safety
///
/// `caller_slot` must be a valid process slot.
pub unsafe fn do_itimer(caller_slot: usize, _msg: &mut Message) -> i32 {
    if caller_slot >= NR_PROCS {
        return EINVAL;
    }
    let base = MPROC.as_ptr();
    let rmp = unsafe { &*base.add(caller_slot) };
    if rmp.mp_flags & IN_USE == 0 {
        return EINVAL;
    }
    let _ = rmp;
    OK
}

// Compile-time offset verification

const _: () = {
    use core::mem::offset_of;
    let _ = offset_of!(MProc, mp_pid);
    let _ = offset_of!(MProc, mp_endpoint);
    let _ = offset_of!(MProc, mp_parent);
    let _ = offset_of!(MProc, mp_flags);
    assert!(core::mem::size_of::<SigSet>() == 16);
    assert!(core::mem::size_of::<TimeVal>() == 16);
    assert!(core::mem::size_of::<Itimerval>() == 32);
};

// Tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinned by value, not by name: C compares an errno numerically. `ENOSYS`
    /// had -71 here while the kernel had -72 and `libminixfs` had Linux's -38.
    #[test]
    fn test_enosys_matches_c() {
        assert_eq!(ENOSYS, -78);
    }

    // A pid that no test process table entry can ever hold (pids are 1..NR_PROCS).
    const UNMATCHED_PID: i32 = 99999;

    #[test]
    fn test_sigset_new_is_empty() {
        let set = SigSet::new();
        assert_eq!(set.bits[0], 0);
        for s in 1..=_NSIG as i32 {
            assert!(!set.sigismember(s));
        }
    }

    #[test]
    fn test_sigset_full() {
        let set = SigSet::full();
        assert_eq!(set.bits[0], !0u128);
        for s in 1.._NSIG as i32 {
            assert!(set.sigismember(s));
        }
    }

    #[test]
    fn test_sigset_add_and_del() {
        let mut set = SigSet::new();
        assert!(set.sigaddset(1));
        assert!(set.sigismember(1));
        assert!(!set.sigismember(2));
        assert!(set.sigaddset(2));
        assert!(set.sigismember(2));
        assert!(set.sigdelset(1));
        assert!(!set.sigismember(1));
        assert!(set.sigismember(2));
        assert!(set.sigdelset(3));
        assert!(!set.sigismember(3));
    }

    #[test]
    fn test_sigset_emptyset_fillset() {
        let mut set = SigSet::full();
        assert!(set.sigismember(9));
        set.sigemptyset();
        assert_eq!(set.bits[0], 0);
        assert!(!set.sigismember(9));
        set.sigfillset();
        assert_eq!(set.bits[0], !0u128);
        assert!(set.sigismember(9));
    }

    #[test]
    fn test_sigset_bounds() {
        let mut set = SigSet::new();
        assert!(!set.sigaddset(0));
        assert!(!set.sigdelset(0));
        assert!(!set.sigismember(0));
        assert!(!set.sigaddset(_NSIG as i32));
        assert!(!set.sigdelset(_NSIG as i32));
        assert!(!set.sigismember(_NSIG as i32));
        assert!(!set.sigaddset(-1));
        assert!(!set.sigismember(-1));
    }

    #[test]
    fn test_sigset_equality() {
        let mut a = SigSet::new();
        let b = SigSet::new();
        assert_eq!(a, b);
        assert!(a.sigaddset(15));
        assert_ne!(a, b);
        let mut c = SigSet::new();
        assert!(c.sigaddset(15));
        assert_eq!(a, c);
    }

    #[test]
    fn test_ksig_bitmask_decode_matches_kernel_set() {
        // The kernel's cause_sig sets p_pending bit `sig` (1u128 << sig),
        // not C's sigaddset bit sig-1. PM decodes bit == signo. A kernel
        // SIGINT bit (2) must decode to signo 2, never 3 (SIGQUIT).
        let pending_bits = 1u128 << 2; // kernel set bit for SIGINT
        let mut decoded = 0i32;
        for signo in 1.._NSIG {
            if pending_bits & (1u128 << signo) != 0 {
                decoded = signo as i32;
                break;
            }
        }
        assert_eq!(decoded, 2, "bit 2 must decode to SIGINT");

        // SIGHUP (1) sits at bit 1; a signal at bit 3 is SIGQUIT (3).
        let pending = 1u128 << 1;
        for signo in 1.._NSIG {
            if pending & (1u128 << signo) != 0 {
                assert_eq!(signo as i32, 1);
                break;
            }
        }
    }

    #[test]
    fn test_mproc_zeroed() {
        let mp = MProc::zeroed();
        assert_eq!(mp.mp_pid, 0);
        assert_eq!(mp.mp_endpoint, 0);
        assert_eq!(mp.mp_flags, 0);
        assert_eq!(mp.mp_magic, 0);
        assert!(!mp.in_use());
        assert!(!mp.is_zombie());
        assert!(!mp.is_stopped());
        assert!(mp.mp_name.iter().all(|&c| c == 0));
        assert!(mp.mp_sgroups.iter().all(|&g| g == 0));
        assert!(mp.mp_interval.iter().all(|&t| t == 0));
    }

    /// The `SI_PROC_TAB` record carries what `/proc/<pid>/status` prints, and the name crosses
    /// the `i8` to `u8` boundary intact.
    #[test]
    fn proc_tab_entry_carries_the_fields_procfs_reads() {
        let mut mp = MProc::zeroed();
        mp.mp_pid = 42;
        mp.mp_parent = 7;
        mp.mp_endpoint = 0x1002a;
        mp.mp_effuid = 1000;
        mp.mp_flags = IN_USE;
        let name = b"procfs";
        for (i, &c) in name.iter().enumerate() {
            mp.mp_name[i] = c as i8;
        }

        let e = proc_tab_entry(&mp);
        assert_eq!(e.pid, 42);
        assert_eq!(e.ppid, 7);
        assert_eq!(e.endpoint, 0x1002a);
        assert_eq!(e.euid, 1000);
        assert_eq!(e.flags & IN_USE, IN_USE);
        assert_eq!(e.name_str(), "procfs");
    }

    /// Assert `mp_name` holds `want`, NUL-terminated with nothing after it.
    fn assert_name(mp: &MProc, want: &[u8]) {
        let n = want.len().min(PROC_NAME_LEN - 1);
        for (i, &b) in want.iter().take(n).enumerate() {
            assert_eq!(mp.mp_name[i], b as i8, "byte {i}");
        }
        assert_eq!(mp.mp_name[n], 0, "the field is NUL-terminated");
        for (i, c) in mp.mp_name.iter().enumerate().skip(n + 1) {
            assert_eq!(*c, 0, "nothing follows the terminator at {i}");
        }
    }

    /// Write an exec path into the slot the way `do_exec` leaves it after a copy.
    fn with_exec(path: &[u8]) -> MProc {
        let mut mp = MProc::zeroed();
        mp.mp_exec[..path.len()].copy_from_slice(path);
        mp
    }

    #[test]
    fn the_program_name_is_the_last_component_of_the_exec_path() {
        // C takes `progname` from VFS; this port derives it from the path it
        // recorded, which is the same thing for a resolved exec.
        let mut mp = with_exec(b"/bin/coreutils");
        set_prog_name(&mut mp);
        assert_name(&mp, b"coreutils");
    }

    #[test]
    fn a_program_path_without_a_slash_is_the_whole_name() {
        let mut mp = with_exec(b"sh");
        set_prog_name(&mut mp);
        assert_name(&mp, b"sh");
    }

    #[test]
    fn a_long_program_name_is_truncated_and_terminated() {
        let mut mp = with_exec(b"/usr/libexec/a-very-long-frontend");
        set_prog_name(&mut mp);
        assert_name(&mp, b"a-very-long-fro");
    }

    #[test]
    fn a_path_ending_in_a_slash_names_nothing() {
        let mut mp = with_exec(b"/bin/");
        set_prog_name(&mut mp);
        assert_name(&mp, b"");
    }

    #[test]
    fn test_mproc_flags() {
        let mut mp = MProc::zeroed();
        assert!(!mp.in_use());
        mp.mp_flags |= IN_USE;
        assert!(mp.in_use());
        mp.mp_flags |= ZOMBIE;
        assert!(mp.is_zombie());
        mp.mp_flags |= PROC_STOPPED;
        assert!(mp.is_stopped());
    }

    /// The kernel's image as `GET_IMAGE` answers it, built from the kernel's own `BOOT_IMAGE`.
    ///
    /// Taken from the kernel rather than written out again on purpose: the invariant under test is
    /// that PM registers *every* slot the kernel's image owns, and a copy of the list here would
    /// pass while the kernel's grew.
    fn test_image() -> [arch_common::types::BootImage; kernel::table::NR_BOOT_PROCS] {
        let mut out = [const {
            arch_common::types::BootImage {
                proc_nr: 0,
                proc_name: [0; arch_common::types::PROC_NAME_LEN],
                endpoint: 0,
                start_addr: 0,
                len: 0,
            }
        }; kernel::table::NR_BOOT_PROCS];
        for (i, bi) in kernel::table::BOOT_IMAGE.iter().enumerate() {
            out[i].proc_nr = bi.proc_nr;
            out[i].endpoint = kernel::table::make_endpoint(0, bi.proc_nr);
            let n = core::cmp::min(bi.name.len(), arch_common::types::PROC_NAME_LEN - 1);
            out[i].proc_name[..n].copy_from_slice(&bi.name.as_bytes()[..n]);
        }
        out
    }

    /// The shape every test below starts from, because it is the shape PM starts from: an empty
    /// table, then the kernel's image registered into it. Returns how many slots that took.
    fn init_proc_with_boot_image() -> u32 {
        init_proc();
        unsafe { init_boot_procs(&test_image()) }
    }

    #[test]
    fn test_init_proc_clears_table() {
        let _idx = alloc_proc().expect("should find a free slot");
        assert!(PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed) > 0);
        init_proc();
        // Nothing is in use until the image is registered: the slots come from the kernel, not
        // from `init_proc`'s own idea of which ones the boot image owns.
        assert_eq!(PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed), 0);
    }

    /// Registration is by the kernel's process number, which is what makes `pm_isokendpt`'s
    /// arithmetic and `alloc_proc`'s child slot agree with the kernel. A table that registered the
    /// boot processes anywhere else was finding 39: the same process in two slots.
    #[test]
    fn test_init_boot_procs_registers_at_the_kernel_process_number() {
        let registered = init_proc_with_boot_image();
        assert_eq!(registered, arch_common::com::PROC_FS_PROC_NR as u32 + 1);
        unsafe {
            let base = MPROC.as_ptr();
            for entry in test_image().iter().filter(|e| e.proc_nr >= 0) {
                let rmp = &*base.add(entry.proc_nr as usize);
                assert_ne!(
                    rmp.mp_flags & IN_USE,
                    0,
                    "slot {} not in use",
                    entry.proc_nr
                );
                assert_eq!(rmp.mp_endpoint, entry.endpoint);
                assert_eq!(rmp.mp_pid, entry.proc_nr + 1);
                assert_eq!(rmp.mp_name[0], entry.proc_name[0] as i8);
            }
            // The slots past the image are free, so `alloc_proc` has them.
            let first_free = &*base.add(registered as usize);
            assert_eq!(first_free.mp_flags & IN_USE, 0);
        }
    }

    #[test]
    fn test_init_boot_procs_marks_system_processes_priv() {
        init_proc_with_boot_image();
        unsafe {
            let base = MPROC.as_ptr();
            // Every system process in the kernel's image is PRIV_PROC, so a signal broadcast
            // cannot terminate it and `exit_proc` refuses to kill one. INIT is the first *user*
            // process and must receive ^C.
            for entry in test_image().iter().filter(|e| e.proc_nr >= 0) {
                let rmp = &*base.add(entry.proc_nr as usize);
                let want = entry.proc_nr < arch_common::com::INIT_PROC_NR;
                assert_eq!(
                    rmp.mp_flags & PRIV_PROC != 0,
                    want,
                    "slot {} (PRIV_PROC)",
                    entry.proc_nr
                );
            }
        }
    }

    /// C's `sef_cb_init_fresh` gives INIT itself as its parent, RS's parent is INIT, and every
    /// other system process's parent is RS. SCHED's `do_start_scheduling` needs INIT's parent to
    /// equal its endpoint to take it over as the first scheduled process.
    #[test]
    fn test_init_boot_procs_sets_parents() {
        init_proc_with_boot_image();
        unsafe {
            let base = MPROC.as_ptr();
            let init = &*base.add(arch_common::com::INIT_PROC_NR as usize);
            assert_eq!(init.mp_parent, arch_common::com::INIT_PROC_NR);
            let rs = &*base.add(arch_common::com::RS_PROC_NR as usize);
            assert_eq!(rs.mp_parent, arch_common::com::INIT_PROC_NR);
            let vfs = &*base.add(arch_common::com::VFS_PROC_NR as usize);
            assert_eq!(vfs.mp_parent, arch_common::com::RS_PROC_NR);
        }
    }

    /// The kernel's image names every kernel task too, with negative process numbers. They are not
    /// PM's to manage and must not take a slot.
    #[test]
    fn test_init_boot_procs_skips_kernel_tasks() {
        let tasks = test_image().iter().filter(|e| e.proc_nr < 0).count();
        assert_eq!(tasks, kernel::proc::NR_TASKS);
        unsafe {
            let registered = init_proc_with_boot_image();
            let base = MPROC.as_ptr();
            assert_eq!(
                registered,
                kernel::table::NR_BOOT_PROCS as u32 - tasks as u32
            );
            assert_eq!(
                (*base.add(0)).mp_pid,
                1,
                "slot 0 is PM, whatever the image says"
            );
        }
    }

    /// The first slot `alloc_proc` hands out must be one the kernel's image does not own: a fork
    /// child is created by the *kernel* at PM's chosen slot, so a collision overwrites a live
    /// server's Proc rather than failing.
    #[test]
    fn test_alloc_proc_skips_every_boot_slot() {
        init_proc_with_boot_image();
        let slot = alloc_proc().expect("a free slot");
        assert!(
            slot > arch_common::com::WLS_PROC_NR as usize,
            "alloc_proc returned {slot}, which the kernel's image owns"
        );
    }

    #[test]
    fn test_pm_isokendpt_places_registered_processes() {
        init_proc_with_boot_image();
        unsafe {
            for entry in test_image().iter().filter(|e| e.proc_nr >= 0) {
                assert_eq!(
                    pm_isokendpt(entry.endpoint),
                    Some(entry.proc_nr as usize),
                    "endpoint {}",
                    entry.endpoint
                );
            }
            // An endpoint whose generation is not the one recorded is a different process in the
            // same slot, and must not be taken for the one that is there.
            assert_eq!(
                pm_isokendpt(arch_common::com::PM_PROC_NR),
                Some(arch_common::com::PM_PROC_NR as usize)
            );
            assert!(
                pm_isokendpt(kernel::table::make_endpoint(
                    1,
                    arch_common::com::PM_PROC_NR
                ))
                .is_none()
            );
            // Kernel tasks have negative endpoints and are nobody's slot.
            assert!(pm_isokendpt(arch_common::com::SYSTEM).is_none());
            assert!(pm_isokendpt(-1).is_none());
        }
    }

    /// A sender PM has never heard of is registered at the slot its endpoint names — the process
    /// the kernel created outside the image table, which is finding 39's other half.
    #[test]
    fn test_pm_register_sender_registers_an_unknown_process() {
        init_proc_with_boot_image();
        let slot = arch_common::com::WS_PROC_NR as usize + 4;
        let endpoint = slot as i32;
        assert_eq!(unsafe { pm_isokendpt(endpoint) }, None);
        assert_eq!(unsafe { pm_register_sender(endpoint) }, Some(slot));
        assert_eq!(unsafe { pm_isokendpt(endpoint) }, Some(slot));
        unsafe {
            let base = MPROC.as_ptr();
            let rmp = &*base.add(slot);
            assert_eq!(rmp.mp_endpoint, endpoint);
            assert_eq!(rmp.mp_pid, slot as i32 + 1);
            // Past INIT, so a user process: it may exit, and a ^C broadcast may reach it.
            assert_eq!(rmp.mp_flags & PRIV_PROC, 0);
        }
    }

    /// Registering a raw endpoint would let the kernel's process and PM's be different processes:
    /// the slot already holds something, so the sender cannot be placed at all.
    #[test]
    fn test_pm_register_sender_refuses_an_occupied_slot() {
        init_proc_with_boot_image();
        let slot = arch_common::com::MEM_PROC_NR as usize;
        // A second generation of the same slot: `endpoint_slot` still names slot 3, which holds
        // the image's `memory`, so there is nowhere to put the sender.
        let other = kernel::table::make_endpoint(1, slot as i32);
        assert_eq!(unsafe { pm_register_sender(other) }, None);
        unsafe {
            let base = MPROC.as_ptr();
            assert_eq!((*base.add(slot)).mp_endpoint, arch_common::com::MEM_PROC_NR);
        }
    }

    #[test]
    fn test_pm_register_sender_bounds() {
        init_proc_with_boot_image();
        assert_eq!(
            unsafe { pm_register_sender(arch_common::com::SYSTEM) },
            None
        );
        // An endpoint whose process number is outside the table.
        assert_eq!(unsafe { pm_register_sender(NR_PROCS as i32 + 5) }, None);
    }

    /// Reset a free slot as an in-use user process with an endpoint/pid.
    fn test_sig_slot(slot: usize, ep: i32, pid: i32) {
        unsafe {
            let base = MPROC.as_ptr();
            let rmp = &mut *base.add(slot);
            *rmp = MProc::zeroed();
            rmp.mp_flags = IN_USE;
            rmp.mp_endpoint = ep;
            rmp.mp_pid = pid;
            rmp.mp_tracer = NO_TRACER;
            rmp.mp_magic = MP_MAGIC;
        }
    }

    // --- signal-delivery pins ---

    #[test]
    fn test_apply_action_sig_ign_sets_ignore() {
        let mut mp = MProc::zeroed();
        apply_action(&mut mp, SIGINT, SIG_IGN, 0, 0);
        assert!(mp.mp_ignore.sigismember(SIGINT));
        assert!(!mp.mp_catch.sigismember(SIGINT));
        assert_eq!(mp.mp_sigreturn, 0);
    }

    #[test]
    fn test_apply_action_sig_dfl_clears_both() {
        let mut mp = MProc::zeroed();
        mp.mp_ignore.sigaddset(SIGINT);
        mp.mp_catch.sigaddset(SIGQUIT);
        mp.mp_sigreturn = 0x1234;
        apply_action(&mut mp, SIGINT, SIG_DFL, 0, 0);
        assert!(!mp.mp_ignore.sigismember(SIGINT));
        assert!(
            mp.mp_catch.sigismember(SIGQUIT),
            "unrelated signals untouched"
        );
        assert_eq!(mp.mp_sigreturn, 0x1234);
    }

    #[test]
    fn test_apply_action_catch_registers_handler_no_mask() {
        let mut mp = MProc::zeroed();
        apply_action(&mut mp, SIGINT, 0x1000_2000, 0, 0);
        assert!(mp.mp_catch.sigismember(SIGINT));
        assert_eq!(mp.mp_sigreturn, 0x1000_2000);
        // Registration must NOT block the handled signal — blocking it here
        // would make it permanently undeliverable (the mask is applied at
        // delivery and restored from the sigframe on sigreturn).
        assert!(!mp.mp_sigmask.sigismember(SIGINT), "signo not auto-masked");
    }

    #[test]
    fn test_sig_proc_ignored_signal_is_dropped() {
        init_proc();
        test_sig_slot(12, 42, 100);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_ignore.sigaddset(SIGINT);
            sig_proc(12, SIGINT, false, true);
            let rmp = &*base.add(12);
            assert!(!rmp.mp_sigpending.sigismember(SIGINT));
            assert_eq!(
                rmp.mp_flags & EXITING,
                0,
                "ignored signal must not terminate"
            );
        }
    }

    #[test]
    fn test_sig_proc_blocked_signal_pends() {
        init_proc();
        test_sig_slot(12, 42, 100);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_sigmask.sigaddset(SIGINT);
            sig_proc(12, SIGINT, false, true);
            let rmp = &*base.add(12);
            assert!(rmp.mp_sigpending.sigismember(SIGINT));
            assert!(
                rmp.mp_ksigpending.sigismember(SIGINT),
                "ksig pending tracked"
            );
        }
    }

    #[test]
    fn test_sig_proc_priv_slot_never_exits() {
        init_proc();
        test_sig_slot(12, 42, 100);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_flags |= PRIV_PROC;
            // SIGKILL on a priv slot must not reach exit_proc (which would
            // asynsend3 to VFS — a host syscall — so a regression crashes
            // this test loudly instead of passing silently).
            sig_proc(12, SIGKILL, false, true);
            let rmp = &*base.add(12);
            assert_eq!(rmp.mp_flags & EXITING, 0, "priv proc must not exit");
        }
    }

    #[test]
    fn test_check_sig_pid_targets_only_that_pid() {
        init_proc();
        test_sig_slot(12, 42, 100);
        test_sig_slot(13, 43, 101);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_sigmask.sigaddset(SIGINT);
            (*base.add(13)).mp_sigmask.sigaddset(SIGINT);
            let _ = check_sig(100, 0, SIGINT, true);
            assert!((*base.add(12)).mp_sigpending.sigismember(SIGINT));
            assert!(!(*base.add(13)).mp_sigpending.sigismember(SIGINT));
        }
    }

    #[test]
    fn test_check_sig_broadcast_skips_priv_and_pends_blocked() {
        init_proc();
        test_sig_slot(12, 42, 100);
        test_sig_slot(13, 43, 101);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_flags |= PRIV_PROC;
            (*base.add(12)).mp_sigmask.sigaddset(SIGINT);
            (*base.add(13)).mp_sigmask.sigaddset(SIGINT);
            let _ = check_sig(-1, 0, SIGINT, true);
            assert!(
                !(*base.add(12)).mp_sigpending.sigismember(SIGINT),
                "priv slot must be skipped by broadcast"
            );
            assert!((*base.add(13)).mp_sigpending.sigismember(SIGINT));
        }
    }

    #[test]
    fn test_process_ksig_sigint_direct_target() {
        // v1: sigchar targets tty_incaller (the reader) and process_ksig
        // delivers INT/QUIT/WINCH/INFO to the reported endpoint only. A
        // group broadcast would also hit the shell (no setpgid yet), and
        // delivering into the shell's waitpid without completing the syscall
        // froze it (observed: sigtest ^C stranded the shell mid-waitpid).
        init_proc();
        // The endpoint names the slot, as it must for anything that arrives as a message source
        // rather than as a pid: PM places a sender by its endpoint.
        test_sig_slot(12, 12, 100);
        test_sig_slot(13, 13, 101);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_flags |= PRIV_PROC;
            (*base.add(12)).mp_sigmask.sigaddset(SIGINT);
            (*base.add(13)).mp_sigmask.sigaddset(SIGINT);
            let count = process_ksig(12, SIGINT);
            assert!(!(*base.add(12)).mp_sigpending.sigismember(SIGINT));
            assert!(
                !(*base.add(13)).mp_sigpending.sigismember(SIGINT),
                "other endpoint must not be signaled"
            );
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn test_check_sig_group_targets_only_that_group() {
        init_proc();
        test_sig_slot(12, 42, 100);
        test_sig_slot(13, 43, 101);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_procgrp = 5;
            (*base.add(13)).mp_procgrp = 9;
            (*base.add(12)).mp_sigmask.sigaddset(SIGINT);
            (*base.add(13)).mp_sigmask.sigaddset(SIGINT);
            let _ = check_sig(0, 5, SIGINT, true);
            assert!(
                (*base.add(12)).mp_sigpending.sigismember(SIGINT),
                "pgrp 5 member pended"
            );
            assert!(
                !(*base.add(13)).mp_sigpending.sigismember(SIGINT),
                "other pgrp untouched"
            );
        }
    }

    #[test]
    fn test_process_ksig_sigint_does_not_broadcast_to_group() {
        // With no job control, the reported endpoint is the only target — a
        // pgrp broadcast has no meaning yet (all processes share the shell's
        // group). See test_process_ksig_sigint_direct_target.
        init_proc();
        test_sig_slot(12, 12, 100);
        test_sig_slot(13, 13, 101);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_procgrp = 5;
            (*base.add(13)).mp_procgrp = 9;
            (*base.add(12)).mp_sigmask.sigaddset(SIGINT);
            (*base.add(13)).mp_sigmask.sigaddset(SIGINT);
            // Signal the pgrp-5 process: only the reported endpoint moves.
            let count = process_ksig(12, SIGINT);
            assert!((*base.add(12)).mp_sigpending.sigismember(SIGINT));
            assert!(!(*base.add(13)).mp_sigpending.sigismember(SIGINT));
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn test_process_ksig_reply_classifies_exit_vs_signal() {
        init_proc();
        // Unknown endpoint: the broadcast arm still runs, but every in-use
        // slot is a PRIV_PROC placeholder, so sig_proc drops the signal.
        let is_exit = unsafe { process_ksig_reply(9999, 0) };
        assert!(is_exit, "no pending bits => pure exit notification");
        let is_exit = unsafe { process_ksig_reply(9999, 1u128 << SIGINT) };
        assert!(!is_exit, "pending bits => signal, never an exit");
    }

    #[test]
    fn test_process_ksig_reply_delivers_signal_bits() {
        init_proc();
        test_sig_slot(12, 12, 100);
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(12)).mp_sigmask.sigaddset(SIGINT);
            let is_exit = process_ksig_reply(12, 1u128 << SIGINT);
            assert!(!is_exit);
            assert!((*base.add(12)).mp_sigpending.sigismember(SIGINT));
        }
    }

    #[test]
    fn test_alloc_proc_returns_valid_slot() {
        init_proc_with_boot_image();
        let idx = alloc_proc().expect("should find a free slot");
        assert!(idx < NR_PROCS);
        unsafe {
            let base = MPROC.as_ptr();
            let rmp = &*base.add(idx);
            assert!(rmp.in_use());
            assert_eq!(rmp.mp_magic, MP_MAGIC);
        }
    }

    #[test]
    fn test_free_proc_clears_slot() {
        let boot = init_proc_with_boot_image();
        let idx = alloc_proc().expect("should find a free slot");
        assert_eq!(
            PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed),
            boot + 1
        );
        unsafe {
            free_proc(idx);
        }
        unsafe {
            let base = MPROC.as_ptr();
            let rmp = &*base.add(idx);
            assert!(!rmp.in_use());
            assert_eq!(rmp.mp_magic, 0);
            // Back to the image's slots and nothing else.
            assert_eq!(
                PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed),
                boot
            );
        }
    }

    #[test]
    fn test_alloc_proc_exhaustion() {
        let boot = init_proc_with_boot_image() as usize;
        let mut count = 0;
        while alloc_proc().is_some() {
            count += 1;
        }
        assert_eq!(count, NR_PROCS - boot);
    }

    #[test]
    fn test_procs_in_use_tracking() {
        let boot = init_proc_with_boot_image();
        assert_eq!(
            PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed),
            boot
        );
        let a = alloc_proc().unwrap();
        assert_eq!(
            PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed),
            boot + 1
        );
        let b = alloc_proc().unwrap();
        assert_eq!(
            PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed),
            boot + 2
        );
        unsafe {
            free_proc(a);
        }
        assert_eq!(
            PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed),
            boot + 1
        );
        unsafe {
            free_proc(b);
        }
        assert_eq!(
            PROCS_IN_USE.load(core::sync::atomic::Ordering::Relaxed),
            boot
        );
    }

    #[test]
    fn test_alarm_set_and_active() {
        init_proc();
        let idx = alloc_proc().unwrap();
        assert!(!alarm_is_active(idx));
        set_alarm(idx, 100);
        assert!(alarm_is_active(idx));
    }

    #[test]
    fn test_alarm_cancel() {
        init_proc();
        let idx = alloc_proc().unwrap();
        set_alarm(idx, 100);
        assert!(alarm_is_active(idx));
        cancel_alarm(idx);
        assert!(!alarm_is_active(idx));
    }

    #[test]
    fn test_sigset_size() {
        assert_eq!(core::mem::size_of::<SigSet>(), 16);
    }

    #[test]
    fn test_mproc_size() {
        let mproc_size = core::mem::size_of::<MProc>();
        assert!(mproc_size > 400);
        assert!(mproc_size < 2048);
    }

    #[test]
    fn test_get_proc_none_for_unused_slot() {
        init_proc();
        unsafe {
            // Slot 0 is PM (a boot process), so use a non-boot slot.
            assert!(get_proc(66).is_none());
            assert!(get_proc_mut(66).is_none());
        }
    }

    #[test]
    fn test_get_proc_returns_slot() {
        init_proc();
        let idx = alloc_proc().unwrap();
        unsafe {
            let p = get_proc(idx).expect("should find process");
            assert!(p.in_use());
            assert_eq!(p.mp_magic, MP_MAGIC);
            let p = get_proc_mut(idx).expect("should find process mut");
            p.mp_pid = 42;
            assert_eq!(p.mp_pid, 42);
        }
    }

    #[test]
    fn test_get_proc_out_of_bounds() {
        unsafe {
            assert!(get_proc(NR_PROCS).is_none());
            assert!(get_proc_mut(NR_PROCS).is_none());
        }
    }

    #[test]
    fn test_pm_isokendpt() {
        init_proc();
        let idx = alloc_proc().unwrap();
        unsafe {
            let endpoint = idx as i32;
            let base = MPROC.as_ptr();
            (*base.add(idx)).mp_endpoint = endpoint;
            assert_eq!(pm_isokendpt(endpoint), Some(idx));
            assert_eq!(pm_isokendpt(9999), None);
        }
    }

    #[test]
    fn test_do_fork() {
        init_proc();
        let parent = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_pid = 100;
            let child = do_fork(parent).unwrap();
            let child_rmp = &*base.add(child);
            assert!(child != parent);
            assert!(child_rmp.in_use());
            assert_eq!(child_rmp.mp_magic, MP_MAGIC);
        }
    }

    #[test]
    fn test_pm_server_main_callable() {
        pm_server_main();
    }

    #[test]
    fn test_send_kernel_call_host_build() {
        // On host builds (not target_os = "minix"), send_kernel_call
        // returns ENOMEM (-12) without calling the kernel.
        let mut msg = Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        };
        let result = send_kernel_call(0, &mut msg);
        assert_eq!(result, -12); // ENOMEM on host
    }

    #[test]
    fn test_handle_waitpid_blocks_on_no_zombie() {
        init_proc();
        let parent = alloc_proc().unwrap();
        let mut msg = Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        };
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE;
            (*base.add(parent)).mp_pid = 1;
            // Set wpid = -1 (wait for any child)
            msg.m_payload.m1.m1i1 = -1;
        }
        let result = unsafe { handle_waitpid(parent, &mut msg) };
        // No zombie children exist, should return EDONTREPLY to block
        assert_eq!(result, EDONTREPLY);
        // mp_wpid should be set to -1 (wait for any child)
        unsafe {
            let base = MPROC.as_ptr();
            assert_eq!((*base.add(parent)).mp_wpid, -1);
        }
    }

    #[test]
    fn test_handle_waitpid_returns_zombie_immediately() {
        init_proc();
        let parent = alloc_proc().unwrap();
        let child = alloc_proc().unwrap();
        let mut msg = Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        };
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE;
            (*base.add(parent)).mp_pid = 1;
            (*base.add(child)).mp_flags |= IN_USE | ZOMBIE;
            (*base.add(child)).mp_pid = 2;
            (*base.add(child)).mp_parent = parent as i32;
            (*base.add(child)).mp_exitstatus = 42;
            // Set wpid = -1 (wait for any child)
            msg.m_payload.m1.m1i1 = -1;
        }
        let result = unsafe { handle_waitpid(parent, &mut msg) };
        // Zombie child exists, should return OK with pid+status
        assert_eq!(result, OK);
        unsafe {
            assert_eq!(msg.m_payload.m1.m1i1, 2); // pid
            assert_eq!(msg.m_payload.m1.m1i2, w_exitcode(42, 0)); // status
            assert_eq!(msg.m_payload.m1.m1i3, 0); // child real uid
        }
    }

    #[test]
    fn test_do_waitpid_no_children() {
        init_proc();
        let parent = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE;
        }
        let r = unsafe { do_waitpid(parent, -1, 0) };
        assert!(r.is_err());
    }

    #[test]
    fn test_do_waitpid_wnohang_no_children() {
        init_proc();
        let parent = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE;
        }
        // No zombie + WNOHANG → EAGAIN (non-blocking miss).
        let r = unsafe { do_waitpid(parent, -1, WNOHANG) };
        assert_eq!(r, Err(EAGAIN));
    }

    #[test]
    fn test_do_waitpid_wnohang_with_zombie() {
        init_proc();
        let parent = alloc_proc().unwrap();
        let child = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE;
            (*base.add(parent)).mp_pid = 1;
            (*base.add(child)).mp_flags |= IN_USE | ZOMBIE;
            (*base.add(child)).mp_pid = 2;
            (*base.add(child)).mp_parent = parent as i32;
            (*base.add(child)).mp_exitstatus = 9;
        }
        // Zombie present → reaped even with WNOHANG.
        let r = unsafe { do_waitpid(parent, -1, WNOHANG) };
        assert_eq!(r, Ok((2, w_exitcode(9, 0), 0)));
    }

    #[test]
    fn test_handle_waitpid_wnohang_returns_eagain() {
        init_proc();
        let parent = alloc_proc().unwrap();
        let mut msg = Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        };
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE;
            (*base.add(parent)).mp_pid = 1;
            // wpid = -1, options = WNOHANG (m1i2).
            msg.m_payload.m1.m1i1 = -1;
            msg.m_payload.m1.m1i2 = WNOHANG;
        }
        let result = unsafe { handle_waitpid(parent, &mut msg) };
        assert_eq!(result, EAGAIN);
        // The caller must not be marked WAITING on a WNOHANG miss.
        unsafe {
            let base = MPROC.as_ptr();
            assert_eq!((*base.add(parent)).mp_flags & WAITING, 0);
        }
    }

    #[test]
    fn test_do_waitpid_finds_zombie() {
        init_proc();
        let parent = alloc_proc().unwrap();
        let child = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE;
            (*base.add(parent)).mp_pid = 1;
            (*base.add(child)).mp_flags |= IN_USE | ZOMBIE;
            (*base.add(child)).mp_pid = 2;
            (*base.add(child)).mp_parent = parent as i32;
            (*base.add(child)).mp_exitstatus = 7;
        }
        let r = unsafe { do_waitpid(parent, -1, 0) };
        assert_eq!(r, Ok((2, w_exitcode(7, 0), 0)));
        // Child slot should be freed
        unsafe {
            let base = MPROC.as_ptr();
            assert_eq!((*base.add(child)).mp_flags & IN_USE, 0);
        }
    }

    /// A child that exits while its parent is blocked in waitpid is replied to
    /// from `tell_parent`, which marks the slot TOLD_PARENT. Nothing is left to
    /// reap it, so `complete_exit` — C's exit_restart, run right after exit_proc
    /// because this port's VFS_PM_EXIT carries no reply — is what frees it.
    /// Without that the slot stays IN_USE for the life of the session, and every
    /// command a shell runs takes a fresh one.
    #[test]
    fn test_complete_exit_frees_a_slot_whose_parent_was_told() {
        init_proc();
        let parent = alloc_proc().unwrap();
        let child = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE | WAITING;
            (*base.add(parent)).mp_pid = 1;
            (*base.add(parent)).mp_wpid = 2;
            (*base.add(child)).mp_flags |= IN_USE;
            (*base.add(child)).mp_pid = 2;
            (*base.add(child)).mp_parent = parent as i32;
        }

        unsafe { exit_proc(child, 5, false) };
        unsafe {
            let base = MPROC.as_ptr();
            assert_ne!((*base.add(child)).mp_flags & TOLD_PARENT, 0);
            // Still in use: the exit was reported to the parent, not reaped.
            assert_ne!((*base.add(child)).mp_flags & IN_USE, 0);
        }

        unsafe { complete_exit(child) };
        unsafe {
            let base = MPROC.as_ptr();
            assert_eq!((*base.add(child)).mp_flags & IN_USE, 0);
        }
    }

    /// The other half: a child that exits before its parent waits is a zombie,
    /// and `complete_exit` must leave the slot alone so the parent's waitpid can
    /// still collect the status.
    #[test]
    fn test_complete_exit_leaves_a_zombie_for_its_parent() {
        init_proc();
        let parent = alloc_proc().unwrap();
        let child = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(parent)).mp_flags |= IN_USE;
            (*base.add(parent)).mp_pid = 1;
            (*base.add(child)).mp_flags |= IN_USE;
            (*base.add(child)).mp_pid = 2;
            (*base.add(child)).mp_parent = parent as i32;
        }

        unsafe { exit_proc(child, 5, false) };
        unsafe { complete_exit(child) };
        unsafe {
            let base = MPROC.as_ptr();
            assert_ne!((*base.add(child)).mp_flags & ZOMBIE, 0);
            assert_ne!((*base.add(child)).mp_flags & IN_USE, 0);
        }

        let r = unsafe { do_waitpid(parent, -1, 0) };
        assert_eq!(r, Ok((2, w_exitcode(5, 0), 0)));
        unsafe {
            let base = MPROC.as_ptr();
            assert_eq!((*base.add(child)).mp_flags & IN_USE, 0);
        }
    }

    /// `exit_proc` refuses a system process (it signals it instead), so nothing
    /// marked EXITING: `complete_exit` must not tear its slot down.
    #[test]
    fn test_complete_exit_skips_a_process_that_did_not_exit() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(slot)).mp_flags |= IN_USE | PRIV_PROC;
            (*base.add(slot)).mp_pid = 1;
        }
        unsafe { exit_proc(slot, 0, false) };
        unsafe { complete_exit(slot) };
        unsafe {
            let base = MPROC.as_ptr();
            assert_ne!((*base.add(slot)).mp_flags & IN_USE, 0);
        }
    }

    // Phase J1 credential API (C pm/getset.c semantics)

    unsafe fn setup_cred_proc(slot: usize, ruid: i32, euid: i32, rgid: i32, egid: i32) {
        let base = MPROC.as_ptr();
        let rmp = unsafe { &mut *base.add(slot) };
        rmp.mp_flags |= IN_USE;
        rmp.mp_realuid = ruid;
        rmp.mp_effuid = euid;
        rmp.mp_realgid = rgid;
        rmp.mp_effgid = egid;
        rmp.mp_ngroups = 0;
        rmp.mp_pid = 0;
        rmp.mp_procgrp = 0;
    }

    fn cred_msg() -> Message {
        Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        }
    }

    #[test]
    fn test_do_set_nonroot_cannot_setuid_root() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 100, 100, 50, 50);
        }
        let r = unsafe { do_set(slot, PM_SETUID, 0) };
        assert_eq!(r, Err(EPERM), "non-root must not escalate to root");
    }

    #[test]
    fn test_do_set_root_can_setuid_any() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 0, 0, 0, 0);
        }
        let r = unsafe { do_set(slot, PM_SETUID, 100) };
        assert_eq!(r, Ok(arch_common::com::VFS_PM_SETUID));
        let base = MPROC.as_ptr();
        let rmp = unsafe { &*base.add(slot) };
        assert_eq!(rmp.mp_realuid, 100);
        assert_eq!(rmp.mp_effuid, 100);
    }

    #[test]
    fn test_do_set_seteuid_changes_effective_only() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 0, 0, 0, 0);
        }
        let r = unsafe { do_set(slot, PM_SETEUID, 100) };
        assert_eq!(r, Ok(arch_common::com::VFS_PM_SETUID));
        let base = MPROC.as_ptr();
        let rmp = unsafe { &*base.add(slot) };
        assert_eq!(rmp.mp_realuid, 0, "seteuid keeps the real uid");
        assert_eq!(rmp.mp_effuid, 100);
    }

    #[test]
    fn test_do_set_nonroot_setgid_only_to_realgid() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 100, 100, 50, 50);
        }
        let r = unsafe { do_set(slot, PM_SETGID, 60) };
        assert_eq!(
            r,
            Err(EPERM),
            "non-root may not switch gid away from real gid"
        );
        let r = unsafe { do_set(slot, PM_SETGID, 50) };
        assert_eq!(r, Ok(arch_common::com::VFS_PM_SETGID));
        let base = MPROC.as_ptr();
        let rmp = unsafe { &*base.add(slot) };
        assert_eq!(rmp.mp_realgid, 50);
        assert_eq!(rmp.mp_effgid, 50);
    }

    #[test]
    fn test_do_setgroups_root_only() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 100, 100, 50, 50);
        }
        // Non-root: EPERM.
        let r = unsafe { do_setgroups(slot, 0, 0) };
        assert_eq!(r, Err(EPERM));
        // Root with zero groups: OK (host path needs no user copy).
        let base = MPROC.as_ptr();
        unsafe {
            (*base.add(slot)).mp_effuid = 0;
        }
        let r = unsafe { do_setgroups(slot, 0, 0) };
        assert_eq!(r, Ok(arch_common::com::VFS_PM_SETGROUPS));
        assert_eq!(unsafe { (*base.add(slot)).mp_ngroups }, 0);
    }

    #[test]
    fn test_do_setgroups_rejects_too_many() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 0, 0, 0, 0);
        }
        let r = unsafe { do_setgroups(slot, NGROUPS_MAX as i32 + 1, 0) };
        assert_eq!(r, Err(EINVAL));
    }

    #[test]
    fn test_ngroups_max_matches_vfs_credential_block() {
        // VFS sizes the credential block it hands an FS (and its own fproc
        // group array) with this value. If PM were the wider of the two, a
        // lookup for a caller with many groups would ship a block whose group
        // list is truncated.
        assert_eq!(NGROUPS_MAX, crate::vfs::consts::NGROUPS_MAX);
    }

    #[test]
    fn test_do_newexec_keeps_real_uid_on_setuid() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 100, 100, 50, 50);
        }
        let base = MPROC.as_ptr();
        unsafe {
            (*base.add(slot)).mp_tracer = NO_TRACER;
        }
        let mut msg = cred_msg();
        msg.m_payload.m1.m1i1 = 200; // new euid (setuid exec)
        msg.m_payload.m1.m1i2 = 60; // new egid
        let r = unsafe { do_newexec(slot, &mut msg) };
        assert_eq!(r, OK);
        let rmp = unsafe { &*base.add(slot) };
        assert_eq!(rmp.mp_effuid, 200, "effective uid rises");
        assert_eq!(rmp.mp_realuid, 100, "real uid is preserved");
        assert_eq!(rmp.mp_effgid, 60);
        assert_ne!(rmp.mp_flags & TAINTED, 0, "setuid exec taints");
    }

    #[test]
    fn test_do_newexec_plain_exec_clears_taint() {
        init_proc();
        let slot = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            setup_cred_proc(slot, 100, 100, 50, 50);
            (*base.add(slot)).mp_flags |= TAINTED; // stale taint from a past setuid exec
        }
        let mut msg = cred_msg();
        msg.m_payload.m1.m1i1 = -1; // no setuid bits
        msg.m_payload.m1.m1i2 = -1; // no setgid bits
        let r = unsafe { do_newexec(slot, &mut msg) };
        assert_eq!(r, OK);
        let rmp = unsafe { &*base.add(slot) };
        assert_eq!(rmp.mp_flags & TAINTED, 0, "plain exec clears taint");
        assert_eq!(rmp.mp_effuid, 100, "no setuid exec: ids unchanged");
    }

    #[test]
    fn test_do_newexec_id_mismatch_taints() {
        init_proc();
        let slot = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            setup_cred_proc(slot, 100, 200, 50, 50); // effuid != realuid
        }
        let mut msg = cred_msg();
        msg.m_payload.m1.m1i1 = -1;
        msg.m_payload.m1.m1i2 = -1;
        let r = unsafe { do_newexec(slot, &mut msg) };
        assert_eq!(r, OK);
        let rmp = unsafe { &*base.add(slot) };
        assert_ne!(
            rmp.mp_flags & TAINTED,
            0,
            "running with differing real/eff ids taints (C)"
        );
    }

    #[test]
    fn test_issetugid_reflects_taint() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 100, 100, 50, 50);
        }
        let base = MPROC.as_ptr();
        let mut msg = cred_msg();
        let r = unsafe { handle_issetugid(slot, &mut msg) };
        assert_eq!(r, OK);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 0);
        unsafe {
            (*base.add(slot)).mp_flags |= TAINTED;
        }
        let r = unsafe { handle_issetugid(slot, &mut msg) };
        assert_eq!(r, OK);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 1);
    }

    #[test]
    fn test_getsid_returns_procgrp() {
        init_proc();
        let a = alloc_proc().unwrap();
        let b = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(a)).mp_flags |= IN_USE;
            (*base.add(a)).mp_pid = 42;
            (*base.add(a)).mp_procgrp = 7;
            (*base.add(b)).mp_flags |= IN_USE;
            (*base.add(b)).mp_pid = 99;
            (*base.add(b)).mp_procgrp = 8;
        }
        let mut msg = cred_msg();
        msg.m_payload.m1.m1i1 = 42;
        let r = unsafe { handle_getsid(a, &mut msg) };
        assert_eq!(r, OK);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 7);
        msg.m_payload.m1.m1i1 = 12345;
        let r = unsafe { handle_getsid(a, &mut msg) };
        assert_eq!(r, ESRCH);
        msg.m_payload.m1.m1i1 = 0;
        let r = unsafe { handle_getsid(b, &mut msg) };
        assert_eq!(r, OK);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 8);
    }

    #[test]
    fn test_getpgrp_takes_pid_or_self() {
        init_proc();
        let a = alloc_proc().unwrap();
        let b = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(a)).mp_flags |= IN_USE;
            (*base.add(a)).mp_pid = 42;
            (*base.add(a)).mp_procgrp = 7;
            (*base.add(b)).mp_flags |= IN_USE;
            (*base.add(b)).mp_pid = 99;
            (*base.add(b)).mp_procgrp = 8;
        }
        let mut msg = cred_msg();
        // No pid: the caller's own group.
        let r = unsafe { handle_getpgrp(b, &mut msg) };
        assert_eq!(r, OK);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 8);
        // A named pid.
        msg.m_payload.m1.m1i1 = 42;
        let r = unsafe { handle_getpgrp(b, &mut msg) };
        assert_eq!(r, OK);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 7);
        // Unknown pid.
        msg.m_payload.m1.m1i1 = 12345;
        assert_eq!(unsafe { handle_getpgrp(b, &mut msg) }, ESRCH);
    }

    #[test]
    fn test_priority_get_and_set_on_self() {
        init_proc();
        let a = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(a)).mp_flags |= IN_USE;
            (*base.add(a)).mp_pid = 42;
        }
        let mut msg = cred_msg();

        // GETPRIORITY returns `mp_nice - PRIO_MIN` as the reply status, so a
        // nice value of 0 is 20.
        msg.m_type = PM_GETPRIORITY;
        msg.m_payload.m1.m1i1 = PRIO_PROCESS;
        msg.m_payload.m1.m1i2 = 0; // self
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, 20);

        // SETPRIORITY records the value and the next get reports it.
        msg.m_type = PM_SETPRIORITY;
        msg.m_payload.m1.m1i3 = 5;
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, OK);
        msg.m_type = PM_GETPRIORITY;
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, 25);

        // Out-of-range values clamp to PRIO_MAX rather than fail, as C's
        // sched_nice does.
        msg.m_type = PM_SETPRIORITY;
        msg.m_payload.m1.m1i3 = 999;
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, OK);
        assert_eq!(unsafe { (*MPROC.as_ptr().add(a)).mp_nice }, PRIO_MAX);

        // Any selector other than PRIO_PROCESS (1 = PRIO_PGRP) is unimplemented.
        msg.m_payload.m1.m1i1 = 1;
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, EINVAL);
    }

    #[test]
    fn test_priority_permissions() {
        init_proc();
        let a = alloc_proc().unwrap();
        let b = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(a)).mp_flags |= IN_USE;
            (*base.add(a)).mp_pid = 42;
            (*base.add(a)).mp_effuid = 100;
            (*base.add(b)).mp_flags |= IN_USE;
            (*base.add(b)).mp_pid = 99;
            (*base.add(b)).mp_effuid = 200;
        }
        let mut msg = cred_msg();
        msg.m_type = PM_GETPRIORITY;
        msg.m_payload.m1.m1i1 = PRIO_PROCESS;
        msg.m_payload.m1.m1i2 = 99; // another user's process
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, EPERM);

        // Unknown pid.
        msg.m_payload.m1.m1i2 = 12345;
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, ESRCH);

        // Same user: a non-root caller may make a process nicer but not less
        // nice (that would raise its priority).
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(b)).mp_effuid = 100;
        }
        msg.m_type = PM_SETPRIORITY;
        msg.m_payload.m1.m1i2 = 99;
        msg.m_payload.m1.m1i3 = -5;
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, EACCES);
        msg.m_payload.m1.m1i3 = 5;
        assert_eq!(unsafe { handle_priority(a, &mut msg) }, OK);
        assert_eq!(unsafe { (*MPROC.as_ptr().add(b)).mp_nice }, 5);
    }

    #[test]
    fn test_getgroups_count_query() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            setup_cred_proc(slot, 0, 0, 0, 0);
        }
        let base = MPROC.as_ptr();
        unsafe {
            (*base.add(slot)).mp_ngroups = 3;
            (*base.add(slot)).mp_sgroups[0] = 10;
            (*base.add(slot)).mp_sgroups[1] = 20;
            (*base.add(slot)).mp_sgroups[2] = 30;
        }
        let mut msg = cred_msg();
        // ngroups = 0 → count query.
        msg.m_payload.m1.m1i1 = 0;
        let r = unsafe { handle_getgroups(slot, &mut msg) };
        assert_eq!(r, OK);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 3);
        // Asking for fewer groups than available → EINVAL (C).
        msg.m_payload.m1.m1i1 = 2;
        let r = unsafe { handle_getgroups(slot, &mut msg) };
        assert_eq!(r, EINVAL);
    }

    // ---- J6 info calls: PM_SYSUNAME / PM_GETEPINFO / PM_GETPROCNR ----

    fn make_msg() -> Message {
        Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        }
    }

    #[test]
    fn test_sysuname_rejects_bad_field_and_req() {
        init_proc();
        let caller = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            (*base.add(caller)).mp_endpoint = 0x8000;
        }
        let mut msg = make_msg();
        // Field out of range.
        msg.m_payload.m1.m1i1 = UTS_GET; // req
        msg.m_payload.m1.m1i2 = UTS_MAX as i32;
        assert_eq!(unsafe { handle_sysuname(caller, &mut msg) }, EINVAL);
        msg.m_payload.m1.m1i2 = -1;
        assert_eq!(unsafe { handle_sysuname(caller, &mut msg) }, EINVAL);
        // Unsupported field (kernel arch, hostname, bus are NULL in uts_tbl).
        msg.m_payload.m1.m1i2 = 1; // _UTS_KERNEL
        assert_eq!(unsafe { handle_sysuname(caller, &mut msg) }, EINVAL);
        msg.m_payload.m1.m1i2 = 8; // _UTS_BUS
        assert_eq!(unsafe { handle_sysuname(caller, &mut msg) }, EINVAL);
        // _UTS_SET is unsupported.
        msg.m_payload.m1.m1i2 = 7; // _UTS_SYSNAME
        msg.m_payload.m1.m1i1 = 1; // _UTS_SET
        assert_eq!(unsafe { handle_sysuname(caller, &mut msg) }, EINVAL);
    }

    #[test]
    fn test_sysuname_get_returns_clamped_byte_count() {
        init_proc();
        let caller = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            (*base.add(caller)).mp_endpoint = 0x8000;
        }
        let mut msg = make_msg();
        msg.m_payload.m1.m1i1 = UTS_GET;
        msg.m_payload.m1.m1i2 = 7; // _UTS_SYSNAME = "Minix"
        // len = 64: full string + NUL. mess_lc_pm_sysuname (payload
        // offsets): req@m1i1, field@m1i2, len@raw[8..16], value@raw[16..24].
        unsafe {
            msg.m_payload.raw[8..16].copy_from_slice(&64u64.to_le_bytes());
            msg.m_payload.raw[16..24].copy_from_slice(&0x1234_0000u64.to_le_bytes());
        }
        assert_eq!(unsafe { handle_sysuname(caller, &mut msg) }, 6); // "Minix" + NUL
        // len = 3 clamps the copy (C: n = min(strlen+1, len)).
        unsafe {
            msg.m_payload.raw[8..16].copy_from_slice(&3u64.to_le_bytes());
        }
        assert_eq!(unsafe { handle_sysuname(caller, &mut msg) }, 3);
    }

    #[test]
    fn test_getepinfo_returns_uid_gid_and_pid() {
        init_proc();
        let caller = alloc_proc().unwrap();
        let target = alloc_proc().unwrap();
        // The endpoint is the one the target's slot would really have: PM places a sender by its
        // endpoint, and generation 1 is what a reused slot gets.
        let target_ep = kernel::table::make_endpoint(1, target as i32);
        let base = MPROC.as_ptr();
        unsafe {
            (*base.add(caller)).mp_flags |= IN_USE;
            (*base.add(target)).mp_flags |= IN_USE;
            (*base.add(target)).mp_endpoint = target_ep;
            (*base.add(target)).mp_pid = 42;
            (*base.add(target)).mp_effuid = 100;
            (*base.add(target)).mp_effgid = 50;
        }
        let mut msg = make_msg();
        msg.m_payload.m1.m1i1 = target_ep;
        // C returns the pid as the reply m_type; uid/gid in m1i1/m1i2.
        assert_eq!(unsafe { handle_getepinfo(caller, &mut msg) }, 42);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 100);
        assert_eq!(unsafe { msg.m_payload.m1.m1i2 }, 50);
        // Unknown endpoint → ESRCH.
        msg.m_payload.m1.m1i1 = 0x7FFF;
        assert_eq!(unsafe { handle_getepinfo(caller, &mut msg) }, ESRCH);
    }

    #[test]
    fn test_getepinfo_finds_pm_at_slot_zero() {
        init_proc_with_boot_image();
        // PM is slot 0 because the kernel's image says so, and its pid comes with it. The old
        // table registered the boot processes in slots `alloc_proc` happened to hand out, which
        // is the same process in two slots — finding 39.
        let mut msg = make_msg();
        msg.m_payload.m1.m1i1 = 0; // PM endpoint
        assert_eq!(unsafe { handle_getepinfo(0, &mut msg) }, 1);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 0); // PM runs as root
        assert_eq!(unsafe { msg.m_payload.m1.m1i2 }, 0);
    }

    #[test]
    fn test_pm_isokendpt_ignores_a_free_slot_holding_endpoint_zero() {
        init_proc();
        // A free slot is zeroed, and zero is PM's endpoint: only `IN_USE` tells the two apart, so
        // `pm_isokendpt` checks it before it answers with the slot.
        unsafe {
            let base = MPROC.as_ptr();
            let stray = &mut *base.add(7);
            *stray = MProc::zeroed();
            assert_eq!(stray.mp_endpoint, 0);
            assert_eq!(pm_isokendpt(0), None, "a free slot must not answer for PM");
        }
        let slots = init_proc_with_boot_image();
        assert_eq!(slots, arch_common::com::PROC_FS_PROC_NR as u32 + 1);
        let mut msg = make_msg();
        msg.m_payload.m1.m1i1 = 0; // PM endpoint
        assert_eq!(unsafe { handle_getepinfo(0, &mut msg) }, 1);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 0);
        assert_eq!(unsafe { msg.m_payload.m1.m1i2 }, 0);
    }

    #[test]
    fn test_getprocnr_requires_rs_and_finds_by_pid() {
        init_proc();
        let caller = alloc_proc().unwrap();
        let target = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            (*base.add(caller)).mp_flags |= IN_USE;
            (*base.add(caller)).mp_endpoint = 0x8000; // generation 1 of slot 0: not RS
            (*base.add(target)).mp_flags |= IN_USE;
            (*base.add(target)).mp_endpoint = 0x8012;
            (*base.add(target)).mp_pid = 42;
        }
        let mut msg = make_msg();
        // Non-RS caller → EPERM (C's who_e check).
        msg.m_payload.m1.m1i1 = 42;
        assert_eq!(unsafe { handle_getprocnr(caller, &mut msg) }, EPERM);
        // RS caller finds the endpoint by pid.
        unsafe {
            (*base.add(caller)).mp_endpoint = arch_common::com::RS_PROC_NR;
        }
        assert_eq!(unsafe { handle_getprocnr(caller, &mut msg) }, OK);
        assert_eq!(unsafe { msg.m_payload.m1.m1i1 }, 0x8012);
        // Unknown pid → ESRCH.
        msg.m_payload.m1.m1i1 = 9999;
        assert_eq!(unsafe { handle_getprocnr(caller, &mut msg) }, ESRCH);
    }

    // ---- PM_PTRACE (handle_trace / trace_stop / traced waitpid) ----

    /// Set up `slot` as a root process with the given pid/endpoint.
    unsafe fn setup_root(slot: usize, pid: i32, endpoint: i32) {
        let base = MPROC.as_ptr();
        unsafe {
            (*base.add(slot)).mp_flags |= IN_USE;
            (*base.add(slot)).mp_pid = pid;
            (*base.add(slot)).mp_endpoint = endpoint;
            (*base.add(slot)).mp_effuid = 0;
            (*base.add(slot)).mp_effgid = 0;
            (*base.add(slot)).mp_realuid = 0;
            (*base.add(slot)).mp_realgid = 0;
        }
    }

    #[test]
    fn test_trace_ok_sets_tracer_to_parent() {
        init_proc();
        let caller = alloc_proc().unwrap();
        let parent = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            setup_root(caller, 1, 0x8000);
            (*base.add(caller)).mp_parent = parent as i32;
            (*base.add(caller)).mp_tracer = NO_TRACER;
        }
        let mut msg = make_msg();
        msg.m_payload.m1.m1i2 = T_OK;
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, OK);
        unsafe {
            assert_eq!((*base.add(caller)).mp_tracer, parent as i32);
            assert_eq!(
                i64::from_ne_bytes(msg.m_payload.raw[8..16].try_into().unwrap()),
                0
            );
        }
        // A second TRACEME is EBUSY (already traced).
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, EBUSY);
    }

    #[test]
    fn test_trace_attach_permission_errors() {
        init_proc();
        let caller = alloc_proc().unwrap();
        unsafe {
            setup_root(caller, 1, 0x8000);
        }
        let mut msg = make_msg();
        msg.m_payload.m1.m1i2 = T_ATTACH;
        // Unknown pid → ESRCH.
        msg.m_payload.m1.m1i1 = 9999;
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, ESRCH);
        // Self-attach → EPERM.
        msg.m_payload.m1.m1i1 = 1;
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, EPERM);
        // T_STOP is not exposed to user programs (C).
        msg.m_payload.m1.m1i1 = 0;
        msg.m_payload.m1.m1i2 = T_STOP;
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, EINVAL);
    }

    #[test]
    fn test_trace_attach_sets_tracer_and_stops() {
        init_proc();
        let caller = alloc_proc().unwrap();
        let target = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            setup_root(caller, 1, 0x8000);
            setup_root(target, 2, 0x8010);
            (*base.add(target)).mp_tracer = NO_TRACER;
        }
        let mut msg = make_msg();
        msg.m_payload.m1.m1i2 = T_ATTACH;
        msg.m_payload.m1.m1i1 = 2;
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, OK);
        unsafe {
            // mp_tracer is a slot index (C who_p); options = TO_NOEXEC.
            assert_eq!((*base.add(target)).mp_tracer, caller as i32);
            assert_eq!((*base.add(target)).mp_trace_flags, TO_NOEXEC);
            // SIGSTOP diverted to the tracer → child stopped.
            assert_ne!((*base.add(target)).mp_flags & TRACE_STOPPED, 0);
            assert!((*base.add(target)).mp_sigtrace.sigismember(SIGSTOP));
        }
        // Already traced → EBUSY.
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, EBUSY);
    }

    #[test]
    fn test_trace_control_requires_stopped_child() {
        init_proc();
        let caller = alloc_proc().unwrap();
        let target = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            setup_root(caller, 1, 0x8000);
            setup_root(target, 2, 0x8010);
            (*base.add(target)).mp_tracer = caller as i32;
        }
        let mut msg = make_msg();
        msg.m_payload.m1.m1i2 = T_RESUME;
        msg.m_payload.m1.m1i1 = 2;
        // Traced but not stopped → EBUSY.
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, EBUSY);
        // Not traced by this caller → ESRCH.
        unsafe {
            (*base.add(target)).mp_tracer = NO_TRACER;
        }
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, ESRCH);
        // Bad signal number on resume → EINVAL.
        unsafe {
            (*base.add(target)).mp_tracer = caller as i32;
            (*base.add(target)).mp_flags |= TRACE_STOPPED;
            msg.m_payload.raw[24..32].copy_from_slice(&(_NSIG as i64).to_le_bytes());
        }
        assert_eq!(unsafe { handle_trace(caller, &mut msg) }, EINVAL);
    }

    #[test]
    fn test_trace_stop_clears_waiting_on_tracer() {
        init_proc();
        let tracer = alloc_proc().unwrap();
        let child = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            setup_root(tracer, 1, 0x8000);
            setup_root(child, 2, 0x8010);
            (*base.add(tracer)).mp_flags |= WAITING;
            (*base.add(tracer)).mp_wpid = -1;
            (*base.add(child)).mp_tracer = tracer as i32;
        }
        unsafe { trace_stop(child, SIGSTOP) };
        unsafe {
            assert_ne!((*base.add(child)).mp_flags & TRACE_STOPPED, 0);
            assert_eq!(
                (*base.add(tracer)).mp_flags & WAITING,
                0,
                "tracer no longer waiting after the stop reply"
            );
        }
    }

    #[test]
    fn test_do_waitpid_reports_traced_stop() {
        init_proc();
        let tracer = alloc_proc().unwrap();
        let child = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            setup_root(tracer, 1, 0x8000);
            setup_root(child, 2, 0x8010);
            (*base.add(child)).mp_flags |= TRACE_STOPPED;
            (*base.add(child)).mp_tracer = tracer as i32;
            (*base.add(child)).mp_sigtrace.sigaddset(SIGSTOP);
        }
        // The tracer's waitpid reports W_STOPCODE(SIGSTOP) and consumes
        // the sigtrace entry.
        let r = unsafe { do_waitpid(tracer, -1, 0) };
        assert_eq!(r, Ok((2, SIGSTOP << 8, 0)));
        unsafe {
            assert!(!(*base.add(child)).mp_sigtrace.sigismember(SIGSTOP));
        }
    }

    #[test]
    fn test_do_waitpid_collects_trace_zombie() {
        init_proc();
        let tracer = alloc_proc().unwrap();
        let parent = alloc_proc().unwrap();
        let child = alloc_proc().unwrap();
        let base = MPROC.as_ptr();
        unsafe {
            setup_root(tracer, 1, 0x8000);
            setup_root(parent, 3, 0x8011);
            setup_root(child, 2, 0x8010);
            (*base.add(child)).mp_flags |= TRACE_ZOMBIE;
            (*base.add(child)).mp_parent = parent as i32;
            (*base.add(child)).mp_tracer = tracer as i32;
            (*base.add(child)).mp_exitstatus = 7;
        }
        // tell_tracer replies itself; do_waitpid returns EDONTREPLY so the
        // caller does not reply twice, and marks the child TOLD_PARENT.
        let r = unsafe { do_waitpid(tracer, -1, 0) };
        assert_eq!(r, Err(EDONTREPLY));
        unsafe {
            assert_ne!((*base.add(child)).mp_flags & TOLD_PARENT, 0);
        }
    }

    #[test]
    fn test_check_sig_unknown_pid_returns_esrch() {
        init_proc();
        let caller = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(caller)).mp_flags |= IN_USE;
            (*base.add(caller)).mp_pid = 1;
        }
        // No process has this pid → kill(2) must return ESRCH.
        let r = unsafe { check_sig(UNMATCHED_PID, 0, SIGTERM, false) };
        assert_eq!(r, Err(-3)); // ESRCH
    }

    #[test]
    fn test_check_sig_matching_pid_returns_ok() {
        init_proc();
        let caller = alloc_proc().unwrap();
        let target = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(caller)).mp_flags |= IN_USE;
            (*base.add(caller)).mp_pid = 1;
            (*base.add(target)).mp_flags |= IN_USE;
            (*base.add(target)).mp_pid = 2;
        }
        // SIGKILL to an existing process returns OK.
        let r = unsafe { check_sig(2, 0, SIGKILL, false) };
        assert_eq!(r, Ok(()));
    }

    #[test]
    fn test_clock_gettime_reply_realtime() {
        // C do_gettime: sec = boottime + realtime/hz,
        // nsec = (realtime % hz) * 1e9 / hz.
        assert_eq!(
            clock_gettime_reply(CLOCK_REALTIME, 0, 12345, 1000, 100).unwrap(),
            (1123, 450_000_000)
        );
        // Zero ticks: only the boottime remains.
        assert_eq!(
            clock_gettime_reply(CLOCK_REALTIME, 0, 0, 42, 100).unwrap(),
            (42, 0)
        );
    }

    #[test]
    fn test_clock_gettime_reply_monotonic() {
        // CLOCK_MONOTONIC is the uptime tick count alone: 250 ticks @
        // 100 Hz is 2.5 s. The boottime (5) is deliberately *not* added,
        // unlike MINIX 3.3.0's do_gettime.
        assert_eq!(
            clock_gettime_reply(CLOCK_MONOTONIC, 250, 999, 5, 100).unwrap(),
            (2, 500_000_000)
        );
    }

    #[test]
    fn test_clock_gettime_reply_invalid_clock() {
        // Unsupported clock ids return EINVAL, like the C switch default.
        assert_eq!(clock_gettime_reply(42, 0, 0, 0, 100), Err(EINVAL));
    }

    #[test]
    fn test_clock_ticks_to_sec_nsec() {
        // sec = boottime + clock/hz; nsec = (clock % hz) * 1e9 / hz.
        assert_eq!(clock_ticks_to_sec_nsec(0, 42, 100), (42, 0));
        assert_eq!(
            clock_ticks_to_sec_nsec(12345, 1000, 100),
            (1123, 450_000_000)
        );
        assert_eq!(
            clock_ticks_to_sec_nsec(12345, 1000, 1000),
            (1012, 345_000_000)
        );
    }

    #[test]
    fn test_parse_times_reply() {
        // Kernel do_times_handler reply layout: real @ msg[0..8] straddling
        // m_source/m_type, boot_ticks @ payload[0..8], boottime @
        // payload[8..16], hz @ payload[32..36].
        let mut msg = Message {
            m_source: 0,
            m_type: 0,
            m_payload: unsafe { core::mem::zeroed() },
        };
        let realtime: u64 = 12345;
        msg.m_source = (realtime & 0xFFFF_FFFF) as i32;
        msg.m_type = ((realtime >> 32) & 0xFFFF_FFFF) as i32;
        unsafe {
            msg.m_payload.raw[0..8].copy_from_slice(&250u64.to_le_bytes());
            msg.m_payload.raw[8..16].copy_from_slice(&1000i64.to_le_bytes());
            msg.m_payload.raw[32..36].copy_from_slice(&100u32.to_le_bytes());
        }
        assert_eq!(parse_times_reply(&msg), (250, 12345, 1000, 100));
    }

    #[test]
    fn test_do_time_writes_mess_pm_lc_time() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(slot)).mp_flags |= IN_USE;
            (*base.add(slot)).mp_pid = slot as i32 + 1;
        }
        // Kernel clock state: boottime 1000 s, realtime 12345 ticks @ 100 Hz.
        kernel::clock::set_boottime(1000);
        kernel::clock::set_realtime(12345);
        kernel::clock::set_system_hz(100);

        let mut msg = Message {
            m_source: 0,
            m_type: PM_GETTIMEOFDAY,
            m_payload: unsafe { core::mem::zeroed() },
        };

        let status = unsafe { do_time(slot, &mut msg) };
        assert_eq!(status, OK);
        unsafe {
            let sec = i64::from_le_bytes(msg.m_payload.raw[0..8].try_into().unwrap());
            let nsec = i64::from_le_bytes(msg.m_payload.raw[8..16].try_into().unwrap());
            assert_eq!(sec, 1123);
            assert_eq!(nsec, 450_000_000);
        }
    }

    #[test]
    fn test_pm_dispatch_gettimeofday_routes_to_handler() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(slot)).mp_flags |= IN_USE;
            (*base.add(slot)).mp_pid = slot as i32 + 1;
        }
        // Call 28 replies with the wall clock in mess_pm_lc_time layout,
        // not the old m2l1/m2l2 timeval at payload[16..32].
        kernel::clock::set_boottime(1000);
        kernel::clock::set_realtime(12345);
        kernel::clock::set_system_hz(100);

        let mut msg = Message {
            m_source: 0,
            m_type: PM_GETTIMEOFDAY,
            m_payload: unsafe { core::mem::zeroed() },
        };

        let status = pm_dispatch(slot, &mut msg);
        assert_eq!(status, OK);
        unsafe {
            let sec = i64::from_le_bytes(msg.m_payload.raw[0..8].try_into().unwrap());
            let nsec = i64::from_le_bytes(msg.m_payload.raw[8..16].try_into().unwrap());
            assert_eq!(sec, 1123);
            assert_eq!(nsec, 450_000_000);
            // The old m2l1/m2l2 timeval slots must not carry the reply.
            assert_eq!(msg.m_payload.raw[16..24], [0; 8]);
            assert_eq!(msg.m_payload.raw[24..32], [0; 8]);
        }
    }

    #[test]
    fn test_do_gettime_writes_mess_pm_lc_time() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(slot)).mp_flags |= IN_USE;
            (*base.add(slot)).mp_pid = slot as i32 + 1;
        }
        // Kernel clock state: boottime 1000 s, realtime 12345 ticks @ 100 Hz.
        kernel::clock::set_boottime(1000);
        kernel::clock::set_realtime(12345);
        kernel::clock::set_monotonic(0);
        kernel::clock::set_system_hz(100);

        let mut msg = Message {
            m_source: 0,
            m_type: PM_CLOCK_GETTIME,
            m_payload: unsafe { core::mem::zeroed() },
        };
        // mess_lc_pm_time: clk_id @ payload[8..12].
        unsafe {
            msg.m_payload.raw[8..12].copy_from_slice(&CLOCK_REALTIME.to_le_bytes());
        }

        let status = unsafe { do_gettime(slot, &mut msg) };
        assert_eq!(status, OK);
        unsafe {
            let sec = i64::from_le_bytes(msg.m_payload.raw[0..8].try_into().unwrap());
            let nsec = i64::from_le_bytes(msg.m_payload.raw[8..16].try_into().unwrap());
            assert_eq!(sec, 1123);
            assert_eq!(nsec, 450_000_000);
        }
    }

    #[test]
    fn test_pm_dispatch_clock_gettime_routes_to_handler() {
        init_proc();
        let slot = alloc_proc().unwrap();
        unsafe {
            let base = MPROC.as_ptr();
            (*base.add(slot)).mp_flags |= IN_USE;
            (*base.add(slot)).mp_pid = slot as i32 + 1;
        }
        // Without a handler, call 34 fell through to no_sys (ENOSYS).
        kernel::clock::set_boottime(0);
        kernel::clock::set_realtime(12345);
        kernel::clock::set_monotonic(0);
        kernel::clock::set_system_hz(100);

        let mut msg = Message {
            m_source: 0,
            m_type: PM_CLOCK_GETTIME,
            m_payload: unsafe { core::mem::zeroed() },
        };
        unsafe {
            msg.m_payload.raw[8..12].copy_from_slice(&CLOCK_REALTIME.to_le_bytes());
        }

        let status = pm_dispatch(slot, &mut msg);
        assert_eq!(status, OK);
        unsafe {
            let sec = i64::from_le_bytes(msg.m_payload.raw[0..8].try_into().unwrap());
            let nsec = i64::from_le_bytes(msg.m_payload.raw[8..16].try_into().unwrap());
            assert_eq!(sec, 123);
            assert_eq!(nsec, 450_000_000);
        }
    }
}
