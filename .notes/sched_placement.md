# SCHED-driven CPU placement (sub-project)

Status: parked (2026-12-09). Milestones 2 and 3 are implemented on the SCHED side and in
PM, but enabling them (calling `pm.rs::sched_init()` and sending `SCHEDULING_INHERIT` on
fork) wedges the boot, so the enabling is reverted and the tree is green. What remains is
the enablement, dormant:

- Kept and correct (SCHED-side, harmless until enabled): the plain `SEND` reply,
  `accept_message` accepting `PM_PROC_NR`/`RS_PROC_NR`, `SCHED_PROC_NR = 4`,
  `is_system_proc` comparing `RS_PROC_NR` (2), the `SCHEDULING_INHERIT` handling with its
  slot-reuse generation check, and the boot-process parent assignment matching C.
- Reverted to keep the boot green: the `sched_init()` call in `pm_server_main`, the
  `SCHEDULING_INHERIT` send in `handle_vfs_reply` (the fork path is back to the committed
  direct `SYS_SCHEDULE` with `cpu = -1`), and the `test_init_scheduler` boot assertion.

The blocker: with init SCHED-scheduled, the x86 boot stops at `init: starting shell...`.
Captured at a 20 s boot-test watch: `pm` `RECEIVING` from `vm` (ep 8) with `REPLY_PEND`,
`vm` runnable (`rts=0`) with its saved rip in `pt_new_for_fork`, `init` `RECEIVING` from
`pm`. Ruled out: the preemption/`proc_no_time` theory, since temporarily forcing
`proc_no_time` to only renew the quantum (never call `notify_scheduler`) does not change
the hang. The INHERIT handshake itself works when reached (SCHED receives it and clears
the child's `NO_PRIV`/`NO_QUANTUM`), so the next step is to root-cause why VM's fork
page-table copy (`pt_new_for_fork`) stalls when init is SCHED-scheduled. Milestones 4
(exit/STOP) and 5 (placement gate) are not done. The driver mechanism already landed in
`1e736259` (SMP-020d):
SCHED `pick_cpu` chooses the least-loaded allowed CPU, the kernel honours a CPU
hint through `resolve_cpu_hint`/`apply_cpu_hint`, and PM passes `cpu = -1`
("keep") on fork. What is missing is a caller that actually asks SCHED to place a
process.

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
