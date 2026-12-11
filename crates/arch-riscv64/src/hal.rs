//! RISC-V64 HAL stub implementation.
//!
//! This module provides the minimal HAL exports needed for the kernel
//! crate to compile for riscv64. Real implementations are deferred to
//! their respective Phase 19 sub-tasks.

use core::sync::atomic::Ordering;

use crate::fork::free_fork_tables;
use crate::pte;

/// Initialize RISC-V64 architecture subsystem (SBI, PLIC, CLINT, etc.).
pub fn init() {
    crate::init();
}

// Re-export arch-specific types for kernel use.
pub use crate::frame::TrapFrame;
pub use crate::mcontext::Mcontext;

/// Write a single byte to the SBI debug console.
pub fn serial_write_byte(byte: u8) {
    crate::sbi::console_putchar(byte);
}

/// Read a byte from the 16550 UART (blocking).
///
/// The register address comes from [`crate::uart::uart_base`], which is raw before paging is on and
/// through the physmap after, so this works at either point (`.notes/physmap.md` P4).
pub fn serial_read_byte() -> u8 {
    let base = crate::uart::uart_base() as *const u8;
    unsafe {
        // Wait until data is ready (LSR bit 0 = DR).
        while (core::ptr::read_volatile(base.add(5)) & 1) == 0 {
            core::hint::spin_loop();
        }
        // Read the data byte from RBR.
        core::ptr::read_volatile(base)
    }
}

/// Non-blocking check: is a byte available from the 16550 UART?
pub fn serial_byte_available() -> bool {
    let base = crate::uart::uart_base() as *const u8;
    unsafe { (core::ptr::read_volatile(base.add(5)) & 1) != 0 }
}

/// Non-blocking poll: returns a byte if available from any console source
/// (MMIO 16550 UART first, SBI debug console as fallback).
///
/// The MMIO read is preferred: the SBI getchar is an ecall into M-mode
/// (~100s of ns per byte), and the per-byte drain loops in the input path
/// run hot during bursts. The SBI fallback covers hosts without the
/// 16550.
pub fn poll_console() -> Option<u8> {
    if serial_byte_available() {
        let base = crate::uart::uart_base() as *const u8;
        unsafe { return Some(core::ptr::read_volatile(base)) };
    }
    crate::sbi::console_getchar()
}

/// Arch-specific CPU idle hint (wfi with interrupts enabled on RISC-V).
pub fn cpu_idle() {
    unsafe {
        core::arch::asm!(
            "csrsi sstatus, 2",
            "wfi",
            "csrci sstatus, 2",
            options(nomem, nostack)
        );
    }
}

/// Stop this hart's local timer before an idle wait.
///
/// # Safety
///
/// Called on the calling hart with interrupts disabled.
pub unsafe fn stop_local_timer() {
    unsafe { crate::clint::stop_timer() };
}

/// Rearm this hart's local timer after an idle wait.
///
/// # Safety
///
/// Called on the calling hart with interrupts disabled.
pub unsafe fn rearm_local_timer() {
    unsafe { crate::clint::rearm_timer() };
}

/// Disable S-mode interrupts (SIE) and return whether they were enabled.
///
/// Pairs with `irq_restore`. U-mode traps re-enable SIE during trap
/// handling (trap_asm.rs), so a timer/UART interrupt can fire mid-syscall;
/// code that touches state shared with the interrupt handlers (ser_input,
/// the timer queue) must make its critical section atomic this way. The
/// asm deliberately omits `nomem` so it also acts as a compiler barrier:
/// the masked body cannot be moved outside the mask window.
#[inline]
pub fn irq_save() -> bool {
    let prev: usize;
    unsafe {
        core::arch::asm!(
            "csrrc {prev}, sstatus, 2",
            prev = out(reg) prev,
            options(nostack)
        );
    }
    prev & 2 != 0
}

/// Restore S-mode interrupts to the state reported by `irq_save`.
#[inline]
pub fn irq_restore(enabled: bool) {
    if enabled {
        unsafe {
            core::arch::asm!("csrsi sstatus, 2", options(nostack));
        }
    }
}

/// Enable S-mode interrupts (set `sstatus.SIE`).
///
/// Used at a documented safe point where the TLB-shootdown sender has dropped
/// the BKL and must be able to take a pending IPI while it waits for a remote
/// acknowledgement. Unlike [`irq_save`], this really sets SIE; the kernel entry
/// paths expect it masked, so callers restore that with [`arch_disable_irqs`]
/// before reacquiring the BKL.
///
/// # Safety
///
/// Ring-S only, with the trap vector installed.
pub unsafe fn arch_enable_irqs() {
    unsafe {
        core::arch::asm!("csrs sstatus, 2", options(nomem, nostack));
    }
}

/// Disable S-mode interrupts (clear `sstatus.SIE`).
///
/// Pairs with [`arch_enable_irqs`].
///
/// # Safety
///
/// Ring-S only.
pub unsafe fn arch_disable_irqs() {
    unsafe {
        core::arch::asm!("csrc sstatus, 2", options(nomem, nostack));
    }
}

pub fn read_cycles() -> u64 {
    // RISC-V has no rdtsc equivalent; the `time` CSR (read via `rdtime`)
    // is the free-running counter that the clock code uses for CPU-time
    // accounting (ms_2_cpu_time converts against cpu_freq, the CLINT
    // timebase). The privileged `cycle` CSR is not guaranteed readable in
    // S-mode, so use `rdtime` like clint::read_time does.
    let time: u64;
    unsafe {
        core::arch::asm!("rdtime {time}", time = out(reg) time, options(nomem, nostack));
    }
    time
}

pub fn halt() -> ! {
    loop {
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
    }
}

/// CPU relax hint.
#[inline]
pub fn pause() {
    core::hint::spin_loop();
}

use core::ffi::c_void;

/// Set the current process pointer for this hart.
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be null.
pub unsafe fn set_current_proc(proc: *mut c_void) {
    unsafe {
        crate::cpulocals::set_current_proc(proc as u64);
    }
}

pub fn current_proc() -> *mut c_void {
    crate::cpulocals::current_proc() as *mut c_void
}

pub struct Spinlock(core::sync::atomic::AtomicBool);

impl Spinlock {
    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicBool::new(false))
    }

    pub fn acquire(&self) {
        while self
            .0
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // RISC-V: use fence + lightweight hint
            unsafe {
                core::arch::asm!("fence", options(nomem, nostack));
            }
        }
    }

    pub fn release(&self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Default for Spinlock {
    fn default() -> Self {
        Self::new()
    }
}

/// The one big kernel lock every kernel entry contends for.
///
/// `arch_common::spinlock::Spinlock` is always a real ticket lock (it does not
/// read `CONFIG_SMP`), so the recursion depth in per-CPU storage is what keeps
/// a same-CPU interrupt from deadlocking against the lock it interrupted.
static BKL: arch_common::spinlock::Spinlock = arch_common::spinlock::Spinlock::new();

/// Acquire the big kernel lock without touching the recursion depth.
///
/// This is the raw lock; `bkl_enter`/`bkl_exit` are the balanced pair that
/// kernel entries use. A caller that drops and reacquires the lock (the `smp`
/// wait loops) must pair every `bkl_unlock` with a matching `bkl_lock` before
/// its enclosing `bkl_exit`, so the ticket count stays balanced and the depth
/// still reaches zero at the handler's single release point.
///
/// # Safety
///
/// The caller must not already hold the lock through a path that will also call
/// `bkl_enter`; interrupts must be masked so a same-CPU IRQ cannot spin for a
/// ticket this acquire has not yet been granted.
pub unsafe fn bkl_lock() {
    // SAFETY: the caller guarantees it does not already hold the ticket lock.
    unsafe {
        BKL.lock();
    }
}

/// Release the big kernel lock without touching the recursion depth.
///
/// See `bkl_lock` for the balanced drop-and-reacquire rule.
///
/// # Safety
///
/// The caller must hold the lock.
pub unsafe fn bkl_unlock() {
    // SAFETY: the caller guarantees it holds the ticket lock.
    unsafe {
        BKL.unlock();
    }
}

/// Take the big kernel lock, counting a nested entry instead of relocking.
///
/// A U-mode trap runs its handler with `sstatus.SIE=1` (`trap_asm.rs` re-enables
/// it deliberately so UART RX drains), so the depth check and the acquire are
/// bracketed with `irq_save`/`irq_restore`: a same-CPU timer tick cannot observe
/// a half-done acquire and spin for a ticket this CPU already owns.
///
/// # Safety
///
/// Must be called on this CPU and paired with exactly one `bkl_exit` (or a
/// single `bkl_release_all`) on the path back to the interrupted context.
pub unsafe fn bkl_enter() {
    let saved = irq_save();
    let depth = crate::cpulocals::bkl_depth();
    if depth == 0 {
        // SAFETY: this is the outermost entry on this CPU, so the lock is not
        // already held by this CPU; interrupts are masked per the bracket.
        unsafe {
            bkl_lock();
        }
    }
    // SAFETY: called on this CPU with interrupts masked, so no nested entry can
    // change the depth concurrently.
    unsafe {
        crate::cpulocals::set_bkl_depth(depth + 1);
    }
    irq_restore(saved);
}

/// Leave the big kernel lock, releasing it when the outermost entry exits.
///
/// Interrupts stay masked across the depth decrement, and the unlock happens
/// before `irq_restore` re-enables them: a same-CPU tick must not be able to
/// re-enter the lock until the outermost level has released it.
///
/// # Safety
///
/// Must be paired with a preceding `bkl_enter` on this CPU.
pub unsafe fn bkl_exit() {
    let saved = irq_save();
    let depth = crate::cpulocals::bkl_depth();
    debug_assert!(depth > 0, "bkl_exit without a matching bkl_enter");
    let depth = depth - 1;
    // SAFETY: called on this CPU with interrupts masked, so no nested entry can
    // change the depth concurrently.
    unsafe {
        crate::cpulocals::set_bkl_depth(depth);
    }
    if depth == 0 {
        // SAFETY: the outermost `bkl_enter` on this CPU took the lock, so this
        // CPU holds it now.
        unsafe {
            bkl_unlock();
        }
    }
    irq_restore(saved);
}

/// Drop the whole recursion depth and release the lock once.
///
/// Used by a path that abandons the kernel stack without unwinding its nested
/// entries. On riscv64 the trap epilogue returns to whichever frame the handler
/// left in place, so a handler that resumes a user process drops all levels here
/// instead of running the matching `bkl_exit` calls.
///
/// # Safety
///
/// Must be called on this CPU, on a path that will not also run the matching
/// `bkl_exit` calls.
pub unsafe fn bkl_release_all() {
    let saved = irq_save();
    if crate::cpulocals::bkl_depth() != 0 {
        // SAFETY: called on this CPU with interrupts masked.
        unsafe {
            crate::cpulocals::set_bkl_depth(0);
        }
        // SAFETY: a non-zero depth means this CPU holds the lock.
        unsafe {
            bkl_unlock();
        }
    }
    irq_restore(saved);
}

// The `p_reg` layout the helpers below address, in bytes:
//
//   [0..8)     sepc (x0's slot — x0 is never a GPR, so it is free)
//   [8..248)   x1..x30, one register per 8 bytes
//   [248..256) sstatus (x31's slot)
//
// x31 (`t6`) has no slot here: it need not survive a trap (`switch_to_user` uses the
// register for its own purposes, and the psABI lets a syscall clobber a
// caller-saved temp), so the kernel keeps it in `Proc::p_t6`. The *trap frame* is a
// different layout — x0..x31 at 0..248 with sepc@256, sstatus@264, scause@272 — and
// `kernel-boot/src/riscv64.rs`'s post-syscall hook translates between the two. See
// `KNOWN_ISSUES.md` `[riscv]` 5 before changing an offset here.

/// Read a u64 field from a trap frame at the given byte offset.
///
/// # Safety
///
/// `frame` must be a valid trap frame; `offset` must be in bounds.
pub unsafe fn read_frame_field(frame: &[u8; 256], offset: usize) -> u64 {
    u64::from_ne_bytes(frame[offset..offset + 8].try_into().unwrap())
}

/// Write a u64 field to a trap frame at the given byte offset.
///
/// # Safety
///
/// `frame` must be a valid trap frame; `offset` must be in bounds.
pub unsafe fn write_frame_field(frame: &mut [u8; 256], offset: usize, val: u64) {
    frame[offset..offset + 8].copy_from_slice(&val.to_ne_bytes());
}

/// Set up register frame for a new process via exec(2).
/// Writes entry point (sepc), stack pointer (sp), argc (a0),
/// argv (a1), and sstatus.
///
/// `main_hdr` is the main program's ELF header page VA for a `PT_INTERP`
/// exec and 0 otherwise. It travels in `a2`; no loader is built for this
/// arch yet, so nothing consumes it, but writing it keeps the register the
/// loader will read defined by the exec rather than by the replaced image.
///
/// # Safety
///
/// `frame` must be a valid, writable `[u8; 256]` trap frame.
pub unsafe fn exec_init_regs(
    frame: &mut [u8; 256],
    entry: u64,
    sp: u64,
    argc: u64,
    argv: u64,
    main_hdr: u64,
) {
    unsafe {
        write_frame_field(frame, 0, entry); // sepc in x0 slot
        write_frame_field(frame, 16, sp); // sp (x2)
        write_frame_field(frame, 80, argc); // a0 (x10)
        write_frame_field(frame, 88, argv); // a1 (x11)
        write_frame_field(frame, 96, main_hdr); // a2 (x12) = loader's second argument
        // `PSL_USERSET`, like the other entry paths: an `exec`ed process differs
        // from a spawned one only in what its registers hold, and the FP unit has
        // to be enabled for both (that constant's comment has the illegal
        // instruction a wrong value here produced).
        write_frame_field(frame, 248, crate::psl::PSL_USERSET);
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    }
}

/// Read a syscall argument from the trap frame.
///
/// # Safety
///
/// `frame` must be a valid trap frame captured from a syscall entry.
pub unsafe fn read_syscall_arg(frame: &[u8; 256], i: usize) -> u64 {
    // RISC-V syscall convention: a0-a5 for args 0-5
    // a0 = x10 at offset 80, a1 = x11 at offset 88, etc.
    let offset = match i {
        0 => 80,  // a0 (x10)
        1 => 88,  // a1 (x11)
        2 => 96,  // a2 (x12)
        3 => 104, // a3 (x13)
        4 => 112, // a4 (x14)
        5 => 120, // a5 (x15)
        _ => 0,
    };
    unsafe { read_frame_field(frame, offset) }
}

/// Write a syscall return value into the trap frame.
///
/// # Safety
///
/// `frame` must be a valid trap frame.
pub unsafe fn write_retval(frame: &mut [u8; 256], val: u64) {
    // RISC-V: return value in a0 (x10 at offset 80)
    unsafe { write_frame_field(frame, 80, val) }
}

/// Read the syscall number from the trap frame.
///
/// # Safety
///
/// `frame` must be a valid trap frame captured from a syscall entry.
pub unsafe fn read_syscall_nr(frame: &[u8; 256]) -> u64 {
    // RISC-V: syscall number in a7 (x17 at offset 136)
    unsafe { read_frame_field(frame, 136) }
}

/// Read the faulting instruction pointer (sepc) from the trap frame.
///
/// # Safety
///
/// `frame` must be a valid trap frame.
pub unsafe fn read_frame_ip(frame: &[u8; 256]) -> u64 {
    // RISC-V: sepc stored at offset 0 (x0 slot, never loaded as GPR)
    unsafe { read_frame_field(frame, 0) }
}

/// Write the faulting instruction pointer into the trap frame.
///
/// # Safety
///
/// `frame` must be a valid, writable trap frame.
pub unsafe fn write_frame_ip(frame: &mut [u8; 256], ip: u64) {
    // RISC-V: sepc stored at offset 0 (x0's slot, never loaded as a GPR),
    // mirroring `read_frame_ip`, `exec_init_regs` and `arch_proc_init`.
    unsafe { write_frame_field(frame, 0, ip) }
}

/// Set initial register values in a trap frame for a new process.
///
/// # Safety
///
/// `frame` must be a valid, writable trap frame.
pub unsafe fn set_initial_regs(frame: &mut [u8; 256], entry: u64, sp: u64, arg: u64) {
    // RISC-V: set up initial register state for new process.
    // sepc = entry (stored at offset 0 = x0 slot, never loaded as GPR)
    // sp = stack pointer (x2 at offset 16)
    // a0 = arg (x10 at offset 80): the spawned-thread entry (thread_start)
    //     receives its ThreadInit box pointer here. Exec/boot entries read
    //     argc/argv from the stack and ignore a0.
    // sstatus = PSL_USERSET (SIE=0, SPIE=1, SPP=0, FP unit enabled)
    // SIE=0 is CRITICAL: prevents supervisor interrupts from firing between
    // `csrw sstatus` and `sret` in switch_to_user.
    unsafe {
        write_frame_field(frame, 0, entry); // sepc in x0 slot
        write_frame_field(frame, 16, sp); // sp (x2 at offset 16)
        write_frame_field(frame, 80, arg); // a0 (x10) = arg
        write_frame_field(frame, 248, crate::psl::PSL_USERSET);
    }
}

/// Copy a trap frame from `src` to `dst`.
///
/// # Safety
///
/// Both `dst` and `src` must point to valid, non-overlapping trap frames.
pub unsafe fn copy_frame(dst: &mut [u8; 256], src: &[u8; 256]) {
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr(), 256);
    }
}

pub fn frame_default() -> [u8; 256] {
    [0u8; 256]
}

// Signal-delivery sigframe.
//
// RISC-V layout (296 bytes, arch_common::consts::sigframe):
//   [0..256)   saved p_reg (sepc@0, ra@8, sp@16, a0@80, sstatus@248)
//   [256..272) signal mask to restore on sigreturn
//   [272..276) signal number
//   [280..288) frame base (scp, for the trampoline)
//   [288..296) SC_MAGIC
// The kernel points sepc at the handler, sp at the frame, a0 at the signal
// number, and ra at the trampoline; the handler's `ret` jumps to it with sp
// still at the frame.

/// Size of the signal frame on the target's stack.
pub const fn sigframe_size() -> usize {
    arch_common::consts::sigframe::SIZE
}

/// Compute the frame address below a saved stack pointer (16-aligned).
pub const fn sigframe_addr(old_sp: u64) -> u64 {
    (old_sp - arch_common::consts::sigframe::SIZE as u64) & !0xF
}

/// Read the user stack pointer (sp, x2@16) from a saved frame.
///
/// # Safety
///
/// `frame` must contain valid saved register state.
pub unsafe fn read_frame_sp(frame: &[u8; 256]) -> u64 {
    unsafe { read_frame_field(frame, 16) }
}

/// Build a signal frame in `dst` from the saved registers.
///
/// # Safety
///
/// `dst` must be `sigframe_size()` bytes; `saved` must be valid register
/// state; `mask` must be 16 bytes.
pub unsafe fn build_sigframe(
    dst: &mut [u8],
    saved: &[u8; 256],
    signo: u32,
    mask: &[u8; 16],
    _trampoline: u64,
    frame_addr: u64,
) {
    use arch_common::consts::sigframe as sf;
    dst[sf::REGS_OFF..sf::REGS_OFF + 256].copy_from_slice(saved);
    dst[sf::MASK_OFF..sf::MASK_OFF + 16].copy_from_slice(mask);
    dst[sf::SIGNAL_OFF..sf::SIGNAL_OFF + 4].copy_from_slice(&signo.to_ne_bytes());
    dst[sf::SC_P_OFF..sf::SC_P_OFF + 8].copy_from_slice(&frame_addr.to_ne_bytes());
    dst[sf::MAGIC_OFF..sf::MAGIC_OFF + 8]
        .copy_from_slice(&arch_common::consts::SC_MAGIC.to_ne_bytes());
}

/// Point a saved frame at the signal handler: sepc = handler, sp = frame,
/// a0 = signo, ra = trampoline.
///
/// # Safety
///
/// `p_reg` must point to valid saved register state.
pub unsafe fn sigframe_set_entry(
    p_reg: &mut [u8; 256],
    handler: u64,
    frame: u64,
    signo: u32,
    trampoline: u64,
) {
    unsafe {
        write_frame_field(p_reg, 0, handler); // sepc
        write_frame_field(p_reg, 16, frame); // sp
        write_frame_field(p_reg, 8, trampoline); // ra — handler returns to it
        write_frame_field(p_reg, 80, signo as u64); // a0 = signo
    }
}

/// Restore a saved frame's registers from a signal frame on sigreturn.
///
/// # Safety
///
/// `frame` must be a valid signal frame (`sigframe_size()` bytes).
pub unsafe fn sigframe_restore(p_reg: &mut [u8; 256], frame: &[u8]) {
    use arch_common::consts::sigframe as sf;
    p_reg.copy_from_slice(&frame[sf::REGS_OFF..sf::REGS_OFF + 256]);
}

/// Initialize architecture-specific process state in the trap frame.
///
/// Called from `do_exec_handler` (PM exec path) to set up a new process's
/// initial register state before its first schedule.  On RISC-V, sets:
/// - sepc (offset 0) = entry point
/// - sp   (offset 16) = stack pointer
/// - sstatus (offset 248) = SPIE | FS_INITIAL (user mode, interrupts on)
///
/// # Safety
///
/// `frame` must be a valid, writable p_reg buffer (256 bytes).
pub unsafe fn arch_proc_init(
    frame: &mut [u8; 256],
    entry: u64,
    stack: u64,
    _name: &[u8],
    _ps_str: u64,
) {
    // Clear the entire frame for a clean start.
    frame.fill(0);
    unsafe {
        write_frame_field(frame, 0, entry); // sepc = entry point
        write_frame_field(frame, 16, stack); // sp = user stack
        write_frame_field(frame, 248, crate::psl::PSL_USERSET);
        // sstatus: SIE=0, SPIE=1, SPP=0, FP unit enabled
    }
}

/// Convert a trap frame to a machine context (for signal handling).
///
/// The layout knowledge — and its tests — live in `crate::mcontext`, which is
/// compiled for the host; `hal` is target-gated, so anything tested here would never
/// run.
///
/// # Safety
///
/// `frame` must be a valid trap frame.
pub unsafe fn trapframe_to_mcontext(frame: &[u8; 256]) -> crate::mcontext::Mcontext {
    crate::mcontext::Mcontext::from_frame(frame)
}

/// Restore a trap frame from a machine context.
///
/// # Safety
///
/// `frame` must be a valid, writable trap frame.
pub unsafe fn mcontext_to_trapframe(frame: &mut [u8; 256], mc: &crate::mcontext::Mcontext) {
    mc.write_into_frame(frame);
}

pub const PAGE_SIZE: u64 = 4096;
pub const PAGE_SHIFT: u64 = 12;

/// ELF machine identifier for this architecture (e_machine field).
pub const ELF_MACHINE: u16 = 243; // EM_RISCV
/// Size of FPU save area.
pub const FPU_STATE_SIZE: usize = 256;

/// Page table entry type (RISC-V SV39: 8-byte PTE with 3-level paging).
pub type PtEntry = u64;

/// Number of page table levels (RISC-V SV39: 3-level: PUD→PMD→PT).
pub const fn pt_levels() -> u32 {
    3
}

/// Extract the page table index at a given level.
/// Level 0 = PT (offset 12), level 1 = PMD (offset 21),
/// level 2 = PUD (offset 30).
pub const fn pt_index(va: u64, level: u32) -> usize {
    ((va >> (12 + level * 9)) & 0x1FF) as usize
}

/// PTE flag: present / valid bit.
pub const fn pte_present() -> u64 {
    pte::PTE_V
}
/// PTE flag: writable (RISC-V: requires both R+W for writable).
pub const fn pte_writable() -> u64 {
    pte::PTE_W
}
/// Whether a leaf PTE is writable.
pub const fn pte_is_writable(pte: u64) -> bool {
    (pte & pte::PTE_W) != 0
}
/// Set a leaf PTE writable.
pub const fn pte_set_writable(pte: u64) -> u64 {
    pte | pte::PTE_W
}
/// Replace the physical address of a leaf PTE, keeping every flag bit. The PPN
/// field holds the address shifted right by 12, so this is not a mask of the
/// address itself.
pub const fn pte_set_frame(pte: u64, pa: u64) -> u64 {
    (pte & !pte::PTE_PPN_MASK) | ((pa >> 2) & pte::PTE_PPN_MASK)
}
/// Whether a leaf PTE is user-accessible.
pub const fn pte_is_user(pte: u64) -> bool {
    (pte & pte::PTE_U) != 0
}
/// PTE flag: user-accessible.
pub const fn pte_user() -> u64 {
    pte::PTE_U
}
/// PTE flag: large page indicator (SV39: any R/W/X set at non-leaf level).
pub const fn pte_large_page() -> u64 {
    pte::PTE_R | pte::PTE_W | pte::PTE_X
}
/// PTE flag: global page.
pub const fn pte_global() -> u64 {
    pte::PTE_G
}
/// Physical address page mask (bits 10-53, 44-bit PPN).
pub const fn pte_frame_mask() -> u64 {
    pte::PTE_PPN_MASK
}
/// Lower PTE flags mask (bits 0-9, 10-bit flags).
pub const fn pte_flags_mask() -> u64 {
    pte::PTE_FLAGS_MASK
}

/// Validate a physical address is within the identity-mapped range.
pub const fn pte_is_valid_phys(phys: u64) -> bool {
    phys < 0x8_0000_0000
}

/// Flags for a non-leaf (branch) page table entry.
pub const fn pte_nonleaf_flags() -> u64 {
    pte_present()
}

/// Fixed leaf flags for `map_page` (PG_P and the caller's R/W/X/U bits are
/// added on top). SV39 requires a leaf to be readable: a PTE with R=W=X=0
/// is a page-table pointer, so a "read-only" user page must still set R
/// (exec-on-fetch of text/rodata would otherwise walk past the leaf and
/// fault on every access).
pub const fn pte_leaf_flags() -> u64 {
    pte::PTE_R
}

/// Extract permission flags from a huge-page PTE when splitting into
/// sub-entries. RISC-V preserves all flags except the frame mask.
pub const fn pte_split_flags(source_pte: u64, _next_level: u32) -> u64 {
    (source_pte & pte_flags_mask()) & !pte_frame_mask()
}

/// Mask of flags to exclude when extracting attributes from a PDE
/// being split into 4KB entries (pt_mapkernel path).
pub const fn pte_pd_split_exclude_mask() -> u64 {
    pte_frame_mask() | pte_global()
}

/// Mask of flags to clear on the replacement PDE after splitting
/// (pt_mapkernel path). On RISC-V, only G must be cleared.
pub const fn pte_pd_split_clear_mask() -> u64 {
    pte_global()
}

/// Complete set of PTE flags for a user code/data page (exec mapping).
pub const fn pte_user_flags() -> u64 {
    pte::PTE_V | pte::PTE_R | pte::PTE_W | pte::PTE_X | pte::PTE_U | pte::PTE_A | pte::PTE_D
}

/// Build a page table entry from a physical address and flags.
///
/// RISC-V SV39: PTE stores PPN = pa >> 12 at bits [53:10],
/// NOT the raw physical address (unlike x86_64 where PA is stored directly).
/// This function correctly encodes the PPN for SV39.
pub const fn build_pte(pa: u64, flags: u64) -> u64 {
    // PPN = pa >> 12, stored at PTE bits [53:10]: (PPN << 10) = (pa >> 2)
    // Mask off low 10 bits (flags) and keep just PPN field:
    ((pa >> 2) & pte::PTE_PPN_MASK) | (flags & pte::PTE_FLAGS_MASK)
}

/// Extract physical address from a PTE (reverse of build_pte).
/// On RISC-V, PTE stores PPN = pa >> 12 at bits [53:10], so the physical
/// address is ((pte & PPN_MASK) >> 10) << 12 = (pte & PPN_MASK) << 2.
pub const fn pte_to_phys(pte: u64) -> u64 {
    ((pte & pte::PTE_PPN_MASK) >> 10) << 12
}

/// Decide whether a user leaf PTE at `va` maps a frame owned by the process.
///
/// RISC-V boot processes map an identity guard region below the user stack
/// (phys == va, PTE_U set); those shared frames must never be freed when a
/// process exits. Real per-process allocations always map at a phys != va.
pub const fn pte_user_owned(pte: u64, va: u64) -> bool {
    let user_present = pte_present() | pte_user();
    (pte & user_present) == user_present && pte_to_phys(pte) != va
}

/// Kernel load virtual address (RISC-V: linked at 0x80200000).
pub const fn kern_vaddr() -> u64 {
    0x80200000
}

/// User stack base virtual address, just below the RAM start so the stack gets
/// maximum space below it while staying inside the low 1 GiB — the user window
/// the kernel's identity map does not cover (`.notes/physmap.md` P4).
pub const fn user_stack_base() -> u64 {
    0x3FC0_0000u64
}

/// User stack size in bytes.
pub const fn user_stack_size() -> usize {
    // 1MB: server binaries allocate large stack frames (e.g. pfs_main's
    // inlined init uses ~340KB) that underflow a 64KB stack. Give every
    // process a stack large enough for the biggest frame — same rationale
    // as the AArch64 HAL.
    0x100_000
}

/// Base of the userland brk heap: a 1 MiB window pre-mapped at exec,
/// grown upward through VM's brk. The heap sits below the anonymous-mmap
/// base so heap growth (up) and mmap regions (up from the mmap base)
/// cannot overlap.
pub const fn user_heap_base() -> u64 {
    0x2000_0000u64
}

/// Exclusive upper bound for brk growth (the anonymous-mmap base).
pub const fn user_heap_limit() -> u64 {
    0x3000_0000
}

/// User-space scheduling priority for boot processes.
pub const fn user_priority() -> i8 {
    arch_common::com::USER_PRIORITY as i8
}

/// User-space scheduling quantum for boot processes in ms.
pub const fn user_quantum_ms() -> u32 {
    50
}

/// Initial per-process CPU-time budget in timer cycles.
pub const fn user_quantum_cycles() -> u64 {
    50_000_000
}

/// Base of the anonymous-mmap search range, at the top of the brk heap so
/// heap growth and mmap never collide, and inside the low 1 GiB the user
/// window occupies.
pub const fn mmap_base() -> u64 {
    0x3000_0000
}

/// Base of VM's temporary self-mapping range.
///
/// The generic "just below the arch user top" spot would land on the mmap base
/// now that the user window is only the low 1 GiB, so VM's scratch lives in the
/// free gap between the exec image and the brk heap instead.
pub const fn vm_scratch_base() -> u64 {
    0x1000_0000
}

pub const MAP_PRESENT: u64 = pte::PTE_V;
pub const MAP_READ: u64 = pte::PTE_R;
// SV39 requires W to imply R: a leaf with W=1,R=0 is reserved and faults
// on access, so the VM-facing "writable" flag carries both bits.
pub const MAP_WRITE: u64 = pte::PTE_R | pte::PTE_W;
pub const MAP_USER: u64 = pte::PTE_U;
pub const MAP_EXEC: u64 = pte::PTE_X; // SV39: executable pages must set X
pub const MAP_NX: u64 = 0; // RISC-V: NX is absence of X bit
/// Top of the user-accessible VA range.
///
/// SV39 itself allows user space up to 2^38 (bit 38 must be clear in U-mode), but
/// the port confines the whole user layout — exec image, DSOs, loader, scratch,
/// heap, mmap and stack — to the low 1 GiB. The kernel's identity map starts at
/// the RAM base (`0x8000_0000`), so a ceiling below it is what makes a fault at a
/// kernel-range VA fatal instead of something the user-fault gate tries to
/// resolve (`.notes/physmap.md` P4). The highest thing that must fit is the loader at
/// `0x0400_0000`, and the stack sits just below the ceiling at `0x3FC0_0000`.
///
/// The previous value was SV39's own user limit (`0x40_0000_0000`); that is the
/// ISA's ceiling, not the port's window.
pub const MAX_USER_ADDRESS: u64 = 0x4000_0000;

/// Base of the kernel's physmap: the window through which a *physical*
/// address is reached as a pointer (`.notes/physmap.md`).
///
/// This kernel runs on the calling process's page tables, so any virtual
/// address it uses for physical memory is one a user window could also be
/// given. The physmap is the mapping that makes that impossible: it sits at
/// the sign-extended top of SV39, above [`MAX_USER_ADDRESS`], and nothing
/// else is mapped there. `KNOWN_ISSUES.md` item 38 is what happens without
/// it — a kernel read of a physical frame landing inside the sender's own
/// image and returning zeros.
///
/// SV39's top half is 256 GiB starting at this address, so a 32 GiB window
/// fits in the root table's entries 256..288 with no table of its own.
pub const fn physmap_base() -> u64 {
    0xFFFF_FFC0_0000_0000
}

/// Top of the kernel's identity map, which is also the port's physical-RAM
/// ceiling: the boot table and every per-process table carry the RAM window's
/// 1 GiB blocks, and the first virtual address the identity map does **not**
/// answer for is 32 GiB.
pub const fn identity_map_top() -> u64 {
    0x8_0000_0000
}

/// Bytes of physical address space the physmap covers, from physical 0.
///
/// The same 0..32 GiB span the identity map covers, so every frame and
/// device BAR the kernel can name is reachable through it — including the
/// devices below the RAM base, which the identity map deliberately does not
/// cover any more: the PLIC at `0x0C00_0000`, the UART at `0x1000_0000` and the
/// sifive test finisher at `0x10_0000`.
pub const fn physmap_size() -> u64 {
    0x8_0000_0000
}

/// The virtual address of physical address `pa`.
///
/// This, and [`virt_to_phys`], are the port's only `phys`↔`virt`
/// conversion. Dereferencing the result of `pte_to_phys` directly is item
/// 38's bug.
pub const fn phys_to_virt(pa: u64) -> u64 {
    physmap_base() + pa
}

/// The physical address a physmap virtual address refers to.
pub const fn virt_to_phys(va: u64) -> u64 {
    va - physmap_base()
}

/// Whether `pa` is inside the window [`physmap_base`] maps.
pub const fn physmap_covers(pa: u64) -> bool {
    pa < physmap_size()
}

/// The physmap must be somewhere no user mapping can reach, or it is not a
/// physmap. Everything else here follows from that: the span is whole 1 GiB
/// blocks because that is how it is mapped, the base is SV39's top-half
/// boundary so the window is canonical, and it must not wrap.
const _: () = assert!(
    physmap_base() > MAX_USER_ADDRESS,
    "the physmap must be above every user address"
);
const _: () = assert!(
    physmap_base() >= 0xFFFF_FFC0_0000_0000,
    "the physmap must be in SV39's sign-extended top half"
);
const _: () = assert!(
    physmap_base().is_multiple_of(1 << 30) && physmap_size().is_multiple_of(1 << 30),
    "the physmap is mapped in 1 GiB blocks"
);
const _: () = assert!(
    physmap_base() + physmap_size() > physmap_base(),
    "the physmap must not wrap the address space"
);

// The user layout is confined to the low 1 GiB and the kernel's identity map starts above it — the
// whole point of the shrink (`.notes/physmap.md` P4). These are compile-time pins, and they are checked by
// `cargo check --target riscv64gc-unknown-minix` (part of `just check`): this module is riscv-only,
// so a host `cargo test` never compiles it and a `#[test]` here would never run.
const _: () = assert!(
    MAX_USER_ADDRESS <= identity_map_top(),
    "the identity map must not cover the user window"
);
const _: () = assert!(0x0100_0000 < MAX_USER_ADDRESS, "the exec image base");
const _: () = assert!(0x0400_0000 < MAX_USER_ADDRESS, "the loader base");
const _: () = assert!(vm_scratch_base() < user_heap_base(), "scratch is below the heap");
const _: () = assert!(user_heap_base() < MAX_USER_ADDRESS, "the heap base");
const _: () = assert!(user_heap_limit() <= MAX_USER_ADDRESS, "the heap limit");
const _: () = assert!(mmap_base() < MAX_USER_ADDRESS, "the mmap base");
const _: () = assert!(user_stack_base() < MAX_USER_ADDRESS, "the stack base");
const _: () = assert!(
    user_stack_base() + user_stack_size() as u64 <= MAX_USER_ADDRESS,
    "the stack top"
);

pub fn boot_cr3() -> u64 {
    crate::BOOT_CR3.load(core::sync::atomic::Ordering::Relaxed)
}

/// Write the SATP register (RISC-V equivalent of x86 CR3).
///
/// # Safety
///
/// `cr3` must point to a valid, page-aligned root page table.
pub unsafe fn write_cr3(cr3: u64) {
    // Write SATP CSR
    // SV39 mode = 8 (bits 60-63), ASID = 0 (bits 44-59), PPN = bits 0-43
    // cr3 is the physical page number (PPN) of the root page table
    let satp = (8u64 << 60) | (cr3 >> 12); // MODE=SV39, PPN=cr3>>12
    unsafe {
        // SAFETY: `nomem` is intentionally omitted — the csrw satp
        // invalidates cached translations, so memory accesses must not
        // be reordered across this instruction.
        core::arch::asm!("csrw satp, {satp}", satp = in(reg) satp, options(nostack));
    }
    // Flush TLB after SATP write
    unsafe {
        // SAFETY: `nomem` omitted — sfence.vma is a TLB invalidation
        // barrier.  Memory accesses must not cross it.
        core::arch::asm!("sfence.vma", options(nostack));
    }
}

/// Read the SATP register (RISC-V equivalent of x86 CR3).
///
/// Actually reads the current SATP CSR value, NOT boot_cr3().
/// Converts the SATP PPN field back to a physical address
/// (matching the format expected by write_cr3 and p_seg.p_cr3).
/// This is critical for delivermsg() and other kernel functions
/// that need to save/restore the current page table.
///
/// # Safety
///
/// No special safety requirements; the SATP CSR is always readable.
pub unsafe fn read_cr3() -> u64 {
    let satp: u64;
    unsafe {
        core::arch::asm!("csrr {}, satp", out(reg) satp, options(nomem, nostack));
    }
    // SATP format: MODE (bits 60-63) | ASID (bits 44-59) | PPN (bits 0-43)
    // PPN is the page number (4KB pages). Convert back to physical address
    // by shifting left by PAGE_SHIFT (12), matching the format write_cr3
    // expects (physical address of root page table).
    let ppn = satp & 0x00000FFFFFFFFFFF;
    ppn << 12
}

/// Flush the TLB for a single virtual address.
///
/// # Safety
///
/// Must be called after modifying a page table entry.
pub unsafe fn tlb_flush_page(_va: u64) {
    // RISC-V sfence.vma with a single address
    unsafe {
        core::arch::asm!("sfence.vma", options(nomem, nostack));
    }
}

/// Error returned when a page is not mapped.
#[derive(Debug, Clone, Copy)]
pub struct PageNotMapped;

impl core::fmt::Display for PageNotMapped {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "page not mapped")
    }
}

/// Clear the write bit in a leaf PTE (not yet implemented on RISC-V).
///
/// # Safety
///
/// `cr3` must point to a valid page table.
pub unsafe fn clear_rw(_cr3: u64, _va: u64) -> Result<(), PageNotMapped> {
    Err(PageNotMapped)
}

/// Read the page fault address (RISC-V: stval CSR).
///
/// # Safety
///
/// Must be called from a page fault handler context.
pub unsafe fn read_fault_addr() -> u64 {
    let addr: u64;
    unsafe {
        core::arch::asm!("csrr {}, stval", out(reg) addr, options(nomem, nostack));
    }
    addr
}

/// Read the current frame pointer (RISC-V: s0 register).
pub fn read_frame_pointer() -> u64 {
    let fp: u64;
    unsafe {
        core::arch::asm!("addi {}, s0, 0", out(reg) fp, options(nomem, nostack));
    }
    fp
}

/// Return the raw `mhartid` CSR.
///
/// `mhartid` is an M-mode CSR. In S-mode this read either traps or is emulated
/// by the machine-mode firmware, so the value is the hardware hart id, not the
/// logical CPU index, and it must stay off the identity path:
/// [`current_cpu_index`](crate::cpulocals::current_cpu_index) derives the
/// logical id from the current stack pointer, which works per hart once
/// `publish_identity` has run.
pub fn cpu_id() -> u32 {
    let hartid: u64;
    unsafe {
        core::arch::asm!("csrr {}, mhartid", out(reg) hartid, options(nomem, nostack));
    }
    hartid as u32
}

/// Allocate a physical page.
///
/// # Safety
///
/// Must be called after the physical memory allocator has been initialized.
pub unsafe fn alloc_phys_page() -> Option<u64> {
    crate::alloc::alloc_phys_page()
}

/// Allocate `count` contiguous physical pages (bottom-up).
pub unsafe fn alloc_phys_contig(count: usize) -> Option<u64> {
    crate::alloc::alloc_phys_contig(count)
}

/// Free `count` contiguous physical pages starting at `addr`.
///
/// # Safety
///
/// Must be called after the physical memory allocator is initialized.
/// `addr` must have been previously allocated via `alloc_phys_contig`.
pub unsafe fn free_phys_contig(addr: u64, count: usize) {
    unsafe { crate::alloc::free_phys_contig(addr, count) }
}

/// Base of the physical allocator's window.
pub fn phys_alloc_base() -> u64 {
    crate::alloc::alloc_start()
}

/// Size (bytes) of the physical allocator's usable window.
pub fn phys_alloc_usable_size() -> u64 {
    crate::alloc::alloc_end() - crate::alloc::alloc_start()
}

/// Number of free physical pages (diagnostics).
pub fn phys_free_pages() -> usize {
    crate::alloc::phys_free_pages()
}

/// Whether port I/O is available on this architecture.
pub const fn has_port_io() -> bool {
    false
}

/// Whether fork(2) needs explicit RECEIVING/REPLY_PEND clearing on the child.
pub const fn fork_needs_child_flag_clear() -> bool {
    true
}

/// Read a byte from an I/O port (unimplemented on RISC-V).
pub unsafe fn inb(_port: u16) -> u8 {
    0
}
/// Write a byte to an I/O port (unimplemented on RISC-V).
pub unsafe fn outb(_port: u16, _val: u8) {}
/// Read a word from an I/O port (unimplemented on RISC-V).
pub unsafe fn inw(_port: u16) -> u16 {
    0
}
/// Write a word to an I/O port (unimplemented on RISC-V).
pub unsafe fn outw(_port: u16, _val: u16) {}
/// Read a long from an I/O port (unimplemented on RISC-V).
pub unsafe fn inl(_port: u16) -> u32 {
    0
}
/// Write a long to an I/O port (unimplemented on RISC-V).
pub unsafe fn outl(_port: u16, _val: u32) {}
/// String input from I/O port (byte) to physical buffer (unimplemented on RISC-V).
pub unsafe fn phys_insb(_port: u16, _buf: u64, _count: usize) {}
/// String output to I/O port (byte) from physical buffer (unimplemented on RISC-V).
pub unsafe fn phys_outsb(_port: u16, _buf: u64, _count: usize) {}
/// String input from I/O port (word) to physical buffer (unimplemented on RISC-V).
pub unsafe fn phys_insw(_port: u16, _buf: u64, _count: usize) {}
/// String output to I/O port (word) from physical buffer (unimplemented on RISC-V).
pub unsafe fn phys_outsw(_port: u16, _buf: u64, _count: usize) {}

/// PCI configuration address port (unused on RISC-V).
pub const PCI_ADDR_PORT: u16 = 0xCF8;
/// PCI configuration data port (unused on RISC-V).
pub const PCI_DATA_PORT: u16 = 0xCFC;
/// RTC CMOS index port (unused on RISC-V).
pub const RTC_INDEX: u16 = 0x70;

/// Build a PCI config address (same encoding on all arches).
#[inline]
pub fn pci_config_addr(bus: u8, dev: u8, func: u8, reg: u8) -> u32 {
    0x8000_0000
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | (reg as u32 & 0xFC)
}

/// Read 8 bits from PCI config space (stub — returns 0xFF on RISC-V).
///
/// # Safety
///
/// Stub: always safe to call but returns a sentinel value.
pub unsafe fn pci_cfg_read8(_bus: u8, _dev: u8, _func: u8, _reg: u8) -> u8 {
    0xFF
}

/// Read 16 bits from PCI config space (stub — returns 0xFFFF on RISC-V).
///
/// # Safety
///
/// Stub: always safe to call but returns a sentinel value.
pub unsafe fn pci_cfg_read16(_bus: u8, _dev: u8, _func: u8, _reg: u8) -> u16 {
    0xFFFF
}

/// Read 32 bits from PCI config space (stub — returns 0xFFFF_FFFF on RISC-V).
///
/// # Safety
///
/// Stub: always safe to call but returns a sentinel value.
pub unsafe fn pci_cfg_read32(_bus: u8, _dev: u8, _func: u8, _reg: u8) -> u32 {
    0xFFFF_FFFF
}

/// Write 32 bits to PCI config space (stub — no-op on RISC-V).
///
/// # Safety
///
/// Stub: always safe to call; PCI config is not accessible.
pub unsafe fn pci_cfg_write32(_bus: u8, _dev: u8, _func: u8, _reg: u8, _val: u32) {}

/// Read a CMOS register value (stub — returns 0 on RISC-V).
///
/// # Safety
///
/// Stub: always safe to call; CMOS is not accessible.
pub unsafe fn cmos_read(_reg: u8) -> u8 {
    0
}

/// Write a value to a CMOS register (stub — no-op on RISC-V).
///
/// # Safety
///
/// Stub: always safe to call; CMOS is not accessible.
pub unsafe fn cmos_write(_reg: u8, _val: u8) {}

/// Full memory fence (compiler fence on RISC-V).
///
/// # Safety
///
/// Issues a SeqCst compiler fence; sufficient for single-hart use.
pub unsafe fn mfence() {
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

/// Initialize the profiling clock (no-op on RISC-V).
pub unsafe fn init_profile_clock(_rate_code: u32, _callback: unsafe extern "C" fn()) -> i32 {
    -1
}

/// Stop the profiling clock (no-op on RISC-V).
pub fn stop_profile_clock() {}

// Stub linker symbols for builds without the kernel linker script.
// The RISC-V linker script (`minix-raw-riscv64.ld`) defines these from
// the sections. These stubs prevent unresolved symbol errors in dev/test
// builds — `not(target_os = "minix")` covers every host toolchain, not just
// Windows.
#[cfg(any(
    not(target_os = "minix"),
    all(target_os = "minix", not(target_arch = "riscv64"))
))]
#[used]
#[unsafe(no_mangle)]
pub static __bss_start: u8 = 0;
#[cfg(any(
    not(target_os = "minix"),
    all(target_os = "minix", not(target_arch = "riscv64"))
))]
#[used]
#[unsafe(no_mangle)]
pub static __bss_end: u8 = 0;

/// Return the kernel BSS start address (linker symbol `__bss_start`).
pub fn bss_start() -> u64 {
    unsafe extern "C" {
        static __bss_start: u8;
    }
    core::ptr::addr_of!(__bss_start) as u64
}

/// Return the kernel BSS end address (linker symbol `__bss_end`).
pub fn bss_end() -> u64 {
    unsafe extern "C" {
        static __bss_end: u8;
    }
    core::ptr::addr_of!(__bss_end) as u64
}

/// Kernel base virtual address (SV39: 0xFFFFFF8000000000+).
pub const KERNBASE: u64 = 0xFFFFFF8000000000u64;

/// Initialize the physical page allocator with a memory range [base, base+size).
///
/// # Safety
///
/// - `base` and `size` must describe a valid, free physical memory region.
/// - Must be called exactly once, before any allocations are made.
pub unsafe fn init_phys_alloc(base: u64, size: u64) {
    unsafe {
        crate::alloc::init_range(base, size);
    }
}

/// Initialize per-CPU local storage.
///
/// # Safety
///
/// Must be called once during early boot on the BSP hart.
pub unsafe fn init_cpulocals() {
    unsafe {
        crate::cpulocals::init_cpulocals();
    }
}

/// Maximum number of CPUs with per-CPU storage.
pub fn max_cpus() -> usize {
    crate::cpulocals::MAX_CPUS
}

/// Logical id of the calling CPU.
///
/// Comes from [`crate::cpulocals::current_cpu_index`], which maps the running
/// stack pointer to the hart's published identity, so every indexed accessor
/// below is per hart.
pub fn current_cpu_id() -> u32 {
    crate::cpulocals::current_cpu_index() as u32
}

/// Send a software interrupt to the hart whose id is `addr`.
///
/// SBI fixes the target set as `addr + bit index`, so a one-bit mask with a
/// base of `addr` targets exactly that hart. The SBI error is deliberately not
/// propagated: a hart that misses the IPI rechecks its run queue at its next
/// scheduling point, and the sender has no recovery path here.
///
/// # Safety
///
/// The caller must hold the BKL or have established the ordering that makes the
/// target's run queue visible.
pub unsafe fn arch_send_smp_schedule_ipi(addr: u32) {
    // Best-effort send; see the note above on why the SBI result is dropped.
    let _ = crate::sbi::send_ipi(1, addr as u64);
}

/// Ring the TLB-shootdown IPI on the hart whose id is `hart`.
///
/// riscv64 has a single supervisor software interrupt, so the generic
/// `smp_tlb_shootdown` posts the kernel's `IPI_TLB` bit for the target before it
/// calls this; the target's trap handler dispatches on that bit and never on
/// this raw send. The SBI error is dropped for the same reason as the schedule
/// IPI: a missed delivery is reported by the bounded acknowledgement count.
///
/// # Safety
///
/// The caller must hold the BKL (the generic `smp_tlb_shootdown` does) and the
/// target's trap vector and software-interrupt enable must be up.
pub unsafe fn arch_send_tlb_ipi(hart: u32) {
    let _ = crate::sbi::send_ipi(1, hart as u64);
}

/// Get the run queue head pointer array for the calling CPU.
pub fn sched_run_q_head() -> *mut [*mut core::ffi::c_void; 16] {
    sched_run_q_head_cpu(current_cpu_id())
}

/// Get the run queue tail pointer array for the calling CPU.
pub fn sched_run_q_tail() -> *mut [*mut core::ffi::c_void; 16] {
    sched_run_q_tail_cpu(current_cpu_id())
}

/// Number of scheduling priority queues.
pub fn sched_nr_queues() -> usize {
    16
}

/// Get the current process pointer (scheduler context).
pub fn sched_current_proc() -> *mut core::ffi::c_void {
    sched_current_proc_cpu(current_cpu_id())
}

/// Get the billable process pointer for the calling CPU.
pub fn sched_bill_proc() -> *mut core::ffi::c_void {
    sched_bill_proc_cpu(current_cpu_id())
}

/// Set the billable process pointer for the calling CPU.
///
/// # Safety
///
/// Must be called from a scheduler context where the pointer is valid.
pub unsafe fn sched_set_bill_proc(proc: *mut core::ffi::c_void) {
    unsafe {
        sched_set_bill_proc_cpu(current_cpu_id(), proc);
    }
}

/// Run-queue head array for `cpu`, or null when `cpu` is out of range.
pub fn sched_run_q_head_cpu(cpu: u32) -> *mut [*mut core::ffi::c_void; 16] {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { core::ptr::addr_of_mut!((*storage).run_q_head) }
}

/// Run-queue tail array for `cpu`, or null when `cpu` is out of range.
pub fn sched_run_q_tail_cpu(cpu: u32) -> *mut [*mut core::ffi::c_void; 16] {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { core::ptr::addr_of_mut!((*storage).run_q_tail) }
}

/// Current process of `cpu`, or null when `cpu` is out of range.
pub fn sched_current_proc_cpu(cpu: u32) -> *mut core::ffi::c_void {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { (*storage).current_proc as *mut core::ffi::c_void }
}

/// Billable process of `cpu`, or null when `cpu` is out of range.
pub fn sched_bill_proc_cpu(cpu: u32) -> *mut core::ffi::c_void {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { (*storage).bill_proc as *mut core::ffi::c_void }
}

/// Set the billable process of `cpu`; out of range is a no-op.
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be null.
pub unsafe fn sched_set_bill_proc_cpu(cpu: u32, proc: *mut core::ffi::c_void) {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return;
    }
    unsafe {
        core::ptr::write_volatile(&raw mut (*storage).bill_proc, proc as u64);
    }
}

/// Whether `cpu` is in its idle loop; false when `cpu` is out of range.
pub fn sched_cpu_is_idle(cpu: u32) -> bool {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return false;
    }
    unsafe { (*storage).cpu_is_idle.load(Ordering::Relaxed) != 0 }
}

/// Set the idle flag of `cpu`; out of range is a no-op.
///
/// # Safety
///
/// Caller must ensure no concurrent non-atomic access to the flag.
pub unsafe fn sched_set_cpu_idle(cpu: u32, idle: bool) {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return;
    }
    unsafe {
        (*storage)
            .cpu_is_idle
            .store(u32::from(idle), Ordering::Relaxed);
    }
}

/// Get the current process pointer (SMP context).
pub fn smp_proc_ptr() -> *mut core::ffi::c_void {
    crate::cpulocals::current_proc() as *mut core::ffi::c_void
}

/// Set the current process pointer (SMP context).
/// Set the current process pointer for the current hart (SMP context).
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be null.
pub unsafe fn smp_set_proc_ptr(proc: *mut core::ffi::c_void) {
    unsafe {
        crate::cpulocals::set_current_proc(proc as u64);
    }
}

/// Halt the CPU (single `wfi` instruction, no infinite loop).
pub fn hlt() {
    unsafe {
        core::arch::asm!("wfi", options(nomem, nostack));
    }
}

/// Read the timestamp counter.
pub fn read_tsc() -> u64 {
    crate::clint::read_time()
}

/// Read the per-CPU TSC context-switch timestamp.
///
/// Returns 0 on RISC-V to make context_stop a no-op for quantum
/// accounting. Preemptive scheduling is handled cooperatively
/// in the post-syscall hook.
///
/// # Safety
///
/// CPU locals must be initialized.
pub unsafe fn read_tsc_ctr_switch() -> u64 {
    unsafe { crate::cpulocals::tsc_ctr_switch() }
}

/// Write the per-CPU TSC context-switch timestamp.
///
/// # Safety
///
/// CPU locals must be initialized.
pub unsafe fn write_tsc_ctr_switch(val: u64) {
    unsafe { crate::cpulocals::set_tsc_ctr_switch(val) }
}

/// Release FPU state for a process (no-op on RISC-V).
///
/// # Safety
///
/// `_proc` must point to a valid process or be null.
pub unsafe fn release_fpu(_proc: *mut core::ffi::c_void) {}

/// Set the calling thread's thread pointer. On RISC-V the thread pointer is
/// the `tp` (x4) general register, saved/restored with the register frame;
/// the thread library sets it directly in user mode, so this is a no-op.
///
/// # Safety
///
/// No-op.
pub unsafe fn set_tls_current(_tls: u64) {}

/// Flush the entire TLB.
///
/// # Safety
///
/// Must be called after modifying page tables.
pub unsafe fn tlb_flush() {
    unsafe {
        core::arch::asm!("sfence.vma", options(nomem, nostack));
    }
}

/// Exit QEMU via the sifive_test finisher (MMIO 0x10_0000 on the virt machine).
/// 0x5555 = pass (exit code 0), 0x3333 = fail (exit code 1).
///
/// Falls back to SBI SRST shutdown if no test-exit device is present
/// (QEMU builds without the finisher treat the 0x10_0000 write as plain
/// RAM). The exit code is then lost, so callers that need pass/fail detection
/// must check the serial log for result markers.
///
/// The address is raw before paging is on and through the physmap after, like
/// every other device below the RAM base (`.notes/physmap.md` P4).
pub fn qemu_exit(code: u32) -> ! {
    unsafe {
        let val = if code == 0 { 0x5555u32 } else { 0x3333u32 };
        let addr = if boot_cr3() == 0 {
            0x10_0000
        } else {
            phys_to_virt(0x10_0000)
        };
        core::ptr::write_volatile(addr as *mut u32, val);
    }
    crate::sbi::system_reset(true)
}

/// Deep-copy user page table entries from parent to child for fork.
/// Walks SV39 3-level page tables (L2 → L1 → L0).
///
/// Every writable user leaf ends up read-only in **both** tables, sharing the
/// frame: the fork is copy-on-write, and the parent's own next store is the one
/// that has to copy too, or it reaches the child's snapshot (`KNOWN_ISSUES.md`
/// item 27). The caller flushes the TLB afterwards — writing `satp` back is not
/// a fence, so a stale writable entry can survive the switch.
/// Returns 0 on success, -12 (ENOMEM) on allocation failure.
///
/// # Safety
///
/// `parent_cr3` and `child_cr3` must point to valid page tables.
/// `child_cr3` must be a freshly-allocated zero-filled page.
pub unsafe fn vm_paging_fork(parent_cr3: u64, child_cr3: u64, _msg: &mut [u8; 64]) -> i32 {
    const V: u64 = 0x001;
    const R: u64 = 0x002;
    const W: u64 = 0x004;
    const X: u64 = 0x008;
    const U: u64 = 0x010;
    const PPN_MASK: u64 = 0x003FFFFFFFFFFC00;

    unsafe {
        let parent = phys_to_virt(parent_cr3) as *const u64;
        let child_root = phys_to_virt(child_cr3) as *mut u64;

        // Phase 1: Copy the parent's root page table (L2) to the child.
        core::ptr::copy_nonoverlapping(parent, child_root, 512);

        // Phase 2: Deep-copy all intermediate L1 and L0 page table pages.
        for l2 in 0..512 {
            let e2 = core::ptr::read(parent.add(l2));
            if e2 & V == 0 {
                continue;
            }
            let l2_leaf = (e2 & (R | W | X)) != 0;
            if !l2_leaf {
                let parent_l1_pa = pte_to_phys(e2);
                let parent_l1 = phys_to_virt(parent_l1_pa) as *const u64;
                let child_l1_pa = match alloc_phys_page() {
                    Some(p) => p,
                    None => {
                        free_fork_tables(parent, child_root);
                        return -12;
                    }
                };
                let child_l1 = phys_to_virt(child_l1_pa) as *mut u64;
                core::ptr::copy_nonoverlapping(parent_l1, child_l1, 512);
                let l2_flags = e2 & !PPN_MASK;
                core::ptr::write(child_root.add(l2), build_pte(child_l1_pa, l2_flags));

                for l1 in 0..512 {
                    let e1 = core::ptr::read(child_l1.add(l1));
                    if e1 & V == 0 {
                        continue;
                    }
                    let l1_leaf = (e1 & (R | W | X)) != 0;
                    if !l1_leaf {
                        let parent_l0_pa = pte_to_phys(e1);
                        let parent_l0 = phys_to_virt(parent_l0_pa) as *const u64;
                        let child_l0_pa = match alloc_phys_page() {
                            Some(p) => p,
                            None => {
                                free_fork_tables(parent, child_root);
                                return -12;
                            }
                        };
                        let child_l0 = phys_to_virt(child_l0_pa) as *mut u64;
                        core::ptr::copy_nonoverlapping(parent_l0, child_l0, 512);
                        let l1_flags = e1 & !PPN_MASK;
                        core::ptr::write(child_l1.add(l1), build_pte(child_l0_pa, l1_flags));
                    }
                }
            }
        }

        // Phase 3: Walk parent's page table hierarchy and deep-copy each
        // user leaf page via direct PTE writes into the child's page table.
        for l2 in 0..512 {
            let e2 = core::ptr::read(parent.add(l2));
            if e2 & V == 0 {
                continue;
            }
            let l2_leaf = (e2 & (R | W | X)) != 0;
            if l2_leaf {
                if e2 & U != 0 {
                    let src_1gb = pte_to_phys(e2);
                    let l1_pa = match alloc_phys_page() {
                        Some(p) => p,
                        None => {
                            free_fork_tables(parent, child_root);
                            return -12;
                        }
                    };
                    let l1 = phys_to_virt(l1_pa) as *mut u64;
                    let is_writable = (e2 & W) != 0;
                    for l1_idx in 0..512 {
                        let pa_2mb = src_1gb + (l1_idx as u64) * 0x200000;
                        let flags = if is_writable {
                            (e2 & !(PPN_MASK | W)) | V
                        } else {
                            e2 & !PPN_MASK
                        };
                        core::ptr::write(l1.add(l1_idx), build_pte(pa_2mb, flags));
                    }
                    let l2_branch = build_pte(l1_pa, V);
                    core::ptr::write(parent.add(l2) as *mut u64, l2_branch);
                    core::ptr::write(child_root.add(l2), l2_branch);
                } else {
                    core::ptr::write(child_root.add(l2), e2);
                }
                continue;
            }
            let parent_l1_pa = pte_to_phys(e2);
            let parent_l1 = phys_to_virt(parent_l1_pa) as *mut u64;

            for l1 in 0..512 {
                let e1 = core::ptr::read(parent_l1.add(l1));
                if e1 & V == 0 {
                    continue;
                }
                let l1_leaf = (e1 & (R | W | X)) != 0;

                if l1_leaf {
                    if e1 & U != 0 && e1 & W != 0 {
                        // COW-protect both views: the parent's write is what
                        // would otherwise reach the child's snapshot before the
                        // child copies the page (KNOWN_ISSUES item 27).
                        let cow = e1 & !W;
                        let child_l2e = core::ptr::read(child_root.add(l2));
                        let child_l1_pa = pte_to_phys(child_l2e);
                        if child_l1_pa != 0 {
                            core::ptr::write((phys_to_virt(child_l1_pa) as *mut u64).add(l1), cow);
                        }
                        core::ptr::write(parent_l1.add(l1), cow);
                    }
                    continue;
                }
                let parent_l0_pa = pte_to_phys(e1);
                let parent_l0 = phys_to_virt(parent_l0_pa) as *mut u64;

                for l0 in 0..512 {
                    let e0 = core::ptr::read(parent_l0.add(l0));
                    if e0 & V == 0 {
                        continue;
                    }
                    let pa = pte_to_phys(e0);
                    if e0 & U == 0 || e0 & W == 0 {
                        // Kernel page or already read-only: share directly.
                        let child_l2e = core::ptr::read(child_root.add(l2));
                        let child_l1_pa = pte_to_phys(child_l2e);
                        let child_l1e = core::ptr::read((phys_to_virt(child_l1_pa) as *const u64).add(l1));
                        let child_l0_pa = pte_to_phys(child_l1e);
                        let child_l0_ptr = (phys_to_virt(child_l0_pa) as *mut u64).add(l0);
                        core::ptr::write(child_l0_ptr, build_pte(pa, e0 & !PPN_MASK));
                        continue;
                    }
                    // User writable 4KB page — COW-protect both views.
                    let cow_e0 = e0 & !W;
                    let child_l2e = core::ptr::read(child_root.add(l2));
                    let child_l1_pa = pte_to_phys(child_l2e);
                    let child_l1e = core::ptr::read((phys_to_virt(child_l1_pa) as *const u64).add(l1));
                    let child_l0_pa = pte_to_phys(child_l1e);
                    let child_l0_ptr = (phys_to_virt(child_l0_pa) as *mut u64).add(l0);
                    core::ptr::write(child_l0_ptr, build_pte(pa, cow_e0 & !PPN_MASK));
                    core::ptr::write(parent_l0.add(l0), build_pte(pa, cow_e0 & !PPN_MASK));
                }
            }
        }

        // Restore kernel identity map entries in the child's page table
        // after COW splitting may have removed them.
        let boot_cr3 = crate::BOOT_CR3.load(core::sync::atomic::Ordering::Relaxed);
        if boot_cr3 != 0 {
            let boot = phys_to_virt(boot_cr3) as *const u64;
            let cr = phys_to_virt(child_cr3) as *mut u64;
            for i in 0..4 {
                let child_entry = core::ptr::read(cr.add(i));
                if child_entry & V == 0 {
                    let boot_entry = core::ptr::read(boot.add(i));
                    if boot_entry != 0 {
                        core::ptr::write(cr.add(i), boot_entry);
                    }
                }
            }
        }

        0
    }
}

/// The pointer a builder writes a physical address through, per `PhysAccess`.
fn phys_ptr(pa: u64, access: arch_common::PhysAccess) -> *mut u64 {
    match access {
        arch_common::PhysAccess::Identity => pa as *mut u64, // physmap-ok: the boot builder's
                                                             // arm, which runs before the physmap
        arch_common::PhysAccess::Physmap => phys_to_virt(pa) as *mut u64,
    }
}

/// Install the physmap into the root table at `cr3`.
///
/// SV39's root table *is* its 1 GiB level, so the window is 32 leaf entries
/// written straight into it (indices 256..288) and no page is allocated.
/// The leaves are supervisor-only, readable, writable and not executable;
/// the Accessed and Dirty bits are set so a kernel access never takes a
/// software-update fault for a mapping that is never torn down.
///
/// Returns `false` if the window does not fit the table.
///
/// # Safety
///
/// `cr3` must be the physical address of a page table the caller may write. `access` says how it
/// is reached: `PhysAccess::Identity` only for the boot tables, before the window exists, and
/// `PhysAccess::Physmap` for every caller that already has it.
pub unsafe fn install_physmap(cr3: u64, access: arch_common::PhysAccess) -> bool {
    unsafe {
        let blocks = (physmap_size() >> 30) as usize;
        let first = pt_index(physmap_base(), 2);
        if first + blocks > 512 {
            return false;
        }
        let flags = pte::PTE_V | pte::PTE_R | pte::PTE_W | pte::PTE_A | pte::PTE_D;
        let root = phys_ptr(cr3, access);
        for i in 0..blocks {
            core::ptr::write(root.add(first + i), build_pte((i as u64) << 30, flags));
        }
        true
    }
}

/// Create the initial page table root for a new process via exec(2).
/// Allocates an L2 page, copies kernel identity-map entries from the
/// boot page table, and returns the L2 physical address.
/// Returns 0 on allocation failure.
///
/// # Safety
///
/// `boot_cr3` must point to a valid boot page table.
pub unsafe fn exec_create_root(boot_cr3: u64) -> u64 {
    unsafe {
        let new_root = match alloc_phys_page() {
            Some(p) => p,
            None => return 0,
        };
        core::ptr::write_bytes(phys_to_virt(new_root) as *mut u8, 0, PAGE_SIZE as usize);
        let boot_root = phys_to_virt(boot_cr3) as *const u64;
        // Copy the identity map's RAM window (1..32 GiB, one 1 GiB block per L2
        // entry); the entries are supervisor-only, matching the boot table.
        // Entry 0 (0..1 GiB) is the user window and is deliberately not mapped
        // by the kernel (`.notes/physmap.md` P4).
        for i in 1usize..32 {
            let e = core::ptr::read(boot_root.add(i));
            core::ptr::write((phys_to_virt(new_root) as *mut u64).add(i), e);
        }
        // The physmap sits above the identity map, in entries 256..288, which the copy above
        // does not reach, so it goes in explicitly: every address space the kernel runs on must
        // have it (`.notes/physmap.md` D2).
        if !install_physmap(new_root, arch_common::PhysAccess::Physmap) {
            return 0;
        }
        new_root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spinlock_acquire_release() {
        let lock = Spinlock::new();
        lock.acquire();
        lock.release();
    }

    #[test]
    fn frame_default_is_zeroed() {
        let f = frame_default();
        assert_eq!(f.len(), 256);
        assert!(f.iter().all(|&b| b == 0));
    }

    #[test]
    fn read_write_frame_field_roundtrip() {
        let mut f = frame_default();
        unsafe {
            write_frame_field(&mut f, 0, 42);
            assert_eq!(read_frame_field(&f, 0), 42);
        }
    }

    #[test]
    fn pte_writability_helpers_roundtrip() {
        let rw = pte::PTE_V | pte::PTE_R | pte::PTE_W | pte::PTE_U | pte::PTE_A | pte::PTE_D;
        assert!(pte_is_writable(rw));
        assert!(pte_is_user(rw));
        let ro = pte::PTE_V | pte::PTE_R | pte::PTE_U | pte::PTE_A | pte::PTE_D;
        assert!(!pte_is_writable(ro));
        assert!(pte_is_user(ro));
        assert_eq!(pte_set_writable(ro), ro | pte::PTE_W);
        assert!(pte_is_writable(pte_set_writable(ro)));
        let k = pte::PTE_V | pte::PTE_R | pte::PTE_W | pte::PTE_A | pte::PTE_D;
        assert!(!pte_is_user(k));
    }

    #[test]
    fn physmap_lives_above_the_user_window_and_round_trips() {
        // Pinned: a base that drifted below MAX_USER_ADDRESS would be
        // shadowable by a user mapping, which is the whole point of it.
        assert_eq!(physmap_base(), 0xFFFF_FFC0_0000_0000);
        assert!(physmap_base() > MAX_USER_ADDRESS);
        assert!(physmap_base() >= identity_map_top());

        for pa in [0, 0x1000, 0x20_0000, 0xFEFF_F000, physmap_size() - 0x1000] {
            assert_eq!(virt_to_phys(phys_to_virt(pa)), pa);
            assert!(physmap_covers(pa));
        }
        assert!(physmap_covers(physmap_size() - 1));
        assert!(!physmap_covers(physmap_size()));
    }

    /// The window is 32 consecutive 1 GiB leaves, and the root table they go
    /// in is the one SV39 starts the walk at — so the first index must leave
    /// room for all of them.
    #[test]
    fn physmap_window_fits_the_root_table() {
        let blocks = (physmap_size() >> 30) as usize;
        assert_eq!(blocks, 32);
        assert_eq!(pt_index(physmap_base(), 2), 256);
        assert!(pt_index(physmap_base(), 2) + blocks <= 512);
    }
}
