//! Minix userspace runtime (`minix-rt`).
//!
//! Provides the runtime environment for userspace executables:
//! - `_start` entry point (naked asm, ABI-compatible with kernel exec)
//! - Panic handler (format + write to stderr, abort)
//! - Mmap-backed free-list global allocator (`allocator` module)
//! - VM memory ops (`vmem` module) + syscall wrappers
//! - `exit()`, `write()`, `getpid()`, `sbrk()` primitives
//!
//! On x86_64, userspace syscalls use the `syscall` instruction:
//! - RAX = syscall number
//! - RDI, RSI, RDX, R10, R8, R9 = arguments 1–6
//! - RCX = saved RIP (set by `syscall` instruction)
//! - R11 = saved RFLAGS (set by `syscall` instruction)
//! - Return value in RAX

#![no_std]
#![allow(dead_code, unused_unsafe)]

use core::sync::atomic::{AtomicUsize, Ordering};

pub mod allocator;
pub mod vmem;

// Syscall numbers (from `.refs/minix-3.3.0/minix/include/minix/callnr.h`)

/// Exit process
const NR_EXIT: u64 = 0;
/// Get process ID.
const NR_GETPID: u64 = 20;

/// Process Manager endpoint.
pub const PM_PROC_NR: i32 = 0;
/// Virtual File System endpoint.
pub const VFS_PROC_NR: i32 = 1;
/// VM server endpoint.
pub const VM_PROC_NR: i32 = 8;

/// VFS call numbers (from vfs/consts.h).
pub const VFS_CHDIR: i32 = 0x108;
pub const VFS_OPEN: i32 = 0x103;
pub const VFS_READ: i32 = 0x100;
pub const VFS_CLOSE: i32 = 0x105;
pub const VFS_GETDENTS: i32 = 0x11D; // VFS_BASE + 29
pub const VFS_SYNC: i32 = 0x110; // VFS_BASE + 16

/// PM message types (from callnr.h).
pub const PM_FORK: i32 = 0x0002;
pub const PM_WAITPID: i32 = 0x0003;
pub const PM_EXEC: i32 = 0x000E;
pub const PM_EXEC_NEW: i32 = 0x002B;
/// `PM_GETEPINFO` — pid/uid/gid of an endpoint; a self-query also carries the
/// CPU SCHED recorded for the caller in the reply's third int (`m1i3`).
pub const PM_GETEPINFO: i32 = 45;

/// SELF endpoint — send to the calling process itself.
///
/// Must match the kernel's `system::SELF` (`_ENDPOINT_SLOT_TOP - 3` = 31742,
/// MINIX 3.3.0 `minix/endpoint.h`). The kernel resolves SELF in kernel_call
/// messages to the caller's endpoint; 0xFFFD is not recognized and silently
/// maps to a kernel-task slot, corrupting vircopy destinations.
pub const SELF: i32 = 31742;

/// PM_SIGRETURN message number — the trampoline sends it so PM restores the
/// signal mask and then calls SYS_SIGRETURN to restore the CPU context.
pub const PM_SIGRETURN: i32 = 24;

/// Address of this process's sigreturn trampoline, passed to PM at sigaction
/// time. Every userland image links minix-rt, so the
/// symbol exists in each process; the address is used only within the process
/// that registered it.
pub fn sigreturn_trampoline_addr() -> u64 {
    let f: unsafe extern "C" fn() -> ! = minix_sigreturn_trampoline;
    f as usize as u64
}

/// The sigreturn trampoline: runs after a caught-signal handler returns.
///
/// Sends PM_SIGRETURN (message m_type@4 = 24, sigframe address in m2l1@24),
/// which makes PM restore the process's signal mask and invoke SYS_SIGRETURN
/// to restore the interrupted register state. Never returns.
///
/// Deliberately not `no_mangle`: nothing reaches it by name — PM is handed its
/// address through `sigreturn_trampoline_addr`, and the kernel only ever uses
/// the number — while a program that links the sysroot's `minix-rt` (through
/// std) *and* a second copy (through `minix-libc`, whose `libc` backend rustix
/// draws on) would otherwise define the symbol twice and fail to link.
///
/// # Safety
///
/// Must only be entered via the return-address slot of a signal frame built
/// by the kernel's do_sigsend; it clobbers the caller's registers.
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub unsafe extern "C" fn minix_sigreturn_trampoline() -> ! {
    core::arch::naked_asm!(
        // The handler returned via `ret`, popping the trampoline address
        // stored at the frame base; RSP = frame + 8, so scp = RSP - 8.
        "lea    rdi, [rsp - 8]",
        "sub    rsp, 64",
        "mov    dword ptr [rsp + 4], 24", // PM_SIGRETURN @ m_type
        "mov    [rsp + 24], rdi",         // m2l1 = sigframe address
        "mov    rax, 48",                 // SENDREC_CALL
        "mov    rdi, 0",                  // PM_PROC_NR
        "mov    rsi, rsp",                // message
        "syscall",
        "hlt",
    )
}

/// The sigreturn trampoline for RISC-V64: the kernel stored the frame base
/// at `sigframe::SC_P_OFF` (280) in the frame; after the handler's `ret`
/// (which pops `ra`), `sp` still points at the frame.
///
/// # Safety
///
/// Must only be entered via the return register set by the kernel's
/// do_sigsend; it clobbers the caller's registers.
#[cfg(target_arch = "riscv64")]
#[unsafe(naked)]
pub unsafe extern "C" fn minix_sigreturn_trampoline() -> ! {
    core::arch::naked_asm!(
        "ld     a0, 280(sp)", // scp from the frame
        "addi   sp, sp, -64",
        "li     t0, 24",     // PM_SIGRETURN
        "sw     t0, 4(sp)",  // m_type
        "sd     a0, 24(sp)", // m2l1 = sigframe address
        "li     a7, 48",     // SENDREC_CALL
        "li     a0, 0",      // PM_PROC_NR
        "mv     a1, sp",     // message
        "ecall",
        "wfi",
    )
}

/// The sigreturn trampoline for AArch64: the kernel stored the frame base
/// at `sigframe::SC_P_OFF` (312) in the frame; after the handler's `ret`
/// (which pops x30), `sp` still points at the frame.
///
/// # Safety
///
/// Must only be entered via the return register set by the kernel's
/// do_sigsend; it clobbers the caller's registers.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub unsafe extern "C" fn minix_sigreturn_trampoline() -> ! {
    core::arch::naked_asm!(
        "ldr    x0, [sp, #312]", // scp from the frame
        "sub    sp, sp, #64",
        "mov    w1, #24",       // PM_SIGRETURN
        "str    w1, [sp, #4]",  // m_type
        "str    x0, [sp, #24]", // m2l1 = sigframe address
        "mov    x8, #48",       // SENDREC_CALL
        "mov    x0, #0",        // PM_PROC_NR
        "mov    x1, sp",        // message
        "svc    #0",
        "wfi",
    )
}

/// The frame address for the signal being handled, kept in memory.
///
/// The native ports read it off the stack in a naked function, because a
/// hardware signal frame *is* a stack frame. wasm32 has neither, so §6.3 of
/// `.notes/arch_wasm32.md` moves delivery to the process's own syscall shim: the shim
/// records the frame here before invoking a handler, and the trampoline below
/// hands it back to PM.
#[cfg(target_arch = "wasm32")]
static SIGFRAME_PTR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Record the frame the trampoline should return to PM. Called by the shim.
#[cfg(target_arch = "wasm32")]
pub fn set_sigframe_ptr(addr: u64) {
    SIGFRAME_PTR.store(addr, core::sync::atomic::Ordering::Relaxed);
}

/// The sigreturn trampoline for wasm32.
///
/// Sends PM_SIGRETURN so PM restores the signal mask and invokes SYS_SIGRETURN,
/// then stops. Never returns, like the other ports — it just gets there without
/// popping a return address, since there is no stack to pop.
///
/// # Safety
///
/// Must only be reached from the sigframe return slot. Signal delivery itself
/// is not yet exercised on wasm32; this is the §6.3 contract implemented, not a
/// placeholder.
#[cfg(target_arch = "wasm32")]
pub unsafe extern "C" fn minix_sigreturn_trampoline() -> ! {
    let scp = SIGFRAME_PTR.load(core::sync::atomic::Ordering::Relaxed);
    let mut msg = [0u8; 64];
    msg[4..8].copy_from_slice(&PM_SIGRETURN.to_ne_bytes());
    msg[24..32].copy_from_slice(&scp.to_ne_bytes());
    // SAFETY: the host supplies the syscall gate for every instance.
    unsafe { syscall2(SENDREC_CALL, PM_PROC_NR as u64, msg.as_ptr() as u64) };
    core::arch::wasm32::unreachable()
}

/// IPC syscall numbers.
pub const SEND_CALL: u64 = 46;
pub const SENDNB_CALL: u64 = 51;
pub const RECEIVE_CALL: u64 = 47;
pub const SENDREC_CALL: u64 = 48;
pub const NOTIFY_CALL: u64 = 49;
pub const SENDA_CALL: u64 = 52;
/// Write to file descriptor.
const NR_WRITE: u64 = 3;
/// Set program break (heap end).
const NR_BRK: u64 = 36; // SBRK
/// Read from file descriptor.
const NR_READ: u64 = 2;
/// Change working directory.
const NR_CHDIR: u64 = 12;
/// Open file.
const NR_OPEN: u64 = 4;
/// Close file descriptor.
const NR_CLOSE: u64 = 5;
/// Duplicate file descriptor.
const NR_DUP: u64 = 32;
/// Create a directory.
const NR_MKDIR: u64 = 40;
/// Remove a file.
const NR_UNLINK: u64 = 41;
/// Remove a directory.
const NR_RMDIR: u64 = 42;
/// Create a hard link.
const NR_LINK: u64 = 43;
/// Change file mode.
const NR_CHMOD: u64 = 44;
/// Change file owner.
const NR_CHOWN: u64 = 45;
/// Create a device node.
const NR_MKNOD: u64 = 56;
/// Get directory entries.
const NR_GETDENTS: u64 = 57;
/// Kernel call syscall number — invoke a kernel call on the SYSTEM task.
pub const NR_KERNEL_CALL: u64 = 50;
/// Mark fd 0..2 as VFS-owned (1) or serial (0).
pub const NR_SETFDVFS: u64 = 53;
/// Create a thread in the calling process (kernel: SYS_thread_create).
pub const NR_THREAD_CREATE: u64 = 54;
/// Terminate the calling thread (kernel: SYS_thread_exit).
pub const NR_THREAD_EXIT: u64 = 55;
/// Wait for a thread of this process to exit (kernel: SYS_thread_join).
pub const NR_THREAD_JOIN: u64 = 58;
/// Yield the CPU to another runnable thread (kernel: SYS_thread_yield).
pub const NR_THREAD_YIELD: u64 = 59;
/// Set this thread's thread pointer / TLS base (kernel: SYS_thread_set_tls).
pub const NR_THREAD_SET_TLS: u64 = 60;
/// Block this thread until a wake on the same address (kernel: SYS_futex_wait).
pub const NR_FUTEX_WAIT: u64 = 61;
/// Wake threads blocked on an address (kernel: SYS_futex_wake).
pub const NR_FUTEX_WAKE: u64 = 62;
/// Print the kernel's per-process IPC state to the serial console
/// (kernel: SYS_hangdump) — diagnostic for wedged-server hangs.
pub const NR_HANGDUMP: u64 = 63;
/// Return the calling thread's tid (0 for the main thread; kernel:
/// SYS_thread_self).
pub const NR_THREAD_SELF: u64 = 64;

// User stack top — must match `hal::user_stack_base() + hal::user_stack_size()`
// used by the kernel's exec loader (`crates/kernel/src/hal.rs` re-exports).
// The exec frame's pointer arithmetic depends on this value. 1MB stacks on
// x86 (base 0x0FE00000), riscv and aarch64 (base 0x3FC00000), 2MB on wasm32
// (base 0x02E00000, at the top of the process windows). Note the wasm32 figure is
// 0x03000000 — 48 MiB — which is the top of that stack *region*; it is not
// `arch_wasm32::hal::MAX_USER_ADDRESS` (0x10000000, 256 MiB), which is the
// instance's memory ceiling and sits well above it.
#[cfg(all(target_os = "minix", target_arch = "x86_64"))]
const USER_STACK_TOP: u64 = 0x0FF0_0000;
#[cfg(all(
    target_os = "minix",
    any(target_arch = "riscv64", target_arch = "aarch64")
))]
const USER_STACK_TOP: u64 = 0x3FD0_0000;
#[cfg(all(target_os = "minix", target_arch = "wasm32"))]
const USER_STACK_TOP: u64 = 0x0300_0000;

/// The most argv entries and the most envp entries `execve` will copy.
///
/// C's `minix_stack_params` has no count bound: it keeps adding to the frame
/// and reports `E2BIG` when the size overflows. The port builds a fixed offset
/// table instead, so it bounds each array and refuses a longer one rather than
/// silently truncating it.
#[cfg_attr(not(target_os = "minix"), allow(dead_code))]
const MAX_EXEC_ENTRIES: usize = 63;

/// One offset per argv entry plus one per envp entry.
#[cfg_attr(not(target_os = "minix"), allow(dead_code))]
const EXEC_OFFSET_SLOTS: usize = 2 * MAX_EXEC_ENTRIES;

// The offset table is indexed once per argv entry and once per envp entry; a
// table smaller than the two caps lets a long command write past its end.
const _: () = assert!(EXEC_OFFSET_SLOTS >= 2 * MAX_EXEC_ENTRIES);

/// Execute a new program via the PM→VFS chain (matching C `execve` in
/// `.refs/minix-3.3.0/minix/lib/libc/sys/execve.c`).
///
/// Builds the stack frame (argc, argv pointers, envp pointers, then the
/// strings) in the heap via `sbrk`, then SENDRECs `PM_EXEC` to PM with the
/// path and frame. On success the process image is replaced and this never
/// returns; on failure a negative errno is returned.
///
/// `path` must include the NUL terminator. `argv`/`envp` are NUL-terminated
/// arrays of NUL-terminated strings in the caller's address space.
///
/// # Safety
///
/// `path`, `argv` and `envp` must point to valid memory as described above.
#[cfg(target_os = "minix")]
pub unsafe fn execve(
    path: *const u8,
    path_len: usize,
    argv: *const *const u8,
    envp: *const *const u8,
) -> i32 {
    unsafe {
        // Count argv/envp and total string bytes.
        let mut argc = 0usize;
        let mut envc = 0usize;
        let mut str_bytes = 0usize;
        let mut p = argv;
        while !p.read().is_null() && argc < MAX_EXEC_ENTRIES {
            let s = p.read();
            str_bytes += cstr_len(s) + 1;
            argc += 1;
            p = p.add(1);
        }
        // The loop stops at the terminator or at the cap. A non-null entry
        // here means it stopped at the cap, so the array is longer than the
        // frame can name: report E2BIG as C does rather than truncate it.
        if !p.read().is_null() {
            return -7; // E2BIG
        }
        if !envp.is_null() {
            let mut q = envp;
            while !q.read().is_null() && envc < MAX_EXEC_ENTRIES {
                let s = q.read();
                str_bytes += cstr_len(s) + 1;
                envc += 1;
                q = q.add(1);
            }
            if !q.read().is_null() {
                return -7; // E2BIG
            }
        }

        // Frame: argc + (argv ptrs + NULL + envp ptrs + NULL) + strings, 8-aligned.
        let header = 8 + (argc + envc + 2) * 8;
        let frame_size = (header + str_bytes + 7) & !7usize;
        if frame_size == 0 || frame_size > 16384 {
            return -7; // E2BIG
        }

        let frame = sbrk(frame_size as isize);
        if frame < 0 {
            return frame as i32;
        }
        let frame = frame as usize;
        let vsp = USER_STACK_TOP - frame_size as u64;

        // Copy strings to the end of the frame, going down: argv then envp.
        let mut str_pos = frame + frame_size;
        let mut offsets = [0usize; EXEC_OFFSET_SLOTS];
        let mut oi = 0usize;
        let mut pi = argv;
        for _ in 0..argc {
            let s = pi.read();
            let len = cstr_len(s);
            str_pos -= len + 1;
            core::ptr::copy_nonoverlapping(s, str_pos as *mut u8, len);
            *(str_pos as *mut u8).add(len) = 0;
            offsets[oi] = str_pos;
            oi += 1;
            pi = pi.add(1);
        }
        if !envp.is_null() {
            let mut qi = envp;
            for _ in 0..envc {
                let s = qi.read();
                let len = cstr_len(s);
                str_pos -= len + 1;
                core::ptr::copy_nonoverlapping(s, str_pos as *mut u8, len);
                *(str_pos as *mut u8).add(len) = 0;
                offsets[oi] = str_pos;
                oi += 1;
                qi = qi.add(1);
            }
        }

        // Pointer array: argc, argv ptrs, NULL, envp ptrs, NULL.
        let mut pos = frame;
        (pos as *mut u64).write(argc as u64);
        pos += 8;
        let mut si = 0usize;
        for _ in 0..argc {
            (pos as *mut u64).write(vsp + (offsets[si] as u64 - frame as u64));
            pos += 8;
            si += 1;
        }
        (pos as *mut u64).write(0); // argv NULL
        pos += 8;
        for _ in 0..envc {
            (pos as *mut u64).write(vsp + (offsets[si] as u64 - frame as u64));
            pos += 8;
            si += 1;
        }
        (pos as *mut u64).write(0); // envp NULL

        // Send PM_EXEC to PM (m_lc_pm_exec layout: name, namelen, frame,
        // framelen, ps_str at message offsets 8/16/24/32/40).
        let mut msg = [0u8; 64];
        msg[4..8].copy_from_slice(&PM_EXEC.to_le_bytes());
        msg[8..16].copy_from_slice(&(path as u64).to_le_bytes());
        msg[16..24].copy_from_slice(&(path_len as u64).to_le_bytes());
        msg[24..32].copy_from_slice(&(frame as u64).to_le_bytes());
        msg[32..40].copy_from_slice(&(frame_size as u64).to_le_bytes());
        msg[40..48].copy_from_slice(&0u64.to_le_bytes()); // ps_str
        let r = syscall2(SENDREC_CALL, PM_PROC_NR as u64, msg.as_mut_ptr() as u64);

        // On failure, return the memory used for the frame (matching C).
        sbrk(-(frame_size as isize));
        exec_reply_status(&msg, r as i32)
    }
}

/// The status of a failed `execve`: PM's reply, not the SENDREC's return.
///
/// A SENDREC returns the *replier's endpoint*, which is positive; the status travels in the
/// reply's `m_type`. This used to return the endpoint, so every exec failure was reported as
/// `-1` (EPERM) whatever the cause, and the failing gate could not be chased (KNOWN_ISSUES
/// item 50). `chdir`, `fork` and `waitpid` beside this read the same field.
///
/// `sendrec` is negative only when the call itself failed. A reply with a non-negative
/// status cannot happen (PM answers only a failure, and on success the image is already
/// running), so that case keeps the old `-1` sentinel rather than letting a caller continue
/// on the old image believing it exec'd.
#[cfg(any(target_os = "minix", test))]
pub(crate) fn exec_reply_status(msg: &[u8; 64], sendrec: i32) -> i32 {
    if sendrec < 0 {
        return sendrec;
    }
    let status = i32::from_le_bytes(msg[4..8].try_into().unwrap_or([0; 4]));
    if status < 0 { status } else { -1 }
}

/// Length of a NUL-terminated string in the current address space.
///
/// # Safety
///
/// `p` must point to a valid NUL-terminated string.
#[cfg(target_os = "minix")]
unsafe fn cstr_len(p: *const u8) -> usize {
    let mut len = 0usize;
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    len
}

// Syscall wrappers

#[cfg(target_arch = "x86_64")]
/// Perform a syscall with 0 arguments.
///
/// # Safety
///
/// The syscall number must be valid for the current execution context.
#[inline]
pub unsafe fn syscall0(nr: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") nr,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("rax") ret,
            options(nostack),
            clobber_abi("sysv64"),
        );
    }
    ret
}

#[cfg(target_arch = "x86_64")]
/// Perform a syscall with 1 argument.
///
/// # Safety
///
/// The syscall number and argument must be valid.
#[inline]
pub unsafe fn syscall1(nr: u64, a1: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a1,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("rax") ret,
            options(nostack),
            clobber_abi("sysv64"),
        );
    }
    ret
}

#[cfg(target_arch = "x86_64")]
/// Perform a syscall with 2 arguments.
///
/// # Safety
///
/// The syscall number and arguments must be valid.
#[inline]
pub unsafe fn syscall2(nr: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a1,
            in("rsi") a2,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("rax") ret,
            options(nostack),
            clobber_abi("sysv64"),
        );
    }
    ret
}

#[cfg(target_arch = "x86_64")]
/// Perform a syscall with 3 arguments.
///
/// # Safety
///
/// The syscall number and arguments must be valid.
#[inline]
pub unsafe fn syscall3(nr: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("rax") ret,
            options(nostack),
            clobber_abi("sysv64"),
        );
    }
    ret
}

#[cfg(target_arch = "x86_64")]
/// Perform a syscall with 4 arguments.
///
/// # Safety
///
/// The syscall number and arguments must be valid.
#[inline]
pub unsafe fn syscall4(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("rax") ret,
            options(nostack),
            clobber_abi("sysv64"),
        );
    }
    ret
}

#[cfg(target_arch = "x86_64")]
/// Perform a syscall with 5 arguments.
///
/// # Safety
///
/// The syscall number and arguments must be valid.
#[inline]
pub unsafe fn syscall5(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("rax") ret,
            options(nostack),
            clobber_abi("sysv64"),
        );
    }
    ret
}

#[cfg(target_arch = "x86_64")]
/// Perform a syscall with 6 arguments.
///
/// # Safety
///
/// The syscall number and arguments must be valid.
#[inline]
pub unsafe fn syscall6(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            in("r9") a6,
            lateout("rcx") _,
            lateout("r11") _,
            lateout("rax") ret,
            options(nostack),
            clobber_abi("sysv64"),
        );
    }
    ret
}

// WebAssembly syscalls. There is no instruction to issue and no register
// convention to honour: the syscall gate is an ordinary call across the host
// boundary, which is the whole point of §4.3 — a syscall is a call, and the
// "trap frame" the other arches unpick is just an argument list.
#[cfg(target_arch = "wasm32")]
unsafe extern "C" {
    fn minix_syscall(nr: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64;
}

#[cfg(target_arch = "wasm32")]
#[inline]
pub unsafe fn wasm_syscall(nr: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    // SAFETY: the host supplies the gate for every instance it instantiates.
    unsafe { minix_syscall(nr, a0, a1, a2, a3, a4, a5) }
}

#[cfg(target_arch = "wasm32")]
#[inline]
pub unsafe fn syscall0(nr: u64) -> i64 {
    unsafe { wasm_syscall(nr, 0, 0, 0, 0, 0, 0) }
}
#[cfg(target_arch = "wasm32")]
#[inline]
pub unsafe fn syscall1(nr: u64, a1: u64) -> i64 {
    unsafe { wasm_syscall(nr, a1, 0, 0, 0, 0, 0) }
}
#[cfg(target_arch = "wasm32")]
#[inline]
pub unsafe fn syscall2(nr: u64, a1: u64, a2: u64) -> i64 {
    unsafe { wasm_syscall(nr, a1, a2, 0, 0, 0, 0) }
}
#[cfg(target_arch = "wasm32")]
#[inline]
pub unsafe fn syscall3(nr: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    unsafe { wasm_syscall(nr, a1, a2, a3, 0, 0, 0) }
}
#[cfg(target_arch = "wasm32")]
#[inline]
pub unsafe fn syscall4(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    unsafe { wasm_syscall(nr, a1, a2, a3, a4, 0, 0) }
}
#[cfg(target_arch = "wasm32")]
#[inline]
pub unsafe fn syscall5(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    unsafe { wasm_syscall(nr, a1, a2, a3, a4, a5, 0) }
}
#[cfg(target_arch = "wasm32")]
#[inline]
pub unsafe fn syscall6(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64) -> i64 {
    unsafe { wasm_syscall(nr, a1, a2, a3, a4, a5, a6) }
}

#[cfg(target_arch = "riscv64")]
#[inline]
pub unsafe fn riscv_syscall(nr: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") nr,
            in("a0") a0,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") a4,
            in("a5") a5,
            lateout("a0") ret,
            options(nostack),
        );
    }
    ret
}

#[cfg(target_arch = "riscv64")]
#[inline]
pub unsafe fn syscall0(nr: u64) -> i64 {
    unsafe { riscv_syscall(nr, 0, 0, 0, 0, 0, 0) }
}
#[cfg(target_arch = "riscv64")]
#[inline]
pub unsafe fn syscall1(nr: u64, a1: u64) -> i64 {
    unsafe { riscv_syscall(nr, a1, 0, 0, 0, 0, 0) }
}
#[cfg(target_arch = "riscv64")]
#[inline]
pub unsafe fn syscall2(nr: u64, a1: u64, a2: u64) -> i64 {
    unsafe { riscv_syscall(nr, a1, a2, 0, 0, 0, 0) }
}
#[cfg(target_arch = "riscv64")]
#[inline]
pub unsafe fn syscall3(nr: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    unsafe { riscv_syscall(nr, a1, a2, a3, 0, 0, 0) }
}
#[cfg(target_arch = "riscv64")]
#[inline]
pub unsafe fn syscall4(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    unsafe { riscv_syscall(nr, a1, a2, a3, a4, 0, 0) }
}
#[cfg(target_arch = "riscv64")]
#[inline]
pub unsafe fn syscall5(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    unsafe { riscv_syscall(nr, a1, a2, a3, a4, a5, 0) }
}
#[cfg(target_arch = "riscv64")]
#[inline]
pub unsafe fn syscall6(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64) -> i64 {
    unsafe { riscv_syscall(nr, a1, a2, a3, a4, a5, a6) }
}

// AArch64 syscalls: svc #0, nr in x8, args in x0-x5, ret in x0.
#[cfg(target_arch = "aarch64")]
#[inline]
pub unsafe fn aarch64_syscall(
    nr: u64,
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
) -> i64 {
    let ret: i64;
    unsafe {
        core::arch::asm!(
            "svc #0",
            inlateout("x0") a0 => ret,
            in("x1") a1,
            in("x2") a2,
            in("x3") a3,
            in("x4") a4,
            in("x5") a5,
            in("x8") nr,
            // The kernel's C code (IPC message copies) uses the SIMD/FP
            // registers, and the AArch64 kernel does not save user FP
            // state across context switches. Declare the SIMD registers
            // clobbered so the compiler spills/reloads live FP values
            // around the syscall instead of reusing them across it
            // (observed: virtio_net's memset wrote garbage into its
            // safecopy message after a blocking RECEIVE).
            lateout("v0") _,
            lateout("v1") _,
            lateout("v2") _,
            lateout("v3") _,
            lateout("v4") _,
            lateout("v5") _,
            lateout("v6") _,
            lateout("v7") _,
            lateout("v8") _,
            lateout("v9") _,
            lateout("v10") _,
            lateout("v11") _,
            lateout("v12") _,
            lateout("v13") _,
            lateout("v14") _,
            lateout("v15") _,
            lateout("v16") _,
            lateout("v17") _,
            lateout("v18") _,
            lateout("v19") _,
            lateout("v20") _,
            lateout("v21") _,
            lateout("v22") _,
            lateout("v23") _,
            lateout("v24") _,
            lateout("v25") _,
            lateout("v26") _,
            lateout("v27") _,
            lateout("v28") _,
            lateout("v29") _,
            lateout("v30") _,
            lateout("v31") _,
            options(nostack),
        );
    }
    ret
}

#[cfg(target_arch = "aarch64")]
#[inline]
pub unsafe fn syscall0(nr: u64) -> i64 {
    unsafe { aarch64_syscall(nr, 0, 0, 0, 0, 0, 0) }
}
#[cfg(target_arch = "aarch64")]
#[inline]
pub unsafe fn syscall1(nr: u64, a1: u64) -> i64 {
    unsafe { aarch64_syscall(nr, a1, 0, 0, 0, 0, 0) }
}
#[cfg(target_arch = "aarch64")]
#[inline]
pub unsafe fn syscall2(nr: u64, a1: u64, a2: u64) -> i64 {
    unsafe { aarch64_syscall(nr, a1, a2, 0, 0, 0, 0) }
}
#[cfg(target_arch = "aarch64")]
#[inline]
pub unsafe fn syscall3(nr: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    unsafe { aarch64_syscall(nr, a1, a2, a3, 0, 0, 0) }
}
#[cfg(target_arch = "aarch64")]
#[inline]
pub unsafe fn syscall4(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    unsafe { aarch64_syscall(nr, a1, a2, a3, a4, 0, 0) }
}
#[cfg(target_arch = "aarch64")]
#[inline]
pub unsafe fn syscall5(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    unsafe { aarch64_syscall(nr, a1, a2, a3, a4, a5, 0) }
}
#[cfg(target_arch = "aarch64")]
#[inline]
pub unsafe fn syscall6(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64) -> i64 {
    unsafe { aarch64_syscall(nr, a1, a2, a3, a4, a5, a6) }
}

// POSIX-like primitives

/// Exit the current process with the given status code.
pub fn exit(status: i32) -> ! {
    unsafe {
        syscall1(NR_EXIT, status as u64);
    }
    // The kernel has already marked this process dead, so the only question is what
    // the *instance* does next. Spinning hangs the host synchronously — no JS handler
    // can run while an instance is executing — so a panic anywhere in a wasm process
    // presents as a command that never returns, with the panic text as the only clue
    // and an external SIGKILL as the only way out. Trap instead: the engine raises
    // `WebAssembly.RuntimeError`, which the harness can catch and name.
    #[cfg(target_arch = "wasm32")]
    unsafe {
        core::arch::wasm32::unreachable()
    }
    #[cfg(not(target_arch = "wasm32"))]
    loop {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            core::arch::asm!("pause")
        };
        #[cfg(target_arch = "riscv64")]
        unsafe {
            core::arch::asm!("wfi")
        };
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!("wfi")
        };
    }
}

// Thread primitives (1:1 kernel threads; see THREADS.md)

/// Create a new thread in this process.
///
/// `entry` is the start function, called with `arg` in the first argument
/// register; `stack` is the top of the new thread's user stack (the caller
/// allocates it — the kernel only records it in the frame).
///
/// Returns the new thread's tid (> 0) or a negative errno.
pub fn thread_create(entry: usize, stack: usize, arg: usize) -> i32 {
    unsafe { syscall3(NR_THREAD_CREATE, entry as u64, stack as u64, arg as u64) as i32 }
}

/// Terminate the calling thread. The main thread (tid 0) calling this
/// exits the whole process with `status`. Never returns.
pub fn thread_exit(status: i32) -> ! {
    unsafe {
        syscall1(NR_THREAD_EXIT, status as u64);
    }
    loop {
        core::hint::spin_loop();
    }
}

/// Wait for a thread of this process to exit. Returns 0 on success or a
/// negative errno (EINVAL for a self-join / main-thread join).
pub fn thread_join(tid: i32) -> i32 {
    unsafe { syscall1(NR_THREAD_JOIN, tid as u64) as i32 }
}

/// Yield the CPU to another runnable thread.
pub fn thread_yield() {
    unsafe {
        syscall0(NR_THREAD_YIELD);
    }
}

/// Set this thread's thread pointer (TLS base): the FS base on x86_64,
/// tpidr_el0 on AArch64, the `tp` GPR on RISC-V. Stored per-thread by the
/// kernel and reloaded on every context switch; also applied to the calling
/// thread immediately. On RISC-V the kernel keeps `p_tls` for the frame but
/// cannot write `tp` for us (it is a plain GPR in user mode), so the runtime
/// sets it here, after the syscall returns (the trap epilogue would otherwise
/// restore the pre-syscall value from the saved frame).
pub fn thread_set_tls(addr: usize) {
    unsafe {
        syscall1(NR_THREAD_SET_TLS, addr as u64);
        #[cfg(target_arch = "riscv64")]
        core::arch::asm!("mv tp, {addr}", addr = in(reg) addr, options(nomem, nostack));
    }
}

/// Return the calling thread's tid: 0 for the main thread, > 0 for a
/// worker. Used by `fork()` so the kernel can copy the forking thread's
/// frame deterministically instead of scanning for it.
pub fn thread_self() -> i32 {
    unsafe { syscall0(NR_THREAD_SELF) as i32 }
}

/// Block this thread until a `futex_wake` on `addr`. Returns 0 when woken,
/// -EAGAIN when `*addr != expected` (retry the compare-and-set).
///
/// # Safety
///
/// `addr` must point to a readable `u32` in this process's address space.
pub unsafe fn futex_wait(addr: *const u32, expected: u32) -> i32 {
    unsafe { syscall2(NR_FUTEX_WAIT, addr as u64, expected as u64) as i32 }
}

/// Wake up to `count` threads blocked in `futex_wait` on `addr`. Returns
/// the number woken.
pub fn futex_wake(addr: *const u32, count: u32) -> i32 {
    unsafe { syscall2(NR_FUTEX_WAKE, addr as u64, count as u64) as i32 }
}

/// Write `buf` to file descriptor `fd`.
/// Returns the number of bytes written, or a negative error code.
/// Uses extern "C" for a stable ABI across crate boundaries.
///
/// The C symbol is only exported when this crate is the standalone runtime
/// (`rt` feature, as in the userland binaries). When embedded in `std` or
/// `minix-libc` (rt off) the function stays callable by path but the symbol
/// is not exported — `minix-libc` provides the C ABI `write`, and a duplicate
/// symbol would break the link.
///
/// The export is also limited to the minix target: on a host the symbol would
/// shadow the host C library's `write`, which `std`'s own stdout/stderr paths
/// call. A minix syscall stub answering those writes returns a bogus length,
/// so `write_all` panics, the panic hook writes to stderr, and the process
/// dies in an unbounded panic recursion instead of reporting test results.
///
/// # Safety
///
/// `buf` must point to at least `len` valid bytes in the process's address space.
#[cfg_attr(all(feature = "rt", target_os = "minix"), unsafe(no_mangle))]
pub unsafe extern "C" fn write(fd: i32, buf: *const u8, len: usize) -> i64 {
    unsafe { syscall3(NR_WRITE, fd as u64, buf as u64, len as u64) }
}

/// Read from a file descriptor.
pub fn read(fd: i32, buf: &mut [u8]) -> i64 {
    unsafe {
        syscall3(
            NR_READ,
            fd as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        )
    }
}

/// Mark fd 0..2 as VFS-owned (on=1) or serial console (on=0).
///
/// # Safety
///
/// `fd` must be in 0..=2; other values are rejected with `EBADF`.
pub unsafe fn set_fd_vfs(fd: i32, on: i32) -> i64 {
    unsafe { syscall2(NR_SETFDVFS, fd as u64, on as u64) }
}

/// Ask the kernel to print every process's IPC state to the serial console.
pub fn hang_dump() {
    unsafe {
        syscall1(NR_HANGDUMP, 0);
    }
}

/// Open a file.
pub fn open(path: &[u8], flags: i32) -> i64 {
    unsafe {
        syscall3(
            NR_OPEN,
            path.as_ptr() as u64,
            path.len() as u64,
            flags as u64,
        )
    }
}

/// Close a file descriptor.
pub fn close(fd: i32) -> i64 {
    unsafe { syscall1(NR_CLOSE, fd as u64) }
}

/// Create a directory.
pub fn mkdir(path: &[u8], mode: u32) -> i64 {
    unsafe {
        syscall3(
            NR_MKDIR,
            path.as_ptr() as u64,
            path.len() as u64,
            mode as u64,
        )
    }
}

/// Remove a file.
pub fn unlink(path: &[u8]) -> i64 {
    unsafe { syscall2(NR_UNLINK, path.as_ptr() as u64, path.len() as u64) }
}

/// Remove a directory.
pub fn rmdir(path: &[u8]) -> i64 {
    unsafe { syscall2(NR_RMDIR, path.as_ptr() as u64, path.len() as u64) }
}

/// Create a hard link.
pub fn link(old: &[u8], new: &[u8]) -> i64 {
    unsafe {
        syscall4(
            NR_LINK,
            old.as_ptr() as u64,
            old.len() as u64,
            new.as_ptr() as u64,
            new.len() as u64,
        )
    }
}

/// Change file mode.
pub fn chmod(path: &[u8], mode: u32) -> i64 {
    unsafe {
        syscall3(
            NR_CHMOD,
            path.as_ptr() as u64,
            path.len() as u64,
            mode as u64,
        )
    }
}

/// Change file owner.
pub fn chown(path: &[u8], owner: i32, group: i32) -> i64 {
    unsafe {
        syscall4(
            NR_CHOWN,
            path.as_ptr() as u64,
            path.len() as u64,
            owner as u64,
            group as u64,
        )
    }
}

/// Create a device node.
pub fn mknod(path: &[u8], mode: u32, dev: u64) -> i64 {
    unsafe {
        syscall4(
            NR_MKNOD,
            path.as_ptr() as u64,
            path.len() as u64,
            mode as u64,
            dev,
        )
    }
}

/// Get the current process ID.
/// Return this process's real PID, as assigned by PM.
///
/// Routes through PM's `PM_GETPID` handler, which answers from its
/// process table (`mp_pid`). The kernel's syscall-20 shortcut returns the
/// caller's endpoint (with the fork flag bit for children), which is not
/// the PID — so `ps`/`kill`/ICMP echo identifiers would not match.
#[cfg(target_os = "minix")]
pub fn getpid() -> i32 {
    unsafe {
        let mut msg = [0u8; 64];
        msg[4..8].copy_from_slice(&4i32.to_le_bytes()); // PM_GETPID = PM_BASE + 4
        let r = syscall2(SENDREC_CALL, PM_PROC_NR as u64, msg.as_mut_ptr() as u64);
        if r < 0 {
            return r as i32;
        }
        // PM replies with pid in m1i1 (message bytes 8..12), ppid in m1i2.
        i32::from_le_bytes(msg[8..12].try_into().unwrap_or([0; 4]))
    }
}

/// Host stub — no PM to ask.
#[cfg(not(target_os = "minix"))]
pub fn getpid() -> i32 {
    -1 // ENOSYS
}

/// Change the working directory.
/// `path` must be a non-null byte slice.
/// Returns 0 on success, negative error code on failure.
pub fn chdir(path: &[u8]) -> i64 {
    let mut msg = [0u8; 64];
    // Destination endpoint at bytes 0-3
    msg[0..4].copy_from_slice(&VFS_PROC_NR.to_le_bytes());
    // Call number at bytes 4-7
    msg[4..8].copy_from_slice(&VFS_CHDIR.to_le_bytes());
    // Path pointer at bytes 8-15, path length at bytes 16-19
    msg[8..16].copy_from_slice(&(path.as_ptr() as u64).to_le_bytes());
    msg[16..20].copy_from_slice(&(path.len() as u32).to_le_bytes());
    // Use SENDREC directly to VFS so the IPC uses the user-space buffer.
    // This way deliver_msg writes the reply to our stack buffer, not a
    // kernel stack buffer that gets freed before the reply arrives.
    let ret = unsafe { syscall2(SENDREC_CALL, VFS_PROC_NR as u64, msg.as_mut_ptr() as u64) };
    if ret < 0 {
        return ret;
    }
    // Read the reply status from bytes 4-7 (m_type, set by VFS's reply())
    i32::from_le_bytes(msg[4..8].try_into().unwrap_or([0; 4])) as i64
}

/// Send a message to a process and wait for a reply (blocking).
/// `msg` must be a 64-byte buffer. Returns the reply sender endpoint.
pub fn sendrec(dest: i32, msg: &mut [u8; 64]) -> i32 {
    unsafe { syscall2(SENDREC_CALL, dest as u64, msg.as_mut_ptr() as u64) as i32 }
}

/// Invoke a kernel call on the SYSTEM task.
///
/// `call_nr` is the kernel call number (0 = SYS_FORK, 1 = SYS_EXEC, etc.).
/// `msg` must point to a Message struct with the kernel call payload in
/// `m_payload`. The m_source and m_type fields are ignored (overwritten).
/// After the call, `msg.m_payload` contains the kernel's reply.
/// Returns 0 on success, negative error code on failure.
pub fn kernel_call(call_nr: i32, msg: &mut [u8; 64]) -> i32 {
    unsafe { syscall2(NR_KERNEL_CALL, call_nr as u64, msg.as_mut_ptr() as u64) as i32 }
}

/// `SYS_GETINFO` (kernel call 26) and its `GET_MACHINE` request (12), with the
/// message's fields at C's union offsets plus the 8-byte header. Only the
/// kernel-side arm reads them, so a host build has no use for them.
#[cfg(target_os = "minix")]
const SYS_GETINFO: i32 = 26;
#[cfg(target_os = "minix")]
const GET_MACHINE: i32 = 12;
#[cfg(target_os = "minix")]
const GETINFO_REQUEST_OFF: usize = 8;
#[cfg(target_os = "minix")]
const GETINFO_VAL_PTR_OFF: usize = 16;
#[cfg(target_os = "minix")]
const GETINFO_VAL_LEN_OFF: usize = 24;

/// Read `processors_count` from the head of a kernel `Machine` reply.
///
/// The kernel copies its `Machine` struct (`crates/kernel/src/glo.rs`) byte for
/// byte and `processors_count` is its first field, so the parse is a fixed
/// offset. `None` when the buffer is too short to hold that leading `u32`.
pub fn processors_count_from_machine(buf: &[u8]) -> Option<u32> {
    let head: [u8; 4] = buf.get(0..4)?.try_into().ok()?;
    Some(u32::from_ne_bytes(head))
}

/// Count the `processor` lines in a `/proc/cpuinfo` body.
///
/// A line counts when it begins with `processor` followed by end of line or a
/// space, tab or colon, so the field of each block is counted once and prose
/// that merely contains the word is not. A body with no such line yields 0.
pub fn count_processors_in_cpuinfo(text: &[u8]) -> u32 {
    let mut count = 0u32;
    for line in text.split(|&b| b == b'\n') {
        if !line.starts_with(b"processor") {
            continue;
        }
        let ok = match line.get(b"processor".len()) {
            None => true,
            Some(&c) => c == b' ' || c == b'\t' || c == b':',
        };
        if ok {
            count += 1;
        }
    }
    count
}

/// Count the processors named in a `/proc/cpuinfo` body, never below one.
///
/// A body with no `processor` line is a read failure, not a count of zero, and
/// every boot has at least one CPU, so the result never drops below one.
pub fn cpu_count_from_cpuinfo(text: &[u8]) -> u32 {
    count_processors_in_cpuinfo(text).max(1)
}

/// `O_RDONLY` from the C headers; `open` passes the flag straight through.
#[cfg(target_os = "minix")]
const O_RDONLY: i32 = 0;

/// Ask how many processors the kernel started, from `/proc/cpuinfo`.
///
/// A user process cannot make the `GET_MACHINE` call (the kernel's call policy
/// denies it to ordinary processes), so this reads the procfs file the fs
/// server builds from that kernel reply. `sys_getmachine_processor_count` is the
/// direct call, for kernel and server code only. A read failure falls back to
/// one, the count no SMP boot can do without.
#[cfg(target_os = "minix")]
pub fn started_cpu_count() -> u32 {
    let mut buf = [0u8; 4096];
    let mut total = 0usize;
    let fd = open(b"/proc/cpuinfo", O_RDONLY);
    if fd < 0 {
        return 1;
    }
    let fd = fd as i32;
    loop {
        if total >= buf.len() {
            break;
        }
        let n = read(fd, &mut buf[total..]);
        if n <= 0 {
            break;
        }
        total += n as usize;
    }
    close(fd);
    cpu_count_from_cpuinfo(&buf[..total])
}

/// A host build has no kernel or procfs.
#[cfg(not(target_os = "minix"))]
pub fn started_cpu_count() -> u32 {
    1
}

/// Ask the kernel how many processors it started.
///
/// `GET_MACHINE` copies the caller's `Machine` struct into the buffer named by
/// `val_ptr`; `processors_count` is its first `u32`. `None` when the call fails.
#[cfg(target_os = "minix")]
pub fn sys_getmachine_processor_count() -> Option<u32> {
    let mut machine = [0u8; 32];
    let mut msg = [0u8; 64];
    msg[GETINFO_REQUEST_OFF..GETINFO_REQUEST_OFF + 4].copy_from_slice(&GET_MACHINE.to_ne_bytes());
    msg[GETINFO_VAL_PTR_OFF..GETINFO_VAL_PTR_OFF + 8]
        .copy_from_slice(&(machine.as_mut_ptr() as u64).to_ne_bytes());
    msg[GETINFO_VAL_LEN_OFF..GETINFO_VAL_LEN_OFF + 4]
        .copy_from_slice(&(machine.len() as i32).to_ne_bytes());
    if kernel_call(SYS_GETINFO, &mut msg) != 0 {
        return None;
    }
    processors_count_from_machine(&machine)
}

/// A host build has no kernel to ask.
#[cfg(not(target_os = "minix"))]
pub fn sys_getmachine_processor_count() -> Option<u32> {
    None
}

/// Ask PM (via `PM_GETEPINFO`) for the CPU SCHED recorded for the caller.
///
/// A user process cannot call SCHED directly (the kernel's call policy does not
/// let it), so it asks PM, which relays the question to SCHED. The request
/// endpoint is `-1`, meaning "the caller": a user process cannot learn its own
/// endpoint either, and PM knows the sender. Returns the CPU, or -1 when the
/// call fails or SCHED has no slot for the caller.
pub fn pm_sched_cpu() -> i32 {
    let mut msg = [0u8; 64];
    msg[4..8].copy_from_slice(&PM_GETEPINFO.to_le_bytes());
    msg[8..12].copy_from_slice(&(-1i32).to_le_bytes());
    let r = unsafe { syscall2(SENDREC_CALL, PM_PROC_NR as u64, msg.as_mut_ptr() as u64) } as i32;
    if r < 0 {
        return -1;
    }
    // m1i3 (message offset 16) carries the SCHED CPU for a self-query.
    i32::from_le_bytes([msg[16], msg[17], msg[18], msg[19]])
}

/// Invoke SYS_VIRCOPY (kernel call 15) — copy data between process address spaces.
///
/// Matches C: `sys_vircopy()` in `.refs/minix-3.3.0/minix/lib/libsys/sys_vircopy.c`
///
/// `src_ep` / `dst_ep` can be `SELF` to refer to the calling process.
/// Returns 0 on success, negative error code on failure.
pub fn sys_vircopy(src_ep: i32, src_addr: u64, dst_ep: i32, dst_addr: u64, bytes: usize) -> i32 {
    if bytes == 0 {
        return 0;
    }
    let mut msg = [0u8; 64];
    // Layout matches kernel's do_copy_common offsets:
    // COPY_SRC_ADDR_OFF=8 (u64), COPY_DST_ENDPT_OFF=16 (i32),
    // COPY_DST_ADDR_OFF=24 (u64), COPY_NR_BYTES_OFF=32 (u64),
    // COPY_FLAGS_OFF=40 (i32), COPY_SRC_ENDPT_OFF=48 (i32)
    msg[8..16].copy_from_slice(&src_addr.to_ne_bytes());
    msg[16..20].copy_from_slice(&dst_ep.to_ne_bytes());
    msg[24..32].copy_from_slice(&dst_addr.to_ne_bytes());
    msg[32..40].copy_from_slice(&(bytes as u64).to_ne_bytes());
    msg[40..44].copy_from_slice(&0i32.to_ne_bytes()); // flags = 0
    msg[48..52].copy_from_slice(&src_ep.to_ne_bytes());
    kernel_call(15, &mut msg)
}

/// Invoke SYS_FORK (kernel call 0) to clone a kernel Proc entry.
///
/// Matches C: `sys_fork()` in `.refs/minix-3.3.0/minix/lib/libsys/sys_fork.c`
///
/// `parent_ep` is the parent's endpoint.
/// `child_slot` is the child's process table slot number.
/// `flags` can contain PFF_VMINHIBIT.
/// `tid` is the forking thread's tid (0 = main), so the kernel copies
/// that thread's frame (POSIX fork) instead of scanning for it.
/// On success, returns `(child_endpoint, parent_msgaddr)`.
/// On failure, returns an error code.
pub fn sys_fork(parent_ep: i32, child_slot: i32, flags: u32, tid: i32) -> Result<(i32, u64), i32> {
    let mut msg = [0u8; 64];
    msg[8..12].copy_from_slice(&parent_ep.to_le_bytes());
    msg[12..16].copy_from_slice(&child_slot.to_le_bytes());
    msg[16..20].copy_from_slice(&flags.to_le_bytes());
    msg[20..24].copy_from_slice(&tid.to_le_bytes());
    let r = kernel_call(0, &mut msg);
    if r != 0 {
        return Err(r);
    }
    let child_ep = i32::from_le_bytes(msg[8..12].try_into().unwrap_or([0; 4]));
    let msgaddr = u64::from_le_bytes(msg[16..24].try_into().unwrap_or([0; 8]));
    Ok((child_ep, msgaddr))
}

/// Invoke SYS_TRACE (kernel call 5) — ptrace kernel operations.
///
/// `request` is a `T_*` code (sys/ptrace.h), `proc_ep` the traced
/// process's endpoint, `addr` the address in its space, and `data` the
/// value in/out (the kernel reads it for `T_SET*`, writes it for
/// `T_GET*`/`T_READB_INS`). Returns 0 on success or a negative error
/// code.
pub fn sys_trace(request: i32, proc_ep: i32, addr: u64, data: &mut i64) -> i32 {
    let mut msg = [0u8; 64];
    msg[8..12].copy_from_slice(&proc_ep.to_le_bytes());
    msg[12..16].copy_from_slice(&request.to_le_bytes());
    msg[16..24].copy_from_slice(&addr.to_le_bytes());
    msg[24..32].copy_from_slice(&(*data).to_le_bytes());
    let r = kernel_call(5, &mut msg);
    if r != 0 {
        return r;
    }
    *data = i64::from_le_bytes(msg[24..32].try_into().unwrap_or([0; 8]));
    0
}

/// Bytes one SYS_DIAGCTL message can carry: the kernel reads `len` bytes from
/// `msg[16]`, which leaves 48 of the 64-byte message.
pub const DIAG_CHUNK_MAX: usize = 64 - 16;

/// Build the SYS_DIAGCTL message for one chunk of diagnostic bytes.
///
/// Pure, and separate from the call, because the layout it writes is a contract with the kernel's
/// `do_diagctl_handler`: the length goes at offset 12 and the bytes at offset 16, so that the two
/// cannot overlap. They did — the length was written at 16 and the bytes from 12, which put the
/// length four bytes inside its own payload, and every line longer than four bytes came out with a
/// hole in it (finding 67). The hole was where a diagnostic is least affordable: those lines are
/// what a wedged boot has instead of a stack trace.
pub fn diag_message(chunk: &[u8]) -> [u8; 64] {
    let mut msg = [0u8; 64];
    // DIAGCTL message: the kernel overwrites msg[0..8] with call_nr + src.
    msg[8..12].copy_from_slice(&1i32.to_le_bytes()); // DIAGCTL_CODE_DIAG = 1
    msg[12..16].copy_from_slice(&(chunk.len() as i32).to_le_bytes());
    msg[16..16 + chunk.len()].copy_from_slice(chunk);
    msg
}

/// Write diagnostic bytes directly to the serial port via SYS_DIAGCTL.
///
/// This does NOT go through VFS, which is the reason it exists as well as the
/// reason `diag_putchar` does: a server that has to report something about its
/// conversation *with VFS* cannot deliver the report through VFS — that is a
/// second sendrec to the server that is not answering. The kernel copies the
/// bytes out of the message itself, so no pointer of the caller's is
/// dereferenced (which is why this works with a mismatched CR3).
///
/// No newline is added; the caller's bytes are what reaches the console.
pub fn diag_write(bytes: &[u8]) {
    for chunk in bytes.chunks(DIAG_CHUNK_MAX) {
        let mut msg = diag_message(chunk);
        let _ = kernel_call(44, &mut msg); // SYS_DIAGCTL = kernel call 44
    }
}

/// Write a diagnostic byte directly to the serial port via SYS_DIAGCTL.
/// This does NOT go through VFS, so it can be called even when VFS is
/// blocked (e.g., during mount_root or fork).
pub fn diag_putchar(c: u8) {
    diag_write(&[c, b'\r', b'\n']);
}

/// Invoke SYS_VMCTL(VMCTL_SETADDRSPACE) to set a process's CR3 and clear
/// VMINHIBIT.
///
/// Matches C: arch_do_vmctl.c `case VMCTL_SETADDRSPACE` which calls
/// `setcr3()` to set `p_seg.p_cr3` and clear `RTS_VMINHIBIT`.
///
/// # Safety
///
/// `ep` must be a valid process endpoint. `cr3` must be the physical address
/// of a valid, fully-populated PML4 page table.
pub unsafe fn sys_vmctl_set_addspace(ep: i32, cr3: u64) -> Result<(), i32> {
    let mut msg = [0u8; 64];
    // SYS_VMCTL message layout:
    //   [8..12]  = who (endpoint)
    //   [12..16] = param (VMCTL_SETADDRSPACE = 29)
    //   [16..20] = value (unused for SETADDRSPACE)
    //   [24..32] = new CR3 (u64, at M1_P1_OFF)
    msg[8..12].copy_from_slice(&ep.to_le_bytes());
    msg[12..16].copy_from_slice(&29i32.to_le_bytes()); // VMCTL_SETADDRSPACE
    msg[24..32].copy_from_slice(&cr3.to_le_bytes());
    let r = kernel_call(43, &mut msg); // SYS_VMCTL = kernel call 43
    if r != 0 {
        return Err(r);
    }
    Ok(())
}

/// Invoke SYS_VMCTL(VMCTL_MEMREQ_GET) to read pending page fault info
/// for a process from the kernel.
///
/// The kernel stores page fault information keyed by process slot.
/// VM calls this after receiving a notification that a page fault
/// has occurred. Using a kernel call avoids the static-data-duplication
/// issue (Blocker 5 class).
///
/// Returns `Ok((fault_addr, error_code))` if fault info is available,
/// or `Err(-1)` if no fault is pending.
pub fn sys_vmctl_memreq_get(ep: i32) -> Result<(u64, u32), i32> {
    let mut msg = [0u8; 64];
    // SYS_VMCTL message layout:
    //   [8..12]  = who (endpoint)
    //   [12..16] = param (VMCTL_MEMREQ_GET = 14)
    //   [16..20] = value (unused for MEMREQ_GET)
    // Output (on success):
    //   [24..32] = fault_addr (u64, at M1_P1_OFF)
    //   [40..48] = error_code (u64, at M1_P3_OFF)
    msg[8..12].copy_from_slice(&ep.to_le_bytes());
    msg[12..16].copy_from_slice(&14i32.to_le_bytes()); // VMCTL_MEMREQ_GET
    let r = kernel_call(43, &mut msg); // SYS_VMCTL = kernel call 43
    if r != 0 {
        return Err(r);
    }
    let fault_addr = u64::from_le_bytes(msg[24..32].try_into().unwrap_or([0; 8]));
    let error_code = u32::from_le_bytes(msg[40..44].try_into().unwrap_or([0; 4]));
    Ok((fault_addr, error_code))
}

/// Invoke SYS_VMCTL(VMCTL_CLEAR_PAGEFAULT) to clear a process's
/// pending page fault state and make it runnable again.
///
/// VM calls this after successfully handling a page fault (COW,
/// demand paging, etc.) or after sending SIGSEGV when a fault
/// cannot be resolved. Using a kernel call avoids the static-data-
/// duplication issue (Blocker 5 class).
///
/// Returns `Ok(())` on success, `Err(errno)` on failure.
pub fn sys_vmctl_clear_pagefault(ep: i32) -> Result<(), i32> {
    let mut msg = [0u8; 64];
    // SYS_VMCTL message layout:
    //   [8..12]  = who (endpoint)
    //   [12..16] = param (VMCTL_CLEAR_PAGEFAULT = 12)
    //   [16..20] = value (unused)
    msg[8..12].copy_from_slice(&ep.to_le_bytes());
    msg[12..16].copy_from_slice(&12i32.to_le_bytes()); // VMCTL_CLEAR_PAGEFAULT
    let r = kernel_call(43, &mut msg); // SYS_VMCTL = kernel call 43
    if r != 0 {
        return Err(r);
    }
    Ok(())
}

/// Fork the current process via PM IPC.
/// Sends PM_FORK to the Process Manager, which creates a child
/// process via MProc allocation → SYS_FORK (kernel call 0) →
/// VFS_PM_FORK notification.
/// Returns 0 in the child, child's PID in the parent,
/// or negative on error.
#[inline(never)]
pub fn fork() -> i32 {
    let mut fork_msg = [0u8; 64];
    let msg = &mut fork_msg;
    msg[4..8].copy_from_slice(&PM_FORK.to_le_bytes());
    let reply = unsafe { syscall2(SENDREC_CALL, PM_PROC_NR as u64, msg.as_mut_ptr() as u64) };
    if reply < 0 {
        return reply as i32;
    }
    let reply_type = i32::from_le_bytes(msg[4..8].try_into().unwrap_or([0; 4]));
    if reply_type < 0 {
        return reply_type;
    }
    // PM replies to the parent with the child PID at offset 8 (m7_i1) and
    // leaves it zero in the child's reply, so a zero there means we are the
    // child. The child's buffer still holds the fork request (only offset 4
    // was written), and PIDs from get_free_pid() always start at 1.
    let child_pid = i32::from_le_bytes(msg[8..12].try_into().unwrap_or([0; 4]));
    if child_pid == 0 {
        return 0;
    }
    child_pid
}

/// Async table entry layout — matches the kernel's `AsynMsg`: flags@0,
/// endpoint@4, result@8, message@16 (Message is 8-aligned so it lands at 16).
const ASYNMSG_BYTES: usize = 80;

/// Number of async table entries (matching C `libsys/asynsend.c`:
/// `#define ASYN_NR (2*_NR_PROCS)`).
const ASYN_NR: usize = 2 * 256;

const AMF_EMPTY: u32 = 0x00;
const AMF_VALID: u32 = 0x01;
const AMF_DONE: u32 = 0x02;
const AMF_NOTIFY: u32 = 0x04;
const AMF_NOREPLY: u32 = 0x08;
const AMF_NOTIFY_ERR: u32 = 0x10;

/// Static async send table for asynsend3. Must be static so the kernel
/// can read it asynchronously (when the receiver does RECEIVE). Multiple
/// entries so several messages can be outstanding at once — a second send
/// appends a new slot instead of overwriting a still-pending one.
static mut ASYNC_TABLE: [u8; ASYN_NR * ASYNMSG_BYTES] = [0u8; ASYN_NR * ASYNMSG_BYTES];

/// First not-yet-completed entry; next free entry (C asynsend.c
/// first_slot/next_slot).
static mut ASYN_FIRST: usize = 0;
static mut ASYN_NEXT: usize = 0;
static mut ASYN_INIT: bool = false;

/// Send an asynchronous message (matching C `asynsend3`).
///
/// Queues a message for `dst` without blocking. The kernel delivers it
/// when `dst` does a RECEIVE. If `dst` is already in a RECEIVE wait,
/// the message is delivered immediately.
///
/// `flags` should be `AMF_NOREPLY` (0x08) for fire-and-forget messages.
///
/// # Safety
///
/// `msg` must point to a valid 64-byte message buffer.
/// This function is NOT reentrant.
pub unsafe fn asynsend3(dst: i32, msg: *const u8, flags: u32) -> i32 {
    unsafe {
        let tab = &mut *core::ptr::addr_of_mut!(ASYNC_TABLE);
        let mut first = core::ptr::addr_of!(ASYN_FIRST).read();
        let mut next = core::ptr::addr_of!(ASYN_NEXT).read();
        let mut needack = false;

        if !core::ptr::addr_of!(ASYN_INIT).read() {
            for i in 0..ASYN_NR {
                let off = i * ASYNMSG_BYTES;
                tab[off..off + 4].fill(0); // AMF_EMPTY
            }
            core::ptr::addr_of_mut!(ASYN_INIT).write(true);
        }

        // Update first: skip entries the kernel has completed (VALID|DONE),
        // noting result errors that need acknowledgement; stop at the first
        // live entry.
        while first < next {
            let f = u32::from_le_bytes(
                tab[first * ASYNMSG_BYTES..first * ASYNMSG_BYTES + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            if (f & (AMF_VALID | AMF_DONE)) == (AMF_VALID | AMF_DONE) {
                let res = i32::from_le_bytes(
                    tab[first * ASYNMSG_BYTES + 8..first * ASYNMSG_BYTES + 12]
                        .try_into()
                        .unwrap_or([0; 4]),
                );
                if res != 0 {
                    needack = (f & (AMF_NOTIFY | AMF_NOTIFY_ERR)) != 0;
                }
                first += 1;
                continue;
            }
            if f != AMF_EMPTY {
                break;
            }
            first += 1;
        }

        // All messages completed — restart the window from the beginning.
        if first >= next && !needack {
            next = 0;
            first = 0;
        }

        // Table full: tell the kernel to stop scanning, compact the live
        // entries to the front, and retry.
        if next >= ASYN_NR {
            let mut stop = [0u8; 64];
            if syscall2(SENDA_CALL, 0, stop.as_mut_ptr() as u64) < 0 {
                return -1;
            }
            let mut dst_ind = 0usize;
            for src_ind in first..next {
                let f = u32::from_le_bytes(
                    tab[src_ind * ASYNMSG_BYTES..src_ind * ASYNMSG_BYTES + 4]
                        .try_into()
                        .unwrap_or([0; 4]),
                );
                if f == AMF_EMPTY {
                    continue;
                }
                if (f & (AMF_VALID | AMF_DONE)) == (AMF_VALID | AMF_DONE) {
                    let res = i32::from_le_bytes(
                        tab[src_ind * ASYNMSG_BYTES + 8..src_ind * ASYNMSG_BYTES + 12]
                            .try_into()
                            .unwrap_or([0; 4]),
                    );
                    if res == 0 || (f & (AMF_NOTIFY | AMF_NOTIFY_ERR)) == 0 {
                        continue;
                    }
                }
                if src_ind != dst_ind {
                    let s = src_ind * ASYNMSG_BYTES;
                    let d = dst_ind * ASYNMSG_BYTES;
                    tab.copy_within(s..s + ASYNMSG_BYTES, d);
                }
                dst_ind += 1;
            }
            for i in dst_ind..ASYN_NR {
                let off = i * ASYNMSG_BYTES;
                tab[off..off + 4].fill(0); // AMF_EMPTY
            }
            first = 0;
            next = dst_ind;
            if next >= ASYN_NR {
                return -1; // every slot still live — table overflow
            }
        }

        // Write the new entry; flags last so the kernel never sees a
        // half-written message (matching C).
        let off = next * ASYNMSG_BYTES;
        tab[off + 4..off + 8].copy_from_slice(&dst.to_le_bytes());
        core::ptr::copy_nonoverlapping(msg, tab.as_mut_ptr().add(off + 16), 64);
        core::sync::atomic::fence(Ordering::Release);
        tab[off..off + 4].copy_from_slice(&(flags | AMF_VALID).to_le_bytes());
        next += 1;

        core::ptr::addr_of_mut!(ASYN_FIRST).write(first);
        core::ptr::addr_of_mut!(ASYN_NEXT).write(next);

        // SENDA syscall (52): msg[8..16] = table ptr, msg[16..24] = size
        let len = next - first;
        let mut senda_msg = [0u8; 64];
        let base = tab.as_ptr() as u64 + (first * ASYNMSG_BYTES) as u64;
        senda_msg[8..16].copy_from_slice(&base.to_le_bytes());
        senda_msg[16..24].copy_from_slice(&(len as u64).to_le_bytes());
        syscall2(SENDA_CALL, 0, senda_msg.as_mut_ptr() as u64) as i32
    }
}

/// Wait for a child process to exit via PM IPC.
///
/// `child_pid` is the child's PID (returned by fork), or -1 for any child.
/// `options` may be 0 (blocking) or WNOHANG (1, non-blocking: returns
/// (negative, 0) immediately when no child has exited).
///
/// Sends PM_WAITPID to the Process Manager. Returns `(pid, status)` on
/// success; on error the pid field is negative (EAGAIN for WNOHANG).
#[inline(never)]
pub fn waitpid(child_pid: i32, options: i32) -> (i32, i32) {
    let mut msg = [0u8; 64];
    // m_type = PM_WAITPID at bytes 4-7, wpid at m1i1 (bytes 8-11),
    // options at m1i2 (bytes 12-15) — matching PM's handle_waitpid.
    msg[4..8].copy_from_slice(&PM_WAITPID.to_le_bytes());
    msg[8..12].copy_from_slice(&child_pid.to_le_bytes());
    msg[12..16].copy_from_slice(&options.to_le_bytes());
    let reply = unsafe { syscall2(SENDREC_CALL, PM_PROC_NR as u64, msg.as_mut_ptr() as u64) };
    if reply < 0 {
        return (reply as i32, 0);
    }
    // Reply: pid in m1i1 (bytes 8-11), status in m1i2 (bytes 12-15).
    let pid = i32::from_le_bytes(msg[8..12].try_into().unwrap_or([0; 4]));
    let status = i32::from_le_bytes(msg[12..16].try_into().unwrap_or([0; 4]));
    (pid, status)
}

/// Wait for a specific child, returning just the exit status (negative on
/// error). Convenience wrapper for existing callers.
#[inline(never)]
pub fn waitpid_status(child_pid: i32) -> i32 {
    waitpid(child_pid, 0).1
}

/// VM_BRK message type — IPC call number for brk requests to the VM server.
pub const VM_BRK: u32 = 0xC02;

/// Change the program break (heap end) via IPC to the VM server.
/// If `addr` is 0, returns the current break.
/// Otherwise, sets the break to `addr` and returns the new break on success,
/// or a negative error code on failure.
///
/// # Safety
///
/// `addr` must be a valid heap address or null (to query the current break).
/// The caller must ensure no other code concurrently modifies the program break.
pub unsafe fn brk(addr: *const u8) -> i64 {
    let mut msg = [0u8; 64];
    // m_type at bytes 4-7
    msg[4..8].copy_from_slice(&(VM_BRK as i32).to_le_bytes());
    // New break address in m1i1 at bytes 8-11
    let addr_val = addr as u32;
    msg[8..12].copy_from_slice(&addr_val.to_le_bytes());
    let r = sendrec(VM_PROC_NR, &mut msg);
    if r < 0 {
        return r as i64;
    }
    // Read reply: result code from m_type at bytes 4-7, or new break from m1i1 at bytes 8-11
    // The VM server writes the new break address into m1i1 on success.
    let result = i32::from_le_bytes(msg[4..8].try_into().unwrap_or([0; 4]));
    if result < 0 {
        result as i64
    } else {
        // Success: the new break address is in m1i1
        let new_brk = u32::from_le_bytes(msg[8..12].try_into().unwrap_or([0; 4]));
        new_brk as i64
    }
}

/// Serializes break operations across threads.
///
/// `sbrk` is two separate VM requests (`brk(null)` then `brk(new)`); if
/// another thread advances the break between them (thread stacks and TLS
/// blocks are allocated with `sbrk` too), the second `brk` lands below the
/// real break and the VM server treats it as a heap shrink — unmapping live
/// pages (thread stacks, TLS blocks) that a later kernel-mode IPC delivery
/// writes into. Serializing the query+set makes every allocation atomic
/// against the other break users.
struct BrkLock {
    locked: AtomicUsize,
}

impl BrkLock {
    const fn new() -> Self {
        Self {
            locked: AtomicUsize::new(0),
        }
    }

    pub(crate) fn lock(&self) {
        while self.locked.swap(1, Ordering::Acquire) != 0 {
            unsafe {
                futex_wait(core::ptr::addr_of!(self.locked).cast::<u32>(), 1);
            }
        }
    }

    pub(crate) fn unlock(&self) {
        self.locked.store(0, Ordering::Release);
        unsafe {
            futex_wake(core::ptr::addr_of!(self.locked).cast::<u32>(), 1);
        }
    }
}

static BRK_LOCK: BrkLock = BrkLock::new();

/// RAII release of [`BRK_LOCK`]; dropped on every `sbrk` exit path.
struct BrkLockGuard;

impl Drop for BrkLockGuard {
    fn drop(&mut self) {
        BRK_LOCK.unlock();
    }
}

/// Increase the program break by `increment` bytes and return the old break,
/// or return a negative error code on failure.
///
/// The query+set pair is serialized against other `sbrk` callers (thread
/// stacks, TLS blocks, the std allocator) so the returned base can never
/// overlap a concurrent allocation.
///
/// # Safety
///
/// The `increment` must not cause the break to overflow the address space.
pub unsafe fn sbrk(increment: isize) -> i64 {
    unsafe {
        BRK_LOCK.lock();
        let _guard = BrkLockGuard;
        // Get current break.
        let old = brk(core::ptr::null());
        if old < 0 {
            return old;
        }
        let new = (old as usize).wrapping_add(increment as usize);
        let result = brk(new as *const u8);
        if result < 0 {
            return result;
        }
        old
    }
}

// Entry point

// External main function defined by the user program.
#[cfg(all(target_os = "minix", feature = "rt"))]
unsafe extern "Rust" {
    fn main(argc: i32, argv: *const *const u8) -> i32;
}

// Program arguments passed by the kernel.
#[cfg(all(target_os = "minix", feature = "rt"))]
unsafe extern "C" {
    static __executable_start: u8;
}

/// `_start` entry point — called by the kernel exec loader.
///
/// Parses argc/argv from the stack, calls `main`, and exits with the return value.
///
/// # Safety
///
/// Must be called as the process entry point by the kernel exec loader.
/// The stack must be set up per SysV ABI with `argc` at `[rsp]` followed
/// by `argv` pointers and a null terminator.
#[cfg(all(not(test), target_os = "minix", feature = "rt", target_arch = "x86_64"))]
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn _start() -> ! {
    // Naked asm: no prologue. On entry, [rsp] = argc, [rsp+8] = argv[0].
    // Read argc/argv, call main, then exit with the return value.
    core::arch::naked_asm!(
        "mov    rdi, [rsp]",
        "lea    rsi, [rsp + 8]",
        "call   main",
        "mov    rdi, rax",
        "xor    eax, eax",
        "syscall",
    );
}

#[cfg(all(
    not(test),
    target_os = "minix",
    feature = "rt",
    target_arch = "riscv64"
))]
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn _start() -> ! {
    // RISC-V entry: sp[0] = argc, sp[8..] = argv pointers.
    // Call main(argc, argv), then exit with the return value.
    core::arch::naked_asm!(
        "ld    a0, 0(sp)",
        "addi  a1, sp, 8",
        "call  main",
        "mv    a0, a0",
        "li    a7, 0",
        "ecall",
    );
}

#[cfg(all(
    not(test),
    target_os = "minix",
    feature = "rt",
    target_arch = "aarch64"
))]
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn _start() -> ! {
    // AArch64 entry: sp[0] = argc, sp[8..] = argv pointers.
    // x0 = argc, x1 = argv, call main, then exit via syscall 0.
    core::arch::naked_asm!(
        "ldr    x0, [sp]",
        "add    x1, sp, #8",
        "bl     main",
        "mov    x1, x0",
        "mov    w8, #0",
        "mov    w0, w1",
        "svc    #0",
    );
}

// Panic handler

/// Panic handler — writes the panic message to stderr and aborts.
#[cfg(all(not(test), target_os = "minix", feature = "rt"))]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // Format panic message into a stack buffer and write to stderr.
    let mut buf = [0u8; 512];
    let payload = info.message();
    // Use core::fmt to write the message.
    use core::fmt::Write;
    let mut cursor = BufWriter {
        buf: &mut buf,
        pos: 0,
    };
    if let Some(location) = info.location() {
        // The message alone does not say where it came from, and this handler is
        // the only account of why the process died: without the site a panic
        // cannot be acted on.
        let _ = write!(cursor, "{}:{}: ", location.file(), location.line());
    }
    let _ = write!(cursor, "panic: {payload}");
    let len = cursor.pos.min(buf.len() - 1);
    let msg = &buf[..len];

    unsafe {
        write(2, msg.as_ptr(), msg.len());
        let nl: &[u8] = b"\n";
        write(2, nl.as_ptr(), nl.len());
    }

    // Abort via exit.
    exit(-1);
}

/// Simple cursor-based buffer writer for formatting panic messages.
struct BufWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl core::fmt::Write for BufWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let remaining = self.buf.len().saturating_sub(self.pos);
        let copy_len = bytes.len().min(remaining);
        self.buf[self.pos..self.pos + copy_len].copy_from_slice(&bytes[..copy_len]);
        self.pos += copy_len;
        Ok(())
    }
}

// Bump-heap VA layout for `minix_alloc_zeroed` (the MFS block cache) and
// the `sbrk` users (exec frame, thread stacks, TLS blocks). The global
// allocator itself is mmap-backed (see `allocator` module) and does not
// use this window.

/// Start of the userland bump-heap VA range.
///
/// The heap starts here (the kernel pre-maps a 1 MiB window at exec) and
/// grows upward through VM's brk, which demand-maps pages. Raised from the
/// historical 1 MiB window so MFS's block cache (~4 MiB) and other heap
/// users fit; on x86 the anonymous-mmap base sits at the same 4 GiB mark
/// so heap and mmap cannot collide. On aarch64 and riscv user space is only
/// the low 1 GiB (the kernel's identity map starts above it), so the heap
/// lives below the mmap base (0x30000000) instead.
pub const HEAP_BASE: usize = if cfg!(any(target_arch = "aarch64", target_arch = "riscv64")) {
    0x2000_0000
} else if cfg!(target_arch = "wasm32") {
    // Must match `arch_wasm32::hal::user_heap_base()`: the kernel's brk window is
    // derived from that, and a mismatch would make every brk request ENOMEM. It
    // sits above the module's static image (`.notes/arch_wasm32.md` §5.4), which the
    // linker places and which grows with the code.
    0x0200_0000
} else {
    0x3FE0_0000
};

/// Exclusive upper bound for the bump heap. Matches each arch's
/// anonymous-mmap base so heap growth (up) and mmap regions (up from the
/// mmap base) cannot overlap.
pub const HEAP_LIMIT: usize = if cfg!(any(target_arch = "aarch64", target_arch = "riscv64")) {
    0x3000_0000
} else if cfg!(target_arch = "wasm32") {
    // Matches `arch_wasm32::hal::user_heap_limit()`. The 4 GiB the other targets
    // use is both unrepresentable in a 32-bit `usize` and unnecessary: a wasm
    // instance grows only as far as the windows below the RAM disk need. 12 MiB
    // because that is what a program with a 6 MiB zone and a 3 MiB framebuffer
    // copy needs; the shell used a fraction of it.
    0x02C0_0000
} else {
    // Written through `u64` because every branch of a `cfg!` guard is still
    // type-checked, so the literal has to fit a 32-bit `usize` even on the
    // targets that never evaluate this arm. The value is unreachable there.
    (0x1u64 << 32) as usize
};

/// Allocate zeroed memory for direct-heap users (e.g. the MFS block
/// cache), bypassing the Rust alloc crate's GlobalAlloc chain.
///
/// This is a workaround for cross-compiled server binaries where
/// `alloc::alloc::alloc_zeroed` may not route correctly. Uses a simple
/// bump scheme starting at [`HEAP_BASE`]; growth goes through VM's brk,
/// which demand-maps the pages.
///
/// # Safety
///
/// `layout` must have non-zero size. The returned pointer must be freed
/// with `minix_dealloc` using the same layout.
#[cfg(target_os = "minix")]
pub unsafe fn minix_alloc_zeroed(layout: core::alloc::Layout) -> *mut u8 {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static BPTR: AtomicUsize = AtomicUsize::new(0);

    let size = layout.size();
    let align = layout.align();

    let current = BPTR.load(Ordering::Relaxed);
    let base = if current == 0 { HEAP_BASE } else { current };
    let aligned = (base + align - 1) & !(align - 1);
    let new_end = aligned + size;

    if new_end > HEAP_LIMIT {
        return core::ptr::null_mut();
    }

    // The first 1 MiB (HEAP_BASE..HEAP_BASE+1 MiB) is pre-mapped by the
    // kernel at boot, so allocations inside it need no VM call. Growth
    // beyond it goes through VM's brk, which cannot be serviced while VM is
    // blocked (e.g. on a file-region FDIO request: VM→VFS→MFS with MFS's
    // brk forming a cycle that the kernel's deadlock detector rejects with
    // ELOCKED). Servers whose hot path allocates while VM may be blocked
    // (the libminixfs block cache) must stay inside this window.
    const PREMAPPED_HEAP_END: usize = HEAP_BASE + 0x100000;
    if new_end > PREMAPPED_HEAP_END && unsafe { brk(new_end as *const u8) } < 0 {
        return core::ptr::null_mut();
    }

    BPTR.store(aligned + size, Ordering::Relaxed);

    // Volatile-zero the allocated memory.
    let ptr = aligned as *mut u8;
    for i in 0..size {
        unsafe {
            core::ptr::write_volatile(ptr.add(i), 0u8);
        }
    }
    ptr
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diag_message_leaves_its_payload_intact() {
        // The kernel reads the length from bytes 12..16 and the bytes from 16 on, so the payload
        // starts where the length ends. It did not: the length was written at 16 and the payload
        // from 12, which put the length four bytes *inside* its own payload and silently cut four
        // bytes out of every diagnostic line longer than four bytes (finding 67). A line of a
        // diagnostic is what a wedged boot has instead of a stack trace, so the layout is pinned
        // here — a chunk this long fails the test below under the old offsets.
        let chunk = b"TEMP: a line longer than four bytes";
        let msg = diag_message(chunk);
        assert_eq!(
            i32::from_le_bytes(msg[12..16].try_into().unwrap_or([0; 4])) as usize,
            chunk.len(),
            "the kernel reads the chunk's length from bytes 12..16"
        );
        assert_eq!(
            &msg[16..16 + chunk.len()],
            chunk,
            "and the bytes from 16, so neither can overwrite the other"
        );
    }

    #[test]
    fn test_diag_message_fills_a_message_without_past_the_end() {
        // A chunk of exactly DIAG_CHUNK_MAX leaves the message full and not over.
        let chunk = [b'x'; DIAG_CHUNK_MAX];
        let msg = diag_message(&chunk);
        assert_eq!(DIAG_CHUNK_MAX, 48);
        assert_eq!(&msg[16..64], &chunk[..]);
    }

    #[test]
    fn test_exec_reply_status_reads_pm_reply() {
        // PM answers a failed exec with the negative status in `m_type`, while SENDREC's own
        // return is the replier's *endpoint* (positive). Reading the wrong one turned every
        // failure into -1, whatever the cause (item 50).
        let mut msg = [0u8; 64];
        msg[4..8].copy_from_slice(&(-12i32).to_le_bytes());
        assert_eq!(exec_reply_status(&msg, 3), -12);
        assert_eq!(exec_reply_status(&msg, 0), -12);
    }

    #[test]
    fn test_exec_reply_status_keeps_sendrec_error() {
        // A SENDREC that failed before any reply carries its error itself.
        let msg = [0u8; 64];
        assert_eq!(exec_reply_status(&msg, -2), -2);
    }

    #[test]
    fn test_exec_reply_status_never_reports_success() {
        // PM replies only on failure, and on success the image is already replaced. A
        // non-negative `m_type` must therefore not let the caller continue on the old image.
        let mut msg = [0u8; 64];
        msg[4..8].copy_from_slice(&0i32.to_le_bytes());
        assert_eq!(exec_reply_status(&msg, 3), -1);
        msg[4..8].copy_from_slice(&7i32.to_le_bytes());
        assert_eq!(exec_reply_status(&msg, 3), -1);
    }

    #[test]
    fn test_syscall_numbers() {
        assert_eq!(NR_EXIT, 0);
        assert_eq!(NR_WRITE, 3);
        assert_eq!(NR_GETPID, 20);
        assert_eq!(NR_BRK, 36);
    }

    #[test]
    fn test_minix_rt_constants() {
        // PM call numbers from .refs/minix-3.3.0/minix/include/minix/callnr.h
        let pm_base: i32 = 0x000;
        assert_eq!(PM_FORK, pm_base + 2);
        assert_eq!(PM_WAITPID, pm_base + 3);
        assert_eq!(PM_EXEC_NEW, pm_base + 43);

        // VFS call numbers from the same header
        let vfs_base: i32 = 0x100;
        assert_eq!(VFS_READ, vfs_base);
        assert_eq!(VFS_OPEN, vfs_base + 3);
        assert_eq!(VFS_CLOSE, vfs_base + 5);
        assert_eq!(VFS_CHDIR, vfs_base + 8);
        assert_eq!(
            VFS_GETDENTS,
            vfs_base + 29,
            "VFS_GETDENTS must be VFS_BASE + 29 (0x11D), not VFS_BASE + 6"
        );

        // IPC syscall numbers
        assert_eq!(SEND_CALL, 46);
        assert_eq!(SENDNB_CALL, 51);
        assert_eq!(RECEIVE_CALL, 47);
        assert_eq!(SENDREC_CALL, 48);
        assert_eq!(NOTIFY_CALL, 49);
        assert_eq!(SENDA_CALL, 52);

        // Syscall numbers (from .refs/minix-3.3.0/minix/include/minix/callnr.h)
        assert_eq!(NR_KERNEL_CALL, 50);

        // File operation syscall numbers
        assert_eq!(NR_READ, 2);
        assert_eq!(NR_CHDIR, 12);
        assert_eq!(NR_DUP, 32);
        assert_eq!(NR_MKDIR, 40);
        assert_eq!(NR_UNLINK, 41);
        assert_eq!(NR_RMDIR, 42);
        assert_eq!(NR_LINK, 43);
        assert_eq!(NR_CHMOD, 44);
        assert_eq!(NR_CHOWN, 45);
        assert_eq!(NR_MKNOD, 56);
        assert_eq!(NR_GETDENTS, 57);

        // Endpoints (from .refs/minix-3.3.0/minix/include/minix/endpoint.h)
        assert_eq!(PM_PROC_NR, 0);
        assert_eq!(VFS_PROC_NR, 1);
        assert_eq!(VM_PROC_NR, 8);
        assert_eq!(SELF, 31742);
    }

    #[test]
    fn test_syscall0_signature() {
        // Verify the function compiles with the right signature.
        fn _check(f: unsafe fn(u64) -> i64) {
            let _ = f;
        }
        _check(syscall0);
    }

    #[test]
    fn test_syscall6_signature() {
        fn _check(f: unsafe fn(u64, u64, u64, u64, u64, u64, u64) -> i64) {
            let _ = f;
        }
        _check(syscall6);
    }

    #[test]
    fn test_alignment_math() {
        // Round up to 16-byte alignment.
        assert_eq!(15 & !15, 0);
        assert_eq!((1 + 15) & !15, 16);
        assert_eq!((15 + 15) & !15, 16);
        assert_eq!((16 + 15) & !15, 16);
        assert_eq!((17 + 15) & !15, 32);

        // 4096-byte alignment.
        let align = 4096;
        assert_eq!((align - 1) & !(align - 1), 0);
        assert_eq!((1 + align - 1) & !(align - 1), 4096);
        assert_eq!((4095 + align - 1) & !(align - 1), 4096);
        assert_eq!((4096 + align - 1) & !(align - 1), 4096);
    }

    #[test]
    fn test_stack_alignment_edge_cases() {
        // These are the alignment patterns used by setup_user_stack in elf.rs.
        // The SysV AMD64 ABI requires RSP to be 16-byte aligned at process entry.
        //
        // argv_array_size = align16((argc + 2) * 8)
        // Verify for 0 to 32 arguments.
        for argc in 0..32u64 {
            let raw = (argc + 2) * 8;
            let aligned = (raw + 15) & !15;
            assert!(
                aligned % 16 == 0,
                "align16({}) = {} not 16-byte aligned for argc={}",
                raw,
                aligned,
                argc
            );
            assert!(aligned >= raw, "align16 must not shrink");
            assert!(
                aligned - raw < 16,
                "align16 pad must be < 16 for argc={}",
                argc
            );
        }
    }

    #[test]
    fn test_allocator_heap_bounds() {
        // The bump heap (minix_alloc_zeroed / sbrk users) uses the
        // HEAP_BASE..HEAP_BASE+1 MiB region. Verify the bounds don't
        // overflow or wrap.
        let start = HEAP_BASE;
        let end = HEAP_BASE + 0x100000;
        assert!(start < end, "heap start must be below end");
        assert!(end - start == 0x100000, "heap size must be 1MB");
        assert!(HEAP_LIMIT > end, "heap limit must be above the prealloc");
    }

    #[test]
    fn test_brk_null_returns_break() {
        // Calling brk(null) should return the current break (no-op).
        // We can't test this in a host test environment, but we can
        // verify the function compiles and has the right signature.
        fn _check(f: unsafe fn(*const u8) -> i64) {
            let _ = f;
        }
        _check(brk);
    }

    #[test]
    fn test_sbrk_signature() {
        fn _check(f: unsafe fn(isize) -> i64) {
            let _ = f;
        }
        _check(sbrk);
    }

    #[test]
    fn test_write_signature() {
        pub fn _check(f: unsafe extern "C" fn(i32, *const u8, usize) -> i64) {
            let _ = f;
        }
        _check(write);
    }

    #[test]
    fn test_getpid_signature() {
        fn _check(f: fn() -> i32) {
            let _ = f;
        }
        _check(getpid);
    }

    #[test]
    fn test_exit_signature() {
        fn _check(f: fn(i32) -> !) {
            let _ = f;
        }
        _check(exit);
    }

    #[test]
    fn test_buf_writer() {
        use core::fmt::Write;
        let mut buf = [0u8; 16];
        {
            let mut w = BufWriter {
                buf: &mut buf,
                pos: 0,
            };
            let _ = write!(w, "hello");
            assert_eq!(w.pos, 5);
        }
        assert_eq!(&buf[..5], b"hello");
    }

    #[test]
    fn test_buf_writer_overflow() {
        use core::fmt::Write;
        let mut buf = [0u8; 4];
        {
            let mut w = BufWriter {
                buf: &mut buf,
                pos: 0,
            };
            let _ = write!(w, "hello world");
            assert_eq!(w.pos, 4);
        }
        assert_eq!(&buf, b"hell");
    }

    #[test]
    fn processors_count_reads_the_head_of_the_machine_reply() {
        // `processors_count` is the first `u32` of the kernel's `Machine`.
        let mut machine = [0u8; 32];
        machine[0..4].copy_from_slice(&2u32.to_ne_bytes());
        assert_eq!(processors_count_from_machine(&machine), Some(2));
    }

    #[test]
    fn processors_count_is_none_when_the_reply_is_too_short() {
        // A reply that never reached four bytes has no processor count, which
        // is not the same as a count of zero.
        assert_eq!(processors_count_from_machine(&[1, 0, 0]), None);
        assert_eq!(processors_count_from_machine(&[]), None);
    }

    #[test]
    fn count_processors_counts_one_line_per_block() {
        let text = b"processor\t: 0\n\nprocessor\t: 1\n";
        assert_eq!(count_processors_in_cpuinfo(text), 2);
    }

    #[test]
    fn count_processors_ignores_the_word_in_other_text() {
        // The word must start the line and be followed by a field separator.
        let text = b"notprocessor: 1\nprocessors: 2\nprocessor: 0\n";
        assert_eq!(count_processors_in_cpuinfo(text), 1);
        assert_eq!(count_processors_in_cpuinfo(b""), 0);
    }

    #[test]
    fn cpu_count_from_cpuinfo_never_drops_below_one() {
        let text = b"processor\t: 0\n\nprocessor\t: 1\n";
        assert_eq!(cpu_count_from_cpuinfo(text), 2);
        // An empty body is a read failure, not a machine with no CPUs.
        assert_eq!(cpu_count_from_cpuinfo(b""), 1);
    }

    #[test]
    fn cpu_count_from_cpuinfo_ignores_the_word_in_prose() {
        assert_eq!(cpu_count_from_cpuinfo(b"notprocessor: 1\nprocessors: 2\n"), 1);
    }

    #[test]
    fn exec_offset_table_covers_the_largest_argv_and_envp() {
        // `execve` fills one table slot per argv entry and then one per envp
        // entry, each capped at `MAX_EXEC_ENTRIES`. The table used to hold 64,
        // so the largest command it accepted wrote past the end of it.
        let last_envp_slot = MAX_EXEC_ENTRIES - 1 + MAX_EXEC_ENTRIES - 1;
        assert!(
            last_envp_slot < EXEC_OFFSET_SLOTS,
            "the offset table must hold every argv and envp slot"
        );
    }
}
