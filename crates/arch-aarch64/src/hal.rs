//! AArch64 HAL implementation.
//!
//! Provides all the functions declared in `kernel::hal` for the AArch64
//! architecture. These are called from arch-independent kernel code.

use core::sync::atomic::Ordering;

/// Initialize AArch64 architecture subsystem.
pub fn init() {
    crate::init();
}

// Re-export arch-specific types for kernel use.
pub use crate::frame::TrapFrame;
pub use crate::mcontext::Mcontext;

const UART_BASE: usize = 0x0900_0000;
const UART_DR: usize = UART_BASE + 0x00;
const UART_FR: usize = UART_BASE + 0x18;
const UART_LCR_H: usize = UART_BASE + 0x2C;
const UART_CR: usize = UART_BASE + 0x30;
const UART_IMSC: usize = UART_BASE + 0x38; // Interrupt Mask Set/Clear
const UART_ICR: usize = UART_BASE + 0x44; // Interrupt Clear
const FR_RXFE: u32 = 1 << 4; // Receive FIFO empty
const FR_TXFF: u32 = 1 << 5; // Transmit FIFO full
const IMSC_RXIM: u32 = 1 << 4; // Receive interrupt mask
const LCR_FEN: u32 = 1 << 4; // FIFO enable
const LCR_WLEN_8: u32 = 3 << 5; // 8-bit word length

/// The address to reach a PL011 register through.
///
/// Before the MMU is on there is no translation, so a register is where its physical address says;
/// after that the kernel reaches it through the physmap, because the identity map is not something
/// it may lean on (`.notes/physmap.md` P4). `boot_cr3` is the test: the boot path stores it as it enables
/// the MMU and installs the window immediately after.
fn uart_reg(phys: usize) -> usize {
    if boot_cr3() == 0 {
        phys
    } else {
        phys_to_virt(phys as u64) as usize
    }
}

/// Initialize the PL011 UART.
pub fn uart_init() {
    unsafe {
        // 8-bit, FIFO enabled (LCR_H.FEN). Without FEN the PL011 runs in
        // single-byte mode (RX depth 1): a piped burst overruns and only the
        // first byte survives, which stalls the shell on burst console input.
        core::ptr::write_volatile(uart_reg(UART_LCR_H) as *mut u32, LCR_FEN | LCR_WLEN_8);
        // Enable UART: UARTEN | TXE | RXE
        let cr: u32 = core::ptr::read_volatile(uart_reg(UART_CR) as *const u32);
        core::ptr::write_volatile(uart_reg(UART_CR) as *mut u32, cr | (1 << 0) | (1 << 8) | (1 << 9));
    }
}

/// Enable the PL011 receive interrupt (IMSC RXIM).
///
/// Without this the UART never raises its IRQ line, so piped input is
/// only drained on timer ticks / read_blocking and a burst overruns the
/// RX FIFO while the shell is busy. The GIC must already route SPI 33
/// (see `enable_gic` in kernel-boot) and `el1_irq_handler_c` drains the
/// UART on every IRQ, so enabling the mask is all that is needed.
pub fn enable_rx_interrupt() {
    unsafe {
        // Clear any stale RX interrupt before unmasking.
        core::ptr::write_volatile(uart_reg(UART_ICR) as *mut u32, IMSC_RXIM);
        let imsc: u32 = core::ptr::read_volatile(uart_reg(UART_IMSC) as *const u32);
        core::ptr::write_volatile(uart_reg(UART_IMSC) as *mut u32, imsc | IMSC_RXIM);
    }
}

/// Write a single byte to the PL011 UART.
pub fn serial_write_byte(byte: u8) {
    unsafe {
        // Wait for TX FIFO not full.
        while (core::ptr::read_volatile(uart_reg(UART_FR) as *const u32) & FR_TXFF) != 0 {
            core::hint::spin_loop();
        }
        core::ptr::write_volatile(uart_reg(UART_DR) as *mut u32, byte as u32);
    }
}

/// Read a single byte from the PL011 UART, blocking until data is available.
pub fn serial_read_byte() -> u8 {
    unsafe {
        while (core::ptr::read_volatile(uart_reg(UART_FR) as *const u32) & FR_RXFE) != 0 {
            core::hint::spin_loop();
        }
        (core::ptr::read_volatile(uart_reg(UART_DR) as *const u32) & 0xFF) as u8
    }
}

/// Non-blocking check: is a byte available on the PL011 UART?
pub fn serial_byte_available() -> bool {
    unsafe { (core::ptr::read_volatile(uart_reg(UART_FR) as *const u32) & FR_RXFE) == 0 }
}

/// Non-blocking poll: returns a byte if available from UART.
pub fn poll_console() -> Option<u8> {
    if serial_byte_available() {
        Some(serial_read_byte())
    } else {
        None
    }
}

/// Arch-specific CPU idle hint.
pub fn cpu_idle() {
    unsafe {
        core::arch::asm!("wfi", options(nomem, nostack));
    }
}

/// Stop this core's local timer before an idle wait.
///
/// # Safety
///
/// Called on the calling core with interrupts masked.
pub unsafe fn stop_local_timer() {
    unsafe { crate::timer::stop_timer() };
}

/// Rearm this core's local timer after an idle wait.
///
/// # Safety
///
/// Called on the calling core with interrupts masked.
pub unsafe fn rearm_local_timer() {
    unsafe { crate::timer::rearm_timer() };
}

/// Disable interrupts (DAIF) and return whether they were enabled.
///
/// Pairs with `irq_restore`. aarch64 kernel processing runs with IRQ
/// masked (DAIF.I set on exception entry), so there is nothing to mask —
/// the riscv port needs the real version (U-mode traps re-enable SIE).
#[inline]
pub fn irq_save() -> bool {
    false
}

/// Restore interrupts to the state reported by `irq_save`. No-op on
/// aarch64 (see `irq_save`).
#[inline]
pub fn irq_restore(_enabled: bool) {}

/// Read the generic timer counter.
pub fn read_cycles() -> u64 {
    let val: u64;
    unsafe {
        core::arch::asm!("mrs {val}, cntpct_el0", val = out(reg) val);
    }
    val
}

/// Halt the CPU. Never returns.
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

/// Set the per-CPU current process pointer.
///
/// # Safety
///
/// `proc` must point to a valid Proc or be null.
pub unsafe fn set_current_proc(proc: *mut c_void) {
    unsafe {
        crate::cpulocals::set_current_proc(proc as u64);
    }
}

/// Get the per-CPU current process pointer.
pub fn current_proc() -> *mut c_void {
    crate::cpulocals::current_proc() as *mut c_void
}

/// Initialize per-CPU local storage.
pub unsafe fn init_cpulocals() {
    unsafe { crate::cpulocals::init_cpulocals() }
}

/// Maximum number of CPUs with per-CPU storage.
pub fn max_cpus() -> usize {
    crate::cpulocals::MAX_CPUS
}

/// Logical id of the calling CPU.
///
/// Resolved through TPIDR_EL1 to this CPU's `PerCpuStorage` entry.
pub fn current_cpu_id() -> u32 {
    crate::cpulocals::current_cpu_index() as u32
}

/// Ring SGI 0 on the CPU selected by `addr`.
///
/// `addr` is this machine's GIC target-list index for the CPU, which equals the
/// logical CPU index: the boot path stores `cpu as u32`. SGI 0 is the schedule
/// vector and is not changed here.
///
/// # Safety
///
/// The caller must hold the BKL or have established the ordering that makes the
/// target's run queue visible. The GIC must already be enabled (the boot path
/// does so before any AP is started).
pub unsafe fn arch_send_smp_schedule_ipi(addr: u32) {
    // SAFETY: the caller guarantees the GIC is enabled and `addr` is a logical
    // CPU index whose target-list bit addresses that AP on this machine.
    unsafe {
        crate::gic::send_sgi(0, addr);
    }
}

pub fn sched_run_q_head() -> *mut [*mut c_void; 16] {
    sched_run_q_head_cpu(current_cpu_id())
}

pub fn sched_run_q_tail() -> *mut [*mut c_void; 16] {
    sched_run_q_tail_cpu(current_cpu_id())
}

pub fn sched_nr_queues() -> usize {
    crate::cpulocals::NR_SCHED_QUEUES
}

pub fn sched_current_proc() -> *mut c_void {
    sched_current_proc_cpu(current_cpu_id())
}

pub fn sched_bill_proc() -> *mut c_void {
    sched_bill_proc_cpu(current_cpu_id())
}

pub unsafe fn sched_set_bill_proc(proc: *mut c_void) {
    unsafe {
        sched_set_bill_proc_cpu(current_cpu_id(), proc);
    }
}

/// Run-queue head array for `cpu`, or null when `cpu` is out of range.
pub fn sched_run_q_head_cpu(cpu: u32) -> *mut [*mut c_void; 16] {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { core::ptr::addr_of_mut!((*storage).run_q_head) }
}

/// Run-queue tail array for `cpu`, or null when `cpu` is out of range.
pub fn sched_run_q_tail_cpu(cpu: u32) -> *mut [*mut c_void; 16] {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { core::ptr::addr_of_mut!((*storage).run_q_tail) }
}

/// Current process of `cpu`, or null when `cpu` is out of range.
pub fn sched_current_proc_cpu(cpu: u32) -> *mut c_void {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { (*storage).current_proc as *mut c_void }
}

/// Billable process of `cpu`, or null when `cpu` is out of range.
pub fn sched_bill_proc_cpu(cpu: u32) -> *mut c_void {
    let storage = unsafe { crate::cpulocals::percpu(cpu as usize) };
    if storage.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { (*storage).bill_proc as *mut c_void }
}

/// Set the billable process of `cpu`; out of range is a no-op.
///
/// # Safety
///
/// `proc` must point to a valid Proc or be null.
pub unsafe fn sched_set_bill_proc_cpu(cpu: u32, proc: *mut c_void) {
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
/// The store is qualified `Relaxed`, so it orders no other memory access: a
/// caller that acts on the flag must supply its own synchronization.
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

pub fn smp_proc_ptr() -> *mut c_void {
    crate::cpulocals::current_proc() as *mut c_void
}

pub unsafe fn smp_set_proc_ptr(proc: *mut c_void) {
    unsafe {
        crate::cpulocals::set_current_proc(proc as u64);
    }
}

pub fn hlt() {
    unsafe {
        core::arch::asm!("wfi", options(nomem, nostack));
    }
}

pub fn read_tsc() -> u64 {
    read_cycles()
}

pub unsafe fn read_tsc_ctr_switch() -> u64 {
    crate::cpulocals::tsc_ctr_switch()
}

pub unsafe fn write_tsc_ctr_switch(val: u64) {
    unsafe { crate::cpulocals::set_tsc_ctr_switch(val) }
}

pub unsafe fn release_fpu(_proc: *mut core::ffi::c_void) {}

/// Set the calling thread's tpidr_el0 (the AArch64 thread pointer for TLS).
///
/// # Safety
///
/// `tls` must be a valid user-space address in the current process, or 0.
pub unsafe fn set_tls_current(tls: u64) {
    unsafe {
        core::arch::asm!(
            "msr tpidr_el0, {t}",
            t = in(reg) tls,
            options(nomem, nostack),
        );
    }
}

pub unsafe fn tlb_flush() {
    unsafe {
        core::arch::asm!("tlbi vmalle1; dsb ish; isb", options(nomem, nostack));
    }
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
            unsafe {
                core::arch::asm!("dmb ish", options(nomem, nostack));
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
/// Interrupts are already masked on every kernel entry (DAIF.I at reset and on
/// an exception), so this is the first call in the C handler and it must not
/// mask them again: the recursion is what makes a same-CPU interrupt safe.
///
/// # Safety
///
/// Must be called with interrupts masked on this CPU, and paired with exactly
/// one `bkl_exit` on the path back to the interrupted context.
pub unsafe fn bkl_enter() {
    let depth = crate::cpulocals::bkl_depth();
    if depth == 0 {
        // SAFETY: this is the outermost entry on this CPU, so the lock is not
        // already held by this CPU; interrupts are masked per the contract.
        unsafe {
            bkl_lock();
        }
    }
    // SAFETY: called on this CPU with interrupts masked, so no nested entry can
    // change the depth concurrently.
    unsafe {
        crate::cpulocals::set_bkl_depth(depth + 1);
    }
}

/// Leave the big kernel lock, releasing it when the outermost entry exits.
///
/// # Safety
///
/// Must be paired with a preceding `bkl_enter` on this CPU, with interrupts
/// still masked.
pub unsafe fn bkl_exit() {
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
}

/// Drop the whole recursion depth and release the lock once.
///
/// Used by a path that abandons the kernel stack without unwinding its nested
/// entries. aarch64 has no such path yet; the function exists so kernel code
/// that reaches it on x86 stays architecture-neutral.
///
/// # Safety
///
/// Must be called on this CPU with interrupts masked, on a path that will not
/// also run the matching `bkl_exit` calls.
pub unsafe fn bkl_release_all() {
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
}

/// Read a u64 field from a raw trap frame at the given byte offset.
///
/// # Safety
///
/// `frame` must be a valid trap frame; `offset` must be in bounds.
pub unsafe fn read_frame_field(frame: &[u8; 288], offset: usize) -> u64 {
    u64::from_ne_bytes(frame[offset..offset + 8].try_into().unwrap())
}

/// Write a u64 field to a raw trap frame at the given byte offset.
///
/// # Safety
///
/// `frame` must be a valid, writable trap frame; `offset` must be in bounds.
pub unsafe fn write_frame_field(frame: &mut [u8; 288], offset: usize, val: u64) {
    frame[offset..offset + 8].copy_from_slice(&val.to_ne_bytes());
}

/// Set up register frame for a new process via exec(2).
///
/// `main_hdr` is the main program's ELF header page VA for a `PT_INTERP`
/// exec and 0 otherwise. It travels in `x3`; no loader is built for this
/// arch yet, so nothing consumes it, but writing it keeps the register the
/// loader will read defined by the exec rather than by the replaced image.
///
/// # Safety
///
/// `frame` must be a valid, writable raw trap frame.
pub unsafe fn exec_init_regs(
    frame: &mut [u8; 288],
    entry: u64,
    sp: u64,
    argc: u64,
    argv: u64,
    main_hdr: u64,
) {
    unsafe {
        // ELR_EL1 = entry point (offset 256).
        write_frame_field(frame, 256, entry);
        // SP (x2) = stack pointer (offset 16).
        write_frame_field(frame, 16, sp);
        // x0 = argc (offset 0).
        write_frame_field(frame, 0, argc);
        // x1 = argv (offset 8).
        write_frame_field(frame, 8, argv);
        // x3 = the loader's second argument (offset 24).
        write_frame_field(frame, 24, main_hdr);
        // SP_EL0 = stack pointer (offset 248). Must match x2 so
        // _start's [sp] references read from the exec'd stack.
        write_frame_field(frame, 248, sp);
        // SPSR_EL1 = 0 (EL0t, interrupts unmasked).
        write_frame_field(frame, 264, 0);
    }
}

/// Read a syscall argument from the trap frame.
/// AArch64: arguments in x0-x5 (offsets 0, 8, 16, 24, 32, 40).
///
/// # Safety
///
/// `frame` must be a valid trap frame captured from a syscall entry.
pub unsafe fn read_syscall_arg(frame: &[u8; 288], i: usize) -> u64 {
    let offset = i * 8;
    unsafe { read_frame_field(frame, offset) }
}

/// Write a syscall return value into the trap frame (x0 at offset 0).
///
/// # Safety
///
/// `frame` must be a valid trap frame.
pub unsafe fn write_retval(frame: &mut [u8; 288], val: u64) {
    unsafe { write_frame_field(frame, 0, val) }
}

/// Read the syscall number from the trap frame (x8 at offset 64).
///
/// # Safety
///
/// `frame` must be a valid trap frame captured from a syscall entry.
pub unsafe fn read_syscall_nr(frame: &[u8; 288]) -> u64 {
    unsafe { read_frame_field(frame, 64) }
}

/// Read the faulting instruction pointer (ELR_EL1 at offset 256).
///
/// # Safety
///
/// `frame` must be a valid trap frame.
pub unsafe fn read_frame_ip(frame: &[u8; 288]) -> u64 {
    unsafe { read_frame_field(frame, 256) }
}

/// Write the faulting instruction pointer (ELR_EL1 at offset 256).
///
/// # Safety
///
/// `frame` must be a valid, writable trap frame.
pub unsafe fn write_frame_ip(frame: &mut [u8; 288], ip: u64) {
    unsafe { write_frame_field(frame, 256, ip) }
}

/// Set initial register values in a trap frame for a new process.
///
/// # Safety
///
/// `frame` must be a valid, writable raw trap frame.
pub unsafe fn set_initial_regs(frame: &mut [u8; 288], entry: u64, sp: u64, _arg: u64) {
    unsafe {
        frame.fill(0);
        // Frame layout matching exception handlers and switch_to_user:
        //   offset 256 = ELR_EL1
        //   offset 264 = SPSR_EL1
        //   offset 248 = SP_EL0
        //   offset 16  = x2 (stack pointer)
        write_frame_field(frame, 256, entry); // ELR_EL1
        write_frame_field(frame, 16, sp); // x2 = stack
        write_frame_field(frame, 264, 0); // SPSR_EL1 = EL0t
        write_frame_field(frame, 248, sp); // SP_EL0 = stack
    }
}

/// Copy a raw trap frame from `src` to `dst`.
///
/// # Safety
///
/// Both must point to valid, non-overlapping frames.
pub unsafe fn copy_frame(dst: &mut [u8; 288], src: &[u8; 288]) {
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr(), 288);
    }
}

pub fn frame_default() -> [u8; 288] {
    [0u8; 288]
}

// Signal-delivery sigframe.
//
// AArch64 layout (328 bytes, arch_common::consts::sigframe):
//   [0..288)   saved p_reg (x0@0, x2@16, x30@240, SP_EL0@248,
//              ELR_EL1@256, SPSR_EL1@264)
//   [288..304) signal mask to restore on sigreturn
//   [304..308) signal number
//   [312..320) frame base (scp, for the trampoline)
//   [320..328) SC_MAGIC
// The kernel points ELR_EL1 at the handler, SP/x2 at the frame, x0 at the
// signal number, and x30 (lr) at the trampoline; the handler's `ret` jumps
// to it with sp still at the frame.

/// Size of the signal frame on the target's stack.
pub const fn sigframe_size() -> usize {
    arch_common::consts::sigframe::SIZE
}

/// Compute the frame address below a saved stack pointer (16-aligned).
pub const fn sigframe_addr(old_sp: u64) -> u64 {
    (old_sp - arch_common::consts::sigframe::SIZE as u64) & !0xF
}

/// Read the user stack pointer (SP_EL0@248) from a saved frame.
///
/// # Safety
///
/// `frame` must contain valid saved register state.
pub unsafe fn read_frame_sp(frame: &[u8; 288]) -> u64 {
    unsafe { read_frame_field(frame, 248) }
}

/// Build a signal frame in `dst` from the saved registers.
///
/// # Safety
///
/// `dst` must be `sigframe_size()` bytes; `saved` must be valid register
/// state; `mask` must be 16 bytes.
pub unsafe fn build_sigframe(
    dst: &mut [u8],
    saved: &[u8; 288],
    signo: u32,
    mask: &[u8; 16],
    _trampoline: u64,
    frame_addr: u64,
) {
    use arch_common::consts::sigframe as sf;
    dst[sf::REGS_OFF..sf::REGS_OFF + 288].copy_from_slice(saved);
    dst[sf::MASK_OFF..sf::MASK_OFF + 16].copy_from_slice(mask);
    dst[sf::SIGNAL_OFF..sf::SIGNAL_OFF + 4].copy_from_slice(&signo.to_ne_bytes());
    dst[sf::SC_P_OFF..sf::SC_P_OFF + 8].copy_from_slice(&frame_addr.to_ne_bytes());
    dst[sf::MAGIC_OFF..sf::MAGIC_OFF + 8]
        .copy_from_slice(&arch_common::consts::SC_MAGIC.to_ne_bytes());
}

/// Point a saved frame at the signal handler: ELR_EL1 = handler, x2/SP_EL0
/// = frame, x0 = signo, x30 (lr) = trampoline.
///
/// # Safety
///
/// `p_reg` must point to valid saved register state.
pub unsafe fn sigframe_set_entry(
    p_reg: &mut [u8; 288],
    handler: u64,
    frame: u64,
    signo: u32,
    trampoline: u64,
) {
    unsafe {
        write_frame_field(p_reg, 256, handler); // ELR_EL1
        write_frame_field(p_reg, 16, frame); // x2 = sp
        write_frame_field(p_reg, 248, frame); // SP_EL0
        write_frame_field(p_reg, 240, trampoline); // x30 (lr) — handler returns to it
        write_frame_field(p_reg, 0, signo as u64); // x0 = signo
    }
}

/// Restore a saved frame's registers from a signal frame on sigreturn.
///
/// # Safety
///
/// `frame` must be a valid signal frame (`sigframe_size()` bytes).
pub unsafe fn sigframe_restore(p_reg: &mut [u8; 288], frame: &[u8]) {
    use arch_common::consts::sigframe as sf;
    p_reg.copy_from_slice(&frame[sf::REGS_OFF..sf::REGS_OFF + 288]);
}

/// Initialize architecture-specific process state in the trap frame.
///
/// # Safety
///
/// `frame` must be a valid, writable p_reg buffer.
pub unsafe fn arch_proc_init(
    frame: &mut [u8; 288],
    entry: u64,
    stack: u64,
    _name: &[u8],
    _ps_str: u64,
) {
    frame.fill(0);
    unsafe {
        write_frame_field(frame, 256, entry); // ELR_EL1 = entry
        write_frame_field(frame, 16, stack); // x2 = stack
        write_frame_field(frame, 264, 0); // SPSR_EL1 = EL0t, all masked
        write_frame_field(frame, 248, stack); // SP_EL0 = stack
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
pub unsafe fn trapframe_to_mcontext(frame: &[u8; 288]) -> crate::mcontext::Mcontext {
    crate::mcontext::Mcontext::from_frame(frame)
}

/// Restore a trap frame from a machine context.
///
/// # Safety
///
/// `frame` must be a valid, writable trap frame.
pub unsafe fn mcontext_to_trapframe(frame: &mut [u8; 288], mc: &crate::mcontext::Mcontext) {
    mc.write_into_frame(frame);
}

pub const PAGE_SIZE: u64 = 4096;
pub const PAGE_SHIFT: u64 = 12;
pub const ELF_MACHINE: u16 = 183; // EM_AARCH64
pub const FPU_STATE_SIZE: usize = 512;
pub const KERNBASE: u64 = 0xFFFF_0000_0000_0000;

pub type PtEntry = u64;

/// 4-level paging (AArch64 with 4KB granule).
pub const fn pt_levels() -> u32 {
    4
}

/// Extract the page table index at a given level.
/// Level 0 = PT (offset 12), level 1 = PMD (offset 21),
/// level 2 = PUD (offset 30), level 3 = PGD (offset 39).
pub const fn pt_index(va: u64, level: u32) -> usize {
    ((va >> (12 + level * 9)) & 0x1FF) as usize
}

pub const fn pte_present() -> u64 {
    crate::pte::PTE_VALID
}
pub const fn pte_writable() -> u64 {
    // AArch64 encodes access in AP[2:1], not a single bit: "writable" is
    // AP = PTE_AP_EL0_RW. Return 0 so the mask-style PG_RW checks in shared
    // code are never accidentally satisfied; shared code must use
    // pte_is_writable / pte_set_writable instead.
    0
}
/// Whether a leaf PTE is writable (AP[2:1] == 0b01, the only writable form).
pub const fn pte_is_writable(pte: u64) -> bool {
    (pte & crate::pte::PTE_AP_MASK) == crate::pte::PTE_AP_EL0_RW
}
/// Set a leaf PTE writable: replace AP[2:1] with 0b01, keep all other bits.
pub const fn pte_set_writable(pte: u64) -> u64 {
    (pte & !crate::pte::PTE_AP_MASK) | crate::pte::PTE_AP_EL0_RW
}
/// Replace the physical address of a leaf PTE, keeping every attribute bit.
pub const fn pte_set_frame(pte: u64, pa: u64) -> u64 {
    (pte & !crate::pte::PTE_ADDR_MASK) | (pa & crate::pte::PTE_ADDR_MASK)
}
/// Set a leaf PTE read-only: AP[2:1] = 0b11 (EL1/0 RO), keep all other bits.
pub const fn pte_set_readonly(pte: u64) -> u64 {
    (pte & !crate::pte::PTE_AP_MASK) | crate::pte::PTE_AP_RO
}
/// Whether a leaf PTE is EL0-accessible (AP[2:1] == 0b01 or 0b11).
/// EL1-only pages (AP == 0) are not user pages.
pub const fn pte_is_user(pte: u64) -> bool {
    (pte & crate::pte::PTE_AP_MASK) != 0
}
pub const fn pte_user() -> u64 {
    crate::pte::PTE_AP_EL0_RW
}
pub const fn pte_large_page() -> u64 {
    // Use PTE_AF (Access Flag) to distinguish blocks from tables.
    // Blocks have bits[1:0]=01 with AF=1; tables have bits[1:0]=11 with no AF.
    // This allows map_page to correctly detect and split huge pages.
    crate::pte::PTE_AF
}
pub const fn pte_global() -> u64 {
    0 // nG bit = 0 means global
}
pub const fn pte_frame_mask() -> u64 {
    crate::pte::PTE_ADDR_MASK
}
pub const fn pte_flags_mask() -> u64 {
    crate::pte::PTE_ATTR_MASK
}

pub const fn pte_is_valid_phys(phys: u64) -> bool {
    phys < 0x8_0000_0000
}

/// Flags for a non-leaf (branch) page table entry.
pub const fn pte_nonleaf_flags() -> u64 {
    crate::pte::PTE_TABLE
}

/// Fixed flags for a leaf page descriptor, OR'd into the flags the caller
/// passed to `map_page`. AArch64's L3 page descriptor needs bits[1:0] =
/// 0b11 (VALID|TYPE) plus AF/SH/attr/NG; the generic `map_page` would
/// otherwise emit VALID|AP = 0b01, which is a reserved block descriptor at
/// L3 and faults on access.
pub const fn pte_leaf_flags() -> u64 {
    crate::pte::PTE_TYPE
        | crate::pte::PTE_AF
        | crate::pte::PTE_SH_INNER
        | crate::pte::PTE_ATTR_NORMAL
        | crate::pte::PTE_NG
}

pub const fn pte_split_flags(source_pte: u64, next_level: u32) -> u64 {
    // Preserve attributes except the block/page type bits.
    // Keep AP, SH, AF, AttrIndx — clear type bits and address.
    let attr = source_pte & (crate::pte::PTE_ATTR_MASK & !3);
    if next_level > 0 {
        // Block descriptor at PMD level: bits[1:0] = 0b01.
        // Keeps AF (0x400) so map_page can detect and split further.
        attr | crate::pte::PTE_VALID
    } else {
        // Page descriptor at PTE level: bits[1:0] = 0b11.
        attr | crate::pte::PTE_VALID | crate::pte::PTE_TYPE
    }
}

pub const fn pte_pd_split_exclude_mask() -> u64 {
    crate::pte::PTE_ADDR_MASK
}

pub const fn pte_pd_split_clear_mask() -> u64 {
    0
}

/// Complete set of PTE flags for a user code/data page.
pub const fn pte_user_flags() -> u64 {
    crate::pte::PTE_VALID
        | crate::pte::PTE_TYPE
        | crate::pte::PTE_AF
        | crate::pte::PTE_AP_EL0_RW
        | crate::pte::PTE_SH_INNER
        | crate::pte::PTE_ATTR_NORMAL
        | crate::pte::PTE_NG
}

/// Build a page table entry from a physical address and flags.
/// AArch64: PA stored directly in bits [47:12].
pub const fn build_pte(pa: u64, flags: u64) -> u64 {
    (pa & crate::pte::PTE_ADDR_MASK) | (flags & crate::pte::PTE_ATTR_MASK)
}

/// Extract physical address from a PTE.
pub const fn pte_to_phys(pte: u64) -> u64 {
    pte & crate::pte::PTE_ADDR_MASK
}

/// Decide whether a user leaf PTE at `va` maps a frame owned by the process.
///
/// AArch64 per-process tables split the low-GB 2MB alias blocks into 4KB
/// entries that wrap phys = win_base + ((va - user_low) % win_size) (see
/// `create_low_gb_pmd_table`); the device MMIO window (0x08000000-
/// 0x10000000) is identity-mapped (phys == va). Those shared alias/identity
/// frames must never be freed when a process exits. Real per-process
/// allocations always map at a phys != va and != the alias frame.
pub fn pte_user_owned(pte: u64, va: u64) -> bool {
    // EL0-accessible includes the COW form (AP[2:1] = 0b11, read-only) so
    // teardown unrefs COW-shared frames; EL1-only (AP = 0) pages are not
    // user-owned.
    if pte & crate::pte::PTE_VALID == 0 || !pte_is_user(pte) {
        return false;
    }
    let frame = pte_to_phys(pte);
    !crate::alloc::is_alias_frame(frame, va)
}

/// Record the low-GB alias window (kernel allocator geometry) for use by
/// `is_alias_frame`/`pte_user_owned` in every binary (kernel
/// and servers) that links the arch crate.
pub fn set_alias_window(base: u64, usable: u64) {
    crate::alloc::set_alias_window(base, usable);
}

// The port's user-VA layout constants live in `vmparam` (host-testable;
// this module is target-gated) and are re-exported so the kernel's
// `hal::*` re-export and direct `arch_aarch64::hal::*` users keep working.
pub use crate::vmparam::{
    MAX_USER_ADDRESS, identity_map_top, kern_vaddr, mmap_base, phys_to_virt, physmap_base,
    physmap_covers, physmap_size, user_heap_base, user_heap_limit, user_stack_base,
    user_stack_size, virt_to_phys, vm_scratch_base,
};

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

pub const MAP_PRESENT: u64 = crate::pte::PTE_VALID;
pub const MAP_READ: u64 = 0; // aarch64: no separate read bit; AP bits encode R/W
pub const MAP_WRITE: u64 = 0;
pub const MAP_USER: u64 = crate::pte::PTE_AP_EL0_RW;
pub const MAP_EXEC: u64 = 0; // aarch64: no separate execute bit; absence of UXN/PXN is executable
pub const MAP_NX: u64 = 0;

pub fn boot_cr3() -> u64 {
    crate::BOOT_CR3.load(Ordering::Relaxed)
}

/// Write TTBR0_EL1 (AArch64 equivalent of x86 CR3).
///
/// # Safety
///
/// `cr3` must point to a valid, page-aligned root page table (PGD).
/// Write TTBR0_EL1 and flush TLB (MMU already enabled by boot code).
pub unsafe fn write_cr3(cr3: u64) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!(
            "tlbi vmalle1is",
            "dsb ish",
            "ic ialluis",
            "dsb ish",
            "isb",
            "msr ttbr0_el1, {v}",
            "isb",
            v = in(reg) cr3,
            options(nomem, nostack),
        );
    }
}

/// Clean + invalidate the D-cache for an entire 4KB page by VA.
/// Uses DC CIVAC (Clean and Invalidate by VA to PoC) for each
/// cache line, ensuring page table data is visible to the walker.
#[cfg(target_arch = "aarch64")]
pub unsafe fn dcache_clean_invalidate_page(va: u64) {
    let ctr_el0: u64;
    unsafe {
        core::arch::asm!("mrs {v}, ctr_el0", v = out(reg) ctr_el0, options(nomem, nostack));
    }
    let dcache_line_shift = ((ctr_el0 >> 16) & 0xF) + 2;
    let dcache_line_size = 4u64 << dcache_line_shift;

    let mut addr = va;
    let end = va + PAGE_SIZE;
    while addr < end {
        unsafe {
            core::arch::asm!("dc civac, {va}", va = in(reg) addr, options(nostack));
        }
        addr += dcache_line_size;
    }
    unsafe {
        core::arch::asm!("dsb ish", options(nostack));
    }
}

/// Read TTBR0_EL1.
///
/// # Safety
///
/// No special safety requirements.
pub unsafe fn read_cr3() -> u64 {
    let cr3: u64;
    unsafe {
        core::arch::asm!("mrs {cr3}, ttbr0_el1", cr3 = out(reg) cr3, options(nomem, nostack));
    }
    cr3
}

/// Flush the TLB for a single virtual address.
///
/// # Safety
///
/// Must be called after modifying a page table entry.
pub unsafe fn tlb_flush_page(va: u64) {
    unsafe {
        core::arch::asm!(
            "dsb ishst",
            "tlbi vaae1is, {va}",
            "dsb ish",
            "isb",
            va = in(reg) (va >> 12),
            options(nostack),
        );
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

/// Clear the write bit in a leaf PTE. AArch64 makes this complex
/// because write is controlled by AP bits, not a single flag.
pub unsafe fn clear_rw(_cr3: u64, _va: u64) -> Result<(), PageNotMapped> {
    Err(PageNotMapped)
}

/// Read the page fault address (FAR_EL1).
///
/// # Safety
///
/// Must be called from a page fault handler context.
pub unsafe fn read_fault_addr() -> u64 {
    let addr: u64;
    unsafe {
        core::arch::asm!("mrs {addr}, far_el1", addr = out(reg) addr, options(nomem, nostack));
    }
    addr
}

/// Read the current frame pointer (x29).
pub fn read_frame_pointer() -> u64 {
    let fp: u64;
    unsafe {
        core::arch::asm!("mov {fp}, x29", fp = out(reg) fp, options(nomem, nostack));
    }
    fp
}

/// Return the current CPU ID.
/// On QEMU virt with single CPU, always 0.
pub fn cpu_id() -> u32 {
    let mpidr: u64;
    unsafe {
        core::arch::asm!("mrs {mpidr}, mpidr_el1", mpidr = out(reg) mpidr, options(nomem, nostack));
    }
    (mpidr & 0xFF) as u32
}

/// Allocate a physical page.
pub unsafe fn alloc_phys_page() -> Option<u64> {
    crate::alloc::alloc_phys_page()
}

/// Allocate contiguous physical pages.
pub unsafe fn alloc_phys_contig(count: usize) -> Option<u64> {
    crate::alloc::alloc_phys_contig(count)
}

/// Base of the physical allocator's free-RAM window (just past the kernel
/// image). The per-process kernel identity PMD table wraps within this
/// window, so boot uses it to bound the identity map to real RAM.
pub fn phys_alloc_base() -> u64 {
    crate::alloc::base()
}

/// Total pages in the physical allocator's free-RAM window.
pub fn phys_alloc_total_pages() -> usize {
    crate::alloc::total_pages()
}

/// Size (bytes) of the allocator's usable window (bitmap-excluded). The
/// low-GB alias tables wrap within this, so VM queries it (via
/// VM_PAGING_MEMINFO) to recognize alias leaves during teardown.
pub fn phys_alloc_usable_size() -> u64 {
    crate::alloc::usable_size()
}

/// Free contiguous physical pages.
pub unsafe fn free_phys_contig(addr: u64, count: usize) {
    unsafe { crate::alloc::free_phys_contig(addr, count) }
}

/// Number of free physical pages (diagnostics).
pub fn phys_free_pages() -> usize {
    crate::alloc::stats().1
}

/// Initialize the physical page allocator.
///
/// No-op on AArch64: the bitmap allocator places its bitmap at the top of
/// the free range (0x4FFFE000 for the 256MB QEMU virt RAM). A server
/// process calling this (VM's vm_main passes the same RAM range) computes
/// the same physical bitmap address, and its per-process page tables
/// identity-map all of RAM as EL0_RW — so the write would reset the
/// kernel's allocation records. Subsequent allocations (e.g. exec) would
/// then reuse the boot page-table pages and corrupt the boot table.
/// Servers never allocate via their kernel-crate allocator copies, so there
/// is nothing to initialize here.
pub unsafe fn init_phys_alloc(_base: u64, _size: u64) {}

pub const fn has_port_io() -> bool {
    false
}

pub const fn fork_needs_child_flag_clear() -> bool {
    // AArch64: after fork, the child inherits REPLY_PEND + RECEIVING
    // from the parent's SENDREC. PM's SENDNB to the child is rejected
    // by will_receive_sendrec because REPLY_PEND's p_getfrom_e != PM.
    true
}

pub unsafe fn inb(_port: u16) -> u8 {
    0xFF
}
pub unsafe fn outb(_port: u16, _val: u8) {}
pub unsafe fn inw(_port: u16) -> u16 {
    0xFFFF
}
pub unsafe fn outw(_port: u16, _val: u16) {}
pub unsafe fn inl(_port: u16) -> u32 {
    0xFFFF_FFFF
}
pub unsafe fn outl(_port: u16, _val: u32) {}
pub unsafe fn phys_insb(_port: u16, _addr: u64, _count: usize) {}
pub unsafe fn phys_outsb(_port: u16, _addr: u64, _count: usize) {}
pub unsafe fn phys_insw(_port: u16, _addr: u64, _count: usize) {}
pub unsafe fn phys_outsw(_port: u16, _addr: u64, _count: usize) {}

pub const PCI_ADDR_PORT: u16 = 0;
pub const PCI_DATA_PORT: u16 = 0;
pub const RTC_INDEX: u16 = 0;

pub fn pci_config_addr(_bus: u8, _dev: u8, _func: u8, _reg: u8) -> u32 {
    0
}
pub unsafe fn pci_cfg_read8(_bus: u8, _dev: u8, _func: u8, _reg: u8) -> u8 {
    0xFF
}
pub unsafe fn pci_cfg_read16(_bus: u8, _dev: u8, _func: u8, _reg: u8) -> u16 {
    0xFFFF
}
pub unsafe fn pci_cfg_read32(_bus: u8, _dev: u8, _func: u8, _reg: u8) -> u32 {
    0xFFFF_FFFF
}
pub unsafe fn pci_cfg_write32(_bus: u8, _dev: u8, _func: u8, _reg: u8, _val: u32) {}
pub unsafe fn cmos_read(_reg: u8) -> u8 {
    0
}
pub unsafe fn cmos_write(_reg: u8, _val: u8) {}
pub unsafe fn mfence() {
    unsafe {
        core::arch::asm!("dmb sy", options(nomem, nostack));
    }
}

pub unsafe fn init_profile_clock(_rate_code: u32, _callback: unsafe extern "C" fn()) {}
pub fn stop_profile_clock() {}

// Stub linker symbols for builds without the kernel linker script.
// The AArch64 linker script (`minix-raw-aarch64.ld`) defines these from the
// sections. These stubs prevent unresolved symbol errors in dev/test builds —
// `not(target_os = "minix")` covers every host toolchain, not just Windows.
#[cfg(any(
    not(target_os = "minix"),
    all(target_os = "minix", not(target_arch = "aarch64"))
))]
#[used]
#[unsafe(no_mangle)]
pub static __bss_start: u8 = 0;
#[cfg(any(
    not(target_os = "minix"),
    all(target_os = "minix", not(target_arch = "aarch64"))
))]
#[used]
#[unsafe(no_mangle)]
pub static __bss_end: u8 = 0;

pub fn bss_start() -> u64 {
    unsafe extern "C" {
        static __bss_start: u8;
    }
    core::ptr::addr_of!(__bss_start) as u64
}

pub fn bss_end() -> u64 {
    unsafe extern "C" {
        static __bss_end: u8;
    }
    core::ptr::addr_of!(__bss_end) as u64
}

/// Exit QEMU via PSCI SYSTEM_OFF (HVC conduit).
///
/// QEMU's virt machine routes `hvc` to PSCI and exits the emulator with
/// status 0 on SYSTEM_OFF (there is no exit-code device and semihosting
/// via `hvc #0xf000` is not intercepted in this QEMU build). Callers that
/// need pass/fail detection must check the serial log for result markers.
pub fn qemu_exit(code: u32) -> ! {
    let _ = code;
    unsafe {
        core::arch::asm!(
            "movz x0, #0x0008",
            "movk x0, #0x8400, lsl #16", // PSCI_SYSTEM_OFF
            "hvc #0",
            options(nomem, nostack),
        );
    }
    // SYSTEM_OFF never returns; if PSCI is unavailable, park the CPU.
    loop {
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
    }
}

/// Deep-copy the parent's page table for fork. See `crate::fork::vm_paging_fork`.
pub use crate::fork::vm_paging_fork;

/// Build the PUD[0] PMD table used by per-process (exec) page tables: only
/// the virtio-mmio window at 0x0a000000 is mapped, identity and EL0_RW, so
/// a driver can probe its device from user mode. Every other low-GB VA is
/// left invalid, so a VA no region covers faults instead of aliasing RAM
/// (`KNOWN_ISSUES.md` item 16: the alias handed every exec'd process the
/// kernel's physical allocator at EL0). `map_page` allocates a level-3
/// table when a real mapping lands in an invalid block, so user code, heap,
/// stack and mmap install on demand. The GIC and the PL011 are *not* mapped
/// here: the kernel reaches them through the physmap, and an identity block
/// over 0..1 GiB would be a kernel mapping inside the user window
/// (`.notes/physmap.md` P4, and what the boot test's user-window check reports).
///
/// # Safety
///
/// Caller must be in a context where physical allocation is allowed.
pub unsafe fn create_low_gb_pmd_table() -> Option<u64> {
    unsafe {
        let pmd_low = alloc_phys_page()?;
        const PMD_BLOCK: u64 = 0b01u64 | (0b01u64 << 6) | (0b11u64 << 8) | (1u64 << 10); // 0x741
        const VIRTIO_MMIO_BASE: u64 = 0x0a00_0000;
        for i in 0..512usize {
            let va = (i as u64) * 0x20_0000;
            // Only the device window is mapped; the boot procs' tables
            // already do this (`boot_create_restricted_page_table`), and an
            // exec'd process must match, not receive RAM at EL0.
            let entry = if va == VIRTIO_MMIO_BASE {
                va | PMD_BLOCK // identity: the one device window an EL0 driver needs
            } else {
                0 // invalid: faults, never aliases RAM
            };
            core::ptr::write_volatile((phys_to_virt(pmd_low) as *mut u64).add(i), entry);
        }
        Some(pmd_low)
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

/// Install the physmap into the table rooted at `cr3`.
///
/// The window is 32 consecutive 1 GiB blocks in the PUD that `PGD[0]` points
/// at, so nothing is allocated. The blocks are EL1-only and readable and
/// writable but not executable — the window is the kernel's, identical in
/// every address space, and nothing there is meant to run.
///
/// Returns `false` if the root has no table to write into, or if the window
/// does not fit the PUD.
///
/// # Safety
///
/// `cr3` must be the physical address of a page table the caller may write. `access` says how it
/// is reached: `PhysAccess::Identity` only for the boot tables, before the window exists, and
/// `PhysAccess::Physmap` for every caller that already has it.
pub unsafe fn install_physmap(cr3: u64, access: arch_common::PhysAccess) -> bool {
    unsafe {
        let pgd0 = core::ptr::read(phys_ptr(cr3, access));
        if (pgd0 & 0b11) != crate::pte::PTE_TABLE {
            return false;
        }
        let pud = phys_ptr(pgd0 & crate::pte::PTE_ADDR_MASK, access);

        let blocks = (physmap_size() >> 30) as usize;
        let first = pt_index(physmap_base(), 2);
        if first + blocks > 512 {
            return false;
        }

        // Built here rather than with `make_pte`, which masks the flags to
        // bits[11:0] and would drop PXN/UXN.
        let flags = crate::pte::PTE_BLOCK
            | crate::pte::PTE_ATTR_NORMAL
            | crate::pte::PTE_AP_EL1_ONLY
            | crate::pte::PTE_SH_INNER
            | crate::pte::PTE_AF
            | crate::pte::PTE_PXN
            | crate::pte::PTE_UXN;
        for i in 0..blocks {
            let pa = (i as u64) << 30;
            core::ptr::write(pud.add(first + i), (pa & crate::pte::PTE_ADDR_MASK) | flags);
        }
        true
    }
}

pub unsafe fn exec_create_root(boot_cr3: u64) -> u64 {
    // Create a new PGD + private PUD, copying boot entries.
    // PUD[1] copied as 1GB BLOCK (AP=EL1_only) from boot page table.
    // PUD[0] pre-filled with AP=EL0_RW 2MB PMD entries so user
    // processes can access RAM through the low-GB alias.
    unsafe {
        let new_pgd = match alloc_phys_page() {
            Some(p) => p,
            None => return 0,
        };
        for i in 0..512 {
            core::ptr::write_volatile((phys_to_virt(new_pgd) as *mut u64).add(i), 0);
        }

        let private_pud = match alloc_phys_page() {
            Some(p) => p,
            None => return 0,
        };
        for i in 0..512 {
            core::ptr::write_volatile((phys_to_virt(private_pud) as *mut u64).add(i), 0);
        }

        // Copy boot PUD entries: PUD[1] = 1GB BLOCK for kernel identity.
        let boot_pgd = phys_to_virt(boot_cr3) as *const u64;
        let boot_pgd0 = core::ptr::read(boot_pgd);
        let boot_pud_phys = pte_to_phys(boot_pgd0);
        let kern_entry = core::ptr::read((phys_to_virt(boot_pud_phys) as *const u64).add(1));
        core::ptr::write((phys_to_virt(private_pud) as *mut u64).add(1), kern_entry);

        // PUD[2..32] = 1 GB EL1-only blocks (RAM above 2 GiB) so the kernel
        // keeps identity access to high physical memory under this process's
        // page table; user mappings never land there.
        for i in 2..32usize {
            let e = core::ptr::read((phys_to_virt(boot_pud_phys) as *const u64).add(i));
            core::ptr::write((phys_to_virt(private_pud) as *mut u64).add(i), e);
        }

        // PUD[0] = user-accessible low-GB PMD table (see create_low_gb_pmd_table).
        let pmd_low = match create_low_gb_pmd_table() {
            Some(p) => p,
            None => return 0,
        };
        let pud0_table = crate::pte::make_pte(pmd_low, pte_nonleaf_flags());
        core::ptr::write((phys_to_virt(private_pud) as *mut u64).add(0), pud0_table);

        // PGD[0] → private PUD.
        let pgd0_entry = crate::pte::make_pte(private_pud, pte_nonleaf_flags());
        core::ptr::write(phys_to_virt(new_pgd) as *mut u64, pgd0_entry);

        // The physmap lives in PUD[32..64], and this PUD was built rather than copied from
        // boot, so it goes in explicitly: every address space the kernel runs on must have it
        // (`.notes/physmap.md` D2).
        if !install_physmap(new_pgd, arch_common::PhysAccess::Physmap) {
            return 0;
        }

        new_pgd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frame_default_is_zeroed() {
        let f = frame_default();
        assert_eq!(f[0], 0);
        assert_eq!(f[287], 0);
    }

    #[test]
    fn test_read_write_frame_field_roundtrip() {
        let mut f = frame_default();
        unsafe {
            write_frame_field(&mut f, 0, 0xDEADBEEF_CAFEBABE);
        }
        let val = unsafe { read_frame_field(&f, 0) };
        assert_eq!(val, 0xDEADBEEF_CAFEBABE);
    }

    #[test]
    fn test_pt_levels() {
        assert_eq!(pt_levels(), 4);
    }

    #[test]
    fn test_pt_index() {
        assert_eq!(pt_index(0x4000, 0), 4);
        assert_eq!(pt_index(0x200000, 1), 1);
        assert_eq!(pt_index(0x40000000, 2), 1);
    }

    #[test]
    fn test_pte_writability_helpers_roundtrip() {
        let rw = crate::pte::PTE_VALID
            | crate::pte::PTE_TYPE
            | crate::pte::PTE_AP_EL0_RW
            | crate::pte::PTE_AF
            | crate::pte::PTE_SH_INNER
            | crate::pte::PTE_NG;
        let ro = pte_set_readonly(rw);
        // Read-only form: AP[2:1] = 0b11, everything else preserved.
        assert!(!pte_is_writable(ro));
        assert!(pte_is_user(ro), "EL1/0 RO leaves are still EL0-accessible");
        assert_eq!(ro & !crate::pte::PTE_AP_MASK, rw & !crate::pte::PTE_AP_MASK);
        assert_eq!(ro & crate::pte::PTE_AP_MASK, crate::pte::PTE_AP_RO);
        // Back to writable: AP[2:1] = 0b01, everything else preserved.
        let back = pte_set_writable(ro);
        assert!(pte_is_writable(back));
        assert_eq!(back, rw);
        // EL1-only pages are not user pages and not writable by the helpers.
        let el1 = crate::pte::PTE_VALID | crate::pte::PTE_TYPE | crate::pte::PTE_AF;
        assert!(!pte_is_user(el1));
        assert!(!pte_is_writable(el1));
        assert!(pte_is_writable(pte_set_writable(el1)));
    }

    #[test]
    fn test_pte_user_owned_includes_cow_leaves() {
        let _guard = crate::alloc::WINDOW_TEST_LOCK.lock();
        let frame = 0x40_0000_0000u64;
        crate::alloc::set_alias_window(0, 0);
        let rw = crate::pte::PTE_VALID
            | crate::pte::PTE_TYPE
            | crate::pte::PTE_AP_EL0_RW
            | crate::pte::PTE_AF
            | crate::pte::PTE_SH_INNER
            | crate::pte::PTE_NG;
        // RW and RO (COW) user leaves are both owned; EL1-only is not.
        assert!(pte_user_owned(crate::pte::make_pte(frame, rw), 0x2000_0000));
        assert!(
            pte_user_owned(
                crate::pte::make_pte(frame, pte_set_readonly(rw)),
                0x2000_0000
            ),
            "COW leaf (AP=11) must still be user-owned for teardown"
        );
        assert!(!pte_user_owned(
            crate::pte::make_pte(frame, crate::pte::PTE_VALID | crate::pte::PTE_TYPE),
            0x2000_0000
        ));
    }
}
