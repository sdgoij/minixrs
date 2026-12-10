//! Placement probe — `diag placehint`.
//!
//! Forks three children that report the CPU SCHED recorded for them (`pick_cpu`'s
//! placement, applied via `SCHEDULING_INHERIT`) and then block reading a pipe, so
//! `hangdump` also shows where each child is running.
//!
//! The report is what makes the placement non-vacuous: SCHED only answers for a
//! process it was told about, and it is the server, not the kernel's pull-steal,
//! that chose the CPU. A user process cannot call SCHED directly, so the child
//! asks PM (`PM_GETEPINFO` on itself), which relays the question to SCHED.
//! Without the fork wiring SCHED has no slot for the child, the relay fails, and
//! no `sched_cpu=1` line appears. Three children are forked so `pick_cpu`'s
//! balancing places at least one on the AP: the tracked per-CPU loads stay within
//! one of each other, so one of three consecutive placements always lands on the
//! currently less-loaded CPU. The `smp-place` gate matches a
//! `placehint: child sched_cpu=1` line and requires the `SMP: AP user entry`
//! marker (a user process actually ran on the AP).

use crate::{write_err, write_out};

/// Print `placehint: child sched_cpu=<n>` for the caller. `<n>` is -1 when the
/// query fails (in particular, when SCHED was never told about this process).
fn report() {
    // `-1` asks PM about the caller itself; a user process cannot learn its own
    // endpoint (SYS_GETINFO is not in the user privilege's call mask), so PM
    // substitutes the sender it already knows.
    let cpu = minix_rt::pm_sched_cpu();
    let mut buf = [0u8; 40];
    let prefix = b"placehint: child sched_cpu=";
    let mut p = prefix.len();
    buf[..p].copy_from_slice(prefix);
    if cpu < 0 {
        buf[p] = b'-';
        buf[p + 1] = b'1';
        p += 2;
    } else {
        let mut v = cpu as u32;
        let mut tmp = [0u8; 10];
        let mut n = 0;
        if v == 0 {
            tmp[0] = b'0';
            n = 1;
        } else {
            while v > 0 {
                tmp[n] = b'0' + (v % 10) as u8;
                v /= 10;
                n += 1;
            }
        }
        for i in 0..n {
            buf[p + i] = tmp[n - 1 - i];
        }
        p += n;
    }
    buf[p] = b'\n';
    p += 1;
    write_out(&buf[..p]);
}

/// `diag placehint` — fork three pipe-blocked children that report their SCHED
/// placement, then dump every process's CPU so the gate can see where they run.
pub fn placehint(_args: &[&str]) -> i32 {
    let (r, w) = match minix_std::fs::pipe() {
        Ok(fds) => fds,
        Err(_) => {
            write_err(b"placehint: pipe failed\n");
            return 1;
        }
    };

    let mut children = [0i32; 3];
    for slot in children.iter_mut() {
        let pid = minix_rt::fork();
        if pid == 0 {
            // Child: report SCHED's placement, then block reading the pipe. The
            // parent keeps the write end open and never writes, so this read
            // blocks until the parent exits.
            let _ = minix_rt::close(w);
            report();
            let mut byte = [0u8; 1];
            let _ = minix_rt::read(r, &mut byte);
            minix_rt::exit(0);
        }
        if pid < 0 {
            write_err(b"placehint: fork failed\n");
            return 2;
        }
        *slot = pid;
    }

    let _ = minix_rt::close(r);
    // Let every child reach its report and blocking read before the dump.
    for _ in 0..128 {
        let _ = minix_rt::getpid();
    }

    minix_rt::hang_dump();
    write_out(b"placehint: dumped\n");

    // Waking the children (EOF) and reaping them keeps the shell's prompt from
    // waiting on orphans.
    let _ = minix_rt::close(w);
    for pid in children {
        let _ = minix_rt::waitpid(pid, 0);
    }
    0
}
