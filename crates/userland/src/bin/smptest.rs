//! SMP execution test — `/bin/smptest`.
//!
//! Two CPU-bound children increment one counter in a `MAP_SHARED` page. The
//! parent forks both, waits for both, and checks the counter reached exactly
//! twice the per-child iteration count. A child that never got a CPU leaves the
//! total short and the parent's `waitpid` unanswered, which the gate reports as
//! this step not answering.
//!
//! Under `-smp 2` the scheduler can place the second child on the AP, so this
//! drives the AP's user-entry path as well as the shared-frame path a `fork`
//! must preserve. On one CPU it still passes: both children advance the same
//! counter, just on the BSP.
//!
//! Expect `smptest: both children advanced counter=10000000` and exit 0.

#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Host-only panic handler — required for clippy/lint compilation.
#[cfg(all(not(test), not(target_os = "minix")))]
#[panic_handler]
fn host_panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

/// Iterations per child. Large enough that a child is still running when the
/// scheduler places it, so the placement policy has work to move.
const PER_CHILD: u64 = 5_000_000;

const PAGE: usize = 4096;

fn run() -> Result<(), i32> {
    let fd = minix_std::fs::memfd_create(0).map_err(|_| {
        userland::write_err(b"smptest: memfd_create failed\n");
        1
    })?;
    minix_std::fs::truncate(fd, PAGE as i64).map_err(|_| {
        userland::write_err(b"smptest: ftruncate failed\n");
        2
    })?;
    let base = unsafe {
        minix_std::vmem::mmap(
            core::ptr::null_mut(),
            PAGE,
            minix_std::vmem::PROT_READ | minix_std::vmem::PROT_WRITE,
            minix_std::vmem::MAP_SHARED,
            fd,
            0,
        )
    };
    if base == minix_std::vmem::MAP_FAILED {
        userland::write_err(b"smptest: mmap failed\n");
        return Err(3);
    }

    // Layout in the shared page: counter at 0, child completion flags at 8 and
    // 12. The page is page-aligned, so the u64 counter is 8-byte aligned.
    let counter = base as *const AtomicU64;
    let flags = base as *const AtomicU32;
    let done0 = unsafe { flags.add(2) };
    let done1 = unsafe { flags.add(3) };
    unsafe {
        (*counter).store(0, Ordering::Relaxed);
        (*done0).store(0, Ordering::Relaxed);
        (*done1).store(0, Ordering::Relaxed);
    }

    let mut pids = [0i32; 2];
    for (which, pid_slot) in pids.iter_mut().enumerate() {
        match unsafe { minix_std::process::fork() } {
            Ok(0) => {
                for _ in 0..PER_CHILD {
                    unsafe { (*counter).fetch_add(1, Ordering::Relaxed) };
                }
                unsafe {
                    if which == 0 {
                        (*done0).store(1, Ordering::Relaxed);
                    } else {
                        (*done1).store(1, Ordering::Relaxed);
                    }
                }
                minix_std::process::exit(0);
            }
            Ok(pid) => *pid_slot = pid,
            Err(_) => {
                userland::write_err(b"smptest: fork failed\n");
                return Err(4);
            }
        }
    }

    for &pid in &pids {
        let (_, status) = minix_std::process::waitpid(pid, 0).map_err(|_| {
            userland::write_err(b"smptest: waitpid failed\n");
            5
        })?;
        if status != 0 {
            userland::write_err(b"smptest: a child failed\n");
            return Err(6);
        }
    }

    let total = unsafe { (*counter).load(Ordering::Relaxed) };
    if unsafe { (*done0).load(Ordering::Relaxed) } == 0
        || unsafe { (*done1).load(Ordering::Relaxed) } == 0
    {
        userland::write_err(b"smptest: a child did not report done\n");
        return Err(7);
    }
    if total != 2 * PER_CHILD {
        userland::write_err(b"smptest: shared counter is short\n");
        return Err(8);
    }

    // The expected line is fixed: each child adds exactly PER_CHILD, so the total
    // is deterministic and a lost update would not reach it.
    userland::write_out(b"smptest: both children advanced counter=10000000\n");
    Ok(())
}

#[allow(clippy::missing_safety_doc)]
#[unsafe(no_mangle)]
pub unsafe fn main(_argc: i32, _argv: *const *const u8) -> i32 {
    match run() {
        Ok(()) => 0,
        Err(code) => code,
    }
}
