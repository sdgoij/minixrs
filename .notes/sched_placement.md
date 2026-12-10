# SCHED-driven CPU placement (sub-project)

Status: parked (2026-12-10). This session root-caused the x86 boot wedge and made the
enabling green on x86, including real CPU placement (a forked child on CPU 1 chosen by
`pick_cpu`). Enabling it on RISC-V/AArch64 is blocked on the SCHED quantum-expiry notify
path (below), so the enabling is left reverted and the tree is green on every arch.

Dormant fixes now in the working tree (uncommitted, behaviour-neutral while the enabling
is off):

- `arch_common::com::USER_PRIORITY` (per arch), and each arch Hal's `user_priority()` now
  reads it, so PM and the kernel agree on the boot priority.
- `sched_proc` relinks a runnable process when its priority changes, matching C's
  `RTS_SET(RTS_NO_QUANTUM)` then `RTS_UNSET`, which fixes run-queue corruption.
- `do_schedctl`'s KERNEL branch matches C (no second enqueue after `sched_proc`).
- The SCHED server side (plain `SEND` reply, `accept_message` PM/RS, `SCHED_PROC_NR = 4`,
  `is_system_proc`, `SCHEDULING_INHERIT` with slot reuse) is committed and dormant.

Reverted to keep the tree green: the `sched_init()` call in `pm_server_main`, the
`SCHEDULING_INHERIT` send in `handle_vfs_reply` (the fork path is the committed direct
`SYS_SCHEDULE` with `cpu = -1`), and the `test_init_scheduler` boot assertion.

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

## Remaining blocker: the quantum-notify path (RISC-V/AArch64)

With the enabling on, a SCHED-scheduled user process has `p_scheduler = SCHED`, so
`proc_no_time` calls `notify_scheduler` when its quantum expires. That path hangs the
RISC-V 2-CPU smoke gates (`smp-cpus` step 2, `coreutils nproc --all`, which reads
`/proc/cpuinfo`, never answers) and makes the 1-CPU `coreutils-minix` gate flake.
Measured, this session:

- Forcing `proc_no_time` to only renew the quantum (never notify) makes the enabling pass
  3/3 (1-CPU `coreutils-minix`) and 2/2 (2-CPU `smp-cpus`) on RISC-V.
- Parked HEAD passes the same gates, so the difference is the notify path, not the gates.
- `boot`, `fork`, `smp`, `smp-exec`, `smp-ipc`, `smp-cpus` all pass with the enabling on
  x86; `boot`/`fork` pass on AArch64 and RISC-V. Only the RISC-V file-read smoke gates
  hang.
- Making the user privilege non-preemptible did NOT disable the notify for the running
  process, so the fault is in `notify_scheduler`'s `mini_send`/reschedule handshake (a
  lost wake), not in the `is_preemptible` gate.

Next experiment: make SCHED placement-only and leave the kernel the scheduler. In
`schedule_process` (`servers/src/sched.rs`) skip `sys_schedctl` so `p_scheduler` stays
NULL, and apply priority/CPU with `sys_schedule` alone (`do_schedule_handler`'s
`p_scheduler` check is already disabled). `kernel_scheduler(p)` is then true, so
`proc_no_time` only renews the quantum, and placement still lands through
`apply_cpu_hint`. That should be green on every arch and keep the CPU-1 placement. Fully
SCHED-owned scheduling waits on fixing `notify_scheduler`.

Milestones 4 (exit/STOP) and 5 (a dedicated placement gate) are not done. Placement was
demonstrated with `hangdump` on a 2-CPU x86 boot: `init cpu=0`, its forked child
`init*F cpu=1`, and every server on `cpu=0`.

## Problem

PM schedules every forked child with `SYS_SCHEDULE` directly and never talks to
the SCHED server. `pm.rs::sched_init()` (which sends `SCHEDULING_START` to SCHED
for each boot process) is deliberately not called:

> `sched_init()` is NOT called ... the SCHED server is loaded but its IPC-based
> scheduling init (SCHEDULING_START handshake) deadlocks because PM and SCHED
> both use priority 5 (same queue) and the sched_init SENDREC cycle is
> interruptible by other processes.

Because `sched_init` is disabled, `do_start_scheduling` (the only caller of
`pick_cpu`) never runs on a real boot, so no non-zero hint ever reaches the
kernel. Placement today is the kernel's pull-steal (SMP-028b), which is why
`smptest`/`smpipc` still reach the AP.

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

Two further defects must be fixed on the way:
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

The per-milestone text below is the 2026-12-09 record. The status block and the two
sections above are current as of 2026-12-10: the x86 wedge is root-caused and the enabling
is green on x86 (with CPU-1 placement) when turned on; RISC-V/AArch64 are blocked on the
`notify_scheduler` path, so the enabling stays reverted.

1. Diagnosis (done 2026-12-09): the crossed-`sendrec` reply, `accept_message`,
   and the boot scope are identified above.
2. Boot `SCHEDULING_START` (implemented 2026-12-09, parked): the SCHED side is kept and
   dormant. The reply is a plain `SEND` (46); `accept_message` accepts `PM_PROC_NR` (0) and
   `RS_PROC_NR` (2) with a corrected test; `SCHED_PROC_NR` is the real endpoint 4 and is
   carried in the reply's first field; `init_boot_procs` assigns the C parents (init its own
   father, RS's parent init, other boot processes' parent RS), which is independently
   correct and is kept because the gates pass with it. `sched_init()` is rewritten to take
   over only init at `USER_Q`/`DEFAULT_USER_TIME_SLICE`, but it is NOT called.

   Non-vacuity (verified while it was enabled): reverting only the reply to reply-`SENDREC`
   reproduces `kernel: crossed sendrec: ep 4 -> ep 0, message type 0x0 (OK); both were
   awaiting a reply`, and the corrected `accept_message` test fails under the old
   `-3 | -4` convention. The enabling is what wedges the boot; see milestone 3.
3. Fork `SCHEDULING_INHERIT` (implemented 2026-12-09, parked): SCHED's handlers are kept
   and dormant. `SCHEDULING_INHERIT` finds the parent slot, inherits priority/time slice,
   `pick_cpu`s over the started CPUs and schedules the child itself
   (`SYS_SCHEDCTL`/`SYS_SCHEDULE`), so PM would not double-schedule; a reused slot left
   `IN_USE` (STOP is milestone 4) is taken over when the generation differs. PM's fork path
   is reverted to the committed direct `SYS_SCHEDULE` with `cpu = -1`, so a child no longer
   depends on SCHED having a slot, and both the `sched_init()` call and the
   `test_init_scheduler` boot assertion are gone.

   Blocker (measured): enabling the handshake wedges the x86 boot at `init: starting
   shell...`. Captured at a 20 s boot-test watch: `pm` `RECEIVING` from `vm` (ep 8) with
   `REPLY_PEND`, `vm` runnable (`rts=0`) with its saved rip in `pt_new_for_fork`, `init`
   `RECEIVING` from `pm`. The INHERIT handshake itself worked when reached (SCHED received
   it and cleared the child's `NO_PRIV`/`NO_QUANTUM`), so the wedge is downstream in VM's
   fork page-table copy. Ruled out: the preemption/`proc_no_time` theory, since forcing
   quantum renewal (never notifying SCHED) does not change the hang. Next step: root-cause
   why `pt_new_for_fork` stalls when init is SCHED-scheduled, then re-enable milestones 2
   and 3 together.

   Green-tree resolution: reverting just `sched_init()` was not enough (INHERIT then fails
   for every child), so both the `sched_init()` call and the INHERIT send were reverted. The
   tree is green: `boot`/`fork`/`smp`/`smp-exec`/`smp-ipc`/`smp-cpus` on x86, `boot`/`fork`
   on aarch64 and riscv64, and `gate-arches` green. Milestones 4 and 5 are not done.
4. Exit `SCHEDULING_STOP` and slot reuse: PM (and RS) send STOP on the dying
   process's behalf; SCHED clears `IN_USE`; a reused endpoint does not match the
   old slot and does not leak.
5. A non-vacuous gate that a user child runs on CPU 1 because of a hint, not
   pull-steal, failing without the wiring, green on x86_64/aarch64/riscv64. Blocked
   on the fork wedge above: `pick_cpu` cannot be shown to place a child that never runs.
6. Full `gate-arches` green with the handshake enabled and no boot regression on any arch.

## Risks

Boot deadlocks (the reason the handshake was disabled), priority starvation of
user processes, a SCHED slot leak across exits, and per-arch differences in the
boot order and the preemption path.
