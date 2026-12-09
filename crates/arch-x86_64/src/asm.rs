//! x86_64 assembly routines — ported from i386 `klib.S`, `io_*.S`,
//! `debugreg.S`, and `cpu_msr.h`
//!
//! Uses inline `asm!()` for all operations — no separate .S files needed.
//!
//! **x86_64 differences from i386:**
//! - System V AMD64 ABI: args in rdi, rsi, rdx, rcx, r8, r9 (not stack)
//! - All pointers/addresses are 64-bit (movq, not movl)
//! - Context switch saves rbx, rbp, r12–r15 (callee-saved)
//! - `rep movsb` uses 64-bit rcx/rdi/rsi
//! - I/O instructions use the same encoding with 64-bit register addressing

use core::arch::asm;

// I/O port access (byte, word, dword)

/// Read a byte from an I/O port.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack));
    }
    value
}

/// Read a word (16-bit) from an I/O port.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn inw(port: u16) -> u16 {
    let value: u16;
    unsafe {
        asm!("in ax, dx", out("ax") value, in("dx") port, options(nomem, nostack));
    }
    value
}

/// Read a dword (32-bit) from an I/O port.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    unsafe {
        asm!("in eax, dx", out("eax") value, in("dx") port, options(nomem, nostack));
    }
    value
}

/// Write a byte to an I/O port.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn outb(port: u16, value: u8) {
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack));
    }
}

/// Write a word (16-bit) to an I/O port.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn outw(port: u16, value: u16) {
    unsafe {
        asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack));
    }
}

/// Write a dword (32-bit) to an I/O port.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn outl(port: u16, value: u32) {
    unsafe {
        asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack));
    }
}

// Interrupt control

/// Disable interrupts (clear IF flag).
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn intr_disable() {
    unsafe {
        asm!("cli", options(nomem, nostack));
    }
}

/// Enable interrupts (set IF flag).
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn intr_enable() {
    unsafe {
        asm!("sti", options(nomem, nostack));
    }
}

// Debug register access

/// Read a debug register (DR0–DR3, DR6, DR7).
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn ld_dr(reg: u32) -> u64 {
    let value: u64;
    unsafe {
        match reg {
            0 => asm!("mov rax, dr0", out("rax") value, options(nomem, nostack)),
            1 => asm!("mov rax, dr1", out("rax") value, options(nomem, nostack)),
            2 => asm!("mov rax, dr2", out("rax") value, options(nomem, nostack)),
            3 => asm!("mov rax, dr3", out("rax") value, options(nomem, nostack)),
            6 => asm!("mov rax, dr6", out("rax") value, options(nomem, nostack)),
            7 => asm!("mov rax, dr7", out("rax") value, options(nomem, nostack)),
            _ => return 0,
        }
    }
    value
}

/// Write a debug register (DR0–DR3, DR6, DR7).
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn st_dr(reg: u32, value: u64) {
    unsafe {
        match reg {
            0 => asm!("mov dr0, rax", in("rax") value, options(nomem, nostack)),
            1 => asm!("mov dr1, rax", in("rax") value, options(nomem, nostack)),
            2 => asm!("mov dr2, rax", in("rax") value, options(nomem, nostack)),
            3 => asm!("mov dr3, rax", in("rax") value, options(nomem, nostack)),
            6 => asm!("mov dr6, rax", in("rax") value, options(nomem, nostack)),
            7 => asm!("mov dr7, rax", in("rax") value, options(nomem, nostack)),
            _ => {}
        }
    }
}

// Memory copy (physical/physical)

/// Copy memory from one physical address to another using `rep movsb`.
///
/// # Safety
/// - `src` and `dst` must point to valid, mapped memory.
/// - The regions must not overlap.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn phys_copy(src: u64, dst: u64, count: usize) {
    unsafe {
        asm!(
            "cld",
            "rep movsb",
            in("rsi") src,
            in("rdi") dst,
            in("rcx") count,
            clobber_abi("C"),
        );
    }
}

// I/O port array operations (string I/O)

/// Input an array of bytes from an I/O port to memory.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn phys_insb(port: u16, buf: u64, count: usize) {
    unsafe {
        asm!(
            "cld",
            "rep insb",
            in("dx") port,
            in("rdi") buf,
            in("rcx") count,
            clobber_abi("C"),
        );
    }
}

/// Input an array of words from an I/O port to memory.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn phys_insw(port: u16, buf: u64, count: usize) {
    let words = count / 2;
    unsafe {
        asm!(
            "cld",
            "rep insw",
            in("dx") port,
            in("rdi") buf,
            in("rcx") words,
            clobber_abi("C"),
        );
    }
}

/// Output an array of bytes from memory to an I/O port.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn phys_outsb(port: u16, buf: u64, count: usize) {
    unsafe {
        asm!(
            "cld",
            "rep outsb",
            in("dx") port,
            in("rsi") buf,
            in("rcx") count,
            clobber_abi("C"),
        );
    }
}

/// Output an array of words from memory to an I/O port.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn phys_outsw(port: u16, buf: u64, count: usize) {
    let words = count / 2;
    unsafe {
        asm!(
            "cld",
            "rep outsw",
            in("dx") port,
            in("rsi") buf,
            in("rcx") words,
            clobber_abi("C"),
        );
    }
}

// MSR access

/// Read an MSR.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn rdmsr(msr: u32) -> u64 {
    let low: u32;
    let high: u32;
    unsafe {
        asm!(
            "rdmsr",
            out("eax") low,
            out("edx") high,
            in("ecx") msr,
            options(nomem, nostack),
        );
    }
    (low as u64) | ((high as u64) << 32)
}

/// Write an MSR.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn wrmsr(msr: u32, value: u64) {
    let low = value as u32;
    let high = (value >> 32) as u32;
    unsafe {
        asm!(
            "wrmsr",
            in("eax") low,
            in("edx") high,
            in("ecx") msr,
            options(nomem, nostack),
        );
    }
}

/// Byte offset of `Proc::p_tls` within the `Proc` struct, registered by the
/// kernel at boot (0 = TLS support disabled). `restore()` reads it to load
/// the new thread's FS base (thread pointer) on every context switch.
#[unsafe(no_mangle)]
pub static mut TLS_FS_BASE_OFF: u64 = 0;

/// Register the byte offset of `Proc::p_tls` (set once during boot, before
/// any thread can run).
///
/// # Safety
///
/// Must be called exactly once during boot.
pub unsafe fn set_tls_fs_base_offset(off: u64) {
    unsafe {
        core::ptr::write_volatile(&raw mut TLS_FS_BASE_OFF, off);
    }
}

/// Byte offset of `Proc::p_seg.fpu_state` within the `Proc` struct, registered by the kernel at
/// boot (0 = disabled). `restore()` reloads the resumed process's FPU/SIMD state from it.
#[unsafe(no_mangle)]
pub static mut FPU_STATE_OFF: u64 = 0;

/// Register the byte offset of `Proc::p_seg.fpu_state` (set once during boot).
///
/// # Safety
///
/// Must be called exactly once during boot, before any process resumes.
pub unsafe fn set_fpu_state_offset(off: u64) {
    unsafe {
        core::ptr::write_volatile(&raw mut FPU_STATE_OFF, off);
    }
}

/// Set the calling thread's FS base (the x86_64 thread pointer for TLS).
///
/// # Safety
///
/// `tls` must be a valid user-space address in the current process, or 0.
pub unsafe fn set_tls_current(tls: u64) {
    unsafe {
        wrmsr(crate::cpu_msr::msr::FS_BASE, tls);
    }
}

// Context switch

/// Save callee-saved registers and switch stacks.
///
/// Saves rbx, rbp, r12–r15 on the current stack, switches RSP to
/// `new_rsp`, restores the callee-saved registers from the new stack,
/// and returns (pops the return address from the new stack).
///
/// # Safety
/// - `new_rsp` must point to a valid kernel stack with a consistent
///   saved register state at the top.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn switch_to(_new_rsp: u64) {
    unsafe {
        asm!(
            "push   r15",
            "push   r14",
            "push   r13",
            "push   r12",
            "push   rbp",
            "push   rbx",
            "push   rsp",
            "mov    rsp, rdi",
            "pop    rbx",
            "pop    rbp",
            "pop    r12",
            "pop    r13",
            "pop    r14",
            "pop    r15",
            "ret",
            options(noreturn),
        );
    }
}

// CR register access

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn read_cr0() -> u64 {
    let value: u64;
    unsafe {
        asm!("mov rax, cr0", out("rax") value, options(nomem, nostack));
    }
    value
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn write_cr0(value: u64) {
    unsafe {
        asm!("mov cr0, rax", in("rax") value, options(nomem, nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn read_cr2() -> u64 {
    let value: u64;
    unsafe {
        asm!("mov rax, cr2", out("rax") value, options(nomem, nostack));
    }
    value
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn read_cr3() -> u64 {
    let value: u64;
    unsafe {
        asm!("mov rax, cr3", out("rax") value, options(nomem, nostack));
    }
    value
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn write_cr3(value: u64) {
    unsafe {
        // SAFETY: mov to cr3 flushes the TLB (non-global entries).
        // The `nomem` option is intentionally omitted — the compiler
        // must not reorder memory accesses across the CR3 switch,
        // because virtual→physical translations change.
        asm!("mov cr3, rax", in("rax") value, options(nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn read_cr4() -> u64 {
    let value: u64;
    unsafe {
        asm!("mov rax, cr4", out("rax") value, options(nomem, nostack));
    }
    value
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn write_cr4(value: u64) {
    unsafe {
        asm!("mov cr4, rax", in("rax") value, options(nomem, nostack));
    }
}

// GDT/IDT load

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn lgdt(gdtr: &[u8; 10]) {
    unsafe {
        asm!("lgdt [{}]", in(reg) gdtr.as_ptr(), options(nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn lidt(idtr: &[u8; 10]) {
    unsafe {
        asm!("lidt [{}]", in(reg) idtr.as_ptr(), options(nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn ltr(selector: u16) {
    unsafe {
        asm!("ltr {:x}", in(reg) selector, options(nomem, nostack));
    }
}

// TLB management

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn invlpg(addr: u64) {
    unsafe {
        asm!("invlpg [{}]", in(reg) addr, options(nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn tlb_flush() {
    unsafe {
        let cr3 = read_cr3();
        write_cr3(cr3);
    }
}

// Halt

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn hlt() {
    unsafe {
        asm!("hlt", options(nomem, nostack));
    }
}

// Exception handlers (naked asm, IST-safe, use serial I/O port 0x3F8)

/// Set the CPU-local current-process pointer to `next` and return it.
///
/// Called from `exception_page_fault_entry` before `restore(next)`. The
/// syscall path (`syscall_handler_c`) updates the CPU-local pointer before
/// restoring a different process, but the #PF path previously skipped this:
/// after a fault, the kernel restored the next process while the CPU-local
/// pointer still named the faulting process, so every subsequent syscall
/// (e.g. VM resolving the fault) was mis-attributed to the faulting process,
/// corrupting its p_reg, rts flags, and getfrom endpoint.
///
/// # Safety
///
/// `next` must be a valid Proc pointer or null.
#[unsafe(no_mangle)]
#[cfg(target_os = "minix")]
pub unsafe extern "C" fn set_cpulocal_proc_asm(
    next: *mut core::ffi::c_void,
) -> *mut core::ffi::c_void {
    unsafe {
        crate::cpulocals::set_cpulocal_proc_ptr(next);
    }
    next
}

/// Page fault handler — prints 'P', CR2 as hex nibbles, then halts.
/// Uses IST1 (TSS.IST[1]) for a reliable stack.
///
/// On entry: error code is on the stack (above RIP/CS/RFLAGS/SS/RSP for ring-3 faults).
/// CR2 holds the faulting linear address.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
/// # Safety
///
/// Must be called only during early boot on the BSP, before SMP is initialized.
pub unsafe extern "C" fn exception_page_fault_entry() {
    // Save the faulting user context (all 15 GPRs + RIP/RFLAGS/RSP from the
    // CPU frame) into the faulting process's p_reg so it resumes at the
    // faulting instruction after VM resolves the fault. C MINIX preserves
    // the exception frame as the process's saved context (p_reg.pc = the
    // faulting pc); without this, the process would resume with the stale
    // p_reg from its last syscall and execute garbage.
    //
    // Stack layout on entry (after CPU pushes error code + interrupt frame):
    //   [RSP+0]  = error code (u64, pushed by CPU for #PF)
    //   [RSP+8]  = RIP
    //   [RSP+16] = CS
    //   [RSP+24] = RFLAGS
    //   [RSP+32] = RSP (user stack, stack switch via IST1)
    //   [RSP+40] = SS
    //
    // After saving 15 regs (120 bytes), the CPU frame shifts up by 120:
    //   [RSP+120] = error code, [RSP+128] = RIP, [RSP+136] = CS,
    //   [RSP+144] = RFLAGS, [RSP+152] = user RSP, [RSP+160] = SS
    //
    // The 15 pushes leave RSP ≡ 8 (mod 16), which violates the SysV
    // AMD64 ABI (the call site must have RSP ≡ 0 mod 16). Rust functions
    // compiled with SSE (e.g. `movaps` for zeroing locals) fault on the
    // misaligned stack, so align RSP by 8 before the calls. This shifts
    // the CPU-frame-relative reads by 8 (error code at [RSP+128]).
    core::arch::naked_asm!(
        // Conditional swapgs: only swap when the fault was taken from user
        // mode (faulting CS.RPL == 3, CS at [rsp+16] of the CPU frame). A
        // fault taken mid-syscall (kernel mode) already has the kernel GS
        // active — swapping again would restore the user GS and corrupt
        // kernel GS access. test/jz clobber only RFLAGS, which is saved in
        // the CPU frame; no GPR is disturbed.
        "test   qword ptr [rsp + 16], 3",
        "jz     0f",
        "swapgs",
        "0:",
        // Save all 15 user registers (syscall_entry push order).
        "push   rbp",
        "push   r15",
        "push   r14",
        "push   r13",
        "push   r12",
        "push   r11",
        "push   r10",
        "push   r9",
        "push   r8",
        "push   rdi",
        "push   rsi",
        "push   rdx",
        "push   rcx",
        "push   rbx",
        "push   rax",
        // Align RSP to 16 bytes for the ABI before calling Rust functions.
        "sub    rsp, 8",
        // Take the BKL before touching process state. Every exit below either
        // calls `restore`, which releases the whole depth, or halts.
        "call   {bkl_enter}",
        // Persist the faulting context in the faulting process's p_reg.
        // bkl_enter clobbered rdi, so recompute the frame base, which sits 8
        // bytes above the aligned RSP (above the 15 GPR pushes).
        "lea    rdi, [rsp + 8]",
        "call   save_fault_context",
        // Read CR2 into rdi (first arg = fault_addr).
        "mov    rdi, cr2",
        // Read error code from stack.
        // After 15 pushes (120) + alignment (8), error code is at [rsp + 128].
        "mov    rsi, [rsp + 128]",
        // Call the Rust handler.
        "call   handle_page_fault",
        // Check return value.
        "test   rax, rax",
        "jnz    1f",
        // Handled (return 0): process is no longer runnable (PAGEFAULT set).
        // Discard saved state and invoke the scheduler to pick the next
        // process. We do NOT iretq directly because the faulting process
        // must not run until VM resolves the fault.
        //
        // Stack cleanup: 15 regs (120) + error code (8) + frame (40) + align (8)
        // = 176. After add, RSP = the pre-push stack pointer.
        "add    rsp, 176",
        // `pick_or_idle_raw` never returns null: it idles with the BKL released
        // until work exists, then returns a process this CPU can run (possibly
        // stolen from another CPU). This replaces a `jz` into `cli; hlt`, which
        // held the BKL forever on an AP whose only process had just blocked.
        "call   pick_or_idle_raw",
        // Update the CPU-local current-process pointer before restoring the
        // next process; otherwise the next process's syscalls are attributed
        // to the faulting process (see set_cpulocal_proc_asm).
        "mov    rdi, rax",
        "call   set_cpulocal_proc_asm",
        "mov    rdi, rax",
        "call   restore",
        // restore never returns.
        // Fatal (return != 0): halt.
        "1:",
        "cli",
        "hlt",
        bkl_enter = sym crate::hal::bkl_enter,
    );
}

// Double fault handler — prints 'D', then halts.
/// Uses IST2 (TSS.IST[2]) for a reliable stack.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
/// # Safety
///
/// Must be called only during early boot on the BSP, before SMP is initialized.
pub unsafe extern "C" fn exception_double_fault_entry() {
    core::arch::naked_asm!(
        "mov    dx, 0x3F8",
        "mov    al, 0x44", // 'D'
        "out    dx, al",
        "mov    al, 0x0D",
        "out    dx, al",
        "mov    al, 0x0A",
        "out    dx, al",
        "cli",
        "hlt",
    );
}

/// #UD (invalid opcode) handler — prints 'U', then spins with interrupts
/// enabled. A userland `ud2` (Rust panic/reachability) must not brick the
/// whole OS with `cli; hlt` — the timer keeps firing, the scheduler keeps
/// running the other servers, and the faulting process is simply left stuck
/// in this handler (observed: sigtest-exit race panicked the shell, whose
/// #UD previously froze the CPU with interrupts off, hanging every arch).
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
/// # Safety
///
/// Must be called only during early boot on the BSP, before SMP is initialized.
pub unsafe extern "C" fn exception_ud_entry() {
    core::arch::naked_asm!(
        "mov    dx, 0x3F8",
        "mov    al, 0x55", // 'U'
        "out    dx, al",
        "mov    al, 0x0D",
        "out    dx, al",
        "mov    al, 0x0A",
        "out    dx, al",
        "1:",
        "sti",
        "hlt",
        "jmp    1b",
    );
}

/// #DB (debug exception) handler — prints 'B' and spins (see #UD comment).
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
/// # Safety
///
/// Must be called only during early boot on the BSP, before SMP is initialized.
pub unsafe extern "C" fn exception_db_entry() {
    core::arch::naked_asm!(
        "mov    dx, 0x3F8",
        "mov    al, 0x42", // 'B'
        "out    dx, al",
        "mov    al, 0x0D",
        "out    dx, al",
        "mov    al, 0x0A",
        "out    dx, al",
        "1:",
        "sti",
        "hlt",
        "jmp    1b",
    );
}

/// Sink for an IPI or spurious-APIC vector delivered before the real handlers
/// exist.
///
/// The BSP and the APs enable their local APIC for INIT/SIPI, so an accidental
/// IPI (0xF1-0xF3) or the spurious vector (0xFF) can arrive. Without an IDT
/// entry those vectors hold `handler = 0` and the CPU would vector to address
/// 0, so this stub does nothing but `iretq`. It sends no EOI because nothing in
/// this milestone sends a real IPI; SMP-015 replaces the 0xF1-0xF3 entries with
/// the schedule/halt/TLB handlers that do.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
pub unsafe extern "C" fn ipi_noop_entry() {
    core::arch::naked_asm!("iretq");
}

/// General protection fault handler.
///
/// Prints the faulting frame, then asks the kernel whether it can be handled:
/// a fault taken in **user mode** is a bug in the process, and the kernel
/// delivers it SIGSEGV and switches away (`handle_user_gpf`); one taken in
/// kernel mode is a bug in the kernel, and stays fatal.
///
/// It used to halt the CPU unconditionally, which meant a single user process's
/// bad instruction stopped the whole system.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
/// # Safety
///
/// Must be called only during early boot on the BSP, before SMP is initialized.
pub unsafe extern "C" fn exception_gpf_entry() {
    // Deliberately does not take the BKL: the fatal path (a kernel-mode fault)
    // spins with interrupts enabled, and holding the lock there would wedge
    // every other CPU. The handled user-mode path calls `restore`, whose
    // `bkl_release_all` is a no-op because user mode never holds the lock.
    core::arch::naked_asm!(
        // Conditional swapgs, as the page-fault entry does and for the same
        // reason: the handlers below read CPU-local state through GS, and a
        // fault taken from user mode still has the user's GS base. The faulting
        // CS is at [rsp + 16] while the error code is still on the stack.
        "test   qword ptr [rsp + 16], 3",
        "jz     0f",
        "swapgs",
        "0:",
        // Pop error code into rbx, print 'G'
        "pop    rbx",
        "mov    dx, 0x3F8",
        "mov    al, 0x47",
        "out    dx, al",
        // Save CS before aligning the stack: the process is not resumed, so its
        // registers are free to clobber. RSP points at the iretq frame:
        // [RIP, CS, RFLAGS, ...], so CS is the second word.
        "mov    r12, [rsp + 8]",
        // Call the Rust printer with error_code (rdi) and frame_ptr (rsi), then
        // the kernel's decision with CS (rdi). Round RSP down first: the SysV
        // ABI wants it 16-byte aligned at the call, and the frame is no longer
        // needed once it has been handed over.
        "mov    rdi, rbx",
        "mov    rsi, rsp",
        "and    rsp, -16",
        "call   rust_gpf_handler",
        "mov    rdi, r12",
        "call   handle_user_gpf",
        "test   rax, rax",
        "jnz    1f",
        // Handled: the faulting process is no longer runnable, so pick the next
        // one and restore it. `pick_or_idle_raw` idles with the BKL released
        // instead of halting while holding it.
        "call   pick_or_idle_raw",
        "mov    rdi, rax",
        "call   set_cpulocal_proc_asm",
        "mov    rdi, rax",
        "call   restore",
        // Fatal (a kernel-mode fault, or no process to switch to): spin with
        // interrupts enabled, so a #GP does not freeze the CPU outright.
        "1:",
        "sti",
        "hlt",
        "jmp    1b",
    );
}

/// Rust-side #GP handler — prints detailed diagnostic info.
///
/// # Safety
///
/// Called from the naked asm #GP entry. `frame_ptr` must point to the iretq
/// frame on the stack: [RIP(8), CS(8), RFLAGS(8), old_RSP(8), old_SS(8)].
#[cfg(target_os = "minix")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_gpf_handler(error_code: u64, frame_ptr: *const u64) {
    unsafe {
        // #GP frame from ring 0: [RIP, CS, RFLAGS] at frame_ptr[0..2]
        let rip = core::ptr::read_unaligned(frame_ptr);
        let cs = core::ptr::read_unaligned(frame_ptr.add(1));
        let rflags = core::ptr::read_unaligned(frame_ptr.add(2));

        // The timer ISR's interrupt frame is BELOW the #GP frame
        // (higher addresses). #GP pushed 24 bytes (RIP+CS+RFLAGS) + error_code.
        // After popping error_code, RSP = old_RSP_of_iretq - 24.
        // So the timer frame starts at frame_ptr + 3 (in u64 units).
        let timer_frame = frame_ptr.add(3);
        let tir = core::ptr::read_unaligned(timer_frame); // RIP of interrupted code
        let tcs = core::ptr::read_unaligned(timer_frame.add(1)); // CS
        let trf = core::ptr::read_unaligned(timer_frame.add(2)); // RFLAGS
        let trsp = core::ptr::read_unaligned(timer_frame.add(3)); // old_RSP (if ring3)
        let tss = core::ptr::read_unaligned(timer_frame.add(4)); // old_SS (if ring3)

        let com1 = 0x3F8;
        let wr = |b: u8| core::arch::asm!("out dx, al", in("dx") com1, in("al") b, options(nomem, nostack));
        let wr_hex = |v: u64, nibbles: usize| {
            for i in (0..nibbles).rev() {
                let nib = ((v >> (i * 4)) & 0xF) as u8;
                let c = if nib < 10 {
                    b'0' + nib
                } else {
                    b'A' + nib - 10
                };
                wr(c);
            }
        };

        // Print #GP frame
        // Error code: 0 = RFLAGS/RIP issue, non-zero = segment selector
        wr_hex(error_code, 4);
        wr(b' ');
        wr_hex(rip, 16);
        wr(b' ');
        wr_hex(cs, 4);
        wr(b' ');
        wr_hex(rflags, 8);
        wr(b' ');
        wr_hex(tir, 16);
        wr(b' ');
        wr_hex(tcs, 4);
        wr(b' ');
        wr_hex(trf, 8);
        wr(b' ');
        wr_hex(trsp, 16);
        wr(b' ');
        wr_hex(tss, 4);
        wr(b'\r');
        wr(b'\n');
    }
}

/// Ring-3 halt stub — a minimal user-mode program that just halts.
/// Used for testing whether the ring-3 context switch itself works.
#[unsafe(no_mangle)]
#[unsafe(naked)]
#[cfg(target_os = "minix")]
/// # Safety
///
/// Must be called only during early boot on the BSP, before SMP is initialized.
pub unsafe extern "C" fn ring3_halt_stub() {
    core::arch::naked_asm!("1:", "pause", "jmp    1b",);
}

// SGDT / SIDT / STR

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn sgdt(desc: &mut [u8; 10]) {
    unsafe {
        asm!("sgdt [{}]", in(reg) desc.as_mut_ptr(), options(nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn sidt(desc: &mut [u8; 10]) {
    unsafe {
        asm!("sidt [{}]", in(reg) desc.as_mut_ptr(), options(nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn str_sel() -> u16 {
    let sel: u16;
    unsafe {
        asm!("str {:x}", out(reg) sel, options(nomem, nostack));
    }
    sel
}

// SYSRETQ to userspace

/// Execute `sysretq` to jump to ring-3 — first userspace transition.
///
/// # Arguments
///
/// * `proc_ptr` — pointer to the kernel `Proc` struct. `p_reg.rcx` is
///   loaded as RIP, `p_reg.r11` as RFLAGS, `p_reg.rsp` as RSP, and
///   `p_seg.p_cr3` as CR3.
///
/// # Safety
///
/// `proc_ptr` must point to a valid `Proc` whose `p_seg.p_cr3` covers the
/// entry point and stack. Must be called in ring 0 with interrupts disabled.
/// Never returns.
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn sysretq_to_user(proc_ptr: *const u8) -> ! {
    core::arch::naked_asm!(
        "mov    rax, [rdi + 256]",
        "mov    cr3, rax",
        "mov    rcx, [rdi + 16]",
        "mov    r11, [rdi + 72]",
        "mov    rsp, [rdi + 168]",
        "swapgs",
        "sysretq",
    );
}

/// Execute `sysretq` — assumes registers are already set by caller:
///   rax = CR3, rcx = entry (RIP), r11 = RFLAGS, rdx = user RSP
///
/// # Safety
///
/// All registers must contain valid values for ring-3 execution. The
/// page table in CR3 must map the entry point and stack as user-accessible.
/// RCX must point to valid executable code. R11 must contain valid RFLAGS.
/// RSP must point to a valid user-accessible stack.
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn sysretq_direct() -> ! {
    core::arch::naked_asm!("mov    cr3, rax", "mov    rsp, rdx", "sysretq",);
}

/// Restore a process context and jump to it via iretq.
///
/// Takes a pointer to a `Proc` struct in `rdi` (System V AMD64 ABI),
/// loads CR3 from `p_seg.p_cr3` and RIP/RFLAGS/RSP from the p_reg
/// dedicated slots (rip@160, rflags@176, rsp@168), then loads all GPRs —
/// including rcx from the rcx slot (16) and r11 from the r11 slot (72),
/// which the save paths populate per the syscall convention — and iretq's
/// to the saved context. The resume mode comes from the saved CS slot
/// (p_reg[184]): RPL 3 iretq's into ring 3 (the normal scheduler switch);
/// RPL 0 iretq's back into kernel mode at the faulting instruction with
/// the interrupted syscall's kernel stack (a page fault taken mid-syscall,
/// resolved by VM and now retryable). Never returns.
///
/// This is the atomic "switch to process" primitive for the scheduler.
/// The caller MUST save the outgoing process's register state into its
/// `p_reg` TrapFrame before calling `restore()`. Never returns.
///
/// # Safety
///
/// `proc_ptr` must point to a valid `Proc` whose `p_reg` and `p_seg`
/// contain valid register values for the saved resume mode (user or
/// kernel). Must be called in ring 0 with interrupts disabled. Never
/// returns.
#[unsafe(no_mangle)]
#[unsafe(naked)]
pub unsafe extern "C" fn restore(proc_ptr: *const u8) -> ! {
    core::arch::naked_asm!(
        // Use IRETQ instead of SYSRETQ.  QEMU's SYSRETQ does not set
        // SS, leaving the kernel value 0x0010 (RPL=0).  This causes the
        // timer ISR's iretq to #GP (SS.RPL=0 vs CPL=3).
        //
        // Save proc_ptr in r15, load CR3, then build iretq frame

        // from p_reg and load all user registers.
        "mov    r15, rdi",
        // Release the BKL for the process being resumed: this path abandons the
        // kernel stack without unwinding the matching `bkl_enter` frames, so
        // drop the whole per-CPU depth and unlock once. Clobbering caller-saved
        // registers is safe here because they are reloaded from p_reg below and
        // r15 (proc_ptr) is preserved.
        // Known latent gap: a handled kernel-mode #PF later resumed at RPL 0
        // continues without the BKL (KNOWN_ISSUES item 5 keeps that path dormant).
        "call   {bkl_release_all}",
        // Mask IRQ 0 (PIT timer) — covers the entire swapgs → iretq window.
        "in     al, 0x21",
        "or     al, 0x01",
        "out    0x21, al",
        // Load the new thread's FS base (TLS thread pointer) from
        // Proc.p_tls at the registered offset. Skipped when the offset is
        // unset or the value is 0. Clobbers rax/rcx/rdx, which are reloaded
        // from p_reg below.
        "lea    rax, [rip + {tls_off}]",
        "mov    rax, [rax]",
        "test   rax, rax",
        "jz     3f",
        "mov    rdx, [r15 + rax]",
        "test   rdx, rdx",
        "jz     3f",
        "mov    ecx, 0xC0000100",   // IA32_FS_BASE
        "mov    rax, rdx",
        "shr    rdx, 32",
        "wrmsr",
        "3:",
        // Load CR3 from p_seg.p_cr3 at offset 256.
        "mov    rdi, [r15 + 256]",
        "mov    cr3, rdi",
        // Build the iretq frame. The resume mode comes from p_reg[184] (the
        // CS saved by the context-save path): RPL 3 iretq's into ring 3 with
        // the user selectors (5-entry frame); RPL 0 iretq's back into kernel
        // mode at the faulting instruction — switch to the interrupted
        // kernel stack and build a 3-entry frame (a same-privilege iretq
        // pops only RIP/CS/RFLAGS, leaving RSP at the fault-time kernel
        // stack position with the interrupted syscall's state intact below).
        "mov    rax, [r15 + 184]",
        "test   rax, 3",
        "jz     4f",
        "push   0x0013",                    // SS (user data)
        "push   qword ptr [r15 + 168]",     // user RSP
        "push   qword ptr [r15 + 176]",     // RFLAGS
        "push   0x001B",                    // CS (user code)
        "push   qword ptr [r15 + 160]",     // RIP
        "jmp    5f",
        "4:",
        "mov    rsp, [r15 + 168]",          // kernel RSP at fault time
        "push   qword ptr [r15 + 176]",     // RFLAGS
        "push   0x0008",                    // CS (kernel code)
        "push   qword ptr [r15 + 160]",     // RIP (faulting kernel instruction)
        "5:",
        // Conditional swapgs: a user resume swaps (kernel GS → user GS); a
        // kernel resume keeps the kernel GS that was active mid-syscall.
        // rax is scratch here and immediately overwritten by the register
        // loads below.
        "mov    rax, [r15 + 184]",
        "test   rax, 3",
        "jz     6f",
        "swapgs",
        "6:",
        // Reload the resumed process's FPU/SIMD state. The kernel is built with SSE and does not
        // otherwise preserve a process's vector registers, so a value the process kept live in an
        // XMM register comes back as the kernel's own leftovers (see `kernel::fpu`). Done here,
        // before `r15` is overwritten by the user's r15 below.
        "mov    rax, [rip + {fpu_off}]",
        "test   rax, rax",
        "jz     11f",
        "mov    rdx, [r15 + rax]",
        "test   rdx, rdx",
        "jz     11f",
        "fxrstor [rdx]",
        "11:",
        // Load user registers from p_reg via r15.
        "mov    rax, [r15]",
        "mov    rbx, [r15 + 8]",
        "mov    rcx, [r15 + 16]",
        "mov    rdx, [r15 + 24]",
        "mov    rsi, [r15 + 32]",
        "mov    rdi, [r15 + 40]",
        "mov    r8, [r15 + 48]",
        "mov    r9, [r15 + 56]",
        "mov    r10, [r15 + 64]",
        "mov    r11, [r15 + 72]",
        "mov    r12, [r15 + 80]",
        "mov    r13, [r15 + 88]",
        "mov    r14, [r15 + 96]",
        "mov    rbp, [r15 + 112]",
        "mov    r15, [r15 + 104]",
        // Disable interrupts before unmasking the timer to prevent
        // a timer interrupt from firing in kernel mode between the
        // unmask and iretq. The iretq restores IF from the frame's
        // RFLAGS (which has IF=1 for user processes), so interrupts
        // are re-enabled atomically with the return to user mode.
        "cli",
        // Save RAX before unmasking IRQ0 — in/out clobber AL,
        // corrupting the low byte of the return value loaded from p_reg.
        "push   rax",
        // Unmask IRQ 0 right before iretq.
        "in     al, 0x21",
        "and    al, 0xfe",
        "out    0x21, al",
        "pop    rax",
        "iretq",
        tls_off = sym TLS_FS_BASE_OFF,
        fpu_off = sym FPU_STATE_OFF,
        bkl_release_all = sym crate::hal::bkl_release_all,
    );
}

// The syscall handler pointer and the per-CPU saved-user-RSP accessor are
// available on every build so the host suite can read logical CPU 0's record;
// the naked `syscall_entry` itself is only assembled on the kernel target.
pub mod syscall_abi {
    use core::sync::atomic::AtomicU64;

    /// Byte offset of `kernel_stack_top` inside `CpuLocalVars`, addressed as
    /// `gs:[KERNEL_STACK_TOP_OFF]` by the syscall entry.
    #[cfg(target_os = "minix")]
    pub(crate) const KERNEL_STACK_TOP_OFF: usize =
        core::mem::offset_of!(crate::cpulocals::CpuLocalVars, kernel_stack_top);

    /// Byte offset of `saved_user_rsp` inside `CpuLocalVars`, addressed as
    /// `gs:[SAVED_USER_RSP_OFF]` by the syscall entry and `saved_user_rsp()`.
    #[cfg(target_os = "minix")]
    pub(crate) const SAVED_USER_RSP_OFF: usize =
        core::mem::offset_of!(crate::cpulocals::CpuLocalVars, saved_user_rsp);

    /// Kernel data selector (GDT index 4, DPL 0). `SYSCALL` derives SS from STAR
    /// and lands on the DPL-3 user data slot, so `syscall_entry` re-selects this
    /// one; see the comment there.
    #[cfg(target_os = "minix")]
    const KERNEL_DS_SEL: u16 =
        crate::segments::gsel(crate::segments::GDATA_SEL, crate::segments::SEL_KPL);

    /// Global pointer to the syscall C handler.
    #[unsafe(no_mangle)]
    pub static SYSCALL_HANDLER_PTR: AtomicU64 = AtomicU64::new(0);

    /// Read the current CPU's saved user RSP.
    ///
    /// Written by `syscall_entry` before it switches to the kernel stack, then
    /// read when the iretq frame is built and by `save_proc_regs` and
    /// `save_fault_context`.
    #[cfg(target_os = "minix")]
    pub fn saved_user_rsp() -> u64 {
        // Before `init_tss_for_boot` the GS base is 0, so there is no saved RSP
        // to read; report 0 instead of dereferencing the null base.
        // SAFETY: `rdmsr` is privileged and this path only runs in ring 0 on
        // the kernel target.
        let gs_base = unsafe { crate::asm::rdmsr(crate::cpu_msr::msr::GS_BASE) };
        if gs_base == 0 {
            return 0;
        }
        let rsp: u64;
        // SAFETY: the GS base points at this CPU's `CpuLocalVars` and the
        // offset names a field inside it, so the load reads owned static
        // storage.
        unsafe {
            core::arch::asm!(
                "mov {rsp}, qword ptr gs:[{off}]",
                rsp = out(reg) rsp,
                off = const SAVED_USER_RSP_OFF,
                options(nostack, preserves_flags),
            );
        }
        rsp
    }

    /// Read logical CPU 0's saved user RSP.
    ///
    /// The host build never runs `syscall_entry`, so tests read the field that
    /// the syscall entry would populate on CPU 0.
    #[cfg(not(target_os = "minix"))]
    pub fn saved_user_rsp() -> u64 {
        // SAFETY: CPU 0's storage is a valid static entry and the host test
        // suite is single-threaded (`RUST_TEST_THREADS = 1`), so no other test
        // mutates this field concurrently.
        unsafe { (*crate::cpulocals::cpu_local_vars(0)).saved_user_rsp }
    }

    /// Set the syscall handler pointer.
    ///
    /// # Safety
    ///
    /// Caller must ensure the page table is valid and the virtual address is mapped.
    pub unsafe fn set_syscall_handler(handler: unsafe extern "C" fn(*const u64)) {
        SYSCALL_HANDLER_PTR.store(
            handler as usize as u64,
            core::sync::atomic::Ordering::Release,
        );
    }

    /// Load the raw handler pointer value.
    pub fn get_syscall_handler_raw() -> u64 {
        SYSCALL_HANDLER_PTR.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Syscall entry point — called by hardware via `syscall` instruction.
    ///
    /// Saves all registers on the **kernel stack** (not the user stack),
    /// so no user stack data is ever corrupted.  The iretq return also
    /// builds its frame on the kernel stack — the CPU automatically
    /// switches to the user stack (from the frame's old_RSP field)
    /// during iretq itself.
    ///
    /// # Safety
    ///
    /// `entry` must point to a valid, writable page table entry.
    #[cfg(target_os = "minix")]
    #[unsafe(no_mangle)]
    #[unsafe(naked)]
    pub unsafe extern "C" fn syscall_entry() {
        core::arch::naked_asm!(
            "swapgs",
            // `swapgs` made GS this CPU's per-CPU pointer, so both the saved
            // user RSP and the kernel stack top come from `gs:[offset]` rather
            // than a global shared by every CPU. From here until iretq, the
            // user stack is never touched.
            "mov    qword ptr gs:[{saved_rsp}], rsp",
            "mov    rsp, qword ptr gs:[{kstack_top}]",
            // Save 15 registers on the kernel stack (incl. rbp — callee-saved).
            "push   rbp",
            "push   r15",
            "push   r14",
            "push   r13",
            "push   r12",
            "push   r11",
            "push   r10",
            "push   r9",
            "push   r8",
            "push   rdi",
            "push   rsi",
            "push   rdx",
            "push   rcx",
            "push   rbx",
            "push   rax",
            // `SYSCALL` derives SS from STAR (`STAR[63:48] + 8 = 0x10`), which
            // names GDT index 2: the DPL-3 user data descriptor. QEMU's `iretq`
            // reloads and DPL-validates SS even for a same-privilege return, so
            // an interrupt taken while this syscall runs would #GP with error
            // code 0x10 (KNOWN_ISSUES item 96). rax is already saved here, so
            // re-select the DPL-0 kernel data descriptor once; every frame
            // pushed for the rest of this syscall then carries a selector the
            // return will accept.
            "mov    ax, {kernel_ds}",
            "mov    ss, ax",
            "mov    rdi, rsp",
            "sub    rsp, 40",
            "lea    rax, [rip + {ptr}]",
            "mov    rax, [rax]",
            "test   rax, rax",
            "jnz    2f",
            // Handler is NULL — print 'N' to COM1
            "push   rax",
            "push   rdx",
            "mov    al, 0x4E",  // 'N'
            "mov    dx, 0x3F8",
            "out    dx, al",
            "pop    rdx",
            "pop    rax",
            "jmp    1f",
            "2:",
            "call   rax",
            "1:",
            "add    rsp, 40",
            "pop    rax",
            "pop    rbx",
            "pop    rcx",
            "pop    rdx",
            "pop    rsi",
            "pop    rdi",
            "pop    r8",
            "pop    r9",
            "pop    r10",
            "pop    r11",
            "pop    r12",
            "pop    r13",
            "pop    r14",
            "pop    r15",
            "pop    rbp",
            // All registers restored.  RSP = kernel stack base.
            // Build iretq frame on the **kernel** stack, not on the
            // user stack.  The iretq instruction reads old_SS and
            // old_RSP from this frame and switches stacks atomically.
            // RAX = return value (preserved through pop chain).
            // RCX = user RIP, R11 = user RFLAGS.
            "push   0x0013",                    // SS
            "push   qword ptr gs:[{saved_rsp}]", // user RSP
            "push   r11",                       // user RFLAGS
            "push   0x001B",                    // CS
            "push   rcx",                       // user RIP
            "swapgs",
            "iretq",
            ptr = sym SYSCALL_HANDLER_PTR,
            kstack_top = const KERNEL_STACK_TOP_OFF,
            saved_rsp = const SAVED_USER_RSP_OFF,
            kernel_ds = const KERNEL_DS_SEL,
        );
    }
}

// FPU: FXSAVE, FXRSTOR, FNINIT, FNCLEX

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn fxsave(buf: &mut [u8; 512]) {
    unsafe {
        asm!("fxsave [{}]", in(reg) buf.as_mut_ptr(), options(nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn fxrstor(buf: &[u8; 512]) {
    unsafe {
        asm!("fxrstor [{}]", in(reg) buf.as_ptr(), options(nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn fninit() {
    unsafe {
        asm!("fninit", options(nomem, nostack));
    }
}

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn fnclex() {
    unsafe {
        asm!("fnclex", options(nomem, nostack));
    }
}

// TSC / CPUID

///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
#[inline]
pub unsafe fn rdtsc() -> u64 {
    let low: u32;
    let high: u32;
    unsafe {
        asm!(
            "rdtsc",
            out("eax") low,
            out("edx") high,
            options(nomem, nostack),
        );
    }
    (low as u64) | ((high as u64) << 32)
}

/// Execute the CPUID instruction.
///
/// # Safety
///
/// Executes a privileged instruction. Caller must be in ring 0.
pub unsafe fn cpuid(leaf: u32) -> (u32, u32, u32, u32) {
    let a: u32;
    let b: u32;
    let c: u32;
    let d: u32;
    unsafe {
        asm!(
            "push rbx",
            "mov eax, ecx",
            "cpuid",
            "mov esi, ebx",
            "pop rbx",
            "mov edi, edx",
            out("eax") a,
            out("esi") b,
            lateout("ecx") c,
            out("edi") d,
            in("ecx") leaf,
            options(preserves_flags, nomem, nostack),
        );
    }
    (a, b, c, d)
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_functions_compile() {
        // Verify the function signatures compile at the type level
        fn _is_fn(_f: unsafe fn(u16) -> u8) {}
        fn _is_fn2(_f: unsafe fn() -> u64) {}
        fn _is_fn3(_f: unsafe fn(u64)) {}
        _is_fn(inb);
        _is_fn2(read_cr3);
        _is_fn3(write_cr3);
    }

    #[test]
    fn test_ld_dr_returns_u64() {
        // ld_dr returns u64; calling with invalid reg returns 0
        let val = unsafe { ld_dr(99) };
        assert_eq!(val, 0);
    }

    #[test]
    fn test_msr_star() {
        assert_eq!(crate::cpu_msr::msr::STAR, 0xC000_0081);
    }

    #[test]
    fn test_rdtsc_monotonic() {
        // RDTSC should return non-decreasing values.
        let a = unsafe { rdtsc() };
        let b = unsafe { rdtsc() };
        assert!(b >= a, "TSC must be monotonic");
    }

    #[test]
    fn test_cpuid_basic_info() {
        // Leaf 0 returns the maximum basic leaf in EAX.
        let (eax, ebx, ecx, edx) = unsafe { cpuid(0) };
        assert!(eax >= 1, "cpuid leaf 0 should report at least leaf 1");
        // Vendor string: ebx:edx:ecx = "GenuineIntel" or "AuthenticAMD" etc.
        // Just verify none of the vendor string registers are zero (some VM
        // environments may have different strings, but non-zero is a safe bet).
        assert!(
            ebx != 0 || edx != 0 || ecx != 0,
            "cpuid vendor string should not be all-zero"
        );
    }

    #[test]
    fn test_str_sel_result() {
        // STR returns the segment selector of the Task Register.
        // STR is accessible from ring 3, so this is safe in a test binary.
        let sel = unsafe { str_sel() };
        // In long mode, the TR is always present and has a non-zero selector.
        assert!(sel != 0, "Task Register selector must be non-zero");
    }

    #[test]
    fn test_sgdt_result() {
        // SGDT is accessible from ring 3; it stores the GDTR.
        let mut desc: [u8; 10] = [0u8; 10];
        unsafe {
            sgdt(&mut desc);
        }
        let _limit = u16::from_ne_bytes([desc[0], desc[1]]);
        let base = u64::from_ne_bytes([
            desc[2], desc[3], desc[4], desc[5], desc[6], desc[7], desc[8], desc[9],
        ]);
        assert!(base != 0, "GDT base must be non-zero");
    }

    #[test]
    fn test_cpuid_extended_info() {
        // Extended leaf 0x80000000 reports the maximum extended leaf.
        let (eax, _, _, _) = unsafe { cpuid(0x80000000u32) };
        // Must be >= 0x80000000; reasonable systems support at least
        // 0x80000008 (address space sizes).
        assert!(eax >= 0x80000000, "max extended leaf must be >= 0x80000000");
    }

    #[test]
    fn test_rdtsc_returns_u64() {
        let tsc = unsafe { rdtsc() };
        // TSC is a monotonically increasing counter, so any value is valid.
        let _: u64 = tsc;
    }

    #[test]
    fn test_fx_and_fn_compiles() {
        // FPU init instructions (FNINIT, FNCLEX) are accessible from ring 3.
        unsafe {
            fninit();
            fnclex();
        }
    }

    #[test]
    fn test_read_cr0_2_3_4_type_check() {
        // Verify the function signatures: read_cr* return u64.
        // We cannot call these from usermode (privileged instruction), so
        // we verify the types statically.
        fn _u64_fn(_: unsafe fn() -> u64) {}
        _u64_fn(read_cr0);
        _u64_fn(read_cr2);
        _u64_fn(read_cr3);
        _u64_fn(read_cr4);
    }

    #[test]
    fn test_hlt_type_check() {
        // HLT is ring-0 only; verify the signature compiles.
        fn _void_fn(_: unsafe fn()) {}
        _void_fn(hlt);
    }

    #[test]
    fn test_inb_outb_type_check() {
        // IN/OUT are privileged in long mode; verify signatures compile.
        fn _in(_: unsafe fn(u16) -> u8) {}
        fn _out(_: unsafe fn(u16, u8)) {}
        _in(inb);
        _out(outb);
    }
}
