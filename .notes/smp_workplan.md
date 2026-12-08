# smp_workplan.md: implementation tracker for `.notes/smp.md`

Status: **Wave 1 in progress.** The design is in `.notes/smp.md`. This file is
the supervisor's tracker: chunk IDs, file ownership, dependencies, acceptance,
and the progress log. An agent owns a chunk's write scope; the supervisor runs
the workspace gate after each wave.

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
| SMP-008 | M2 | BKL entry/exit placement in the generic entry paths | `crates/kernel/src/sched.rs`, `crates/kernel/src/system.rs`, arch entry asm | SMP-007 | queued, moved to M2 with the first real second CPU |
| SMP-009 | M1 | Split clock tick into global (BSP) and per-CPU layers | `crates/kernel/src/clock.rs` | SMP-007 | done |
| SMP-010 | M2 | Idle loop and per-CPU idle proc (generic plus sim) | `crates/kernel/src/sched.rs`, `crates/kernel/src/table.rs`, `crates/arch-sim/src/hal.rs` | SMP-009 | queued, moved to M2 with the first real second CPU |
| SMP-011 | M2 | x86 ACPI MADT parser (pure, host-tested) | `crates/arch-x86_64/src/acpi.rs` (new), `crates/arch-x86_64/src/lib.rs` | SMP-007 | queued |
| SMP-012 | M2 | x86 APIC IPI send, LAPIC timer, x2APIC access | `crates/arch-x86_64/src/apic.rs` | SMP-011 | queued |
| SMP-013 | M2 | x86 per-CPU GDT/TSS/IST/stacks and syscall statics | `crates/arch-x86_64/src/lib.rs`, `crates/arch-x86_64/src/asm.rs`, `crates/arch-x86_64/src/segments.rs` | SMP-012 | queued |
| SMP-014 | M2 | x86 AP trampoline and INIT/SIPI sequence | `crates/arch-x86_64/src/ap_trampoline.rs` (new), `crates/kernel-boot/src/main.rs` | SMP-013 | queued |
| SMP-015 | M3 | riscv DTB CPU enumeration | `crates/arch-common/src/fdt.rs`, `crates/arch-riscv64/src/hal.rs` | SMP-007 | queued |
| SMP-016 | M3 | riscv SBI HSM/IPI, AP entry, per-hart init | `crates/arch-riscv64/src/sbi.rs`, `crates/kernel-boot/src/riscv64.rs`, `crates/arch-riscv64/src/cpulocals.rs` | SMP-015 | queued |
| SMP-017 | M3 | riscv PLIC per-hart contexts and IPI dispatch | `crates/arch-riscv64/src/plic.rs`, `crates/arch-riscv64/src/trap.rs` | SMP-016 | queued |
| SMP-018 | M4 | aarch64 DTB CPU enumeration and PSCI CPU_ON | `crates/arch-common/src/fdt.rs`, `crates/arch-aarch64/src/hal.rs`, `crates/kernel-boot/src/aarch64.rs` | SMP-007 | queued |
| SMP-019 | M4 | aarch64 per-core GICv2, SGI IPI, IAR/EOIR dispatch | `crates/kernel-boot/src/aarch64.rs`, `crates/arch-aarch64/src/exception.rs` | SMP-018 | queued |
| SMP-020 | M5 | SCHED `pick_cpu`, RS CPU hints, `sysconf`, procfs | `crates/servers/src/sched.rs`, `crates/servers/src/rs.rs`, `crates/fs/src/procfs/`, `crates/minix-libc/src/c_sys.rs` | SMP-008 | queued |
| SMP-021 | M6 | `p_stale_tlb` and remote TLB shootdown | `crates/kernel/src/proc.rs`, `crates/kernel/src/pagetable.rs`, arch HALs | SMP-020 | queued |
| SMP-022 | M6 | Allocator locks and cross-CPU stress | `crates/arch-*/src/alloc.rs`, `crates/xtask/src/gate.rs` | SMP-021 | queued |
| SMP-023 | M7 | Remove scaffolding, docs, `KNOWN_ISSUES.md` | `.notes/smp.md`, `.notes/porting_plan.md`, `KNOWN_ISSUES.md` | all | queued |

## Wave 1 acceptance

- The four per-CPU refactors compile and their host tests pass.
- `cargo test --workspace` and `cargo clippy --all-targets -- -D warnings` at the
  supervisor level, after all four land.
- `just check` after wave 1, because the changes touch `arch-*` crates.
- The indexed accessors have identical names and signatures on all four HALs, so
  SMP-006 can use them without arch `cfg`.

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
