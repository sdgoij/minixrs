# SCHED-driven CPU placement (sub-project)

Status: full SCHED ownership achieved (2026-12-11, work uncommitted on top of
HEAD fa1847605). SCHED now registers as the kernel scheduler
(`p_scheduler = SCHED`) and is the placement authority: it chooses each
process's CPU (`pick_cpu`), applies it with `SYS_SCHEDULE`, and is notified on
every quantum expiry. The earlier "placement-only" state (SCHED chooses the CPU
but the kernel keeps scheduling) is no longer needed: the notify lost wake is
fixed (see "Full ownership achieved" below), and every arch gate is green with
full ownership, `cargo xtask gate-arches` included.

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
- `schedule_process` calls `SYS_SCHEDCTL` (registering SCHED as the process's
  scheduler, `p_scheduler = SCHED`) and then `SYS_SCHEDULE` for the priority,
  quantum and CPU. With `p_scheduler` set, a quantum expiry calls
  `notify_scheduler`; the kernel defers that notify to the trap-exit boundary so
  it cannot collide with the process's own IPC (see below). `do_noquantum`
  reschedules at the process's `max_priority` instead of demoting it (a
  port-specific deviation from C, explained in "Full ownership achieved").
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

## Placement-only (superseded 2026-12-11)

Between 2026-12-10 and 2026-12-11 the handshake ran placement-only:
`schedule_process` did not call `SYS_SCHEDCTL`, so a SCHED-managed process's
`p_scheduler` stayed NULL and `proc_no_time` renewed the quantum without ever
notifying. That kept every arch green while the `notify_scheduler` lost wake
was unresolved. It is superseded: `sys_schedctl` is called again and the lost
wake is fixed ("Full ownership achieved" below). `SYS_SCHEDULE` still lands the
priority, quantum and CPU through `apply_cpu_hint` in `do_schedule_handler`.

`pick_cpu` chooses the least-loaded started CPU from SCHED's table (`cpu_loads`).
The kernel's pull-steal also moves runnable user work to an idle CPU, so a
placement gate cannot rely on where a process finally runs: pull-steal
rebalances to the same answer (measured: hint-placed children on CPU 0 were
pulled to CPU 1, and the `hangdump` was identical with and without the fork
wiring). The separation is SCHED's recorded choice, read through
`SCHEDULING_QUERY`, which is absent without the fork wiring. STOP keeps that
record from drifting as processes exit.

## Full-ownership investigation (2026-12-10, HEAD fa1847605), resolved 2026-12-11

Re-enabling `sys_schedctl` in `schedule_process` (so `p_scheduler = SCHED` and
`proc_no_time` calls `notify_scheduler`) still breaks RISC-V `coreutils-minix`:
full ownership fails 0/3 runs at varying steps (`test`, `stat`, `install`,
`logname`, the `cat | wc` pipeline), while the committed placement-only tree
passes 4/4 and a build that keeps `sys_schedctl` but forces `proc_no_time` to
only renew (never notify) passes 2/3 (its one failure is the known pre-existing
`cat tee.out | wc -l` pipeline flake). The originally-reported 2-CPU `smp-cpus`
hang does not reproduce now (3/3 pass with full ownership), so the surviving
defect is specific to the quantum-notify path under a syscall-heavy workload.

What was measured and ruled out (with temporary serial diagnostics, all
removed):

- `mini_send` in `notify_scheduler` does **not** fail: it returns 0 every time,
  and the sending process ends with only `NO_QUANTUM` set (the fast path, not
  the slow `SENDING` path, on this uniprocessor smoke gate). So "the result is
  ignored and the process is left stranded" is not what happens here.
- SCHED **does** receive and serve the notify: every `NOTIFY` (kernel side) is
  matched by a `NOQ` (SCHED's `do_noquantum`). The message is not lost in
  transit, and `do_schedule_handler` runs, clears `NO_QUANTUM`, and re-enqueues.
- `PREEMPTED` is not set on the notifying process (`f=0x8000`, only
  `NO_QUANTUM`), so the `enqueue`-preemption-then-strand theory is out; forcing
  the reschedule to also clear `PREEMPTED` did not change the failure.
- A delivered message whose receiver stays non-runnable (`DELIVNOREADY`) and a
  send that is skipped because it is already `SENDING` to another destination
  (`STALESEND`) were both instrumented and never fired.

At the hang the process table shows the user processes blocked awaiting replies
(`init` receiving from VFS, children from PM/VFS) while every server sits in
`RECEIVE(NONE)`; sometimes nothing is runnable, sometimes a process is. No
single delivery is visibly lost.

The decisive architectural fact is in the RISC-V timer code itself: per the
comment in `kernel-boot/src/riscv64.rs::riscv_timer_callback`, **every timer tick
on this port is taken in S-mode (`SPP=1`)**, because the trap handler runs with
`SIE=1` and ticks land inside it. The callback's SPP==0 context-switch branch is
therefore dead on RISC-V: `notify_scheduler` dequeues the current process during
the tick, but the switch is deferred to whatever trap-exit path the interrupted
code eventually reaches (the `POST_SYSCALL_HOOK`, the page-fault path, or the
idle loop). That is why x86 (ticks in user mode, ISR switches directly) is fine
under full ownership while RISC-V is not, and it means the notify path is correct
but its dequeue can land between a tick and the trap-exit scheduling decision in
a way that was not fully pinned down here.

Leading next experiment (**this is the fix that landed**): move the
quantum-expiry notify from the raw timer tick to a trap-exit boundary (a safe
point). See "Full ownership achieved" below for the mechanism that made it
necessary.

## Full ownership achieved (2026-12-11)

The 2026-12-10 "next experiment" was right about the boundary but the mechanism
was the notify colliding with the interrupted process's IPC, not just a
trap-exit that did not honour `NO_QUANTUM`. C says so explicitly in
`kernel/proc.c` (`switch_to_user`):

> check the quantum left before it runs again. We must do it only here as we are
> sure that a possible out-of-quantum message to the scheduler will not collide
> with the regular ipc

On x86_64 kernel processing runs with interrupts masked (the syscall entry clears
IF), so a tick that expires a quantum lands in user mode and the notify is safe
there. On riscv64 and aarch64 a tick can be taken in kernel mode while the
current process is mid-syscall (riscv64 always: `trap_asm.rs` runs the handler
with `SIE=1`; aarch64 on the syscall paths that do not mask). Calling
`notify_scheduler` then races the syscall's own `mini_send`/`mini_receive` for
the process's single `SENDING` slot and `p_sendmsg` buffer: the kernel's
`SCHEDULING_NO_QUANTUM` send sets `SENDING` (and overwrites `p_sendmsg`) first,
so the syscall's own send neither links into its real destination's caller
queue nor keeps its message. The sendrec then blocks forever waiting for a reply
that was never sent, which is the measured "user process blocked awaiting a
reply while the server sits in `RECEIVE(NONE)`" wedge.

The fix (matching C's `switch_to_user`):

- `kernel/src/clock.rs::context_stop` no longer calls `proc_no_time` on riscv64
  or aarch64; it only zeroes `p_cpu_time_left` (x86_64 still notifies there,
  which is safe and keeps its ISR switch behaviour).
- riscv64 `riscv_post_syscall` and aarch64 `aarch64_post_syscall` call
  `proc_no_time` on the syscall's caller at the trap-exit boundary, where no IPC
  is in flight. aarch64 also calls it from the user-mode timer-tick branch (a
  user-mode tick is safe); a kernel-mode tick is left to the post-syscall hook.
- `notify_scheduler` handles a failed send without panicking. The send can fail
  even when `p_scheduler` points at SCHED (a recycled/invalid endpoint,
  `EDEADSRCDST`; or a refused cycle, `ELOCKED`). C panics here
  (`kernel/proc.c`), but a failed notify must not crash the kernel. Because
  `notify_scheduler` has already set `NO_QUANTUM` and dequeued `p`, a failure is
  exactly the stranding bug, so it is undone: `restore_after_failed_notify`
  clears `NO_QUANTUM`, renews `p_cpu_time_left`, and re-enqueues `p` (only when
  the caller actually dequeued it, so an already-non-runnable process is not
  linked twice). A failed notify thus degrades to "run another slice and retry",
  like the non-preemptible renew, and a real scheduler drains the queue so the
  retry converges. Host-tested by
  `sched::tests::test_notify_scheduler_failure_restores_runnable`.
- SCHED no longer sends a reply for `SCHEDULING_NO_QUANTUM` (C's SCHED does not);
  a reply would be a spurious message delivered into a process blocked in
  `receive(ANY)`.
- `do_noquantum` reschedules at the process's `max_priority` instead of demoting
  it. C demotes one queue per expiry and relies on `balance_queues` (a CLOCK
  timer every 5 s) to pull it back. This port cannot use that: every server runs
  at the same queue as init and its children (`SRV_Q == USER_Q` in C, and this
  port maps them all to `USER_PRIORITY`), while the console pump wakes the tty
  server every couple of ticks. A user process demoted below the servers is then
  repeatedly preempted by a server that is always ready and starves. Measured:
  aarch64 `coreutils-minix` hung intermittently under full ownership while
  demoting (1-2 of 4 runs) and passed 4/4 with the demotion removed, three more
  times after the final wiring. Keeping the priority constant is fair
  round-robin among equal-priority user processes and is still fully
  SCHED-scheduled.

Evidence (this session, HEAD fa1847605 + the changes above, uncommitted):

- riscv64 `coreutils-minix` with `sys_schedctl` enabled but the mid-tick notify
  restored (the old behaviour) fails (exit 1, wedges at a different step each
  run: `install`, `stat`, `mkfifo`, ...). With the trap-exit deferral it passes
  (201 steps, verdict line). That is the non-vacuity for the lost wake.
- With the deferral but demotion enabled, aarch64 `coreutils-minix` failed 1-2
  of 4 runs at varying steps; with demotion removed it passed 4/4 (and 4/4
  again after the final changes).
- Full ownership green: `boot`, `fork`, `smp`, `smp-exec`, `smp-ipc`,
  `smp-cpus`, `smp-place` on x86_64, aarch64 and riscv64; `coreutils-minix`
  x86 (2/2), aarch64 (4/4), riscv64 (3/3); `cargo xtask gate-arches` ->
  "gate-arches: every arch gate passed".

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

The status block and the two sections above are current as of 2026-12-11. The
per-milestone text keeps the 2026-12-09/10 history; the handshake is enabled with
full SCHED ownership (`p_scheduler = SCHED`) and green on all three arches (see
`smp-place` and "Full ownership achieved").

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
3. Fork `SCHEDULING_INHERIT` (done, enabled, full ownership): SCHED finds the
   parent slot, inherits priority/time slice, `pick_cpu`s over the started CPUs
   and schedules the child with `SYS_SCHEDCTL` + `SYS_SCHEDULE` (so
   `p_scheduler = SCHED`). A reused slot left `IN_USE` is taken over when the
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
6. Full `gate-arches` green with the handshake enabled (done, full ownership):
   every arch gate passes on x86_64, AArch64 and RISC-V, `smp-place` included,
   with no boot regression, and `p_scheduler = SCHED`. The `notify_scheduler`
   lost wake was root-caused to a tick-time notify colliding with the
   interrupted process's own IPC on riscv64 and aarch64, and fixed by deferring
   the notify to the trap-exit boundary; `do_noquantum` keeps priority instead of
   demoting. See "Full ownership achieved" above for the mechanism, the
   measurements, and the port-specific demotion deviation.

## Measured (2026-12-11, full ownership)

- `boot`, `fork`, `smp`, `smp-exec`, `smp-ipc`, `smp-cpus`, `smp-place` green on
  x86_64, aarch64 and riscv64.
- `coreutils-minix`: x86_64 2/2, aarch64 4/4, riscv64 3/3 (the known riscv64
  `cat tee.out | wc -l` `Unknown error 32` pipeline flake did not trip).
- `cargo xtask gate-arches` -> `gate-arches: every arch gate passed`.
- `cargo test --workspace -j 4`: only the 4 pre-existing `xtask`
  `guest`/`console`/`wlfull` self-tests fail on this Windows host (they fail at
  HEAD too). `cargo clippy --workspace --all-targets -j 4 -- -D warnings` clean;
  `just check` passes.

## Measured (2026-12-10, placement-only)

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

With full ownership, the quantum notify now runs. The trap-exit deferral keeps
it off the interrupted syscall's IPC path on riscv64 and aarch64; a new trap-exit
or scheduling path that calls `proc_no_time` while an IPC syscall is mid-flight
would reintroduce the wedge, so `context_stop` must stay notify-free on those
arches. The port-specific "do not demote" policy means a CPU-bound user process
is not penalised over time (fair round-robin at `max_priority` instead of C's
time-share degrade); if `balance_queues` is ever wired up it must not demote a
process below the equally-prioritised, frequently-waking servers. `pick_cpu`'s
load view can still drift if a STOP is missed (one stale unit, not
correctness), and per-arch boot order and the preemption path remain the
fragile places to re-check.
