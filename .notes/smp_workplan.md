# smp_workplan.md: implementation tracker for `.notes/smp.md`

Status: **M0 through M7 substantive SMP work is complete and committed on
x86_64, aarch64 and riscv64** (recursive BKL, pull-steal placement, remote TLB
shootdown, allocator locks, AP local timers). SMP-020c (`sysconf` and procfs CPU
reporting) is implemented and gated end to end on all three arches through the
`smp-cpus` gate (KNOWN_ISSUES item 99, the aarch64/riscv64 multicall stall, is
fixed and the gate is registered in `ARCH_GATES` for every arch). SMP-020d is
complete end to end: SCHED is the placement authority for user processes (init
registered at boot, `SCHEDULING_INHERIT` on fork, `SCHEDULING_STOP` on exit),
`pick_cpu` chooses the least-loaded started CPU, the kernel honours the hint,
and the `smp-place` gate proves a forked child is placed on the AP by the hint
on all three arches. SCHED now fully owns scheduling (`p_scheduler = SCHED`);
the `notify_scheduler` lost wake is fixed by deferring the quantum notify to the
trap-exit boundary on riscv64/aarch64, where no IPC is in flight, and
`cargo xtask gate-arches` is green on all three arches. SMP-017 is
closed as
not needed. The design is in `.notes/smp.md`. This file is the supervisor's
tracker: chunk IDs, file ownership, dependencies, acceptance, and the progress
log. An agent owns a chunk's write scope; the supervisor runs the workspace gate
after each wave.

## Rules for every chunk

- One logical change. No drive-by refactors.
- A test that fails on the pre-change tree, or an explicit statement that the
  chunk is a pure refactor covered by existing tests. For a pure refactor, the
  existing suite is the regression pin and the supervisor checks the diff by
  hand.
- `cargo test -p <crate>` and
  `cargo clippy -p <crate> --all-targets -- -D warnings` before handing back.
  Do not run `cargo test --workspace`; the supervisor runs the full gate.
- No new dependencies, no `todo!()`, no `unwrap` on a runtime path, no em dash
  in comments, notes or commit text.
- Do not commit. Do not edit files outside the listed write scope.

## Commit policy

- Commit once per completed milestone, after the supervisor's gate for that
  milestone is green. M0 is the first such commit. Do not mix the next
  milestone's work into a milestone commit.
- The commit subject names the behaviour or subsystem, never a plan number. A
  milestone or chunk id belongs in the body next to this file or
  `.notes/smp.md`.
- Keep the tree free of generated artifacts; `target/`, images and built
  binaries are never staged.

## Chunk table

| ID | Milestone | Scope | Files (write scope) | Depends on | Status |
|---|---|---|---|---|---|
| SMP-001 | M0 | `x86_64`: per-CPU `CpuLocalVars` array, `MAX_CPUS`, indexed HAL accessors | `crates/arch-x86_64/src/cpulocals.rs`, `crates/arch-x86_64/src/hal.rs` | none | done |
| SMP-002 | M0 | `riscv64`: per-CPU storage array, `MAX_CPUS`, indexed HAL accessors | `crates/arch-riscv64/src/cpulocals.rs`, `crates/arch-riscv64/src/hal.rs` | none | done |
| SMP-003 | M0 | `aarch64`: per-CPU storage array, `MAX_CPUS`, indexed HAL accessors | `crates/arch-aarch64/src/cpulocals.rs`, `crates/arch-aarch64/src/hal.rs` | none | done |
| SMP-004 | M0 | `sim`/`wasm32`: per-CPU storage array, indexed HAL accessors, test seam | `crates/arch-sim/src/hal.rs` (wasm re-exports sim) | none | done |
| SMP-005 | M0 | Shared ticket `Spinlock` in `arch-common`, x86 wiring | `crates/arch-common/src/spinlock.rs` (new), `crates/arch-common/src/lib.rs`, `crates/arch-x86_64/src/spinlock.rs` | none | done |
| SMP-006 | M0 | `sched.rs` uses `p_cpu` and indexed accessors; queue-routing test | `crates/kernel/src/sched.rs` | SMP-001..004 | done |
| SMP-007 | M1 | CPU topology structs, `smp_init` skeleton, one-CPU discovery | `crates/kernel/src/smp.rs` | SMP-006 | done |
| SMP-008 | M2 | BKL entry/exit placement in the generic entry paths | `crates/kernel/src/sched.rs`, `crates/kernel/src/system.rs`, arch entry asm | SMP-007 | done (superseded by SMP-024/025/026b) |
| SMP-009 | M1 | Split clock tick into global (BSP) and per-CPU layers | `crates/kernel/src/clock.rs` | SMP-007 | done |
| SMP-010 | M2 | Idle loop and per-CPU idle proc (generic plus sim) | `crates/kernel/src/sched.rs`, `crates/kernel/src/table.rs`, `crates/arch-sim/src/hal.rs` | SMP-009 | done (idle flags + AP halt loop in SMP-027; switchable idle_proc not used) |
| SMP-011 | M2 | x86 ACPI MADT parser (pure, host-tested) | `crates/arch-x86_64/src/acpi.rs` (new), `crates/arch-x86_64/src/lib.rs` | SMP-007 | done |
| SMP-012 | M2 | x86 APIC IPI send, LAPIC timer, x2APIC access | `crates/arch-x86_64/src/apic.rs` | SMP-011 | done |
| SMP-013a | M2 | x86 per-CPU GDT/TSS/IST/kernel stacks and GS base setup | `crates/arch-x86_64/src/lib.rs`, `crates/arch-x86_64/src/cpulocals.rs` | SMP-012 | done |
| SMP-013b | M2 | x86 GS-relative syscall entry and per-CPU syscall statics | `crates/arch-x86_64/src/asm.rs`, `crates/arch-x86_64/src/cpulocals.rs`, `crates/arch-x86_64/src/lib.rs` | SMP-013a | done |
| SMP-014a | M2 | x86 AP trampoline blob (built at 0x8000), mailbox layout, INIT/SIPI ICR delivery, sysretq `swapgs` | `crates/arch-x86_64/src/ap_trampoline.rs` (new), `crates/kernel-boot/src/ap_trampoline.S` (new), `crates/kernel-boot/src/ap_trampoline.ld` (new), `crates/kernel-boot/src/ap_trampoline.rs` (new), `crates/kernel-boot/build.rs`, `crates/kernel-boot/src/lib.rs`, `crates/arch-x86_64/src/apic.rs`, `crates/arch-x86_64/src/asm.rs`, `crates/arch-x86_64/src/lib.rs` | SMP-013b | done |
| SMP-014b | M2 | x86 `ap_entry`/`start_cpu`, `smp_init` boot wiring, ready handshake, `-smp N` gate | `crates/arch-x86_64/src/ap_trampoline.rs`, `crates/kernel-boot/src/main.rs`, `crates/kernel/src/smp.rs`, `crates/xtask/src/gate.rs` | SMP-014a | done |
| SMP-014c | M2 | Dynamically allocated AP kernel/IST stacks (restore the pre-SMP static footprint) | `crates/arch-x86_64/src/lib.rs`, `crates/kernel-boot/src/ap_trampoline.rs` | SMP-014b | done |
| SMP-015 | M3 | riscv DTB CPU enumeration | `crates/arch-common/src/fdt.rs`, `crates/arch-riscv64/src/hal.rs` | SMP-007 | done |
| SMP-016 | M3 | riscv SBI HSM/IPI, AP entry, per-hart init | `crates/arch-riscv64/src/sbi.rs`, `crates/kernel-boot/src/riscv64.rs`, `crates/xtask/src/gate.rs` | SMP-015 | done |
| SMP-017 | M3 | riscv PLIC per-hart contexts and IPI dispatch | `crates/arch-riscv64/src/plic.rs`, `crates/arch-riscv64/src/trap.rs` | SMP-016 | closed: not needed while device IRQs are BSP-pinned (APs wake on the SBI software interrupt) |
| SMP-018 | M4 | aarch64 DTB CPU enumeration and PSCI CPU_ON | `crates/arch-common/src/fdt.rs`, `crates/arch-aarch64/src/psci.rs` (new), `crates/arch-aarch64/src/lib.rs`, `crates/kernel-boot/src/aarch64.rs`, `crates/xtask/src/gate.rs` | SMP-007 | done |
| SMP-019 | M4 | aarch64 per-core GICv2, SGI IPI, IAR/EOIR dispatch | `crates/arch-aarch64/src/cpulocals.rs`, `crates/arch-aarch64/src/gic.rs`, `crates/arch-aarch64/src/lib.rs`, `crates/arch-aarch64/src/exception.rs`, `crates/kernel-boot/src/aarch64.rs`, `crates/xtask/src/gate.rs` | SMP-018 | done |
| SMP-020 | M5 | umbrella: userspace-facing CPU plumbing, split into SMP-020c (the real started-CPU count in `sysconf` and `/proc/cpuinfo`) and SMP-020d (`pick_cpu` choosing an allowed CPU and the kernel honouring the CPU hint) | `crates/servers/src/sched.rs`, `crates/servers/src/rs.rs`, `crates/fs/src/procfs/`, `crates/minix-libc/src/c_sys.rs` | SMP-008 | done: SMP-020c done on all three arches; SMP-020d placement is live, with SCHED choosing the CPU on fork and the kernel honouring the hint, gated by `smp-place` on all three arches. Full SCHED ownership (`p_scheduler = SCHED`, quantum notify) landed 2026-12-11; see `.notes/sched_placement.md` |
| SMP-020a | M5 | x86 schedule-IPI handshake: AP idles with interrupts on, 0xF1 handler records the IPI and EOIs the LAPIC, BSP acks with a bounded poll | `crates/arch-x86_64/src/apic.rs`, `crates/kernel/src/smp.rs`, `crates/kernel-boot/src/ap_trampoline.rs`, `crates/kernel-boot/src/main.rs`, `crates/xtask/src/gate.rs` | SMP-014c | done |
| SMP-020b | M5 | riscv64 schedule-IPI handshake: AP enables SSIE+SIE and idles in `wfi`, the SBI software-interrupt trap credits a global ack counter, BSP sends IPIs and polls | `crates/arch-riscv64/src/trap.rs`, `crates/kernel/src/smp.rs`, `crates/kernel-boot/src/riscv64.rs`, `crates/xtask/src/gate.rs` | SMP-016 | done |
| SMP-020c | M5 | expose the real started-CPU count to userspace: `/proc/cpuinfo` prints one block per processor from the kernel's `GET_MACHINE` reply, and `sysconf(_SC_NPROCESSORS_CONF/ONLN)` reads that file because a kernel call is denied to an ordinary process | `crates/minix-rt/src/lib.rs`, `crates/minix-libc/src/c_sys.rs`, `crates/fs/src/procfs/cpuinfo.rs`, `crates/fs/src/procfs/root.rs` | SMP-008 | done on all three arches: the `smp-cpus` gate runs `tools/smoke/smp-cpus.tsv` (`coreutils nproc --all`, whole-line `2`) under `-smp 2` and is registered in `ARCH_GATES` for x86, aarch64 and riscv64. The aarch64/riscv64 half was blocked by KNOWN_ISSUES item 99, an idle CPU holding a torn-down user address space; fixed 2026-12-09 by idling on the boot page table (progress log 2026-12-09) |
| SMP-020d | M5 | SCHED `pick_cpu` chooses an allowed CPU and the kernel honours the CPU hint (`pick_cpu` currently always returns CPU 0) | `crates/servers/src/sched.rs`, `crates/servers/src/rs.rs`, `crates/kernel/src/sched.rs`, `crates/kernel/src/system.rs` | SMP-020c | done: `pick_cpu` (least-loaded allowed CPU, `cpu_mask`, started-CPU count from `GET_MACHINE`) and `apply_cpu_hint`/`resolve_cpu_hint` are committed; PM registers init with `SCHEDULING_START`, sends `SCHEDULING_INHERIT` on fork and `SCHEDULING_STOP` on exit, and SCHED applies the CPU with `SYS_SCHEDULE`. Full SCHED ownership landed 2026-12-11: `p_scheduler = SCHED`, the `notify_scheduler` lost wake fixed by a trap-exit deferral on riscv64/aarch64, `do_noquantum` reschedules without demoting, and `cargo xtask gate-arches` green. The `smp-place` gate proves a child placed on the AP by the hint on all three arches. Details in `.notes/sched_placement.md` |
| SMP-021 | M6 | Remote TLB shootdown narrowed to the CPUs running the target address space on x86_64 and riscv64; aarch64's `tlbi ...is` broadcasts (no per-CPU IPI) | `crates/kernel/src/pagetable.rs`, arch HALs | SMP-020 | done |
| SMP-022 | M6 | Allocator locks and cross-CPU stress | `crates/kernel/src/vm.rs`, `crates/arch-*/src/alloc.rs` | SMP-021 | done |
| SMP-030 | M5 | riscv64 AP local timer: each AP arms its own per-hart `stimecmp`; a per-CPU tick counter and a boot self-check prove the tick | `crates/arch-riscv64/src/clint.rs`, `crates/kernel-boot/src/riscv64.rs`, `crates/kernel/src/smp.rs`, `crates/kernel/src/clock.rs`, `crates/xtask/src/gate.rs` | SMP-021 | done |
| SMP-031 | M5 | aarch64 AP local timer: each AP arms its own CNTP and enables PPI 30 in its own distributor bank; the tick reaches the same IRQ handler | `crates/arch-aarch64/src/timer.rs`, `crates/arch-aarch64/src/exception.rs`, `crates/arch-aarch64/src/gic.rs`, `crates/kernel-boot/src/aarch64.rs`, `crates/xtask/src/gate.rs` | SMP-030 | done |
| SMP-032 | M5 | x86_64 AP timer: calibrate the LAPIC against the PIT on the BSP, start a periodic LAPIC timer on every AP; the BSP keeps the PIT and PIC EOI | `crates/arch-x86_64/src/apic.rs`, `crates/kernel-boot/src/ap_trampoline.rs`, `crates/kernel-boot/src/main.rs`, `crates/xtask/src/gate.rs` | SMP-030 | done |
| SMP-023 | M7 | Remove scaffolding, docs, `KNOWN_ISSUES.md` | `.notes/smp.md`, `.notes/porting_plan.md`, `KNOWN_ISSUES.md` | all | done |
| SMP-024 | M5 | Recursive per-CPU BKL primitive and x86 entry/exit placement (GS identity) | `crates/arch-x86_64/src/cpulocals.rs`, `crates/arch-x86_64/src/hal.rs`, `crates/arch-x86_64/src/spinlock.rs`, `crates/arch-x86_64/src/asm.rs`, `crates/arch-x86_64/src/apic.rs`, `crates/kernel-boot/src/main.rs` | SMP-020a | done |
| SMP-025 | M5 | Recursive per-CPU BKL primitive and aarch64 entry/exit placement (TPIDR_EL1 identity) | `crates/arch-aarch64/src/cpulocals.rs`, `crates/arch-aarch64/src/hal.rs`, `crates/arch-aarch64/src/exception.rs`, `crates/kernel-boot/src/aarch64.rs` | SMP-019 | done |
| SMP-026a | M5 | riscv64 per-hart kernel stack and logical id (no BKL yet) | `crates/arch-riscv64/src/trap_asm.rs`, `crates/arch-riscv64/src/cpulocals.rs`, `crates/arch-riscv64/src/switch.rs`, `crates/arch-riscv64/src/hal.rs`, `crates/kernel-boot/src/riscv64.rs` | SMP-020b | done |
| SMP-026b | M5 | riscv64 recursive per-CPU BKL on the new identity | `crates/arch-riscv64/src/hal.rs`, `crates/arch-riscv64/src/trap.rs` | SMP-026a | done |
| SMP-027 | M5 | Per-CPU idle flags and the AP schedule loop (all three arches) | `crates/kernel/src/sched.rs`, `crates/kernel/src/table.rs`, arch cpulocals, boot AP loops | SMP-024, SMP-025 | done |
| SMP-028a | M5 | Real `smp_schedule` send path and per-arch `arch_send_smp_schedule_ipi` | `crates/kernel/src/smp.rs`, arch HALs, boot SMP sections | SMP-026b | done |
| SMP-028b | M5 | Placement policy and cross-CPU wakeups (all three arches, pull-steal) | `crates/kernel/src/sched.rs`, `crates/kernel/src/smp.rs`, `crates/kernel/src/ipc.rs`, `crates/kernel/src/system.rs`, `crates/servers/src/sched.rs` | SMP-028a | done |
| SMP-029 | M5 | Two-process shared-counter gate | `crates/xtask/src/gate.rs`, `tools/smoke/smp-exec.tsv`, `crates/userland/src/bin/smptest.rs`, `crates/boot-image/src/manifest.rs` | SMP-028 | done |
| SMP-033 | M5 | std's `available_parallelism` reports the started CPU count: `minix_rt::started_cpu_count` reads `/proc/cpuinfo`, `sysconf` reuses it, and `smp-cpus` gates plain `nproc` | `rust/library/std/src/sys/thread/minix.rs`, `crates/minix-rt/src/lib.rs`, `crates/minix-libc/src/c_sys.rs`, `tools/smoke/smp-cpus.tsv` | SMP-020c | done: plain `nproc` answered 1 under `-smp 2` while `nproc --all` answered 2 because the PAL hardcoded one; the PAL now reads `/proc/cpuinfo` through `minix_rt::started_cpu_count` (fallback one) and `sysconf` reuses the helper. The new `smp-cpus` step failed with 1 against the old PAL and passes with 2 on x86, riscv64 and aarch64; `gate-arches` green (75 gates) 2026-12-11. `just check-linux` unavailable locally (stale podman WSL machine), left to CI. |
| SMP-034 | M5 | Idle AP timers stop: an AP stops its local timer at idle and rearms on wake, only after the boot self-check has seen its tick; the BSP keeps the system clock | `crates/kernel/src/smp.rs`, `crates/arch-x86_64/src/hal.rs`, `crates/arch-riscv64/src/{clint,hal}.rs`, `crates/arch-aarch64/src/{timer,hal}.rs`, `crates/arch-sim/src/hal.rs`, `crates/arch-wasm32/src/hal.rs`, `crates/kernel-boot/src/{main,ap_trampoline,riscv64,aarch64}.rs`, `crates/xtask/src/gate.rs` | SMP-030..032 | done: an idle AP stops its local timer (LAPIC on x86_64, `stimecmp`/`sie.STIE` on riscv64, `CNTP_CTL_EL0` on aarch64) and rearms on wake; the BSP never stops because its tick is the system clock. `kernel::smp::allow_ap_timer_idle_stop` is called only after `SMP: AP timer N/N`, so the timer self-check still observes a tick, and the new `SMP: AP idle timer N/N` line proves every AP stopped once; the `smp-timer` gate asserts it. Host tests cover the pure BSP/AP/allowed decision and the per-CPU stop counter; `cargo xtask gate-arches` is green (75 gates) 2026-12-11. |

## Deferred, not required for SMP correctness

Work deliberately left out of the SMP correctness scope is listed here.

None remaining: SMP-034 landed the idle AP timer stop on x86_64, aarch64 and
riscv64.

## Wave 1 acceptance

- The four per-CPU refactors compile and their host tests pass.
- `cargo test --workspace` and `cargo clippy --all-targets -- -D warnings` at the
  supervisor level, after all four land.
- `just check` after wave 1, because the changes touch `arch-*` crates.
- The indexed accessors have identical names and signatures on all four HALs, so
  SMP-006 can use them without arch `cfg`.

## SMP-013 design note

The syscall entry cannot keep `KERNEL_STACK_TOP` and `SAVED_USER_RSP` as single
statics once two CPUs can run user processes. Move both into `CpuLocalVars` and
reach them from `syscall_entry` with `gs:[offset]`; `swapgs` already makes GS
the kernel per-CPU pointer on entry and restores the user GS before `iretq`.
`init_tss_for_cpu(cpu)` owns the per-CPU `GS_BASE = cpu_local_vars(cpu)` and
`KERNEL_GS_BASE = 0` setup. `current_cpu_index()` must then read the CPU index
from the per-CPU struct under `cfg(target_os = "minix")`, and keep returning 0
for host builds and unit tests. If the GS-relative operand cannot be expressed
in `core::arch::asm!`, stop and report the exact error rather than introducing a
scratch register that would clobber a syscall argument.

## Progress log

- 2026-12-08: baseline `cargo test -p arch-x86_64 --no-run` green (cargo 1.96.0,
  rustc 1.96.0). Waves 1 assigned.
- 2026-12-08: SMP-006 reported green by its agent, with a verified
  pre-change failure (forcing `cpu = 0` in `enqueue` made
  `test_enqueue_honours_p_cpu` fail on CPU 0's queue assertion). Supervisor
  validation: `cargo test --workspace -j 4 -q` all ok, kernel 429 passed;
  clippy Finished; `just check` green; `cargo xtask gate-arches` rerun green,
  fresh qemu/boot logs for all three arches with `ALL TESTS PASSED` (x86 qemu
  `-- done --`) and no `FAILURES:`. M0 is complete. SMP-007 assigned.
- 2026-12-08: SMP-007 reported green by its agent (`cargo test -p kernel` 432
  passed, clippy clean) and is waiting for supervisor validation. M0 is being
  committed at the milestone boundary, per the commit policy above.
- 2026-12-08: M0 committed as `223f3c093` (`feat(smp): add per-CPU storage
  and queue routing`) after the full gate and all six arch gates. The pre-commit
  hook reran clippy and passed. SMP-007 validated: `cargo test -p kernel` 432
  passed, clippy clean, `just check` green. SMP-009 assigned.
- 2026-12-08: supervisor re-sequenced SMP-008 and SMP-010 into M2. Adding BKL
  calls before a second CPU exists would only add no-op entry work, and the
  placement has to be done next to the arch entry paths and the idle loop that
  exercise it. M1 is now the generic core plus the BSP-only clock tick.
- 2026-12-08: SMP-009 reported green with a verified pre-change failure (the
  CPU 1 tick advanced `MONOTONIC`, test failed at clock.rs:859). Supervisor
  validation: workspace tests all ok (kernel 433), clippy Finished, `just check`
  green, `cargo xtask gate-arches` rerun green with fresh logs for all six
  gates. M1 is complete and ready for its milestone commit.
- 2026-12-08: M1 committed as `2f24323aa` (`feat(smp): add logical CPU init and
  BSP-only ticks`). Working tree clean. M2 started: SMP-011 (ACPI/MADT parser)
  and SMP-012 (APIC IPIs and LAPIC timer) assigned in parallel; neither changes
  the boot path yet.
- 2026-12-08: SMP-011 and SMP-012 reported green. Supervisor validation:
  `cargo test -p arch-x86_64` 316 passed (283 baseline + 22 ACPI + 11 APIC),
  clippy clean, `cargo xtask check physmap` clean, `just check` green. The ACPI
  agent corrected the brief on the x2APIC record layout: the id and flags sit at
  record offsets 4 and 8 (payload 2 and 6), not payload 4 and 8. Nothing is
  committed; that waits for the x86 `-smp 2` milestone. SMP-013 is next.
- 2026-12-08: split SMP-013 into 013a (per-CPU GDT/TSS/IST/stacks and GS base) and
  013b (GS-relative syscall entry). 013a assigned; `current_cpu_index()` stays 0
  until 013b switches it to the GS field, so 013a changes no executed path on the
  BSP beyond moving the same stack and TSS into per-CPU arrays.
- 2026-12-08: SMP-013a and SMP-013b reported green and supervisor-validated.
  `cargo test -p arch-x86_64` 324 passed, clippy clean, `just check` green
  (static/header/physmap/riscv64), `cargo xtask gate qemu --arch x86` and
  `--arch x86 boot` both report their pass marker. GS audit: the live BSP entry
  path is `restore()` (conditional `swapgs` on an RPL 3 resume), so a syscall
  entered from user mode swaps GS to the per-CPU record before `syscall_entry`
  reads `gs:[off]`. `sysretq_to_user` and `boot_jump_to_user` are dead (no
  caller) but encode kernel to user via `sysretq` without a `swapgs`; under the
  new GS convention they would leave GS pointing at the per-CPU record in user
  mode and fault on the first syscall. SMP-014 adds the missing `swapgs` to
  both so they stay self-consistent. No M2 commit yet; that waits for the
  `-smp 2` gate.
- 2026-12-08: split SMP-014 into 014a (trampoline blob, mailbox, INIT/SIPI ICR
  delivery, sysretq `swapgs`) and 014b (ap_entry/start_cpu, boot wiring, ready
  handshake, `-smp N` gate). 014a changes no boot path, so it lands under the
  existing UP gates; 014b is the `-smp 2` milestone. The M2 acceptance is
  narrowed to "both CPUs reach ready"; concurrent user processes move to the
  M5 gate because placement needs SCHED `pick_cpu`.
- 2026-12-08: SMP-014a reported green. The trampoline assembles and links at
  0x8000 to a 230-byte binary (limit 0xF00) and the 16 to 32 to 64-bit opcodes
  decode as specified; the host suite is 332 passed (324 baseline + 4 mailbox
  offset tests + 4 ICR delivery tests), clippy clean, `cargo xtask check
  physmap`/`static`/`headers` clean, and a fresh `x86_64-pc-minix` build with
  the stage1 rustc produces `ap_trampoline.bin`. No boot path changed. The
  mailbox is `repr(C)` with `offset_of!` tests pinning offsets 0x00 to 0x28 and
  size 0x30; INIT/SIPI ICR builders and `send_init_ipi`/`send_sipi` are added;
  `sysretq_to_user` now executes `swapgs` before `sysretq`. SMP-014b is next.
- 2026-12-08: SMP-014a moved the trampoline build from a new `arch-x86_64/build.rs`
  to `kernel-boot/build.rs`. The arch placement broke `just userland-x86`:
  `servers` depends on `kernel`, which depends on `arch-x86_64`, so the stage1
  userland build compiled the new build script and its `host-tools` build-dep
  into the shared release cache, and the next kernel image build failed with
  `E0463: can't find crate for host_tools` (the stale-cache trap). `kernel-boot`
  is never built by the host test/clippy or userland builds, so owning the blob
  there keeps clang and `host-tools` off those paths. The arch crate keeps the
  `ApMailbox` layout, `write_mailbox`/`read_ready` and `copy_to_low_memory(blob)`.
  Supervisor validation: workspace tests all ok (arch 332, kernel 433), clippy
  clean, `just check` green, and both `cargo xtask gate qemu --arch x86` and
  `--arch x86 boot` report their pass marker. SMP-014a is complete.
- 2026-12-08: SMP-014b reported green: x86 APs come online under `-smp 2`. The
  generic core gained `smp_init_with(ncpus, bsp)` (with `smp_init` as the
  single-CPU wrapper) and `ap_mark_ready`; `kernel-boot` gained `ap_entry`,
  `ap_main` and `start_aps`; `arch-x86-64` gained `enable_local_apic_for_ipi`,
  `write_ready`, `boot_gdt_base` and the `ipi_noop_entry` stub. The boot path
  enables the LAPIC only for INIT/SIPI (`APIC_ENABLED` stays false, PIC still
  acknowledges device IRQs) and installs the no-op stub at 0xF1-0xF3 and 0xFF.
  The gate table gained `cpus` and multi-marker suites; `smp` boots the boot
  image with `-smp 2`. Validation: `cargo test --workspace -j 4` all ok (arch
  335, kernel 436, xtask 221), clippy clean, `just check` green, `gate smp
  --arch x86` prints `SMP: discovered 2 CPUs`, `SMP: 2/2 CPUs online` and
  `ALL TESTS PASSED`, and `gate boot --arch x86` / `gate qemu --arch x86` still
  pass on the UP path. `naked_asm!` rejects `options(noreturn)`, so `ap_entry`
  omits it and relies on `ap_main` diverging.
- 2026-12-08: SMP-014c fixed the `fileread` regression the per-CPU static stacks
  caused. `BOOT_KSTACK`/`BOOT_IST1_STACK`/`BOOT_IST2_STACK` in `arch-x86-64`
  went back to single BSP cells; AP kernel/IST stacks are now allocated from the
  frame allocator by `prepare_ap_stacks` (called from `start_aps` before each
  AP), with their tops in `AP_*_TOP` tables, and `init_tss_for_cpu` reads them
  through `kstack_top`/`ist_top` and bails if an AP has no stack. Removing 31
  copies of the three stacks cut `.bss` by exactly 2,285,568 bytes (controlled
  A/B on the boot-test recipe: 4,784,224 to 2,498,656), returning the static
  footprint to its pre-SMP size and un-tripping the latent demand-paging defect
  (`KNOWN_ISSUES` 63/78/79, not touched here). Validation: `gate fileread
  --arch x86` passes (including step 12), `gate smp --arch x86` still prints
  `SMP: 2/2 CPUs online` and `ALL TESTS PASSED`, `gate boot`/`gate qemu --arch
  x86` pass, workspace tests clippy and `just check` green.
- 2026-12-08: supervisor validation of M2: workspace tests all ok (arch 335,
  kernel 436, xtask 221), clippy clean, `just check` green, `gate smp --arch
  x86` reports `SMP: 2/2 CPUs online` and `ALL TESTS PASSED`, `gate boot`/`gate
  qemu`/`gate fileread --arch x86` pass, and `cargo xtask gate-arches` prints
  `every arch gate passed`. M2 is complete and is committed at the milestone
  boundary. M3 (riscv64) is next.
- 2026-12-08: M3 started. SMP-015 (DTB `/cpus/cpu@N` enumeration) is done: a
  path-aware `parse_fdt_cpus` in `arch-common/src/fdt.rs` records each CPU's
  `reg` as `hw_id` and its `status`, with a pointer wrapper for the boots and
  six host tests (dense strings, nested child, disabled CPU, 2-cell reg).
  `cargo test -p arch-common` is 89 passed, clippy clean. SMP-016 is next.
- 2026-12-08: SMP-016 reported green. riscv64 APs come online under `-smp 2`.
  `arch-riscv64/src/sbi.rs` gained the HSM (`hart_start`, `hart_status`) and
  IPI (`send_ipi`) calls and the `SBI_ERR_ALREADY_STARTED` constant;
  `kernel-boot/src/riscv64.rs` gained the `AP_STACK_TOP` table, a naked
  `ap_entry` that installs the logical CPU's stack before any Rust call, an
  `ap_main` that enables the shared boot page table, installs `stvec` and
  `sscratch`, marks the CPU ready and halts with SIE clear, and `start_aps`, a
  frame-allocator 64 KiB stack per AP plus a five-second `rdtime`-bounded
  ready poll. The BSP half enumerates `/cpus`, assigns logical 0 to the hart
  `kmain` received and 1.. to the others, and probes `hart_status` so a
  platform without HSM falls back to uniprocessor with a named warning. The
  generic `smp` gate now runs on riscv64 (`-smp 2` on the QEMU line).
  Validation: `gate smp --arch riscv64` prints `SMP: discovered 2 CPUs`,
  `SMP: 2/2 CPUs online` and `ALL TESTS PASSED`; `gate boot --arch riscv64`
  prints `SMP: device tree advertises no additional CPUs; running
  uniprocessor`, `SMP: 1/1 CPUs online` and passes; `gate smp --arch x86`
  still passes; workspace tests all ok (arch-common 89, kernel 436, xtask 221),
  clippy clean, `just check` green. S-mode `mhartid` is unreadable and was
  deliberately not used: the AP takes its logical id from the HSM `opaque`
  argument, and `cpulocals::current_cpu_index()` stays 0 until M5 needs a
  per-CPU identity for the scheduler.
- 2026-12-08: supervisor validation of M3. `gate smp --arch riscv64`,
  `gate boot --arch riscv64`, `gate smp --arch x86`, `gate fileread --arch
  riscv64` and `gate c-direct --arch riscv64` all pass; workspace tests, clippy
  and `just check` are green. `cargo xtask gate-arches` runs the riscv `qemu`,
  `boot`, `smp`, `fork`, `waitid`, `writeback`, `winprobe`, `procfs`, `burst`,
  `ttytimeout`, `pipeblock` and `threads` gates, then stops at `coreutils-minix
  --arch riscv64`. That gate is a documented pre-existing failure: KNOWN_ISSUES
  item 84 recorded the `chmod -R` failure at step 45 (the `libc::stat` under-size
  fixed under item 93 on 2026-11-24), and item 79's three-stage-pipeline EPIPE
  can fail it at the `tee` step; either blocks `gate-arches` on riscv64. The
  step that varies here (`cat | wc -l`, `ls | head`) is item 79's shape: M2
  passed by luck when the image shifted, and the aarch64 `coreutils-minix` gate
  passes on the same tree, so the SMP work is not the cause. M3 is committed on
  the SMP gates and the riscv gates up to the known-red fixture. SMP-017 (PLIC
  per-hart contexts and IPI dispatch) stays queued with M5, when APs run the
  scheduler; M4 (aarch64) is next.
- 2026-12-08: SMP-018 reported green. aarch64 APs come online under `-smp 2`.
  `arch-common/src/fdt.rs` gained `PsciMethod` and `parse_fdt_psci_method` (plus
  a pointer wrapper), walking `/psci` for a `method` of `hvc` or `smc`, with four
  host tests. `arch-aarch64/src/psci.rs` adds `PSCI_CPU_ON_64` and `cpu_on`,
  issuing `hvc #0` or `smc #0` with the PSCI register contract. `kernel-boot/src/
  aarch64.rs` gained `BOOT_PGD` (published by `enable_mmu`), an `ApContext` table,
  a naked `ap_entry` that installs the AP stack before any Rust call, `ap_main`
  (defensive EL2 drop, `cpacr_el1`/`mair_el1`/`vbar_el1`/`tcr_el1`, `ttbr0_el1 =
  BOOT_PGD`, `sctlr_el1.M`, `tpidr_el1`, then DAIF-masked `ap_mark_ready` and
  `wfe`), and `start_aps` (a 64 KiB frame-allocator stack per AP, PSCI `CPU_ON`,
  a bounded ready spin). The BSP reads `MPIDR_EL1`, strips the U/MT flags, gives
  logical 0 to itself, assigns the remaining enabled `hw_id`s, clamps to
  `MAX_CPUS`, calls `smp_init_with(ncpus, 0)`, and prints the discovered/online
  lines. A platform fact the DTB path had to absorb: QEMU 11 `virt` stages the
  aarch64 device tree at physical address 0 and passes `x0 = 0`, which is also
  the "no DTB" sentinel and is not a valid slice base, so the boot copies the
  blob (header-clamped to 64 KiB) into a static before parsing it; the copy also
  happens before the allocator can reuse the frames it occupies. The `smp` gate
  now runs on `ALL` arches and `ARCH_GATES` gained `("smp", "aarch64")`.
  Validation: `gate smp --arch aarch64` prints `SMP: discovered 2 CPUs`,
  `SMP: 2/2 CPUs online` and `ALL TESTS PASSED` and reports `smp: both CPUs came
  online and the boot suite passed (aarch64)`; `gate boot --arch aarch64` (UP)
  passes; `gate smp --arch x86` and `--arch riscv64` still pass; `cargo test
  --workspace` all ok (arch-common 93, kernel 436, xtask 221), workspace clippy
  clean, and `just check` green. The AP halts with DAIF masked and does not run
  the scheduler, so `cpulocals::current_cpu_index()` stays 0; a scheduler-visible
  per-CPU identity is M5. SMP-019 (per-core GICv2, SGI IPI) stays queued.
- 2026-12-08: supervisor validation of M4. All three `smp` gates pass (`x86`,
  `riscv64`, `aarch64`). The full aarch64 gate list passes (qemu, boot, fork,
  waitid, writeback, winprobe, procfs, burst, ttytimeout, pipeblock, threads,
  coreutils-wedge, coreutils-minix, fileread, c-direct), as do the
  layout-sensitive x86 `fileread` and `coreutils-minix` gates and the riscv
  `fileread`, `qemu` and `boot` gates. `gate-arches` still stops at the
  pre-existing riscv `coreutils-minix` failure (item 79's pipeline EPIPE; item
  84's `chmod -R` was the `libc::stat` defect fixed under item 93), which is
  unchanged by this milestone; every gate before it passes, including
  the riscv `smp` gate. M4 is committed. M5 (SCHED `pick_cpu`, RS CPU hints,
  `sysconf`, procfs, and the per-CPU identity the APs will need) is next.
- 2026-12-08: re-checked the riscv `coreutils-minix` gate behind the M3/M4
  notes. `cargo xtask gate coreutils-minix --arch riscv64` completed all 201
  steps on HEAD in two of three runs (the third stopped at item 79's `tee`
  step), and item 84's reproducer (`mkdir d4`, `touch d4/f4`, `chmod
  700 d4`, `chmod -R 700 d4`) runs green. Item 79 reproduced once in a full
  gate run at step 26 (`cat tee.out | wc -l` answered `cat: tee.out: Unknown
  error 32`), but it is a race: the same first 26 steps passed seven isolated
  boots (one with `-icount shift=7`), as did the isolated last stages (`cat -`,
  `wc -l`, `head -1`). A rebuild with the `libc::stat` pads removed (the
  88-byte layout of item 93) did not reproduce it, so the overflow is not the
  (only) trigger. Item 84's cause was `libc::stat` being 88 bytes and writing 24
  bytes past `safe_traversal`'s `DirFd` on riscv64; the `libc` bump landed the
  112-byte layout on 2026-11-24 (item 93, commit `3b004b6a1`), so the M3/M4 stop
  was item 79's pipeline, not item 84. Item 79 stays open: no fixing commit is
  identified, and it was layout-sensitive, so a green boot is not evidence that
  the last stage can no longer fault. Item 84 is moved to Resolved.
- 2026-12-08: M5 first increment, the x86 schedule-IPI handshake. APs now run
  `sti` and idle in `hlt`; only the schedule IPI at 0xF1 or the spurious vector
  can wake them, because their LAPIC timer is masked and device IRQs stay on the
  BSP. `arch-x86_64/src/apic.rs` gained `eoi_lapic` (always writes the LAPIC EOI
  register, MSR 0x80B under x2APIC and MMIO 0x0B0 under xAPIC, never the 8259
  EOI that `eoi` sends), a `SchedIpiFn` handler cell with `set_sched_ipi_handler`,
  and `sched_ipi_entry`, a naked entry that uses the timer ISR's conditional
  `swapgs` and saves/restores the caller-saved registers around the handler.
  `kernel/src/smp.rs` gained `IPI_ALIVE`, `smp_ipi_alive` (the handler body,
  which credits the calling CPU's slot) and `smp_ipi_alive_count`, with two host
  tests (the increment is visible, an out-of-range read is zero).
  `kernel-boot/src/main.rs` registers `sched_ipi_c_handler`, installs
  `sched_ipi_entry` at 0xF1 instead of the no-op stub, and after `start_aps`
  sends one schedule IPI to every online AP and polls `smp_ipi_alive_count` with
  a 200M-iteration bound, printing `SMP: ipi {acked}/{started} CPUs acked`. The
  new x86-only `smp-ipi` gate boots `-smp 2` and requires `SMP: ipi 1/1 CPUs
  acked` and `ALL TESTS PASSED`; it sits in `ARCH_GATES` after `smp`. Validation:
  `gate smp-ipi --arch x86` prints `smp-ipi: an AP acknowledged a schedule IPI
  (x86_64)` and the log shows `SMP: discovered 2 CPUs`, `SMP: 2/2 CPUs online`,
  `SMP: ipi 1/1 CPUs acked` and `ALL TESTS PASSED`; `gate smp`, `gate boot` and
  `gate qemu --arch x86` still pass; workspace tests all ok (kernel 438, arch
  335, xtask 222), workspace clippy clean, `just check` green.
- 2026-12-08: M5 second slice, the riscv64 schedule-IPI handshake.
  `arch-riscv64/src/trap.rs` gained a `SwIntrFn` handler cell with
  `set_sw_intr_handler` and a `scause == 1` (`SUP_SW_INTR`) arm that clears
  `sip.SSIP` and runs the handler; the timer and UART drains stay off that
  path. `kernel/src/smp.rs` gained a global `IPI_ALIVE_TOTAL` with
  `smp_ipi_alive_global`/`smp_ipi_alive_global_count` and a host test for the
  increment, because S-mode cannot read `mhartid` and the per-CPU `IPI_ALIVE`
  slot would credit every ack to logical CPU 0. `kernel-boot/src/riscv64.rs`
  registers `riscv_sw_intr_handler`, has `ap_main` enable `sie.SSIE` and
  `sstatus.SIE` and idle in `wfi`, and after the `CPUs online` line sends
  `sbi::send_ipi(1, hart)` to every online AP and polls the global counter to
  the number sent with a 200M-iteration bound, printing
  `SMP: ipi {acked}/{started} CPUs acked`. The `smp-ipi` gate now runs on
  `x86`, `aarch64` and `riscv64`, and `ARCH_GATES` gained
  `("smp-ipi", "riscv64")` after the `smp` entry. Validation: `gate smp-ipi
  --arch riscv64` prints `smp-ipi: an AP acknowledged a schedule IPI
  (riscv64)` and the log shows `SMP: 2/2 CPUs online`, `SMP: ipi 1/1 CPUs
  acked` and `ALL TESTS PASSED`; `gate smp`/`boot`/`qemu`/`fileread --arch
  riscv64` and `gate smp-ipi --arch x86`/`--arch aarch64` still pass;
  workspace tests all ok (kernel 439, xtask 222), workspace clippy clean,
  `cargo test -p xtask` and `just check` green.

SMP-024 and SMP-025 landed the recursive BKL on x86_64 and aarch64. Each arch
found a per-CPU `bkl_depth` in its existing storage (GS on x86, TPIDR_EL1 on
aarch64) and added `bkl_enter`/`bkl_exit`/`bkl_release_all` in its HAL; the
ticket lock is now real on both (`CONFIG_SMP = true`, `CONFIG_MAX_CPUS = 32` on
x86, an always-real `arch_common` lock on aarch64). Acquire is the first call in
every C-level entry: x86 `syscall_handler_c`, the timer/serial/keyboard/mouse ISR
entries (asm calls around the C callback), the page-fault entry and the schedule
IPI; aarch64 `el1_irq_handler_c`, `el0_svc_handler`, `el0_pf_handler`.

The subtle point that both arches needed: a nested kernel entry that switches to
a user frame must release the whole depth, not one level. x86 reaches `restore`,
which calls `bkl_release_all`; aarch64 has no `restore`, so `bkl_leave_for_frame`
reads SPSR at frame offset 264 and releases all when the resume mode is EL0,
otherwise exits one level. Both all-blocked idle loops (`sti; hlt` on x86,
`daifclr; wfe` on aarch64) now release the BKL around the sleep and reacquire on
wake, or an AP would spin behind a sleeping lock holder.

Recorded gap: a kernel-mode #PF that is handled and later resumed at RPL 0 would
continue without the BKL. `KNOWN_ISSUES` item 5 keeps that forwarding path
dormant (kernel copies pre-check and return `EFAULT`); a comment in x86 `restore`
records it for SMP-027. `exception_gpf_entry` deliberately does not take the
BKL because its fatal path spins with interrupts enabled.

Validation: x86 and aarch64 `gate smp`, `gate smp-ipi`, `gate qemu`, `gate boot`
and `gate image` all pass; riscv64 `gate smp-ipi`, `gate boot` still pass
(unchanged tree); `cargo test --workspace`, workspace clippy and `just check`
green. A first riscv `smp-ipi` attempt failed in `dynlib-riscv64` only because it
timeout, and `just check` green. A first riscv `smp-ipi` attempt failed in `dynlib-riscv64` only because it
ran concurrently with a second gate against the same `target/`; re-run alone it
passes.

SMP-026a gave riscv64 a per-hart kernel stack and logical id. `sscratch` now
means "this hart's kernel-stack top in U-mode, 0 in S-mode": trap entry branches
on it, clears it after the t0 fixup, and re-arms it SPP-conditionally on exit
(`sp + 296` for a U-mode return, `0` for S-mode). `ap_main` publishes its
`hart_id` and `kernel_stack_top` by explicit index before `ap_mark_ready`, and
`current_cpu_index()` is now the pure `cpu_for_stack(sp, tops)` over the published
`(top - 64 KiB, top]` ranges with a CPU-0 fallback. `switch_to_user` arms
`sscratch` with the target hart's published top. Gate: riscv64 `qemu`, `boot`,
`smp`, `smp-ipi` and `image` all pass; workspace tests, workspace clippy and
`just check` green.

SMP-026b activated the same recursive BKL on riscv64. The depth lives in
`PerCpuStorage`, the lock is the always-real `arch_common` ticket lock, and
`bkl_enter`/`bkl_exit`/`bkl_release_all` bracket the depth and lock work with
`irq_save`/`irq_restore` because a U-mode trap runs its handler with SIE=1.
`trap_handler` wraps its body and releases all when the frame's saved SPP is 0
(return to U-mode) or exits one level otherwise; the timer callback already
refuses to switch on SPP=1, so the rule is future-proof rather than currently
load-bearing. Gate: riscv64 `qemu`, `boot`, `smp`, `smp-ipi` and `image` pass
with the lock live; workspace tests, workspace clippy and `just check` green.
With this, all three hardware arches hold a real BKL on every kernel entry.

SMP-028a implemented the send half of a schedule IPI. `kernel::smp` now records
`HW_IDS[cpu]` (APIC id on x86, GIC target bit on aarch64, hart id on riscv) and
`smp_schedule(cpu)` rings a ready target through a uniform
`hal::arch_send_smp_schedule_ipi(addr)`; the boot-time smp-ipi handshake sends
through it instead of the arch calls. Gate: `smp-ipi` passes on x86, aarch64 and
riscv64; workspace tests, workspace clippy and `just check` green. The remaining
placement chunk is SMP-028b: choose a target CPU, move a runnable process with
`p_cpu` plus dequeue/enqueue, IPI it, and add cross-CPU wakeups for IPC/timer.

SMP-027 and SMP-028b landed on x86. The AP's bare `hlt` loop became a scheduler
loop: hold the BKL, `pick_next_or_steal`, `restore` a process (which releases the
lock), or set `cpu_is_idle`, release, `sti; hlt; cli`, reacquire. Placement is a
pull model: `enqueue` of a migratable user process wakes every ready idle CPU,
and the idle CPU's `steal_proc` moves one fully runnable, non-current user
process from another CPU's queue onto its own. `is_migratable` excludes kernel
tasks, `SYS_PROC` servers and every boot-image process, and a
`PLACEMENT_ENABLED` flag is set only at the boot jump, so the boot layout stays
deterministic. The BSP's current-proc pointer is now published before that jump;
without it the AP could steal the process the BSP was about to run, which was
the first regression this chunk produced.

Validation: a host test calls `steal_proc` across two simulated CPUs and checks
the process moves; x86 `smp`, `smp-ipi`, `qemu`, `boot` and `image` pass with
placement live; workspace tests, workspace clippy and `just check` are green.
A dedicated two-process shared-counter gate (SMP-029) is still to write, and the
AP loops on aarch64 and riscv64 still need the same treatment.

SMP-029 added `smp-exec`: a `-smp 2` smoke gate that runs `/bin/smptest`, which
forks two CPU-bound children over one `MAP_SHARED` atomic counter and checks the
total is exactly twice the per-child count. On x86 the trace showed the AP steal
a runtime process, take a demand-paging fault, resolve it through VM, and take a
syscall: the AP user-entry path works.

The gate immediately found a real deadlock: the page-fault and #GP entries, when
`pick_proc` returned null, fell into a `cli; hlt` spin that **held the BKL**. On
an AP whose only process had just blocked on its first fault, that wedged the
machine. `pick_or_idle_raw` replaces that tail: it idles with the BKL released
and steals on wake, so the faulting CPU waits for VM instead of holding the lock
forever. The boot and kernel suites keep placement off (they assert a
deterministic single-CPU userspace and their marker is written from the BSP),
so the `smp-exec` gate is where placement runs.

Validation: `smp-exec` passes on x86, aarch64 and riscv64; x86 `smp`, `smp-ipi`,
`qemu`, `boot` and `image` pass; workspace tests, workspace clippy and
`just check` green. On aarch64 and riscv64 both children still run on the BSP,
because their AP loops idle and placement is not enabled there; porting that is
the remaining SMP-027/028b work.

Attempted that port, found and fixed the stall. The aarch64 AP reached its
scheduler loop and was woken on migratable enqueues, but never stole and the BSP
stopped after `init: starting shell`. The cause was not the queue logic: adding
the port's code re-rolled the register allocation in `switch_to_user`'s inline
asm so `tls_off` landed in `x20`, the same register as the proc pointer, and the
TLS load became `ldr x21, [x20, x20]`. That faulted on the BSP's first user
entry, so init never forked anything to migrate. Pinning `proc_ptr` to `x20` and
`tls_off` to `x21` with explicit-register operands fixes it; the asm masks IRQs
across `bkl_release_all` and the `eret`. The AP loop, boot-jump
`set_current_proc`/`enable_placement`, and the all-blocked idle loop follow the
x86 shape. `smp-exec` on aarch64 now passes and a trace confirmed an AP ran a
runtime process (`ep=32790`) through to the shared counter; the shipped aarch64
`image` gate also passes. riscv64 then got the same port: `switch_to_user`
releases the BKL and masks SIE across the `satp`/`sret` window, and its AP loop,
boot jump and all-blocked path follow the same shape. A trace on riscv64 also
showed an AP running `ep=32790` before the shared counter reached its value.

The AP proof is now permanent: each arch's AP loop prints `SMP: AP user entry`
once, immediately before it enters its first user process, and the `smp-exec`
gate requires that marker alongside the counter line. If placement or the AP
user-entry path regresses, the marker disappears and the gate fails even though
two processes can still run on the BSP.

SMP-021a added x86 remote TLB shootdown. A real 0xF3 entry (mirroring the
schedule IPI) flushes the local TLB and credits a per-CPU `TLB_ACK`, without
taking the BKL. `smp_tlb_shootdown(mask)` rings the targets, then drops the BKL
(`bkl_release_all`, which clears the recursion depth) and enables interrupts
while it waits, so a target spinning for the BKL can take the IPI; it reacquires
at depth one with interrupts off. A boot self-check rings every ready AP and
prints `SMP: tlb ack 1/1`; the new x86-only `smp-tlb` gate requires it. The one
wired change site is `unmap_page`, which broadcasts to all other ready CPUs (no
`p_stale_tlb` narrowing yet, so it is heavier than needed).

aarch64's `tlbi ...is` already broadcasts, so it needs no port. riscv64 got the
same shootdown over the SBI software interrupt it already uses for the schedule
IPI: a per-CPU `IPI_PENDING` bitset is posted before the hart is rung, and the
trap handler reads-and-clears it to dispatch schedule (`smp_ipi_alive_global`)
versus TLB (flush then `smp_tlb_ack`). Its boot self-check prints the same
`SMP: tlb ack 1/1`, and the `smp-tlb` gate now covers x86 and riscv64.

The `p_stale_tlb` narrowing is done (SMP-021, see its progress bullet). The
remaining items are the `clear_page` remote flush, which is a deliberate gap, and
interrupt-state restoration in `smp_tlb_shootdown`: it is safe as is because
callers restore the interrupt state on return and the function contracts for
interrupts disabled on entry.

- 2026-12-08: SMP-023 done. Removed the dead sched-IPI scaffolding from
  `kernel/src/smp.rs`: `smp_ipi_halt_handler` (a `todo!()` with no caller),
  `smp_sched_handler`, `smp_schedule_stop_proc`, `smp_schedule_vminhibit`,
  `smp_schedule_sync`, `SchedIpiData`/`SCHED_IPI_DATA`, the three
  `SCHED_IPI_*` task flags, and the u32 `cpu_set_freq`/`cpu_get_freq`
  duplicates of the u64 `glo` accessors, plus their tests. Nothing outside
  `smp.rs` referenced any of them; `smp_schedule`, the alive/TLB counters and
  the IPI-pending word are live and kept. This also removes the 64-bit
  pointer truncation in `smp_schedule_sync`. The `0xF2` halt vector in
  `kernel-boot/src/main.rs` still installs the no-op `iretq` entry, which is
  the deliberate uninitialised-vector guard, and does not use the deleted
  function. The module doc now describes per-CPU storage, the recursive BKL,
  the schedule/TLB IPIs and AP scheduling on the three hardware arches, with
  wasm/sim single-CPU. The design text in `.notes/smp.md` and
  `.notes/porting_plan.md` still names the old scaffolding; it is left as
  historical background, not a description of the current code.
- 2026-12-08: SMP-022 done. Both allocators are now serialized by a leaf
  `arch_common` ticket lock. `kernel/src/vm.rs` gained `ALLOC_LOCK`, taken for
  the whole of `alloc_mem`, `free_mem` and the boot-only `mem_init`; the
  internal `alloc_pages_raw`/`free_pages_raw` stay unlocked. Each arch allocator
  (`x86_64`, `aarch64`, `riscv64`) gained its own `ALLOC_LOCK` around every
  public `alloc_phys_*`/`free_phys_*` (and `phys_free_pages`); aarch64
  `alloc_phys_page` and riscv64 `free_phys_contig` call sibling public actions,
  so their shared bodies moved behind unlocked helpers and the outer call takes
  the lock. There is no `arch-sim`/`arch-wasm32` allocator file; sim builds use
  the same per-arch or kernel paths. Re-entrancy audit: no locked body takes the
  BKL or the other allocator, and no allocation path is reached from an
  interrupt handler, so the ticket lock cannot be entered twice on one CPU. New
  host stress tests (`test_vm_alloc_concurrent`, `test_global_alloc_concurrent`)
  spawn four threads over the kernel VM pool and the global x86 allocator,
  checking with a shared `HashSet` that no page is held by two threads at once
  and that the free-page count returns to its start.
- 2026-12-08: x86_64 `init_range` fix. `PhysicalMemoryMap::add` takes an end
  address, but `crates/arch-x86_64/src/alloc.rs` passed its `size` argument
  straight through, so `init_range(0x400000, 0x3FA00000)` built
  `[0x400000, 0x3FA00000)` and lost the top 4 MB, while any call with
  `base > size` collapsed to an empty map. The region is now
  `[base, base.saturating_add(size))` via a `range_map` helper, matching
  riscv64 and the documented contract. New host tests
  `test_init_range_uses_size_as_length` and
  `test_init_range_base_greater_than_size` cover both cases.
- 2026-12-08: SMP-021 done. The remote TLB shootdown is narrowed to the CPUs
  actively running the changed address space. No persistent `p_stale_tlb` field
  was added: minixrs runs the kernel on the caller's page tables and serialises
  kernel execution with the BKL, so loading a different root evicts the old
  entries and the live entry set is exactly the CPUs whose current process uses
  the root. The mask is built from `sched_current_proc_cpu` plus `p_seg.p_cr3`;
  a context switch to another process evicts the previous root, and a
  kernel-mode temporary `write_cr3` cannot race the change because both hold the
  BKL. Three new unit tests, `test_shootdown_mask_selects_matching_root`,
  `test_shootdown_mask_skips_idle_and_mismatch` and
  `test_shootdown_mask_caps_at_32_cpus`, cover the pure `shootdown_mask_for`
  helper. `clear_page` still has no remote flush; that is a separate, deliberate
  gap.
- 2026-12-08: SMP-030 done. riscv64 APs now run their own local timer instead
  of relying on the BSP's. Each AP calls `arch_riscv64::clint::init_timer(100)`
  in `ap_main`, which programs its per-hart `stimecmp` and sets `sie.STIE`; the
  tick then reaches the same trap handler the BSP uses, which takes the BKL and
  preempts a user-mode process on that hart. `kernel/src/clock.rs`
  `timer_int_handler` now calls a generic `smp_timer_tick(cpu)` before the
  existing accounting, and `kernel/src/smp.rs` gained the per-CPU
  `TIMER_TICKS` counter with `smp_timer_tick`/`smp_timer_ticks` and host tests,
  so the tick is observable. A riscv64 boot self-check polls every ready AP's
  counter at BKL depth zero (the AP trap needs the BKL) and prints
  `SMP: AP timer 1/1`; the new riscv64-only `smp-timer` gate requires that
  marker. The idle-stop optimization (stop the local timer while an AP is idle)
  is deferred: the timer is kept armed so the boot check can observe a tick, at
  the cost of idle APs waking at the tick rate. aarch64 and x86_64 AP timers
  are SMP-031 and SMP-032.
- 2026-12-08: SMP-031 done. Each aarch64 AP now arms its own per-core CNTP with
  `arch_aarch64::timer::init_timer()` in `ap_main`, so a CPU-bound user process
  placed on an AP is preempted at the tick rate instead of running to
  completion. PPI 30's distributor enable is banked per PE, so each AP sets it
  in its own `GICD_ISENABLER0` bank (the BSP's `enable_gic` covers only the
  BSP); with the CPU interface and the PPI both enabled, the tick reaches the
  same `el1_irq_handler_c` that takes the BKL and preempts. The boot
  self-check polls every ready AP's `smp_timer_ticks` at BKL depth zero (the BSP
  never takes the BKL on this path) and prints `SMP: AP timer 1/1`; the
  `smp-timer` gate now covers aarch64 as well as riscv64. The idle-stop
  optimization is still deferred: the timer stays armed so the boot check can
  observe a tick. x86_64's LAPIC timer is SMP-032.
- 2026-12-08: SMP-032 done. x86_64 APs now drive their own local timer instead of
  leaving it masked. The BSP stays on the PIT (IRQ0 through the 8259 PIC) and
  keeps the PIC EOI; the LAPIC timer is calibrated once on the BSP against PIT
  channel 2, the periodic count is stored in `apic::LAPIC_PERIODIC_COUNT`, and
  every AP programs the same periodic count in `ap_main` after `setup_svr`. The
  timer ISR now acknowledges per CPU (`eoi` on the BSP, `eoi_lapic` on an AP),
  since an AP tick is a LAPIC interrupt with no PIC line in service, and the
  timer callback drains the UART only on the BSP so an AP tick cannot race the
  console consumer. A boot self-check polls every ready AP's `smp_timer_ticks` at
  BKL depth zero and prints `SMP: AP timer 1/1`; the `smp-timer` gate now covers
  x86 as well as riscv64 and aarch64. A failed calibration (count 0) disables AP
  timers rather than arming a bad one, so it degrades to leaving them masked
  instead of breaking the boot. The idle-stop optimization remains deferred on
  all three arches.
- 2026-12-08: removed the vestigial `CONFIG_NO_SMP` global from
  `kernel/src/glo.rs` and its assertion in `test_default_values` (SMP is
  implemented on all three arches and nothing read it), dropped it from the
  config-globals line in `.notes/porting_plan.md`, and corrected the stale
  riscv64 `early_init` comment that still said a non-boot hart parks until SMP
  arrives.
- 2026-12-08: reconciled the tracker with the landed work. SMP-008 and SMP-010
  are marked done (SMP-010 notes the idle_proc simplification: the runtime uses
  `sched_set_cpu_idle`/`sched_cpu_is_idle` and a `hlt`/`wfe`/`wfi` halt loop, and
  the per-CPU `idle_proc` buffer is not switched to). SMP-017 is closed as not
  needed while device IRQs stay pinned to the BSP and riscv APs wake on the SBI
  software interrupt. SMP-020 is the one remaining open row. No row was
  renumbered.
- 2026-12-08: split the SMP-020 umbrella. SMP-020c exposes the real
  started-CPU count. The fs server (a privileged process) asks the kernel with
  `GET_MACHINE` (`minix_rt::sys_getmachine_processor_count`) and `/proc/cpuinfo`,
  now registered in the procfs root, prints one block per processor.
  `sysconf(_SC_NPROCESSORS_CONF/ONLN)` cannot make that kernel call itself (a
  normal process's `s_k_call_mask` denies `GET_INFO`), so it reads
  `/proc/cpuinfo` and counts `processor` lines with
  `minix_rt::count_processors_in_cpuinfo`, the same file-read shape `getloadavg`
  uses for `/proc/loadavg`; both helpers have host tests. A run of the embedded
  `smp-exec` image also showed a pre-existing AP `#GP` loop (the `G0010` dumps
  from `exception_gpf_entry`, printed without the BKL), which byte-interleaves
  any whole-line assertion, so the 2-CPU userspace check is recorded in
  `KNOWN_ISSUES.md` rather than gated here; default `nproc` still follows std's
  hardcoded `available_parallelism`, a separate std PAL item. The earlier
  SMP-020a and SMP-020b rows are the schedule-IPI handshakes and keep their IDs;
  SMP-020d (SCHED `pick_cpu` and honouring the CPU hint) remains queued.
- 2026-12-09: fixed KNOWN_ISSUES items 96 and 97, the pair that blocked x86 SMP user execution.
  Item 96 was the AP kernel `#GP(0x10)`: `SYSCALL` leaves `SS = STAR[63:48] + 8 = 0x10`, GDT index
  2, a DPL-3 user data descriptor, and QEMU's `iretq` DPL-validates `SS` even on a
  same-privilege return, so the final `iretq` of `sched_ipi_entry` faulted; `syscall_entry`
  (`crates/arch-x86_64/src/asm.rs`) now re-selects the DPL-0 kernel data selector after saving
  `rax`. Item 97a was exec-resume: a process woken after `exec_load` resumed through the old
  syscall pop chain, returning to the pre-exec RIP under the new CR3, so `do_exec_load_handler`
  (`crates/kernel/src/system.rs`) holds `VMINHIBIT` across the `p_cr3`/`exec_init_regs` window and
  the epilogue resumes the replaced frame through `restore`. Item 97b was the cross-CPU reply
  loss: on x86 the `next == rp` epilogue returned through `saved[0]`, the blocked call's dispatch
  result (`OK`, naming PM), instead of `p_reg`, where the waking CPU had written the sender
  endpoint, so a server answered PM and the real client waited forever; the pre-fix `hangdump`
  showed PM resumed in place with `frame_ret=0x8016` (the client endpoint) but `saved_ret=0`. The
  epilogue now always resumes `next == rp` through `restore`, which loads the authoritative
  `p_reg`/`p_cr3`. Added the `smp-ipc` gate (`cargo xtask gate smp-ipc --arch <arch>`):
  `/bin/smpipc` (`crates/userland/src/bin/smpipc.rs`, `tools/smoke/smp-ipc.tsv`) forks four
  VFS-bound workers per cycle under `-smp 2` so one runs on the AP while VFS idles in its blocked
  receive on the BSP, and the completion line only prints after every round trip is answered. The
  gate fails 5/5 without the fix. Validation on x86: `smp-exec` 3/3, `smp-ipc` green, workspace
  tests, clippy and `just check` green; `cargo xtask gate-arches` re-runs both SMP gates on aarch64
  and riscv64.
- 2026-12-09: the SMP-020c userspace count was first tried as a second step of
  `tools/smoke/smp-exec.tsv`, `coreutils nproc --all` with the whole-line
  expectation `2`, after `/bin/smptest`. The multicall reaches the new `sysconf`
  because `coreutils/Cargo.toml` links `minix-libc` for `target_os = "minix"`, so
  `nproc --all`'s `libc::sysconf(_SC_NPROCESSORS_CONF)` resolves to
  `processors_online()`, which reads `/proc/cpuinfo`; `just build <arch>` builds
  and copies that binary in the gate's prepare path, so the image is never a stale
  artifact. x86_64 was green 2/2 and the log showed `# coreutils nproc --all` then
  `2`. aarch64 and riscv64 never reached a green step: the command was echoed with
  its terminating newline and the guest produced no output and no prompt until the
  deadline. That is not the harness: a manual `-smp 2` boot that typed
  `coreutils nproc --all` 45 s after the prompt, with boot output already quiet,
  stalled the same way, as did `coreutils uname -n` (which reads no `/proc`) and a
  run with the non-x86 budget raised to 479 s. Small boot binaries (`/bin/smptest`,
  `/bin/smpipc`) do run under `-smp 2` on both arches, and `coreutils` runs at one
  CPU on all three, so the suspect is the multicall's launch under an AP. Because a
  shared step would turn `gate-arches` red, it was removed from `smp-exec` (that
  scenario is back to the `/bin/smptest` step alone) and the non-x86 stall is
  recorded as KNOWN_ISSUES item 99, not root-caused.
- 2026-12-09: SMP-020c gated on x86_64 through its own `smp-cpus` gate.
  `tools/smoke/smp-cpus.tsv` holds the single step `coreutils nproc --all` with
  the whole-line expectation `2`; the gate boots `-smp 2` and requires the
  `SMP: AP user entry` marker. `cargo xtask gate smp-cpus --arch x86` is green on
  repeated runs, and its log shows `# coreutils nproc --all` then `2`. The value is
  the started CPU count, not a constant: the single-CPU `coreutils-minix` scenario
  asserts `1` for the same command, so `-smp 1` would answer `1`. The gate is
  registered in `ARCH_GATES` for x86 only (`X86_ONLY`), so `gate-arches` does not
  run it on aarch64 or riscv64. SMP-020c is therefore claimed on x86_64 only; the
  aarch64 and riscv64 halves stay open, blocked by KNOWN_ISSUES item 99, and
  SMP-020d remains queued.

- 2026-12-09: fixed KNOWN_ISSUES item 99 and widened `smp-cpus` to all three arches.
  The stall was an idle CPU holding a torn-down user address space: an AP that
  found nothing to run slept with TTBR0 (aarch64) or SATP (riscv64) still pointing
  at the process it last ran. When that process exits, VM frees and recycles its
  page tables; reusing the recycled root zeroes it, so the next timer tick cannot
  fetch the exception vector. QEMU's `-d int` on aarch64 showed 2.3 million
  prefetch aborts at the EL1 sync vector (ESR `0x21/0x86000005`, translation fault
  level 1, FAR `0x4001ba00`), all entered from the idle loop's `wfi` at kernel PC
  `0x400004e8`; riscv64 printed `!PF 0x80201086 0x80201086`. The ~6 MiB multicall
  only correlated with the size of its exec: a large exec allocates enough frames
  to recycle and zero the dead child's page tables before the AP's next tick, so
  it lost the race a small `hello` exec usually won. The fix idles on the kernel
  boot page table before sleeping and lets the pick path load the resumed process
  CR3/satp: see the idle branches of `aarch64_post_syscall` and `ap_main`
  (`crates/kernel-boot/src/aarch64.rs`) and the same two in
  `crates/kernel-boot/src/riscv64.rs`; the AP-main loops switch once per idle
  period so a tick does not broadcast a TLB flush. `hangdump` now reads `rip`/`rsp`
  through the per-arch HAL accessors instead of x86's offsets 160/168. The scenario
  that reproduced the wedge is `/bin/smptest` then `coreutils nproc --all` under
  `-smp 2`; the pre-fix riscv64 build stalls on it and the fixed build passes 3/3,
  aarch64 passes 5/5. `smp-cpus` is now `ALL` and listed in `ARCH_GATES` for
  aarch64 and riscv64 as well as x86.

- 2026-12-09: made the item-99 gate non-vacuous and fixed the console-write
  serialization the widened gate exposed. `coreutils nproc --all` alone passes
  even without the idle fix, so `tools/smoke/smp-cpus.tsv` now runs `/bin/smptest`
  first: it leaves a dead child address space on the idle AP, and the ~6 MiB
  multicall exec recycles and zeroes it. With only the idle-table switch reverted,
  aarch64 and riscv64 both stop at step 2 (`did not answer: sent 'coreutils nproc
  --all', expected the line '2'`); with the fix both pass. `smp-ipc` also forks and
  exits workers but does not reproduce it. The gate also flaked on x86 and aarch64
  because a console `write()` was not atomic: VFS delivers a tty write as 8-byte
  inline `CDEV_WRITE`s and async-sends them, so two writers' chunks interleaved and
  the tty started each chunk on a new line, splitting `smptest`'s line when
  `session: started` / `wlpanel: ready` printed during it. Capturing QEMU's stdout
  and stderr separately ruled out the harness's two reader threads (stderr was 0
  bytes every run) and put the split on the guest's single serial stream. VFS now
  allows one write per line to have chunks in flight and queues the rest
  (`cdev_start_next_write`), so a single write reaches the tty contiguously; an
  immediate-send harness split the line 3/8 before and 0/10 after. `cargo xtask
  gate smp-exec` is 5/5 on all three arches and `gate-arches` completes.

- 2026-12-09: SMP-020d policy and kernel honouring landed; end-to-end placement
  is blocked on the scheduling chain, which is the design question. SCHED's
  `pick_cpu` now reads the per-CPU process counts from its own table (no stale
  `CPU_PROC` scalar), takes the started-CPU count from `GET_MACHINE`
  (`CPU_COUNT`, clamped, with the kernel still validating), builds a `cpu_mask`
  (BSP-only for a system process or init, every started CPU otherwise), and
  returns the least-loaded allowed CPU, falling back to the BSP for a
  uniprocessor or an empty mask. The kernel's `do_schedule_handler` and the
  kernel-scheduler branch of `do_schedctl_handler` now pass the CPU field to
  `apply_cpu_hint`: `resolve_cpu_hint` is pure (a non-migratable process or an
  out-of-range/offline CPU falls back to the BSP), `apply_cpu_hint` unlinks a
  linked process from its old queue, sets `p_cpu`, and re-enqueues, and only
  sets `p_cpu` for a blocked one. Host tests cover both halves; the handler test
  moves a runnable user-privileged proc to CPU 1's queue and leaves a `SYS_PROC`
  one on the BSP. `crates/servers/src/pm.rs` now sends `cpu = -1` ("keep") when
  it schedules a forked child, so PM is not a placement authority and a child
  still inherits its parent's `p_cpu`; naming 0 there would pin every child of a
  process that reached an AP.

  What is missing is a live caller. PM schedules every forked child with
  `SYS_SCHEDULE` directly and never sends SCHEDULING_INHERIT, and `sched_init`
  is disabled with a comment that PM and SCHED at the same priority and the
  boot SENDREC handshake deadlock. So SCHED's `do_start_scheduling` (the only
  caller of `pick_cpu`) never runs on a real boot and no non-zero hint reaches
  the kernel. Reaching "a user process runs on CPU 1 by placement" therefore
  needs the C design's PM/SCHED lifecycle wired: SCHEDULING_INHERIT per fork
  (with an inherit-from-init fallback for a parent SCHED has not seen),
  SCHEDULING_STOP per exit so SCHED's slot table does not leak, and the STOP
  reply protocol (SCHED replies with SENDREC, so PM must wait for it). That
  touches every fork and exit on all three arches and revives a handshake the
  port deliberately disabled, so it is a design decision rather than a
  mechanical finish, and it is recorded here instead of forced. The alternative
  is a kernel-side placement when a caller cannot name a CPU, but that puts a
  second caller on the policy and contradicts "SCHED chooses". Decision
  (2026-12-09): commit the mechanism now, and take the PM/SCHED lifecycle wiring
  as a separate sub-project; the kernel's pull-steal remains the active placement
  authority until then. When that work lands, apply the CPU hint and the priority
  change together: `apply_cpu_hint` re-enqueues a linked process and a following
  `sched_proc` changes `p_priority` without relinking, which would leave it in
  the old queue bucket. That interaction is unreachable while no caller sends a
  non-zero hint.

- 2026-12-10: SMP-020d is complete end to end. Root-causing the parked boot
  handshake found two scheduling defects (a `sched_proc` priority change that
  left a process in the old run-queue bucket, and a preemption path that drained
  the queue) and the crossed SCHED reply (`SENDREC` instead of `SEND`). SCHED is
  now placement-only: PM registers init at boot, sends `SCHEDULING_INHERIT` on
  fork and `SCHEDULING_STOP` on exit, and SCHED picks the least-loaded started
  CPU and applies it with `SYS_SCHEDULE`, while `p_scheduler` stays NULL so the
  kernel keeps scheduling. The `smp-place` gate proves, non-vacuously, that a
  forked child is placed on the AP by the hint on x86_64, aarch64 and riscv64.
  Fully SCHED-owned scheduling (`p_scheduler = SCHED`, `notify_scheduler` on
  quantum expiry) remains future work, gated on the `notify_scheduler` lost wake
  recorded in `.notes/sched_placement.md`.

- 2026-12-11: SMP-020d is now fully SCHED-owned (`p_scheduler = SCHED`). The
  `notify_scheduler` lost wake was root-caused: on riscv64 and aarch64 a timer
  tick can land in kernel mode while the current process is mid-syscall, so
  `notify_scheduler`'s `SCHEDULING_NO_QUANTUM` send raced the syscall's own IPC
  for the process's single SENDING slot and `p_sendmsg` buffer, losing the
  syscall's message. C avoids this by calling `proc_no_time` only in
  `switch_to_user` ("we are sure ... will not collide with the regular ipc").
  Fixed by deferring the notify to the trap-exit boundary
  (`riscv_post_syscall`, `aarch64_post_syscall`, and aarch64's user-mode tick),
  by panicking on a failed notify (matching C), by not replying to the kernel's
  `SCHEDULING_NO_QUANTUM`, and by having `do_noquantum` reschedule at
  `max_priority` instead of demoting (the port-specific polling tty at the same
  queue starves a demoted user process when C's 5 s `balance_queues` is not
  wired). Full ownership is green: `boot`, `fork`, `smp`, `smp-exec`,
  `smp-ipc`, `smp-cpus`, `smp-place`, `coreutils-minix` on x86_64/aarch64/
  riscv64, and `cargo xtask gate-arches` -> "gate-arches: every arch gate
  passed". Details in `.notes/sched_placement.md`.

- 2026-12-11: `clear_page` now invalidates other CPUs, closing the last deferred
  correctness item. `crates/kernel/src/pagetable.rs::clear_page` clears the leaf
  and then calls `shoot_down_other_cpus(cr3)` after its local flush, in both the
  split and non-split branches, mirroring `unmap_page`. That narrowing is the one
  `unmap_page` already uses: only a CPU whose current proc's `p_seg.p_cr3` equals
  the cleared root can hold the stale translation, and the BKL makes that mapping
  stable across the walk. Both call sites meet the shootdown contract (BKL at
  recursion depth one, interrupts disabled): `exec_elf_for_target` runs under
  `SYS_EXEC_LOAD`/`SYS_EXEC` and `VM_PAGING_CLEAR` under `SYS_KERNEL_CALL`, and
  each arch's syscall entry takes the BKL at depth one with IRQs masked
  (`syscall_handler_c`, `trap_handler`, `el0_svc_handler`). The exec path clears a
  fresh root no CPU runs, so its mask is empty by construction; `VM_PAGING_CLEAR`
  clears a live root and now rings the CPUs running it. The early `Ok(())` when
  the PTE is absent still returns before any flush. No range batching was added:
  it would match `unmap_range`, which already calls `unmap_page` (and its
  shootdown) once per page.

  Evidence: `cargo test --workspace -j 4`, `cargo clippy --workspace --all-targets
  -j 4 -- -D warnings`, `just check`, and `cargo xtask gate-arches` all pass. The
  `smp-tlb` logs still show `SMP: tlb ack 1/1` and `ALL TESTS PASSED` on x86_64 and
  riscv64; aarch64 compiles the shootdown to a no-op because `tlbi ...is` already
  broadcasts. Limitation, stated plainly: there is no observed failing-then-passing
  run for the new call. A live AP-stale-TLB test needs a page of a process
  actually running on an AP to be cleared through `VM_PAGING_CLEAR`, and no gate
  can set that up. Boot-test builds leave placement off, so APs are idle with no
  user `p_cr3`; the SMP self-check runs before userland and calls
  `smp_tlb_shootdown` directly, bypassing the narrow mask; the in-kernel `qemu`
  suite is single-CPU; and the `smp-exec` userspace gate can place a child on an
  AP but userland cannot invoke `VM_PAGING_CLEAR`, nor is there a deterministic
  way to hold one of its pages live on the AP while the BSP clears it. The
  narrowing rule itself is pinned on the host by
  `test_shootdown_mask_selects_matching_root`,
  `test_shootdown_mask_skips_idle_and_mismatch`, and
  `test_shootdown_mask_caps_at_32_cpus`, so the fix reuses a tested decision.

- 2026-12-11: SMP-033 closes the last stale CPU-count surface: plain `nproc`
  answered 1 under `-smp 2` while `nproc --all` answered 2, because std's
  `available_parallelism` hardcoded one and only the `sysconf` path read
  `/proc/cpuinfo`. `crates/minix-rt` now has `started_cpu_count`, the one
  reader of `/proc/cpuinfo` (open, read into a 4096-byte buffer, close, count
  the `processor` lines), returning at least one on any failure; `sysconf`'s
  `processors_online` reuses it, and `library/std/src/sys/thread/minix.rs`
  answers `available_parallelism` from it. `/proc/cpuinfo` is VFS's rendering
  of the kernel's `GET_MACHINE` count, which an ordinary process cannot call
  directly.

  `tools/smoke/smp-cpus.tsv` gained a plain `coreutils nproc` step next to
  `nproc --all`; against the previous PAL it failed with 1, and after
  `just bootstrap all` it answers 2 on x86, riscv64 and aarch64. Evidence:
  workspace tests (3699 passed, 0 failed), clippy, `just check`, and
  `cargo xtask gate-arches` (75 gates) all pass. `just check-linux` could not
  run on this host: the podman WSL machine's distro is missing, so the Linux
  host leg is left to CI.

- 2026-12-11: SMP-034 closes the last deferred SMP item, the idle AP tick. Each
  AP now stops its local timer when it goes idle and rearms it on wake, so an
  idle CPU no longer wakes at the 100 Hz rate. The stop is allowed only after
  the boot self-check has seen that AP's first tick: `smp::allow_ap_timer_idle_stop`
  is set after `SMP: AP timer N/N`, and the self-check then waits (bounded) for
  each AP to record a stop, printing `SMP: AP idle timer N/N`. The BSP never
  stops its timer because its tick is the system clock (`clock::timer_int_handler`
  advances global time only on the BSP). Wakeups do not depend on the tick:
  `sched::wake_idle_cpus` sends a schedule IPI to a CPU whose idle flag is set,
  and the flag is published under the BKL before the wait, so an enqueue cannot
  be missed. The decision is a host-tested pure function (`idle_stops_ap_timer`)
  plus a per-CPU stop counter (`idle_timer_stops`); `smp-timer` now asserts
  `SMP: AP idle timer 1/1`, so a build that never stops the timer fails the
  gate. The idle-stop self-check adds at most one tick to a two-CPU boot.

  Evidence: workspace tests, clippy and `just check` pass; `smp-timer` and
  `smp-place` pass on x86, riscv64 and aarch64; `cargo xtask gate-arches`
  (75 gates) passes. Non-vacuity: disabling `idle_stops_ap_timer` makes the
  self-check print `SMP: AP idle timer 0/1` and fails `smp-timer`; restoring
  it prints `1/1` and passes. `just check-linux` could not run on this host
  (stale podman WSL machine), so the Linux host leg is left to CI.

## SMP-014 design note

The AP trampoline is assembled by `kernel-boot/build.rs` (not
`arch-x86_64/build.rs`: the host test/clippy and the userland build pull in
`arch-x86_64` but not `kernel-boot`, so the clang build stays off those paths)
with clang and linked at 0x8000 through `ap_trampoline.ld`, then written to
`OUT_DIR/ap_trampoline.bin` and pulled in with `include_bytes!` in `kernel-boot`
under `cfg(all(target_os = "minix", target_arch = "x86_64"))`. Linking at
0x8000 makes every absolute address in the 16 to 32 to 64-bit path correct
without hand-computed relocations, which is why the C oracle links its
trampoline the same way. `[0, identity_map_top())` is VA == PA in every address
space, so 0x8000 is executable and its mailbox readable after paging turns on.
The build script tolerates a missing toolchain (it skips a trampoline it cannot
build), so a host or rust-analyzer build still works; the AP blob is consumed
only by the minix x86_64 kernel build.

Mailbox at physical 0x8000, written by the BSP, read by the AP before it has a
GS base: `magic`, `cpu_index`, `cr3`, `stack_top`, `entry`, `ready` (the AP
stamps `ready` after `ap_entry` has run its per-CPU init). The AP enters
`ap_entry` with `rdi = cpu_index`.

The AP enters `ap_entry` from the blob's `pm64_entry`, which has already enabled
SSE (CR4.OSFXSR/OSXMMEXCPT, CR0.MP, EM/TS clear) and EFER.NXE/SCE while still in
integer code, so `ap_entry` is a thin naked `call ap_main` and the Rust entry may
touch SSE immediately. The trampoline leaves `rsp = stack_top` (16-byte aligned)
at the `retfq` into the kernel, so the `call` gives `ap_main` the System V entry
alignment (`rsp % 16 == 8`). `ap_main(cpu)` runs `init_tss_for_cpu(cpu)` first
(per-CPU GDT, TSS and IST stacks, IDT and GS base), then points the syscall MSRs
at the shared entry, brings this CPU's LAPIC up for IPIs with its timer masked
(only the BSP drives the clock), stamps the mailbox `ready` field and
`kernel::smp::ap_mark_ready`, then halts with interrupts off because no IPI
handler is installed until SMP-015.

The BSP turns the LAPIC on for INIT/SIPI through `apic::enable_local_apic_for_ipi`,
which sets `APIC_MODE`/`APIC_BASE` and the SVR but deliberately leaves
`APIC_ENABLED` false: the 8259 still delivers the timer and serial IRQs, and an
APIC EOI for a PIC-delivered IRQ would wedge the timer. Because that enables the
LAPIC without the real IPI handlers, `asm::ipi_noop_entry` (a bare `iretq`) is
installed at 0xF1-0xF3 and the spurious vector 0xFF, so an accidental vector
returns instead of jumping to address 0. SMP-015 replaces those entries.

Only the BSP's kernel and IST stacks are static. An AP's stacks come from the
frame allocator through `arch_x86_64::prepare_ap_stacks`, called by `start_aps`
before the AP's mailbox is written; the tops live in `AP_*_TOP` and are read back
by `kstack_top`/`ist_top`. `MAX_CPUS` stays 32 and the per-CPU storage for CPU
records, GDTs and TSSes is unchanged, but the ~2.3 MiB of static stack arrays
that shifting `MAX_CPUS` APs would add are gone, which is what keeps the kernel
`.bss` and the allocator's free-frame layout at the M1 size the demand-paging
path was last green on. `prepare_ap_stacks` runs only on the BSP before any AP
exists, so the allocator is still single-writer there.

`naked_asm!` rejects `options(noreturn)` (global_asm semantics), so `ap_entry`
relies on `ap_main` never returning rather than marking the asm itself noreturn.

`sysretq_to_user` and `boot_jump_to_user` enter user mode from kernel GS but
execute `sysretq` without a `swapgs`; they are dead today but would fault on the
first syscall under the new convention. SMP-014a adds the `swapgs` so the
primitives stay consistent.

## SMP-019 design note

aarch64 gives each CPU its logical id through `TPIDR_EL1`, not a GS base. The
boot CPU points it at `PERCPU[0]` in `init_cpulocals` and stamps `cpu_id = 0`;
an AP does the same with its own index in `ap_main`. `current_cpu_index` reads
`TPIDR_EL1`, returns 0 when it is still 0 (early boot), and otherwise returns the
`cpu_id` in the block, so every existing accessor and `kernel::smp::smp_ipi_alive`
resolve to the calling CPU without an arch `cfg` at the call site.

The GICv2 surface is two MMIO windows reached through the physmap:
`0x0800_0000` (distributor) and `0x0801_0000` (CPU interface). The distributor
and the SGI enable are shared, so the BSP sets them once in `enable_gic`; the
CPU interface is banked, so each AP enables its own before unmasking IRQ. An
SGI is sent with `GICD_SGIR` and a one-CPU target list whose bit is the logical
id, which QEMU `virt` maps to the target PE's MPIDR affinity; if a future
machine maps them differently the gate fails on the ack count rather than the
counter being faked.

The IRQ entry changed from a blind timer ack to a GIC ack: `GICC_IAR` names the
INTID, the handler dispatches SGI 0 (schedule IPI), PPI 30 (timer) and SPI 33
(UART, drained by the poll on every IRQ), then writes `GICC_EOIR` for any real
INTID except the 1023 spurious marker. The scheduler tick now runs only on the
timer PPI: an SGI is a wakeup, not a clock edge, and the APs start no timer.

The AP masks nothing after this point: it publishes readiness, unmasks IRQ and
parks in `wfe`, so SGI 0 is its only wakeup. The BSP sends one IPI to each
online AP after the online line and prints `SMP: ipi {acked}/{started} CPUs
acked`, with the same bounded poll the x86 path uses. The `smp-ipi` gate now
runs on `x86` and `aarch64`, and `ARCH_GATES` gained `("smp-ipi", "aarch64")`
after the `smp` entry.

## SMP-020 riscv64 design note

The riscv schedule-IPI path needs no per-CPU identity to prove delivery. S-mode
cannot read `mhartid`, so `cpulocals::current_cpu_index()` returns 0 on an AP
and the existing per-CPU `IPI_ALIVE` slot would route every ack to logical CPU
0. The trap handler therefore credits a single global `IPI_ALIVE_TOTAL`, and
the BSP polls it to the number of IPIs it successfully sent. That proves the
SBI software interrupt reaches the AP's trap vector and runs the registered
handler; it does not say which hart answered, and it does not need to, because
the scheduler that would care is M5's per-CPU identity work. The per-CPU
`smp_ipi_alive`/`smp_ipi_alive_count` stay for x86 and aarch64, where
`current_cpu_index` is real.

The AP enables `sie.SSIE` and `sstatus.SIE` after `ap_mark_ready`, so a
`sip.SSIP` latched before the write still delivers once SIE flips, then idles
in `wfi`. It arms no timer (`clint::init_timer` is BSP-only) and its PLIC
context is not enabled, so the SBI software interrupt is its only wakeup. The
trap prologue leaves an S-mode trap at SIE=0 and restores the interrupted
`sstatus` on `sret`, whose `SPIE` is then copied to `SIE`, so repeated IPIs
keep being taken.

`send_ipi(1, hart)` uses `hart_mask` bit 0 with `hart_mask_base = hart`: SBI
forms the target set as `base + bit index`, so this names exactly one hart. The
bounded poll reuses the x86 200M-iteration budget; a hart that never acks fails
the gate on the count rather than hanging the boot.

## M5 remaining: BKL, idle procs, placement

Historical: the work this section lists has landed, as SMP-024/025/026b (the
BKL), SMP-027 (the idle flags and the AP schedule loop), SMP-028a/028b
(placement), and SMP-029 (the `smp-exec` gate). The rest of the section is kept
as background.

The IPI foundation is done on all three arches, but the APs still only acknowledge
a schedule IPI; no user process runs on them yet. The gating facts measured on
this tree:

- The Big Kernel Lock is **inert**. `crates/arch-x86-64/src/spinlock.rs` sets
  `CONFIG_SMP = false` and `CONFIG_MAX_CPUS = 1`, so `SPINLOCKS_ACTIVE` is false
  and every `bkl_lock`/`bkl_unlock` compiles to nothing. Turning it on makes the
  ticket lock real, which is only safe once the BKL is acquired on every kernel
  entry and released on every return, or an unbalanced `unlock` underflows.
- The per-CPU `idle_proc` buffer and `cpu_is_idle` exist in `cpulocals`, but
  `sched::is_idle_proc` is used only by a test; no idle loop or switch to the
  idle proc is wired, and the APs idle in `hlt`/`wfe` rather than running it.
- Every process still has `p_cpu == 0`; nothing places work on an AP.

The next chunk (SMP-008 plus idle procs and placement) therefore has to:
1. Activate the ticket lock and give it a recursive, per-CPU depth (the timer
   ISR can be taken while the BKL is held), placing acquire on `syscall_entry`,
   the timer ISR, the page-fault and GPF entries, the serial ISR and the new IPI
   entries, and release on every path back to user, including `restore`'s user
   resume but not its kernel resume.
2. Bring each CPU's `idle_proc` up with a kernel-resume `p_reg` and run it from
   the AP idle loop, so an AP that has no runnable process can be switched away
   from and back to.
3. Add a placement policy: when a CPU has more than one runnable process and
   another CPU is idle, move one (`p_cpu`, dequeue/enqueue) and IPI the target.
4. Add cross-CPU wakeups for IPC and timer events, so a process bound to CPU 1
   is rescheduled when CPU 0 sends it a message.

This is a deadlock-prone, multi-entry-point change; it gets its own gate (two
CPU-bound user processes each advancing a shared counter) and should land as a
single focused chunk, not folded into the IPI work above.

## M5d design note: the recursive BKL

The BKL is a real ticket lock (`arch-common::spinlock::Spinlock`, always real)
wrapped in a per-CPU recursion depth, so an interrupt taken while this CPU
already holds the lock does not deadlock against itself:

```rust
// one per CPU, in the arch's per-CPU storage
bkl_depth: AtomicU32

pub unsafe fn bkl_enter() {      // caller has interrupts off
    let d = depth();
    if d == 0 { lock(); }
    set_depth(d + 1);
}
pub unsafe fn bkl_exit() {
    let d = depth();
    debug_assert!(d > 0);
    let d = d - 1;
    set_depth(d);
    if d == 0 { unlock(); }
}
// used only by x86 `restore`, which abandons the kernel stack without
// unwinding: drop the whole depth and unlock once
pub unsafe fn bkl_release_all() {
    if depth() != 0 { set_depth(0); unlock(); }
}
```

The lock must be taken with interrupts already off, or a same-CPU IRQ could spin
for a ticket the interrupted acquire has not yet been granted. Every kernel
entry already arrives with interrupts off (x86 interrupt gate / `SFMASK`,
aarch64 masked `DAIF`), so `bkl_enter` is the first call in the C handler.

Placement, per entry point:

- x86 `syscall_handler_c`: enter at the top, exit before the returning
  `syscall_entry` epilogue. The switch path calls `restore`, which does
  `bkl_release_all` instead.
- x86 `timer_isr_entry`/`serial_isr_entry` (naked asm): `call bkl_enter` after the
  GPR pushes and before the C callback; on the kernel-mode return call
  `bkl_exit` at label `1:` before popping; the user-mode path reaches `restore`.
- x86 `sched_ipi_entry` handler (`sched_ipi_c_handler`, which always returns):
  enter/exit inside the Rust function.
- x86 page-fault and #GP C handlers: same enter/exit as the syscall handler; the
  switch path reaches `restore`.
- aarch64 `el1_irq_handler_c`, `el0_svc_handler`, `el0_pf_handler`: enter at the
  top, exit before return. A switch copies the next `p_reg` into the frame and
  still returns, so the tail of each handler is a single release point.
- riscv `trap_handler`: enter after the frame is saved, exit before `sret`; the
  switch writes the frame and returns.

`arch-sim`/`arch-wasm32` stay a no-op (`MAX_CPUS == 1`). riscv keeps the no-op
until SMP-026a gives it a per-hart kernel stack and logical id: its trap entry
uses a single `__boot_stack_top` and `current_cpu_index()` returns 0, so a
per-CPU depth would be shared between harts.

## SMP-026a design note: riscv per-hart identity

Kept as the design record for SMP-026a and SMP-026b, which are implemented.
Before them the trap vector (`trap_asm.rs`) used a single `__boot_stack_top` for
U-mode traps and kept the interrupted t0 in `sscratch`, so an AP taking a U-mode
trap ran on the BSP's kernel stack. The plan the implementation followed:

- Make `sscratch` mean "this hart's kernel-stack top" while in U-mode and `0`
  while in S-mode. Entry: `csrrw t0, sscratch, t0`; `beqz t0` means S-mode (keep
  sp), non-zero is the U-mode top. After the t0 fixup, `csrw sscratch, zero` so a
  nested S-mode trap takes the S-mode branch. On exit, re-arm SPP-conditionally:
  `sscratch = sp + 296` for a U-mode return, `0` otherwise.
- Publish identity by explicit index, not through `current_cpu_index`: add
  `publish_identity(logical, hart, stack_top)` writing `PERCPU[logical].hart_id`
  and `.kernel_stack_top` with a release fence. The BSP calls it for CPU 0 after
  `init_cpulocals`; `ap_main` calls it before `ap_mark_ready` and before SIE, then
  sets `sscratch = 0`.
- `current_cpu_index()` becomes a pure function over the current `sp`: range-check
  `sp` against `PERCPU[*].kernel_stack_top - STACK_SIZE`, falling back to 0. At
  MAX_CPUS = 8 the linear scan is acceptable. Extract it as a pure helper so the
  host suite can test empty/equal/last-byte/two-range/out-of-range cases.
- `switch_to_user` must set `sscratch` to the target's `kernel_stack_top` (it
  bypasses the trap epilogue). `hal::cpu_id()` (reads `mhartid`) stays off the
  identity path.

SMP-026b then adds `bkl_depth` to `PerCpuStorage`, `bkl_enter`/`bkl_exit` in the
HAL, and wraps `trap_handler` (enter first, release on every return; the fatal
`wfi` loops are terminal). One correctness item carries over: the trap asm
enables SIE for U-mode traps before the handler runs, so the BKL must be taken
with interrupts masked (bracket with `irq_save`/`irq_restore` or move the SIE
enable); the S-mode IPI path from `wfi` already has SIE=0.
