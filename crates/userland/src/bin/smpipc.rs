//! SMP IPC regression probe: `/bin/smpipc`.
//!
//! Each cycle forks four workers that run a series of VFS round trips. The gate
//! boots with `-smp 2`, so while one worker runs on the BSP the idle AP steals a
//! queued sibling and a client runs on the AP while VFS stays on the BSP. VFS
//! blocks in RECEIVE between requests, and the BSP has nothing else to run, so
//! it idles inside VFS's blocked syscall. The next request from the AP wakes VFS
//! from there. On x86 that resume used to return through the syscall pop chain,
//! which carries only the blocked call's dispatch result (`OK`), not the sender
//! endpoint the wake wrote into `p_reg`; VFS then answered endpoint 0 (PM) and
//! the real client waited forever (KNOWN_ISSUES item 97b).
//!
//! A lost reply leaves a worker blocked in its VFS receive, so this process's
//! `waitpid` never returns and the completion line never prints. The marker is
//! therefore the assertion: it can only appear after every round trip answered.
//!
//! Expect `smpipc: all workers completed VFS round trips` and exit 0.

#![no_std]
#![no_main]

/// Host-only panic handler required for clippy/lint compilation.
#[cfg(all(not(test), not(target_os = "minix")))]
#[panic_handler]
fn host_panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

/// Round trips per worker. Each is an `open("/")` plus a `close`, so two VFS
/// requests, and VFS must answer all of them.
const ROUNDS: i32 = 16;

/// Workers per cycle. More than one is what makes a placement on the AP
/// certain: while one runs on the BSP, the idle AP steals a queued sibling.
const WORKERS: usize = 4;

/// Fork/wait cycles per invocation. Placement and the BSP's idle window are
/// timing dependent, so one cycle can miss; a lost reply in any cycle leaves a
/// worker blocked and the whole run hangs, so repeating makes a miss carry no
/// cost to the assertion.
const CYCLES: i32 = 16;

/// Pause between round trips on the worker's CPU. The window needs VFS to have
/// reached its blocking `RECEIVE` on the BSP before the AP sends again: a send
/// that arrives while VFS is still running is queued instead, and the BSP never
/// idles in VFS's frame. This pause lets VFS finish the previous reply and
/// block, which makes the order the test needs the common one rather than a
/// race.
const SETTLE: u32 = 20_000;

fn settle() {
    for _ in 0..SETTLE {
        core::hint::spin_loop();
    }
}

fn round_trips() {
    settle();
    for _ in 0..ROUNDS {
        // `open` is VFS's request path: the kernel forwards it with a
        // `sendrec`, so the call blocks in a receive until VFS answers.
        if let Ok(fd) = unsafe { minix_std::fs::open(b"/", minix_std::fs::O_RDONLY, 0) } {
            let _ = minix_std::fs::close(fd);
        }
        settle();
    }
}

fn run() -> Result<(), i32> {
    for _ in 0..CYCLES {
        let mut pids = [0i32; WORKERS];
        for slot in pids.iter_mut() {
            match unsafe { minix_std::process::fork() } {
                Ok(0) => {
                    round_trips();
                    minix_std::process::exit(0);
                }
                Ok(pid) => *slot = pid,
                Err(_) => {
                    userland::write_err(b"smpipc: fork failed\n");
                    return Err(1);
                }
            }
        }

        for &pid in &pids {
            if minix_std::process::waitpid(pid, 0).is_err() {
                userland::write_err(b"smpipc: waitpid failed\n");
                return Err(2);
            }
        }
    }

    userland::write_out(b"smpipc: all workers completed VFS round trips\n");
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
