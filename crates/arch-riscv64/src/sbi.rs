//! RISC-V SBI (Supervisor Binary Interface) 1.0 calls.
//!
//! SBI provides the interface between S-mode (kernel) and M-mode
//! (OpenSBI firmware). Uses `ecall` with:
//!   a7 = extension ID
//!   a6 = function ID
//!   a0-a5 = arguments
//!   Return: a0 = error code, a1 = value

#![cfg(target_arch = "riscv64")]

/// SBI legacy extension IDs (SBI 0.1 / 1.0 legacy).
pub const SBI_SET_TIMER: u64 = 0;
pub const SBI_CONSOLE_PUTCHAR: u64 = 1;
pub const SBI_CONSOLE_GETCHAR: u64 = 2;
pub const SBI_CLEAR_IPI: u64 = 3;
pub const SBI_SEND_IPI: u64 = 4;
pub const SBI_REMOTE_FENCE_I: u64 = 5;
pub const SBI_REMOTE_SFENCE_VMA: u64 = 6;
pub const SBI_REMOTE_SFENCE_VMA_ASID: u64 = 7;
pub const SBI_SHUTDOWN: u64 = 8;

/// SBI 1.0 DBCN extension for debug console.
pub const SBI_EXT_DBCN: u64 = 0x4442434E;
pub const SBI_EXT_DBCN_CONSOLE_WRITE: u64 = 0;
pub const SBI_EXT_DBCN_CONSOLE_READ: u64 = 1;

/// SBI 1.0 SRST (System Reset) extension.
pub const SBI_EXT_SRST: u64 = 0x53525354;
pub const SBI_EXT_SRST_SYSTEM_RESET: u64 = 0;

/// SBI 1.0 HSM (Hart State Management) extension.
pub const SBI_EXT_HSM: u64 = 0x48534D;
pub const SBI_HSM_HART_START: u64 = 0;
pub const SBI_HSM_HART_STATUS: u64 = 2;

/// SBI 1.0 IPI (Inter-Processor Interrupt) extension.
pub const SBI_EXT_IPI: u64 = 0x735049;
pub const SBI_IPI_SEND: u64 = 0;

/// HSM hart states returned by [`hart_status`].
pub const SBI_HSM_STARTED: u64 = 0;
pub const SBI_HSM_STOPPED: u64 = 1;

/// SBI error `SBI_ERR_ALREADY_STARTED`, encoded as the `a0` word (negative
/// `-5` in the two's-complement return register).
///
/// [`hart_start`] can return this on a platform that has already entered the
/// target hart at `_start` instead of holding it STOPPED; the boot path treats
/// it as a warning and falls back to the CPUs that did come up rather than
/// retrying a start that cannot succeed.
pub const SBI_ERR_ALREADY_STARTED: u64 = (-5i64) as u64;

/// SBI return value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SbiRet {
    pub error: u64,
    pub value: u64,
}

/// Perform a legacy SBI call (SBI v0.1 style, single function).
///
/// `extension` is the legacy extension ID (0-8).
/// `arg0`-`arg2` are the arguments.
///
/// # Safety
///
/// Depends on the specific SBI extension being called; some extensions
/// require valid pointers or specific argument values.
#[inline]
pub unsafe fn sbi_legacy(extension: u64, arg0: u64, arg1: u64, arg2: u64) -> SbiRet {
    let error: u64;
    let value: u64;
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") extension,
            in("a6") 0,
            in("a0") arg0,
            in("a1") arg1,
            in("a2") arg2,
            lateout("a0") error,
            lateout("a1") value,
            options(nomem, nostack),
        );
    }
    SbiRet { error, value }
}

/// Perform an SBI 1.0 extension call (with extension ID in a7, function in a6).
///
/// # Safety
///
/// Depends on the specific SBI extension being called; some extensions
/// require valid pointers or specific argument values.
#[inline]
#[allow(clippy::too_many_arguments)]
pub unsafe fn sbi_ecall(
    ext: u64,
    fid: u64,
    arg0: u64,
    arg1: u64,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
) -> SbiRet {
    let error: u64;
    let value: u64;
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") ext,
            in("a6") fid,
            in("a0") arg0,
            in("a1") arg1,
            in("a2") arg2,
            in("a3") arg3,
            in("a4") arg4,
            in("a5") arg5,
            lateout("a0") error,
            lateout("a1") value,
            options(nomem, nostack),
        );
    }
    SbiRet { error, value }
}

/// Write a single character to the SBI debug console.
pub fn console_putchar(c: u8) {
    unsafe {
        sbi_legacy(SBI_CONSOLE_PUTCHAR, c as u64, 0, 0);
    }
}

/// Set the timer (next timer interrupt) via SBI.
/// `stime_value` is the absolute time in ticks (platform timebase).
pub fn set_timer(stime_value: u64) {
    unsafe {
        sbi_legacy(SBI_SET_TIMER, stime_value, 0, 0);
    }
}

/// Read a character from the SBI debug console.
/// Returns `None` if no character is available, `Some(c)` otherwise.
pub fn console_getchar() -> Option<u8> {
    // Legacy SBI v0.1: a0 = character, or -1 if no data.
    // There is NO separate error code — the value IS the return.
    // Our sbi_legacy captures a0 as "error" and a1 as "value",
    // but for legacy SBI_CONSOLE_GETCHAR, the character is in a0.
    let ret = unsafe { sbi_legacy(SBI_CONSOLE_GETCHAR, 0, 0, 0) };
    let ch = ret.error as i64; // legacy: a0 IS the return value
    if ch < 0 || ch > 255 {
        None
    } else {
        Some(ch as u8)
    }
}

/// Write bytes to the debug console (SBI 1.0 DBCN extension).
/// Returns the number of bytes written, or None on error.
pub fn debug_console_write(buf: &[u8]) -> Option<usize> {
    let phys_addr = buf.as_ptr() as u64;
    let ret = unsafe {
        sbi_ecall(
            SBI_EXT_DBCN,
            SBI_EXT_DBCN_CONSOLE_WRITE,
            phys_addr,
            buf.len() as u64,
            0,
            0,
            0,
            0,
        )
    };
    if ret.error != 0 {
        None
    } else {
        Some(ret.value as usize)
    }
}

/// Read bytes from the debug console (SBI 1.0 DBCN extension).
/// Returns the number of bytes read, or None on error.
pub fn debug_console_read(buf: &mut [u8]) -> Option<usize> {
    let phys_addr = buf.as_mut_ptr() as u64;
    let ret = unsafe {
        sbi_ecall(
            SBI_EXT_DBCN,
            SBI_EXT_DBCN_CONSOLE_READ,
            phys_addr,
            buf.len() as u64,
            0,
            0,
            0,
            0,
        )
    };
    if ret.error != 0 {
        None
    } else {
        Some(ret.value as usize)
    }
}

/// Start `hart` in S-mode at physical address `start_pc`.
///
/// The hart begins executing with `a0 = hart` and `a1 = opaque`, the MMU off
/// and `sstatus.SIE = 0`. `start_pc` must be a physical (identity) address,
/// because the hart runs with paging disabled on entry.
///
/// Returns the SBI error code on failure, including
/// [`SBI_ERR_ALREADY_STARTED`] on a platform that entered the hart at `_start`.
///
/// # Safety
///
/// `start_pc` must be a valid S-mode entry point in a memory region the target
/// hart may execute from, and `hart` must name a hart in the STOPPED state.
/// Starting an arbitrary hart into an arbitrary address is a machine-level
/// operation with no recovery path.
pub unsafe fn hart_start(hart: u64, start_pc: u64, opaque: u64) -> Result<(), u64> {
    // SAFETY: the caller guarantees a valid hart and entry address; the ecall
    // itself clobbers only the SBI argument and return registers.
    let ret = unsafe {
        sbi_ecall(SBI_EXT_HSM, SBI_HSM_HART_START, hart, start_pc, opaque, 0, 0, 0)
    };
    if ret.error == 0 {
        Ok(())
    } else {
        Err(ret.error)
    }
}

/// Report the state of `hart` (`SBI_HSM_STARTED`, `SBI_HSM_STOPPED`, or a
/// platform-specific value).
///
/// The error is returned for an unknown hart or when the HSM extension is not
/// available, which is the cheapest way for the boot path to detect that
/// secondary harts cannot be started.
pub fn hart_status(hart: u64) -> Result<u64, u64> {
    // SAFETY: `hart_status` is a read-only query; the ecall clobbers only the
    // SBI argument and return registers.
    let ret = unsafe { sbi_ecall(SBI_EXT_HSM, SBI_HSM_HART_STATUS, hart, 0, 0, 0, 0, 0) };
    if ret.error == 0 {
        Ok(ret.value)
    } else {
        Err(ret.error)
    }
}

/// Send a supervisor software interrupt to the harts starting at
/// `hart_mask_base` and selected by the bits of `hart_mask`.
///
/// `hart_mask_base` of `u64::MAX` with a mask of one is the SBI 1.0 shorthand
/// for "this hart"; the HSM version used by the boot path passes an explicit
/// base.
pub fn send_ipi(hart_mask: u64, hart_mask_base: u64) -> Result<(), u64> {
    // SAFETY: a software interrupt carries no pointer; the ecall clobbers only
    // the SBI argument and return registers.
    let ret = unsafe {
        sbi_ecall(SBI_EXT_IPI, SBI_IPI_SEND, hart_mask, hart_mask_base, 0, 0, 0, 0)
    };
    if ret.error == 0 {
        Ok(())
    } else {
        Err(ret.error)
    }
}

/// Shut down or reboot the system via SBI SRST.
pub fn system_reset(shutdown: bool) -> ! {
    let reset_type = if shutdown { 0u64 } else { 1u64 }; // 0 = shutdown, 1 = reboot
    unsafe {
        sbi_ecall(
            SBI_EXT_SRST,
            SBI_EXT_SRST_SYSTEM_RESET,
            reset_type,
            0,
            0,
            0,
            0,
            0,
        );
    }
    loop {
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legacy_constants() {
        assert_eq!(SBI_CONSOLE_PUTCHAR, 1);
        assert_eq!(SBI_CONSOLE_GETCHAR, 2);
        assert_eq!(SBI_SHUTDOWN, 8);
    }

    #[test]
    fn test_dbcn_constants() {
        assert_eq!(SBI_EXT_DBCN, 0x4442434E);
        assert_eq!(SBI_EXT_DBCN_CONSOLE_WRITE, 0);
    }

    #[test]
    fn test_srst_constant() {
        assert_eq!(SBI_EXT_SRST, 0x53525354);
    }

    #[test]
    fn test_hsm_and_ipi_constants() {
        // The extension IDs are ASCII big-endian: "HSM" and "sPI".
        assert_eq!(SBI_EXT_HSM, 0x48534D);
        assert_eq!(SBI_EXT_IPI, 0x735049);
        assert_eq!(SBI_HSM_STARTED, 0);
        assert_eq!(SBI_HSM_STOPPED, 1);
        // -5 in the two's-complement `a0` return register.
        assert_eq!(SBI_ERR_ALREADY_STARTED, u64::MAX - 4);
    }
}
