# SCHED-driven CPU placement (sub-project)

Status: un-parked (2026-12-10). The boot handshake is enabled as a
placement-only scheduler: SCHED chooses each process's CPU (`pick_cpu`) and
applies it with `SYS_SCHEDULE`, but does NOT register as the kernel scheduler
(`p_scheduler` stays NULL), so the kernel keeps scheduling and `proc_no_time`
only renews the quantum. That sidesteps the `notify_scheduler` lost wake that
blocked RISC-V and AArch64, so the handshake is green on all three arches while
the kernel remains the scheduler. Fully SCHED-owned scheduling
(`p_scheduler = SCHED`) still waits on fixing `notify_scheduler`.

What is wired now:

- `pm_server_main` calls `sched_init()` after `init_boot_procs`. It takes over
  only init (the one non-PRIV user process at that point), at the arch boot
  priority (`USER_PRIORITY`) and `DEFAULT_USER_TIME_SLICE`. It does not scan the
  whole table: the boot servers are not yet marked `PRIV_PROC` when this runs, so
  a `!PRIV_PROC` scan would take over all of them and skew `pick_cpu`'s load view
  (measured: 12 slots at CPU 0 before the first fork, so `pick_cpu` always chose
  CPU 1). This matches C `sched_init`, which asserts the only such process is
  init.
- PM's fork path sends `SCHEDULING_INHERIT` (child endpoint, parent, priority,
  quantum) to SCHED and lets SCHED schedule the child. A child of a system
  process inherits from init instead (C's `sched_start_user`).
- PM's `exit_proc` sends a best-effort `SCHEDULING_STOP` on the dying process's
  behalf, so `pick_cpu`'s per-CPU load counts do not drift as processes die and
  their slots are reused. It does not wait for SCHED, so a wedged SCHED cannot
  block an exit.
- `schedule_process` skips `SYS_SCHEDCTL` (placement-only, see below) and applies
  priority, quantum and CPU with `SYS_SCHEDULE` alone.
- `SCHEDULING_QUERY` (this port only) plus a `PM_GETEPINFO` self-query let
  `diag placehint` read the CPU `pick_cpu` recorded for a forked child, which is
  the non-vacuous placement evidence (milestone 5).

The committed SCHED-side fixes from the park (plain `SEND` reply, PM/RS
`accept_message`, `SCHED_PROC_NR = 4`, `is_system_proc`, `SCHEDULING_INHERIT`
with slot reuse) are now active.

## Root cause of the x86 wedge (measured 2026-12-10)

Boot processes start at `user_priority()` (x86: 7), but `sched_init` handed init to SCHED
at `USER_Q` (5), so a user process outranked the servers. Two defects then bit:

- `sched_proc` changed a linked process's `p_priority` without unlinking it from its old
  bucket, orphaning every process behind it in that queue. That is the measured wedge: VM
  stayed runnable with its rip in `pt_new_for_fork` and was never picked again.
- `enqueue`'s preempt path dequeued the running process while marking it `PREEMPTED`, and
  no interrupt path re-linked it, so the run queue drained (`hangdump` showed `tty`/`mfs`
  `rts=0x4000` and absent from `runq:`, with an empty queue).

Taking init over at `USER_PRIORITY` (equal to the servers, matching C's `SRV_Q == USER_Q`)
removes the cross-priority preemption, and the `sched_proc` relink matches C. With those,
x86 is green on every gate and a fork's child is placed on CPU 1 while the services stay
on the BSP.

## Placement-only, and what it leaves for later

The handshake is green on all three arches only because SCHED is placement-only:
`schedule_process` does not call `SYS_SCHEDCTL`, so a SCHED-managed process's
`p_scheduler` stays NULL. `proc_no_time` then renews the quantum and never calls
`notify_scheduler`, whose lost wake (measured earlier: RISC-V
`coreutils-minix` and the 2-CPU `smp-cpus` step hung) was the only thing that
blocked the earlier, fully SCHED-owned attempt. `SYS_SCHEDULE` still lands the
priority, quantum and CPU: the CPU hint is applied by `apply_cpu_hint` in
`do_schedule_handler`, whose `p_scheduler` check is disabled.

Fully SCHED-owned scheduling (`p_scheduler = SCHED`, `notify_scheduler` on
quantum expiry) still waits on fixing that lost wake; `sys_schedctl` is kept in
`sched.rs` for it.

`pick_cpu` chooses the least-loaded started CPU from SCHED's table (`cpu_loads`).
The kernel's pull-steal also moves runnable user work to an idle CPU, so a
placement gate cannot rely on where a process finally runs: pull-steal
rebalances to the same answer (measured: hint-placed children on CPU 0 were
pulled to CPU 1, and the `hangdump` was identical with and without the fork
wiring). The separation is SCHED's recorded choice, read through
`SCHEDULING_QUERY`, which is absent without the fork wiring. STOP keeps that
record from drifting as processes exit.

## Problem (the pre-fix state, kept as history)

PM scheduled every forked child with `SYS_SCHEDULE` directly and never talked to
the SCHED server. `pm.rs::sched_init()` (which sends `SCHEDULING_START` to SCHED
for each boot process) was deliberately not called:

> `sched_init()` is NOT called ... the SCHED server is loaded but its IPC-based
> scheduling init (SCHEDULING_START handshake) deadlocks because PM and SCHED
> both use priority 5 (same queue) and the sched_init SENDREC cycle is
> interruptible by other processes.

Because `sched_init` was disabled, `do_start_scheduling` (the only caller of
`pick_cpu`) never ran on a real boot, so no non-zero hint ever reached the
kernel. Placement was the kernel's pull-steal (SMP-028b), which is why
`smptest`/`smpipc` reached the AP.

## Goal

SCHED is the placement authority: PM sends `SCHEDULING_START` at boot,
`SCHEDULING_INHERIT` on fork and `SCHEDULING_STOP` on exit; SCHED chooses the CPU
(`pick_cpu`) and schedules the process; the kernel honours the hint. Acceptance
is a gate that shows a user process placed on CPU 1 by a hint (not only by
pull-steal), failing without the wiring, green on x86_64, aarch64 and riscv64.

## Diagnosis (2026-12-09, measured)

The deadlock is not about priority and does not need a second CPU. It is a
crossed `sendrec`: SCHED answers with `SENDREC`, not `SEND`. PM's `SENDREC` of
`SCHEDULING_START` finds SCHED's reply in its receive half, then PM sends the
next `SCHEDULING_START` while SCHED is now in the receive half of its own
reply-`sendrec`; SCHED consumes that request as its "reply", loops, and drops it,
so PM waits for an answer that never comes. Reproduced on x86 at `-smp 1` and
`-smp 2`: PM is `RECEIVING` from SCHED with `REPLY_PEND`, SCHED is in
`RECEIVE(ANY)`, and the kernel prints "crossed sendrec: ep 4 -> ep 0". C replies
with `ipc_send` (`.refs/minix-3.3.0/minix/servers/sched/main.c`); changing the
reply from `SENDREC` to `SEND` alone makes the boot reach the shell.

Two further defects had to be fixed on the way:
- `sched.rs::accept_message` accepts `-3 | -4` (CLOCK/IDLE), but PM is endpoint
  0 and RS is 2, so `do_start_scheduling` returned `EPERM` for every process;
  it must accept `PM_PROC_NR`/`RS_PROC_NR`, and its unit test is wrong.
- The boot scope diverges from C: C's `sched_init` takes over only init, and
  C 3.3.0 defines `SRV_Q == USER_Q`, so this note's original premise that C
  gives the boot servers a higher queue is false. Register only init (the user
  process), at its existing arch priority, not a hardcoded 7/5.
  `SCHED_PROC_NR = -7` in `sched.rs` is likewise stale (the real value is 4).

Approach A (raise boot server priority) is rejected: the failure is a lost
message on the sender/receiver pairing, independent of priority and CPU count,
and the C oracle does not raise `SRV_Q`. The fix is the narrowed approach B:
SCHED replies with `SEND`, `accept_message` is corrected, and the boot scope is
init only. PM keeps its synchronous `SENDREC`, matching C.

## Invariants the wiring must keep

- System and boot processes stay on the BSP; only migratable user processes may
  be placed elsewhere, and only on a started CPU.
- A CPU hint and a priority change must be applied together: `apply_cpu_hint`
  re-enqueues a linked process, and a following `sched_proc` changes
  `p_priority` without relinking, which would leave it in the old queue bucket.
- SCHED's slot table must not leak when a process exits (`SCHEDULING_STOP`), and
  a reused endpoint must not be mistaken for the old process.
- Boot order and the server start chain keep working on all three arches; the
  BKL and the priority/preemption path must not livelock.

## Milestones

The status block and the two sections above are current as of 2026-12-10. The
per-milestone text keeps the 2026-12-09/2026-12-10 history; the handshake is
enabled as placement-only and green on all three arches (see `smp-place`).

1. Diagnosis (done 2026-12-09): the crossed-`sendrec` reply, `accept_message`,
   and the boot scope are identified above.
2. Boot `SCHEDULING_START` (done, enabled): the reply is a plain `SEND` (46);
   `accept_message` accepts `PM_PROC_NR` (0) and `RS_PROC_NR` (2) with a corrected
   test; `SCHED_PROC_NR` is the real endpoint 4. `sched_init()` is now called and
   takes over only init, at `USER_PRIORITY`/`DEFAULT_USER_TIME_SLICE`. The earlier
   all-non-PRIV loop was wrong: at that point the boot servers are not yet
   `PRIV_PROC`, so it registered 12 of them at CPU 0 and biased `pick_cpu` there.
   Init-only is what C's `sched_init` asserts.

   Non-vacuity: reverting only the reply to reply-`SENDREC` reproduces
   `kernel: crossed sendrec: ep 4 -> ep 0, message type 0x0 (OK); both were
   awaiting a reply`, and the `accept_message` test fails under the old `-3 | -4`
   convention.
3. Fork `SCHEDULING_INHERIT` (done, enabled, placement-only): SCHED finds the
   parent slot, inherits priority/time slice, `pick_cpu`s over the started CPUs
   and schedules the child with `SYS_SCHEDULE` (no `SYS_SCHEDCTL`, so
   `p_scheduler` stays NULL). A reused slot left `IN_USE` is taken over when the
   generation differs. PM sends `SCHEDULING_INHERIT` from `handle_vfs_reply` and
   lets SCHED schedule the child, so it does not double-schedule.

   The 2026-12-09 wedge (VM stalled in `pt_new_for_fork`) is gone: it came from
   taking init and the servers over at different priorities and from the
   `sched_proc` relink bug, both fixed by matching C (`USER_PRIORITY` for init,
   relink on priority change). Placement-only keeps `p_scheduler` NULL, so the
   `notify_scheduler` lost wake never runs.
4. Exit `SCHEDULING_STOP` and slot reuse (done): PM's `exit_proc` sends a
   best-effort STOP on the dying process's behalf before `VFS_PM_EXIT`, so
   `pick_cpu`'s per-CPU load counts do not drift as processes exit and slots are
   reused. It does not wait for SCHED (a wedged SCHED cannot block an exit); a
   missed stop costs one load unit, not correctness. SCHED clears `IN_USE`.
5. A non-vacuous placement gate (done): `diag placehint` forks three children that
   ask PM (`PM_GETEPINFO` self-query -> `SCHEDULING_QUERY`) which CPU `pick_cpu`
   recorded for them, then `hangdump`s. `smp-place` (2 CPUs, all three arches)
   requires a `placehint: child sched_cpu=1` line and the `SMP: AP user entry`
   marker. Non-vacuity: reverting the INHERIT send makes every child report
   `sched_cpu=-1` (SCHED has no slot) and the gate fails, while before that the
   `hangdump` alone was identical with and without the wiring because pull-steal
   masked the hint. `pick_cpu`'s tracked loads stay within one of each other, so
   one of three consecutive placements lands on the AP.
6. Full `gate-arches` green with the handshake enabled (done): every arch gate
   passes on x86_64, AArch64 and RISC-V, `smp-place` included, with no boot
   regression. Fully SCHED-owned scheduling (`p_scheduler = SCHED`) remains
   future work, gated on the `notify_scheduler` lost wake.

## Measured (2026-12-10)

- `smp-place` on 2 CPUs, all three arches: `placehint: child sched_cpu=1` (one
  child placed on the AP by `pick_cpu`) and `SMP: AP user entry`.
- Without the INHERIT send: every child reports `sched_cpu=-1` (SCHED has no
  slot) and the gate fails.
- `hangdump` after the run: every user descendant is `cpu=00000001` and every
  boot server `cpu=00000000`. That concentration is pull-steal's, and it is why
  the SCHED query, not the dump alone, is the placement evidence.
- `cargo xtask gate-arches` -> `gate-arches: every arch gate passed` (720 gate
  `ok` lines; no riscv64 `coreutils-minix` `Unknown error 32` flake).

## Risks

Fully SCHED-owned scheduling re-opens the `notify_scheduler` lost wake. Under
placement-only the remaining risks are priority starvation of user processes if
`pick_cpu`'s load view drifts (STOP mitigates it), a missed STOP leaving one
stale load unit, and per-arch differences in boot order and the preemption path.
