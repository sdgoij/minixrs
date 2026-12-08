//! PSCI (Power State Coordination Interface) calls for AArch64.
//!
//! The device tree's `/psci` node selects the conduit: `hvc` when PSCI is
//! implemented at EL2 (QEMU virt's default) and `smc` when it is at EL3. Both
//! use the same register contract, so only the trapping instruction differs.

#![cfg(target_arch = "aarch64")]

use arch_common::fdt::PsciMethod;

/// PSCI `CPU_ON` function id for the 64-bit calling convention.
pub const PSCI_CPU_ON_64: u64 = 0xC400_0003;

/// Power on `target_mpidr` and enter it at the physical address `entry` with
/// `context` passed in `x0`.
///
/// Returns the PSCI status: `0` is SUCCESS, and a negative value (in the
/// two's-complement `x0` the firmware writes) is an error.
///
/// # Safety
///
/// `entry` must be a physical address the target can execute with its MMU off
/// (an identity-mapped window), and `context` must stay valid for as long as
/// the target may read it. `method` must be the conduit the platform actually
/// implements; the wrong instruction traps to an exception level that may not
/// exist.
pub unsafe fn cpu_on(method: PsciMethod, target_mpidr: u64, entry: u64, context: u64) -> u64 {
    let status: u64;
    match method {
        PsciMethod::Hvc => {
            // SAFETY: `hvc #0` enters the EL2 firmware that implements PSCI.
            // The register arguments are the PSCI calling convention: x0 the
            // function id, x1 the target MPIDR, x2 the entry point, x3 the
            // context; the firmware returns the status in x0.
            unsafe {
                core::arch::asm!(
                    "hvc #0",
                    inlateout("x0") PSCI_CPU_ON_64 => status,
                    in("x1") target_mpidr,
                    in("x2") entry,
                    in("x3") context,
                    options(nostack),
                );
            }
        }
        PsciMethod::Smc => {
            // SAFETY: `smc #0` enters the EL3 monitor that implements PSCI; the
            // register contract is identical to the HVC conduit above.
            unsafe {
                core::arch::asm!(
                    "smc #0",
                    inlateout("x0") PSCI_CPU_ON_64 => status,
                    in("x1") target_mpidr,
                    in("x2") entry,
                    in("x3") context,
                    options(nostack),
                );
            }
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_on_function_id_is_the_64_bit_call() {
        assert_eq!(PSCI_CPU_ON_64, 0xC400_0003);
    }
}
