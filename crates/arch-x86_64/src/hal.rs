//! x86_64 HAL implementation.
//!
//! Provides all the functions declared in `kernel::hal` for the x86_64
//! architecture. These are called from arch-independent kernel code.

use core::sync::atomic::Ordering;

/// Initialize x86_64 architecture subsystem (IDT, MSRs, cpulocals, etc.).
pub fn init() {
    crate::init();
}

// Re-export arch-specific types for kernel use.
pub use crate::frame::TrapFrame;
pub use crate::mcontext::Mcontext;

const COM1_DATA: u16 = 0x3F8;
const COM1_LSR: u16 = 0x3FD; // Line Status Register
const LSR_DR: u8 = 0x01; // Data Ready bit

/// Write a single byte to the COM1 serial port.
pub fn serial_write_byte(byte: u8) {
    unsafe {
        // Wait for Transmitter Holding Register Empty (LSR bit 5 = 0x20)
        // This is REQUIRED because the UART's THR is a single-byte register.
        // Writing without waiting causes data corruption when multiple
        // bytes are written in rapid succession (e.g., shell echo loop).
        let lsr_port: u16 = COM1_DATA + 5;
        loop {
            let lsr: u8;
            core::arch::asm!(
                "in al, dx",
                out("al") lsr,
                in("dx") lsr_port,
                options(nostack),
            );
            if lsr & 0x20 != 0 {
                break;
            }
        }
        core::arch::asm!(
            "out dx, al",
            in("dx") COM1_DATA,
            in("al") byte,
            options(nostack),
        );
    }
}

/// Read a single byte from COM1, blocking until data is available.
pub fn serial_read_byte() -> u8 {
    loop {
        if let Some(byte) = serial_try_read_byte() {
            return byte;
        }
        // Spin-hint to yield to hyperthread on hypervisors.
        unsafe {
            core::arch::asm!("pause", options(nomem, nostack));
        }
    }
}

/// Non-blocking check: is a byte available on COM1?
pub fn serial_byte_available() -> bool {
    let lsr: u8;
    unsafe {
        core::arch::asm!(
            "in al, dx",
            out("al") lsr,
            in("dx") COM1_LSR,
            options(nostack),
        );
    }
    lsr & LSR_DR != 0
}

/// Non-blocking poll: returns a byte if available from COM1.
pub fn poll_console() -> Option<u8> {
    serial_try_read_byte()
}

/// Disable interrupts (IF) and return whether they were enabled.
///
/// Pairs with `irq_restore`. x86 syscalls already run with IF=0 (SF_MASK)
/// and the ISRs run with IF=0, so there is nothing to mask — the riscv
/// port needs the real version (U-mode traps re-enable SIE).
#[inline]
pub fn irq_save() -> bool {
    false
}

/// Enable maskable interrupts (set RFLAGS.IF).
///
/// Used at a documented safe point where the sender has dropped the BKL and
/// must be able to take a pending IPI while it waits for a remote
/// acknowledgement. Unlike [`irq_save`], this really toggles IF; the kernel
/// entry paths rely on IF being clear, so callers restore that with
/// [`arch_disable_irqs`] before reacquiring the BKL.
///
/// # Safety
///
/// Ring 0 only.
pub unsafe fn arch_enable_irqs() {
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack));
    }
}

/// Disable maskable interrupts (clear RFLAGS.IF).
///
/// Pairs with [`arch_enable_irqs`].
///
/// # Safety
///
/// Ring 0 only.
pub unsafe fn arch_disable_irqs() {
    unsafe {
        core::arch::asm!("cli", options(nomem, nostack));
    }
}

/// Restore interrupts to the state reported by `irq_save`. No-op on x86
/// (see `irq_save`).
#[inline]
pub fn irq_restore(_enabled: bool) {}

/// Arch-specific CPU idle: PAUSE busy-wait with interrupts disabled.
///
/// The console read wait (`ser_input::read_blocking`) spins with IF=0, so
/// no interrupt can disturb the blocked syscall. The original `sti;hlt`
/// variant (matching AArch64/RISC-V's halt-wait) lets the timer ISR fire
/// mid-syscall; the per-tick quantum accounting (`proc_no_time` →
/// RTS_NO_QUANTUM) then corrupts the blocked console read's return path,
/// and the tty server starts issuing aborted `read(0)` syscalls that return
/// 0x00 — the console floods with ECHOCTL "^@" and command output is lost.
/// The PAUSE spin is safe with the GPR-clobber-free ISR returns below: the
/// ud2 crashes (the original motivation for the halt) came from those ISRs
/// clobbering rcx/r11, not from the spin itself.
///
/// The kernel-mode return paths of the timer/serial ISRs used to clobber
/// rcx/r11 (the RIP was popped into rcx to rebuild the return), which
/// corrupted the interrupted kernel code — the console-read loop's buffer
/// pointer in rcx made try_read write the byte into kernel text. The ISRs
/// now rebuild the return on the stack without touching any GPR, so the
/// PAUSE spin is safe.
pub fn cpu_idle() {
    unsafe {
        core::arch::asm!("pause", options(nomem, nostack));
    }
}

/// Stop this CPU's local LAPIC timer before an idle wait.
///
/// The BSP's clock is the PIT, which never stops, so only
/// `kernel::smp::idle_timer_stop` calls this and only for an AP.
///
/// # Safety
///
/// Called on the calling CPU with interrupts disabled.
pub unsafe fn stop_local_timer() {
    unsafe { crate::apic::stop_lapic_timer() };
}

/// Rearm the local LAPIC timer after an idle wait.
///
/// A zero calibrated count means the BSP's calibration failed and the AP never
/// started its timer, so there is nothing to rearm.
///
/// # Safety
///
/// Called on the calling CPU with interrupts disabled.
pub unsafe fn rearm_local_timer() {
    let count = crate::apic::lapic_periodic_count();
    if count != 0 {
        unsafe { crate::apic::start_lapic_timer(crate::interrupt::VECTOR_TIMER, count, true) };
    }
}

/// Try to read a byte from COM1 without blocking.
fn serial_try_read_byte() -> Option<u8> {
    if !serial_byte_available() {
        return None;
    }
    let byte: u8;
    unsafe {
        core::arch::asm!(
            "in al, dx",
            out("al") byte,
            in("dx") COM1_DATA,
            options(nostack),
        );
    }
    Some(byte)
}

/// Read the x86_64 timestamp counter (TSC).
pub fn read_cycles() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack),
        );
    }
    (lo as u64) | ((hi as u64) << 32)
}

/// Halt the CPU with interrupts disabled. Never returns.
pub fn halt() -> ! {
    loop {
        unsafe {
            core::arch::asm!("cli; hlt", options(nomem, nostack));
        }
    }
}

/// CPU relax hint.
#[inline]
pub fn pause() {
    unsafe {
        core::arch::asm!("pause", options(nomem, nostack));
    }
}

use core::ffi::c_void;

/// Set the per-CPU current process pointer (stored in `cpulocals`).
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be null.
pub unsafe fn set_current_proc(proc: *mut c_void) {
    unsafe {
        crate::cpulocals::set_cpulocal_proc_ptr(proc);
    }
}

/// Get the per-CPU current process pointer.
pub fn current_proc() -> *mut c_void {
    unsafe { crate::cpulocals::get_cpulocal_proc_ptr() }
}

/// Initialize per-CPU local storage.
///
/// # Safety
///
/// Must be called once during early boot on the BSP.
pub unsafe fn init_cpulocals() {
    unsafe { crate::cpulocals::init_cpulocals() }
}

/// Maximum number of logical CPUs the per-CPU storage supports.
pub fn max_cpus() -> usize {
    crate::cpulocals::MAX_CPUS
}

/// Logical id of the calling CPU.
///
/// Milestone M0 always returns 0. Milestone M2 replaces the underlying mapping
/// with the APIC-id-to-logical translation. This is distinct from `cpu_id`,
/// which reports the hardware APIC id.
pub fn current_cpu_id() -> u32 {
    crate::cpulocals::current_cpu_index() as u32
}

/// Ring the schedule-IPI vector on the CPU whose hardware APIC id is `addr`.
///
/// # Safety
///
/// The caller must hold the BKL or have established the ordering that makes the
/// target's run queue visible. The local APIC and this vector's IDT entry must
/// already be installed (the boot path does both before any AP is started). The
/// delivery status is intentionally ignored: a missed IPI does not block the
/// sender, which is the contract the generic [`kernel::smp::smp_schedule`] wants.
pub unsafe fn arch_send_smp_schedule_ipi(addr: u32) {
    // SAFETY: the caller guarantees the IPI subsystem is initialised.
    unsafe {
        crate::apic::send_ipi(addr, crate::apic::IPI_VECTOR_SCHED);
    }
}

/// Ring the TLB-shootdown vector on the CPU whose hardware APIC id is `addr`.
///
/// # Safety
///
/// The caller must hold the BKL (the generic `smp_tlb_shootdown` does) and the
/// local APIC plus this vector's IDT entry must already be installed. As with
/// the schedule IPI, a missed delivery is deliberately ignored: the sender is
/// bounded and reports the miss through its acknowledgement count.
pub unsafe fn arch_send_tlb_ipi(addr: u32) {
    // SAFETY: the caller guarantees the IPI subsystem is initialised.
    unsafe {
        crate::apic::send_ipi(addr, crate::apic::IPI_VECTOR_TLB);
    }
}

/// `CpuLocalVars` for logical CPU `cpu`, or null when `cpu` is out of range.
fn cpu_vars(cpu: u32) -> *mut crate::cpulocals::CpuLocalVars {
    // SAFETY: `cpu_local_vars` range-checks the index and returns null when it
    // is out of bounds, so nothing is dereferenced here.
    unsafe { crate::cpulocals::cpu_local_vars(cpu as usize) }
}

/// Get the run queue head array for logical CPU `cpu`.
///
/// Returns null when `cpu` is out of range (no panic).
pub fn sched_run_q_head_cpu(cpu: u32) -> *mut [*mut core::ffi::c_void; 16] {
    let vars = cpu_vars(cpu);
    if vars.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `vars` is non-null and points at a valid static `CpuLocalVars`.
    unsafe { &raw mut (*vars).run_q_head }
}

/// Get the run queue tail array for logical CPU `cpu`.
///
/// Returns null when `cpu` is out of range (no panic).
pub fn sched_run_q_tail_cpu(cpu: u32) -> *mut [*mut core::ffi::c_void; 16] {
    let vars = cpu_vars(cpu);
    if vars.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `vars` is non-null and points at a valid static `CpuLocalVars`.
    unsafe { &raw mut (*vars).run_q_tail }
}

/// Get the current process pointer for logical CPU `cpu`.
///
/// Returns null when `cpu` is out of range (no panic).
pub fn sched_current_proc_cpu(cpu: u32) -> *mut core::ffi::c_void {
    let vars = cpu_vars(cpu);
    if vars.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `vars` is non-null and points at a valid static `CpuLocalVars`.
    unsafe { (*vars).proc_ptr }
}

/// Get the billable process pointer for logical CPU `cpu`.
///
/// Returns null when `cpu` is out of range (no panic).
pub fn sched_bill_proc_cpu(cpu: u32) -> *mut core::ffi::c_void {
    let vars = cpu_vars(cpu);
    if vars.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `vars` is non-null and points at a valid static `CpuLocalVars`.
    unsafe { (*vars).bill_ptr }
}

/// Set the billable process pointer for logical CPU `cpu`.
///
/// Out-of-range `cpu` is a no-op (no panic).
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be null, and no other CPU may be
/// mutating this CPU's variables concurrently.
pub unsafe fn sched_set_bill_proc_cpu(cpu: u32, proc: *mut core::ffi::c_void) {
    let vars = cpu_vars(cpu);
    if vars.is_null() {
        return;
    }
    // SAFETY: `vars` points at this CPU's static storage.
    unsafe {
        (*vars).bill_ptr = proc;
    }
}

/// Whether logical CPU `cpu` is idle.
///
/// Returns false when `cpu` is out of range (no panic).
pub fn sched_cpu_is_idle(cpu: u32) -> bool {
    let vars = cpu_vars(cpu);
    if vars.is_null() {
        return false;
    }
    // SAFETY: `vars` is non-null and points at a valid static `CpuLocalVars`.
    unsafe { (*vars).cpu_is_idle.load(Ordering::Relaxed) != 0 }
}

/// Set whether logical CPU `cpu` is idle.
///
/// Out-of-range `cpu` is a no-op (no panic).
///
/// # Safety
///
/// No other CPU may be mutating this CPU's variables concurrently; callers hold
/// the BKL or own this CPU.
pub unsafe fn sched_set_cpu_idle(cpu: u32, idle: bool) {
    let vars = cpu_vars(cpu);
    if vars.is_null() {
        return;
    }
    // SAFETY: `vars` points at this CPU's static storage.
    unsafe {
        (*vars)
            .cpu_is_idle
            .store(i32::from(idle), Ordering::Relaxed);
    }
}

/// Get the run queue head array for the calling CPU.
pub fn sched_run_q_head() -> *mut [*mut core::ffi::c_void; 16] {
    sched_run_q_head_cpu(current_cpu_id())
}

/// Get the run queue tail array for the calling CPU.
pub fn sched_run_q_tail() -> *mut [*mut core::ffi::c_void; 16] {
    sched_run_q_tail_cpu(current_cpu_id())
}

/// Number of scheduling priority queues (16).
pub fn sched_nr_queues() -> usize {
    crate::cpulocals::NR_SCHED_QUEUES
}

/// Get the current process pointer (scheduler context).
pub fn sched_current_proc() -> *mut core::ffi::c_void {
    sched_current_proc_cpu(current_cpu_id())
}

/// Get the billable process pointer.
pub fn sched_bill_proc() -> *mut core::ffi::c_void {
    sched_bill_proc_cpu(current_cpu_id())
}

/// Set the billable process pointer.
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be null.
pub unsafe fn sched_set_bill_proc(proc: *mut core::ffi::c_void) {
    unsafe { sched_set_bill_proc_cpu(current_cpu_id(), proc) }
}

/// Get the current process pointer (SMP context).
pub fn smp_proc_ptr() -> *mut core::ffi::c_void {
    unsafe { crate::cpulocals::get_cpulocal_proc_ptr() }
}

/// Set the current process pointer (SMP context).
///
/// # Safety
///
/// `proc` must point to a valid `Proc` or be null.
pub unsafe fn smp_set_proc_ptr(proc: *mut core::ffi::c_void) {
    unsafe { crate::cpulocals::set_cpulocal_proc_ptr(proc) }
}

/// Halt the CPU (single `hlt` instruction, no infinite loop).
pub fn hlt() {
    unsafe {
        core::arch::asm!("sti; hlt", options(nomem, nostack));
    }
}

/// Read the TSC (timestamp counter).
pub fn read_tsc() -> u64 {
    crate::hw::read_tsc()
}

/// Read the per-CPU TSC context-switch timestamp.
///
/// # Safety
///
/// CPU locals must be initialized.
pub unsafe fn read_tsc_ctr_switch() -> u64 {
    unsafe { crate::cpulocals::CPU_LOCAL_STORAGE.tsc_ctr_switch() }
}

/// Write the per-CPU TSC context-switch timestamp.
///
/// # Safety
///
/// CPU locals must be initialized.
pub unsafe fn write_tsc_ctr_switch(val: u64) {
    unsafe { crate::cpulocals::CPU_LOCAL_STORAGE.set_tsc_ctr_switch(val) }
}

/// Release the FPU for a process.
///
/// # Safety
///
/// `proc` must point to a valid `Proc` that owns the FPU state.
pub unsafe fn release_fpu(proc: *mut core::ffi::c_void) {
    unsafe { crate::hw::release_fpu(proc) }
}

/// Set the calling thread's FS base (the x86_64 thread pointer for TLS).
///
/// # Safety
///
/// `tls` must be a valid user-space address in the current process, or 0.
pub unsafe fn set_tls_current(tls: u64) {
    unsafe { crate::asm::set_tls_current(tls) }
}

/// Flush the entire TLB.
///
/// # Safety
///
/// Must be called after page table modifications.
pub unsafe fn tlb_flush() {
    unsafe { crate::asm::tlb_flush() }
}

/// A simple spinlock backed by an atomic flag.
pub struct Spinlock(core::sync::atomic::AtomicBool);

impl Spinlock {
    /// Create a new unlocked spinlock.
    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicBool::new(false))
    }

    /// Acquire the spinlock, spinning until it is available.
    pub fn acquire(&self) {
        while self
            .0
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // Spin-hint
            unsafe {
                core::arch::asm!("pause", options(nomem, nostack));
            }
        }
    }

    /// Release the spinlock.
    pub fn release(&self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Default for Spinlock {
    fn default() -> Self {
        Self::new()
    }
}

/// Acquire the Big Kernel Lock (BKL).
///
/// # Safety
///
/// Must be paired with a subsequent `bkl_unlock()`. Nested locking is
/// not supported and will deadlock.
pub unsafe fn bkl_lock() {
    unsafe { crate::spinlock::bkl_lock() }
}

/// Release the Big Kernel Lock (BKL).
///
/// # Safety
///
/// Must be called from the same context that acquired the lock.
pub unsafe fn bkl_unlock() {
    unsafe { crate::spinlock::bkl_unlock() }
}

/// Enter the Big Kernel Lock, tracking per-CPU recursion.
///
/// Callers must have interrupts already disabled: the ticket must not be taken
/// while a same-CPU interrupt could ask for it. Every x86 kernel entry arrives
/// with IF=0 (interrupt gate, or the syscall `SFMASK`), so this is the first
/// call in the C handler. A CPU that already holds the lock, which is a
/// same-CPU interrupt inside kernel code, only bumps the depth and never spins
/// against itself.
///
/// # Safety
///
/// Must be paired with `bkl_exit`, or with `bkl_release_all` on a path that
/// abandons the kernel stack (x86 `restore`).
pub unsafe extern "C" fn bkl_enter() {
    let d = crate::cpulocals::bkl_depth();
    if d == 0 {
        // SAFETY: the depth was 0, so this CPU does not hold the lock.
        unsafe { bkl_lock() };
    }
    crate::cpulocals::set_bkl_depth(d + 1);
}

/// Leave the Big Kernel Lock, releasing it when the last depth exits.
///
/// # Safety
///
/// Must match an earlier `bkl_enter` on this CPU.
pub unsafe extern "C" fn bkl_exit() {
    let d = crate::cpulocals::bkl_depth();
    debug_assert!(d > 0, "bkl_exit without a matching bkl_enter");
    let d = d - 1;
    crate::cpulocals::set_bkl_depth(d);
    if d == 0 {
        // SAFETY: the depth reached 0, so this CPU holds the lock.
        unsafe { bkl_unlock() };
    }
}

/// Drop the full Big Kernel Lock depth and unlock once if it was held.
///
/// Used by x86 `restore`, which abandons the kernel stack without unwinding the
/// matching `bkl_enter` frames. It unlocks only when the depth was non-zero, so
/// resuming a context that never held the lock leaves the ticket untouched.
///
/// # Safety
///
/// Only for a path that will not run the matching `bkl_exit` calls.
pub unsafe extern "C" fn bkl_release_all() {
    if crate::cpulocals::bkl_depth() != 0 {
        crate::cpulocals::set_bkl_depth(0);
        // SAFETY: the depth was non-zero, so this CPU holds the lock.
        unsafe { bkl_unlock() };
    }
}

// x86_64 TrapFrame byte offsets (each field is 8 bytes):
//   0: rax,   8: rbx,  16: rcx,  24: rdx,  32: rsi,  40: rdi
//  48: r8,   56: r9,   64: r10,  72: r11,  80: r12,  88: r13
//  96: r14, 104: r15, 112: cs,  120: ss,  128: ds,  136: es
// 144: fs,  152: gs,  160: rip, 168: rsp, 176: rflags
// Total: 184 bytes.

/// Offset of a specific syscall argument register.
const fn arg_offset(i: usize) -> usize {
    match i {
        0 => 40, // rdi
        1 => 32, // rsi
        2 => 24, // rdx
        3 => 64, // r10
        4 => 48, // r8
        5 => 56, // r9
        _ => 0,
    }
}

/// Read a u64 from a byte offset in the frame.
///
/// # Safety
///
/// `offset` must be < 248 (so offset + 8 <= 256). The caller must ensure
/// that the frame contains valid data at this offset.
pub unsafe fn read_frame_field(frame: &[u8; 256], offset: usize) -> u64 {
    u64::from_ne_bytes(frame[offset..offset + 8].try_into().unwrap())
}

/// Write a u64 to a byte offset in the frame.
///
/// # Safety
///
/// `offset` must be < 248 (so offset + 8 <= 256). The caller must ensure
/// that the frame is writable and contains valid register state.
pub unsafe fn write_frame_field(frame: &mut [u8; 256], offset: usize, val: u64) {
    if offset > 248 {
        panic!(
            "write_frame_field: offset {} out of range (max 248)",
            offset
        );
    }
    let bytes = val.to_ne_bytes();
    for (i, b) in bytes.iter().enumerate() {
        unsafe {
            core::ptr::write_volatile(frame.as_mut_ptr().add(offset + i), *b);
        }
    }
}

/// Set up register frame for a new process via exec(2).
/// Writes entry point, stack pointer, and arch-specific status flags.
///
/// `main_hdr` is the VA of the main program's ELF header page when a
/// `PT_INTERP` loader runs first, and 0 for a static image. It travels in
/// `r9`, which `exec_init_regs` would otherwise leave at whatever the
/// replaced image happened to hold — the loader's `_start` reads it, so it is
/// always written rather than only on the dynamic path.
///
/// # Safety
///
/// `frame` must be a valid, writable `[u8; 256]` trap frame.
pub unsafe fn exec_init_regs(
    frame: &mut [u8; 256],
    entry: u64,
    sp: u64,
    _argc: u64,
    _argv: u64,
    main_hdr: u64,
) {
    unsafe {
        write_frame_field(frame, 0, sp); // rax = 0 (convention)
        write_frame_field(frame, 16, entry); // rcx = entry (syscall convention)
        write_frame_field(frame, 160, entry); // dedicated rip slot = entry
        write_frame_field(frame, 40, sp); // rdi = sp
        write_frame_field(frame, 56, main_hdr); // r9 = loader's second argument
        write_frame_field(frame, 72, 0x0202); // r11 = user-mode (IF|IOPL=0)
        write_frame_field(frame, 176, 0x0202); // dedicated rflags slot = PSL_USERSET
        write_frame_field(frame, 168, sp); // rsp = sp
        write_frame_field(frame, 184, 0x001B); // resume CS = user code (restore() picks the mode from its RPL)
        core::arch::asm!("mfence", options(nostack, preserves_flags));
    }
}

/// Read syscall argument `i` (0-5) from a raw TrapFrame.
///
/// # Safety
///
/// `i` must be 0-5. The frame must contain valid register data.
pub unsafe fn read_syscall_arg(frame: &[u8; 256], i: usize) -> u64 {
    unsafe { read_frame_field(frame, arg_offset(i)) }
}

/// Write the syscall return value into a raw TrapFrame (rax).
///
/// # Safety
///
/// `frame` must point to a writable register save area.
pub unsafe fn write_retval(frame: &mut [u8; 256], val: u64) {
    unsafe { write_frame_field(frame, 0, val) }
}

/// Read the syscall number from a raw TrapFrame (rax).
///
/// # Safety
///
/// `frame` must point to a valid register save area.
pub unsafe fn read_syscall_nr(frame: &[u8; 256]) -> u64 {
    unsafe { read_frame_field(frame, 0) }
}

/// Read the instruction pointer from a raw TrapFrame (rip).
///
/// # Safety
///
/// `frame` must point to a valid register save area.
pub unsafe fn read_frame_ip(frame: &[u8; 256]) -> u64 {
    unsafe { read_frame_field(frame, 160) }
}

/// Write the instruction pointer into a raw TrapFrame (rip).
///
/// # Safety
///
/// `frame` must point to a writable register save area.
pub unsafe fn write_frame_ip(frame: &mut [u8; 256], ip: u64) {
    unsafe { write_frame_field(frame, 160, ip) }
}

/// Set the initial register state for a new process (exec entry).
///
/// On x86_64 with `sysretq`:
/// - RCX (offset 16) = entry (loaded as RIP by sysretq)
/// - R11 (offset 72) = RFLAGS (PSL_USERSET = 0x0202)
/// - RSP (offset 168) = stack pointer
/// - RDI (offset 40) = first argument (convention: arg0)
///
/// # Safety
///
/// `frame` must point to a writable, zeroed register save area.
pub unsafe fn set_initial_regs(frame: &mut [u8; 256], entry: u64, sp: u64, arg: u64) {
    unsafe {
        write_frame_field(frame, 16, entry); // rcx = entry (syscall convention)
        write_frame_field(frame, 160, entry); // dedicated rip slot = entry
        write_frame_field(frame, 72, 0x0202); // r11 = PSL_USERSET
        write_frame_field(frame, 176, 0x0202); // dedicated rflags slot = PSL_USERSET
        write_frame_field(frame, 168, sp); // rsp
        write_frame_field(frame, 40, arg); // rdi = arg0
        write_frame_field(frame, 184, 0x001B); // resume CS = user code (restore() picks the mode from its RPL)
    }
}

/// Copy a raw TrapFrame from one byte array to another.
///
/// # Safety
///
/// `dst` and `src` must not overlap. Both must point to valid register data.
pub unsafe fn copy_frame(dst: &mut [u8; 256], src: &[u8; 256]) {
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr(), 256);
    }
}

// Signal-delivery sigframe.
//
// x86_64 layout (296 bytes, arch_common::consts::sigframe):
//   [0..8)     trampoline (the handler's return address — `ret` pops it)
//   [8..264)   saved p_reg (the full 256-byte register file)
//   [264..280) signal mask to restore on sigreturn
//   [280..284) signal number
//   [288..296) SC_MAGIC
// The frame address is the scp; after the handler's `ret`, RSP = scp + 8,
// so the trampoline computes scp = RSP - 8.

/// Size of the signal frame on the target's stack.
pub const fn sigframe_size() -> usize {
    arch_common::consts::sigframe::SIZE
}

/// Compute the frame address below a saved stack pointer.
///
/// x86_64 SysV requires RSP ≡ 8 (mod 16) at function entry (the handler
/// runs as if called with its return address on the stack), so the frame
/// base sits 8 bytes below the 16-aligned slot.
pub const fn sigframe_addr(old_sp: u64) -> u64 {
    ((old_sp - arch_common::consts::sigframe::SIZE as u64) & !0xF) + 8
}

/// Read the user stack pointer from a saved frame (rsp@168).
///
/// # Safety
///
/// `frame` must contain valid saved register state.
pub unsafe fn read_frame_sp(frame: &[u8; 256]) -> u64 {
    unsafe { read_frame_field(frame, 168) }
}

/// Build a signal frame in `dst` from the saved registers.
///
/// x86_64 stores the trampoline at `[0..8)` — the slot the handler's `ret`
/// pops as its return address; `frame_addr` is unused (the trampoline
/// derives the frame base as RSP - 8 after the handler returns).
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
    trampoline: u64,
    _frame_addr: u64,
) {
    use arch_common::consts::sigframe as sf;
    dst[0..8].copy_from_slice(&trampoline.to_ne_bytes());
    dst[sf::REGS_OFF..sf::REGS_OFF + 256].copy_from_slice(saved);
    dst[sf::MASK_OFF..sf::MASK_OFF + 16].copy_from_slice(mask);
    dst[sf::SIGNAL_OFF..sf::SIGNAL_OFF + 4].copy_from_slice(&signo.to_ne_bytes());
    dst[sf::MAGIC_OFF..sf::MAGIC_OFF + 8]
        .copy_from_slice(&arch_common::consts::SC_MAGIC.to_ne_bytes());
}

/// Point a saved frame at the signal handler: RIP = handler, RSP = frame,
/// RDI = signo (SysV arg 0), RSI = scp (for the trampoline). The trampoline
/// address is already stored at the frame base by `build_sigframe`.
///
/// # Safety
///
/// `p_reg` must point to valid saved register state.
pub unsafe fn sigframe_set_entry(
    p_reg: &mut [u8; 256],
    handler: u64,
    frame: u64,
    signo: u32,
    _trampoline: u64,
) {
    unsafe {
        write_frame_field(p_reg, 160, handler); // rip
        write_frame_field(p_reg, 168, frame); // rsp
        write_frame_field(p_reg, 40, signo as u64); // rdi = signo
        write_frame_field(p_reg, 32, frame); // rsi = scp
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

/// Zero-initialize a TrapFrame.
pub fn frame_default() -> [u8; 256] {
    [0u8; 256]
}

/// Initialize a process's TrapFrame via the arch-specific init routine.
///
/// # Safety
///
/// `frame` must point to a writable register save area. `name` must be a
/// valid byte slice. `entry`, `stack`, and `ps_str` must be valid addresses.
pub unsafe fn arch_proc_init(
    frame: &mut [u8; 256],
    entry: u64,
    stack: u64,
    name: &[u8],
    ps_str: u64,
) {
    unsafe {
        // Reinterpret the byte array as a TrapFrame pointer for the existing
        // arch_proc_init function.
        let tf = frame.as_mut_ptr() as *mut crate::frame::TrapFrame;
        crate::arch_proc::arch_proc_init(tf, entry, stack, name, ps_str);
        write_frame_field(frame, 184, 0x001B); // resume CS = user code (restore() picks the mode from its RPL)
    }
}

/// Build an Mcontext from a raw TrapFrame (for do_getmcontext).
///
/// # Safety
///
/// `frame` must point to a valid register save area.
pub unsafe fn trapframe_to_mcontext(frame: &[u8; 256]) -> crate::mcontext::Mcontext {
    use crate::mcontext::Mcontext;
    unsafe {
        let tf = frame.as_ptr() as *const crate::frame::TrapFrame;
        let src = &*tf;
        Mcontext {
            mc_rax: src.rax,
            mc_rbx: src.rbx,
            mc_rcx: src.rcx,
            mc_rdx: src.rdx,
            mc_rsi: src.rsi,
            mc_rdi: src.rdi,
            mc_rbp: 0, // not saved in TrapFrame
            mc_r8: src.r8,
            mc_r9: src.r9,
            mc_r10: src.r10,
            mc_r11: src.r11,
            mc_r12: src.r12,
            mc_r13: src.r13,
            mc_r14: src.r14,
            mc_r15: src.r15,
            mc_rip: src.rip,
            mc_rsp: src.rsp,
            mc_rflags: src.rflags,
            mc_cs: src.cs,
            mc_ss: src.ss,
            mc_ds: src.ds,
            mc_es: src.es,
            mc_fs: src.fs,
            mc_gs: src.gs,
            mc_fpstate: [0u8; 512],
        }
    }
}

/// Write an Mcontext into a raw TrapFrame (for do_setmcontext).
///
/// # Safety
///
/// `frame` must point to a writable register save area. `mc` must contain
/// valid register values.
pub unsafe fn mcontext_to_trapframe(frame: &mut [u8; 256], mc: &crate::mcontext::Mcontext) {
    unsafe {
        let tf = frame.as_mut_ptr() as *mut crate::frame::TrapFrame;
        let dst = &mut *tf;
        dst.rax = mc.mc_rax;
        dst.rbx = mc.mc_rbx;
        dst.rcx = mc.mc_rcx;
        dst.rdx = mc.mc_rdx;
        dst.rsi = mc.mc_rsi;
        dst.rdi = mc.mc_rdi;
        dst.r8 = mc.mc_r8;
        dst.r9 = mc.mc_r9;
        dst.r10 = mc.mc_r10;
        dst.r11 = mc.mc_r11;
        dst.r12 = mc.mc_r12;
        dst.r13 = mc.mc_r13;
        dst.r14 = mc.mc_r14;
        dst.r15 = mc.mc_r15;
        dst.rip = mc.mc_rip;
        dst.rsp = mc.mc_rsp;
        dst.rflags = mc.mc_rflags;
    }
}

/// Physical memory page size.
pub const PAGE_SIZE: u64 = 4096;
/// Number of bits for the page offset.
pub const PAGE_SHIFT: u64 = 12;
/// ELF machine identifier for this architecture (e_machine field).
pub const ELF_MACHINE: u16 = 62; // EM_X86_64
/// Size of FPU save area (FXSAVE/FXRSTOR format).
pub const FPU_STATE_SIZE: usize = 512;
/// Kernel base virtual address.
pub const KERNBASE: u64 = 0xFFFF8000_00000000u64;

/// Page table entry type (x86_64: 8-byte PTE with 4-level paging).
pub type PtEntry = u64;

/// Number of page table levels (x86_64: 4-level: PML4→PDPT→PD→PT).
pub const fn pt_levels() -> u32 {
    4
}

/// Extract the page table index at a given level.
/// Level 0 = PT (offset 12), level 1 = PD (offset 21),
/// level 2 = PDPT (offset 30), level 3 = PML4 (offset 39).
pub const fn pt_index(va: u64, level: u32) -> usize {
    ((va >> (12 + level * 9)) & 0x1FF) as usize
}

/// PTE flag: present / valid bit.
pub const fn pte_present() -> u64 {
    0x0000000000000001 // PG_P
}
/// PTE flag: writable.
pub const fn pte_writable() -> u64 {
    0x0000000000000002 // PG_RW
}
/// Whether a leaf PTE is writable.
pub const fn pte_is_writable(pte: u64) -> bool {
    (pte & pte_writable()) != 0
}
/// Set a leaf PTE writable.
pub const fn pte_set_writable(pte: u64) -> u64 {
    pte | pte_writable()
}
/// Replace the physical address of a leaf PTE, keeping every flag bit, including
/// the ones above the low 12 that `build_pte` does not carry (NX).
pub const fn pte_set_frame(pte: u64, pa: u64) -> u64 {
    (pte & !0x000FFFFFFFFFF000) | (pa & 0x000FFFFFFFFFF000)
}
/// Whether a leaf PTE is user-accessible.
pub const fn pte_is_user(pte: u64) -> bool {
    (pte & pte_user()) != 0
}
/// PTE flag: user-accessible.
pub const fn pte_user() -> u64 {
    0x0000000000000004 // PG_U
}
/// PTE flag: large page (2MB / 1GB).
pub const fn pte_large_page() -> u64 {
    0x0000000000000080 // PG_PS
}
/// PTE flag: global page (not flushed on CR3 write).
pub const fn pte_global() -> u64 {
    0x0000000000000100 // PG_G
}
/// Physical address page mask (bits 12-51).
pub const fn pte_frame_mask() -> u64 {
    0x000FFFFFFFFFF000 // PG_FRAME
}
/// Lower PTE flags mask (bits 0-11).
pub const fn pte_flags_mask() -> u64 {
    0x0000000000000FFF // PG_PTEMASK
}

/// Validate a physical address is within the identity-mapped range.
pub const fn pte_is_valid_phys(phys: u64) -> bool {
    // Must be within the boot identity map (0..32 GiB).
    phys < 0x8_0000_0000 && (phys >> 48) == 0
}

/// Flags for a non-leaf (branch) page table entry.
pub const fn pte_nonleaf_flags() -> u64 {
    pte_present() | pte_writable() | pte_user()
}

/// Fixed leaf flags for `map_page` (none on x86: PG_P is added by the
/// caller and PG_RW/PG_U come in the flags).
pub const fn pte_leaf_flags() -> u64 {
    0
}

/// Extract permission flags from a huge-page PTE when splitting into
/// sub-entries at `next_level` (0 = leaf 4KB, >0 = further non-leaf).
pub const fn pte_split_flags(source_pte: u64, next_level: u32) -> u64 {
    let mut flags = (source_pte & pte_flags_mask()) & !(pte_frame_mask() | pte_global());
    if next_level > 0 {
        flags |= pte_large_page();
    }
    flags
}

/// Mask of flags to exclude when extracting attributes from a PDE
/// being split into 4KB entries (pt_mapkernel path).
pub const fn pte_pd_split_exclude_mask() -> u64 {
    pte_frame_mask() | pte_large_page() | pte_global()
}

/// Mask of flags to clear on the replacement PDE after splitting
/// (pt_mapkernel path).
pub const fn pte_pd_split_clear_mask() -> u64 {
    pte_large_page() | pte_global()
}

/// Complete set of PTE flags for a user code/data page (exec mapping).
pub const fn pte_user_flags() -> u64 {
    pte_present() | pte_writable() | pte_user()
}

/// Build a page table entry from a physical address and flags.
///
/// x86_64: PTE stores the physical address directly in bits [51:12],
/// so this is just (pa & frame_mask) | (flags & flags_mask).
pub const fn build_pte(pa: u64, flags: u64) -> u64 {
    (pa & 0x000FFFFFFFFFF000) | (flags & 0xFFF)
}

/// Extract physical address from a PTE.
/// On x86_64, PTE stores the physical address directly in bits [51:12].
pub const fn pte_to_phys(pte: u64) -> u64 {
    pte & 0x000FFFFFFFFFF000
}

/// Decide whether a user leaf PTE at `va` maps a frame owned by the process.
///
/// x86 per-process tables split the boot identity 2MB blocks (copied with
/// PG_U set) into 4KB entries whose phys == va; those shared identity
/// frames must never be freed when a process exits. Real per-process
/// allocations (code/stack/brk) always map at a phys != va.
pub const fn pte_user_owned(pte: u64, va: u64) -> bool {
    let user_present = pte_present() | pte_user();
    (pte & user_present) == user_present && pte_to_phys(pte) != va
}

/// Kernel load virtual address (x86_64: identity-mapped at 0x200000).
pub const fn kern_vaddr() -> u64 {
    0x200000
}

/// User stack base virtual address (must be in RAM).
/// On x86_64 QEMU, RAM starts at 0, so 0x0FE00000 is valid.
pub const fn user_stack_base() -> u64 {
    0x0FE00000u64
}

/// User stack size in bytes.
pub const fn user_stack_size() -> usize {
    // 1MB: server binaries allocate large stack frames (e.g. pfs_main's
    // inlined init uses ~340KB) that underflow a 64KB stack into the
    // identity-mapped RAM below it. That region only exists when RAM is
    // >= 256 MiB (stack VA 0x0FE00000 + underflow), so give every process
    // a stack large enough for the biggest frame — same rationale as the
    // AArch64 HAL.
    0x100_000
}

/// Base of the userland brk heap: a 1 MiB window pre-mapped at exec,
/// grown upward through VM's brk. The mmap base (4 GiB) is the growth
/// limit, matching the historical minix-rt HEAP_LIMIT.
pub const fn user_heap_base() -> u64 {
    0x3FE00000u64
}

/// Exclusive upper bound for brk growth (the anonymous-mmap base).
pub const fn user_heap_limit() -> u64 {
    0x1_0000_0000
}

/// User-space scheduling priority for boot processes (C MINIX USER_Q).
pub const fn user_priority() -> i8 {
    arch_common::com::USER_PRIORITY as i8
}

/// User-space scheduling quantum for boot processes in ms (USER_QUANTUM).
pub const fn user_quantum_ms() -> u32 {
    200
}

/// Initial per-process CPU-time budget in timer cycles: quantum_ms × the
/// 2.5 GHz `cpu_set_freq` (200 ms × 2.5 GHz = 500M cycles).
pub const fn user_quantum_cycles() -> u64 {
    500_000_000
}

/// Base of the anonymous-mmap search range, at the top of the brk heap
/// (0x3FE00000..0x100000000) so heap growth and mmap never collide.
pub const fn mmap_base() -> u64 {
    0x1_0000_0000
}

/// Base of VM's temporary self-mapping range.
///
/// The "just below the arch user top" spot the other two ports use would land at the
/// top of a 64 GiB window, far from anything, and this port's mmap heap grows upward
/// from 4 GiB — so the scratch lives in the free gap above the loaded image instead:
/// the stack ends at `0x0FF0_0000` and the brk heap starts at `0x3FE0_0000`, leaving
/// that span for scratch mappings.
pub const fn vm_scratch_base() -> u64 {
    0x1000_0000
}

/// Page table flags (x86_64).
pub const MAP_PRESENT: u64 = 0x0000000000000001; // PG_P
pub const MAP_READ: u64 = 0; // x86 has no read bit; absence of PG_RW is read-only
pub const MAP_WRITE: u64 = 0x0000000000000002; // PG_RW
pub const MAP_USER: u64 = 0x0000000000000004; // PG_U
pub const MAP_EXEC: u64 = 0; // x86 has no execute bit; absence of PG_NX is executable
pub const MAP_NX: u64 = 0x8000000000000000; // PG_NX

/// Top of the user-accessible VA range.
///
/// Reduced from the canonical half's 128 TiB to 64 GiB so that the window is a range a
/// standing check can walk: everything the port places lives below the 4 GiB mmap base,
/// and a ceiling two orders of magnitude below where the identity map used to end is
/// also what makes a fault at a kernel-range VA fatal instead of something the
/// user-fault gate tries to resolve (`.notes/physmap.md` P4).
///
/// The port's user window is a *band* rather than `0..this`: the kernel image occupies
/// 2..34 MiB with the trampoline below it, so the window starts at the user base
/// (`0x0400_0000`, the spec's `--defsym=BASE_ADDRESS`) and the identity map is confined
/// to `[0, 0x0400_0000)` instead of the whole low range.
pub const MAX_USER_ADDRESS: u64 = 0x10_0000_0000;

/// Top of the kernel's identity map: `[0, identity_map_top())` is mapped VA == PA in every
/// address space, supervisor-only. It stops at the user base, so only the kernel image
/// (2..34 MiB) and the low frames below the base are reachable without a translation; a frame
/// above it goes through [`phys_to_virt`] (`.notes/physmap.md` P4).
pub const fn identity_map_top() -> u64 {
    0x0400_0000
}

/// Base of the kernel's physmap: the window through which a *physical*
/// address is reached as a pointer (`.notes/physmap.md`).
///
/// This kernel runs on the calling process's page tables, so any virtual
/// address it uses for physical memory is one a user window could also be
/// given. The physmap is the mapping that makes that impossible: it sits at
/// the start of the canonical upper half, above [`MAX_USER_ADDRESS`], and
/// nothing else is mapped there. `KNOWN_ISSUES.md` item 38 is what happens
/// without it — a kernel read of a physical frame landing inside the
/// sender's own image and returning zeros.
///
/// Equal to [`KERNBASE`], which is apt: this *is* the kernel's mapping of
/// physical memory, and the port has never used the high kernel base for
/// anything else.
pub const fn physmap_base() -> u64 {
    0xFFFF_8000_0000_0000
}

/// Bytes of physical address space the physmap covers, from physical 0.
///
/// The same 0..32 GiB span the identity map covers, so every frame and
/// every device BAR the kernel can name is reachable through it — including
/// the LAPIC at `0xFEE0_0000` and PCI BARs, which stop short of it.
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
/// blocks because that is how it is mapped, and the window must not wrap
/// the virtual address space.
const _: () = assert!(
    physmap_base() > MAX_USER_ADDRESS,
    "the physmap must be above every user address"
);
const _: () = assert!(
    physmap_base().is_multiple_of(1 << 30) && physmap_size().is_multiple_of(1 << 30),
    "the physmap is mapped in 1 GiB blocks"
);
const _: () = assert!(
    physmap_base() + physmap_size() > physmap_base(),
    "the physmap must not wrap the address space"
);

// The user layout stays inside the window, and the window stays below the physmap.
// Compile-time pins for `.notes/physmap.md` P4, alongside the ones above.
const _: () = assert!(0x0400_0000 < MAX_USER_ADDRESS, "the exec image base");
const _: () = assert!(0x0800_0000 < MAX_USER_ADDRESS, "the loader base");
const _: () = assert!(vm_scratch_base() < MAX_USER_ADDRESS, "VM's scratch base");
const _: () = assert!(user_heap_base() < MAX_USER_ADDRESS, "the heap base");
const _: () = assert!(user_heap_limit() <= MAX_USER_ADDRESS, "the heap limit");
const _: () = assert!(mmap_base() < MAX_USER_ADDRESS, "the mmap base");
const _: () = assert!(user_stack_base() < MAX_USER_ADDRESS, "the stack base");
const _: () = assert!(
    user_stack_base() + user_stack_size() as u64 <= MAX_USER_ADDRESS,
    "the stack top"
);

// The identity map stops at the user base, so it is one PD window and never reaches the window.
const _: () = assert!(
    identity_map_top() <= MAX_USER_ADDRESS,
    "the identity map must not cover the user window"
);
const _: () = assert!(identity_map_top() == 0x0400_0000, "the identity map stops at the user base");
const _: () = assert!(identity_map_top() <= 1 << 30, "the identity map fits one PD window");
const _: () = assert!(
    identity_map_top().is_multiple_of(0x20_0000),
    "the identity map is built from 2 MiB entries"
);

/// Get the boot page table root physical address.
pub fn boot_cr3() -> u64 {
    crate::BOOT_CR3.load(core::sync::atomic::Ordering::Relaxed)
}

/// Read the current CR3 value (page table root physical address).
///
/// # Safety
///
/// Must be called in ring 0.
pub unsafe fn read_cr3() -> u64 {
    unsafe { crate::asm::read_cr3() }
}

/// Write CR3 to switch page tables / flush TLB.
///
/// # Safety
///
/// `cr3` must point to a valid, identity-mapped page table.
pub unsafe fn write_cr3(cr3: u64) {
    unsafe { crate::asm::write_cr3(cr3) }
}

/// Flush a single page from the TLB.
///
/// # Safety
///
/// `va` must be a valid mapped virtual address.
pub unsafe fn tlb_flush_page(va: u64) {
    unsafe { crate::asm::invlpg(va) }
}

/// Clear the write bit in a leaf PTE for a given CR3 and VA.
/// Used by copy-on-write to make a page read-only.
///
/// # Safety
///
/// `cr3` must point to a valid page table, reached through the physmap: the kernel runs on the
/// calling process's tables, so a table's physical address is not a usable pointer. `va` must be a
/// mapped virtual address.
pub unsafe fn clear_rw(cr3: u64, va: u64) -> Result<(), PageNotMapped> {
    let pml4_idx = pt_index(va, 3);
    let pdpt_idx = pt_index(va, 2);
    let pd_idx = pt_index(va, 1);
    let pt_idx = pt_index(va, 0);

    unsafe {
        let pml4 = phys_to_virt(cr3) as *const u64;
        let pml4e = core::ptr::read(pml4.add(pml4_idx));
        if pml4e & pte_present() == 0 {
            return Err(PageNotMapped);
        }

        let pdpt = phys_to_virt(pml4e & pte_frame_mask()) as *const u64;
        let pdpte = core::ptr::read(pdpt.add(pdpt_idx));
        if pdpte & pte_present() == 0 {
            return Err(PageNotMapped);
        }
        if pdpte & pte_large_page() != 0 {
            return Err(PageNotMapped); // 1GB huge page
        }

        let pd = phys_to_virt(pdpte & pte_frame_mask()) as *mut u64;
        let pde = core::ptr::read(pd.add(pd_idx));
        if pde & pte_present() == 0 {
            return Err(PageNotMapped);
        }
        if pde & pte_large_page() != 0 {
            return Err(PageNotMapped); // 2MB huge page
        }

        let pt = phys_to_virt(pde & pte_frame_mask()) as *mut u64;
        let pte_ptr = pt.add(pt_idx);
        let pte_val = core::ptr::read(pte_ptr);
        if pte_val & pte_present() == 0 {
            return Err(PageNotMapped);
        }

        core::ptr::write(pte_ptr, pte_val & !pte_writable());
        tlb_flush_page(va);
    }

    Ok(())
}

/// Error returned when a page is not mapped.
#[derive(Debug, Clone, Copy)]
pub struct PageNotMapped;

impl core::fmt::Display for PageNotMapped {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "page not mapped")
    }
}

/// Read the page fault address (x86_64: CR2 register).
///
/// # Safety
///
/// Must be called from a page fault handler context.
pub unsafe fn read_fault_addr() -> u64 {
    unsafe { crate::asm::read_cr2() }
}

/// Read the current frame pointer (x86_64: RBP register).
pub fn read_frame_pointer() -> u64 {
    let fp: u64;
    unsafe {
        core::arch::asm!("mov {}, rbp", out(reg) fp, options(nomem, nostack));
    }
    fp
}

/// Return the current CPU ID (x86_64: APIC ID from CPUID leaf 1).
pub fn cpu_id() -> u32 {
    let (_, ebx, _, _) = unsafe { crate::asm::cpuid(1) };
    (ebx >> 24) & 0xFF // Initial APIC ID in bits 31:24
}

/// Whether port I/O is available on this architecture.
pub const fn has_port_io() -> bool {
    true
}

/// Whether fork(2) needs explicit RECEIVING/REPLY_PEND clearing on the child.
/// On RISC-V, PM's SENDNB to the child is skipped so flags must be cleared
/// directly. On x86_64, the reply delivery path handles this.
pub const fn fork_needs_child_flag_clear() -> bool {
    false
}

/// Read a byte from an I/O port.
///
/// # Safety
///
/// The port must be valid and accessible by the caller.
pub unsafe fn inb(port: u16) -> u8 {
    unsafe { crate::asm::inb(port) }
}
/// Write a byte to an I/O port.
///
/// # Safety
///
/// The port must be valid and accessible by the caller.
pub unsafe fn outb(port: u16, val: u8) {
    unsafe { crate::asm::outb(port, val) }
}
/// Read a word (2 bytes) from an I/O port.
///
/// # Safety
///
/// The port must be valid and accessible by the caller.
pub unsafe fn inw(port: u16) -> u16 {
    unsafe { crate::asm::inw(port) }
}
/// Write a word (2 bytes) to an I/O port.
///
/// # Safety
///
/// The port must be valid and accessible by the caller.
pub unsafe fn outw(port: u16, val: u16) {
    unsafe { crate::asm::outw(port, val) }
}
/// Read a long (4 bytes) from an I/O port.
///
/// # Safety
///
/// The port must be valid and accessible by the caller.
pub unsafe fn inl(port: u16) -> u32 {
    unsafe { crate::asm::inl(port) }
}
/// Write a long (4 bytes) to an I/O port.
///
/// # Safety
///
/// The port must be valid and accessible by the caller.
pub unsafe fn outl(port: u16, val: u32) {
    unsafe { crate::asm::outl(port, val) }
}
/// String input from an I/O port (byte) to a physical buffer.
///
/// # Safety
///
/// The port must be valid and accessible. `buf` must point to a valid
/// physical address with room for at least `count` bytes.
pub unsafe fn phys_insb(port: u16, buf: u64, count: usize) {
    unsafe { crate::asm::phys_insb(port, buf, count) }
}
/// String output to an I/O port (byte) from a physical buffer.
///
/// # Safety
///
/// The port must be valid and accessible. `buf` must point to a valid
/// physical address with room for at least `count` bytes.
pub unsafe fn phys_outsb(port: u16, buf: u64, count: usize) {
    unsafe { crate::asm::phys_outsb(port, buf, count) }
}
/// String input from an I/O port (word) to a physical buffer.
///
/// # Safety
///
/// The port must be valid and accessible. `buf` must point to a valid
/// physical address with room for at least `count` words.
pub unsafe fn phys_insw(port: u16, buf: u64, count: usize) {
    unsafe { crate::asm::phys_insw(port, buf, count) }
}
/// String output to an I/O port (word) from a physical buffer.
///
/// # Safety
///
/// The port must be valid and accessible. `buf` must point to a valid
/// physical address with room for at least `count` words.
pub unsafe fn phys_outsw(port: u16, buf: u64, count: usize) {
    unsafe { crate::asm::phys_outsw(port, buf, count) }
}

/// PCI configuration address port.
pub const PCI_ADDR_PORT: u16 = 0xCF8;
/// PCI configuration data port.
pub const PCI_DATA_PORT: u16 = 0xCFC;

/// Build a PCI config address.
#[inline]
pub fn pci_config_addr(bus: u8, dev: u8, func: u8, reg: u8) -> u32 {
    0x8000_0000
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | (reg as u32 & 0xFC)
}

/// Read 8 bits from PCI config space.
///
/// # Safety
///
/// Caller must ensure the PCI bus/device/function is valid and accessible.
pub unsafe fn pci_cfg_read8(bus: u8, dev: u8, func: u8, reg: u8) -> u8 {
    let addr = pci_config_addr(bus, dev, func, reg);
    unsafe {
        outl(PCI_ADDR_PORT, addr);
        let raw = inl(PCI_DATA_PORT);
        ((raw >> ((reg as u32 & 0x03) * 8)) & 0xFF) as u8
    }
}

/// Read 16 bits from PCI config space.
///
/// # Safety
///
/// Caller must ensure the PCI bus/device/function is valid and accessible.
pub unsafe fn pci_cfg_read16(bus: u8, dev: u8, func: u8, reg: u8) -> u16 {
    let addr = pci_config_addr(bus, dev, func, reg);
    unsafe {
        outl(PCI_ADDR_PORT, addr);
        let raw = inl(PCI_DATA_PORT);
        ((raw >> ((reg as u32 & 0x02) * 8)) & 0xFFFF) as u16
    }
}

/// Read 32 bits from PCI config space.
///
/// # Safety
///
/// Caller must ensure the PCI bus/device/function is valid and accessible.
pub unsafe fn pci_cfg_read32(bus: u8, dev: u8, func: u8, reg: u8) -> u32 {
    let addr = pci_config_addr(bus, dev, func, reg);
    unsafe {
        outl(PCI_ADDR_PORT, addr);
        inl(PCI_DATA_PORT)
    }
}

/// Write 32 bits to PCI config space.
///
/// # Safety
///
/// Caller must ensure the PCI bus/device/function is valid and writable.
pub unsafe fn pci_cfg_write32(bus: u8, dev: u8, func: u8, reg: u8, val: u32) {
    let addr = pci_config_addr(bus, dev, func, reg);
    unsafe {
        outl(PCI_ADDR_PORT, addr);
        outl(PCI_DATA_PORT, val);
    }
}

/// RTC CMOS index port.
pub const RTC_INDEX: u16 = 0x70;

/// Read a CMOS register value.
///
/// # Safety
///
/// Caller must ensure the CMOS register is valid and not concurrently accessed.
pub unsafe fn cmos_read(reg: u8) -> u8 {
    let val: u8;
    unsafe {
        core::arch::asm! {
            "out dx, al",
            "mov dl, 0x71",
            "in al, dx",
            inout("dx") RTC_INDEX => _,
            inout("al") reg => val,
            options(nomem, nostack),
        };
    }
    val
}

/// Write a value to a CMOS register.
///
/// # Safety
///
/// Caller must ensure the CMOS register is valid and not concurrently accessed.
pub unsafe fn cmos_write(reg: u8, val: u8) {
    unsafe {
        core::arch::asm! {
            "mov dx, 0x70",
            "mov al, al",
            "out dx, al",
            "mov dx, 0x71",
            "mov al, cl",
            "out dx, al",
            in("eax") reg as u32,
            in("ecx") val as u32,
            options(nomem, nostack, preserves_flags),
        };
    }
}

/// Full memory fence (serializes loads and stores).
///
/// # Safety
///
/// Must be paired with a corresponding fence or atomic operation
/// on the other side of the memory ordering.
pub unsafe fn mfence() {
    unsafe {
        core::arch::asm!("mfence", options(nostack, preserves_flags));
    }
}

/// Initialize the profiling clock. `rate_code` encodes the RTC divider.
/// `callback` is invoked on each tick. Returns the IRQ number (≥0) or <0 on
/// failure.
///
/// # Safety
///
/// The `callback` must remain valid for the lifetime of the profiling clock.
pub unsafe fn init_profile_clock(rate_code: u32, callback: unsafe extern "C" fn()) -> i32 {
    let irq = unsafe { crate::apic::arch_init_profile_clock(rate_code as u8) };
    if irq >= 0 {
        let vector = crate::interrupt::VECTOR_TIMER as u32 + irq as u32;
        let handler_fn = crate::apic::profile_clock_isr_entry as *const () as u64;
        unsafe {
            (*crate::idt::IDT.get()).set_handler(vector as usize, handler_fn, 0, 3);
        }
        unsafe { crate::apic::set_profile_clock_handler(callback) };
    }
    irq
}

/// Stop the profiling clock.
pub fn stop_profile_clock() {
    unsafe { crate::apic::arch_stop_profile_clock() }
}

// Stub linker symbols for builds without the kernel linker script.
// The linker script (`minix-raw.ld`) defines these from the sections.
// These stubs prevent unresolved symbol errors in dev/test builds —
// `not(target_os = "minix")` covers every host toolchain, not just Windows.
#[cfg(any(
    not(target_os = "minix"),
    all(target_os = "minix", not(target_vendor = "pc"))
))]
#[used]
#[unsafe(no_mangle)]
pub static __bss_start: u8 = 0;
#[cfg(any(
    not(target_os = "minix"),
    all(target_os = "minix", not(target_vendor = "pc"))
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

/// The pointer the fork walk uses for a frame: through the physmap, as everywhere else.
///
/// Host tests are the exception, as in `kernel::pagetable::table_ptr`: they have no physmap and
/// hand over the address of an ordinary buffer, so there the identity is what keeps a fixture
/// working at all.
#[inline]
fn fork_phys_ptr(pa: u64) -> *mut u64 {
    #[cfg(test)]
    let ptr = pa as *mut u64; // physmap-ok: host fixtures have no physmap; the arm below is the conversion
    #[cfg(not(test))]
    let ptr = phys_to_virt(pa) as *mut u64;
    ptr
}

/// Release every table page the fork walk created under `child`.
///
/// A failed fork has to give back the frames it took from the pool. It links each table into the
/// child as it allocates it, and the caller discards the whole child on failure, so without this
/// every table built before the failure is unreachable and unreclaimable (`KNOWN_ISSUES.md` item
/// 39).
///
/// Only *tables* are released. Every leaf the child holds is either the parent's frame (a COW
/// share) or a copied supervisor entry, so releasing one would hand the parent's live memory back
/// to the pool. A 1 GiB or 2 MiB entry is a leaf like any other and is skipped, which is why the
/// walk cannot simply descend every present entry it finds.
///
/// `child` itself is the caller's root page and is not released here.
/// Where the release walk reports what it gave back, in the host suite.
///
/// That suite has no pool these frames could come from: `crate::alloc`'s process-wide allocator is
/// pointed at an address that is not memory by `alloc.rs`'s own `test_global`, so handing a page
/// back is an out-of-range no-op there. `release_table_page` records it here instead, and the
/// walk's test asserts on the record. Compiled only under `cfg(test)`.
#[cfg(test)]
pub(crate) mod released {
    use core::cell::UnsafeCell;

    pub(crate) struct Log(UnsafeCell<([u64; 32], usize)>);
    // SAFETY: only the host suite reaches this, one test at a time.
    unsafe impl Sync for Log {}

    impl Log {
        pub(crate) const fn new() -> Self {
            Self(UnsafeCell::new(([0; 32], 0)))
        }

        pub(crate) fn record(&self, pa: u64) {
            // SAFETY: single-threaded, as above.
            let state = unsafe { &mut *self.0.get() };
            if state.1 < state.0.len() {
                state.0[state.1] = pa;
                state.1 += 1;
            }
        }

        /// Take the frames recorded so far, clearing the log.
        pub(crate) fn take(&self) -> ([u64; 32], usize) {
            // SAFETY: single-threaded, as above.
            let state = unsafe { &mut *self.0.get() };
            let out = (state.0, state.1);
            state.1 = 0;
            out
        }
    }

    pub(crate) static LOG: Log = Log::new();
}

/// Give one page-table page back to the pool.
///
/// Separate from the walk so the host suite can watch it: see [`released`].
#[inline]
fn release_table_page(pa: u64) {
    #[cfg(test)]
    released::LOG.record(pa);
    #[cfg(not(test))]
    crate::alloc::free_phys_page(pa);
}

unsafe fn free_fork_tables(child: *mut u64) {
    const USER_ENTRIES: usize = 256;
    const PG_P: u64 = 0x01;
    const PG_PS: u64 = 0x80;
    const PG_FRAME: u64 = 0x000FFFFFFFFFF000;

    unsafe {
        for l4 in 0..USER_ENTRIES {
            let e4 = core::ptr::read(child.add(l4));
            if e4 & PG_P == 0 {
                continue;
            }
            let p3_pa = e4 & PG_FRAME;
            let p3 = fork_phys_ptr(p3_pa);
            for l3 in 0..512 {
                let e3 = core::ptr::read(p3.add(l3));
                if e3 & PG_P == 0 || e3 & PG_PS != 0 {
                    continue;
                }
                let p2_pa = e3 & PG_FRAME;
                let p2 = fork_phys_ptr(p2_pa);
                for l2 in 0..512 {
                    let e2 = core::ptr::read(p2.add(l2));
                    if e2 & PG_P == 0 || e2 & PG_PS != 0 {
                        continue;
                    }
                    release_table_page(e2 & PG_FRAME);
                }
                release_table_page(p2_pa);
            }
            release_table_page(p3_pa);
        }
    }
}

/// Deep-copy user page table entries from parent to child for fork.
/// Walks 4-level page tables (PML4 → PDPT → PD → PT).
///
/// Every writable user leaf ends up read-only in **both** tables, sharing the
/// frame: the fork is copy-on-write, and the parent's own next store is the one
/// that has to copy too, or it reaches the child's snapshot (`KNOWN_ISSUES.md`
/// item 27). The caller flushes the TLB afterwards — a switch back to the same
/// address space need not invalidate a stale writable entry.
///
/// Returns 0 on success, -12 (ENOMEM) on allocation failure. A failing call has already released
/// every table it allocated, so the caller has nothing to unwind but the root page it allocated
/// itself.
///
/// # Safety
///
/// `parent_cr3` and `child_cr3` must point to valid page tables, reached through the physmap.
/// `child_cr3` must be a freshly-allocated zero-filled page.
pub unsafe fn vm_paging_fork(parent_cr3: u64, child_cr3: u64, _msg: &mut [u8; 64]) -> i32 {
    const USER_ENTRIES: usize = 256;
    const PG_P: u64 = 0x01;
    const PG_RW: u64 = 0x02;
    const PG_U: u64 = 0x04;
    const PG_PS: u64 = 0x80;
    const PG_FRAME: u64 = 0x000FFFFFFFFFF000;

    unsafe {
        let parent = fork_phys_ptr(parent_cr3) as *const u64;
        let child = fork_phys_ptr(child_cr3);

        // A page-table page must never be handed to a walk holding anything but its own entries.
        // This allocator recycles pages and does not clear them, and the child's tables are filled
        // in only where the parent has an entry, so every other slot would keep whatever the
        // page's previous owner left there — words with bit 0 set, which a walk reads as present
        // leaves pointing at arbitrary frames. `map_page` zeroes the tables it creates for the
        // same reason.
        unsafe fn fresh_table() -> Option<u64> {
            unsafe {
                match alloc_phys_page() {
                    Some(pa) => {
                        core::ptr::write_bytes(fork_phys_ptr(pa) as *mut u8, 0, 4096);
                        Some(pa)
                    }
                    None => None,
                }
            }
        }

        // Copy kernel half (entries 256-511) directly.
        core::ptr::copy_nonoverlapping(
            parent.add(USER_ENTRIES),
            child.add(USER_ENTRIES),
            USER_ENTRIES,
        );

        // Copy user half (entries 0-255): walk parent's PML4, copy
        // intermediate page table pages, and COW-protect leaf pages.
        for l4 in 0..USER_ENTRIES {
            let e4 = core::ptr::read(parent.add(l4));
            if e4 & PG_P == 0 {
                continue;
            }
            let parent_p3 = fork_phys_ptr(e4 & PG_FRAME);
            let child_p3_pa = match fresh_table() {
                Some(p) => p,
                None => {
                    free_fork_tables(child);
                    return -12;
                }
            };
            let child_p3 = fork_phys_ptr(child_p3_pa);
            core::ptr::write(child.add(l4), child_p3_pa | (e4 & !PG_FRAME));
            for l3 in 0..512 {
                let e3 = core::ptr::read(parent_p3.add(l3));
                if e3 & PG_P == 0 {
                    continue;
                }
                // A 1 GiB leaf is the parent's mapping, shared (COW-protected if it is a
                // writable user page); there is no table to build for it. Testing before
                // allocating matters: a table allocated first and then overwritten by the leaf's
                // entry, which is what this did, was leaked outright.
                if e3 & PG_PS != 0 {
                    let e = if e3 & PG_U != 0 && e3 & PG_RW != 0 {
                        let cow = e3 & !PG_RW;
                        core::ptr::write(parent_p3.add(l3), cow);
                        cow
                    } else {
                        e3
                    };
                    core::ptr::write(child_p3.add(l3), e);
                    continue;
                }
                let parent_p2 = fork_phys_ptr(e3 & PG_FRAME);
                let child_p2_pa = match fresh_table() {
                    Some(p) => p,
                    None => {
                        free_fork_tables(child);
                        return -12;
                    }
                };
                let child_p2 = fork_phys_ptr(child_p2_pa);
                core::ptr::write(child_p3.add(l3), child_p2_pa | (e3 & !PG_FRAME));
                for l2 in 0..512 {
                    let e2 = core::ptr::read(parent_p2.add(l2));
                    if e2 & PG_P == 0 {
                        continue;
                    }
                    if e2 & PG_PS != 0 {
                        // 2MB page — COW-protect both views if user-writable.
                        let e = if e2 & PG_U != 0 && e2 & PG_RW != 0 {
                            let cow = e2 & !PG_RW;
                            core::ptr::write(parent_p2.add(l2), cow);
                            cow
                        } else {
                            e2
                        };
                        core::ptr::write(child_p2.add(l2), e);
                        continue;
                    }
                    let parent_p1 = fork_phys_ptr(e2 & PG_FRAME);
                    let child_p1_pa = match fresh_table() {
                        Some(p) => p,
                        None => {
                            free_fork_tables(child);
                            return -12;
                        }
                    };
                    let child_p1 = fork_phys_ptr(child_p1_pa);
                    core::ptr::write(child_p2.add(l2), child_p1_pa | (e2 & !PG_FRAME));
                    // Copy 4KB PTEs and COW-protect user-writable entries.
                    //
                    // Every writable user leaf becomes read-only in **both**
                    // processes, and that is what makes the fork lazy: leaving
                    // the parent writable is what let its writes reach the
                    // child's copy before the child made one (KNOWN_ISSUES item
                    // 27). The decision is read from the child's just-copied
                    // table, which is the parent's entry before any write here,
                    // so two mappings of one frame both get the same answer.
                    core::ptr::copy_nonoverlapping(parent_p1, child_p1, 512);
                    for l1 in 0..512 {
                        let e1 = core::ptr::read(child_p1.add(l1));
                        if e1 & PG_P == 0 || e1 & PG_U == 0 || e1 & PG_RW == 0 {
                            continue;
                        }
                        let cow = e1 & !PG_RW;
                        core::ptr::write(child_p1.add(l1), cow);
                        core::ptr::write(parent_p1.add(l1), cow);
                    }
                }
            }
        }
        0
    }
}

/// Allocate a physical page for page table use.
///
/// # Safety
///
/// Must be called after the physical memory allocator is initialized.
pub unsafe fn alloc_phys_page() -> Option<u64> {
    crate::alloc::alloc_phys_page()
}

/// Allocate `count` contiguous physical pages (bottom-up).
///
/// # Safety
///
/// Must be called after the physical memory allocator is initialized.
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
    crate::alloc::free_phys_contig(addr, count)
}

/// Base of the physical allocator's window (page 0 — x86 indexes the bitmap
/// by physical page number, so the base is 0).
pub fn phys_alloc_base() -> u64 {
    0
}

/// Size (bytes) of the physical allocator's usable window.
pub fn phys_alloc_usable_size() -> u64 {
    unsafe { (*crate::alloc::global_allocator()).total_pages() as u64 * 4096 }
}

/// Number of free physical pages (diagnostics).
pub fn phys_free_pages() -> usize {
    crate::alloc::phys_free_pages()
}

/// Initialize the physical page allocator with a memory range [base, base+size).
///
/// # Safety
///
/// - `base` and `size` must describe a valid, free physical memory region.
/// - Must be called exactly once, before any allocations are made.
pub unsafe fn init_phys_alloc(base: u64, size: u64) {
    crate::alloc::init_range(base, size);
}

/// Exit QEMU via isa-debug-exit device (port 0x501 on x86_64).
/// Pass 0 for success, non-zero for failure.
pub fn qemu_exit(code: u32) -> ! {
    unsafe {
        let val = if code == 0 { 0u32 } else { (code << 1) | 1 };
        core::arch::asm!("out dx, eax", in("dx") 0x501u16, in("eax") val);
    }
    loop {
        unsafe { core::arch::asm!("hlt") }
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

/// Install the physmap into the page table rooted at `cr3`.
///
/// Maps physical `0..physmap_size()` at `physmap_base()` in **1 GiB
/// blocks**: 32 entries in one new PDPT page, against the 32 PD pages the
/// identity map spends on the same span. The blocks are supervisor-only,
/// writable, global and no-execute — the window is the kernel's, identical
/// in every address space, and nothing there is meant to run.
///
/// Returns `false` if the one page the window needs cannot be allocated, or
/// if the slot is already occupied by a 1 GiB leaf that is not this window.
///
/// # Safety
///
/// `cr3` must be the physical address of a page table the caller may write. `access` says how it
/// is reached: `PhysAccess::Identity` only for the boot tables, before the window exists, and
/// `PhysAccess::Physmap` for every caller that already has it.
pub unsafe fn install_physmap(cr3: u64, access: arch_common::PhysAccess) -> bool {
    unsafe {
        let pml4_idx = pt_index(physmap_base(), 3);
        let pdpt_idx = pt_index(physmap_base(), 2);

        let pml4 = phys_ptr(cr3, access);
        let entry = core::ptr::read(pml4.add(pml4_idx));
        let pdpt_phys = if entry & pte_present() == 0 {
            let page = match alloc_phys_page() {
                Some(p) => p,
                None => return false,
            };
            core::ptr::write_bytes(phys_ptr(page, access).cast::<u8>(), 0, PAGE_SIZE as usize);
            core::ptr::write(pml4.add(pml4_idx), build_pte(page, pte_nonleaf_flags()));
            page
        } else if entry & pte_large_page() != 0 {
            return false;
        } else {
            pte_to_phys(entry)
        };

        let pdpt = phys_ptr(pdpt_phys, access);
        let flags = pte_present() | pte_writable() | pte_large_page() | pte_global() | MAP_NX;
        for i in 0..(physmap_size() >> 30) {
            let entry = ((i << 30) & pte_frame_mask()) | flags;
            core::ptr::write(pdpt.add(pdpt_idx + i as usize), entry);
        }
        true
    }
}

/// Create the initial page table root for a new process via exec(2).
/// Allocates PML4/PDPT/PD pages, copies kernel-half entries from
/// the boot page table, and returns the PML4 physical address.
/// Returns 0 on allocation failure.
///
/// The boot table and every frame allocated here are reached through the physmap, not at their
/// physical addresses: exec runs with the window present, and the identity map is the map
/// `.notes/physmap.md` P4 shrinks.
///
/// # Safety
///
/// `boot_cr3` must point to a valid boot page table.
pub unsafe fn exec_create_root(boot_cr3: u64) -> u64 {
    const PG_P: u64 = 0x01;
    const PG_RW: u64 = 0x02;
    const PG_U: u64 = 0x04;
    const PG_FRAME: u64 = 0x000FFFFFFFFFF000;

    unsafe {
        let pml4 = match alloc_phys_page() {
            Some(p) => p,
            None => return 0,
        };
        core::ptr::write_bytes(phys_to_virt(pml4) as *mut u8, 0, 4096);
        let pdpt_page = match alloc_phys_page() {
            Some(p) => p,
            None => return 0,
        };
        core::ptr::write_bytes(phys_to_virt(pdpt_page) as *mut u8, 0, 4096);
        // The identity map is one 1 GiB window: `identity_map_top` is the user base, well
        // inside PDPT[0], so exactly one PD is needed (`.notes/physmap.md` P4).
        let pd_page = match alloc_phys_page() {
            Some(p) => p,
            None => return 0,
        };
        core::ptr::write_bytes(phys_to_virt(pd_page) as *mut u8, 0, 4096);
        let flags = PG_P | PG_RW | PG_U;
        core::ptr::write(phys_to_virt(pml4) as *mut u64, pdpt_page | flags);
        let boot_pml4 = phys_to_virt(boot_cr3) as *const u64;
        let boot_pdpt = core::ptr::read(boot_pml4) & PG_FRAME;
        let pdpte = core::ptr::read(phys_to_virt(boot_pdpt) as *const u64);
        if pdpte & PG_P != 0 {
            let boot_pd = phys_to_virt(pdpte & PG_FRAME) as *const u64;
            let new_pd = phys_to_virt(pd_page) as *mut u64;
            // The identity map is the kernel's and must stay mapped in every address space
            // (the kernel runs on the process's tables), but it must never be user-accessible:
            // it covers the low pool, so U here lets a process reach other processes' frames,
            // the page tables and the kernel's own stacks at VA == PA. A process's own code is
            // demand-paged from VM and its stack and heap are mapped explicitly, so it needs
            // nothing from this map. This mirrors the boot path's restricted tables and the
            // RISC-V port, which copies the same map supervisor-only.
            let entries = (identity_map_top() / 0x20_0000) as usize;
            for j in 0..entries {
                let e = core::ptr::read(boot_pd.add(j)) & !PG_U;
                core::ptr::write(new_pd.add(j), e);
            }
            core::ptr::write(phys_to_virt(pdpt_page) as *mut u64, pd_page | flags);
        }
        for i in 256usize..512 {
            let e = core::ptr::read(boot_pml4.add(i));
            core::ptr::write((phys_to_virt(pml4) as *mut u64).add(i), e);
        }
        // The physmap lives in that upper half, so the copy above brings it in; installing it
        // here as well keeps it a property of this constructor rather than of the copy's range
        // (`.notes/physmap.md` D2).
        if !install_physmap(pml4, arch_common::PhysAccess::Physmap) {
            return 0;
        }
        pml4
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn spinlock_acquire_release() {
        let lock = Spinlock::new();
        lock.acquire();
        lock.release();
        // If we get here without deadlock, the test passes.
    }

    #[test]
    fn spinlock_exclusion() {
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
            write_frame_field(&mut f, 0, 0xDEADBEEF);
            assert_eq!(read_frame_field(&f, 0), 0xDEADBEEF);
        }
    }

    #[test]
    fn write_retval_writes_to_offset_0() {
        let mut f = frame_default();
        unsafe {
            write_retval(&mut f, 42);
            assert_eq!(read_frame_field(&f, 0), 42);
        }
    }

    #[test]
    fn read_syscall_nr_from_rax() {
        let mut f = frame_default();
        unsafe {
            write_frame_field(&mut f, 0, 59); // any syscall number
            assert_eq!(read_syscall_nr(&f), 59);
        }
    }

    #[test]
    fn read_syscall_args_by_index() {
        let mut f = frame_default();
        unsafe {
            // x86_64: arg0=rdi(40), arg1=rsi(32), arg2=rdx(24),
            // arg3=r10(64), arg4=r8(48), arg5=r9(56)
            write_frame_field(&mut f, 40, 10); // rdi = arg0
            write_frame_field(&mut f, 32, 20); // rsi = arg1
            write_frame_field(&mut f, 24, 30); // rdx = arg2
            write_frame_field(&mut f, 64, 40); // r10 = arg3
            write_frame_field(&mut f, 48, 50); // r8  = arg4
            write_frame_field(&mut f, 56, 60); // r9  = arg5
            assert_eq!(read_syscall_arg(&f, 0), 10);
            assert_eq!(read_syscall_arg(&f, 1), 20);
            assert_eq!(read_syscall_arg(&f, 2), 30);
            assert_eq!(read_syscall_arg(&f, 3), 40);
            assert_eq!(read_syscall_arg(&f, 4), 50);
            assert_eq!(read_syscall_arg(&f, 5), 60);
        }
    }

    #[test]
    fn read_frame_ip_from_offset_160() {
        let mut f = frame_default();
        unsafe {
            write_frame_field(&mut f, 160, 0x401000);
            assert_eq!(read_frame_ip(&f), 0x401000);
        }
    }

    #[test]
    fn write_frame_ip_writes_to_offset_160() {
        let mut f = frame_default();
        unsafe {
            write_frame_ip(&mut f, 0x401000);
            assert_eq!(read_frame_field(&f, 160), 0x401000);
        }
    }

    #[test]
    fn set_initial_regs_sets_rcx_r11_rsp_rdi() {
        let mut f = frame_default();
        unsafe {
            set_initial_regs(&mut f, 0x401000, 0x7FFF_F000, 0x7FFF_F000);
            // rcx (offset 16) = entry
            assert_eq!(read_frame_field(&f, 16), 0x401000);
            // rip (offset 160) = entry
            assert_eq!(read_frame_field(&f, 160), 0x401000);
            // r11 (offset 72) = PSL_USERSET = 0x0202
            assert_eq!(read_frame_field(&f, 72), 0x0202);
            // rflags (offset 176) = PSL_USERSET = 0x0202
            assert_eq!(read_frame_field(&f, 176), 0x0202);
            // rsp (offset 168) = stack pointer
            assert_eq!(read_frame_field(&f, 168), 0x7FFF_F000);
            // rdi (offset 40) = arg0
            assert_eq!(read_frame_field(&f, 40), 0x7FFF_F000);
        }
    }

    #[test]
    fn copy_frame_copies_all_256_bytes() {
        let mut src = frame_default();
        let mut dst = frame_default();
        unsafe {
            write_frame_field(&mut src, 0, 0x1234);
            write_frame_field(&mut src, 200, 0x5678);
            copy_frame(&mut dst, &src);
        }
        assert_eq!(dst, src);
    }

    #[test]
    fn trapframe_mcontext_roundtrip_preserves_regs() {
        let mut f = frame_default();
        unsafe {
            write_frame_field(&mut f, 0, 0xAAAA); // rax
            write_frame_field(&mut f, 160, 0xBBBB); // rip
            write_frame_field(&mut f, 168, 0xCCCC); // rsp

            let mc = trapframe_to_mcontext(&f);
            assert_eq!(mc.mc_rax, 0xAAAA);
            assert_eq!(mc.mc_rip, 0xBBBB);
            assert_eq!(mc.mc_rsp, 0xCCCC);

            let mut f2 = frame_default();
            mcontext_to_trapframe(&mut f2, &mc);
            assert_eq!(f2, f);
        }
    }

    #[test]
    fn frame_field_out_of_bounds_panics() {
        let mut f = frame_default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            unsafe { write_frame_field(&mut f, 252, 0) };
        }));
        assert!(result.is_err(), "offset 252+8 > 256 should panic");
    }

    #[test]
    fn pte_writability_helpers_roundtrip() {
        let pte = pte_present() | pte_user() | pte_writable() | 0x1000;
        assert!(pte_is_writable(pte));
        assert!(pte_is_user(pte));
        let ro = pte_set_writable(0); // no-op check on the OR-form
        assert!(pte_is_writable(ro));
        // pte_set_writable is OR-form on x86: preserves everything.
        assert_eq!(pte_set_writable(pte), pte);
        let rw = pte_present() | pte_user();
        assert!(!pte_is_writable(rw));
        assert!(pte_is_writable(pte_set_writable(rw)));
        assert_eq!(pte_set_writable(rw), rw | pte_writable());
    }

    #[test]
    fn physmap_lives_above_the_user_window_and_round_trips() {
        // Pinned: a base that drifted below MAX_USER_ADDRESS would be
        // shadowable by a user mapping, which is the whole point of it.
        assert_eq!(physmap_base(), 0xFFFF_8000_0000_0000);
        assert!(physmap_base() > MAX_USER_ADDRESS);

        for pa in [0, 0x1000, 0x20_0000, 0xFEFF_F000, physmap_size() - 0x1000] {
            assert_eq!(virt_to_phys(phys_to_virt(pa)), pa);
            assert!(physmap_covers(pa));
        }
        assert!(physmap_covers(physmap_size() - 1));
        assert!(!physmap_covers(physmap_size()));
    }

    /// The fork's release walk gives back every table it built and nothing else
    /// (`KNOWN_ISSUES.md` item 39).
    ///
    /// It cannot be driven through `vm_paging_fork` here: that allocates, and the allocator the
    /// host suite sees is `alloc.rs`'s `test_global`, pointed at an address that is not memory. So
    /// the child tree is built by hand in a buffer -- `fork_phys_ptr` is the identity under
    /// `cfg(test)`, the same seam `kernel::pagetable::table_ptr` uses -- and the releases are read
    /// from `released::LOG`.
    #[test]
    fn fork_release_walk_frees_tables_and_spares_leaves() {
        const PAGE: usize = 4096;
        #[repr(align(4096))]
        struct Pages([u8; PAGE * 8]);

        let mut pages = Pages([0u8; PAGE * 8]);
        let base = pages.0.as_mut_ptr() as u64;
        let frame = |i: u64| base + i * PAGE as u64;
        let (root, pdp, pd, pt, pd2, pt2) = (frame(0), frame(1), frame(2), frame(3), frame(4), frame(5));
        // Leaf frames: written into entries only, never dereferenced by the walk.
        let (gb_leaf, mb_leaf) = (frame(6), frame(7));

        const PG_P: u64 = 0x01;
        const PG_PS: u64 = 0x80;
        let entry = |pa: u64, huge: bool| pa | PG_P | if huge { PG_PS } else { 0 };

        let write = |page: u64, idx: usize, v: u64| {
            // SAFETY: every page here is a page of `pages`.
            unsafe { core::ptr::write_volatile((page as *mut u64).add(idx), v) }
        };
        // root[0] -> PDP; root[300] is the kernel half, which the walk must not look at even
        // though it points at a table of ours here.
        write(root, 0, entry(pdp, false));
        write(root, 300, entry(pd2, false));
        // A 1 GiB leaf at PDP[1] and a 2 MiB leaf at PD[1]: leaves, not tables.
        write(pdp, 0, entry(pd, false));
        write(pdp, 1, entry(gb_leaf, true));
        write(pd, 0, entry(pt, false));
        write(pd, 1, entry(mb_leaf, true));
        // A second PD under the same PDP, so the walk has to recurse twice.
        write(pdp, 2, entry(pd2, false));
        write(pd2, 0, entry(pt2, false));

        let _ = released::LOG.take();
        // SAFETY: the tree above lives in `pages`, and `fork_phys_ptr` is the identity here.
        unsafe { free_fork_tables(root as *mut u64) };
        let (freed, n) = released::LOG.take();
        let freed = &freed[..n];

        let mut want = [pt, pd, pt2, pd2, pdp];
        want.sort_unstable();
        let mut got = freed.to_vec();
        got.sort_unstable();
        assert_eq!(got, want, "the walk must release exactly the tables it created");
        assert!(
            !freed.contains(&gb_leaf) && !freed.contains(&mb_leaf),
            "a leaf is the parent's frame, not the child's to release"
        );
        assert!(!freed.contains(&root), "the root is the caller's own page");
    }

    #[test]
    fn indexed_sched_accessors_are_range_checked() {
        assert_eq!(max_cpus(), crate::cpulocals::MAX_CPUS);

        // An out-of-range logical id must not panic: reads report the empty
        // value and setters are no-ops.
        let bad = u32::MAX;
        assert!(sched_run_q_head_cpu(bad).is_null());
        assert!(sched_run_q_tail_cpu(bad).is_null());
        assert!(sched_current_proc_cpu(bad).is_null());
        assert!(sched_bill_proc_cpu(bad).is_null());
        assert!(!sched_cpu_is_idle(bad));
        // SAFETY: the id is out of range, so these do nothing.
        unsafe {
            sched_set_bill_proc_cpu(bad, core::ptr::null_mut());
            sched_set_cpu_idle(bad, true);
        }

        // In-range CPUs own real static storage.
        assert!(!sched_run_q_head_cpu(0).is_null());
        assert!(!sched_run_q_tail_cpu(0).is_null());
    }
}
