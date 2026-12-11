# Known Issues — inventory across x86_64 / RISC-V / AArch64

Open issues are listed first, then the resolved ones under `# Resolved issues`; item numbers are stable across the move, so a `KNOWN_ISSUES N` reference still resolves. Detailed write-ups live in `.notes/` (e.g. `.notes/filemmap.md`). A platform or harness limitation captured in a skill sits in Resolved too, and says so.

Legend: `[all]` affects all arches, `[x86]` / `[riscv]` / `[aarch64]`
are arch-specific, `[env]` is tooling/platform, not kernel.

---

# Open issues

## Cross-arch (`[all]`)

5. **Kernel-mode fault attribution** — `handle_page_fault`
   attributes by `current_proc()`, which is wrong during a
   cross-address-space `virtual_copy` (CR3 owner vs. executor). The exec
   **pre-fault workaround stays** because of this gap, not a resume bug:
   with it disabled, RISC-V's S-mode forwarding fires but the kernel
   attributes the fault to the copier (e.g. VFS) and VM SIGSEGVs it.
   Removing the pre-fault requires fixing attribution first.

   **Decision (2026-08-14): avoid the wrong attribution rather than fix it,
   C-faithfully.** Pre-check page presence on **both** sides of every kernel copy
   and return `EFAULT` instead of fault-forwarding (C MINIX's `virtual_copy`
   pre-checks via `vm_check`). Implemented in `safecopy` (the granter's pages —
   `crates/kernel/src/grants.rs`) and `do_copy_common` (both src and dst —
   `crates/kernel/src/system.rs`), with `EFAULT`-on-missing-page host-tested in
   both directions. Consequences:
   - Under this model the exec **pre-touch/pre-fault is the design, not a
     workaround**, and stays; removing it is off the table until the deferred
     alternative below is taken.
   - The **deferred alternative** is fault-forwarding with (a) dual-endpoint
     attribution — VM resolves by the *owner* (fault-time CR3) and clears/blocks
     the *executor* — and (b) a kernel-mode resume that restores the **fault-time**
     CR3 (today `restore` loads the executor's `p_seg.p_cr3`). It is the riskiest
     kernel change in this area and should land only with a real consumer (lazy
     stack/heap, demand-paged kernel-copy targets).
   - The earlier fault-in machinery stays in place either way, dormant: the
     address-based gate in `handle_page_fault` (forward below `MAX_USER_ADDRESS`
     to VM, kernel-address faults stay fatal), the x86 `swapgs` +
     `save_fault_context` entry and kernel-mode `restore`, and the RISC-V S-mode
     forwarding.

   *Measured 2026-11-09: the exec pre-fault is where a large binary's per-invocation I/O goes, and it
   cannot be narrowed to writable segments.* `coreutils true`, which prints nothing and writes
   nothing, costs 1003 virtio reads of 4 KiB (3.9 MiB) over a boot's 49, because the first text
   fault pre-faults every non-executable file region of the 6 MB multicall (`Fault::for_prefault`).
   Restricting that to writable file regions leaves the read-only ones lazy, and the guest then
   never reaches a shell prompt: the shell's `write(1, "# ", 2)` has VFS copy a rodata literal out
   of its buffer in kernel mode, the pre-check finds the page absent, and the prompt write fails.
   So the pre-fault is load-bearing for every program that passes a string literal to a syscall,
   and dropping it needs either this item's attribution work or a *pre-copy touch*: the copier asks
   VM to make a user source range present before the kernel copies out of it, so VM fills the page
   through the owner's FDIO path instead of faulting in kernel mode. The touch is the smaller of
   the two, and both should be judged by the same trace (`cargo xtask probe read-hist`).

   *Why the pre-copy touch is not small either (found while starting it, 2026-11-09).* A
   synchronous "make this range present" call from VFS cannot work: VM fills a file page by asking
   VFS (`vm/vfs_request.rs::send` → `VMVFSREQ_FDIO`, an `asynsend3`), so a VFS blocked on the touch
   would never answer the FDIO the touch is waiting for. The workable shape is the codebase's own
   async pattern: when a write-from-user copy returns `EFAULT`, VFS sends the touch, suspends the
   caller's write, keeps servicing FDIO in its main loop, and retries the copy when VM reports the
   range present. That is a new VM request with a completion, a suspended-write state in VFS, and
   `Fault::for_prefault` narrowed to writable regions. Its gate is `just test-read-cost-x86`:
   `coreutils seq 1` costs 1079 4 KiB reads today, so a lazy version has to land well below that.

   *Measured 2026-11-16: the pre-fault is a cold-start cost, which lowers the priority of the
   touch.* Two invocations of the same 6 MB binary in one boot cost 1088 4 KiB requests in total:
   the first, `coreutils seq 1`, is 1079 as above, and the second, `coreutils seq 2`, is 9,
   because VM's file cache already holds every page the pre-fault filled. A shell that runs many
   applets of one multicall therefore pays the pre-fault once per binary per boot, not once per
   command, so the async touch would cut that one-time 1079 to roughly 60 rather than cut a
   per-command cost. `just test-read-cost-x86` now types both commands and holds the total under
   1120 (1088 in every run so far), so one trace covers both the cold growth and the warm cache.

   *Checked 2026-11-17: the shape and the ceiling are unchanged.* The gate measures 1087 requests
   of 8 sectors each for the two commands together, against the 1088 recorded above, so the
   pre-fault still costs one zone-sized request per page and the pre-copy touch is still the only
   change that would lower it. The touch remains unattempted, and its gate is this same one.

   *Checked 2026-11-19: the cost grew with the multicall, not with the per-page rule.* Item 62
   added `ls`, `cp`, `mv` and the small unix set, and the same gate now measures 1146 requests
   (one zone-sized request per added page) against a ceiling of 1200. The per-page pre-fault cost
   is unchanged, so the pre-copy touch is still the only change that would lower it.

6. **Kernel-mode fault resume beyond exec** — all three arches' kernel-mode
   resume paths are in-commit and boot-verified, but the lazy coverage is
   exec-only (text fetch + pre-faulted regions). General kernel-mode copies
   into lazy user pages (future lazy stack/heap, general `vircopy`) still
   need the machinery exercised.

   Under the #5 decision, ordinary kernel copies pre-check and return `EFAULT`
   instead of faulting, so these resume paths are dormant rather than load-bearing.

   *Measured on x86_64 (2026-09-22): the path does not merely go
   unexercised, it cannot work as written.* The three-entry `iretq` frame
   `restore` builds for a kernel resume (`RFLAGS`, `0x0008`, `RIP`) was hit
   directly by a `#DB` instrument (item 12): the `iretq` #GPs with the error
   code equal to the CS selector, and the `#GP` entry then re-enters itself
   ~1800 times with the stack descending 0x20 per iteration. Nothing in the
   kernel `iretq`s into a kernel context otherwise — the timer is unmasked
   only inside `restore`'s user window — so `restore`'s `4:` branch is dead
   in practice today and its breakage is invisible; it will have to be fixed
   (or the resume rebuilt the way `#PF` does it) before any of the coverage
   above can be added.

   *Read again 2026-11-17: one save path can produce that resume, and the instrument
   that measured it was not that path.* `save_timer_context` writes the resume CS as
   `0x001B` outright ("the timer ISR only switches from user mode"), so the timer and
   serial ISRs cannot make a kernel resume; only `save_fault_context` can, from a #PF
   taken while the kernel runs. `restore`'s `4:` branch then takes its resume stack from
   `p_reg[168]`, which that function fills from the CPU frame's RSP slot at index 19.
   The fault entry runs on IST1 and its own layout comment documents the SS/RSP slots
   for that delivery, so the slot should hold the interrupted kernel RSP; nothing in the
   tree measures it. The measured #GP came from a `#DB` instrument, and neither context
   saver runs on that vector, so the CS slot was set by hand on a frame saved by another
   path. It shows the branch is unreachable machinery, not that its frame is wrong;
   proving the frame needs a deliberate kernel-mode #PF, which the pre-check design in
   item 5 makes hard to reach on purpose.


29. **A driver cannot call VFS back while VFS waits on it (2026-09-27, settled for sockets,
    open for VND).** MINIX's drivers make privileged *back-calls* into VFS during an ioctl: the
    uds driver moves passed descriptors with `copyfd` (`ioc_uds.c` `send_fds`/`recv_fds`), and
    VND opens its backing file with `copyfd` plus `fstat` (`vnd.c`). MINIX answers those on a
    second VFS thread while the calling thread waits for the driver's ioctl reply. This port's
    VFS is single-threaded and parks in `request::fs_sendrec` (`minix_std::sendrec`), so a
    back-call would sit behind a receive that never comes — a deadlock, not a slow path.

    **Sockets are settled by moving the work to VFS, not by making VFS reentrant.** VFS
    intercepts the two `NWIOSUDSCTRL`/`NWIOGUDSCTRL` ioctls and does the descriptor transfer
    itself (`crates/servers/src/vfs/scm.rs`); the driver's only new duty is answering "which
    socket is your peer" in its ioctl reply, and `NWIOGUDSPEERCRED` is served from the peer's
    recorded owner endpoint. `do_copyfd` stays implemented (`VFS_COPYFD`, root-only) for a
    caller that genuinely has a thread to be answered on, but nothing in the tree uses it yet.
    See `.notes/wayland.md` §5 row 5 and §6.2.

    **VND is still open.** `vnd_copyfd`/`vnd_fstat` (`crates/drivers/src/storage/vnd.rs`) return
    `Err(DriverError::Unsupported)`, so `VNDIOCSET` cannot open a backing file. Either give VFS
    the same treatment (it would have to learn VND's ioctls, as it has learned the socket ones),
    or introduce a mechanism to service a driver's back-call — which needs VFS's per-request
    state saved around the nested call. No consumer needs VND yet, so this is recorded rather
    than resolved. (`crates/servers/src/vfs/scm.rs`, `crates/servers/src/vfs/call.rs::do_copyfd`,
    `crates/drivers/src/storage/vnd.rs`)

    *Checked 2026-11-17: the VND driver is not part of the shipped system.* No driver process or
    boot configuration references `vnd`: it is declared as a module (`crates/drivers/src/storage/mod.rs`)
    and nothing else in the tree mentions it, while every driver that does run has a binary in
    `crates/servers/src/bin` (`virtio_blk`, `uds`, `tty`, ...) and a device node. So `VNDIOCSET`
    and the two `Unsupported` back-calls are unreachable from a guest. That is why the item is
    recorded rather than fixed: a mechanism with no caller cannot be validated, and the shape it
    needs (a second VFS thread, or VFS answering the ioctl itself as it does for the socket ones)
    is a decision for whoever first needs a file-backed block device.

86. **The in-guest clang cannot find its own executable with canonical prefixes (found
    2026-11-22, separated from item 85).** `/proc/self/exe` now exists, but with canonical
    prefixes (the default) clang's driver calls `llvm::sys::fs::getMainExecutable`, and LLVM's
    Unix implementation answers only for hosts it has a branch for: the `/proc/self/exe` read
    sits under `__linux__`, which the `-none-elf` triple does not define, and the `dladdr`
    fallback has no static-executable answer. It therefore returns `""`, the cc1 program name
    comes out empty, and every external compile fails with ENOENT. Measured in the guest with
    `-###`: the cc1 job is `"" -cc1 …`, and `-ccc-install-dir` does not fill
    `ClangExecutable`, so it cannot repair that name either.

    `tools/clang-wrapper.c` therefore passes `-no-canonical-prefixes`, which takes `argv[0]`
    verbatim; with that the toolchain works end to end (`just test-toolchain-x86`). Next: a
    driver built with a minix branch (an `#elif` reading `/proc/self/exe` in
    `llvm/lib/Support/Unix/Path.inc`, keyed on a macro the toolchain build sets), or a
    `realpath(argv[0])` fallback this port satisfies. Until then any other program that
    canonicalizes its own path through LLVM's helper is exposed.
    (`.notes/toolchain_in_os.md`, `tools/clang-wrapper.c`)

89. **A long in-guest compile sequence leaves the next file access hung (found 2026-11-22).** In one boot, the guest compiled all fourteen `llvm-min-tblgen` translation units and linked the binary (`link-ok`, 3,005,376 bytes). The next step, `/tmp/llvm-min-tblgen -print-records`, never returned and consumed the whole scenario budget. The binary is not the cause: its `--version` answers on a fresh boot, and a host-linked binary built from the same sources and archives runs the same probe on a fresh boot. `hangdump` after ten of the compiles showed the compiler child runnable at different instructions (`TypeVisibilityAttr`, `minix_std::fs::close`, `CFGBuilder`) and twice in `RTS_PAGEFAULT`, so it was advancing, not spinning. `memstat` drops 40.6 MiB on the first compile (the file-page cache warming), then about 2.2 MiB per compile; `regions` stays flat at 41 pages / 87. At 512 MiB the sequence thrashed in `TargetFeaturesEmitter.cpp`; 1 GiB reached the thirteenth unit; 2 GiB completes the compiles and the link. The working hypothesis is item 83's residual risk: the cache fills with pages a mapping still references, so a later large file access cannot be admitted. Not fixed. `just test-tblgen-x86` therefore runs the binary in a second boot, and `tools/smoke/tblgen-run.tsv` says so. (`crates/servers/src/vm/cache.rs`, `.notes/toolchain_in_os.md`, `tools/smoke/tblgen-*`)

90. **A Rust program's `_start` never runs C++ static constructors (found 2026-11-24).** A C++
    object file's global initialisers live in `.init_array`. `tools/crt0-<arch>.S` walks that
    array for a C program, but a Rust binary has no `crt0`: `std`'s minix `_start`
    (`rust/library/std/src/sys/pal/minix/mod.rs`) goes straight to `minix_start` and never reads
    it. Every `cl::opt` LLVM registers from such a constructor was therefore missing, and
    `llvm_util::configure_llvm`'s four arguments (`-generate-arange-section`,
    `-mergefunc-use-aliases`, `-preserve-alignment-assumptions-during-inlining`,
    `-import-cold-multiplier`) were rejected with "Unknown command line argument", which exits
    the compiler before a session exists. The `rustc` binary works around it in its own entry
    point (`crates/rustc-minix/src/main.rs`, `run_static_constructors`); the proper home is the
    same walk inside the PAL's `_start`, beside `init_tls`, so any Rust program that links C++
    with constructors works. `tools/minix-user.ld` already defines both bounds.
    (`rust/library/std/src/sys/pal/minix/`, `crates/rustc-minix/src/main.rs`)

91. **lld's parallel link does not finish in-guest (found 2026-11-24).** The same link that
    completes in seconds with `--threads=1` never returns with lld's own default, so the thread
    pool it creates deadlocks. The thread count is 1 (`sysconf(_SC_NPROCESSORS_ONLN)` answers 1,
    `crates/minix-libc/src/c_sys.rs`), so the pool is entered even with a single worker. The
    workaround sits in the target spec rather than in the scenario:
    `rust/compiler/rustc_target/src/spec/base/minix.rs` passes `--threads=1` as `post_link_args`,
    so every in-guest link takes the sequential path. The C++ toolchain links through `clang++`
    (`tools/clang-wrapper.c`) and does not set the flag; this is only proven for the `rustc`
    path. Not fixed: the pool's barrier/condition-variable use has to be compared against
    `minix-libc`'s futex condvar (`crates/minix-libc/src/pthread.rs`).
    (`.notes/toolchain_in_os.md`, `tools/smoke/rustc.tsv`)

---

## RISC-V (`[riscv]`)

79. **A three-stage pipeline loses the middle stage's write, which reports EPIPE (found
    2026-11-20, separated from item 78).**

    ```
    coreutils seq 1 3 > ts
    coreutils cat ts | coreutils tr a b | coreutils wc -l
    ```

    answers `tr: write error: Unknown error 32` (`EPIPE`) instead of `3`, and the same shape
    with the pager in the middle (`coreutils cat mq | coreutils more -n 3 mp | coreutils wc -l`)
    answers `more: Unknown error 32` (5 of 6 runs). A middle stage that streams (`cat`) does not
    lose its write: `cat ts | cat | wc -l` and `cat ts | cat | cat | wc -l` printed `3` in every
    run. So this is a stage that defers its write until it has read everything (`tr`) or until a
    key arrives (`more`), against a downstream `wc` that has already exited, which means `wc`
    saw end of file while the middle stage still held the write end of its input pipe.

    Until item 78 was fixed the same line halted the machine, so this was invisible: the EPIPE
    is what the stage printed on the way to the trap. Now the pipeline completes and the shell
    prompt comes back, which is what makes the lost write the remaining defect. No fixture
    asserts a `tr`-in-the-middle pipeline, which is why the gates never caught it; the `more`
    step in `tools/smoke/coreutils-minix.tsv` redirects its page to a file and counts it with a
    second pipe for this reason.

    *Measured 2026-11-20: the wiring is not the defect, and the failure is not random.* A
    three-stage pipeline run as the first command after a boot prints its answer; the same
    command, run again in that boot, answers EPIPE every time (one boot printed `100` for the
    first, then failed five times in a row, with two working 2-stage pipelines in between). So
    the trigger is state the first pipeline leaves behind, and a warm page cache (item 5
    measured the second exec of the multicall at 9 file requests against 1079 for the first)
    is the leading candidate: warm, the middle stage reaches its write sooner.

    The stage wiring was measured rather than assumed. `pipetest fds <path>`, the mode added to
    the pipe probe for this item, dumps a process's open descriptors; as the *last* stage of the
    failing command it reports fd 0 as an `S_IFIFO` naming the second pipe, fd 1 and fd 2 as the
    console, nothing above fd 3, and a write to fd 0 refused, so it holds the read end of the
    right pipe, alive, after the middle stage was already told the pipe has no reader. The
    shell's own table is clean too: the same dump as a plain command shows 0-2 as the console
    and nothing leaked, both before and after a pipeline.

    *Measured 2026-11-20, second pass: the stage that fails is the last one, and it dies by
    signal.* `w_exitcode` (`crates/servers/src/pm.rs`) packs a signal death as `(0 << 8) | sig`,
    not as `0x80 | sig`, so status 11 is `SIGSEGV` and not an exit code (the shell's comment
    about `0x80 | signo` is stale). An attempt to rebuild the pipeline inside `pipetest` had
    every stage child answer status 11, so those children crashed instead of losing arguments,
    and the earlier note here about an `argc == 1` exec was wrong.

    With the middle stage made a shell builtin (`echo`, which writes one line and never reads),
    the last stage is isolated in the same boot, after one cold pipeline has warmed the
    multicall's pages. Five pipelines in a row, same binary, same wiring:

    ```
    coreutils cat mp | echo Y | coreutils cat      ->  Y
    coreutils cat mp | echo Y | coreutils cat -    ->  nothing
    coreutils cat mp | echo Y | coreutils wc -l    ->  nothing, and `&& echo W-OK` does not run
    coreutils cat mp | echo Y | coreutils head -1  ->  nothing
    coreutils cat mp | echo Y | coreutils cat      ->  Y
    ```

    So the middle stage's write reaches a reader that is there (`cat` prints `Y`), and the
    last stage fails by itself, silently and non-zero. The difference between the first and
    second line is one argument: `cat` with none runs, `cat -` dies. `coreutils echo LAST` and
    `pipetest fds <path>` also survive with arguments, and neither reads standard input, so
    what the last stage does with its own arguments is a different code path (uutils' `cat`
    reads a *file* per operand, and `wc -l`/`head -1` build a `BufReader`) rather than a
    different descriptor. The middle's `EPIPE` in the `sort` case is a consequence: the last
    stage died before the middle got round to writing.

    What is established: the fork, the descriptor-table copy, the `dup2` wiring and the closes
    all leave the last stage holding the right pipe (the `fds` dump says so, in a run where the
    middle was already told the pipe had no reader), and the last stage then dies without a
    message. That is item 63's family (an exec'd process faulting on a page VM does not
    resolve) reaching a *signal* instead of a parked `RTS_PAGEFAULT`, and the pipeline is the
    shape that makes it visible on riscv64.

    What this rules out: the earlier guess below was wrong (the last stage's descriptors are
    correct), VFS's pipe bookkeeping is not where the defect is, and the command line only
    decides which applet's code path runs first. Next: find the fault that kills the last
    stage. The cheapest handle is the kernel's fault path on riscv64 with the guest's gdbstub,
    catching the `SIGSEGV` delivery to the stage and reading `stval`/`sepc`, then comparing the
    page it wanted with what VM has mapped for that process; item 63's resolution (`du`'s
    printer thread and the text-page pre-fault) is the same machinery.
    (`crates/servers/src/vfs/pipe.rs`, `crates/servers/src/vfs/call.rs`,
    `crates/userland/src/bin/pipetest.rs`, `crates/userland/src/shell.rs::run_pipeline`,
    `crates/servers/src/vm/`, `crates/arch-riscv64/src/trap.rs`)

    *The guess this replaces, kept because it is what the next session would otherwise redo:*
    the shell's pipeline setup, or VFS's pipe lifetime. A stage's write reaching a pipe with no
    reader means the reader's descriptor was closed early, so the reader's `stdin` was thought
    to be the wrong pipe end (the first stage's, not the middle stage's), which would make `cat`
    in the middle pass because its write happens before the mix-up can be observed. The fd dump
    above refutes that: the last stage's stdin is the second pipe's read end.

    **Re-checked 2026-12-08: reproduced once, and it is a race.** A full `cargo xtask gate
    coreutils-minix --arch riscv64` stopped at step 26 (`coreutils cat tee.out | coreutils wc
    -l`) with `cat: tee.out: Unknown error 32` and no `2`, so the last stage `wc` was gone
    before it printed; that is this defect, on the `tee` step. The same first 26 steps then ran
    green in seven isolated boots (six plain, one with `-icount shift=7`), as did five 3-line
    pipelines, two 100-line ones, and the isolated last stages (`cat`, `cat -`, `wc -l`, `head
    -1` behind `cat ts | echo Y`), so the after-first-pipeline determinism first measured no
    longer holds. Rebuilding with the `libc::stat` pads removed (item 93's 88-byte layout) did
    not reproduce it either, so the stat overflow is not the (only) trigger. The item stays
    open: the next instrument is the kernel's `PAGE_FAULT_INFO` for the dead stage, read over
    a QEMU monitor while the guest is still at the prompt.

    **Re-checked 2026-12-11: not reproducible on the current tree, and the pipe path is
    correct.** After the scheduler changes of 2026-12-09 to 2026-12-11 (`c59163ec1`, "give
    SCHED full ownership of scheduling", and `b657ac715`, "relink a runnable process on a
    priority change") the shape no longer fails on any arch here. On riscv64, a 16-step
    boot whose steps were `coreutils cat ts | coreutils tr a b | coreutils wc -l`, plus one
    `cat`-in-the-middle control, printed `3` every time, and a 55-step boot repeated the
    3-line form, `cat big | tr a b | wc -l` over 200 lines (so `tr`'s write is split across
    the 4096-byte pipe buffer), and `cat mq | more -n 3 mp | wc -l`, all green. The same
    55-step boot was green on x86_64 and aarch64. On riscv64 a 69-step boot repeated
    `cat big | wc -l`, `cat big | tee tee.out | wc -l` and `cat tee.out | wc -l` (the
    two-stage shape the 2026-12-08 re-check tripped on), all green, and a full
    `cargo xtask gate coreutils-minix --arch riscv64` was green with no `Unknown error 32`
    in the log. `tools/smoke/coreutils-minix.tsv` now carries the `tr`-in-the-middle step
    this item said was missing, so a recurrence is gated even though the defect could not
    be reproduced here to watch that step fail first.

    The pipe path was read again line by line and is not the defect. `do_pipe2` gives both
    ends one vnode and one filp each (`R_BIT` and `W_BIT`); `pm_fork` and `do_dup2`
    increment every inherited or duplicated filp's `filp_count`; `close_fd` clears the fd
    before `close_filp` decrements, and `close_filp` resumes a parked reader only after the
    count reaches zero; `pipe_check` reports EOF only when `find_filp_vp(vp, W_BIT)` is
    null. A reference held by the shell parent, a child that inherited the fd, or a `dup2`
    alias cannot leave another holder uncounted, so the reader cannot see EOF while the
    middle stage holds a write end. That leaves the 2026-12-08 reading as the live
    hypothesis: the last stage terminates before it reads, closing its read end, and the
    middle's next write is EPIPE. The candidate is still item 5's attribution: a user-range
    fault taken during a cross-address-space copy is recorded against `current_proc()` (the
    executor, e.g. VFS or PFS) rather than the CR3 owner, so VM resolves or kills the wrong
    process. The instrument this entry already names, the dead stage's `PAGE_FAULT_INFO`
    over the QEMU monitor or the guest gdbstub at SIGSEGV delivery, is still the next step.

    *Checked 2026-12-11 (is item 5's forward path reachable from this pipeline? no, and its
    victim would not be the last stage).* Every kernel copy that touches a user address in
    `cat ts | tr a b | wc -l` either pre-checks page presence or addresses the running
    process's own space. Pipe and file bytes move as `sys_safecopyfrom`/`sys_safecopyto`
    magic grants (`crates/fs/src/pfs/read.rs::fs_readwrite`) through `grants::safecopy`,
    which walks both the caller's and the magic granter's pages with `vm_check_range` and
    returns `EFAULT_SRC`/`EFAULT_DST`; VFS builds those grants with `cpf_grant_magic`
    (`crates/servers/src/vfs/grant.rs`), which never sets `CPF_TRY`, so the granter-side
    check is not skipped. Path and stat buffers go through `sys_vircopy` and
    `system::do_copy_common`, which pre-checks both endpoints before the CR3 switch even
    when `CP_FLAG_TRY` is set. Message fetches go through `ipc::copy_from_user`, which
    walks each page. Message delivery (`ipc::delivermsg`, `kernel_call_finish`) writes
    into the receiver's space with no walk, but the target is the buffer the receiver
    wrote before blocking: `sys_ipc_sendrec_handler`/`sys_ipc_receive_handler` point
    `p_delivermsg_vir` at that same `msg_ptr`, so the page is present. The copies that do
    lack a pre-check are `read_from_proc`/`write_to_proc`, `kernel_to_proc`, the
    `do_vsafecopy` vector read and `data_copy_from`, whose target is always the caller or
    the current space, plus `do_sigsend_handler`'s frame write and `do_trace_handler`'s
    word moves, which do cross spaces but need a lazy stack/heap this tree does not have
    (the deferred item-5 consumer), and none of those runs in a healthy pipeline.

    Two consequences. First, the forward path is dormant for the copies this pipeline
    performs, as item 5 intends, so item 79's fault-attribution hypothesis is unsupported
    by reachability. Second, even where a kernel copy can fault, the victim is
    `current_proc()`: `handle_page_fault` records the fault under `(*rp).group()` and
    `handle_pagefault_for` (`crates/servers/src/vm/mod.rs`) resolves that endpoint's
    space, so a fault during VFS's copy into a stage's buffer is attributed to VFS, not
    the stage, and cannot explain the last stage dying by itself. The last stage's silent
    status 11 reads instead as a user-mode fault in that stage that VM could not resolve
    (item 63's family), attributed to the right process. Item 5 stays open (its own
    decision needs a reproduced failing consumer) and item 79 stays open without a
    fault-attribution cause.

---

## AArch64 (`[aarch64]`)

No open issues. Item 63, a thread's text-page fault that a spinning user process kept VM
from resolving, is under `# Resolved issues`.

---

## Tooling / environment (`[env]`)

95. **`-display sdl` with `-serial stdio` and the x86 tablet can wedge QEMU's main
   loop during boot.** Measured on Windows with QEMU 11.0.50: 2 of 6 boots stop with
   the guest's last serial line at `  scheduler starting...`, and from then on QMP
   does not answer either (`query-status` times out), so the wedged thing is QEMU's
   main loop, not the guest. The shape is `-display sdl -serial stdio` plus
   `-device virtio-tablet-pci,display=fb0`; in the same session, the same command
   with `-display gtk` booted 6 of 6, with SDL and no tablet 6 of 6, and
   `-nographic` with the tablet 5 of 5. The recipes with that shape are
   `just desktop-x86` (which needs the pointer) and `just run-doom-x86` (which no
   longer has one: doomgeneric starts with `usemouse = 0`). Not attributed yet: the
   SDL mouse grab that `display=fb0` enables and QEMU's stdio chardev on an MSYS pty
   are both in the picture.
   (`Justfile`, `run-doom-x86`, `desktop-x86`)

## x86_64 (`[x86]`)

No open issues. Items 96 and 97, the AP kernel `#GP` under `-smp 2` and the SMP
user-execution stall it masked, are under `# Resolved issues`.

---

# Resolved issues

## Cross-arch (`[all]`)

98. **~~The minixfs builder panics on a full filesystem instead of reporting it~~: FIXED
    (2026-12-11).** `alloc_zone` now refuses a zone at or past `total_blocks` before any caller
    indexes it, so a payload that outgrows the image panics with `minixfs: out of zones - at
    least N zones needed, MINIXFS_BLOCKS is M; raise MINIXFS_BLOCKS` instead of the opaque
    slice-range panic (or `write_zone`'s out-of-bounds assert) that indexing a zone past the
    image produced. `build_minixfs` is split into the env-reading wrapper and a
    `build_minixfs_sized` helper, so `a_payload_bigger_than_the_filesystem_is_refused` builds a
    deliberately tiny 64-block image without touching the process environment; it was red before
    the guard (`zone 64 out of bounds`) and is green after. `cargo test -p boot-image` passes all
    22, and `just build-x86` plus `just build-riscv64-test` (the 8192-block test build) both
    succeed. (`crates/boot-image/src/minixfs.rs`)

7. **~~Server Phase 12/13 stubs~~: procfs is wired and mounted (2026-11-17).** The server is
   boot process 21 (`PROC_FS_PROC_NR`), built as `/sbin/procfs` from
   `crates/servers/src/bin/procfs.rs` and listed in `BOOT_PROCS_ALL`, both lists in
   `boot-image/src/manifest.rs`, the boot suite's process lists and `kernel/tests.rs`'s initramfs
   list. VFS mounts it at `/proc` (`vfs/mount.rs::mount_procfs`) *before* `mount_devman`, because
   boot_test check D pins the last message VFS sends before boot-complete as devman's `/devices`
   lookup. `build_minixfs` makes the `/proc` directory after every inode the layout tests pin, so
   `/devices` stays inode 7 and `/bin/echo` stays inode 8.

   `just test-procfs <arch>` is the gate, on all three arches. `/bin/procfsprobe` opens
   `/proc/hz` and `/proc/uptime`, parses both, stats `/proc`, and asks for a path under it that is
   not there. It is the only client in the tree that opens a path under a user-mounted VTreeFS:
   the server's own unit tests drive `handle_fs_message` directly, so they cannot notice a mount
   that never crossed the VFS boundary.

   The wasm system runs an instance as well (`minix_server_procfs` in `crates/wasm-servers`, slot
   21 in both front ends), because `BOOT_IMAGE` names procfs on every target and VFS mounts it
   unconditionally; without one, VFS's init waits on a peer that never answers. The harness's DS
   test client moved from slot 21 to 24.

   What `/proc` still does not carry is a feature omission, not this wiring defect: `kinfo`,
   `meminfo`, `cpuinfo`, `dmap` and the binary per-pid files each need a source this port does
   not have. `.notes/procfs.md` records what each one needs and why a placeholder is not an
   option; they can land file by file as those sources arrive. `loadavg` left that list on
   2026-11-21: the kernel's load history was already maintained (`crate::glo::LOADINFO`,
   `clock::load_update`) and now answers `GETINFO`'s `GET_LOADINFO`, so
   `procfs_getloadavg` computes C's three averages and `/proc/loadavg` renders them;
   `getloadavg` in the C library reads that file.

8. **~~Threads (THREADS.md open workstreams)~~: the API surface landed; one defect remains
   (2026-11-17).** The entry was stale. `thread_local!` works: the minix std PAL allocates a
   TLS block and installs the thread pointer at start-up and for every spawned thread
   (`rust/library/std/src/sys/pal/minix/mod.rs`, `minix_rt::thread_set_tls`).
   `std::sync::{Mutex, Condvar, RwLock, Once}` are the generic futex implementations over
   `minix_rt::futex_wait`/`futex_wake` (`rust/library/std/src/sys/sync/futex/minix.rs`), and
   `std::thread::spawn` creates a kernel thread (`rust/library/std/src/sys/thread/minix.rs`
   over `SYS_thread_create`). The C-ABI pthread surface is `crates/minix-libc/src/pthread.rs`
   (THREADS.md Slice 3) and `errno` is a thread-local in its TLS block. The kernel model
   (1:1, fork/exec/exit group sweep, and thread-aware IPC receiver matching in
   `kernel::ipc::find_receiver`) was already boot-verified.

   What was really missing was a gate. `/bin/threadtest` and `/bin/forkthread` were both in
   `BOOT_BINS` and built into every image, and no recipe ran them. `just test-threads <arch>`
   now drives both through `tools/smoke/threads.tsv`: four kernel threads that block in PM
   IPC, bump a shared counter and are joined, then a fork from a worker whose child must be a
   copy of that worker rather than of the main thread.

   `test-threads` runs on all three arches in `test-arches` and passes: the aarch64 failure
   that this gate found first is fixed, recorded as item 49.

   Still deferred and unchanged: per-thread sigreturn. Signals are delivered per process, so
   a signal lands on the main thread's frame, which is what every consumer in the tree uses.

35. **~~`epoll` ignores `EPOLLONESHOT`~~: FIXED (2026-11-17).** An `EPOLLONESHOT`
    interest is now disarmed by its own report, as on Linux: it stays in the set
    (`EPOLL_CTL_MOD` re-arms it, `EPOLL_CTL_DEL` removes it) but no wait scans it until
    then. `Interest` carries an `armed` flag that `snapshot` skips, `EPOLL_CTL_ADD` and
    `MOD` arm it, and `write_epoll_events` calls `epoll::after_report` for each event it
    actually writes back, so a report the `maxevents` cap pushed out of the call does not
    disarm. Without the rule a consumer that takes one event and deliberately does not
    drain is woken again by every level-triggered re-scan, forever.

    The rest of the entry is a deliberate limit, not a defect, and stays recorded in
    `.notes/wayland.md` §5 row 23: `EPOLLET` is accepted and served level-triggered (the
    engine keeps no ready list, so a true edge cannot be told from a repeat; a consumer that
    drains to `EAGAIN` sees no difference beyond the extra reports); an instance holds at
    most `MAX_INTERESTS` (64) registrations, answering `ENOSPC` beyond that; a registration
    whose fd the waiter has closed is pruned at the next `epoll_wait` rather than at `close`;
    `EPOLLERR`/`EPOLLHUP`/`EPOLLRDHUP` are not synthesised, matching `poll`; an epoll fd in a
    *`poll`/`select`* watch reads as always-ready; and an instance's interests resolve in the
    *waiter's* fd table. `calloop` (and so smithay) uses level-triggered `EPOLLIN`,
    deregisters before closing, and registers and waits in one process, so none of these
    bites it.

    Gates: `just test-epoll-x86` now requires the oneshot case (report once, a `wait` with
    the counter still nonzero returns 0, `MOD` re-arms and it reports again) and fails
    without the fix ("a disarmed oneshot interest reported again"); two host tests pin
    `snapshot`/`after_report` for a oneshot and a level interest.
    (`crates/servers/src/vfs/epoll.rs`, `crates/servers/src/vfs/select.rs`,
    `crates/userland/src/lib.rs`, `crates/minix-std/src/fs.rs`)

81. **~~Two output-sized Wayland surfaces drop a client~~: FIXED (2026-11-21).** The
    scene composer copied every committed surface into a renderer texture before drawing
    it, so one full-output window cost a pool-sized 3 MiB heap allocation and two cost
    6 MiB in a single frame. The x86 guest has roughly 25 MB free once `fb`'s 128 MB
    `GEM_ARENA` and the image are resident (`.notes/memory_budget.md`), and a two-window
    scene exhausted it: the copies are the only allocation that scales with the number and
    size of surfaces, and at `-m 512M` the same run passed. Nothing was printed when it
    failed, so the mechanism is inferred from that pass and from the fix, which makes 256M
    pass again; what is measured is that the server died. That is why `test-wlfocus-x86`
    and `test-wloverlap-x86` failed while `test-wlx-x86` and `test-wlpointer-x86`, which
    need one full-output surface, passed.

    Two readings in the original entry were wrong, and they are recorded here so the next
    session does not repeat them: `hangdump`'s `rts=0x40` is `RTS_P_STOP`, a signalled
    process, not `RTS_RECEIVING` (0x8); and the server's fds *were* gone, which a
    `connect` after the drop showed as `ECONNREFUSED` (111) on the dead listener.

    Composing now blits each entry straight from its mapped pool, the way the
    single-surface path always did, so a frame allocates nothing (`compose_scene` in
    `crates/servers/src/wlserver.rs`). `just test-wloverlap-x86` and
    `just test-wlfocus-x86` pass at 256M, and `test-wlx-x86` and `test-wlpointer-x86`
    still do. The gate also says what it saw now: `wait_peers` names the step and peer a
    drop happened on, `read_peer` distinguishes end-of-file from a failed read, and
    `connect` reports its errno, all in `crates/userland/src/wlclient.rs`. One more thing
    moved with it: a uds read that cannot move bytes answers `EAGAIN`, which is the
    driver's documented contract, so neither `pump` nor the client treats it as a closed
    connection any more.

1. **~~VM block cache is a stub~~ — FIXED (2026-11-01).** The entry was stale: `do_mapcache` maps the
   cached blocks into the caller, `do_setcache` registers caller-owned pages with their own
   reference, `do_clearcache` drops a device's entries, and `crates/servers/src/vm/cache.rs` is a
   `CACHE_CAPACITY` (4096) LRU table the file-fault path (`start_file_page`) consults before asking
   VFS for a page. What is still true is that `read(2)` does not go through it, because that is the
   filesystem's own cache (item 2).

2. **MFS read-path I/O amplification (fixed in `8e5e397c4`, 2026-08-14; measured again at
   about 1 I/O per zone on 2026-11-09).** Large sequential reads were
   recorded at 3-6x the file's block count. The cause was `DEV_RAM = 0` colliding with the
   root filesystem's device number 0: `lmfs_put_block` sent every block of device 0 to the
   LRU front, so the shared indirect block was evicted between data chunks and re-read for
   each one (`8e5e397c4`, pinned by
   `libminixfs::cache::test_module::test_sequential_read_io_count_stays_near_block_count`). Measured again
   on the x86 guest with QEMU's `virtio_blk_handle_read` trace: every request is 8 sectors
   (4096 bytes, one MFS zone), and reading a 6,189,776-byte file costs 1527 requests beyond
   the reader's own I/O (1511 zones and 16 for metadata), so the read path is about 1.01x.
   Reading the same file through `coreutils wc` costs 2590 requests in total; the same command
   with an option it rejects (the applet starts, prints usage and reads no file data) costs
   1063, and the 1527 difference is the file read. That 1063 is `coreutils`' own exec and
   startup: its 6 MB image is read for the non-executable regions the exec pre-faults eagerly
   (`filemmap.md` §5), which is a per-command cost item 5 owns, not MFS's.
   The two candidate fixes recorded before (read on `PREFETCH`, move `ONE_SHOT` off
   `FULL_DATA_BLOCK`) were reverted correctly: neither was the defect. One measurement note:
   the trace backend perturbs the stdio console badly enough that a traced run must verify
   its command's own output before the counts are believed. (`.notes/filemmap.md` §7)

3. **~~`mmap(fd)` MAP_SHARED semantics~~: FIXED (2026-11-17).** File-backed
   `MAP_SHARED` has set `VR_SHARED` and shared the file-cache frames since the cache
   landed, and `mmapfd shared` checks the child's write in the parent's view. The
   reverse case, a shared *anonymous* mapping, is now implemented too: `do_mmap`
   allocates a `MAP_SHARED|MAP_ANONYMOUS` region's frames at map time (a lazy page
   faulted after the fork would get its own frame), marks it `VR_SHARED|VR_PRESENT`,
   and leaves the existing `VR_SHARED` COW exception to re-enable writability on the
   shared frame. `just test-mmapanon-x86` runs `mmapfd anon-shared`, which touches
   nothing before the fork and requires the child's first store to be visible in the
   parent; it fails on the old lazy path (`parent did not see anon-shared write`).
   The remaining limitation is the file page cache: an evicted `MAP_SHARED` page is
   dropped from the cache while a mapping keeps its frame, and a later mapping of the
   same file page reads the file again, so the shared write is not visible there and
   nothing is written back. That is recorded as item 47.
   (`crates/servers/src/vm/mod.rs`, `crates/userland/src/lib.rs`,
   `tools/smoke/mmapanon.tsv`, `Justfile`)

32. **~~A `read` never blocked in VFS~~: FIXED (2026-11-17).** A pipe read of an empty pipe
    with a writer open, a write that did not fit the buffer, an `eventfd` read on a zero
    counter and a `timerfd` read before its expiry all answered `EAGAIN` instead of waiting,
    because VFS had no way to suspend a request that could not proceed. A pipeline whose
    consumer ran before its producer therefore failed at random.

    The mechanism is C's, without C's worker threads, because this port's VFS is one thread:
    a handler that cannot proceed parks the request in `crates/servers/src/vfs/blocked.rs` and
    returns `SUSPEND`, which the main loop already reads as "do not reply"; whatever makes
    progress resumes the request and sends the answer through `misc::reply_endpoint`. The
    resumers are `pipe::release` (called after a transfer moves the other direction and from
    `close_filp` when an end goes away), `eventfd::resume` (called by `write`) and
    `timerfd::resume` (called by `expire`, so the alarm tick answers a waiting read).
    `free_proc` drops a parked request before it closes the dying process's fds, and
    `EPOLL`/`EAGAIN`-style callers are unaffected: `O_NONBLOCK` still answers at once, which
    is what `select`, `poll` and `epoll` are built on.

    Two defects surfaced while making it work. `close_filp` released the *wrong* direction
    (closing a write end resumed writers rather than readers), which deadlocked the first
    `sleep | cat`; and VFS believed a pipe held `PIPE_BUF_SIZE` = 7168 bytes while
    `crates/fs/src/pfs/consts.rs` gives the buffer 4096, so any write between the two numbers
    failed with `EFBIG` the moment a blocked writer was resumed with the rest of a large
    buffer. They are now the same number, named once in each place.

    Gates: `just test-pipeblock <arch>` runs `/bin/pipetest`, which forks with the other side
    standing still for 200 ms and requires a read of an empty pipe to receive a late write and
    a 20 KB write to push through a 4 KB buffer (it fails without the fix: "a blocking read did
    not wait for its writer"); `eventfdtest` and `timerfdtest` gained the same read cases, and
    three new host tests pin the release direction, the park/discard bookkeeping and the
    readiness rule that treats `SUSPEND` as "not ready".

    Still deliberate, and not reads: a *blocking open* of a named FIFO with no peer answers
    `EAGAIN` (`pipe::pipe_open`), and an `eventfd` write that would overflow the counter
    answers `EAGAIN`; neither is reachable from this port's consumers.

13. **~~Free slots are left not-quite-free~~ — FIXED (2026-11-01).** `Proc::is_empty` tests the
    `SLOT_FREE` bit, the way C's `get_free_proc` does (`RTS_ISSET`), instead of equality with it, so
    a slot an exit left holding `SLOT_FREE|P_STOP` or `SLOT_FREE|NO_ENDPOINT` reads as free. Every
    caller of `is_empty` follows it with an endpoint check, so the bit is the answer they wanted.

15. **~~`write_to_proc`/`read_from_proc` silently ignore their `proc` argument~~ — FIXED
    (2026-11-01).** Both switch CR3 to the target for the copy and restore the caller's
    (2026-09-22), and the part that stayed open is fixed too: `vm_memset`'s only bare `write_bytes`
    is the `KERNEL_ADDRESS_SPACE` arm, where the address really is the kernel's own, and every
    process target goes through `write_to_proc` in 256-byte chunks.

17. **~~The kernel's `brk` handler keeps one global `CURRENT_BRK`~~ — FIXED (2026-11-01).** The
    break is per process (`Proc::p_brk`): `proc_init` starts every slot at the HAL's heap base,
    `fork` inherits it with the rest of the `Proc`, `exec` resets it to the base, and the handler
    reads and writes the caller's own field. Removing the handler was not an option: it is
    reachable, `crates/wasm-procs` calls syscall 36 and the host grows the instance's memory in
    response. New test `test_breaks_are_per_process`.

18. **~~Two physical page allocators are initialised over the same RAM~~ — FIXED (2026-11-01).**
    The x86 boot path no longer hands `kernel::vm::mem_init` the whole `[kernel_end, mem_top)`
    range (and the stale comment claiming kernel call 62 used it is gone;
    `do_vm_paging_handler` allocates from `hal::alloc_phys_contig`). The only remaining user, the
    in-kernel test suite, reserves its pool through the arch allocator first
    (`test_runner::init_vm_allocator`, and the same pattern in `kernel/src/tests.rs`), so the two
    allocators are disjoint on every arch by construction. The test that pinned a fixed pool
    address (`alloc_lower16mb`) now asserts that `PAF_LOWER16MB` follows wherever the pool ended up.

26. **~~`isatty` answers 1 for any of fd 0..2~~ — FIXED (2026-11-01).** `crates/minix-libc`'s
    `isatty` asks the descriptor instead of its number: `fstat` and `S_IFCHR`, with `ENOTTY` for a
    regular file, a pipe, or a descriptor that cannot be `fstat`ed. bash's interactive decision and
    coreutils' piping decisions see the truth now, so a redirected shell is no longer told it is on
    a terminal.

41. **~~`VM_GETPHYS` puts the address and the reply in different fields on each side~~ — FIXED
    (2026-11-01).** One layout for all three sides (`servers/src/vm/mod.rs`'s `do_get_phys`,
    `servers/src/ipc.rs::vm_getphys`, `servers/src/fb.rs`'s scanout path): target at bytes 8..12,
    address at 16..24, and the physical address answered as a `u64` at 8..16, the convention
    `do_mmap` and `do_map_phys` use. The reply is no longer truncated to 32 bits, and an unmapped
    page answers 0, which is also what a failed call answers (frame 0 is never a user page).

4. **~~VFS `do_fstat` never copies the `Stat` back~~ — FIXED.** The stat
   path now works end-to-end: VFS `do_stat`/`do_fstat`/`do_lstat` pass the
   caller's buffer + `size_of::<Stat>()` to `req_stat` (was `null_mut`, 0);
   MFS `fs_stat`/`fs_statvfs` were `no_sys` in the dispatch table and are
   now implemented (stadir.c port) with the stat written through the VFS
   grant; `req_statvfs` created a bogus grant at VFS address 0 and now
   grants the user's buffer like `req_stat`; userland `stat()`/`lstat()`
   were added to minix-std. Verified: host tests (Stat/Statvfs layout pins,
   `build_stat`/`estimate_blocks` mapping, message formats) + x86 boot test.
   `mmapfd`'s `lseek(SEEK_END)` workaround is obsolete but harmless.

9. **Fork-from-worker-thread ambiguity — DONE (2026-08-18).** The forking
   tid now flows through the whole fork protocol (userland `fork()` →
   PM_FORK → VM_FORK → SYS_FORK; new `SYS_thread_self` = 64 returns the
   caller's `p_tid`), so the kernel's `do_fork_handler` copies the exact
   forking thread's frame via `find_thread_by_tid` instead of the
   best-effort scan (which stays only as a fallback). Verified by
   `/bin/forkthread` (fork-from-worker, child inherits the worker's tid)
   on x86.

11. **`EDONTREPLY` and its neighbours disagreed with C in three places — FIXED
    (2026-09).** `sys/sys/errno.h` has `ENOTREADY -201`, `EDEADSRCDST -202`,
    `EDONTREPLY -203`, `ELOCKED -208`, but `arch-common::ipc` had
    `EDONTREPLY -201` (C's `ENOTREADY`), `ELOCKED -202` (C's `EDEADSRCDST`) and an
    `ELOCKWILLBLOCK -203` that C does not define; `minix-std` and
    `servers/rs.rs` repeated the `-201`, and `kernel/src/ipc.rs` returned a
    third, Linux-valued trio (`-73`/`-132`/`-199`). It was latent because
    nothing returned the pseudo-code until the init-complete reply
    (`do_init_ready`) became its first user, and because nothing compared the
    kernel's values — but ported C compares them *by value*
    (`sef_cb_lu_prepare` returning `ENOTREADY` and its caller checking it is the
    standard live-update shape). All four definitions now carry C's values, with
    `test_minix_ipc_error_codes_match_c` pinning them. (`.notes/porting_plan.md`
    finding 20)

10. **~~Userland `mmap(fd)` has no real consumer~~: resolved (2026-11-17), the entry was
    stale.** `wlserver` is a production `mmap(fd)` user and has been since the `wl_shm`
    present path landed: `compose_scene` maps each client's pool memfd by the fd it
    received over the socket (`crates/servers/src/wlserver.rs`), `load_keymap` maps the
    keymap memfd it builds, and the present path maps the fb and dma-buf fds;
    `wserver` maps `/dev/fb` the same way. `mmapfd` is therefore a focused test, not the
    only user. (`.notes/filemmap.md` §6)

12. **A process VM decides to kill was not killed (2026-09-21, FIXED — the multicall wedge).**
    This is what made every multicall tool look broken, and it was two bugs in the same path, each
    of which alone was enough to stop the process from ever dying.

    VM's `sys_kill` called the kernel crate's `cause_sig` **directly**. VM links its own copy of
    the kernel crate, so that wrote `SIGNALED|SIG_PENDING` into VM's private BSS, where nothing
    reads it (`vm_init_boot`'s own comment says the kernel's `Proc` table is unreachable this way).
    A process VM decided to end — the "no region covers this address" branch of
    `handle_pagefault_for` — was instead resumed on the page it had faulted on and re-faulted
    immediately, for good. Measured: 370,708 faults at `0xc00008013` in 25 s, every server idle in
    `RECEIVE`, no process ever dying, and the shell never reaching a prompt (the foreground form of
    every report of this). It now calls SYS_KILL (kernel call 6), the way `clear_pagefault` next to
    it calls VMCTL.

    PM then dropped the signal anyway: `process_ksig`'s catch-all arm delivered only signals that
    PM had *itself* pended (`mp_ksigpending.sigismember`), and a kernel signal for a running
    process is never in that set. C's `process_ksig` hands every signal to `sig_proc` with
    `ksig = TRUE` (`pm/signal.c`, `check_sig(id, signo, TRUE)`) and refuses only "gone" processes.
    Measured with the first bug fixed and this one not: `K: cause_sig p=19 11` fired **174,215**
    times and the child still ran. Fixed to match C (deliver, and skip `IN_USE | EXITING` states).

    With both fixed, the same reproducer gives: one SIGSEGV, the child dies, the shell returns to
    its prompt. `just test-coreutils-wedge` moves from "step 1 never comes back to a prompt" to
    step 2, `0 wedge-big.txt` where `3 wedge-big.txt` is expected — the child now fails visibly
    instead of wedging the machine, which is what makes the next bug findable.

    What the child dies of is a second, unrelated defect and is what remains open: it faults
    dereferencing `0xc00008013` in `clap_builder::parser::matches::matched_arg::MatchedArg::infer_type_id`
    (`rip=0x10b5beb`, `cmpq $0x1,(%rsi)` with `%rsi` the bad value), with an otherwise sane stack
    (`rsp=0xfeff460`) — its own data is corrupted. The same value appears in the earlier
    `sort`/`base64` reports and in item 12's original clap `TypeId` panic, and it is not present
    anywhere in the binary, so it comes from runtime memory (a message-shaped word: its low half
    reads as the child's own endpoint in one run). The VM→VFS request path is *not* the cause:
    with a full trace of both sides, 989/989 requests were delivered and answered; the only
    "unanswered" ones were deferred while VFS was blocked elsewhere and were served later.

    Instruments that settled it, for the next round: `VM: req`/`VFS: work|vmc|rpy`/`VM: rcvd`
    traces on both sides of the async protocol, `K:sd defer|armed` and `K:one goto|stay|
    dswitch|nrskeep` in `try_deliver_senda`/`try_one`, `K: set sendrec dst mtype` and the
    `REPLY_PEND` transitions in `mini_receive`/`mini_send`/`receive_done`, and the kernel's
    `K: fault p=… rip=… rsp=… addr=… err=…` in `handle_page_fault` (a process's own saved frame,
    which `hangdump`'s `rip` cannot give once the process is dying). Gate: `just
    test-coreutils-wedge` (scenario `tools/smoke/coreutils-wedge.tsv`), still red — now on step 2,
    which it names. Deliberately not in `test-arches`, so a known-open issue is not reported as a
    new one.

    **One half of the corruption is identified and fixed (2026-09-22); one is still open.**

    *Fixed — a file page is mapped into the target before VFS has its bytes.* `start_file_page`
    allocates a frame, zeroes it, and maps it into the faulting process **`MAP_USER | MAP_WRITE`**
    so the FDIO safecopy has somewhere to land, then asks VFS for the file's block. The mapping is
    present, user and executable for the whole time the read is in flight. A page fault blocks one
    *thread*, not the process, and every allocation-heavy tool is multi-threaded (`sort` spawns
    reader/merger threads and a `rayon` pool), so another thread of the same process reaches the
    page, takes no fault (it is present), and runs the zeros. Measured on the `sort` reproducer:
    the `G0000` #GP frame is `rip=0x10c605e` — inside `SipHash`'s `c13_rounds` — and a kernel-side
    walk of the faulting RIP at that instant resolved `0x10c6000` to a frame whose first two words
    were zero, with `V: fill va=10c6000 … w0=10c2c148f6314c0d` (the file's real bytes) arriving
    only *after* the dump. Executing `00 00` (`add %al,(%rax)`) with a non-canonical register is a
    #GP, and the same window read as data is a zero word where a pointer belongs — the `clap`
    downcast panic and its relatives. Fixed by mapping that destination **without `MAP_USER`** (the
    FDIO copy is a kernel-mode safecopy through the target's CR3, which does not need the user bit)
    and by having a second thread's fault on a page whose fill is in flight return `Pending`
    (`vfs_request::page_pending`) instead of `Done`, so it stays blocked until the fill lands and
    the completion clears the group. Verified: `just image-x86` green (3 steps, no `K:`/`V:` lines),
    clippy clean, host tests green, riscv64/aarch64 build.

    *FIXED 2026-09-22: the kernel clobbered the process's vector registers (last sub-entry). —
    `seq` dies on a pointer whose bytes are a VMCTL message.* `coreutils seq` — with
    or without arguments, but **not** `--help` — faults reading `0xc00010013`
    (`err=0x4`, no region, so `handle_pagefault_for` SIGSEGVs it) in the same
    `MatchedArg::infer_type_id`, at the same `rip=0x10b5beb` (`cmpq $0x1,(%rsi)`, `%rsi` the bad
    value). The value is `{0x0000000c, <the process's own endpoint>}`, i.e. the *last two fields*
    of the `SYS_VMCTL` message VM sends about that process (`{0x62b = KERNEL_CALL+43, 8 = VM, ep,
    0xc}`), so `clap`'s own structure holds a fragment of a kernel-call message. `--help` working
    while every `ArgMatches` value access fails localises it to the parse result, not to the
    `Command` tree. Not the free path: with a probe on `free_address_space`'s level-0 leaves, the
    child's exec-time teardown frees exactly **one** page with no `PhysBlock`
    (`va=0x3ff00000 fr=0x6035000`); all 527 of its inherited leaves are registered by
    `cow_setup_fork` (`leaf=0x20f reg=0x20f wr=0`), so frames are not being freed out from under
    the parent wholesale. Reproducer and instruments used: `coreutils seq 3` (or `seq 1 3`, or bare
    `seq`) via `FEED_SCENARIO=target/tmp/seq.tsv sh tools/smoke/feed.sh …`, the `K: pf
    addr=… err=… rip=… nr=…` line in `handle_page_fault` (the faulting user RIP is in `p_reg`;
    `hal::read_frame_ip`), and the `V: pf`/`V: fill` region traces in `handle_pagefault_for` /
    `finish_page`. A QEMU-monitor/gdbstub recipe also works and needs no kernel rebuild: break on
    `exception_gpf_entry` (`0x218df0`) or on the user RIP, then read the trap frame off the kernel
    stack — `target/tmp/gpf-probe.py`.

    *Where the message fragment is sitting (2026-09-22).* Stopping on the faulting instruction
    (`target/tmp/seq-probe.py`, a hardware breakpoint on `0x10b5beb`) and reading `%rsi` per hit
    gives the call to `infer_type_id` whose argument is unaligned and unmapped — `%r13`/`%rsi` =
    `0xc00010013`, the same value the kernel fault line names. Searching the child's own memory for
    those 8 bytes finds the **complete** 16-byte record at three places: its stack twice
    (`0xfeffd30` and the `{endpt, cmd}` half at `0xfeff4e8`) and a **freshly zeroed** mmap page
    (`0x10000fba8`, 0x30 bytes of zeros before it). The record is
    `{0x62b = KERNEL_CALL+43 (SYS_VMCTL), 8 = m_source (VM), 0x10013 = endpt (the child), 0xc = 12}`
    — a `VMCTL_CLEAR_PAGEFAULT` kernel call **by VM about this child**, i.e. bytes out of VM's own
    call message. `m_source = 8` is what makes it VM's buffer rather than the child's own: a call the
    child made would name the child there. So a `SYS_VMCTL` message VM built is present in a
    process's stack and in a page that must have been zero when the child mapped it. The layout is
    `sys_vmctl_clear_pagefault`'s buffer byte for byte (`minix-rt/src/lib.rs`: `msg[8..12] = who`,
    `msg[12..16] = 12`), with the kernel's own call header `{KERNEL_CALL+43, src}` in front of it —
    written by `sys_kernel_call_handler` into `kbuf` and echoed back to the caller by
    `kernel_call_finish`, which is why the header travels with the reply.

    *The three instruments that came up empty (2026-09-22).* Each was built to test one structural
    way VM's buffer could reach another process, and each was validated before its silence was
    believed:

    * **Frame reuse at allocation** (`K: REUSE-alloc` after the `VM_PAGING_ALLOC` zeroing, plus
      `REUSE-execstack`/`REUSE-execbrk` after the two `alloc_phys_contig` sites in
      `exec_elf_for_target`): no frame handed to a process is still mapped in VM's own stack or
      heap. Validated by a one-shot baseline that walks VM's ranges and resolves 256 VAs in each
      (`range=1 cr3=0xff26000 n=0x100 first=0x299b000` for the stack), so a "no reuse" answer means
      something.
    * **Stack aliasing** (`K: ALIAS-stack`, run at each exec): no live process's stack shares a frame
      with VM's stack. This is the one an alloc-time check *cannot* see, because a forked process
      inherits its parent's stack frames as COW mappings rather than allocations.
    * **A misdirected kcall reply** (`K: kcf-mismatch` in `kernel_call_finish`, which writes to
      `p_delivermsg_vir` with a raw store and no root check): it never ran with a root other than
      the caller's. Note `kernel_call_resume` is the path that would break that "always the caller's
      root" property, since it runs in the resumer's context for a suspended caller.

    Two more holes of the same shape were then added and are *also* empty (2026-09-22):
    `delivermsg`'s no-switch branch (`K: dm-noswitch`, taken only when the target's `p_cr3` is 0) and
    `virtual_copy`'s boot-root fallback for a *user* process (`K: vcopy-dst-boot`/`vcopy-src-boot`) —
    all three fire zero times across the reproducer. Worth keeping in mind for any future work here:
    `copy_from_user` already does the write side correctly by walking the *target's* tables and going
    through the identity map, and there is no `copy_to_user` at all — so `read_from_proc`'s switch
    (item 15) could equally be expressed that way.

    That leaves the writer unidentified after five candidates ruled out by measurement (frame reuse,
    stack aliasing, `kernel_call_finish`'s root, and the two above), and the next step is not another
    hypothesis but a watchpoint: the record's second sighting is in a *freshly zeroed* mmap page, so a
    write watchpoint on the bytes it occupies should catch the store itself. `target/tmp/seq-probe.py`
    is already the right harness (hardware breakpoints over the gdbstub, no kernel rebuild); it needs
    the mmap VA from a run in the same build and a `Z2,<addr>,16` instead of the RIP breakpoint.

    *The watchpoint was run, and the pages turned out to be private (2026-09-22).* `target/tmp/wp3-seq.py`
    armed `Z2` write watchpoints on both halves of the record's mmap VA and of the stack sites and
    typed the reproducer. No store to the mmap window ever fired, and the stack windows collected only
    ordinary per-process stack churn — but the run ended while boot-time `coreutils` tools were still
    starting, so `seq` had not run yet and the silence is inconclusive rather than negative.

    What *is* decisive is a page-table comparison at the crash (`target/tmp/ptw5-seq.py`: read VM's
    root out of the **kernel's** `PROC_TABLE_ALIGNED` — `0x237680`, `size_of::<Proc>() = 0x370` —
    since VA == PA for RAM in every root, so both roots can be walked at one stop). The child's stack
    page `0x0feff000` resolves to a **private** frame `0x6132000` and VM's own stack page at that same
    VA to a **different** private frame `0x2a99000`; the child's mmap page `0x10000f000` resolves to
    frame `0x65cc000` while VM maps that VA as a supervisor huge physmap page. So the bytes were not
    aliased into the child — something *wrote* VM's message buffer into pages the child owns, and the
    `rsp+0x88` slot clap loaded `%rsi` from (`0x0feff4e8`) is one of those writes.

    The size is the sharpest clue: the mmap page holds the record followed by **40 zeros**, and the
    child's own `{ptr,len}` pair survives at offset `0x38` — exactly the shape and exactly the length
    (56 = `size_of::<Message>()`) of `kernel_call_finish`'s reply copy of a `[u8;64]` `SYS_VMCTL`
    buffer, landing in a page the child had otherwise not written. Adding the `delivermsg`-shaped root
    guard to `kernel_call_finish` (it now switches to the caller's CR3 for the copy and restores,
    `crates/kernel/src/system.rs`) leaves `just test-coreutils-wedge` red on step 2, so the reply's
    root is still not the mismatch — consistent with the `K: kcf-mismatch` result above. Two
    neighbouring candidates were also dismissed by inspection: `vm_memset`'s non-seam path (item 15)
    still ignores `proc`, but nothing in the tree calls `SYS_MEMSET`/`SYS_SAFEMEMSET`, so it is
    unreachable today; and both `exec_elf_for_target`'s stack/brk setup and VM's demand-paging path
    now zero the frames they hand out (the former with a comment naming this very symptom). So the
    next instrument is on the *destination* side of the reply write: log when `vir`'s frame, resolved
    in the *caller's* tables, differs from the frame the loaded root maps for `vir`, and when a
    `Message`-sized store lands anywhere the caller does not own.

    *The mmap sighting is the child's own rehash, and the stack frame was never remapped (2026-09-22).*
    Watching the **quiet** sites — the mmap record slot and the identity aliases of the frames — rather
    than the stack VAs (every process's startup touches those, which cost 83 stops of boot churn and
    kept `seq` from ever running) caught the writer of the mmap copy outright: `Z2` on `0x10000fba8`
    fired with `rip=0x122154d`, inside `hashbrown::raw::RawTable::reserve_rehash`, **with the child's own
    CR3**. So that page's record is the child *relocating an already-corrupt element* into a fresh
    table — a consequence, not the cause. The cause's site is the stack slot `rsp+0x88` (`0x0feff4e8`),
    which is where clap loaded `%rsi` from. Two `memset` watchpoint hits on the identity aliases
    (`0x61324e8`, `0x613fd20`, `cr3=0x101000` = boot CR3) are `exec_elf_for_target`'s stack zeroing, and
    a crash-time walk resolves `0x0feff4e8` to frame `0x6132000` — the same frame that zeroing covered —
    so the page was not remapped: the bytes were **stored into the child's own zeroed frame** and the
    child then propagates them (onto its stack, into a rehashed table). Practical notes for the next
    attempt: watch the identity aliases or the mmap slot (quiet), keep a breakpoint on `0x10b5beb` as a
    wake-up because the corruption can appear with no watched store, and do not query the monitor on
    every stop. One unresolved oddity: scanning `PROC_TABLE_ALIGNED + 0x100` over slots 0..29 finds
    VM's own CR3 at index 13 but **no** entry holding the child's `0xfc26000`, so the kernel's
    authoritative CR3 for a user process is not at that offset of a `5 + slot` entry the way a boot
    slot's is.

    *No hand-out leaves a page unzeroed, so the record is a written value, not a stale frame
    (2026-09-22).* The instrument proposed for this — trap any page that reaches a process non-zero —
    turned out to have nothing to catch, and that is a real result: `VM_PAGING_ALLOC`
    (`do_vm_paging_handler`) zeroes every allocated page through the identity map, with a comment
    naming this very symptom; `exec_elf_for_target` zeroes the stack and the pre-mapped brk window
    explicitly; the demand-paging path zero-fills its page through a scratch mapping before mapping
    it in; and `do_brk`'s heap-growth path draws from `vm_alloc_pages`, i.e. from that zeroing ALLOC.
    So every path that hands a page to a process clears it, and the record must instead be **stored
    into the child's already-owned frame**. Together with the rehash catch, that says the corrupt value
    travels inside the child's own data from a point before clap reads it, and the origin to look for
    next is a byte copy into the child through its own address space (a `vircopy`-shaped write from
    VM's buffer) or the child's exec-time `argv`/frame content — not a frame the allocator recycled.

    *The `vircopy` candidate was then trapped and came up empty (2026-09-22).* A temporary probe in
    `virtual_copy`'s bounce loop scanned each chunk's *source* bytes for the full `SYS_VMCTL` call
    header (`2b 06 00 00 08 00 00 00`) and printed `K: vcopy-kcall src=… dst=… len=…` when it appeared:
    **zero hits** across the wedge scenario, so no cross-address-space kernel copy carries VM's message
    buffer into a process. The probe was verifiably live rather than dead — with the filter loosened to
    the bare 4-byte call magic it fired six times, all page-sized (`len=0x1000`) fills of the read path
    (`src=<stack VA> → VFS`, then `VFS → slot 19`), none carrying VM's endpoint as the word after the
    magic. That leaves the two candidates above narrowed to one: a copy that does not go through
    `virtual_copy` at all (`delivermsg`'s 64-byte delivery, or the 56-byte `kernel_call_finish` reply,
    whose length matches the `Message`-sized window seen in the child's page), or the stale frame
    content of a page already handed to the child from one of those two paths.

    *Both remaining message writes were then trapped and are empty too (2026-09-22).* Temporary probes
    scanned the staged message in `delivermsg` (`p_delivermsg[..56]`) and the reply in
    `kernel_call_finish` (`msg[..56]`) for the same `2b 06 00 00 08 00 00 00` header. `delivermsg`
    never delivers one (0 hits): no message handed to any process carries a kcall buffer. And
    `kernel_call_finish` never writes one to a caller other than endpoint 8 nor with a CR3 that differs
    from the caller's (0 hits under exactly that filter) — so every `SYS_VMCTL` reply in the run went
    back to VM itself, in VM's own root, which also re-confirms `K: kcf-mismatch` from the other side.
    With that, **every** writer of a `Message`-shaped buffer into a user address has now been trapped
    and come up empty, and so has every path that could hand a process a stale frame.

    *The endpoint reading is confirmed, from the kernel's own dump (2026-09-22).* The caveat that the
    `src=8` / `who=0x10013` attribution was inherited from an earlier session is now closed: the shell
    builtin `hangdump` (`SYS_HANG_DUMP`, one `ep=`/`rip=` line per live slot) shows this build's map —
    boot processes are slots `0x00..0x12` with the endpoint *equal to* the slot (`vm ep=00000008` among
    them), and a forked child is `init*F ep=00008013`: slot 19, generation `0x80`. The crashed child's
    `who=0x10013` is that same slot 19 with generation `0x100`, and `src=8` is VM. So the record really
    is **VM's** `sys_vmctl_clear_pagefault` buffer naming the child, and it really is sitting in the
    child's own zeroed, private pages. (Reproducer: `target/tmp/ep.tsv` — `coreutils seq 5 &` then
    `hangdump`, so a coreutils child exists in the table when the dump runs; the same dump also shows
    that backgrounded child PAGEFAULT-blocked at its ELF entry, `rip=0x1000000 rts=0x400`,
    KNOWN_ISSUES 14.)

    *What is left, given every trap is empty (2026-09-22).* With the endpoint reading confirmed, the
    facts stand as: VM's `sys_vmctl_clear_pagefault` buffer appears in the child's own private,
    zeroed-at-exec stack frame (at `rsp+0x88`, the slot clap loads `%rsi` from) and in a fresh mmap
    page — and the mmap one is the child's own `hashbrown` rehash relocating an already-corrupt
    element, so the child had the bytes in its data first. No kernel copy of a `Message` into a
    process's address (`virtual_copy`, `delivermsg`, `kernel_call_finish`) and no stale-frame hand-out
    exists, and nothing wrote the child's frames through their identity aliases except the exec-time
    zeroing. That points at the one writer family not yet trapped: the **grant/safecopy** path
    (`SYS_SAFECOPYTO`/`SYS_SAFEMEMSET`-shaped, i.e. `write_to_proc` and `grants.rs`), whose *source* is
    a server's buffer and whose destination is a user buffer named by a grant — exactly the shape that
    would put a server's stale message bytes at the front of a process's fresh buffer, and the one
    place a 56-byte `Message`-shaped window can still arrive from outside the child. A second, broader
    thing to audit while there: `exec_create_root` copies "the identity map with **user access** in the
    low window", so a new process can reach low physical memory (including other processes' frames) at
    VA == PA — a channel no kernel-mediated copy needs to be involved in, and worth measuring on its
    own.

    *The grant/safecopy family came up empty too, and the harness was racing the shell (2026-09-22).*
    `grants.rs::safecopy` has two bare on-x86 copies that `virtual_copy`'s trap could not see: the
    `CPF_TRY` path's direct `copy_nonoverlapping(src_addr, dst_addr, bytes)` (no root handling at all)
    and the direct copy it falls back to when `virtual_copy` returns non-zero. Both were trapped — the
    TRY path by reading its source through `read_from_proc` (which switches roots) and scanning it for
    the same `2b 06 00 00 08 00 00 00` header, the fallback by printing unconditionally, since on x86
    reaching it at all would be news. Result: **0 hits**, and the fallback never ran, so that family is
    closed as well.

    The more useful outcome is a harness bug this exposed. `tools/smoke/feed.sh` says it in its own
    comment — "input written to the console before the shell is reading it is *dropped*, not buffered"
    — and every probe here that typed straight into QEMU's stdin after matching the prompt was racing
    it. That is why those runs were full of boot churn and never reached the crash: their commands were
    being dropped, so the guest sat at the prompt while the watchpoints stayed armed. A watcher that
    arms on *proof* the shell is live (`/bin/echo ARMx` and wait for the echo, retrying, or better still
    let `feed.sh` drive the input and arm on its own echo line) is already written and ready to run:
    `target/tmp/wp11-watch.py` with `target/tmp/wp11.tsv`
    (`FEED_SCENARIO=target/tmp/wp11.tsv sh tools/smoke/feed.sh …` with `-gdb`/`-monitor` added to the
    QEMU command, the watcher armed from the same log). That is the run that should finally catch the
    store into the child's own stack slot, which is the one write no trap has covered.

    *The coordinated watcher works, and saw no store (2026-09-22).* With `feed.sh` driving the input and
    the watcher keyed off its `ARM` answer (`target/tmp/wp11.tsv`, `target/tmp/wp11-watch.py`), the
    three things that had been defeating this attempt are fixed and measured: a gdbstub client that
    connects **leaves the vCPU stopped**, so the watcher must `c` before waiting (otherwise the guest
    never boots and the feeder never gets a shell — the log showed only SeaBIOS output); the serial
    console emits `\r`, so a `^ARM$` match has to allow it; and arming right after the shell *answers* a
    command is what avoids the boot churn. In that run the watchpoints armed cleanly
    (`Z2 0xfeff4e8 -> OK`, `Z2 0xfeffd20 -> OK`) just before the feeder sent `coreutils seq 3`, and then
    **no stop packet arrived at either slot** while the child ran and died — the socket was reset when
    the feeder finished. So the bytes clap reads at `rsp+0x88` were not stored there at run time by
    anyone the watch could see. That leaves the frame's *origin*: if the memset verified earlier
    (frame `0x6132000`, `cr3=0x101000`) was the **shell's** stack and not the child's, then the child's
    stack page is a different frame that was never zeroed and inherited its content across the
    fork/exec transition. The instrument for that is one line: print the *endpoint of the process whose
    stack is being zeroed* alongside the frame address in `exec_elf_for_target`, plus the same for the
    brk window, so the frame the child ends up using can be matched against the frame that was
    cleared.

    *That instrument answers the ownership question (2026-09-22).* Run with the coordinated feeder, it
    printed one line per exec naming the process whose frames are being zeroed: `K: execmap stack
    ep=0000000a frame=000003e25000 pages=0x100` and `brk ep=0000000a frame=000005f29000` for `init`,
    then `stack ep=00008013 frame=000006034000` and `brk ep=00008013 frame=000006134000` for the
    **forked child**, in the same run. So the child's own stack and brk really are the frames being
    cleared: the memset verified by watchpoint earlier belongs to the process whose stack it is, not to
    an unrelated one, and "the child inherited an unzeroed stack" is closed. The store that puts the
    record into that cleared stack is still the unexplained step, and this run could not observe it
    because the watcher's `\x03` interrupt (sent to arm the watchpoints) appears to leave the gdbstub
    unable to take a subsequent RIP breakpoint — the `Z1` was accepted, the guest ran, and no stop ever
    arrived. The next attempt should arm while the CPU is still in its initial stopped state (accepting
    boot churn and filtering stops by reading the site) rather than interrupting a running guest.

    *The stack sighting is a register spill, not a write from anywhere (2026-09-22).* Armed from
    connect (no interrupt, `feed.sh` driving the input), the watchpoint on `0x0feff4e8` fired at
    `rip=0x10b5be4` with `rsp=0xfeff4e8` itself — and disassembling `infer_type_id` shows that RIP is
    the prologue's `pushq %r12`, so the store that was caught is the preceding `pushq %r13`: the
    "record" at that slot is simply `infer_type_id` saving `%r13 = 0xc00010013`, the bad value already
    in a register on entry. The two stack sightings are therefore *consequences* (saved registers),
    and the faulting `cmpq $0x1,(%rsi)` is taking `%rsi` = the same value passed in as `&MatchedArg`.
    Following it back one frame: `ArgMatches::get_many::<String>` at `0x1209a92` calls
    `flat_map::FlatMap::get`, which returns that pointer in `%rax`; `0x1209a9c`-`0x1209aa7` put it in
    `%r13`/`%rsi` and call `verify_arg_t`. So **clap's `FlatMap` storage holds the message bytes where
    a `MatchedArg` pointer belongs**, which is exactly what the mmap sighting showed the hashbrown
    rehash relocating. The chase is now narrow and well-posed: watch the *FlatMap storage* for the
    write that puts `{0x10013, 0xc}` there (address from `FlatMap::get`'s disassembly plus the crash
    registers, armed before the child's clap runs). And because every kernel copy path is now trapped
    empty, the one channel by which another process's bytes become *readable* by the child without a
    copy is item 16 (the user-accessible low identity window) — which is why it is filed separately
    and should be measured next.

    *The writer is the child's own code, relaying bytes that are already in its frame (2026-09-22).*
    Three instruments settle the shape of the remaining step; run them with the guest driven directly
    from Python (`target/tmp/wp-drive.py`), because `feed.sh`'s pipeline intermittently dies on this
    host (`couldn't create signal pipe, Win32 error 5`) and takes QEMU down with it, which resets the
    gdbstub mid-run.

    * The same VA in two processes' stacks is not the same memory. At the crash, the child's page for
      `0x0feff000` is one frame and VM's is another, and scanning **every** live process's root for
      **every** 4 KiB of `0x0fe00000..0x0ff00000` finds no root in which that frame is mapped at all.
      So the record did not arrive by another process writing "the same address": the child's stack
      page is private, and nothing else can reach it.
    * The child makes no kernel call. A probe gated on `call_nr == 43` (SYS_VMCTL) and `p_nr >= 18`
      printed nothing across three runs, and a probe of the whole kcall path gated on
      `p_endpoint >= 0x1000` printed nothing either — so the `{KERNEL_CALL+43, 8, ep, 12}` header was
      not produced by the child. `kernel_call_finish` is also cleared for good: with a probe printing
      whenever the loaded root differed from the caller's, no mismatch ever occurred, so every reply
      copy lands in the caller's own space.
    * The child has no second thread (`p_t_next` is self), so no thread-stack collision.
    * A write watchpoint on the slot the fault reads (`0x0feffd28`) catches **the child's own code**:
      `uu_seq::uumain` (and the same instruction in `uu_unexpand::uumain`, which does not crash) does
      a 56-byte struct move, and the slot it writes is that struct's `+0x18` field. Disassembling it
      shows the source of the value is a *stack slot in the same frame* (`0xfeff870`), i.e. the record
      is already in the child's frame before this copy and the copy only relays it. The struct is 56
      bytes with a `Vec`-shaped triple at `+0` and another at `+0x18` — `ArgMatches` is
      `FlatMap`(48) + `Option<Box<_>>`(8) = 56, and its `values` `Vec`'s ptr/cap are exactly the two
      quadwords the record occupies.

    What remains is a single write into the child's private frame, somewhere between its exec (where
    the frame is measured zero, including the two slots above) and the first clap access, whose writer
    the slot watchpoint did not catch — the suspects are a store QEMU's virtual watchpoint does not
    report as a store at that address, or a kernel copy that reads the target's address space without
    the kernel having this process's root loaded. Instrument to try next: watch the *source* slot in
    the child's frame (`0xfeff870`) rather than the clap field, read the slot's bytes **and the live
    CR3** on every hit (a hit can otherwise be a different process's frame at the same VA, read under
    the wrong root), and report the hit only when the bytes at that moment are the record.

    *Every channel that could write it has now been measured empty (2026-09-22).* The write lands
    after exec and no candidate path carries it:

    * **Zero at exec.** Reading the two slots back through the new root inside `exec_elf_for_target`,
      immediately after the frame is built, gives `d870=0 dd28=0` — so the bytes arrive *after* exec,
      and "the exec frame build wrote them" is closed.
    * **No alias.** At the fault, the child's root has its stack frame mapped at **no other VA** in
      `0x01000000..0x02000000`, `0x0fe00000..0x0ff00000` or the first 16 MiB above the mmap base, and
      no other live process's root maps that frame anywhere in the stack window (both scans print
      nothing). So no address in any space reaches the child's frame except the child's own stack VA.
    * **No physical-destination copy.** `virtual_copy` with `dst_proc < 0` — which writes `dst_addr`
      as a *physical* address, since it resolves to the identity map — does happen and is hot (VM and
      rs, 0x50 bytes at a time, to `0x38a730`), but never near the frame. `write_to_proc` is never
      called with an address below 256 MiB.
    * **No delivery.** `delivermsg` for the child targets `0x0fefbc00`, `0x0feffbe0`, `0x0feffe40`,
      `0x0feffe60`, `0x0feffe90` and carries clean `{m_source=8, m_type=0, ...}` replies; reading the
      two slots back straight after every one of those deliveries finds no record there.

    So the record's arrival is invisible to (a) a virtual watchpoint on either slot, (b) a scan of
    every root for the frame, (c) the physical-destination and low-address copy paths, and (d) the
    exec frame build. Arming the watchpoints *late* is the way to test the remaining suspicion — a
    store through the identity map, whose virtual address (`frame + 0x870`) is a *different* VA from
    the stack slot — but two attempts failed for a harness reason worth recording: watching a stack VA
    from boot stops every process on every stack access and the guest then never reaches clap inside
    the run; and a `Z1` at the user entry VA `0x1000000` aliases the kernel's identity mapping of the
    same address (16 MiB is inside RAM) and fired 2 698 364 times before the shell prompt. A late arm
    needs a stop trigger whose VA is **not** also a low physical address — anything above 256 MiB that
    user code executes from, which the child's `0x01000000` text is not.

    *The identity channel is closed too, and with it every write path (2026-09-22).* Arming `Z2` on
    the frame's **own identity address** (`frame + 0x870` for the record's start, `frame + 0xd28` for
    the clap field) costs nothing to run — user code never touches a supervisor-only low VA — so it
    can stay armed for the whole boot. In a run in which the corruption demonstrably happened (the
    child died silently: the console shows the command and then the prompt, with no output), those two
    watchpoints fired **zero** times. This is the last channel: on x86_64 physical memory is reached
    through the identity map and nothing else — `kern_map_physical`, the only other route, has no
    callers, and `KERNBASE` is the kernel's link address rather than a physmap. The child's root also
    maps its frame at no other VA across text (16 MiB), the stack, the **brk heap** (`user_heap_base
    = 0x3fe00000` + 2 MiB, the range earlier scans missed) and the first 16 MiB above the mmap base.

    Two instrument traps this round cost runs, both recorded in the `bare-metal-debug` skill: the
    stack frame the allocator hands the child **shifts by a page between builds** (`0x6132000`,
    `0x6133000`, `0x6134000` in consecutive builds), so identity slots must be read from the same
    build's exec line rather than carried over; and `proc.stdout.read(65536)` on a Windows pipe
    blocks until the buffer is full, which reads as an empty guest log and a guest that "never
    booted" (use `os.read(fd, 65536)`).

    **What is left, stated as the contradiction it is.** The child's own code is caught *moving* the
    record (`0x103200b`/`0x1003ff2`, in `uu_seq` and `uu_unexpand`, CR3 = the child's) out of the
    slot `0xfeff870` of its own frame — yet no write *into* that slot is observable: not by a `Z2` on
    that VA (armed from connect in the run that caught the move), not by a `Z2` on the frame's
    identity address, not by any of the scans above. The value's arrival is therefore the one thing
    left to explain, and the instruments that can see it are the ones not yet tried: a QEMU TCG
    plugin or `-d`-style write trace (watchpoints are per-VA and cannot observe a write whose VA is
    unknown), or trapping the *exec* path's own writes into the frame (the argv/envp string area) by
    reading the frame back at each step of `exec_elf_for_target` rather than only at the end.

    *The "stale or uninitialized field" reading, tested (2026-09-22).* If the child's `ArgMatches`
    field is never initialized, the bytes it reads must be stale from *somewhere* — most plausibly
    its own earlier use of the same stack address (a message buffer in a popped frame). A probe that
    scans the child's **whole 1 MiB stack** for the record's bytes at *every* user fault answers it:
    the pattern is present **nowhere** in the stack at any fault before the crash, and at the crash
    (faulting `0xc00008013`) it is present only at the slot the child reads, `0xfeffd28`. So the value
    is not sitting in the child's stack earlier in its life: if the field is uninitialized, its stale
    bytes come from a **register** or from outside the stack (heap, a global, or a message payload).
    Two things this also settles: the child's `p_endpoint` really is `0x8013` (so "a child's kernel
    call stamped as VM's" is dead — such a call would stamp `0x8013` and the endpoint-gated probes
    would have caught it), and `2b 06 00 00` is **not a safe signature** — it matches any value whose
    low half is `0x62b`, which a legitimate small integer at that slot produces; the full 8 bytes
    (`2b 06 00 00 08 00 00 00`) or the `{ep, 12}` pair must be used.

    **Method for the next attempt: taint the copy one hop per run.** The destination is a
    build-independent *VA* (`0xfeffd28`) and a `Z2` there catches the store; the store's source is a
    stack slot in the child's own frame, whose address can be read off *that build's* disassembly of
    the reported RIP. Arm a watchpoint on that address, repeat, and the chain walks back one copy at
    a time until a write has no source in the child's frame. This is worth doing precisely because my
    earlier source watchpoint never fired: the frame shifts by a page between builds, so a
    *guessed* source address (`0xfeff870`, derived from one build's disassembly) is the likely reason,
    not the absence of a write. Caveat for that sampling: once the child's text is paged in there can
    be no faults at all until the crash, so "read it at the next fault" has very coarse granularity
    late in the run — a write watchpoint is the only instrument there.

    *Hop 1 of the taint walk, attempted (2026-09-22) — and why it did not land.* The destination VA
    (`0xfeffd28`) is build-independent, but it is **hot**: VM's own call buffer lives at that same VA
    and is written on every kernel call, so watching it from connect costs ~6 200 stops and the child
    never reaches its exec inside a 300 s run. Arming it *late* needs a stop, and the natural trigger —
    the child's first heap write — is not process-specific either: `user_heap_base()` (`0x3fe00000`)
    and the mmap base (`0x100000000`) are the **same VA in every process**, so the first hit is the
    shell's heap during boot and the arm happens before the child exists. The fix is in hand (keep the
    cold watchpoint armed, read the live CR3 at each of its few hits, and arm the destination only when
    that CR3 is one the exec probe has reported for a forked endpoint) and was being tested when the
    run stalled: the guest's log ended **mid-echo** with only 10 stops, which is a harness failure —
    QEMU blocked on a console pipe a died-silently reader thread had stopped draining — not a guest
    state. So the taint walk's first store is still uncaptured. Next: make the reader observable (and
    its death fatal to the run), re-run the CR3-gated arm, read the store's source operand off that
    build's disassembly of the reported RIP, and repeat — one hop per run.

    *Re-run with the reader hardened (2026-09-22): the stall is the guest, and the watchpoints cause it.*
    With the reader made honest (thread-safe, its death fatal, progress logged every 20 s) the same
    script no longer blames the harness: it reports 10 stops, a console frozen at 2 946 bytes, and a CPU
    that is *not* stopped — i.e. the guest itself stops making progress, with the shell having echoed
    the command and neither the shell's nor the child's exec line ever printed (`K: exroot` appears
    once, for `init`). In the uninstrumented build the same command execs and dies every time. So the
    two cold-slot watchpoints perturb fork/exec enough to hang it before the child exists — the
    instrument changes the system under test. That is the real obstacle to hop 1, not the kernel, and
    it points away from watchpoints entirely: a TCG plugin (or `-d`-style write trace) observes writes
    *without* stopping the CPU, which is what this step needs.

    *The "live VMCTL copy" and "stale slot" readings are both measured false (2026-09-22, no watchpoints).*
    Both were tested in one run with a single instrument that never stops the CPU, and the result narrows
    the chase from *where the bytes came from* to *where the value came from*. Reproduction is the gate
    as it stands (`just test-coreutils-wedge`, red on step 2: `coreutils seq 3 > wedge-big.txt` writes
    nothing while `coreutils wc` reads the empty file back).

    The instrument: `minix-rt::sys_vmctl_clear_pagefault` stamps `0xA55A_5AA5` in the message word the
    handler never reads (`[16..20] = value`), so a copy of that live buffer is distinguishable from any
    stale bytes; `handle_page_fault` then, on every user fault of a forked process, sweeps the page
    holding clap's field (`0x0feff000`), sweeps the whole 1 MiB stack (plus the brk window on a wild
    fault), and prints `addr`/`err`/`rip`/`ep` with a hit count, the first hit, the word after it, and
    the hit count at clap's slot; on a wild fault it also resolves `0xfefd0c0` and `0xfeffd28` in
    **every** live process's tables. The marker's liveness is checked from the kernel side (a probe in
    `do_vmctl_handler`'s `VMCTL_CLEAR_PAGEFAULT` arm printing `who` and `value`), because a silent probe
    proves nothing: it printed `K: vmctl who=0000000a val=a55a5aa5`, so every live
    `sys_vmctl_clear_pagefault` buffer in the run carries the marker.

    What that gives:

    * **The slot is zero until the fault that reads it.** The crashed child (slot 19, `ep=00008013`)
      faults 87 times before it dies; the 16-byte record is present at `0x0feffd28` for the **first**
      time on `pf#086` — `addr=0x0c00008013 err=0x04 rip=0x10b5beb`, the documented `clap` fault — and
      the page sweep found it on no earlier fault. So the bytes are not stale content of that address,
      and no hand-out is implicated (the exec-time sweep of the whole stack + brk is also 0).
    * **The record is not a copy of VM's live buffer.** It is followed by `02 00 00 00`, not the marker.
      The earlier attribution rested only on the `{0x62b, 8, ep, 12}` shape, and that shape is not
      evidence: `0x62b` is `KERNEL_CALL+43` only if read as a header at offset 0.
    * **Nothing else maps those bytes.** At the crash the record exists at `0x0feffd28` in the crashing
      process only (frame `0x6135d28`); every other live process, boot servers included, has zeros or
      its own data at `0xfefd0c0` and at `0xfeffd28`. So no aliasing and no inheritance *at the crash*.
    * **But the child *does* inherit a run of them from its parent, pre-exec.** At `pf#002` — before the
      child's first instruction fetch at its entry (`pf#003`) — its stack holds **14 consecutive
      copies** at `0xfefd0c0`, in the same region as the parent's argv strings
      (`/bin/coreutils\0seq\0`), i.e. in frames it got from the fork and had not yet replaced. Those
      faults are `err=0x07` (present, write, user — fork COW), not the exec build.
    * **The "record" is two adjacent words of a 16-byte-entry table, not an object.** Dumping
      `0xfeffcf0..0xfeffdf0` at the crash shows entries like `{3, 0x0feffe88}`, `{4, 0x1000139f0}`,
      `{0x0feffd70, 0x18}`, `{2, 0x100011bd0}` — ordinary small integers and stack/mmap pointers — and
      the two corrupt words sit as the *value of one entry and the key of the next*, at
      `0xfeffd28`+0, exactly where `ArgMatches`' `+0x18` field (its second `Vec`'s `ptr`/`cap`) falls,
      which is the field clap dereferences. So the object to explain is a `Vec` header holding
      `{0x62b, 8}`/`{0x8013, 0xc}`, not a message-shaped buffer.

    Together those say the corrupt value is **stored by the child's own code in the instruction window
    immediately before it dereferences it** (the store and the load are in the same fault-free window),
    and that the *value* — not the destination — is what has to be traced. The value is also present, as
    a repeated artifact, in the parent's stack region *before* this child runs at all.

    *Instrument that should land next: make the store fault and name itself.* Instead of arming a
    watchpoint (which this host cannot do here without stalling fork/exec — see above), have the kernel
    clear the **write** bit of the PTE for the page holding the destination slot. The child's own store
    then takes an `err=0x07` fault and the `K: pf addr=… err=… rip=…` line already in
    `handle_page_fault` names the **store instruction**; disassembling that RIP *in the same build*
    gives its source operand, which is hop 1 of the taint walk. Re-arming it after each fault makes the
    walk a loop inside one run instead of one hop per run, and the perturbing writes (a single extra
    COW fault on one page) are what the fault path already handles. What to watch for: the destination
    VA is build-independent (`0x0feffd28`) but the page also carries live clap data, so an early
    re-arm reports a *read* first and the sweep has to run until a `rip` whose disassembly stores
    to that slot.

    *That instrument suppresses the bug, and the writer is now confined to one fault window
    (2026-09-22).* Clearing the write bit of the page (`0x0feff000`) from just before the crash onward
    **removed the corruption entirely** — the child ran past `pf#086` and wrote nothing, so the store
    that lands the record goes through the child's *user* PTE at VA `0x0feffd28` (a read-only PTE stops
    it, which a store through the identity map would not be), and the resolution of that fault is what
    then drops the write. So the trick is not a free instrument; what it does buy is the shape.

    Two cheaper instruments did land, and four channels that were still open are now measured closed:

    * **The write is in one fault window.** Logging the live value of the slot (and never anything else)
    on *every* user fault keeps the guest alive (printing every fault on its own perturbed it: the
    `addr=0x0c00008013` crash vanished from a run that printed 291 lines, and came back when only
    changes were printed). The slot holds a plausible `Vec` header until the fault immediately before
    the crash and the record at the crash: `prev#085 addr=0x1032000 rip=0x1031fff slot=0x1182d8b` then
    `pf#086 addr=0x0c00008013 rip=0x10b5beb slot=0x000000080000062b`. Both are instruction fetches into
    `uu_seq`'s code, so the store is in the code between those two RIPs.
    * **The page is never remapped.** The page's frame (`0x6134000`) is constant from the child's third
    fault to the crash, and the record's occurrence count in the page goes 0 → 1 — so this is an
    in-place store, not a frame swap and not a stale hand-out.
    * **`kernel_call_finish`'s reply copy is correct**, which retires the wrong-root reading for good:
    over 20 sampled `VMCTL_CLEAR_PAGEFAULT` calls `live == p_cr3` (`0xff26000`) and `vir` resolves to
    the same frame in both roots (`fl == fp`). VM's call buffers for these sit at `0x0feffd40` and
    `0x0feff7b0` — the same VA page as clap's field, which is why a watchpoint there is hot.
    * **The identity window is closed, completely.** Enumerating all 512 low-1 GiB entries in the
    child's root shows exactly four user-accessible ones — its code (`0x01000000`, `0x01400000`), stack
    (`0x0fe00000`) and brk heap (`0x03fe0000`). No identity entry carries U, so a user-mode read of
    `VA == PA` is impossible and the kernel's `kbuf` is unreachable. (Also: `0xe3`/`0x83` in a PTE are
    *not* U — bit 2 is clear in both; sampling four addresses and reading the hex by eye is how this
    looked alarming for a while. Enumerate, and decode bit 2 explicitly.)
    * **Nothing is aliased.** Comparing the child's stack-window frames against VM's on *every* fault
    finds no shared frame, and at the crash neither process's stack maps the other's frame. The bytes
    exist in VM's stack at `0x0feff7b0` (`pa=0x2a9d7b0`) and in the child's at `0x0feffd28`
    (`pa=0x6136d28`) — *different* VAs, *different* frames, so a copy did move them, not a common page.
    * **Not the delivery path, not the copy primitive.** 16 sampled deliveries to forked processes
    (32 bytes each) are clean: `m_source=8, m_type=0`, plausible payloads, no `2b 06 00 00` anywhere.
    `virtual_copy` into a stack window is used only for the exec-frame handoff — `sp=13 sa=0xfefd0a0
    dp=01 da=0xfeff5d0 n=0x0f` copies the child's own `/bin/coreutils` string (15 bytes) out to a
    server, and nothing copies *into* a forked process's stack.

    What is left is therefore narrow and stated exactly: **the record is written into `0x0feffd28`
    between `rip=0x1031fff` and `rip=0x10b5beb`, by something holding the child's root, through the
    child's own PTE, and it is 16 bytes whose value is the head of a `SYS_VMCTL` call buffer.** The
    `movups %xmm0, 0x18(%rsi)` at `0x1032007` (whose source `0x2a0(%rsp)` = `0xfeff870` does *not* hold
    the record at the preceding fault) is not it; the writer is a different store in that window.
    *(Superseded by the last sub-entry: the observation is what led to the answer, but the
    conclusion is not — there was no other store, the value was already in a register.)* Next
    instrument: instrument every kernel write to a user VA *by address* (not by pattern) for the
    window, i.e. log any copy in `copy_from_user`/`write_to_proc`/`safecopy`/`delivermsg` whose
    destination is `0x0feffd28`±0x40, and, since the window is between two known RIPs, disassemble
    `0x1032000..0x10b5beb` for a 16-byte store whose destination is `[rsp+0x88]`-shaped.

    *Trap by destination address: the kernel does not write the child's copy (2026-09-22).* Every path
    that writes into a user virtual address — `delivermsg`, `kernel_call_finish` (all three copy sites),
    `write_to_proc`, `virtual_copy`, both bare copies in `grants::safecopy`, and `mini_receive`'s direct
    write — was instrumented with that address, and it prints only when the write actually *covers*
    `0x0feffd28`. The only such writes in the whole run are VM's own kernel-call replies:

    ```
    K: kfin ep=000000000008 nr=000000000008 live=00000ff26000 pcr3=00000ff26000 vir=00000feffd10
    K: wk dst=00000feffd10 n=0040
    ```

    `ep=8`/`nr=8` is VM, `live == pcr3` is VM's own root, and the 64-byte reply therefore lands in VM's
    own frame at VM's VA `0x0feffd10` — which covers VM's `0x0feffd28`. It never reaches the child, whose
    `0x0feffd28` is a private frame. So with content traps, address traps, aliasing and the identity
    window all empty, **no kernel path puts these bytes in the child**.

    That makes the shared VA the crux, and it is worth stating on its own: VM's call buffers for
    `VMCTL_CLEAR_PAGEFAULT` sit at `0x0feffd10`, `0x0feffd40` and `0x0feff7b0`, and clap's field is at
    `0x0feffd28` — the *same VA page*, 24 bytes from one of VM's buffers. Any VA confusion anywhere (a
    stale `p_delivermsg_vir`, a copy that does not switch, a walk of the wrong root) reproduces this
    symptom *exactly*, because the two processes' stacks are at identical addresses by construction.
    The remaining possibilities are narrowed to two: a *user* store in the child of a value it read from
    its own frame (so the search must move to the child's *loads*, e.g. by single-stepping the window
    `0x1031fff..0x10b5beb` or by trapping reads of `0x0feffd10..0xfeffd50`), or a user-VA write path not
    in the list above (the exec image copy in `do_exec_load_handler` is the one such copy that is not
    instrumented, and it is the next thing to patch or to short-circuit).
    *The store is finally named by a data breakpoint, and the answer it gives contradicts the
    hop-by-hop method (2026-09-22).* A `#DB` data breakpoint (DR0, write, LEN=8) on `0x0feffd28`,
    armed one-shot from `handle_page_fault` at the child's findfetch fault (`err=0x14`,
    `addr=0x1032000`, `p_endpoint >= 0x1000`) and reported by a `#DB` handler that prints RIP, the
    saved user RSP, DR6, both watched slots and the raw frame, gives the store directly:

    ```
    K: db n=3 rip=000000000103200b cs=000000000000001b frsp=000000000feff5d0 dr6=00000000ffff0ff1 cr3=000000000fc26000
    K: db d0=000000000feffd28 v0=000000080000062b v1=0000000c00008013 d1=000000000feff870 w0=0000000000000004 w1=00000100013a50
    ```

    `rip=0x103200b` is the instruction after `movups %xmm0,0x18(%rsi)` at `0x1032007` (the child's
    own `uu_seq::uumain`, `cr3` the child's), `frsp=0xfeff5d0` the user RSP at the store, and the
    destination slot now holds the record — `{0x000000080000062b, 0x0000000c00008013}`, i.e. the
    `KERNEL_CALL+43` header and the `{ep, 12}` pair. So the *store* is settled: it is a 16-byte user
    store by the child's own code, through the child's own PTE, and the destination is the slot clap
    dereferences. **What it refutes is the source**, and with it the whole "hop back through the
    stack one copy at a time" plan: the disassembly of the same build reads
    `movups 0x2a0(%rsp),%xmm0` / `leaq 0x740(%rsp),%rsi` / `movups %xmm0,0x18(%rsi)`, so
    `0x2a0(%rsp)` = `0xfeff870` should hold exactly what lands at `0xfeffd28`. It does not — at that
    instant `0xfeff870` holds `{0x4, 0x00000100013a50}`, a legitimate `{length, mmap-heap pointer}`
    pair. The two cannot both be true, and the resolution is not another watchpoint: the value is
    already in `%xmm0` when the store runs, so the *load* that put it there is not the one the
    linear disassembly names, and **the record does not come from a stack slot at all**. Walking the
    copies back is therefore the wrong instrument, and the earlier note that the
    `movups` "is not it" was right for the wrong reason.

    *`kernel_call_finish` is where the record's bytes are written, and they never reach a child
    (2026-09-22).* A source-signature probe on every kernel-side copy (`write_to_proc`, both
    branches; `virtual_copy`'s bounce write; `delivermsg`; both `kernel_call_finish` copy sites)
    prints `K: wk <tag> dst=… n=… cr3=… s0=… s1=…` when the source begins with the **full eight
    bytes** `2b 06 00 00 08 00 00 00` (the bare 4-byte magic is not a signature — item 12 above
    records why) or when the destination is one of the two slots. Every hit is a
    `kernel_call_finish` reply written with **VM's own root** (`cr3=0x0ff26000`) into **VM's own
    stack** (`dst=0x0feff7b0`, `0x0feffef0`): `s0=0x000000080000062b`. The record is VM's
    `SYS_VMCTL` kernel call *reply*, echoed back to VM with the kernel's own call header in front of
    it — exactly the layout `sys_kernel_call_handler`/`kernel_call_finish` produce. With VM's root
    excluded, the same probe reports **zero** hits in the whole wedge scenario: no kernel-side copy
    under any other process's root carries those bytes into any process's stack window. So the
    record reaches the child through the child's **own** buffer, and every kernel-mediated route is
    now not merely suspected but measured empty.

    *A trap taken at CPL0 cannot be returned from, which constrains every future instrument here
    (2026-09-22).* Arming the watchpoints early (at exec, so the whole post-exec window is covered)
    wedges the guest: the first `#DB` that arrives while the CPU is in the kernel (one was caught in
    kernel `memcpy` at `0x21e026`, writing `0xfeff870` under a process root with the value being
    written already zero) #GPs on its own `iretq`, with the error code equal to the target selector
    (`G0008 … rip=<the handler's iretq> 0008`), and the guest then re-enters the `#GP` entry about
    1850 times with the stack descending 0x20 per event. It is not the reporter: the same fault
    reaches a *bare* `pop rax; iretq` and still fails. It fits the design — `restore` unmasks the
    timer only around the user `iretq` ("the timer can only fire in user mode"), so the kernel is
    never interrupted and no kernel-mode `iretq` is exercised anywhere; `restore`'s `4:` branch (the
    kernel-mode resume) is therefore untested and this is the first time it has run. Two
    consequences: **any instrument that can trap at CPL0 must not `iretq`** — arm watchpoints only
    where only user code runs (the one-shot arm at the fault before the crash does exactly that) —
    and `restore`'s kernel-mode branch is a latent bug of its own to reconcile with `#PF`'s
    "never iretq, always go through the scheduler" shape.

    *Next, given every copy trap is empty.* The remaining question is the **child's own instruction
    that loads `%xmm0`**, and it needs an instrument that can read the child's memory in the
    fault-free window between the fetch fault at `0x1032000` and the crash, without trapping at
    CPL0. Two candidates: dump the child's live text at `0x1031000..0x1033000` at the crash and diff
    it against the same build's file (to settle whether the operands the file's disassembly names
    are the ones the CPU executed), and dump the child's stack bytes in the window before the crash
    with a QEMU TCG plugin or a `gdbstub` read at the fault (both observe without `iretq`). The
    harness note still stands: the arm's own print, and any per-hit print, must stay proportional to
    *changes*, and a `#DB` counter is quickly eaten by boot page-in traffic.

    *ROOT CAUSE AND FIX (2026-09-22): the kernel was destroying the process's live XMM registers.*
    The corrupt value never travelled through memory at all, which is why every copy trap, every
    page-table scan and every watchpoint on the destination came up empty.

    What happens: `uu_seq`'s `uumain` keeps a value live in `%xmm0` across the page fault at
    `0x1032000` — the 56-byte struct move is `movups 0x2a0(%rsp),%xmm0` / `leaq 0x740(%rsp),%rsi` /
    `movups %xmm0,0x18(%rsi)`, and the fault lands between the load and the store. Nothing in this
    port preserved a user process's FPU/SIMD state across a kernel entry: x86_64 code built by
    rustc uses SSE by default, and the FPU-ownership machinery (`save_fpu`/`restore_fpu`,
    `fpu_owner`, `MiscFlags::FPU_INITIALIZED`) had **no callers at all**, so `%xmm0` came back on
    resume holding whatever the kernel's own last 16-byte copy had left in it. That copy is
    `kernel_call_finish`'s `SYS_VMCTL` reply (`s0 = 0x000000080000062b`, measured), so the first 16
    bytes of VM's kernel-call message landed in `ArgMatches` — the exact shape the earlier sessions
    kept finding and could not attribute, including in a freshly zeroed mmap page and in the
    stack slots clap saved registers to.

    Settled with a data breakpoint armed only for the faulting process's resume (`restore`'s
    user branch, gated on the root recorded when the fault was handled — armed any earlier, VM's
    own work on the fault hits the same VAs and a trap taken at CPL0 cannot be returned from: it
    #GPs in the handler's own `iretq`, which is worth recording separately). With DR0 watching
    `0x0feffd28` for writes and DR1 the disassembly's source slot, the run gives one hit:

    ```
    K: db rip=000000000103200b cs=…1b frsp=000000000feff5d0 dr6=…0ff1 cr3=000000000fc26000
    K: db d0=000000000feffd28 v0=000000080000062b v1=0000000c00008013 d1=000000000feff870 w0=0000000000000004 w1=00000100013a50
    ```

    `v0`/`v1` is the record at the destination; `w0`/`w1` is what the slot the disassembly names
    still holds — the legitimate `{4, 0x1000013a50}` — so the store did **not** take its value from
    there, and after the fix the same store writes exactly `w0`/`w1` into `d0`. That pair of
    readings is the fix's acceptance test.

    Fix: `crates/kernel/src/fpu.rs` saves the live state into `p_seg.fpu_state` (allocating the
    area on first use) as the first Rust on every user→kernel path — `save_fault_context`,
    `syscall_handler_c`, and the timer/serial/keyboard/mouse ISR callbacks — and `restore` reloads
    it with `FXRSTOR` before the user registers (via a `Proc.p_seg.fpu_state` offset registered at
    boot, the same shape `TLS_FS_BASE_OFF` uses). Because the save is on *entry*, a context switch
    in the middle is safe too: each process's state is in its own area before any other process
    runs. `sysretq_to_user` (boot-only, for the first process) needs none.

    Supersedes: the "the writer is a different store in that window" reading (there was no second
    store — the value was in a register), and the whole hop-by-hop plan. It also explains what
    made this look like memory corruption: the process's *own* data is corrupted while every memory
    write is legitimate, so nothing that watches memory can see it.

    Related trap, for whatever instrument comes next: a `#DB`/`#GP` taken at CPL0 cannot be
    resumed by this kernel's `iretq` — the timer is unmasked only in user mode, so no kernel-mode
    `iretq` is exercised anywhere, and the three-entry frame `restore` builds for a kernel resume
    #GPs too (measured; item 6) — so any CPL0-triggered instrument wedges the guest instead of
    reporting.

    Handled with it: `fork` copies the `Proc` struct, which for a *pointer* field means parent and
    child would share one save area and overwrite each other's state — C keeps the FXSAVE area
    inside `Proc`, so the struct copy is a copy there. `fpu::fork_inherit` gives the child its own
    area with a copy of the parent's state (the parent's live state is already saved: fork runs
    inside a syscall), and `fpu::reset` clears it at exec so the replacing image does not start
    with the old image's registers. Thread creation copies fields individually and leaves the
    pointer null, which is what it wants.

    Validated: `just test-coreutils-wedge` green, 5/5 steps (`3 wedge-big.txt`, `200 wedge-big.txt`,
    `WEDGE-OK`) with **zero** `K:`/`G:` text in the log and after the probe was removed;
    `just image-x86` 3/3; `just check` (clippy `-D warnings` + riscv64 kernel check); the
    riscv64/aarch64 kernel builds; `cargo test --workspace`; `just test-qemu x86`; and
    `just test-boot x86` (`ALL TESTS PASSED`) — all re-run after the fork/exec handling above.

    Open follow-up here: the FPU-ownership machinery (`fpu_owner` and `CPULocalStorage`'s accessors,
    `release_fpu`, `used_fpu`, `hw::restore_fpu`) is still vestigial — the fix settles the state
    without an owner, saving on *every* entry instead, so a reader could mistake those for a live
    lazy-FPU scheme. Wiring them up (skipping the save when the FPU is provably untouched) is not
    possible: the clobber is a property of kernel code, not of who last used the FPU. So they should
    be deleted, or kept with a comment saying they are not what preserves SIMD state.

    The rest of what was deliberately left, so none of it is mistaken for an oversight later:

    * **The cost is accepted.** Every kernel entry for a user process now pays an `fxsave`
      (`syscall_handler_c`, `#PF`, and each IRQ callback), a few hundred cycles each. It cannot be
      made lazy (previous bullet). Compiling the kernel with `-C target-feature=-sse,-sse2` was
      tried and measured to be *insufficient*: `core`/`alloc` come from the prebuilt sysroot with
      SSE enabled, so the clobber survives, and it also changes kernel codegen broadly — it was
      reverted.
    * **A future user→kernel path must call `kernel::fpu::save` first.** The hook list, the
      never-twice rule, and the one ISR that exists but is not installed (the profiling clock) are
      in `crates/kernel/src/fpu.rs`'s module comment and in the `bare-metal-debug` skill.
    * **`getmcontext`/`setmcontext` now see real FPU state.** `p_seg.fpu_state` is a valid area
      whenever `MiscFlags::FPU_INITIALIZED` is set, which `save` maintains; before this they always
      saw a null pointer and reported no FPU state. The flag's meaning is unchanged, so nothing
      needs to change for them — but don't "simplify" it away on the assumption nobody sets it.
    * The gate's own comments were stale and are current again (2026-09-23) — they said the recipe
      was red and that the scenario stopped at step 2. The `Justfile` recipe comment and
      `tools/smoke/coreutils-wedge.tsv`'s header now describe the green gate; the recipe itself went
      green with no edit to its steps, which is what it was written to do.

14. **A blocking console read parks VFS — FIXED (2026-10-09; filed 2026-09-21).** VFS's main loop is a
    single blocking worker: `cdev_io` reaches a driver with `fs_sendrec`, so nothing else VFS owns
    is served while that round trip is outstanding. The tty's console `do_read` then *busy-loops
    inside its handler* until a byte arrives from the serial ring (its own comment: "retry in user
    mode"), so a shell waiting at its prompt for a line holds VFS for as long as the user types
    nothing. Measured with a trace of VFS's sendrecs: `K: set sendrec dst mtype 1 5 402`
    (CDEV_READ to the tty), `REPLY_PEND` set, and VM's FDIO for a running child's page deferred
    behind it — the child stays `PAGEFAULT`-blocked and its page-in is never issued until input
    arrives. The pty path avoids exactly this ("a suspended read would freeze VFS"); the console
    path does not. A backgrounded `coreutils seq` therefore stalls at its first page-in, which is
    why the background form of the wedge looks different from the foreground one. After the kill
    fix, the stall still measures the same way but sits elsewhere: a backgrounded `coreutils factor
    60 &`, 30 s and one typed line later, shows the child `PAGEFAULT`-blocked at its ELF entry
    (`ep=00008013 rts=00000400 mf=00006001 rip=0x1000000`) with VFS blocked in a `SENDREC` to MFS
    (`GETFROM=00000007 mf=1`) while MFS is runnable, so the page-in is still in flight, not lost —
    the request that would end the fault has not come back. Which round trip is stuck (the
    console read, or the VFS→MFS read behind it) is not yet pinned. Fixing the class means either a
    console read that returns EAGAIN to a retrying reader (the shell's `read_line` already retries
    on EAGAIN, `shell.rs`) or a real suspended-request path in VFS (`FP_BLOCKED_ON_CDEV` +
    `cdev_reply`).

    **FIXED 2026-10-09.** That deferred path landed (`70fbb3ff8`): VFS hands READ/WRITE/IOCTL
    to a driver without waiting and suspends the caller (`cdev_io`/`cdev_insert`; the driver
    answers `CDEV_REPLY`, which `cdev_reply` -> `cdev_io_reply` completes), so a console read
    no longer holds VFS. Gated per driver by `dmap_cdev_async` (set for the tty). The wasm
    target has no timer to drive the console pump, so its `do_read` keeps a ring poll; the
    hardware arches suspend.

16. **A new process's root mapped low physical memory with *user* access -- FIXED (2026-10-02).**
    `exec_elf_for_target` builds the fresh root with `exec_create_root`, whose own comment said it
    copies "the identity map with **user access** in the low window". Measured live on aarch64 with
    `/bin/winprobe` (`just test-winprobe <arch>`): a shell-exec'd process could read *and write* the
    kernel's physical allocator through VAs it was never given. `create_low_gb_pmd_table`
    (`arch-aarch64/src/hal.rs`) filled PUD[0] with 2 MB blocks carrying `PMD_BLOCK = 0x741`
    (`AP[2:1] = 01` = `PTE_AP_EL0_RW`) whose physical address was
    `win_base + ((va - user_low) % win_size)`, so the whole low GB aliased free RAM. The branches it
    called "unmapped" (below `user_low`, and `win_size == 0`) wrote `0 | PMD_BLOCK` -- a *valid*
    EL0-RW block at physical 0, not an invalid entry. riscv64 and x86 were unaffected (`read=err`):
    riscv64's `exec_create_root` does not copy the window's entry at all (`.notes/physmap.md` P4) and x86's
    identity map stops at the user base.

    *Fixed (2026-10-02).* The table now maps only the virtio-mmio window (identity, EL0_RW) and
    leaves every other low-GB VA invalid -- the shape `boot_create_restricted_page_table` already
    built for the boot processes, so an exec'd process now matches instead of receiving RAM at EL0.
    `map_page` allocates a level-3 table when a real mapping lands in an invalid block, so the image,
    heap, stack and mmap still install on demand. Measured after: `just test-winprobe aarch64`
    reports `probed=4 reachable=0` on all four VAs (it was red on purpose before), and
    `just test-arches` (boot to shell, dynlink, fork) stays green. `test-winprobe` is promoted into
    `test-arches`.

    The boot test's M1 check could not see it: loop 1 *required* a present entry in the user window
    to carry `PG_U`, and loop 2 walks kernel VAs only, so a user VA aliasing kernel physical memory
    satisfied both. Loop 1 is now tightened for the fresh exec root: every present entry in the user
    window must be the device window (`test_user_and_kernel_mappings_do_not_overlap`).

    The alias *recognition* machinery -- `is_alias_frame`'s RAM branch, `alias_window`/
    `set_alias_window`, and VM's `VM_PAGING_MEMINFO` -- is now unreachable in practice (no mapping
    classifies as an alias), and can be removed in a follow-up; only the `frame == va` identity case
    is still needed, for the device window's split leaves.

19. **A lookup path of 24 bytes or more killed VFS (2026-09-23, FIXED).**
    `req_lookup` built the pathname into the 56-byte request message and wrote the NUL
    terminator at `PAYLOAD_OFF + 24 + path_copy_len`. The guard around that write tested
    `24 + path_copy_len < 56`, which never fires (the copy is itself capped at 24), so a
    path of **exactly 24 bytes** wrote byte 56 of a 56-byte array: VFS panicked
    (`crates/servers/src/vfs/request.rs:705`) and the filesystem server died, taking the
    shell with it — the guest simply stopped answering. Longer paths were worse in a
    quieter way: the message advertised a `path_len` it did not carry and every FS
    parser truncated to 24 bytes, so a path past 24 was resolved as its first 24 bytes.
    Reproduced with `cat` on a 24-character name and bracketed in the guest: 23 bytes
    resolved, 24 panicked, every time.

    What it was blocking: `coreutils pr` and `ptx`, excluded from `feat_minix` as
    "guest-side memory corruption" that "wants a kernel/VM look". It was never pr's bug
    and not item 12's XMM clobber — `pr` calls `metadata()` and formats a timestamp, and
    jiff's system timezone probes a `/usr/share/zoneinfo/...` path longer than 24 bytes.
    (The `U` bytes `sort` printed and the clap TypeId that is not a hash *were* item 12.)

    Fixed by sending the path in a **direct grant** on VFS's own `l_path`, which is what
    the C's `req_lookup` does (`cpf_grant_direct`, `CPF_READ`): the message carries
    `path_len` at payload[20..24] and the grant id at payload[24..28] instead of path
    bytes. Every parser moved with it — MFS's dispatch and `fs_lookup`, `ext2/path.rs`,
    and `libs::vtreefs` — because a writer/parser mismatch here is silent; that is what
    an earlier grant-based `mknod` layout did (it created nothing). `path_len` is the
    byte count without the terminator, one convention for the whole port: the C sends
    `strlen + 1` plus a separate `path_size`, and each FS here adds its own NUL.

    Verified in an x86 guest: `echo >`/`cat` on names of 16, 20, 21, 22, 23 and **24**
    bytes all work, and the gate that covers them (`just test-long-path`, which gives
    every read-back its own marker) is green; `pr -t`, `pr`, `ptx` and `ptx -r` produce
    real output; `just image-x86` 3/3. The writer's layout is pinned by
    `lookup_request_layout_is_what_the_fs_parsers_read` in `servers`, and the host
    drivers were updated to match (`crates/fs/tests/ext2_image.rs`, vtreefs's test).

    One correction to how this was proved: the first version of the scenario expected
    the same short string in every step, so its later steps were satisfied by an earlier
    step's output and a real failure went unseen — item 20's create limit "passed" that
    way at 30 bytes. It is the trap `silent-failure-traps` describes, met while writing
    the gate, and giving each step a distinct marker is what exposed item 20.

21. **~~The environment did not survive `exec`~~ — FIXED (2026-09-24).**
    Every process started with an empty environment whatever its parent passed:
    the chain dropped `envp` at all three of its Rust-side links. The C
    `execve` took `_envp` and ignored it, `minix_std::process::exec` had no
    environment parameter and handed the frame builder a null, and `getenv` was
    a stub that returned NULL — while `minix_rt::execve` and the kernel's frame
    *parser* already carried `envp`, so half of it was built and nothing used
    it. Now the C `execve` counts `envp` (capped at 63, which is what the frame
    holds), `minix_std::process::exec` takes and forwards it, `crt0` publishes
    the block as `environ` through `__minix_set_environ` before `main` (so a
    constructor can `getenv`, and `environ` is an empty array rather than null
    before that), and `getenv` walks the block. Measured in an x86 guest:
    `tools/ctest.c` re-execs itself with `CTESTENV=hello` and the child prints
    `getenv: hello`; before the fix the same step printed `getenv: unset`. This
    is what bash needs for `PATH`, `HOME` and `TERM` and for its children.
    (`crates/minix-libc/src/c_sys.rs`, `crates/minix-std/src/process.rs`,
    `crates/minix-libc/src/c_stdlib.rs`, `tools/crt0-x86_64.S`)

22. **~~The shell did not remove quotes~~ — FIXED (2026-09-24).**
    `crates/userland/src/shell.rs` split a command line with
    `split_whitespace()`, so a quoted argument reached its program as
    fragments: `bash -c 'echo BASH-OK'` handed bash `'echo` and `BASH-OK'`, and
    bash's reply — ``BASH-OK': -c: line 1: unexpected EOF while looking for
    matching `''` — reads as a defect in bash rather than in the shell that fed
    it. Nothing in the tree had used a quote before, which is why it survived:
    every smoke scenario and every `MINIXFS_EXTRA` probe is quote-free. The
    tokenizer is quote-aware now (`shell.rs::tokenize`): `'…'` and `"…"` are
    stripped in place, whitespace inside them stays in its word, a backslash
    escapes the byte after it, `echo ''` still passes one empty argument, and an
    unclosed quote is refused (`sh: unexpected EOF while looking for matching
    `'`) instead of being run with the quote as text. Measured in an x86 guest:
    `/bin/bash -c 'echo BASH-OK'` prints `BASH-OK`; before, it printed the
    unmatched-quote error. Unit tests (`shell::tests::tokenize_*`) cover the
    cases the guest cannot reach cheaply.

23. **~~`getcwd` was a stub returning `ENOSYS`~~ — FIXED (2026-09-24).**
    VFS holds a directory's *vnode*, not its name, so the name has to be
    recovered by walking up: `stat(".")` and `stat("..")` identify the
    directory, a scan of `".."` finds which entry holds that inode, and
    `chdir("..")` moves up for the next round — root is where the two stats
    agree. That is MINIX's own `__getcwd`
    (`minix/lib/libc/sys/__getcwd.c`) and the port now ports it, including its
    duty to restore the caller: the walk ends at the root, so the components it
    found are re-descended before returning, on the failure paths as well as the
    success one. The allocate form `getcwd(NULL, size)` is implemented too,
    because that is how bash asks (`getcwd(0, PATH_MAX)`,
    `bash/builtins/common.c`). Measured in an x86 guest from `/tmp/cwdtest`:
    `getcwd=/tmp/cwdtest errno=0`, `getcwd(NULL,0)=/tmp/cwdtest`, and a
    relative-path write issued *after* the call lands in `/tmp/cwdtest` — which
    is the restore duty, not a formality. bash's startup then reports a cwd of
    its own: `/bin/bash -c 'printf "PWD=%s\n" "$PWD"'` prints
    `PWD=/tmp/cwdtest`, and the `shell-init: error retrieving current directory`
    line is gone.
    The failure's *name* was a second gap in the same path: `strerror`'s table
    stopped at 34, so `strerror(ENOSYS)` (78 here) said "Unknown error" and the
    real message was `getcwd: cannot access parent directories: Unknown error`.
    The table now covers every errno `tools/c-include/errno.h` declares, with a
    host test that reads the header and asserts it
    (`c_string::tests::every_declared_errno_has_a_message`) and a second that
    holds every message inside `strerror`'s buffer, which was 32 bytes and
    silently truncated the long ones.
    (`crates/minix-libc/src/c_sys.rs`, `crates/minix-libc/src/c_string.rs`)

24. **~~`std::env::current_dir` has no implementation for minix~~: FIXED (2026-11-17).**
    The fork's `sys/paths/mod.rs` routes `target_os = "minix"` to
    `sys/pal/minix/path.rs`, whose `getcwd` walks the cwd up to the root and back down
    through `minix_std::fs::getcwd` (ported from MINIX's `__getcwd`), growing the buffer on
    `ERANGE`; the same module implements `chdir` and `temp_dir`. The fix was already in the
    fork (`d2280b1c34e`, "std: add getcwd, dirent inodes and exec to minix"); the entry was
    stale. Verified in the guest with the current stage1: `coreutils pwd` prints `/`, a new step in
    `tools/smoke/coreutils-wedge.tsv` driven by `just test-coreutils-wedge` (6 steps green).
    (`rust/library/std/src/sys/paths/mod.rs`,
    `rust/library/std/src/sys/pal/minix/path.rs`, `crates/minix-std/src/fs.rs`,
    `tools/smoke/coreutils-wedge.tsv`)

25. **~~MFS `getdents` returned `OK` at end-of-directory without a reply payload~~
    — FIXED (2026-09-24).** The end-of-directory path returned a bare `0`,
    which the VFS reads as `OK`, and then took `nbytes` from a payload that path
    never wrote — the *previous* call's byte count. A reader looping until
    `getdents` reports 0 (the libc's `readdir`, and `ls` now that it reads a
    whole directory to sort it) was therefore handed the same entries again for
    ever: `ls` in an x86 guest printed nothing and never returned to a prompt.
    The old single-call `ls` never reached the end path, and `readdir` stopped
    as soon as it found the name it wanted, which is why neither had shown it.
    The path now replies with `seek_pos` unchanged and `nbytes = 0`. Measured:
    `ls` of a 41-entry `/bin` lists it in full, and `ls | cat` terminates.
    (`crates/fs/src/mfs/protect.rs`)

27. **A fork shared the parent's writable pages with the child, so the parent's own writes
    reached the child (2026-09-24, FIXED).** `vm_paging_fork` clears `PG_RW` on the child's
    writable user leaves and leaves the parent's alone, so after a fork the parent still had
    write access to the very frames the child aliased. Every write the parent made between the
    fork and the child's first store to a page was therefore visible to the child — the fork was
    not the snapshot `fork(2)` promises, in the direction nobody tested (`/bin/forktest` only
    checked that the *child's* write did not reach the parent).

    *Found through bash (see `.notes/c_build.md`).* A command that forks — `cat /etc/passwd`, and any
    other external command — killed the child with a ring-3 `#GP` at `list_length`
    (`G0000 0000000001084590 001B …`). The fault-time register file, read with a gdbstub
    breakpoint on `exception_gpf_entry` (`target/tmp/bash-gpf-probe.py`), gave
    `rax=0xdfdfdfdfdfdfdfdf` — non-canonical, and the operand of the faulting
    `mov (%rax),%rax`. `0xdf` is bash's own poison: `ocache_free` (`bash/include/ocache.h`)
    `OC_MEMSET`s a freed word list with it. `execute_simple_command` runs `dispose_words (words)`
    in the *parent* right after `execute_disk_command`'s fork (`execute_cmd.c:4945`), and the
    child's first use of that list is `list_length` inside `strvec_from_word_list`, so the child
    read the parent's scrub as a `next` pointer. The child had never written the block, which is
    why the sibling page it did write (`/bin/forktest`'s) never saw it: a store gets a private
    copy either way, and only a *read* of an untouched page shows the leak.

    *Fixed* in VM: `cow_setup_fork` now walks the same leaves and, for each page carrying the
    kernel's fork marker that is not in a `VR_SHARED` region, gives the child a private copy
    (`vm_alloc_pages` + `vm_copy_pages` + `vm_map_page_in`) instead of aliasing the frame.
    Genuinely shared pages (MAP_SHARED file pages, whose frame is the file cache's) keep the
    alias and their PhysBlock reference, which is what `handle_cow_fault`'s `VR_SHARED` branch
    re-enables writability on. Nothing is left read-only for the parent, so no kernel-side write
    (`sys_vircopy`, `write_to_proc`, `delivermsg`) can fault on a COW page — that is the trade:
    the reference's both-sides COW needs the `vm_suspend`/`VMSUSPEND` path (MINIX
    `arch/i386/memory.c:virtual_copy_f`), which suspends the caller, hands VM the *target* of the
    copy, and restarts the kernel call; this port has no such path, and a kernel copy that hit a
    read-only user page would be blamed on the running server (`handle_page_fault` uses
    `current_proc()`) and kill it. Deferred, not lost.

    *Covered* by `/bin/forktest`, which now also checks the direction that was missing: a page
    the child only reads must keep its fork-time contents while the parent writes it. Verified
    both ways — green with the copy, and with the copy disabled as a negative control it reports
    `forktest: parent's write reached the child (fork not a snapshot)` and exits 6.
    (`crates/servers/src/vm/cow.rs`, `crates/servers/src/vm/mod.rs`,
    `crates/userland/src/bin/forktest.rs`)

    *Superseded (2026-11-01).* The eager per-page copy was the fix while the kernel had no way to
    write through a read-only user page; it also made a fork cost its whole address space (a
    compositor spawning a client copied 248 MiB, and could not do it at all in 512 MiB). The fork
    is lazy now: both sides' writable leaves are cleared, `cow_setup_fork` only takes a reference
    per shared frame, and the kernel breaks the copy itself before a grant, a message delivery or
    a signal frame (`cow_prepare_write`, with the abandoned frame handed back to VM).
    `/bin/forktest`'s third phase is the `vm_suspend`-less answer to the trade above: the child
    never writes its `SINK` page, the kernel fills it with a file read, and the parent must still
    see its fork-time page. `.notes/wayland.md` 4f has the whole shape.

28. **~~Cloned character devices were not visible through `fstat`~~: FIXED (2026-11-17).**
    MINIX gives every clone open its own temporary device node whose `i_dev` is the clone
    (`cdev_clone`), so `fstat` names the clone in `st_dev` and `st_rdev`. This port has no
    clone nodes: `do_open` records the clone device on the filp (`filp_dev`), and `do_fstat`
    forwarded to the filesystem unchanged, so a socket's `fstat` reported the filesystem's
    device in `st_dev` and the base device in `st_rdev`. `do_fstat` now composes C's answer
    for exactly the clone case (`is_cloned_char`: a character device whose open recorded a
    device different from the vnode's): the stat is requested into VFS's own buffer,
    `st_dev` and `st_rdev` are set to the clone, and it is copied to the caller. Everything
    else keeps the filesystem's answer. `st_ino` remains the opened node's, because there is
    no second inode here, and nothing that asks for a clone reads it. The rest of the
    entry's decision still stands: no temporary nodes and no `v_sdev`, and `NWIOGUDSMINOR`
    stays the port's own way to ask a socket for its minor. Gate: `just test-uds-x86`;
    `/bin/udstest` now requires `st_dev == st_rdev` with a real major and a non-zero clone
    minor, and a build with the branch disabled fails it with `fstat does not name the
    cloned device`. Host-pinned by `test_only_a_cloned_char_device_reports_the_open_device`.
    (`crates/servers/src/vfs/call.rs`, `crates/userland/src/bin/udstest.rs`,
    `crates/minix-std/src/fs.rs`)

30. **~~A `memfd` answered only some of the operations a filesystem would~~: FIXED (2026-11-17).**
    A memfd has no filesystem (its `v_fs_e` is NONE and `v_fs_count` is 0, which is what lets
    `put_vnode` skip `req_putnode`), so every call VFS did not answer itself travelled to an
    endpoint of NONE and failed: `futimens` on a memfd, `fsync` on a memfd, and `fstatvfs`, which
    has no storage to measure. `vfs::memfd` now answers all three. `do_utimens` gained the
    fd form C's `time.c` already has (it rejected `name == NULL` outright), so `futimens` resolves
    the descriptor's vnode and, for a memfd, stores the times in the vnode (new `v_atime`/`v_mtime`,
    since an inode is what holds a filesystem file's times) and `fstat` reports them. `fsync`
    succeeds: there is nothing to flush. `fstatvfs` describes the *object* rather than inventing a
    filesystem for it: page-sized blocks, `f_blocks` the object's pages, one file, nothing free,
    `f_fsid` the object's identity, `f_namemax` zero. Nothing on the `wl_shm` path
    (`memfd_create`, `ftruncate`, `mmap`, `SCM_RIGHTS`, `read`/`write`) reaches any of them, which
    is why they were recorded rather than synthesized before. Gate: `just test-memfd-x86` (now in
    `test-arches`); `/bin/memfdtest` checks each call and what `fstat` reports afterwards, and a
    build with the memfd branch in `do_utimens` disabled fails it. Pinned on the host by
    `test_statvfs_describes_the_object_not_a_filesystem` and
    `test_set_times_keeps_seconds_on_the_vnode`. Still absent, and now a separate question: there
    is no C `futimens` declaration in `tools/c-include` or `minix-libc`, so C code can only reach
    the fd form through `minix_std::fs::futimens`.
    (`crates/servers/src/vfs/{memfd,call,types,anon,glo}.rs`,
    `crates/minix-std/src/fs.rs`, `crates/userland/src/bin/memfdtest.rs`,
    `.notes/wayland.md` §5 row 18)

31. **A blocking `select`/`poll` on a pipe never wakes without a timeout (2026-09-28, FIXED).**
    The readiness engine (`crates/servers/src/vfs/select.rs`) asks `pipe_check` whether a pipe fd
    is ready, and a character device registers a late watch (`CDEV_SELECT`), but a pipe registered
    nothing: a blocking `select`/`poll` on a pipe with no timeout sat until its deadline — and
    with none, forever — even after the other end wrote. Nothing on the Wayland path polled a
    bare pipe, so it was recorded rather than fixed; closing it removed the last wake in the
    engine that could be lost.
    A pipe has no driver to report readiness to, because VFS *is* the device (the data is in PFS
    and the size is cached on the vnode), so there is nothing to notify and nothing to re-ask over
    IPC: the read, write or close that changed the pipe calls `vfs::select::wake_pipes`, which
    re-evaluates the FIFO descriptors of every suspended wait and completes the ones now
    satisfiable. Only FIFOs, deliberately — a pipe read must not drag the sockets in the same wait
    through another `CDEV_SELECT`. Closing is hooked too: a reader sees EOF, and a writer `EPIPE`,
    only when the *other* end goes away, and nothing else reports that.
    The reference instead records the watcher on the filp (`filp_pipe_select_ops`/
    `filp_pipe_select_ep`, `select.c:501-502`) and walks the filp table calling `select_callback`
    when a read or write completes (`pipe.c:386-401`). Those two fields stay unused here: they
    carry specific ready ops to *one* watcher, and this port's waits are level-triggered and
    re-evaluated, which also lets more than one wait watch the same pipe.
    Gate: `just test-select-x86` (`/bin/seltest`), which ends with a poll on a pipe that carries
    no deadline: a forked child writes, and the poll must come back with the byte.
    (`crates/servers/src/vfs/select.rs`, `crates/servers/src/vfs/pipe.rs`,
    `crates/servers/src/vfs/filedes.rs`, `crates/userland/src/lib.rs`)

33. **~~`CLOCK_MONOTONIC` is time since boot, *not* `boottime + uptime`~~: accepted deviation,
    recorded in `.notes` (2026-09-28; resolved as an inventory entry 2026-11-17).** MINIX
    3.3.0's `do_gettime` adds `boottime` to **both** clocks (`servers/pm/time.c`:
    `sec = boottime + clock / system_hz`), so its `CLOCK_MONOTONIC` is offset by the epoch
    seconds at boot, and moves if the wall clock is reset, which a monotonic clock must not
    do. This port returns the uptime tick count alone for `CLOCK_MONOTONIC`
    (`crates/servers/src/pm.rs`, `clock_gettime_reply`), matching POSIX and the port's own
    `clock_server` (`clock_time_to_ts`); `CLOCK_REALTIME` keeps the `boottime` offset. The
    concrete reason is an absolute `CLOCK_MONOTONIC` deadline (`TFD_TIMER_ABSTIME`, exactly
    how `calloop`'s timer arms): it is named in the same units
    `clock_gettime(CLOCK_MONOTONIC)` returns, and that has to be the kernel tick timeline
    `vfs::alarm` (`SYS_SETALARM`) arms against. With MINIX's offset the deadline landed
    `boottime` seconds away (~1.79e9 ticks on the x86 image). The deviation, its rationale
    and the consequence of undoing it are in `.notes/wayland.md` §5 row 22 and §9; this is
    not a defect waiting for a fix, so it no longer belongs in the open list.
    (`crates/servers/src/pm.rs`, `crates/servers/src/alarm.rs`,
    `crates/servers/src/vfs/timerfd.rs`)

34. **A kernel timer must leave its queue before it is re-armed (2026-09-28, FIXED).**
    `tmrs_settimer` re-inserts a timer, and the reference *removes it first*
    (`.refs/minix-3.3.0/minix/lib/libtimers/tmrs_set.c`: `tmrs_clrtimer(tmrs, tp, NULL)`
    before the insert). The port skipped that, so a timer re-armed while already queued was
    spliced into the list twice and corrupted it. It surfaced as deadlines that never fired:
    `SYS_SETALARM` re-arms the *same* per-process timer every time `vfs::alarm`'s earliest
    deadline changes, so `arm_earliest` re-arms a live timer on each change.
    (`crates/kernel/src/clock.rs`)

36. **A UDS socket could not wake `poll`/`epoll` (2026-09-28, FIXED).** Three faults, found
    together when `/bin/waylandtest` moved from retry loops to a real `poll`: (a) VFS's
    `select_request_char` asked the driver about `vnode.v_dev` — the **base** minor — while a
    socket's minor is the *clone* the driver returned at open and recorded in `filp_dev`
    (read/write/ioctl already used `filp_dev`; only select did not), so `CDEV_SELECT` named the
    wrong socket. (b) The `uds` driver answered `CDEV_SELECT => 0` and held no watch, so
    nothing could wake a waiter; it now answers the ready ops and holds one late watch per
    socket, woken on data queued, a connection queued or accepted, or a peer closing. (c) A
    report *pushed* from the driver cannot be relied on either, and the first fix for it failed
    in a way worth recording: `SENDNB` only lands while VFS is blocked in `RECEIVE`, and a driver
    retrying on a short `SYS_SETALARM` tick phase-locks with VFS's *own* deadline alarm (both 2
    ticks, armed at the same moment), so VFS was awake at every retry and answered `ENOTREADY`
    for the whole run — measured, with the notification queue stuck at two entries and
    `SYS_SETALARM` returning `OK` throughout. The driver now ends a readiness change with a
    `NOTIFY` instead — a *notification*, which the kernel remembers for a destination that is
    not receiving and hands over on its next `RECEIVE`, exactly as the input server already does
    for its consumers — and VFS re-asks its suspended waits on that notification
    (`vfs::select::rescan_suspended`). Readiness is level-triggered, so a lost push costs
    nothing, and the socket path now holds no reply queue and raises no alarm of its own. Gates:
    `just test-wayland-x86` (a forked client and server over `/dev/uds`, blocking on `poll`),
    `just test-wlshm-x86` and `just test-wlkey-x86` (`diag wlclient` and `diag wlkey` against
    `/sbin/wlserver`), `uds`'s host tests for the readiness state machine, and the Phase 0
    readiness gates. (`crates/servers/src/vfs/select.rs`, `crates/servers/src/uds.rs`,
    `crates/servers/src/vfs/main.rs`, `crates/userland/src/lib.rs`)

    The same trap on the terminal path is fixed with it: `tty.rs`'s line `select_retry` used to
    *push* its report with `SENDNB` (C's `chardriver_reply_select`); it now notifies
    (`tty_notify_select`) and lets VFS re-ask, so a `select`/`poll` on a tty line cannot lose a
    wake either. VFS still consumes a `CDEV_SEL1_REPLY`/`CDEV_SEL2_REPLY` as the reference ABI,
    but no driver in the port sends one. The pty master's half is wired as well, and it shows the
    same lesson in the hook's shape: `PtyHost::reply_select(minor, ops)` became
    `select_wake(proc)`, because what a driver can honestly report is *that* readiness changed —
    not what changed, which VFS asks for itself. The pty wakes from `slave_write`/`slave_echo`,
    and the TTY server from `pty_slave_close`, since a closed slave makes its master readable
    (EOF). Gate: `just test-pty-x86` (`/bin/ptytest` opens a master, forks a slave, and must come
    back from a `poll` on the master when the slave writes). `Pty::select_retry` had no caller at
    all before this, so a master's armed interest was never reported — and `/bin/wterm` drained
    the master in an `EAGAIN` loop instead of polling, which is what hid it. It polls now.

37. **`link(2)` and `rename(2)` send the filesystem no name, and it reads a stale one
    (2026-09-28, FIXED 2026-10-02 — measured).** VFS's `do_link` and `do_rename`
    resolve the names and then pass `core::ptr::null()` where the name goes (`call.rs`'s
    `req_link(src_fs_e, dir_ino, core::ptr::null(), src_ino)` and `req_rename(..., null, ..., null)`), and
    `request.rs` takes the length *from* that pointer (`if _lastc.is_null() { 0 }`), so the
    request carries a zero-length grant and the inode numbers only. MFS has nothing to parse it
    with either: `mfs_main` unpacks the payload into `cch[]`/`user_path` for four requests only
    (26 lookup, 21 mknod, 23 create, 22 mkdir) and no parser exists for `REQ_LINK` or
    `REQ_RENAME`, so `fs_link`/`fs_rename` read `cch[0]`, `cch[1]` and `user_path` from whatever
    request ran before them. That is the class of bug `fs_rdlink` had — it read `cch[0]` for its
    inode — which the readlink work fixed by reading the message in the handler, and which the
    symlink work then avoided by doing the same (`fs_slink` parses its own payload and grants).

    Two independent faults, so the failure need not look like an error. With `cch[]` still zeroed
    the inode number is 0 and the call should fail; but after any create/mkdir/mknod those slots
    hold *that* request's inode and name, and the link or rename is then performed against the
    wrong file under the wrong name. Nothing gates either call — `tools/smoke/` never runs `ln`,
    `mv` or `rename`, and no `/bin/*` client calls `minix_std::fs::link`/`rename` — which is how
    the readlink path stayed stubbed until it got a gate of its own.

    *Measured (2026-09-28).* `/bin/linktest` (`just test-link-x86`) makes its own files in /tmp,
    links one and renames the link, then prints
    `linktest: ln=err 20 tgt=none rn=err 20 mv=none keep=ok` — both calls fail with `ENOTDIR`,
    and the file neither of them names is untouched. The errno is the informative part:
    `ENOTDIR` rather than `EINVAL` means `fs_link`'s `get_inode(dev, dir_ino)` found a *live*
    inode that is not a directory — which is what the previous create's mode looks like in a
    stale `cch[1]` — and `search_dir` refused it before any entry was written. So the
    wrong-directory half of the fault fires first here; that the *name* half is wrong as well is
    still only read from the code.

    The gate was red on purpose until this was fixed: its step is the behaviour the calls
    should have, so the fix flipped it green with no edit to the scenario - the measurement
    that failed and the one that now passes are the same file (`tools/smoke/link.tsv`).

    One side effect worth recording: the probe could not be added to `BOOT_BINS` at first,
    because `/bin` was exactly one directory zone full — 62 programs plus `.` and `..`, 64 slots
    of `4096 / 64` — and `add_dirent` panicked on the next one. Directories now grow into a
    second zone the way MFS's `search_dir` grows them, pinned by
    `a_directory_grows_past_one_zone`.

    Both sides had to be fixed at once, as symlink's were: the resolved name (both names,
    for rename) travels from VFS the way `do_slink`'s does, and MFS reads the message rather
    than `cch[]`/`user_path`. The gate is in `/bin/symlinktest`'s shape - a client that links
    and renames a file it made and reads the result back, each step with its own marker so an
    earlier step's output cannot satisfy a later one (`silent-failure-traps`).
    (`crates/servers/src/vfs/call.rs`, `crates/servers/src/vfs/request.rs`,
    `crates/fs/src/mfs/main.rs`, `crates/fs/src/mfs/link.rs`)

    *Fixed (2026-10-02).* Both sides carry the name now, and finding that was not the whole
    fault. VFS resolves the path to its parent and sends the name's last component as a
    `direct` grant, because the bytes are VFS's own (`req_link`/`req_rename`, the shape
    `req_slink` already used); MFS parses its own payload and copies the name through the
    grant (`fs_link`/`fs_rename`, one `copy_name` for both). With that, the link worked and the
    rename still failed with `ENOENT`, which is the third fault: `advance` assigned `err_code`
    only when the lookup *failed*, where C assigns `search_dir`'s status (`path.c`), so a
    successful lookup left the *previous* request's error behind - and `fs_rename`/`fs_unlink`
    take their whole verdict from `err_code` rather than from the result, so both failed on a
    call whose every step had succeeded. `advance` assigns it either way now.

    Measured: `just test-link-x86` prints `linktest: ln=ok tgt=ok rn=ok mv=ok keep=ok` where it
    printed `ln=err 20 tgt=none rn=err 20 mv=none keep=ok`, and the intermediate state
    (`ln=ok tgt=ok rn=err 2 mv=none keep=ok`) is recorded in `tools/smoke/link.tsv` - which is
    why that gate is whole-line: a fix that carried the names and stopped there would have left
    `ln=ok` to be read as "the calls work". The scenario was not edited.

    Two things are inherited rather than fixed, and worth recording as such. `req_link` carries
    no uid/gid, so `fs_link`'s "only the super-user may link to a directory" check reads whatever
    `caller_uid` the last credentialed request left - which is what C does too (only `req_slink`
    sends credentials), so it is MINIX's shape rather than the port's. And `do_rename` never
    compares the two parents' filesystems, where C returns `EXDEV`; one filesystem is mounted
    today, so that is unreachable rather than live.

38. **The kernel image reaches past the user VA base, so a process's own code shadows its
    embedded initramfs (2026-09-28, resolved 2026-10-01 — measured).** `just test-boot-x86` reports exactly one
    failure, `FAIL: missing /sbin/devman`, and the archive is not corrupt:

    - `initramfs_data()` reports `len=28571180`, which is exactly the cpio (11,793,964) plus the
      16,777,216-byte disk image — `tools/minix-raw.ld` places `*(.minixfs)` *inside*
      `[__initramfs_start, __initramfs_end)`, so the kernel's embedded blobs are one 28.6 MB
      slice starting at `0x596000`.
    - Walking it from the boot test stops at `stop=10920376`, whose VA is `0x10011b8` — that is
      16 MiB **plus 440 bytes**. Every name before that offset resolves (echo, sh, pipetest,
      ld.so, libc.so, dynclib) and every name from it on does not (devman, fb, input, wlserver,
      readlinktest, linktest).
    - The bytes there are neither zeros nor archive: they are x86 code, and the *file* has a
      valid `070701` header at that offset. `0x1000000` is where user programs and servers are
      linked (`/bin/echo ELF entry=0x1000000`), so what the read returns is a *user program's
      text*.

    Nothing writes into the initramfs. The boot test runs on `SYS_BOOT_COMPLETE`, i.e. with the
    calling process's CR3 (VFS's), and that address space maps the user window from `0x1000000`
    up: below it the identity map reads the kernel image, above it the process's own mapping
    shadows it, so the kernel's embedded blobs are unreachable from a process context past
    16 MiB. `boot_init` reads what it needs at boot with the kernel's own tables, which is why
    the boot itself is fine and only the test is wrong — `boot_init` and `boot_test` are the only
    two callers of `find_initramfs_file`.

    The kernel image is `0x200000..~0x20D3000`: text/data/bss to `0x596000` (3.5 MB), then the two
    blobs. Nothing short of removing a blob changes that — the embedded disk image is 16 MiB on
    its own, and without it the cpio still ends at `0x10D6000`, about 875 KB past the boundary.
    It is knife-edge in the other direction too: `/sbin/devman` sits 440 bytes past the 16 MiB
    line, so a few hundred bytes of growth anywhere in the kernel's own text moves the failure to
    a different entry without anything in the archive changing, which is how it appeared here.

    *A has landed (2026-09-28):* the boot test's initramfs checks now run inside `on_kernel_tables`
    (`boot_test.rs`), which installs `boot_cr3` around the lookups and restores the caller's
    tables after — the same switch `exec` uses to reach physical memory through the boot identity
    map, and a no-op on `arch-sim`, whose `boot_cr3` is 0. The gate is green and measures the
    archive again rather than the CR3 it happens to run under.

    *B was attempted and reverted (2026-09-28).* The span split stayed and was committed on its
    own: `tools/minix-raw.ld` gives `*(.minixfs)` its own output section, so `initramfs_data()` is
    the cpio and not the cpio plus the disk image — correct whatever the base is, and the reason
    the original failure's offset was 440 bytes past 16 MiB rather than inside the cpio. The user VA
    base then moved up, 48 MiB rather than the 1 GiB first proposed, because x86's stack is at
    `0x0FE0_0000`, RISC-V's at `0x8FE0_0000` and the AArch64 kernel at `0x4000_0000`, so no shared
    1 GiB slot exists: `tools/minix-user.ld` to `0x0400_0000`, the loader to `0x0700_0000`,
    `ldso`'s `DSO_BASE` to `0x0500_0000` under a `DSO_LIMIT` of `0x0700_0000`, the target spec's
    `--image-base` to `0x4000000` (one `minix_opts`, shared by all three minix targets, so a stage1
    rebuild went with it), and the AArch64 `user_image_base()` constant with its value-based tests.
    All three arches booted, ran and passed their gates with it, and the archive no longer reached
    past the base.

    It was reverted anyway, because it broke a gate and the breakage could not be explained: **a
    dynamic exec's child never reaches the loader's entry**, so `just test-dynlink-x86` and
    `just test-cdyn-x86` hung on the first dynamic program (`/bin/dynclib` in a plain image was
    enough to see it: nothing printed and the shell never prompted). Measured with the copy fix
    below already in place — the kernel reported exec success for the dynamic image
    (`entry=0x7000000`, span `0x3FFF000..0x700B000`, header page `0x3FFF000`), the target's
    `p_rts_flags` was 0 afterwards and it was enqueued, and the entry page *was* absent in the
    fresh table after the clear loop, so the first instruction fetch had to fault — yet no fault
    was ever taken at `0x7000000`, while the sibling static execs faulted at their own entry. A
    marker at the top of `ldso::rtld::run` never printed, so the loader executed nothing. It was
    not the copy: the same hang reproduced with `ipc.rs` at `HEAD`. Reverting the layout makes both
    gates green again, so the hang is the base move's doing and is **hidden, not fixed** —
    `.notes/physmap.md`'s P2 and P4 change the same tables, and both stages should carry "re-check
    dynlink" as a gate. The layout itself now belongs to that plan: moving the user window is one
    decision, made once, with the physmap present, rather than twice (see `.notes/physmap.md` D1–D4).

    **What the attempt exposed is worth keeping, and part of it landed.** The same shadowing works
    in the other direction: this kernel dereferences *physical* addresses as pointers in several
    places, which is sound only while the identity map answers for them, and a user window covers
    physical addresses that boot processes own. Measured: the fb server's `VM_MAP_PHYS` message
    sits on its stack, those stack pages are around `0x46AA000`, and that address is inside fb's
    *own image* window (with the base at 64 MiB: `0x0400_0000..0x04B1C038`, the `.bss` alone 11.6
    MB), so `copy_from_user`'s read of the physical frame landed in fb's image and the message
    arrived all zeros. VM answered the empty request `ENOSYS`, `fb` reported `no bochs-display`
    (its probe was fine — it finds `1234:1111` with `BAR0 0xfd000000`), and the visible symptom was
    one line: `wserver: mmap /dev/fb failed`. The same read is one `mini_send` used to *discard* the
    error of (`let _ = copy_from_user(..)`), which is why the fault announced itself as a server
    answering nonsense rather than as a copy that failed.

    *Landed and kept:* `copy_from_user` reads the caller's own virtual address — this kernel runs on
    the caller's page tables, so the virtual address is what reaches the caller's bytes — and uses
    the walk only to answer "is that page there at all", which is what tells a bad address
    (`EFAULT`) from a good one. `mini_send` refuses a send it could not fetch instead of handing the
    destination whatever the kernel-side buffer last held. Both are right at any base: with the
    image at 16..27.6 MiB, frames in that window — part of the kernel's own image among them — are
    shadowed for exactly the same reason. (Also kept: a comment correction in `syscall.rs`, which
    claimed `exec_create_root` copies the identity map *with user access*; it strips `PG_U`, and the
    wrong reason is what sent this investigation down the wrong path for an hour.)

    **Still open, and the general shape:** the *page-table* dereferences are the same hazard and are
    not fixed. `walk`, `map_page` and `clear_page` reach a table through `table_phys as *const u64`,
    and the tables themselves are allocated around `0xFC00000` (252 MiB) with free RAM running to
    256 MiB — so a table page handed out in `0x0FE00000` (254 MiB, inside *every* process's 1 MiB
    stack window) would poison every walk in the system, silently. `pte_is_valid_phys`
    (`phys < 0x8_0000_0000`) bounds the address but says nothing about whether a user mapping
    shadows it. There are two honest shapes, and `.notes/physmap.md` works the choice through: stop
    dereferencing physical addresses (walk-free user copies, and each page table reached through the
    CR3 that owns it), or give the kernel a physmap at a virtual address no user window covers. The
    reference does the second and a scratch-window version of the first — its kernel is linked at
    `0xF0400000` ("map kernel high for max. user vir space"), `pg_map()` asserts
    `vaddr < kern_vir_start`, `createpde()` maps a 4 MiB window into a reserved `freepdes` PDE
    rather than dereferencing a physical address, and every process carries `p_cr3_v` so page tables
    are never reached by physical address either.

    One more thing the reverted attempt taught: the loader reports its errors on fd 2
    (`rtld::write_bytes`), and nothing in this environment shows fd 2 — `ld.so: cannot load ...` is
    invisible, so a loader that *did* start and fail would look exactly like the silence above. That
    is `silent-failure-traps` material independently of this item.

    *`.notes/physmap.md` now has its first stage landed (2026-09-29).* Each arch has a physmap — x86-64
    `0xFFFF_8000_0000_0000`, riscv64 `0xFFFF_FFC0_0000_0000`, aarch64 `0x8_0000_0000` (low,
    because `EPD1` disables TTBR1 there) — with `phys_to_virt`/`virt_to_phys` as the only
    conversion, compile-time assertions that the base is above every user address, and
    `install_physmap`, which maps the same 0..32 GiB the identity map covers in 1 GiB blocks. The
    boot test writes through the window and reads the frame back through the identity map, and
    the reverse, on all three arches. What it is not yet is *used*: the derefs are P2, and the
    per-process install is P4.

    *And it is used now: `.notes/physmap.md` P4 landed on all three arches (2026-10-01, x86 last).* Every
    per-process table's identity map is the kernel image plus the low frames and stops at the user
    base (x86's `0x200000..~0x20D3000` under a `identity_map_top()` of 64 MiB; AArch64's and
    RISC-V's start above their low-1 GiB windows instead), every page-table frame and every kernel
    buffer that a physical message names is reached through `phys_to_virt`, and the boot test's M1
    assertion — no present kernel mapping inside a user window, and no user-accessible mapping
    inside a kernel VA range — runs on all three arches. So both shapes this item listed as
    "still open" are closed: the page-table dereferences went through `table_ptr` (P2b) and the
    frame dereferences through `frame_ptr` (P3, P4).

    The `[x86]` half of this item is closed too, and **the hang that reverted the base move has a
    cause.** `fpu.rs` kept `p_seg.fpu_state` as a *frame pointer* and dereferenced it at its
    physical address ("The kernel reaches it through the identity map"); once the DSO region
    (80..128 MiB) landed inside RAM, the first dynamically-linked program took an unbounded
    kernel-mode write fault there (`-d int`: `v=0e e=0002 cpl=0`, hundreds of thousands of
    repetitions, RIP at `kernel::fpu::save`). Phase 1 moved all five sites to hold a *physmap*
    address. Nothing is left hidden: `just test-dynlink-x86` and `just test-cdyn-x86` are green
    with the base at `0x0400_0000`, so this item's own lesson — a frame's physical address is not a
    pointer — is what closed it.

39. **`vm_paging_fork` leaked what it built when an allocation fails mid-walk (2026-10-01, FIXED on
    all three arches).**
    `crates/arch-x86_64/src/hal.rs`'s `vm_paging_fork` writes each child table's parent entry as it
    descends and calls `fresh_table()` at three nesting levels; the first failure returns `-12`
    immediately, leaving every frame allocated so far — the child PML4, and any PDP/PD/PT already
    built — unreferenced, with no rollback and no free. The caller is `do_vm_paging_handler`
    (`crates/kernel/src/system.rs`), which on a non-zero result writes 0 into the caller's CR3 field
    and propagates the error, so a partial root is **never installed**: this is a frame leak once
    the guest runs out of physical memory, not a fault.

    It is recorded because an earlier P4 attempt reported a `CR2 == RIP` instruction-fetch fault with
    "a child CR3 whose PD was empty", which pointed here. That attempt's `exec_create_root`
    allocated 32 PDs and returned 0 when one failed to allocate on a 256 MiB guest; the shrink to a
    single PD removes the failure mode, and the fault did not reproduce with it. The fix, when it is
    wanted, is to pre-allocate the tables or free what was built before returning — the
    allocation-failure path is the only one affected.

    *Fixed for x86 (2026-10-01).* A failing x86 fork now runs `free_fork_tables` before returning: the
    walk follows only the entries the fork itself wrote, releasing tables and leaving every leaf
    alone, since a leaf is either the parent's frame (a COW share) or a copied supervisor entry.
    Leaves are also why it tests for a 1 GiB or 2 MiB entry *before* descending: the old code
    allocated the PD for a 1 GiB leaf first and then overwrote the parent entry with the leaf,
    leaking that PD outright -- the new walk is what found it. The root page is the handler's own
    allocation, so `do_vm_paging_handler` releases it with `pagetable::free_pt_page`; that is done on
    all three arches and is correct whether or not the arch's walk cleans up after itself.
    `crates/arch-x86_64/src/hal.rs`'s `fork_release_walk_frees_tables_and_spares_leaves` builds a
    child tree by hand, runs the walk, and requires the released set to be exactly the tables --
    including one reachable only through the kernel half, which must not be visited, and two leaves,
    which must be spared. It needs no allocator, because the one the host suite can see is pointed at
    an address that is not memory (`alloc.rs::test_global`): `release_table_page` records into a
    `#[cfg(test)]` log instead.

    *AArch64 is fixed as well (2026-10-01).* Its walk needs one rule more than x86's, and the same
    rule RISC-V would need: its fork copies the **whole** root first and replaces an entry only when
    it deep-copies the table below it, so an entry the fork has not reached still points at the
    parent's table. An entry is the walk's to release exactly when it differs from the parent's at
    the same slot -- every replacement is a freshly allocated page, so it always differs -- and a
    block entry is a leaf and is never followed. Its existing harness made the rollback checkable
    without new scaffolding: `test_vm_paging_fork_returns_enomem_when_exhausted` now gives the fake
    allocator exactly one page back before the failing call, so the fork's first table is taken and
    the second fails, and requires exactly one page to be available afterwards -- not zero (the
    table was not returned) and not two (more was returned than was taken).

    *RISC-V is fixed as well (2026-10-01), with the same parent-comparison rule.* It could not be
    reached before that: `alloc_phys_page` never returned `None` (item 40), so a fork's `None` arm
    was dead code and no leak could happen through it. With that fallback gone the arm is live. The
    walk lives in a new `crates/arch-riscv64/src/fork.rs` rather than in `hal`, which
    `lib.rs` gates to `target_arch = "riscv64"` -- a test written in the gated module never runs.
    That is the reason AArch64's fork module exists too, and it is why the walk's pointer conversion
    is a `target_arch` seam rather than a `cfg(test)` one: RISC-V's `phys_to_virt` also lives in the
    gated module, so the host has to be given the identity by the same test. Its
    `fork::tests::fork_release_walk_frees_tables_and_spares_leaves` builds both roots by hand and
    requires the released set to be exactly the child's own L1 and L0 -- with a table shared by both
    roots (the split pass writes the same branch into each) that must not be touched, a COW'd leaf
    entry that differs from the parent's and is still not a table, and the parent's own tables.
    `vm_paging_fork` itself is still not host-drivable there (it allocates through a module that does
    not exist on the host), so the three call sites rest on inspection; the walk, which is the part
    with the rules, is covered.

40. **An exhausted RISC-V allocator handed out the same frame forever (2026-10-01, FIXED).**
    `crates/arch-riscv64/src/alloc.rs`'s `alloc_phys_page` ended with

        // Fallback: use a known-safe page outside PMP regions
        // The page at 0x8FF00000 is in RAM, above OpenSBI's PMP regions (0x80000000-0x8004FFFF).
        Some(0x8FF00000u64)

    That was not a fallback, it was an unbounded source of aliases: every call after the bitmap ran
    out returned the *same* physical address, so two page tables -- or two frames of any kind --
    ended up at one PA and the second write silently overwrote the first. It also made every `None`
    arm above it dead, which is why item 39's RISC-V leak could not be reached. `alloc_phys_contig`
    never had such a fallback, so the two entry points agreed only while the bitmap had room.

    *Fixed (2026-10-01): the fallback is gone and exhaustion returns `None`*, with the comment that
    replaced it naming the reason (every caller -- `exec`, `fork`, `map_page` -- already reports
    ENOMEM). Nothing depended on it: a 256 MiB riscv64 guest boots to the shell with 223 MiB usable
    and reports `OK allocator page=0x0000000086498000`, and `just test-arches` and
    `just test-dynlink-riscv64` are green.

42. **On aarch64 a fork child that page-faults clobbered the parent's stack -- FIXED (2026-10-02).**
    Measuring item 16 made `/bin/winprobe`'s children fault for the first time on aarch64 (before the
    fix all four probed VAs were mapped, so no child ever faulted). With the fix, the per-VA
    diagnostic line -- built in a stack array -- reached the console with its first 8 bytes
    overwritten, while a `.rodata` literal and a `.bss` buffer stayed clean. It was not memory
    corruption: the compiler kept the line's prefix constant (`winprobe`) live in **`q8`**, a
    callee-saved SIMD register, across the `fork()` syscall, and aarch64 did not preserve it. Two
    gaps had to close together:

      * The exception frames saved only `q0-q7` and `q16-q31`, on the comment "q8-q15 are
        callee-saved (preserved by the C ABI), so they need no save here" -- true for a call within
        one process, not for the kernel clobbering them.
      * The frame is where a user process's SIMD lives between the asm entry and its return, and a
        context switch *repurposes the frame*: `aarch64_post_syscall` / `aarch64_timer_callback` swap
        only the 288-byte GPR half (`p_reg`) between processes, so the SIMD half stayed whatever the
        previous occupant left. A resumed process therefore ran with another process's `q0-q31`; only
        `q8-q15` mattered, because that is where the compiler may keep live values across a call
        (caller-saved `q0-q7`/`q16-q31` it spills around one).
    Disassembling `winprobe` pinned it: `mov`/`movk x29, "winprobe"` hoisted out of the loop,
    `str d8, [sp, #0xd0]` in it, and a `cmp x8, x29` self-check that read back the child's bytes. This
    is the aarch64 form of item 12 (the x86 `XMM` clobber) and the class `fpu.rs` exists for; its
    `save`/`restore`/`fork_inherit` were no-ops on aarch64, on the assumption that the exception frame
    covered the FP state.

    *Fixed (2026-10-02).* Three changes:
      * `arch-aarch64/src/exception.rs`: the three exception frames (`el1_sync`, `el1_irq`,
        `el0_sync`) grow from 672 to 800 bytes and save/restore `q8-q15` next to the caller-saved
        block, so all 32 `q` registers survive one process's own kernel entry.
      * `kernel/src/fpu.rs`: `frame_save`/`frame_load` copy the frame's SIMD block (offset 288, 512
        bytes) to and from a per-process `p_seg.fpu_state` page; the aarch64 arms of `reset` (exec)
        and `fork_inherit` are implemented too.
      * `kernel-boot/src/aarch64.rs`: `aarch64_post_syscall` and `aarch64_timer_callback` swap the
        SIMD block alongside `p_reg` on every switch, and the exec path zeroes it for the new image.
    Verified: `just test-winprobe aarch64` prints all four diagnostic lines clean across repeated
    runs and `probed=4 reachable=0`; `just test-arches` (12 gates) is green. `tools/smoke/winprobe.tsv`
    now also asserts a per-VA diagnostic line, so a regression fails the gate instead of only
    corrupting the log. The boot entry does not go through a frame, so `switch_to_user`'s caller now
    restores the target's SIMD image itself (`fpu::restore`'s aarch64 arm, zeroed for a process that
    has not run), closing that last leak; the frame's SIMD block was also relaid out in `q0..q31`
    order so a verbatim copy to the per-process area is linear.

43. **~~A process whose worker threads exit never returned from `thread_join`~~ (FIXED
    2026-11-09).** The SIGSEGV that stopped `/bin/hello` was not a bad address: VM read bit 0 of the
    page-fault error code as "the access was a store", but the code has x86_64's layout on every
    arch, where bit 0 says the page was present and bit 1 says the access was a write. A protection
    fault on an instruction fetch therefore demanded `VR_WRITABLE`, `.text` has no write permission,
    and the handler killed the process for running its own code. The fetch is legitimate: hello's
    last `.text` instruction is a 6-byte `jb` starting at `0x4039fff`, whose remaining four bytes are
    on page `0x403a000`, so all four worker threads fault on that page; the first starts the FDIO
    fill and every later one fetches the supervisor-only placeholder, which the misread bit turned
    into a SIGSEGV. Fixed in `fa5d71a66`: `crates/servers/src/vm/mod.rs` decodes present and write
    separately, gates copy-on-write on both, and a host test pins `0x15` as a present fetch that is
    not a store. Three consecutive `/bin/hello` runs in one x86 guest print all four thread lines
    and `threadstd: all joined, shared=4`, and the shell takes another command afterwards.

    Three readings in this item's open form were wrong and are recorded so they are not repeated:
    `mp_flags = 0x69` with no `ZOMBIE` did not mean `exit_proc` stopped before `zombify`, because
    `tell_parent` clears `ZOMBIE` and sets `TOLD_PARENT` by design; the seven `e=0x15` faults were
    seven SIGSEGVs coalescing into one pending signal, not a thread parked seven times; and
    `stop_proc`'s ptrace `T_STOP` was not the wedge, since the exit reached `tell_parent` and the
    slot is released by the parent's reap, which needs no `T_RESUME`. The `0x3bca0` that looked like
    a `filesz` mismatch is `p_offset + p_filesz` (`0x1000 + 0x3aca0`), the absolute in-file end that
    `finish_page` compares against. (`crates/servers/src/vm/mod.rs`,
    `crates/arch-riscv64/src/faultcode.rs`)

44. **~~A name longer than 28 bytes could not be created~~ (FIXED 2026-11-09).** The item's
    premise was stale: `create`, `mkdir` and `mknod` already carry the name in a grant on both
    sides (`req_create`/`req_mkdir`/`req_mknod` in `vfs/request.rs`, MFS's dispatch arm and
    `parse_mknod_request`), and 29- and 40-byte names created and read back. Three defects past
    that were real. The shell's `try_exec` packed every argument into the command-path buffer and
    clamped each one to 55 bytes, so `/bin/echo` with a 61-byte argument printed 55; arguments
    now have their own buffer, sized from the input line (`pack_args`). With that fixed a 60-byte
    name created and opened by name, but `ls` showed it one character short: `fs_getdents` read a
    name that fills the 60-byte on-disk field as `MFS_NAME_MAX - 1`, though such a name has no
    terminator rather than ending early (`entry_name_len`). And a 61-byte name was truncated to
    60 by the directory-entry write instead of being refused, so creating one landed under a
    different name; MFS's dispatch now answers `ENAMETOOLONG` when `path_len` exceeds
    `MFS_NAME_MAX + 1`, and `errstr` names code 36.

    Measured in one x86 guest: 29-, 40- and 60-byte names each create, read back by name and list
    at full length; a 61-byte name is refused with `mkdir: <name>: err=36 File name too long` and
    leaves the existing 60-byte file untouched; a 61-byte argument reaches `/bin/echo` whole.
    `tools/smoke/long-path.tsv` covers the whole range now (it had stopped at 24 with a comment
    deferring this), 26 steps green, and `just test-arches` (all sixteen gates on three arches)
    plus the host suites (`fs` 304, `userland` 79, `servers` 758, `kernel` 426) pass.
    (`crates/userland/src/shell.rs`, `crates/userland/src/lib.rs`,
    `crates/fs/src/mfs/protect.rs`, `crates/fs/src/mfs/main.rs`, `tools/smoke/long-path.tsv`)

45. **`execve` wrote past a 64-entry offset table for a long argv/envp sequence
    (fixed 2026-11-17).** The argument frame is built around `offsets: [0usize; 64]`,
    filled once per argv entry and then once per envp entry, but each scan was capped at 63
    independently (`argc < 63`, `envc < 63`), so the pair could make 126 writes through a
    64-slot array: a 63-argument command with two environment variables corrupted the stack
    around the frame. It is on the path an exec failure (item 50) would traverse, which is why
    it was inspected. The table is now `2 * MAX_EXEC_ENTRIES` (126), a const assertion keeps it
    at least that large, and a scan that stops at the cap with entries remaining returns
    `E2BIG` instead of silently truncating argv or envp. Pinned by
    `exec_offset_table_covers_the_largest_argv_and_envp`.
    (`crates/minix-rt/src/lib.rs`)

46. **~~The C header's `O_*` flags did not match MINIX's~~ — FIXED (2026-11-17; was open
    item 36).** The header, `minix-libc`, `minix-std`, the kernel's `SYS_open` check,
    VFS's `do_open`/`do_creat`/`do_pipe2`/`eventfd`/`timerfd`/`epoll`, the DRM
    `DRM_CLOEXEC`, and the std PAL's duplicated constants now all use MINIX 3.3.0's
    `sys/sys/fcntl.h` values (`O_CREAT` 0x200, `O_EXCL` 0x800, `O_TRUNC` 0x400,
    `O_APPEND` 0x8, `O_NONBLOCK` 0x4, `O_CLOEXEC` 0x400000). The open flags are defined
    once in `vfs::consts`, the std PAL re-exports `minix_std::fs::O_*` instead of keeping a
    copy, and `do_open`/`do_creat` now honour `O_CLOEXEC` at open time (C's `common_open`
    does), with `do_open`'s stale `1 << 12` guard replaced by the flag. The stage1 sysroot
    was rebuilt (`just bootstrap all`) so std carries the new values. Gates:
    `cargo test --workspace` (3203 passed), clippy, `just check`, `just test-cabi x86`
    (the `pipe2(O_NONBLOCK)` probe), `just test-cdyn-x86`, and
    `just test-coreutils-wedge` (`coreutils seq 3 > file`, the std `File::create` path).
    The Mesa/gbm/EGL probes were not re-run: the prebuilt DSOs predate the header and a
    source build needs WSL.

    Still the port's own ABI: `F_GETLK`/`F_SETLK`/`F_SETLKW`, the lock types and
    `struct flock` in the same header, and `minix-libc::fcntl` takes an `int` third
    argument, so a lock command cannot carry a `struct flock`. That is a separate defect,
    recorded here rather than silently aligned; the lock path stays reachable only from a
    message a caller builds itself.
    (`tools/c-include/fcntl.h`, `crates/servers/src/vfs/consts.rs`,
    `crates/servers/src/vfs/call.rs`, `crates/servers/src/vfs/device.rs`,
    `crates/servers/src/vfs/{eventfd,timerfd,epoll}.rs`, `crates/minix-std/src/fs.rs`,
    `crates/minix-libc/src/{lib,c_stdio,c_stdlib}.rs`, `crates/kernel/src/syscall.rs`,
    `crates/drivers/src/video/drm.rs`,
    `rust/library/std/src/sys/pal/minix/syscall.rs`)

47. **~~A cache-evicted `MAP_SHARED` page diverged from its mapping~~: FIXED
    (2026-11-17).** The file page cache holds one `PhysBlock` reference per page and a
    mapping holds its own, so `insert_entry`'s eviction used to drop the LRU entry even
    when its count was above one: the mapping kept the frame, the file key was gone,
    and a later fault of the same `(dev, ino, offset)` read the file into a new frame,
    so two mappings of one page stopped sharing. Eviction now walks the LRU
    oldest-first for an entry whose count is one (the cache's alone) and leaves a
    mapped page in place; when every entry is mapped the new page is simply not
    cached, and the refused insert takes no reference. Pinned by
    `test_a_mapped_page_is_not_evicted` and
    `test_a_full_cache_of_mapped_pages_refuses_the_insert`, and the existing
    `test_lru_eviction` now exercises cache-only pages. Writeback, the other half of
    the original gap, is fixed too (item 48).
    (`crates/servers/src/vm/cache.rs`)

48. **~~A `MAP_SHARED` file page had no writeback~~: FIXED (2026-11-17).** A store
    through a writable shared file mapping lands in the cache frame every mapper
    shares, and nothing traps the store, so the file itself stayed as it was: closing
    and reopening lost the write. The cache now carries a dirty mark per page
    (`vm/cache.rs`), set when a writable shared region is released and cleared once
    its writeback lands; a dirty entry is never evicted, for the same reason a mapped
    one is not. `vm/writeback.rs` owns the asynchronous side: `munmap`, `exec` and
    process exit mark the released region's file range and queue a job that walks the
    dirty pages and sends `VMVFSREQ_FDWRITE` for each. The bytes come from a mapping
    of the cache frame in *VM's* address space, held with a `PhysBlock` reference
    until VFS answers, because the mapping process's address space can be gone before
    VFS reads it. The vmfd is closed by the last job queued for it, after that job's
    writes, which ordering VM's FIFO async queue at VFS provides. VFS's handler
    (`do_vm_call`) writes through `req_write` and clamps the length to the vnode's
    real size, so a file that ends mid-page is not extended. Only a writable shared
    *file* region is written back: a memfd's frames are the object, and a read-only
    mapping cannot have been written through. Still owed: `msync` does not exist as a
    syscall in this port, and a shared region `mprotect`ed read-only after a write is
    not written back (nothing in the tree `mprotect`s a file mapping). Gate:
    `just test-writeback <arch>` (`tools/smoke/writeback.tsv`) creates a file, maps it
    shared, has the child store through the mapping and exit, and then, after the
    parent verifies its own view, reopens the file with a new fd, which cannot see the
    cache; on the old tree it fails with `shared write did not reach the file`.
    Pinned on the host by `test_mark_range_dirty_covers_only_that_file_range`,
    `test_find_dirty_after_walks_offsets_in_order`, `test_a_dirty_page_is_not_evicted`,
    `test_mark_written_keeps_a_still_mapped_page_dirty`, and the writeback module's
    FIFO, ring-full and region-filter tests. `just test-arches` is green.
    (`crates/servers/src/vm/{cache,writeback,vfs_request,mod}.rs`,
    `crates/servers/src/vfs/{call,consts}.rs`, `crates/arch-common/src/com.rs`,
    `crates/userland/src/lib.rs`, `tools/smoke/writeback.tsv`, `Justfile`)

50. **~~An `exec` of a command can fail at random~~: FIXED (2026-11-17).** The
    interactive-bash gate failed about once in four runs with
    `sh: 'bash' not found (/bin/bash: -208)` for a `/bin/bash` that was in the image.
    `-208` is `ELOCKED`, so the call never reached the loader, and every suspect the
    entry listed (`minix-rt`'s frame `sbrk`, VM's loader, aarch64 item 9's allocation
    paths) was past the failing point. LLDB over QEMU's gdbstub caught the chain: a
    hardware breakpoint in `mini_send`'s blocking branch, then a walk of the `Proc`
    table from the inlined `deadlock()` site, showed PM sending `VFS_PM_EXEC` (mtype
    2310) to VFS while VFS was `SENDING|RECEIVING` a reply to an earlier PM request.
    `do_exec` forwarded the exec with a blocking SENDREC, so PM could enter its send
    phase while VFS was in the send phase of a reply, and `will_receive_sendrec`
    refuses to deliver to a sender: both waited on a send. `do_exec` now sends with
    `asynsend3(..., AMF_NOREPLY)` and `VFS_CALL` and returns `EDONTREPLY`, which is C's
    `tell_vfs` and what this port already did for fork and exit; `handle_vfs_reply`'s
    `VFS_PM_EXEC_REPLY` arm applies the exec's credentials and calls `exec_restart`,
    which answers the caller on failure and does nothing on success. Measured: the
    probe reproduced the deadlock in three of four runs before the change and in none
    of five after, and `just test-interactive-bash-{x86,riscv64,aarch64}` pass. The
    entry was filed under item 38's number, which the physmap entry already held, so it
    is recorded here as 50 and the comments that cite it say so. `forward_cred_to_vfs`
    (`setuid`/`setgid`/`setgroups`/`setsid`) still uses the blocking form: same shape,
    no measured occurrence, and converting it needs matching `VFS_PM_*_REPLY` arms.
    (`.notes/exec_deadlock.md`, `crates/servers/src/pm.rs`)

51. **~~`env` and `touch` were outside the coreutils multicall~~: both are in it, on all three
    arches (2026-11-17).** The gate is `just test-coreutils-minix-<arch>`
    (`tools/smoke/coreutils-minix.tsv`, 11 steps), green on x86_64, riscv64 and aarch64. What was
    missing, and what the work turned up:

    - `touch` needs `filetime`, which needs `libc::utimes`/`lutimes` and
      `std::os::unix::fs::MetadataExt`'s times. The libc fork now declares `utimes`, `lutimes`,
      `suseconds_t`, `termios`, `winsize`, `TIOCGWINSZ` and the `select`/`fd_set` family, all of
      which the port's own C library already implemented; `minix-libc` gained `lutimes`, and
      VFS's `do_utimens` now honours `AT_SYMLINK_NOFOLLOW` with `PATH_RET_SYMLINK` instead of
      answering `EINVAL`; and `std::os::minix::fs::MetadataExt` gained `atime`, `mtime` and
      `ctime` with their `_nsec` fields (the port's `stat` carries whole seconds, so those are 0).
    - `touch -t`/`-a` go through `rustix::fs::utimensat`, whose minix arm returned `NOSYS` on the
      comment "nothing in the port's tree sets a timestamp through rustix", which is no longer
      true. It now calls `minix_std::fs::utime_flags`, and `futimens` likewise.
    - **That exposed a deviation: the port's `UTIME_NOW`/`UTIME_OMIT` were `-1`/`-2`.** MINIX
      3.3.0's `sys/sys/stat.h` says `(1 << 30) - 1` and `- 2`, which is also what `libc` and
      rustix declare for minix, so a caller passing the documented constant was read as an
      invalid nanosecond and answered `EINVAL`. VFS, `minix_std::fs`, MFS and ext2 now use the
      documented values, they are in `tools/c-include/sys/stat.h`, and ext2's test pins them.
    - `env` needs `execvp` and the `signal`/`sigprocmask` family. `nix` does not build for minix
      (its `Signal` enum and errno tables assume a Linux-shaped libc), so the applet has a minix
      arm over the port's libc. **It passes its own `envp`**: std's minix PAL keeps the
      environment in its own map, not in C's `environ`, so a `set_var` followed by a C `execvp`
      would silently lose the change, which is a trap anything else doing the same will hit.
      `minix-libc` gained `execvp` for C callers (`/bin:/sbin` when there is no `PATH`, the image
      having no `/usr/bin`), and `libc` gained `execve`/`execv`.

    `rm` and `chmod` are the remaining two, and are item 52.
    (`coreutils/Cargo.toml`, `coreutils/src/uu/env`, `coreutils/src/uucore/Cargo.toml`,
    `libc/src/minix/{terminal,event,time,process}.rs`, `crates/minix-libc`,
    `rustix/src/backend/minix/fs/syscalls.rs`, `rust/library/std/src/os/minix/fs.rs`,
    `crates/servers/src/vfs/{call,consts}.rs`, `crates/minix-std/src/fs.rs`,
    `crates/fs/src/{mfs,ext2}`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

52. **~~`rm` and `chmod` were outside the coreutils multicall~~: both are in it, on all three
    arches (2026-11-17).** The gate is `just test-coreutils-minix-<arch>`
    (`tools/smoke/coreutils-minix.tsv`, 31 steps), green on x86_64, riscv64 and aarch64. The
    applet half is small; the port's defects underneath it were not.

    - uucore's `safe_traversal` has a minix arm, `features/safe_traversal_minix.rs`, that stands
      a `nix`-shaped surface up over the port's C library: `OFlag`, `AtFlags`, `Mode`,
      `Uid`/`Gid`, `FchmodatFlags`/`UnlinkatFlags`, `FileStat = libc::stat`, a `Dir` over
      `fdopendir`/`readdir`/`closedir`, and `dup`/`open`/`openat`/`fstat`/`fstatat`/`fchmod`/
      `fchmodat`/`fchown`/`fchownat`/`mkdirat`/`unlinkat`. `Errno` is a raw `c_int`. The
      `O_PATH` question this entry used to raise is answered by the fix below: the port's
      `fchmodat` now honours `AT_SYMLINK_NOFOLLOW`, so `chmod_at`'s Linux-only
      `O_PATH`/`/proc/self/fd` fallback is never reached, and a non-Linux caller just gets the
      call's own error back.
    - `unlink(2)`/`rmdir(2)` failed for *every* caller, the port's own `/bin/rm` included:
      VFS's `do_unlink`/`do_rmdir` sent a null name and MFS then read a stale `cch[0]`, so a
      removal either missed or removed the wrong entry. Both now send the last path component
      (as `do_mkdir` did), `last_dir`'s vnode is checked to be a directory (`ENOTDIR`), and
      `fs_unlink` reads the directory inode, name grant and name length from the payload rather
      than from `cch[]`/`user_path`. This is the item 37 class.
    - `fchmodat` answered `ENOSYS` for any nonzero flags. VFS's `do_chmod` now reads the flags
      (message offset 28) and turns `AT_SYMLINK_NOFOLLOW` into `PATH_RET_SYMLINK` (other flags
      are `EINVAL`), `minix_std::fs::chmod_flags` carries them, and the libc shim passes them
      through. uucore's `safe_chmod_file` otherwise reports *every* failure as
      `PermissionDenied`, so a real errno had to be instrumented in the shim, not read from the
      message.
    - `chmod` also pulls `uucore::entries`, whose group half needs `getgrgid`/`getgrnam`/`struct
      group`. The port now has them: `crates/minix-std/src/group.rs` parses `/etc/group`
      (host-tested), `minix-libc` fills `struct group` and offers `getgrnam_r`/`getgrgid_r`/
      `getgrnam`/`getgrgid`, `tools/c-include/grp.h` is the C contract, and the image carries
      `/etc/group`. No applet in `feat_minix` resolves a group name yet, so the smoke step only
      asserts the file is readable (`head -1 /etc/group`); the lookups are groundwork for
      chgrp/chown.
    - **`std::io::Error::last_os_error` was meaningless on minix:** the PAL's `errno()` returned
      `0` unconditionally, so every failure printed "Unknown error 0". It now forwards
      `minix_std::errno()`.
    - `test -x` had a degraded minix fallback that answered `false` and then hung the shell. It
      is deleted: the generic unix arm works because `os::minix::MetadataExt` has `mode`/`uid`/
      `gid` and rustix has `geteuid`/`getegid`.

    **The gap this entry recorded is closed by item 53:** `fchownat` honours
    `AT_SYMLINK_NOFOLLOW` and `chgrp`/`chown` are in `feat_minix`.
    (`coreutils/src/uucore/src/lib/features/{safe_traversal,safe_traversal_minix,fs}.rs`,
    `coreutils/src/uu/test`, `coreutils/Cargo.toml`, `crates/minix-std/src/{fs,group}.rs`,
    `crates/minix-libc/src/c_sys.rs`, `crates/servers/src/vfs/call.rs`,
    `crates/fs/src/mfs/link.rs`, `crates/boot-image/src/{manifest,minixfs}.rs`,
    `rust/library/std/src/sys/pal/minix/io_error.rs`, `tools/c-include/{grp,dirent}.h`,
    `tools/smoke/coreutils-minix.tsv`, `Justfile`)

53. **~~`read_dir` returned nothing on minix, so every recursive std walk was a no-op~~:
    `chgrp` and `chown` are in the multicall on all three arches (2026-11-17).** The gate is
    `just test-coreutils-minix-<arch>` (`tools/smoke/coreutils-minix.tsv`, 42 steps), green on
    x86_64, riscv64 and aarch64.

    - **The std PAL's `ReadDir` parsed the wrong `getdents` record.** It read `d_ino` as a `u32`
      at 0, `d_reclen` at 4 and the name at 8, but MFS writes `d_fileno (u64 @0), d_reclen
      (u16 @8), d_namlen (u16 @10), d_type (u8 @12), d_name @13`
      (`crates/fs/src/mfs/protect.rs`), the layout `minix-libc`'s `readdir` already used. So
      `d_reclen` read as 0 and `read_dir` yielded `None` immediately. It now parses the real
      layout and slices to `filled` rather than the whole buffer.
    - **It did not filter `.` and `..`.** std's `read_dir` contract omits them (the unix PAL
      does), and MFS returns them; a walker such as `walkdir` therefore descended into `.`
      until the process table was exhausted (`sh: fork failed`). They are filtered now.
    - **`DirEntry::file_type` mapped MFS's `DT_UNKNOWN` (0) to no class.** MFS writes 0 rather
      than the inode's class, so `walkdir` never descended: its descent test is
      `file_type().is_dir()`. Unknown now falls back to `lstat`, which the entry's path allows.
    - **uucore's `FileInformation` compared the wrong identity on minix.** Its cycle guard used
      `len` + `mtime` as a stopgap, so two empty directories created in the same second
      compared equal and `chmod -R` stopped at the first level (a false cycle). It now compares
      `dev`/`ino` from `std::os::minix::fs::MetadataExt`, the same as the unix arm.
    - The `chgrp`/`chown` half: `minix-libc` gains `lchown`, a real `fchown` (it answered
      `ENOSYS`), and `fchownat` passes its flags through. `minix_std::fs` gains `chown_flags`
      (flags at 28) and `fchown`. VFS's `do_chown` now serves `VFS_FCHOWN` as well as
      `VFS_CHOWN`, turns `AT_SYMLINK_NOFOLLOW` into `PATH_RET_SYMLINK`, and treats `-1` as
      "leave this id alone" (it previously truncated both ids to 16 bits first, so `-1`
      became 65535). `tools/c-include/unistd.h` declares `lchown`.

    The smoke steps assert the `-v` line, use `--from` so a step only passes on ids the file
    actually has, chown a dangling symlink with `-h` (only the link's inode can change), and
    check the nested file after `chown -R`.
    (`rust/library/std/src/sys/pal/minix/fs.rs`, `coreutils/src/uucore/src/lib/features/fs.rs`,
    `coreutils/src/uucore/src/lib/features/perms.rs`, `coreutils/Cargo.toml`,
    `crates/minix-std/src/fs.rs`, `crates/minix-libc/src/c_sys.rs`,
    `crates/servers/src/vfs/call.rs`, `tools/c-include/unistd.h`,
    `tools/smoke/coreutils-minix.tsv`, `Justfile`)

54. **`groups` is in the multicall on all three arches (2026-11-17).** The gate is
    `just test-coreutils-minix-<arch>` (`tools/smoke/coreutils-minix.tsv`, 45 steps), green on
    x86_64, riscv64 and aarch64.

    - **`uucore::process::unix` is gated out for minix.** That module is built on `nix` (no
      minix arm) and POSIX timers, and only `timeout` uses its `ChildExt`; nothing in
      `feat_minix` does. The `process` feature itself stays on, because
      `entries::get_groups_gnu` needs `rustix/process`.
    - **`getgrouplist(3)` was declared inline in `entries.rs` and never defined.** It is now in
      `minix-libc`: the primary gid first, then every `/etc/group` entry whose member list
      names the user, without duplicates. `crates/minix-std/src/group.rs` grows the host-tested
      `user_groups` that builds the list, and `tools/c-include/grp.h` declares the C call. A
      `*ngroups` too small is answered with -1 and the required count, as POSIX says.
    - The image's `/etc/group` now puts `test` in `wheel`, so `groups test` exercises the member
      scan end to end and prints `test : test wheel`, not just the primary group.

    `stat`, the other near-term candidate, is still outside `feat_minix`: it pulls uucore's
    `fsext`, whose `statfs`/`strerror` half the port does not serve yet.
    (`coreutils/src/uucore/src/lib/features/process/mod.rs`, `coreutils/Cargo.toml`,
    `crates/minix-std/src/group.rs`, `crates/minix-libc/src/c_sys.rs`,
    `crates/boot-image/src/manifest.rs`, `tools/c-include/grp.h`,
    `tools/smoke/coreutils-minix.tsv`, `Justfile`)

55. **`id` is in the multicall on all three arches (2026-11-17).** The gate is
    `just test-coreutils-minix-<arch>` (`tools/smoke/coreutils-minix.tsv`, 50 steps), green on
    x86_64, riscv64 and aarch64.

    - **`uucore::libc` was re-exported only for non-minix targets.** `libc` had become a
      dependency for minix already (the signal arm and the panic hook use it directly), so the
      re-export is unconditional now. `id` uses `libc::getlogin` through it.
    - **`getlogin(3)` was declared nowhere for minix and defined nowhere at all.** The port has
      no utmp, so it is the real user's `/etc/passwd` name via `getpwuid(getuid())`; it is
      declared in `libc/src/minix/process.rs` and `tools/c-include/unistd.h`.
    - **Two `id` arms had no minix in their cfg lists.** `pline` (the standard passwd-line form)
      now applies, and `auditid` takes the no-op arm: minix has no audit, so the `audit` module
      is not compiled and no `getaudit` symbol is referenced.

    The default output prints ids as `uid=0(root)`, whose parentheses are ERE metacharacters,
    so the smoke expectations escape them (the harness matches an expectation as an ERE).
    (`coreutils/src/uucore/src/lib/lib.rs`, `coreutils/src/uu/id/src/id.rs`,
    `coreutils/Cargo.toml`, `libc/src/minix/process.rs`,
    `crates/minix-libc/src/c_sys.rs`, `tools/c-include/unistd.h`,
    `tools/smoke/coreutils-minix.tsv`, `Justfile`)

56. **`logname` and `whoami` are in the multicall on all three arches (2026-11-17).** The gate
    is `just test-coreutils-minix-<arch>` (`tools/smoke/coreutils-minix.tsv`, 52 steps), green on
    x86_64, riscv64 and aarch64.

    No new port surface: item 55's `getlogin` already serves both. `logname` calls `libc::getlogin`
    and prints it, and `whoami` is `uid2usr(geteuid())` through `entries`, which the port already
    had. `Cargo.toml` moves both into `feat_minix` (logname was in `feat_require_unix_core`,
    whoami in `feat_common_core`), and the excluded-set comment is updated.
    (`coreutils/Cargo.toml`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

57. **`install` is in the multicall on all three arches (2026-11-17).** The gate is
    `just test-coreutils-minix-<arch>` (`tools/smoke/coreutils-minix.tsv`, 61 steps), green on
    x86_64, riscv64 and aarch64.

    No new port surface: `install` copies through the same safe-traversal `openat` path `rm`
    uses, sets the mode with `fchmod` (item 52) and the owner with `fchown`/`fchownat` (item 53).
    The smoke steps check the executable bit, `-m 644`, `-d`, the `-v` line, and that `-o`/`-g`
    really changed the ids (a `chown --from` on the result).

    The fixture growing to 61 steps exposed two harness issues, fixed here: `test-coreutils-minix`
    forwarded a flat `boot-timeout=40` to every arch, overriding riscv64's and aarch64's 60, and
    those two consoles drop bytes mid-line under a burst on a long fixture. Their recipes now keep
    their own (120 s) budget and pace input with `FEED_PACE`; x86 keeps the default and does not
    flake.
    (`coreutils/Cargo.toml`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

58. **`mkfifo` is in the multicall on all three arches (2026-11-17).** The gate is
    `just test-coreutils-minix-<arch>` (`tools/smoke/coreutils-minix.tsv`, 65 steps), green on
    x86_64, riscv64 and aarch64.

    No new port surface: VFS's `do_mknod` and `minix-libc`'s `mknod`/`mkfifo` already existed, and
    `rustix`'s minix backend has `mknodat`, which `mkfifoat` (the applet's create call) builds on.
    The smoke steps assert `test -p` after both the default and an explicit `-m 600`, so the inode
    really is `S_IFIFO` and not just "the call returned 0".

    `mknod` stays out: it calls `nix::sys::stat::mknod`, and `nix` has no minix arm.
    (`coreutils/Cargo.toml`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

59. **`chroot` is in the multicall on all three arches (2026-11-17).** The gate is
    `just test-coreutils-minix-<arch>` (`tools/smoke/coreutils-minix.tsv`, 69 steps), green on
    x86_64, riscv64 and aarch64.

    VFS's `do_chroot` was implemented from the start but unreachable: `rustix`'s minix `chroot`
    answered `NOSYS`, `minix-std` had no sender, and `minix-libc` had no `chroot`. This adds
    `minix_std::fs::chroot` (VFS_CHROOT, path at 8/len at 16), points rustix's minix arm at it,
    implements the C `chroot` and declares it in `tools/c-include/unistd.h`. `chroot.rs` also
    needed minix in the `setgroups` `size_t` arm.

    The gate uses the no-op-root form, `chroot / /bin/coreutils echo ROOT-OK`, which exercises
    the syscall, the `set_current_dir("/")` and the exec after it, and the jail form,
    `install /bin/echo jail/echo` then `chroot jail /echo JAIL-OK`, which execs a binary written
    during this boot. The jail form used to trap on aarch64 only; that was item 60, and the two
    landed together.
    (`coreutils/Cargo.toml`, `coreutils/src/uu/chroot/src/chroot.rs`,
    `crates/minix-std/src/fs.rs`, `crates/minix-libc/src/c_sys.rs`,
    `rustix/src/backend/minix/process/syscalls.rs`, `tools/c-include/unistd.h`,
    `tools/smoke/coreutils-minix.tsv`, `Justfile`)

61. **`mknod`, `stat` and `stty` are in the multicall on all three arches (2026-11-19), so
    `feat_require_unix_core` is in `feat_minix` whole.** The gate is
    `just test-coreutils-minix-<arch>` (`tools/smoke/coreutils-minix.tsv`, 92 steps), green on
    x86_64, riscv64 and aarch64.

    `mknod` only needed its backend moved: it used `nix`, which has no minix support and no fork,
    and `mkfifo` had already shown the replacement — `rustix::fs::mknodat` over `VFS_MKNOD`
    (item 58). The node creation, the mode bits and the umask are `rustix`'s now, so `mknod`'s
    dependency block matches `mkfifo`'s and its `nix` dependency is gone. The scenario creates a
    fifo, a character device, a block device and a character device through `u` (the alias GNU
    accepts), and checks each with `test -p`/`-c`/`-b`.

    `stat` needed the half of `uucore::fsext` the port did not serve. MINIX has `statvfs(2)` and
    no `statfs`, so `fsext` gained a minix `StatFs` and `statfs()` over `rustix::fs::statvfs`
    (whose minix arm is `REQ_STATVFS`), a `FsMeta` impl whose ten answers are single fields, an
    empty `read_fs_list` (the same shape `aix`/`solaris` take: there is no mount list to read), and
    one filesystem-type id so `-f %t`/`%T` report `minix` rather than an `unimplemented!()`. The
    steps check `%F` for a regular file, a directory, a character device, a block device, a fifo
    and a symlink, `%A:%a:%U:%G` for the mode and the owner names, `%t:%T` for the device decode,
    and `-f %T` for the filesystem type.

    `stty` needed a termios surface: `nix`'s, which has no minix arm. Rather than rewrite
    `stty`, `coreutils/src/uu/stty/src/minixterm.rs` re-exposes the port's tty attributes in the
    shape `stty` already uses: the four flag groups with `contains`/`intersects`/`set`, a
    `control_chars` array indexed by `SpecialCharacterIndices`, and `tcgetattr`/`tcsetattr` over a
    borrowed fd, and both files reach it through `use crate::minixterm as nix;`. That adapter sat
    on `libc`'s `tc*` calls at first; item 62 moved it onto `rustix::termios`. The build treats
    minix as `bsd` for `stty` because the port's termios is NetBSD's: speeds are rates in
    `c_ispeed`/`c_ospeed`, not flag bits, which is the `u32`-speed path `stty` takes for a BSD.
    The steps print `-g`, ask `size` (a serial console has no window size, so `0 0`), read the
    whole `-a` listing, then change two flags with `cs8 -parity` and `sane` and print `-g` again:
    the save line differs, which is the write path and not just a read of the console's defaults.
    (`coreutils/Cargo.toml`, `coreutils/src/uu/mknod/Cargo.toml`,
    `coreutils/src/uu/mknod/src/mknod.rs`, `coreutils/src/uucore/src/lib/features/fsext/mod.rs`,
    `coreutils/src/uu/stty/Cargo.toml`, `coreutils/src/uu/stty/build.rs`,
    `coreutils/src/uu/stty/src/minixterm.rs`, `coreutils/src/uu/stty/src/stty.rs`,
    `coreutils/src/uu/stty/src/flags.rs`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

62. **`rustix::termios` has a real minix backend, so `stty` no longer talks to the C library and
    `terminal_size` is upstream again (2026-11-19).** Until now rustix's minix arm had no termios
    module: `crates/terminal_size` existed only as a `[patch.crates-io]` stand-in because clap's
    `wrap_help` asks `rustix::termios::{isatty, tcgetwinsize}`, and stty's `minixterm` re-exposed
    the tty server's attributes by calling `libc`'s `tc*` functions directly.

    `rustix/src/backend/minix/termios/` is the backend. `syscalls.rs` converts between
    `rustix::termios::Termios` and `minix_std::termios::Termios` field by field (never by layout)
    and issues `TIOCGETA`, `TIOCSETA`/`TIOCSETAW`/`TIOCSETAF` for the three `tcsetattr` actions,
    `TIOCGPGRP`/`TIOCSPGRP`, `TIOCDRAIN`, `TIOCFLUSH` (the queue selector is the `FREAD`/`FWRITE`
    mask), `TIOCSTOP`/`TIOCSTART` for `TCOOFF`/`TCOON`, and `TIOCGWINSZ`/`TIOCSWINSZ`. The three
    speed setters are assignments to `c_ispeed`/`c_ospeed`, since the tty server keeps a rate
    there rather than a bit field in `c_cflag`; a value that does not fit the server's `i32` is
    refused with `EINVAL` instead of wrapping. `cfmakeraw` clears and sets the same bits as the C
    library's. `isatty` asks `fstat` for a character device, not `tcgetattr`: VFS answers an ioctl
    it does not route with success, so a successful `tcgetattr` says nothing (`crates/minix-libc`
    made the same choice). `ttyname` answers `/dev/tty`. `tcgetsid` and `tcsendbreak` report
    `ENOSYS`, because the tty server has no session leader and no break request.

    `backend/minix/c.rs` gained the names `tools/c-include/termios.h` publishes: `NCCS` 20,
    `tcflag_t`/`speed_t`/`cc_t`, the `I*`/`O*`/`C*`/`L*` flags the front end's BSD shape exposes,
    the `V*` subscripts, the `TCSA*`/`TC*` values and the `B*` rates.

    `src/termios/types.rs` needed minix on the same arms as a BSD: `input_speed`/`output_speed`
    read the fields directly (no `speed::decode` table), `decode`/`encode` are compiled out, and
    `VSWTC` is absent while `VDSUSP`/`VSTATUS` are present. It also needed the port's header as the
    authority in the other direction: `IUTF8`, `OLCUC`, `TABDLY`/`TAB0`, `OFILL`/`OFDEL`, the
    `NL`/`CR`/`BS`/`FF`/`VT` delay groups and `CMSPAR` are excluded, because the header does not
    define them. `SpecialCodes` gained `as_bytes` and `from_bytes` so a libc-shaped adapter can
    carry the whole `c_cc` array, including the two indices the port does not name (7 and 19),
    which the `-g` line prints. `ioctl_tiocexcl`/`ioctl_tiocnxcl` are not offered for minix: the
    tty server has no exclusive-mode request, and an unrouted ioctl succeeds, so either one would
    lie.

    `coreutils/src/uu/stty/src/minixterm.rs` is now an adapter over rustix instead of a second
    implementation: flag bits come from rustix's `InputModes`/`OutputModes`/`ControlModes`/
    `LocalModes`, the control characters go through `SpecialCodes`, the speeds through
    `set_input_speed`/`set_output_speed`, and `tcgetattr`/`tcsetattr` plus `TIOCGWINSZ`/
    `TIOCSWINSZ` through rustix. It keeps the rustix `Termios` a `tcgetattr` returned as the mould
    for `tcsetattr`, because that type has no public constructor.

    `crates/terminal_size` and both `[patch.crates-io]` entries are gone. The published
    `terminal_size` 0.4.4 builds again, so clap's `wrap_help` gets its width from
    `tcgetwinsize`, and `isatty` keeps a pipe from being read as a terminal.

    Gates. `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `just check`,
    `just test-arches` (the 92-step coreutils fixture asserts the exact `-g` line before and after
    `cs8 -parity`/`sane` on x86_64, riscv64 and aarch64), `just image x86`,
    `sh tools/wasm-verify.sh` (46/46) and `just test-linux`.
    (`rustix/src/backend/minix/c.rs`, `rustix/src/backend/minix/termios/`,
    `rustix/src/termios/types.rs`, `rustix/src/termios/ioctl.rs`,
    `coreutils/src/uu/stty/src/minixterm.rs`, `coreutils/src/uu/stty/Cargo.toml`,
    `coreutils/Cargo.toml`, `Cargo.toml`)

63. **~~A thread's first text-page fault was never resolved after a second exec in one
    slot~~: user processes no longer outrank the servers (2026-11-20).** The fault was
    real and ordinary: `du`'s printer thread took a demand fault on a `.text` page, and the
    main thread waited for it in `std::sync::mpmc`'s `Backoff::spin_heavy`, a
    `thread_yield` loop. The fault was never handled because VM never ran. PM's fork path
    scheduled every child with `SYS_SCHEDULE` priority 0 ("same as boot procs", a comment
    left over from when boot processes were queue 0), while every server is on queue 7. A
    user process on queue 0 therefore preempted VM forever, and the printer's yield loop
    kept it there. Nothing was lost or misrouted, which is why the request-pool probe and a
    `-d int` trace both came back empty: the guest was not re-faulting, it was starved.
    Measured at the hang on x86_64: the CPU sits in `syscall_handler_c`'s serial drain on the
    printer's CR3, VM is runnable on queue 7 and never picked, and `PAGE_FAULT_INFO[p_nr 24]`
    holds the fault with no fill in flight. The earlier aarch64 reading fits: after a
    directory read more `.text` pages are cold, so the worker faults where before it found
    them present.

    `SYS_FORK` copies the parent's whole `Proc`, so the child already inherits the parent's
    priority (7). PM now passes -1 to `SYS_SCHEDULE`, and the kernel's `sched_proc` reads -1
    as "leave this field alone" for both priority and quantum, as C's `kernel/system.c:662`
    does; out-of-range values are rejected instead of stored.

    The fixture runs `du -b /etc/group` straight after the `env` steps, which is the exact
    sequence that hung, and the old "run `du` before `env`" ordering note is gone. The step
    failed before this change (the same two typed commands hung the guest) and passes now.
    Host tests: `test_sched_proc_keeps_the_inherited_priority_on_minus_one` fails on the old
    unconditional store, and `test_sched_proc_sets_priority` pins the set path.

    Verified in the guest on all three arches: the two-command reproducer that hung every
    time prints `39` and the path, and the 156-step coreutils fixture passes. Gates:
    `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `just check`,
    `just test-arches`, `just test-coreutils-minix` on the three arches, `just image` on the
    three, `sh tools/wasm-verify.sh` (83/83, 22/22, 46/46), `just test-linux`.
    (`crates/kernel/src/system.rs`, `crates/servers/src/pm.rs`,
    `tools/smoke/coreutils-minix.tsv`)

64. **Eighteen more applets are in `feat_minix`, so `ls`, `cp`, `mv`, `du`, `uname` and the
    small unix set run on all three arches (2026-11-19).** The gate is
    `just test-coreutils-minix-<arch>`, one 134-step boot of
    `tools/smoke/coreutils-minix.tsv`, green on x86_64, riscv64 and aarch64.

    `feat_minix` gained `ls`, `dir`, `vdir`, `cp`, `mv`, `expr`, `link`, `hostid`, `nice`,
    `date`, `dd`, `tty`, `dircolors`, `csplit`, `du`, `uname`, `arch` and `kill`, and the
    workspace `rustix` pin gained `minix`/`alloc` (`hostid` needs `rustix::system::uname`).
    Five applets needed a port fix rather than a feature flip:

    - `cp`/`mv` created FIFOs and special nodes through `nix`, which has no minix support.
      They now use `rustix::fs::mknodat` over `VFS_MKNOD` (the `mkfifo`/`mknod` pattern, items
      58/61), and `nix` is cfg-gated off for minix.
    - `dd`'s lcase/ucase conversion tables called `libc::tolower`/`toupper`, which the port
      does not have; it now uses ASCII helpers for minix and `libc` elsewhere.
    - `uucore::fs::canonicalize` pre-canonicalized the cwd with `dunce`, whose underlying
      `std::fs::canonicalize` is a PAL stub returning `Unsupported`; on minix that step is
      skipped, because `current_dir` is already absolute and the walk resolves symlinks.
    - `ls` computed `SystemTime::now() - Duration::new(31_556_952/2, 0)`, which panicked on
      riscv64 (the guest clock at the epoch). `recent_time_range(now)` returns
      `UNIX_EPOCH..=now` before the half-year mark, with two host tests.
    - `uname`/`arch` go through `platform-info`, which wants `Clone` on `libc::utsname`. The
      minix `utsname` is hand-written rather than declared with the `s!` macro, so it lacked
      the `Clone, Copy, Debug` every other backend's gets; it now derives them. Both read
      PM's uts table through the C library's `uname` (sysname `Minix`, nodename `minix`, the
      build's machine).

    VFS stripped a trailing separator only in C's `last_dir` (the port has
    `DO_POSIX_PATHNAME_RES` off), so `mkdir("x/")` left an empty last component and failed
    `ENOENT`. `vfs::path::strip_trailing_slashes` now trims and NUL-terminates after each
    path copy in `do_creat`, `do_link` (both names), `do_unlink`, `do_rename` (both),
    `do_mkdir`, `do_mknod`, `do_slink` and `do_rmdir`; a host test pins the rule.

    One boot at 512 MiB, not two. The split existed because the 256 MiB guest ran out of
    memory: x86's fb server carries a 128 MiB `GEM_ARENA` static
    (`crates/servers/src/fb.rs`) that the boot loader allocates with the image, so only
    about 25 MB is free at boot and the fixture's first pipeline fails with EPIPE. It is
    not an exec-count limit and not a full filp or process table. An exec did cost
    about a page each, but that was a leak, not a limit: `fpu::save` allocated the
    slot's FPU save area and nothing freed it, so every command kept one page after
    exit. `fpu::release` now frees it on each retirement path and 50 execs leave the
    free count unchanged; `.notes/memory_budget.md` has the before/after counts. At
    512 MiB the whole 134-step fixture passes on all three arches in one boot, and
    the gate drives that. `feed.sh` now writes four bytes per `sleep`
    instead of one (per-byte pacing is a process spawn each and made a long scenario
    take minutes under MSYS). The per-command read-cost ceiling moved 1120 to 1200
    because the multicall grew (1146 measured, one zone-sized request per added page),
    recorded on item 5.

    `du` hangs on aarch64 after any directory listing. That is a port defect, not a missing
    applet, and is item 63; the fixture runs `du` first because of it.

    Gates. `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `just
    check`, `just test-arches`, `just image x86`, `sh tools/wasm-verify.sh` and `just
    test-linux`.
    (`coreutils/Cargo.toml`, `coreutils/src/uu/{cp,mv,dd,ls}/`,
    `coreutils/src/uucore/src/lib/features/fs.rs`, `libc/src/minix/process.rs`,
    `crates/servers/src/vfs/call.rs`, `crates/servers/src/vfs/path.rs`,
    `tools/smoke/coreutils-minix.tsv`, `tools/smoke/feed.sh`, `Justfile`)

65. **~~`/proc` listed nothing but repeated entries~~: the indexed range is enumerated
    (2026-11-19).** `ls /proc` printed `hz` and then `uptime` once per process slot, and
    no PID directory at all. The root's PID directories are *indexed* children (their
    inode index is the process slot), and the port's `fs_getdents` had no branch for
    them. It skipped indexed children while counting ordinary ones and then passed
    `entry_pos - 2 - indexed` to `nth_child`, which for the first `indexed` positions is
    negative and returns the first ordinary child every time. The count matched the
    report: 25 `uptime` entries is 24 live slots plus one.

    `fs_getdents` now has C's two kinds of position (`libvtreefs/read.c:115`): positions
    `2..2+indexed` are looked up by index with the new
    `vtreefs::get_inode_by_index`, an index with no inode is skipped without stopping
    the walk, and only the positions after that are ordinary children. The record
    builder moved out to `build_dirents` so it can be asserted on the host.

    The same mistake had a second face: `construct_pid_entries` added a PID directory's
    files as ordinary children on every `getdents`, so a second `ls /proc/1` would list
    `status` twice. The files are now indexed children added once, which is C's
    `make_all_pid_entries` (`construct_indexed_tree`).

    `/bin/procfsprobe` grew a `list` field: it enumerates `/proc` with `getdents` the way
    `ls` does and requires `hz`, `uptime` and one directory per live process, each
    exactly once (a duplicate PID counts as an unexpected entry). `just test-procfs`
    therefore pins the listing, not only that the two files read. Host tests cover the
    enumeration order, the skipped index, resumption mid-directory, and the
    add-once rule for a PID directory.

    Verified in the guest: `coreutils ls -1 /proc` names 1 to 25, `hz` and `uptime`
    once each, and two listings of `/proc/1` both give one `status`. Gates:
    `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `just check`,
    `just test-arches`, `just image x86`.
    (`crates/libs/src/vtreefs/mod.rs`, `crates/fs/src/procfs/main.rs`,
    `crates/fs/src/procfs/tree.rs`, `crates/userland/src/procfsprobe.rs`,
    `tools/smoke/procfs.tsv`, `Justfile`)

66. **~~A reused process slot leaves its old `/proc/<pid>` directory behind~~: deletion is
    deferred and the PID directories are rebuilt in two passes (2026-11-19).**
    `vtreefs::delete_inode` freed the slot at once, so nothing could safely drop a
    directory VFS still held, and `construct_pid_dirs` only ever added, so a reused slot
    kept a stale `/proc/<pid>` inode and a reused pid could be handed the old directory by
    the name guard.

    `delete_inode` now marks the inode `I_DELETED`, clears its child and sibling links so
    neither name nor index reaches it, and defers the slot to `put_inode` when the
    reference count hits zero. A slot freed on the spot (count already zero) goes back
    through the new `free_inode_slot`, and `add_inode` reuses a free slot before it raises
    `INODE_COUNT`, which is now a high-water mark over a free list reset at
    `vtreefs_init`.

    `construct_pid_dirs` is C's two passes (`tree.c:213`): first delete a directory whose
    slot is not in use or whose name no longer matches `entry(slot).pid`, then add what is
    missing, keyed by `get_inode_by_index(root, slot)` rather than by name, so a reused
    pid gets a directory under the *new* slot.

    Host tests pin the behaviour:
    `deletion_unlinks_at_once_and_frees_after_the_last_reference` and
    `an_unreferenced_deletion_frees_its_slot_at_once` (`crates/libs/src/vtreefs/mod.rs`),
    plus `a_freed_slot_loses_its_directory` and `a_reused_slot_rebuilds_its_directory`
    (`crates/fs/src/procfs/tree.rs`, the last asserting `/proc/<newpid>/status` names the
    new pid). Gates: `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`,
    `just check`, `just test-arches` (test-procfs on all three arches),
    `sh tools/wasm-verify.sh`, `just test-linux`.
    (`crates/libs/src/vtreefs/mod.rs`, `crates/fs/src/procfs/tree.rs`)

67. **~~The wasm system trapped on `cat /proc/hz`~~: a file handler's kind is the top bit
    of its callback data (2026-11-19).** `cat /proc/hz` in the browser system stopped the
    machine: `RuntimeError: null function or function signature mismatch`, reported for
    procfs (slot 21).

    A procfs inode stores its handler in the vtreefs callback data, one `usize`, so the
    kind of handler shared it with the pointer: `FileData::Static` stored the pointer
    whole and `FileData::Dynamic` OR-ed in bit 0. That assumed a function pointer has an
    aligned low bit. On the three hardware arches it does. On wasm32 a function pointer
    is an index into the indirect-function table, with no alignment to spare, so
    `root_hz` landing on an odd index made a static file take the dynamic branch: the
    mask cleared the index to null (or aliased it onto the neighbouring entry) and
    `call_indirect` failed on the signature. It stayed latent because no wasm gate had
    read a static `/proc` file; the slot that changed in this batch moved the index.

    The tag is now `CB_DYNAMIC = 1 << (usize::BITS - 1)`, which is free on all four
    targets: userland code stays inside the low canonical range on x86_64, riscv64 and
    aarch64, and a wasm table index is small. `read_hook` masks it off before the
    transmute. A host test pins the encoding, but the host cannot see the collision, so
    the real gate is the guest.

    `tools/smoke/scenario.tsv` gained `/bin/cat /proc/hz > /dev/null && /bin/echo
    procfs-ok`. That scenario is read by `just image <arch>` on the three arches and by
    `tools/wasm-browser/run.js`, so all four targets now read a static `/proc` file from
    a userland command. With the old tag and that step added, the wasm harness trapped at
    16/22; with the fix it is 22/22 and the console shows `60`.

    Gates: `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`,
    `just check`, `just test-arches`, `just image x86`, `sh tools/wasm-verify.sh`
    (46/46, and 22/22 in `run.js`), `just test-linux`.
    (`crates/fs/src/procfs/main.rs`, `crates/fs/src/procfs/tree.rs`,
    `tools/smoke/scenario.tsv`)

68. **`nproc` is in `feat_minix`, and `test -t` is a real check (2026-11-19).** Two pieces
    were missing, both small because the machinery underneath already existed.

    `nproc`'s default path is `std::thread::available_parallelism`, which the minix PAL
    already answers with 1 (`rust/library/std/src/sys/thread/minix.rs`). Its `--all` path is
    `libc::sysconf(_SC_NPROCESSORS_CONF)`, and neither that name nor
    `_SC_NPROCESSORS_ONLN` was declared or answered: the libc fork gained both constants
    (`libc/src/minix/process.rs`) and `crates/minix-libc` answers both with
    `CONFIGURED_CPUS = 1`, which is the same number the PAL reports and the number the
    single-CPU kernel starts.

    `test -t` returned a hardcoded false on minix. It now asks rustix's minix
    `termios::isatty`, which reads the descriptor's file type, so both console streams answer
    true. The std PAL's `IsTerminal` is still false for every stream (it predates any tty
    check, and fixing it means a toolchain rebuild); `nohup` is the next applet that needs it
    and carries its own minix arm when it lands.

    The fixture gained `nproc`, `nproc --all`, `nproc --ignore=5`, the `OMP_NUM_THREADS`
    override through `env`, and the two `test -t` lines. 141 steps now, green on all three
    arches with `just test-coreutils-minix-<arch>`.

    The multicall growing moved `KNOWN_ISSUES.md` item 63's window back onto x86_64, which is
    why the fixture runs `du` before its `env` section: that item has the two-step reproducer
    and the pool probe result.

    Gates: `just test-coreutils-minix` on x86_64, riscv64 and aarch64 (141 steps each),
    `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `just check`,
    `just test-linux`.
    (`libc/src/minix/process.rs`, `crates/minix-libc/src/c_sys.rs`,
    `coreutils/Cargo.toml`, `coreutils/src/uu/test/src/test.rs`,
    `coreutils/src/uu/test/Cargo.toml`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

69. **~~Opening a character device with `O_CREAT` skipped `cdev_open`~~: FIXED
    (2026-11-19).** `do_creat` now runs the same `S_IFCHR` block as `do_open`: `cdev_open`,
    the clone minor in `filp_dev`, `filp_dgram`, and the `S_IFBLK` block beside it. It sits
    after the existing-file permission and truncation checks and before the filp, so every
    later read, write, ioctl and close reaches the device's own driver instead of major 0.
    Measured after: `coreutils echo X > /dev/tty00` fails `ENXIO` (err 6) instead of
    succeeding, and `> /dev/null` reaches the memory driver. The guest also shows the
    difference this exposed: `> /dev/tty00` was reporting success and discarding the bytes.
    (`crates/servers/src/vfs/call.rs`)

70. **~~There is no memory driver~~: `/sbin/memory` serves `/dev/null` and `/dev/zero`
    (2026-11-19).** `crates/servers/src/memory.rs` is a CDEV server over
    `drivers::storage::memory`, at `MEM_PROC_NR` (3): `BOOT_PROCS_ALL` and
    `INITRAMFS_BINS` name it, the boot suite's four process lists carry it, VFS maps major 1
    (`MEMORY_MAJOR`) to it, and both wasm harnesses spawn it at slot 3. Its protocol is the
    synchronous inline one VFS already uses for `net`/`input`: a read's bytes at payload[0]
    with the count as the reply, a write's chunk at `CDEV_BUF_OFF`. `CDEV_SELECT` answers
    both ops ready; `CDEV_IOCTL` is `EINVAL`, because VFS treats an unrouted ioctl as
    success and a zero here would claim `/dev/null` is a terminal.

    `/dev/mem` and `/dev/kmem` answer `ENXIO` at open. `memory::mem_read` casts the offset
    straight to a pointer, which is only meaningful where the driver's VA equals the
    physical one; C maps the pages with `vm_map_phys` and the port has no such call, so
    serving them would hand a user process a wild read.

    `/dev/zero` is a node now. It is last in `DEVICES`, like `/dev/uds` and the render node,
    so the inode numbers the layout tests pin do not move; the inode-bitmap test's count
    grew by the one node.

    Measured in the guest: `cat /dev/null` exits immediately, `dd if=/dev/zero | od` reads
    zeros, writes to either are taken, and `stat /dev/zero` reports a character device.
    `nohup` followed (item 72). Gates: `just test-arches`, `just test-boot` on all three
    arches, `just image` on all three, `sh tools/wasm-verify.sh` (83/83 boot, 22/22 run,
    46/46 page), `just test-coreutils-minix` on all three (146 steps).
    (`crates/servers/src/memory.rs`, `crates/servers/src/bin/memory.rs`,
    `crates/servers/src/vfs/main.rs`, `crates/boot-image/src/manifest.rs`,
    `crates/boot-image/src/minixfs.rs`, `crates/kernel-boot/src/{lib,boot_test}.rs`,
    `crates/kernel/src/tests.rs`, `crates/wasm-servers/src/lib.rs`,
    `tools/wasm-servers/boot.cjs`, `tools/wasm-browser/host.js`)

72. **~~The libc and rustix forks gave the minix `O_*` flags a different set of values
    from the port's ABI~~: ALIGNED, and `nohup` is in `feat_minix` (2026-11-19).**
    `tools/c-include/fcntl.h`, `minix_std` and VFS all use one set (`O_APPEND` 0o10,
    `O_CREAT` 0o1000, `O_TRUNC` 0o2000, `O_EXCL` 0o4000, `O_NONBLOCK` 0o4). The libc fork
    and `rustix/src/backend/minix/c.rs` still carried MINIX 3.3.0's header values
    (`O_CREAT` 0o100, `O_TRUNC` 0o1000, `O_APPEND` 0o2000), which `minix_std::fs::open`
    reads to choose between `VFS_OPEN` and `VFS_CREAT`. The visible effect was
    `rustix::fs::open(path, CREATE|APPEND)` answering `ENOENT` because `O_CREAT` was not
    recognised at all. Both forks now carry the port's values, with the non-kernel flags
    (`O_DIRECTORY`, `O_NOFOLLOW`, ...) on distinct bits.

    `nohup` is in `feat_minix` and works: it opens `/dev/null` for stdin (item 70), ignores
    `SIGHUP`, and appends to `nohup.out` when stdout is the console. It keeps one minix arm
    of its own, calling `rustix::fs::open` for the nohup file, because the std PAL still
    drops `O_CREAT` for append (item 71); remove that arm when the PAL is fixed.

    The fixture gained the `nohup` steps (146 steps). `tee -a` is still broken by item 71
    and is not in the fixture.
    (`libc/src/minix/fs.rs`, `rustix/src/backend/minix/c.rs`,
    `coreutils/Cargo.toml`, `coreutils/src/uu/nohup/`,
    `tools/smoke/coreutils-minix.tsv`, `Justfile`)

73. **`hostname` is in `feat_minix`, and the machine name has one home (2026-11-20).**
    The applet's `hostname::get`/`set` reach the C library's
    `gethostname`/`sethostname`, and only `gethostname` existed, returning a hardcoded
    "minix" that nothing could change. C keeps the name in `/etc/hostname.file`:
    `sethostname` writes it through a temporary file and a rename, `gethostname` reads it,
    and `uname(3)` reads it last so the file overrides PM's nodename
    (`minix/lib/libc/gen/{gethostname,sethostname,uname}.c`).

    The port now does the same. `gethostname` reads the file, `sethostname` writes 0644
    through `/etc/hostname.tmp` and renames it over the name file, and `uname` lets the
    file replace `UTS_NODENAME` when it is present (a missing file keeps PM's name, as C
    does). `sysconf(_SC_HOST_NAME_MAX)` answers 255, and the image ships
    `/etc/hostname.file` with `minix`, the name PM reports, so `hostname` and `uname -n`
    agree from the first boot. The libc fork declares `sethostname` and
    `tools/c-include/unistd.h` declares it too, so the C header contract and the export
    move together (the image file shifts the device inodes by one, which the two layout
    tests now pin).

    The fixture gained the read, the `-s` short form and two writes (the second renames
    over an existing file), each followed by `uname -n`, then a write that restores
    `minix`. `uptime` was the other candidate and is not in this batch: `get_loadavg`
    needs `/proc/loadavg`, which needs `GET_LOADINFO` (item 7 and `.notes/procfs.md`), and
    `get_nusers` needs utmp; a constant load average would be a placeholder.

    Verified in the guest on all three arches. Gates: `cargo test --workspace`,
    `cargo clippy --all-targets -- -D warnings`, `just check`, `just test-arches`,
    `just test-coreutils-minix` (x86_64, riscv64, aarch64), `just image` on the three
    arches, `sh tools/wasm-verify.sh` (83/83, 22/22, 46/46), `just test-linux`.
    (`crates/minix-libc/src/lib.rs`, `crates/minix-libc/src/c_sys.rs`,
    `libc/src/minix/process.rs`, `tools/c-include/unistd.h`,
    `crates/boot-image/src/manifest.rs`, `crates/boot-image/src/minixfs.rs`,
    `coreutils/Cargo.toml`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

74. **`timeout` is in `feat_minix`, with its own platform arm over the port's C library
    (2026-11-20).** uucore's `ChildExt`, the wait-with-timeout `timeout` uses, is built on
    `nix` and POSIX timers, and neither exists here; `uucore::process` already said the
    minix arm belongs to the applet, as `env`'s signals do. The arm is
    `src/uu/timeout/src/platform/minix.rs`: it blocks the wait set, arms `alarm(2)`, and
    loops on `sigsuspend` plus a non-blocking `Child::try_wait`, taking the signal number
    from a recording handler. `wait_or_timeout` moved into each platform module so
    `timeout.rs` names no platform type.

    Two port limits shape it. There are no process groups (`setpgid` is a PM call the port
    does not have), so the child stays in the caller's group and `send_signal_group` is a
    no-op; signalling the group would reach `timeout` and the shell. And the std PAL does
    not run `pre_exec` closures, so the mask is blocked after the spawn rather than in the
    child: the command starts with the mask the shell gave `timeout`. `alarm(2)` makes the
    timeout whole-second. `--preserve-status` cannot report a signalled child's signal
    because minix's `std::process::ExitStatus` exposes no `ExitStatusExt`; it reports the
    generic timeout status instead, and recovering it needs that trait in the std PAL
    (a bootstrap batch, item 71's neighbourhood).

    The fixture gained five steps: a run that finishes, `&&` proving a zero status,
    `timeout 0`, and one killed run per default and KILL signal, each followed by a command
    that proves the guest is back at its prompt (the shell has no `;`, `||` or `$?`). The
    applet only returns after signalling and reaping the child, so a signal that failed to
    kill would hang the step. Verified on all three arches. Gates:
    `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `just check`,
    `just test-coreutils-minix` on the three arches, `just image` on the three,
    `just test-linux`. (`coreutils/src/uu/timeout/src/platform/minix.rs`,
    `coreutils/src/uu/timeout/src/platform/{mod,unix,windows}.rs`,
    `coreutils/src/uu/timeout/src/timeout.rs`, `coreutils/Cargo.toml`,
    `libc/src/minix/time.rs`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

75. **`more` is in `feat_minix`, with its own terminal surface over the console
    (2026-11-20).** The blocker was `crossterm`'s: its `events` feature selects `mio`, and
    `mio` has no minix arm (no `From<UnixStream> for OwnedFd`, no
    `IoSourceState`/`Selector`/`Waker`, and no `pthread_mutex_t`/`pthread_cond_t` in the libc
    fork). What a pager needs from a terminal is far smaller than what `mio` provides: the ANSI
    sequences for the alternate screen, the cursor and erasing, the console's size, raw mode,
    and a decoder for the bytes on standard input.

    `src/uu/more/src/minixterm.rs` is that surface in crossterm's shape (`Command`,
    `QueueableCommand`, `ExecutableCommand`, `terminal`, `cursor`, `style`, `event`), and
    `more.rs` reaches it through `use crate::minixterm as crossterm;`, so every other line of
    the applet is upstream's and `crossterm` moved to a `cfg(not(target_os = "minix"))`
    dependency. The decoder names the keys the applet's match arms name, keeps the sequences
    the console can send (arrows, `PageUp`/`PageDown`, `Home`/`End`, `Enter`, `Backspace`,
    `Tab`, `^A`-`^Z` as `Char`+`CONTROL`, UTF-8), and consumes a private CSI sequence whole.

    Three details are the port's own. Raw mode is a no-op when standard input is not a
    terminal, where crossterm answers `ENOTTY`: there is no line discipline to switch off, and
    failing there would stop the pager running from a script. Keys are read through std's
    standard input, the only handle that reaches the console (descriptor 0 is the kernel's
    console path until the shell redirects it, and `rustix` and std both go to VFS directly for
    descriptors), and every byte is moved into a queue the module owns, because std's input is
    buffered: one read can bring back an escape sequence or a burst of keys, and a `poll` of
    the descriptor would then say "nothing" while keys were still held.

    The wserver console model gained the private-sequence rule it was missing: it ended a
    sequence at the `?`, so `ESC[?25l` printed `25l` on the screen. It now marks the sequence
    private and drops it whole, with a host test that fails without the change (measured: the
    row became `a25l1049hb`).

    Two defects surfaced and were recorded rather than fixed in that commit, because neither is
    in the applet: item 76 (the std PAL's `IsTerminal` answered false for every stream, so
    `more` took its pipe output path with a console stdout) and item 77 (the tty reported a zero
    window size, so a page without `-n` was one line). Both are fixed now, which is what turns
    the fixture's console step into the alternate-screen path and its page length into the
    console's own 24 rows. Item 78, the riscv64 three-stage
    pipeline fault, is why the fixture's page goes to a file.

    The scenario gained ten steps: a 100-line file, two key files (one byte, and a space
    followed by `q`), and three pager runs with the keys piped in (a pager holds the console,
    and this harness only types when the shell is back at its prompt). Two runs write the page
    to a file and count it with `wc -l`: three lines for `-n 3` (the applet adds one for the
    status bar), and six when `space` pages down before `q` quits, which is also the case the
    key queue exists for, since both bytes arrive in one read. The third draws on the console
    and proves the exit status by writing the next command's output to a file that a further
    step reads. 173 steps, green on all three arches.

    Gates: `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `just check`,
    `just test-coreutils-minix` on x86_64, riscv64 and aarch64, `sh tools/wasm-verify.sh`.
    (`coreutils/src/uu/more/src/minixterm.rs`, `coreutils/src/uu/more/src/more.rs`,
    `coreutils/src/uu/more/Cargo.toml`, `coreutils/Cargo.toml`,
    `crates/servers/src/console.rs`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

76. **`IsTerminal` answers for the console: the std PAL reads the descriptor's file type
    (2026-11-20).** The stub in `rust/library/std/src/sys/pal/minix/is_terminal.rs` returned
    `false` for every stream, on the belief that the kernel exposed no `isatty`. It does not
    need one: `fstat` answers the file type, which is exactly what the C library's `isatty`
    reads, and VFS's habit of answering an ioctl it does not route with success is why the file
    type is the right question (a request aimed at the terminal would call a pipe a terminal).
    The function now takes the descriptor the way the unix PAL does (`&impl AsFd`) and answers
    `st_mode & S_IFMT == S_IFCHR`, so both console streams are terminals and a redirect to a
    file or a pipe is not.

    `more` is the applet that depended on the answer, and it now takes its tty path with a
    console stdout. The fixture's console step shows the whole of it in the log:
    `ESC[?1049h ESC[?25l ESC[2K`, the three `\r`-prefixed page lines, `ESC[7m` around the
    status bar with `ESC[0m` after it, then `ESC[?25h ESC[?1049l` on exit. The page-count steps
    are unchanged, because their stdout is a file and `is_terminal` is false there.

    What the step cannot cover is raw mode: it needs keys typed at the console, and a pager
    holding the console cannot be typed into by this harness (the same limit item 75 records),
    so in that step `enable_raw_mode` takes its redirected-stdin no-op. With a console stdin,
    which is a user running `more file` at the shell, it is the real path.

    Anything else that asks `IsTerminal` follows, since the answer is no longer a constant:
    clap's colour choice and uucore's diagnostic carets would now see a terminal on the console.
    Nothing in the scenario compares coloured output, and the gate's "a tool reported an error"
    grep stayed clean, so no step depended on the old answer.

    Gates after `just bootstrap all`, which rebuilt std for x86_64, riscv64, aarch64 and
    wasm32-minix: `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`,
    `just check`, `just test-arches`, `just test-coreutils-minix` on the three arches (173 steps
    each), `just image x86`, `sh tools/wasm-verify.sh` (83/83, 22/22, 46/46).
    `just verify-stage1` checks the *published* stage1 asset and runs on Linux/WSL only, so it
    was not run here; the toolchain was built from the fork's sources instead.
    (`rust/library/std/src/sys/pal/minix/is_terminal.rs`,
    `tools/smoke/coreutils-minix.tsv`)

77. **A console line reports the console's geometry, so a page has a length (2026-11-20).**
    `TIOCGWINSZ` is how a full-screen program learns how big its terminal is, and every line
    here answered `0 0`, because the reference's `winsize_defaults` is all zeroes and
    `tty_init` assigns it (`minix/drivers/tty/tty/tty.c:126,773`). `more` takes its page length
    straight from `terminal::size()`, so a zero answer was one line per page.

    A console line now answers 24x80, and the numbers have one home: `tty::CONSOLE_ROWS` and
    `tty::CONSOLE_COLS` are what the console's screen model sizes its window from
    (`console.rs`'s `ROWS`/`COLS` now alias them), so what a front end draws and what a program
    is told cannot drift apart. They are the numbers the shell already assumes: its line editor
    blanks a row with `COLS - 1` spaces.

    It is a deliberate deviation from MINIX 3.3.0, whose console answers zero, recorded with its
    reason in `.notes/tty.md`: the port composes the console's cells, so it knows the number,
    where a zero answer leaves the program to guess (NetBSD's `more` falls back to 24, uutils'
    does not). It is not the serial host terminal's size, which QEMU's stdio chardev never tells
    the guest, so a host window that is 200x50 sees a pager page 23 lines.

    A pty slave still answers zero until its master sets a size, which is where the reference
    leaves it: that number is the emulator's, and `wterm` sends `TIOCSWINSZ` from its own grid
    before it forks the shell. `tty_init` resets every line's size now, and closing a console
    line's last descriptor restores the console geometry rather than zero.

    `stty size` prints `24 80` in the fixture, on all three arches (it printed `0 0`, and the
    scenario pinned that with a comment saying the console had no window size). The page length
    itself is not asserted from the fixture: `more` only asks the console for its size when its
    stdout is the console, and a pager holding the console cannot be typed into by the harness.
    `ls`'s pipe-stdout steps are unaffected, and their comment no longer claims the zero.

    Gates: `cargo test --workspace` (the new `test_console_reports_the_console_geometry` fails
    on the old answer, `left: 0, right: 24`, and `test_do_close_resets_state` now pins the
    restore), `cargo clippy --all-targets -- -D warnings`, `just check`, `just test-arches`,
    `just test-coreutils-minix` on x86_64, riscv64 and aarch64 (173 steps each),
    `sh tools/wasm-verify.sh` (83/83, 22/22, 46/46).
    (`crates/servers/src/tty.rs`, `crates/servers/src/console.rs`, `.notes/tty.md`,
    `tools/smoke/coreutils-minix.tsv`)

71. **~~The std PAL dropped `O_CREAT` whenever append was set~~**: FIXED (2026-11-20). The
    PAL's `get_creation_mode` returned `0` for any `(_, true)` pair, so
    `OpenOptions::new().create(true).append(true)` opened with `O_APPEND` and no `O_CREAT`;
    `minix_std::fs::open` sent `VFS_OPEN`, and a file that did not exist answered `ENOENT`
    (`tee: app.txt: No such file or directory`). The minix copy now mirrors upstream unix's
    three arms: `(false, false)` rejects create/truncate/create_new, `(_, true)` rejects
    only `truncate && create_new`, and the four-way creation table is unchanged.
    `nohup`'s minix-only `open_output_file` arm (a direct `rustix::fs::open`) is gone, so it
    uses the shared unix arm on the std path like every other applet.

    The PAL is compiled into the toolchain, so the fix needs `just bootstrap all` before
    anything can observe it. With the rebuilt stage1, `cat src.txt | tee -a app.txt` creates
    the file; the same probe then exposed item 80, because the second run overwrote the
    first.
    (`rust/library/std/src/sys/pal/minix/fs.rs`, `coreutils/src/uu/nohup/src/nohup.rs`,
    `coreutils/src/uu/nohup/src/platform/unix.rs`)

80. **~~VFS ignored `O_APPEND`, so an append wrote at the descriptor's position~~**: FIXED
    (2026-11-20). `write_fd` took every write's position from `filp_pos` and never looked at
    `filp_flags`, so a file opened with `O_APPEND` wrote at offset 0 and `tee -a` overwrote
    it on each run (`wc -l` answered 2 where 9 was expected). Both `do_open` and `do_creat`
    record the flag in the filp, so nothing was lost at open: the write path was the whole
    of it.

    `append_position` now chooses the position: a regular file whose filp carries `O_APPEND`
    writes at the vnode's size, while `pwrite` keeps its own explicit offset (POSIX says the
    flag does not apply to it). `grow_cached_size` then advances the cached size from the FS
    reply, which is what the *next* append through the same descriptor reads; without it a
    second chunk would land back at the size the file had when it was opened. The two
    mirror `rw_chunk`/`read_write` in `minix/servers/vfs/read.c`.

    Found while fixing item 71, where the create half made the first `tee -a` succeed and
    the second silently overwrite it. Pinned by the `tee -a` steps in the coreutils fixture
    (2 lines, then 9, then `tail -1` answering `7`) and by two host tests,
    `append_writes_start_at_the_end_of_the_file` and `an_append_write_grows_the_cached_size`.

    Gates: `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`,
    `just check`, `just test-coreutils-minix` on x86_64, riscv64 and aarch64,
    `just test-arches`, `just test-linux`.
    (`crates/servers/src/vfs/call.rs`, `tools/smoke/coreutils-minix.tsv`)

82. **~~A directory stopped growing at one block, and the create that needed the next one
    reported ENOENT~~**: FIXED (2026-11-21). `search_dir(ENTER)` writes a new entry at the
    first free slot of the block the scan stopped in, then grows the inode's `i_size` to
    cover that slot. It recorded the slot by its index *within the block* and compared that
    with `old_slots`, which counts from the directory's first slot: equal for the first
    block, wrong for every later one, so from the second block on `i_size` never grew. The
    entry was written; the LOOK_UP that follows a create (`do_creat` resolves the path
    again after `req_create`) bounds its scan by `i_size` and could not see it, and answered
    ENOENT for a file that existed. Every later create wrote its entry into the same second
    block and then failed the same lookup.

    Measured in the guest before the fix: a fresh directory took 64 files, its 65th (the
    first in a second block) worked, and the 66th onward failed with "No such file or
    directory" while `ls` listed 102 entries in a directory whose `i_size` said 65 slots.
    The first reading of this, that `new_block` had returned null with a stale `err_code`,
    was wrong: `new_block` was fine, and the size bookkeeping downstream of it was not.

    `written_slot` is now the directory-wide slot (`block base slot + index in block`), and
    an `assert_eq!` pins the extension branch's premise that the new block starts where the
    scan stopped. C has no such bookkeeping to get wrong: it writes through the `dp` its
    scan found and sizes the directory by the global `new_slots`.

    The image's `INODES` went from 256 to 512 in the same change: the smoke run reached 256
    inodes while creating the 72 entries that prove the fix, and the 66th was refused with
    `ENOSPC`. `named_files` in the image tests spreads its payload over `/bin` and `/etc`
    for the same reason (one directory stops at the builder's seventh zone).

    Pinned by `test_search_dir_enter_keeps_growing_size_in_a_second_block` (red before the
    fix: `i_size` 4160 where 4224 is required) and by the `many/` steps in
    `tools/smoke/coreutils-minix.tsv`, which create 72 entries in one directory and count
    them back.

    There is no second bug waiting here: the guest smoke runs `df`, `ls`, `cp`, `mv`, `rm`,
    the link and install paths, and the 72-entry directory on all three arches.
    Gates: `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`,
    `just check`, `just test-coreutils-minix` and `just test-boot` on all three arches,
    `just test-qemu` and `just test-procfs` on x86_64.
    (`crates/fs/src/mfs/path.rs`, `crates/boot-image/src/minixfs.rs`,
    `tools/smoke/coreutils-minix.tsv`)

83. **~~The cross-built LLD links a program whose loadable text differs from the host LLD's, and
    the result hangs~~**: FIXED (2026-11-22). The guest's `ld.lld` 23 produced a file with the same
    size, ELF header and program headers as the host's link of the same four inputs, but only the
    first 19 pages (`0x13000`) and the final page of the file held the linker's bytes; the 126
    pages between them were zeros. The program therefore hung in `_start`.

    The loss was not in the link. The guest's `/tmp/a` was extracted over the console as base64
    (md5 verified on both sides) and diffed against the host link, which reproduces the cited
    `20b86186…` for the first segment byte for byte. In the same image, `write(2)` of the whole
    596,536 bytes round-trips, a `MAP_SHARED` mapping filled with those exact bytes by `memcpy`
    round-trips, a 3.6 MiB read-only mapping of `libc.a` matches `read()` page for page, and the
    result does not depend on `close`/`rename` ordering, on `-m 512M` versus `-m 1024M`, or on the
    run (two links in one boot are identical). So the primitive was sound and the linker's output
    mapping was not reaching the file.

    The cause is VM's file-page cache. `vm/writeback.rs` writes a released writable `MAP_SHARED`
    region back by scanning the *cache*, and `vm/cache.rs` was a fixed 4096-entry (16 MiB) table
    whose entries are evictable only when `pb_count <= 1 && !dirty`, i.e. never while a process
    maps them. When the table is full of such pages, `insert_entry` returns without caching the
    new page at all, and the fault path maps it privately: the stores land in a frame no writeback
    can find, and the file keeps its old (zero) bytes with no error. `ld.lld` is a 54 MiB binary
    that also reads a 3.6 MiB `libc.a`, so its own exec pages filled the table and the output
    mapping's pages beyond the first 19 could not be admitted. That is exactly the observed
    shape: a correct prefix, zeros after it, and a final page that got in when a slot freed.

    Raising `CACHE_CAPACITY` to 32768 (128 MiB) makes the guest link byte-identical to the host's
    (`c8047eec200383090e3cf5479b981f63`) and `/tmp/hello` prints `hello from C`. MINIX C has no
    ceiling here at all: its cache entries come from `malloc` and are bounded only by memory. The
    invariant is now written down at the constant, and an admission that cannot be satisfied is
    reported once (`VM: cache is full, a file page is not cached`) instead of silently dropping a
    write, which is what let this look like a linker bug.

    Remaining risk, deliberately recorded: the writeback still enumerates only cached pages, so a
    working set that exhausts even this ceiling loses the same way, now visibly. The end state is
    a cache that grows with demand, or a writeback that enumerates the retiring region's page
    tables instead of the cache. (`crates/servers/src/vm/{cache,writeback}.rs`,
    `.notes/toolchain_in_os.md`, `target/toolchain/x86` for the staged root.)

85. **~~A program cannot learn its own executable's path~~**: `/proc/self/exe` and
    `/proc/<pid>/exe` exist (2026-11-22). PM copies the path `execve` was given into
    `MProc.mp_exec` (via `sys_vircopy` from the caller, before the exec commits) and hands it
    out in the `SI_PROC_TAB` record as `ProcTabEntry.exec`. procfs serves
    `/proc/<pid>/exe` as a symlink to it, answering `ENOENT` when PM has none (a boot
    process), and `/proc/self` as a symlink to the caller's own `/proc/<pid>`, built from the
    endpoint VFS passes with each lookup and readlink. VFS now carries that endpoint in
    `REQ_LOOKUP` (payload[28]) and `REQ_RDLINK` (payload[24]).

    Two pieces of vtreefs were needed and are general, not procfs-specific. An absolute
    symlink target found *mid-path* now writes the expanded path back through the lookup
    grant and answers `ESYMLINK` with the resume offset and the symlink count, which is what
    lets `/proc/self/exe` restart from the root; and the hook's own errno is propagated
    instead of every failure being folded into `EINVAL`. The rdlink hook also refreshes PM's
    process table first, because `self` is a static root entry: its lookup is a hit, so no
    lookup miss would ever have fetched the table the target depends on.

    Gate: `just test-procfs <arch>` now requires `self=ok exe=ok name=ok` (the probe reads
    `/proc/self`, `/proc/self/exe` and `/proc/self/status`), and the guest toolchain reads
    `/proc/self/exe` in `just test-toolchain-x86`. PM also sets `mp_name` from the recorded
    path, as C takes it from VFS's `progname`, so `status`'s `Name:` follows the program instead
    of the name inherited at fork. What this does *not* fix is clang's own lookup: LLVM's
    `getMainExecutable` does not consult `/proc/self/exe` for this target, which item 86
    records. (`crates/servers/src/{pm.rs,vfs/request.rs}`, `crates/fs/src/procfs/`,
    `crates/libs/src/vtreefs/mod.rs`, `.notes/procfs.md`)

87. **~~MFS's in-core inode table was too small for an in-guest compiler~~**: FIXED (2026-11-22). `NR_INODES` was 512, sized for a boot workload. An in-guest `clang++` of LLVM's FileCheck keeps every included header's inode alive for diagnostics and exhausted the table; `get_free_inode` answered `ENFILE`, which surfaced first as a header "not found" and then as a failed open of the output file. The table is now 2048 with a 256-bucket hash, costing about 240 KiB of MFS BSS, and the offsets in `mfs_global_layout_offsets` moved with it. (`crates/fs/src/mfs/consts.rs`, `crates/fs/src/mfs/glo.rs`, `.notes/toolchain_in_os.md`)

88. **~~`assert` in a C++ translation unit did not link~~**: FIXED (2026-11-22). `tools/c-include/assert.h` declared `__assert_fail` with three arguments and no C linkage. libc++'s `<cassert>` includes that header from C++, so the call was mangled to `_Z11__assert_failPKcS0_i`, while `libc.a` exports the glibc-shaped four-argument `__assert_fail`; the FileCheck link stopped with an undefined three-argument symbol. The declaration is now `extern "C"` and takes `__func__`, matching the export. `cargo xtask check headers` compares names only, so it did not catch the mismatch. (`tools/c-include/assert.h`)

93. **~~`libc::stat` was 24 bytes smaller than the C `struct stat`~~**: FIXED (2026-11-24).
    `tools/c-include/sys/stat.h` ends with three `struct timespec` members, so the struct is 112
    bytes, and `minix-libc`'s `fill_c_stat` writes all 112. The `libc` crate declared the same tail
    as three bare `i64`s, making its `stat` 88 bytes, so **every** Rust caller that handed one to
    `stat`/`lstat`/`statat` had 24 bytes written past the end of its buffer. The overflow was
    latent for as long as it landed on padding; the in-guest `rustc` work changed `minix-libc`
    enough to move the layout, and on riscv64 the clobbered slot was `safe_traversal`'s `DirFd`, so
    `coreutils chmod -R` reported `fchmodat` failures against a descriptor that was no longer the
    directory's (a closed fd, or reused as 0). `libc::stat` now carries `st_atime_nsec` /
    `st_mtime_nsec` / `st_ctime_nsec`, matching the header at 112 bytes and offsets 64/80/96, and
    `libc/src/minix/fs.rs`'s layout test asserts all four numbers. (`libc/src/minix/fs.rs`,
    `crates/minix-libc/src/lib.rs`)

94. **~~The riscv64 embedded test filesystem had no headroom~~**: FIXED (2026-11-24).
    `boot-image::minixfs` defaults to `DEFAULT_BLOCKS = 4096` (16 MiB at `BLOCK_SIZE` 4096), and
    `build-aarch64` overrides it to 8192 while `build-riscv64` was the one arch left at the
    default. Once `minix-libc` grew (the heap lock, the pthread attributes, `dladdr`) the riscv64
    userland filled the 16 MiB, and the tail of `tools/smoke/coreutils-minix.tsv` failed on a full
    disk: `cp`/`install` reported `Input/output error`, `df -h /` showed `16M 16M 0 100%`, and the
    `chroot` step after it had no binary to exec. `build-riscv64` now passes
    `MINIXFS_BLOCKS=8192` like aarch64. (`Justfile`, `crates/boot-image/src/minixfs.rs`)

99. **~~On aarch64 and riscv64 the `coreutils` multicall did not run under `-smp 2`~~**: FIXED
    (2026-12-09). The failure was an **idle CPU holding a torn-down user address space**, not the
    multicall. An AP that found nothing to run released the BKL and slept with TTBR0 (aarch64) /
    SATP (riscv64) still pointing at the process it last ran. When that process exits, VM frees and
    recycles its page tables, and zeroing the recycled root empties the CPU's live TTBR0/SATP. The
    next timer tick then cannot fetch the exception vector: aarch64 took 2.3 million prefetch
    aborts at the EL1 sync vector (`ESR 0x21/0x86000005`, translation fault level 1, `FAR =
    0x4001ba00`) with interrupts masked, and riscv64 printed `!PF 0x80201086 0x80201086` (a
    kernel-address fetch fault). The multicall only correlated with the size of its exec: a ~6 MiB
    exec allocates many frames, so it recycles and zeroes the dead child's page tables before the
    AP's next tick, whereas a small `hello` exec usually wins the race. That is why the failure
    looked binary-size-specific and was intermittent.

    The fix makes an idle CPU run on the kernel's boot page table (which maps every kernel address
    and is never freed) before it sleeps, and lets the process-pick path load the resumed
    process's CR3/satp; see the idle branches of `aarch64_post_syscall` and `ap_main` in
    `crates/kernel-boot/src/aarch64.rs`, and the same two in `crates/kernel-boot/src/riscv64.rs`.
    The AP-main loops switch once (a per-loop flag) so an idle tick does not broadcast a TLB flush
    every time. `hangdump`'s `rip`/`rsp` now come from the per-arch `hal::read_frame_ip` /
    `read_frame_sp`; the old hardcoded x86 offsets (160/168) reported a saved general register as
    the pc on aarch64/riscv64, which is why earlier captures of item 99 read as nonsense
    (`crates/kernel/src/syscall.rs`).

    `smp-cpus` is now registered on all three arches (`ALL` + `ARCH_GATES`), and
    `tools/smoke/smp-cpus.tsv` runs `/bin/smptest` before `coreutils nproc --all`. The smptest
    step is the precondition: it leaves a dead child's address space on an idle AP, and the ~6 MiB
    multicall exec is what recycles and zeroes it. The multicall alone does not reproduce item 99,
    so without the step the widened gate would be vacuous. Measured with only the idle-table
    switch reverted: aarch64 and riscv64 both stop at the `coreutils` step (`!! step 2: did not
    answer: sent 'coreutils nproc --all', expected the line '2'`), and with the fix they pass;
    `smp-ipc`, which also forks and exits workers, does not reproduce it (3/3 green either way).
    (`tools/smoke/smp-cpus.tsv`, `crates/xtask/src/gate.rs`)

    Widening the gate exposed a second, independent defect: a console `write()` was not atomic.
    VFS delivers a character-device write to the tty in 8-byte inline `CDEV_WRITE`s and
    async-sends them, so two writers' chunks interleaved and the tty started each interleaved
    chunk on a new line, splitting a program's line mid-word (this is what made `smp-exec`'s
    whole-line assertion flake under late boot output). VFS now lets only one write per line have
    chunks in flight and queues the rest (`crates/servers/src/vfs/device.rs`,
    `cdev_start_next_write`), so one `write()` reaches the tty contiguously. The capture that
    separated this from a harness race: QEMU's stderr carried zero bytes on every run, so the
    split was on the guest's single serial stream, not the host's two reader threads; an
    immediate-send harness split the line in 3 of 8 runs before the fix and 0 of 10 after.

---

## x86_64 (`[x86]`)

96. **~~An AP looped in a kernel `#GP` under `-smp 2`, and its dump flooded the console~~**: FIXED
    (2026-12-09). `SYSCALL` derives `SS` from `STAR` (`STAR[63:48] + 8 = 0x10`), which names GDT
    index 2, the DPL-3 user data descriptor. QEMU's 64-bit `iretq` reloads and DPL-validates `SS`
    even for a same-privilege return, so the final `iretq` of `sched_ipi_entry`
    (`crates/arch-x86_64/src/apic.rs`) raised `#GP(new_ss & 0xfffc) = #GP(0x10)` because
    `dpl(3) != rpl(0)`. `exception_gpf_entry` then printed `G` plus the frame straight to COM1
    without the BKL and re-entered about 190 times, byte-interleaving any userspace write and
    breaking whole-line smoke assertions. `syscall_entry` (`crates/arch-x86_64/src/asm.rs`) now
    re-selects the DPL-0 kernel data selector (`KERNEL_DS_SEL`, GDT index 4) with `mov ax, ...;
    mov ss, ax` right after saving `rax`, so every frame pushed for the rest of the syscall
    carries a selector the return accepts. (`crates/arch-x86_64/src/asm.rs`,
    `crates/arch-x86_64/src/apic.rs`)

97. **~~With the AP surviving its first IPI under `-smp 2`, the SMP workload stalled~~**: FIXED
    (2026-12-09). Two defects sat behind the `smp-exec` stall.

    *Exec-resume.* A process woken after `exec_load` was resumed through the old syscall pop chain,
    so `iretq` returned to the pre-exec RIP under the newly installed CR3.
    `do_exec_load_handler` (`crates/kernel/src/system.rs`) now sets `VMINHIBIT` before
    `exec_elf_for_target` replaces `p_seg.p_cr3` and clears it together with `RECEIVING` only after
    `exec_init_regs` installs the new frame, so a concurrent wake cannot enqueue the target
    mid-replacement; the epilogue then resumes the replaced frame through `restore`
    (`crates/kernel-boot/src/main.rs`), which loads the new `p_reg`/`p_cr3`.

    *Cross-CPU reply loss.* On x86 the `next == rp` epilogue returned through `saved[0]`, the blocked
    call's dispatch result (`OK`, which names PM), instead of `p_reg`, where the waking CPU had
    written the sender endpoint. A server resumed there answered PM and the real client waited
    forever. The pre-fix `hangdump` capture showed PM resumed in place with `frame_ret=0x8016` (the
    client endpoint) but `saved_ret=0`. The epilogue now always resumes `next == rp` through
    `restore`, which loads the authoritative `p_reg`/`p_cr3`. The new `cargo xtask gate smp-ipc`
    fails 5/5 without the fix and passes with it: `/bin/smpipc`
    (`crates/userland/src/bin/smpipc.rs`, `tools/smoke/smp-ipc.tsv`) forks four VFS-bound workers
    per cycle under `-smp 2` so one runs on the AP while VFS idles in its blocked receive on the
    BSP, and the run only prints its completion line after every round trip is answered.
    (`crates/kernel/src/system.rs`, `crates/kernel-boot/src/main.rs`,
    `crates/userland/src/bin/smpipc.rs`)

- **Piped serial input loses bytes under bursts, on the host's `-nographic` transport rather
  than in the guest (measured 2026-11-09).** QEMU's stdio chardev pushes a pipe write as one burst,
  and a 240-byte line can lose a run of characters (1, 4, 13 and 48 measured; earlier:
  `chmod 4755 /bin/sugid` -> `chmod 4755 /bingid`) while short lines and interactive typing are
  fine. It is the transport, not the guest: the same image and the same single write over a socket
  chardev (`-serial chardev:socket` in place of `-nographic`) delivered 96 of 96 bursts whole,
  while `tools/smoke/feed.sh` over stdio lost three of 120. That exonerates the 16550 FIFO and its
  ISR trigger (14 on x86, 1 on RISC-V), the syscall-entry drain and the `ser_input` ring on this
  evidence, and it means the earlier FIFO-overrun reading of the same symptom was wrong. A probe
  that must see every byte still paces its input (`FEED_PACE=0.003`, or `su_setuid_probe.py`'s own
  ~3 ms gaps), because a guest-side change cannot repair a drop in the host path.
  (`tools/smoke/feed.sh`, `target/sock_burst.py`-style probe)

  *The 2026-11-09 "rotated" measurement was not a rotation of one stream: a second console
  line was stealing the burst, and that is fixed.* `tty_init` wires `console_read` as the devread
  hook of all four console lines, and the notification pump runs `handle_events` on every line, so
  every console line drained the single kernel serial ring. The lines that are not the active
  console keep the default termios (`ICANON | ECHO`), so a line that took the tail of a burst
  **printed it** through its own discipline. Measured with `/bin/echo ` and 230 distinct characters
  in one write: the console showed the argument's tail (the stealing line's echo), a line break
  (that line's echo of the stolen newline), then the command prefix and the argument's head (the
  shell's editor echoing what it did receive), and the shell never saw the newline so it never ran
  the line. The split point differed per run because it is where the pump moved on to the next
  line. `takes_serial_input` now lets only the active console line (`CONSOLE_LINE`) take bytes from
  the ring. Before it, three rotations in the reproducer; after it, none. The reproducer is now a
  tracked gate on all three arches, `just test-burst` (`tools/smoke/burst.tsv`, in `test-arches`):
  three 240-byte lines typed in one write, each argument tagged so a byte lost to the stdio
  transport still passes while a line the shell never ran fails.
  (`crates/servers/src/tty.rs`, `tools/smoke/burst.tsv`, `Justfile`)

- **A pending notification starved the async reply that finishes a file page, so `/bin/hello`
  wedged with its text page left as a fill placeholder (fixed 2026-11-09).** After the thread and prompt work,
  `/bin/hello` stops after `alloc: churn + realloc + align ok`: the four worker lines never
  print, the two worker threads sit in `RTS_PAGEFAULT` at the closure entry (`0x40285d0`), and
  the process ends with `JOINING | P_STOP | SIG_PENDING | SIGNALED` on its main slot, so the
  pending SIGSEGV can never be delivered and the shell waits forever (a second `/bin/hello` is
  never even typed to a listening shell). Measured through the QEMU monitor, with no prints in
  the guest: `PAGE_FAULT_INFO[23] = {0x40285d0, err=0x15, valid=1}`; hello's CR3 (`0xfee9000`
  at `Proc+0x100`) maps `0x40285d0` to `0xe85a063`, present, writable, supervisor-only, which
  is exactly the `MAP_WRITE`-only fill placeholder `start_file_page` maps; `-d int` shows one
  not-present fetch (`e=0x14`) and then present-protection fetches (`e=0x15`)
  forever, about 6000 a second. VM's request node for that page carries `reqid 83`,
  `page_addr 0x4028000`, `pa 0xe85a000`, `file_off 0x29000`, `file_size 0x3bca0`; VFS answered
  that request with `result 0` (read from `VFS_GLOBAL.fs_m_out`); and the page is absent from
  VM's file cache (`CACHE_TABLE`, 87 entries, none with offset `0x29000`), so `finish_page`
  never reached its cache insert. `pt_fill_then_finish` (`crates/kernel/src/tests.rs`) maps a
  page both ways on the same address and passes on x86, RISC-V and AArch64, which rules
  `map_page` out and leaves the `VM_PAGING_MAP` kernel call (the `vm_map_page_in` wrapper, or
  whether `finish_file_page` runs at all) as the suspect layer. `start_file_page` now refuses to
  read a non-user page as finished, so a lost fill fails the process instead of livelocking it,
  but the fill is still lost.

    *Fixed (2026-11-09).* The reply was not lost, it was never collected, and the mechanism was
    the receive order. `mini_receive` checked pending *notifications* before pending async
    messages and returned with a notification; VM is notified for every page fault it has not
    resolved, so every receive it made found one and the queued `VM_VFS_REPLY` was never looked
    at. Measured through the monitor: VFS's table entry for `reqid 83` was still `AMF_VALID`
    after the guest stopped, VM's `s_asyn_pending` bit for VFS was set in 60 of 60 samples, VM was
    never `RECEIVING`, and its `rip` sat in `sys_vmctl_memreq_get` (the fault-notification scan).
    A notification is a wakeup and stays pending until delivered, while an async message is an
    answer the receiver is waiting for, so `mini_receive` now tries pending async messages first.
    Pinned by `async_beats_notify` (`crates/kernel/src/tests.rs`), which fails on the old order in
    all three of its checks. After the fix the page maps as `0xe85a025` (present, user-only,
    executable), `finish_page` inserts it into the file cache and VFS's async table drains to
    empty. The remaining `/bin/hello` hang is open item 37, a different defect.

- **Nothing else outstanding in-tree.** The repeated-exec leak cascade (fdref
  self-reference, VM self-map VA march, exec-addrspace reclaim, munmap
  walk) is fixed: `exec_loop_mem.py 400` is flat (leak 0.0 KiB/exec), and
  the 100× degradation no longer reproduces. x86 is the best-tested port.

- `[env]` **QEMU SYSRETQ SS.RPL quirk** — QEMU loads SS with the STAR-MSR
  selector without setting RPL=3; the timer ISR's pop-and-rebuild of the
  IRET frame works around it. Platform limitation, workaround in place,
  documented in the `bare-metal-debug` skill.

---

## RISC-V (`[riscv]`)

78. **A three-stage pipeline killed the machine with an unhandled access fault (2026-11-20).**

    ```
    coreutils seq 1 3 > ts
    coreutils cat ts | coreutils tr a b | coreutils wc -l
    ```

    ended in `!trap cause=5 stval=0x1001f000 sepc=0x100d8ac mode=user` and a machine that never
    spoke again, in 3 of 3 runs once a two-stage pipeline had run in the same boot.

    **The fault was VM's own, not a child's.** `0x100d8ac` is `ld a7, 0(a6)` inside
    `compiler_builtins`' `memcpy` in VM's image (the same offset in `coreutils` is
    `ld a0, 0xc0(sp)`, an RVC instruction whose operands are none of the frame's), and the
    frame's `a6` held the VA the load faulted on. The VA is in VM's scratch window
    (`hal::vm_scratch_base()` = 0x10000000, not the mmap base the first write-up assumed): the
    pages below it were the frame-refcount window `pb_init` maps, one ascending frame each, and
    the failing page was the next scratch slot, mapped `V R U` to physical **0** (PTE 0x53,
    which is `MAP_PRESENT | MAP_USER | MAP_READ`, the flags both `with_table` helpers use).

    **What asked for frame 0.** Breaking on the kernel's `map_page` with `pa == 0` caught the
    call as `map_page(cr3 = VM's own root, va = <scratch>, pa = 0, flags = 0x13)`, issued with
    `ra = 0x100a5d4`, which is inside `vm_destroy` (where `free_address_space` is inlined) at
    the loop that descends into a root entry. That loop had copied the address space it was
    tearing down to `sp + 0x408` first, and the copy was **plain data** (3, 0xffffffff, and
    pointers into VM's own image), not a page table: the entry it followed, index 20, was 0x1, a
    non-leaf pointer to physical 0. The address space being walked therefore had a root that was
    no longer a page table: the process was running on a root page that had already been
    released and handed out again. The kernel agreed with the handle (`p_cr3` of the exiting
    endpoint's `Proc` entry, read out of `PROC_TABLE_ALIGNED`, held that same page), so this was
    not a VM bookkeeping slip. Free-frame pressure from the earlier pipeline is what makes the
    reuse land before the teardown, which is why the reproducer needs that history.

    **What was fixed.**

    - A teardown walk now follows an entry only when its target is a frame: `table_frame` in
      `vm/proc.rs` rejects an absent entry, a leaf above the bottom level, frame 0, and any
      address the identity map does not cover, and `vm/cow.rs`'s fork walk uses the same
      predicate. A walk over a released root now leaks that subtree instead of mapping frame 0.
    - `vm/proc.rs` used its own copies of x86's page-table bits. `PG_PS = 0x080` is the **Dirty**
      bit on riscv64 (SV39 recognises a leaf by R|W|X), so a leaf that was never written looked
      like a table and the walk descended into it; `PG_RW = 0x002` is PTE_R, so
      `make_pte_readonly` was clearing the *read* bit and turning the page into a table pointer;
      `PG_FRAME` is x86's frame mask, so `pt_free_internal` freed addresses that are not frames.
      All of them are the arch's now (`kernel::pagetable::{PG_P, PG_PS}`, `hal::pte_to_phys`,
      `hal::pte_writable`).
    - `arch-riscv64/src/trap.rs` forwards access faults (causes 1, 5 and 7) to the fault handler
      like page faults, so a page whose frame is not memory is a `SIGSEGV` for the process that
      touched it instead of a machine that halts in `wfi`. That is the half of this item that
      was about the kernel, and it is why the defect used to read as "the guest went silent".

    **Negative result, measured.** Having `get_p_cr3` honour `QUERY_PROC`'s `in_use` field was
    tried and reverted: the field is 0 whenever the kernel has released the slot, which happens
    on some exit paths here, so answering "no table" left the whole address space unfreed and
    `just test-coreutils-minix-riscv64` then died for want of memory at exec 152 of 173. The
    exit protocol reads the handle before `SYS_CLEAR`, so the handle is the process's own; the
    comment in `get_p_cr3` records why the field is not consulted.

    **What is not identified.** Which path releases a root while the process still names it. The
    two candidates are the exec window (`VM_EXEC_NEWMEM` frees the pre-exec root while the
    kernel's `p_cr3` still names it, until `SYS_EXEC_LOAD` replaces it) and `free_address_space`
    running twice for one address space. The guard above makes either harmless for the machine,
    but a teardown that meets a released root still frees that page, so this wants finding.

    **Validation.** `just test-coreutils-minix-riscv64` is green (173 steps, including the `more`
    steps that used to need their workaround), and the reproducer returns to its prompt in 3 of
    3 runs where it used to halt in 3 of 3 (the middle stage still reports EPIPE in most runs:
    that is item 79, which was hidden behind this one). Host tests, clippy, `just check` and
    `just test-arches` are green. `vm/proc.rs`'s host test
    `table_frame_follows_only_real_tables` fails without the guard (it answers `Some(0)` for an
    entry naming frame 0).
    (`crates/servers/src/vm/proc.rs`, `crates/servers/src/vm/cow.rs`,
    `crates/arch-riscv64/src/trap.rs`, `crates/arch-riscv64/src/hal.rs`)

84. **~~`chmod -R` could not reach the entries of the directory it had just changed (riscv64
    only)~~**: FIXED (2026-11-24, the same fix as item 93). `libc::stat` declared its three
    timestamps as bare `i64`s, so it was 88 bytes while the C `struct stat` and
    `minix-libc`'s `fill_c_stat` write 112; every Rust caller that handed one to
    `stat`/`lstat`/`fstatat` had 24 bytes written past the buffer. On riscv64 that landed on
    `safe_traversal`'s `DirFd`, so `coreutils chmod -R` called `fchmodat` on a descriptor that
    was no longer the directory's, and uutils reported the failure as `cannot access
    '<dir>/<entry>': Permission denied`. The `libc` crate now carries the three `_nsec`
    members, and `libc/src/minix/fs.rs`'s `the_rust_stat_matches_the_c_header` pins the
    112-byte layout at offsets 64, 80 and 96.

    **Validation (2026-12-08).** The item's reproducer runs green, and `cargo xtask gate
    coreutils-minix --arch riscv64` completes all 201 steps on this tree in two of three runs
    (the third stopped earlier, at item 79's `tee` step). The inode table is not involved: the
    same gate also passes with `NR_INODES` temporarily back at 512. The `tee`/pipeline failure
    this item mentioned is item 79, a separate defect.
    (`libc/src/minix/fs.rs`, `crates/minix-libc/src/lib.rs`, `tools/smoke/coreutils-minix.tsv`)

1. **Piped serial input can lose bytes under instant `-qmp`/`-s` bursts** —
   the SIE fix (Phase E) landed: `trap_asm.rs` re-enables `SIE` during
   U-mode trap handling (nested ticks skip accounting via the `SPP=1`
   check; the trap-exit path re-masks `SIE` so a nested trap can't fault
   the restore code; `ser_input` ops and the UART drain loops are masked;
   `poll_console` reads the 16550 MMIO first instead of per-byte SBI
   ecalls). Result: plain 10×`hello` piped bursts 10/10 (solid), `-s`
   improved (5/10 → 7-10/10), `-qmp` still 0/10. Two distinct causes:
   (a) `-s`/`-qmp` bursts — QEMU dumps the pipe chunk into the 16-byte
   16550 RX FIFO faster than the guest drains (the x86 analog is
   KNOWN_ISSUES `[x86]`); (b) `-qmp` alone also delivers only 1–2 bytes
   of each pipe write to the FIFO (QEMU `-trace` shows the FIFO empty
   after the first pop — the rest never arrive; `-monitor none` does not
   change it). Both are QEMU-side; probes must pace input (~3 ms/byte), and
   the failure mode is documented in the `bare-metal-debug` skill.

2. `[env]` **Windows 4 KiB pipe-buffer TX stall** — if a harness captures
   QEMU stdout without draining, the 16550 TX stalls and a blocking
   `putchar` busy-wait looks like a boot hang. Always drain stdout.
   (documented in the `bare-metal-debug` skill; a harness/platform limitation)

3. ~~`[env]` **`just test-boot-riscv64` overwrites the normal kernel
   binary**~~ — **FIXED**: each variant is a distinct cargo bin target
   (`kernel-boot-riscv64-{boot,test}` write their own output path, never
   the normal `kernel-boot-riscv64`), so a later `just build-riscv64`
   always relinks the normal kernel (KNOWN_ISSUES tooling notes).

4. ~~`[toolchain]` **virtio-blk reads fail after the 2026-09-17 fork rebase**~~
   — **FIXED**: RISC-V only; x86 and aarch64 were green. The transport
   overloaded bit 0 of `VirtioPhysBuf::addr` as the device-writable flag
   (`vd.addr = (vp.addr & !1) + phys_delta()`), which silently rounds an odd
   buffer address down by one byte. The blk driver's 1-byte `STATUS` static is
   byte-aligned, so its address parity depends on `.bss` layout: it landed at
   `0x100e001` (odd) on RISC-V after the compiler bump, but at an even address
   on x86 (`0x100f018`) and aarch64 (`0x100d000`), which is why only RISC-V
   broke. The device completed the read correctly and wrote `VIRTIO_BLK_S_OK`
   to `...c000` while the driver polled `...c001`, so `wait_for_completion`
   always timed out (`read failed err=Unknown`); MFS's cache stayed zeroed
   (`read_super: magic=0 blk=0`), `mount_root()` returned null, and the boot
   suite reported 3 failures. Fixed by giving `VirtioPhysBuf` an explicit
   `writable: bool`. The same latent hazard covered virtio-input event
   buffers (odd addresses inside `[[u8; 8]]`) and any other odd-addressed DMA
   buffer. Diagnosed without guest-side instrumentation via the host QMP probe
   (`tools/riscv_blk_probe.py`), which reads the vring and DMA buffers out of
   guest physical memory. The `mount_devman` null guard in
   `crates/servers/src/vfs/main.rs` keeps a future mount failure from turning
   into the VM livelock described here.

5. **The register file has two byte layouts, and the HAL named the wrong one
   — FIXED (2026-09).** `p_reg` is *not* the trap frame. The trap entry saves
   x0..x31 at 0..248 with `sepc` at 256, `sstatus` at 264 and `scause` at 272
   (`trap_asm.rs`, a 296-byte frame); `p_reg` keeps `sepc` in x0's slot, x1..x30
   at 8..240, and `sstatus` in x31's slot, with the real `t6` in `Proc::p_t6` —
   `t6` need not survive a trap, because `switch_to_user` uses the register and
   the psABI lets a syscall clobber a caller-saved temp. The post-syscall hook
   (`kernel-boot/src/riscv64.rs`) translates between them and documents both.
   Three HAL functions were written against the wrong one or not at all:
   `write_frame_ip` was `todo!()` (a panic the first time sepc had to be moved),
   the `mcontext` pair was `todo!()`, and `bkl_lock`/`bkl_unlock` were `todo!()`.
   `Mcontext` gains `from_frame`/`write_into_frame` and the conversion now lives
   there, where the host can test it (`hal` is `target_arch`-gated, so anything
   tested in it never runs — see the testing notes); `bkl` is an empty no-op,
   which is what `BKL_LOCK` is on every other arch while SMP is off
   (`arch-x86_64/src/spinlock.rs` compiles the primitives out).

6. **~~riscv64 ticked no clock at all, and its C heap leaked~~ — FIXED (2026-09-25).**
   Found by driving bash in a riscv64 guest: three defects, all fixed, plus a
   residual flake that is not.
   *The timer was armed but never enabled.* `clint::init_timer` wrote `stimecmp`
   and nothing ever set `sie.STIE`, so the deadline lapsed in silence — no clock
   tick, no virtual timer, no `alarm`, nothing preempted, and
   `kernel::bootwatch` (500 ticks of slack for the userspace boot phase) never
   reached its deadline, which is why `just test-boot riscv64` failed. Compounding
   it, the per-tick accounting sat *behind* the callback's SPP check, so it ran
   only for a tick taken in U-mode — and every tick this port takes arrives in
   S-mode (measured: sampling the 1st, 100th, 1000th and 10000th tick). The
   accounting now runs for both, and the SPP check still decides whether the tick
   may switch. Verified: `just test-boot riscv64` prints `ALL TESTS PASSED`,
   where before it stopped at `phase 1 complete; releasing init`.
   *The C heap leaked.* `realloc` took a block's size from the header at the
   *user* pointer instead of `HDR` bytes below it, so a grow that read high
   returned the same too-small block and the caller overran it; and `malloc`'s
   extension path placed a fresh block at a page-rounded `sbrk` address while
   leaving the free-list walk unable to cross the gap in front of it, so every
   extension leaked its page (`free`'s O(heap) walk then turned the leak into a
   crawl). Measured in the guest: a probe growing one buffer to 100000 bytes
   prints `REALLOC ok`; a 300000-cycle varying-size churn probe goes from hanging
   to `CHURN ok 300000`; `bash -c 'for i in {1..4000}; do s=$((s+i)); done; echo
   S=$s'` goes from killed by SIGSEGV every time to `S=8002000`.
   *The last of it was a trap-state bug, not a C one.* After those fixes a
   `bash -c` step still died in about 5-10% of invocations: the child ended as a
   signal (139 from the shell's `waitpid_status`) and VM's trace of the kill said
   `pf-noregion 0x0` with error code 0x14 — a user *instruction* fetch at address
   zero, which reads as a call through a null function pointer. It was not one.
   The riscv64 trap handler read `stval` **live**, and `stval` is the one fault
   CSR that is not part of the interrupted context: the trap entry saves `sepc`,
   `sstatus` and `scause` into the frame but not `stval`, and the architecture
   lets a trap that is not a load/store/instruction fault — an interrupt, and
   this port takes its ticks *inside* a U-mode trap's handler — write 0 there.
   Measured with the entry's value kept alongside: the live CSR read 0 while the
   saved one held the real address (`cause=0xc`, `0x103257e`, inside bash's own
   text). VM was therefore handed address 0, found no region covering it, and
   killed a process that had done nothing wrong. `trap_asm.rs` now saves `stval`
   into the trap frame's unused `288..296` slot (the same offsets in `hal.rs` are
   the *sigframe*, a different 296-byte buffer on the user's stack), and `trap.rs`
   reads the fault address from the frame, as it already did `scause`/`sepc`/
   `sstatus`. Verified: 60 consecutive `bash -c` invocations in the prompt-paced
   census with zero losses, `just test-bash riscv64` 3/3 green, and
   `test-qemu`/`test-boot riscv64` plus the workspace suite green. Two things to
   carry forward: the timer fix above is what took the arithmetic step from
   failing two runs in three to not failing at all, and the zero that VM saw was
   a plausible-looking NULL dereference until the frame's copy showed the real
   address — the fault *address* a handler forwards is as much state as the
   cause.

   *The FP image, and the one measurement the first probe missed.* The trap frame
   saves no `f`-register and the port kept no per-process image, so with
   `PSL_USERSET`'s `FS=Dirty` (the registers, not the hardware's lazy
   `FS=Off`-and-trap path) two processes each using floating point could see each
   other's registers across a switch. Measured: a probe that names `fs0`, holds a
   value in it across a `getpid()` and checks it afterwards reported `FPPROBE
   parent bad=40000` and `FPPROBE child bad=40000` — every round, both processes —
   while the same probe with the `fork` removed reported `FPONE bad=0`, so the loss
   needed the other process to have run, not merely a trap. A first version of the
   probe passed instead: `register double held asm("fs0")` around the call compiled
   to `fsd fs0` before it and `fld fs0` after it, giving the value a stack home the
   compiler reloaded, so the register never really held it; the set, the call and
   the check are one `asm` block now. The fix saves at the *switch* rather than the
   entry, because the kernel executes no floating point itself — nothing between a
   process's last user instruction and the switch can disturb its registers — so
   `riscv_post_syscall`, `riscv_timer_callback` and the boot `switch_to_user`
   (`crates/kernel-boot/src/riscv64.rs`) call `kernel::fpu::save` on the process
   being left and `restore` on the one being entered. `fork` saves the parent
   before copying the image to the child, `exec` zeroes it, and `restore` writes
   `fcsr` (rounding mode and accrued flags) as well as `f0`-`f31`, so neither leaks
   either; `fcsr` lives past the 256 bytes of registers in the one-page area
   (`RISCV_FCSR_OFF`), while the user-visible `mc_fpstate` stays registers-only.
   Verified: the probe reports `FPPROBE ok` (both `bad=0`), 80/80 steps in the
   prompt-paced census with zero losses, `just test-bash` 6/6 on all three arches,
   `test-qemu`/`test-boot riscv64` green, and the workspace suite green.

37. **~~A 240-byte write overflows QEMU's receive FIFO before the guest drains it~~ — a
   host-transport drop, not a FIFO overrun (2026-11-16; resolved 2026-11-17).**
   `just test-burst-<arch>` types a 240-byte command and failed about one run in two, with the
   guest's echo cut short and then no output at all. That is the host's stdio chardev dropping
   bytes, not the guest's UART: the same image and the same single write over a socket chardev
   delivered 96 of 96 bursts whole, while stdio lost three of 120 (the `[x86]` resolved entry
   has the measurement). The receive FIFOs were already enabled, contrary to this entry's
   premise: x86 writes `FCR` `0xC7` (enabled, cleared, 14-byte trigger) in `init_serial`,
   RISC-V writes `0x07` in `uart::init_uart`, and aarch64 sets `LCR_H.FEN` in `uart_init`. A
   guest cannot buffer an instantaneous host write into a 16-byte FIFO, so the gate paces its
   input (`FEED_PACE=0.003`, one byte per write, `type_step` refusing a truncated echo), as
   `tools/smoke/feed.sh` is built to.
   (`crates/kernel-boot/src/main.rs`, `crates/arch-riscv64/src/uart.rs`,
   `crates/arch-aarch64/src/hal.rs`, `Justfile`, `tools/smoke/feed.sh`)

---

## AArch64 (`[aarch64]`)

60. **~~A large read of a file written this boot returned stale bytes, so exec of it trapped~~:
    FIXED (2026-11-19), and it was never aarch64-only.** The symptom was an exec of a binary
    copied during the boot trapping at `0x01000000` (`EL0 unhandled exception, EC=0x00`), because
    that arch's `/bin/echo` is 77576 bytes (19 blocks) while x86's is 15952 and riscv's 18600 (4
    and 5 blocks): only aarch64's copy reached the file's single-indirect block.

    The defect is one constant. MFS's `NO_ZONE` was `0xFFFFFFFF`, but the on-disk encoding is 0
    (C: `include/minix/const.h`, `#define NO_ZONE ((zone_t) 0)`), and `write_map` creates an
    indirect block by zeroing it, so every entry it has not filled yet is 0. `read_map` compared
    those entries to `0xFFFFFFFF`, so an unfilled one passed the hole check and was returned as
    **block 0** (`(0 << scale) + boff`): the eighth and later blocks of any file written at runtime
    all resolved to the boot block. Writing such a file wrote file data over block 0 (the boot
    block and the superblock, whose in-memory copy is authoritative, which is why nothing
    noticed), and reading any of those blocks returned whatever had been written there last. That
    is why the wrong hash was stable within a boot and moved between boots, and why the file's own
    bytes were fine whenever a reader asked for the block that had been written last - its last
    block.

    What the measurements established: `seq 1 10000` is 48894 bytes (twelve blocks), and its
    whole-file FNV-1a is `3d86a12d29c1503a` while a runtime-written copy read back
    `8afc28932d8457a8`; `seq 1 8000` (ten blocks) was wrong and `seq 1 7000` (nine blocks) right,
    because the ninth block was the file's last and a read stops at `i_size`; `od`, whose reads are
    16 bytes, saw the true bytes; a `filereadprobe` read at offset 32768 returned the file's last
    block. Recomputing what "blocks 8-10 serve the last block's write plus the tail of block 10's"
    predicts matched the measured whole-file and offset sums **exactly**, on x86_64 as well as
    aarch64. The earlier "paced writer is fine, direct writer is not" reading was a coincidence of
    the paced files' lengths: `yes A | head -c N` writes uniform content, and blocks 8-10 serving
    the last block of a uniform file hash the same.

    `NO_ZONE` and `NO_BLOCK` are both 0 now (`crates/fs/src/mfs/consts.rs`), so an image's unused
    zone slots and a directory hole also read as holes instead of block 0, and `alloc_zone` treats
    `NO_ZONE` as "search from the start of the bitmap" instead of letting the subtraction
    underflow. Two `search_dir` fixtures that placed a directory in zone 0 (never a legal data
    zone) moved to zone 1.

    Gates. `just test-fileread-<arch>` (`tools/smoke/fileread.tsv`) writes `seq 1 10000` and hashes
    what `/bin/filereadprobe` reads: the whole file in one read, in 4096-byte chunks and in 16-byte
    chunks, then each block from its own offset. Green on x86_64, riscv64 and aarch64; the same
    steps read `8afc...` for the whole file before the fix. `tools/smoke/fileread.tsv` and
    `filereadprobe` exist because no other tool could say what one read of a chosen size got: `od`
    reads 16 bytes at a time and `md5sum` reads the whole file, and both hid which layer was wrong.
    Host tests `test_read_map_treats_an_unfilled_indirect_entry_as_a_hole` (fails with `NO_ZONE` at
    `0xFFFFFFFF`) and `zone_constants_match_the_on_disk_sentinels` pin the rule. The coreutils
    scenario's `chroot` jail step, `install /bin/echo jail/echo` then `chroot jail /echo JAIL-OK`,
    is back in the shared fixture and runs on all three arches (it was aarch64-only before); that
    is the exec of a runtime-written binary that started this item.
    (`crates/fs/src/mfs/consts.rs`, `crates/fs/src/mfs/cache.rs`, `crates/fs/src/mfs/read.rs`,
    `crates/fs/src/mfs/path.rs`, `crates/userland/src/filereadprobe.rs`,
    `crates/userland/src/bin/filereadprobe.rs`, `crates/boot-image/src/manifest.rs`,
    `tools/smoke/fileread.tsv`, `tools/smoke/coreutils-minix.tsv`, `Justfile`)

49. **~~`/bin/threadtest` took an unhandled EL0 exception on aarch64~~: FIXED (2026-11-17).** The
    process died on `udf #0` at the first instruction of `memcpy`. Five measurements ran it down:
    QEMU's `-d in_asm` showed the core translating that address as zeros; `-d int` showed no
    abort, only an undefined instruction; the fault's region was file-backed (flags `0xc2`); the
    frame `finish_page` installed held the file's bytes; and the PTE the worker actually fetched
    was the zero-filled *placeholder* (`0x...2f03`, AP zero) VM mapped into the process before
    asking VFS for the page. `VMCTL_CLEAR_PAGEFAULT` sweeps the whole group, so a second thread
    resumed while the fill was in flight. The design's assumption - that the placeholder refuses
    the access and the thread re-faults - holds on x86, where the U/S bit refuses it, and did not
    hold here.

    The fix removes the assumption rather than restating it. The FDIO fill now writes into a
    **VM-owned temporary mapping** of the frame, and nothing is mapped in the faulting process
    until the content is the file's: a thread that reaches the page during the fill takes an
    ordinary page fault, `page_pending` answers `Pending`, and it parks until the fill completes.
    The request protocol is unchanged, because `vm_call_reply` always answers VM whatever the
    address-space field says, and `vm/writeback.rs` already used the same shape for FDWRITE.

    The pieces: `PageState` carries the fill's `host_va`; `start_file_page` checks `page_pending`
    before anything else and sends FDIO with `VM_PROC_NR` and that VA instead of mapping a
    placeholder into the target; `finish_page` zeroes the page's tail through the held mapping and
    releases it before the page becomes reachable, and both failure paths release it too. The
    orphan-`pte_is_user` branch stays as the safety net for a mapping nothing installed.

    Gates: `just test-threads aarch64` passes and is now in `test-arches` with the x86_64 and
    riscv64 recipes; `just test-arches`, `just image x86` and the host suite cover the fill path on
    every arch, which is where this change's risk lies.
    (`crates/servers/src/vm/mod.rs`, `crates/servers/src/vm/vfs_request.rs`, `Justfile`)

1. **Fork is a proper COW fork (was deep copy).** x86/riscv fork by clearing
   the child's write bit; aarch64 does the same, with the access encoding expressed
   through HAL helpers (`pte_is_writable`/`pte_set_writable`/`pte_is_user`)
   because AP[2:1] is a 2-bit field, not a single RW bit. That cleared bit is the
   fork *marker* VM reads: `cow_setup_fork` then gives the child a private copy of
   each marked page, keeping the alias only for MAP_SHARED frames (item 27 — the
   parent's PTEs used to stay writable with the frame shared, so the parent's own
   writes reached the child). The shared low-GB alias leaves stay verbatim
   (`alloc::is_alias_frame` — never copied, never COW'd). VM's
   `cow_setup_fork` + the COW message-buffer prefault are active. Verified
   by `/bin/forktest` (fork + write isolation, both directions) on all three arches
   and the flat exec loop. That is `just test-fork aarch64` now, and it runs in `test-arches`,
   so the claim is checked rather than remembered.
   (`crates/arch-aarch64/src/fork.rs`, `crates/servers/src/vm/cow.rs`)

2. **Per-exec leak: 0** — the exec loop is flat at leak 0.0 KiB/exec at
   256M/1G/4G.

3. **Kernel-range fault gate — FIXED (D3, 2026-08-17).** aarch64's
   `MAX_USER_ADDRESS` used to cover the whole TTBR0 range (2^44 - 1), so a
   fault at a kernel-range VA (e.g. kernel code at 0x40000000) passed the
   address-based user check and the EL1 handler would eret-retry it forever.
   The ceiling is now the kernel's identity-map base (`kern_vaddr()` =
   0x40000000) — aarch64 user space is only the low 1 GiB below it — so
   kernel-range faults are fatal (halt) instead. VM's temporary
   self-mapping range moved to a dedicated gap below the heap (the old
   "just below the user top" spot now lands on the mmap base). Host test
   `test_user_va_ceiling_below_kernel_window` pins the ceiling; verified
   `just test-boot-aarch64` ALL TESTS PASSED + normal boot to shell.
   (`crates/arch-aarch64/src/vmparam.rs`, `crates/arch-aarch64/src/hal.rs`,
   `crates/servers/src/vm/mod.rs`)

4. **Piped-input verification — DONE (H2, 2026-08-18).** aarch64 piped
   input re-verified with a prompt-wait feed (never before the shell is
   reading): plain 10/10, `-s` 10/10, `-qmp` 8/10. The current kernel
   reaches the shell prompt at ~2 s (the 25–30 s estimate was stale), so
   a partial count is a real delivery drop, not a boot-timing artifact.
   The `-qmp` drops are the QEMU chardev artifact (see `[riscv]` #1).
   Matrix recipe: `tools/piped_matrix.py <arch> <mode>`.

5. **~~Least-tested port: standing gotchas~~: captured in the `aarch64-debugging` skill
   (2026-11-17).** The three traps this entry carried are procedures, not defects, and
   the policy in this file's header puts a skill-captured limitation here: re-derive
   every probe address after a rebuild (skill: "Re-derive every probe address after
   each rebuild"), verify the embedded initramfs matches the on-disk binaries before
   suspecting the kernel (skill gotchas 2 and 3), and check for silent HAL stubs that
   fail kernel calls (skill gotcha 8, which records the `vm_paging_fork` stub that hung
   every fork). None of the stubs remain in
   `crates/arch-aarch64/src/hal.rs`, and the pattern is the skill's to keep.

6. **~~Per-process table layout is dual~~: documented in the `aarch64-debugging` skill
   (2026-11-17).** Both layouts and the consequence for a generic walk are skill
   gotchas 9 and 10: boot procs carry PUD[1] as a PMD table of 2 MiB blocks, exec'd
   processes carry a 1 GiB block plus the low-GB alias PMD, block entries are shared
   verbatim while table entries are deep-copied, and the low-GB alias window must come
   from the cached kernel geometry (`VM_PAGING_MEMINFO`), because VM's own copy of the
   arch allocator is not initialised. Gotcha 10 records the exec-2 hang that this
   class of bug caused. The code that must honour it is `pte_user_owned` and the
   teardown walks, gated by `just test-boot-aarch64`.

7. **Boot stack vs. physical allocator overlap — FIXED (2026-09).**
   `tools/minix-raw-aarch64.ld` reserved the 64 KiB boot stack *before*
   `__kernel_end`, and `kmain` starts the physical allocator at `__kernel_end`,
   so the loader allocated pages inside its own running stack. Latent since the
   script was written; an image grown by ~60 KiB armed it, and it presented as an
   endless loop in `load_and_prepare_proc` with **no** serial output (a corrupt
   loop counter: 3 segments logged, 4 in the disassembly). The stack reservation
   now sits between the image and `__kernel_end`, and
   `test_allocator_aarch64_clears_boot_stack` compares the allocator's *base*
   against `__stack_top` rather than sampling a fresh allocation (a sample passes
   in both layouts, because by then the loader has moved the free cursor). Any
   change that grows the aarch64 image is a candidate to re-arm a latent overlap
   of this shape — see `.notes/porting_plan.md` finding 19.

8. **`trapframe_to_mcontext` returned a zeroed context — FIXED (2026-09).**
   The pair was `Mcontext::default()` and an empty function, so
   `SYS_GETMCONTEXT` would have reported an all-zero register file rather than
   failing. AArch64 has a single frame layout — `p_reg` *is* the exception frame
   (x0..x30 at 0..240, `SP_EL0` at 248, `ELR_EL1` at 256, `SPSR_EL1` at 264;
   `set_initial_regs`, `switch_to_user` and the post-syscall hook all agree) — so
   the conversion is a straight register-file copy plus those three words, now in
   `Mcontext::from_frame`/`write_into_frame` where the host can test it.
   `tpidr_el0` is not in the frame at all: the kernel keeps it in `Proc::p_tls`
   and reloads it on every switch.

9. **~~`/bin/coreutils` is built but not embedded on aarch64: it loses output~~: FIXED
   (2026-11-17).** The loss was the same class as item 42's winprobe corruption: the
   exception frames saved only the caller-saved `q0`-`q7`/`q16`-`q31`, so a context
   switch left the callee-saved `q8`-`q15` holding the previous process's values, and
   the multicall's allocation-heavy startup kept a live value there across a trap.
   `976981af8` saves `q8`-`q15` and swaps the frame's SIMD block with the per-process
   image on every switch; its date (2026-10-02) is after this entry's measurement, which
   is why the entry was stale. The image now carries the multicall on aarch64:
   `crates/kernel/build.rs` and `mkminixfs` no longer skip it, `build-aarch64` depends
   on `coreutils-aarch64` and raises the embedded filesystem to
   `MINIXFS_BLOCKS=8192` (32 MiB, because the AArch64 userland plus the 6 MB multicall
   does not fit 16 MiB), and `just test-coreutils-wedge-aarch64` runs the same scenario
   in `test-arches`. Verified: 14 consecutive aarch64 boots of
   `tools/smoke/coreutils-wedge.tsv` green (`seq 3`, `seq 200 > file`, `wc -l`, `pwd`,
   `WEDGE-OK`), where the entry recorded three consecutive failures.
   (`crates/arch-aarch64/src/exception.rs`, `crates/kernel/src/fpu.rs`,
   `crates/kernel-boot/src/aarch64.rs`, `crates/kernel/build.rs`,
   `crates/boot-image/src/bin/mkminixfs.rs`, `Justfile`,
   `tools/smoke/coreutils-wedge.tsv`)

---

## Testing / tooling notes (`[all]`)

- `exec_loop_mem.py` now takes an `ARCH` argument (x86 | riscv64 | aarch64)
  with per-arch QEMU invocation; aarch64/riscv64 must not use
  `-monitor none` (it drops UART input bytes there).
- **Tests in `arch-riscv64`/`arch-aarch64`'s `hal.rs` never run.** Their `lib.rs`
  gates `pub mod hal` on `target_arch`, and the host is x86_64, so those modules
  are not compiled by `cargo test` at all — and the QEMU builds do not build
  tests. x86_64's `hal` *is* host-compiled, which is why its
  `trapframe_mcontext_roundtrip_preserves_regs` does run and hides the asymmetry.
  Put anything that must be verified in a portable module (`frame.rs`,
  `mcontext.rs`, `psl.rs`, …) and let `hal` delegate to it; verify the target-only
  code by running the arch's QEMU gate.
- `/bin/forktest` (userland bin, `crates/userland/src/bin/forktest.rs`) is
  the fork isolation test: two 4 KiB writable `.data` pages (separately aligned,
  so a store to one cannot drag the other across the fork) are filled, forked, and
  both sides checked. The child writes `PAGE` and verifies its own write; the
  parent verifies the child's write did not land in its view. Then the parent
  writes `WATCH` — which the child only ever *reads* — and the child, after a spin
  long enough for a timer quantum to land in it, verifies it still reads the
  fork-time contents. That last step is the one that catches a fork whose pages
  are shared rather than copied: a page the child writes gets a private copy
  either way, so only a read of an untouched page shows the parent's post-fork
  write reaching the child (item 27). It is a `BOOT_BINS` entry, so every image carries it and
  it runs as a normal command (shell fork + exec); `just test-fork <arch>` is the gate, and it
  runs in `test-arches`. Before that entry existed the only way to reach it was
  `MINIXFS_EXTRA=/bin/forktest=...`, which is why no recipe named it.
- Two cross-arch bugs found while landing the aarch64 COW fork (fixed):
  (1) `do_vfs_mmap` removed a whole overlapping region when a later
  PT_LOAD segment shared its rounded-up tail page (data memsz spanning the
  bss start page) — it now trims the old region instead, so the dropped
  `.data` pages keep a region; (2) VM `sys_kill` used `send_sig` (records
  the bit, never notifies PM) so a fault with no matching region left the
  process running and re-faulting forever — it now uses `cause_sig`, which
  sets RTS_SIGNALED and notifies the signal manager.
- The per-exec region/page-count check is now automated: VM `VMIW_REGION`
  (target 0) returns the VM-wide region count + total backing pages, the
  shell has a `regions` builtin for it, and `exec_loop_mem.py` samples both
  `memstat` and `regions` every K execs and asserts both stay flat
  (< 4 regions/exec, < 16 pages/exec, < 16 pages/exec leak).
- `[env]` `mkboot`/QEMU process lock (LNK1104) — `taskkill` the stale
  qemu-system-* processes before re-running builds.
- **`coreutils/build.rs` must not declare a `rerun-if-changed` path it does
  not have (2026-09-24, patched in the submodule).** It emitted
  `cargo:rerun-if-changed=docs/tldr.zip` unconditionally, and that archive is
  in `docs/.gitignore` — a download, read only by the `uudoc` binary we do not
  build — so the path is *missing* in every checkout, and cargo treats a
  declared-but-missing path as always changed. The build script therefore
  re-ran on every build, rewrote `uutils_map.rs`, and dirtied the crate through
  `StaleDepFingerprint`: `Compiling coreutils` (~30-48 s) on every
  `just build-x86`, with no input changing. Cargo names the reason itself under
  `CARGO_LOG=cargo::core::compiler::fingerprint=info`, which is how it was
  found: `dirty: FsStatusOutdated(StaleItem(MissingFile { path:
  "…/docs/tldr.zip" }))`. The `println!` is inside an `exists()` guard now, and
  `just build-x86` went from ~50 s to ~5 s. **It is a patch to the `coreutils`
  submodule, so a rebase onto upstream drops it** and the ~45 s per build
  returns silently; re-apply it there, and use that `CARGO_LOG` line to tell
  "the build is slow" from "something is being rebuilt that should not be".
- `[env]` **MSYS converts a POSIX-style `MINIXFS_EXTRA` value on the way to a
  native tool, and the file lands in `/` instead of `/bin` (2026-09-24).** The
  exclusion used to be only on the `mkfs-*` lines, and those do not read the
  variable — it is read by the *kernel* build script, reached through `build-*`.
  So `$env:MINIXFS_EXTRA='/bin/bash=…'; just run` produced `/bash`: the
  converted dest (`C:/Program Files/Git/bin/bash`) fails `starts_with("/bin/")`
  and `boot-image::minixfs` routes anything unrecognised to the root,
  *silently* — the file's data and a well-formed dirent both existed, in the
  wrong directory, and `ls /bin` simply did not list it. Both halves are fixed:
  the Justfile exports `MSYS2_ENV_CONV_EXCL` for every recipe, and
  `crates/kernel/build.rs` refuses a dest that is not `/bin/`, `/sbin/` or
  `/etc/`, naming the exclusion in its message.

  It has to be an `export` and not a per-line prefix, which is the second half
  of the trap: `just run` re-enters `just` (`run` → `run-x86`), and the value is
  converted when the *inner* `just.exe` is started by the outer recipe's shell —
  before any line of the inner recipe runs, so a prefix on the line that starts
  `target/mkboot` is too late. Measured: with such prefixes in place, a `just run`
  from PowerShell still panicked in `build-x86`; with the export, the same
  `just image` (the same nesting) builds and boots. Verified: the dirent is in
  zone 7 (`/bin`) and `/bin/bash --version` answers, where before it was in
  zone 6 (`/`) and only `/bash --version` did. The `mkfs-*` lines had carried an
  exclusion prefix from the start; those are removed, because `tools/mkfs.rs`
  reads no environment at all — it copies the assembled image — so the prefix
  never did anything and its comment described the wrong half of the build.
- **A probe predicate that ends in `\n` never matches the guest's console
  (2026-11-08).** The serial console runs with ONLCR, so every `\n` a process
  writes leaves the tty as `\r\n`. The first version of `tools/wldemo_probe.py`
  waited for a whole line including its terminator and timed out against a log
  that visibly contained that line. Match the content and not the newline (or
  strip the `\r`), and expect the same from any check of a captured guest log
  written on a Windows host, where the file keeps the CRLF.
- **A program the `/etc/rc` list starts writes on top of the shell's prompt
  (2026-11-08, fixed in the shell).** `/bin/rc` forks each line and then execs
  `/bin/sh`. `diag wlpanel` started from that list, and its first line of output
  (`wlpanel: ready`) arrived after the shell had printed its prompt but before it
  printed a newline, so the console showed `# wlpanel: ready`. A prompt with text
  after it is not a prompt: `tools/smoke/feed.sh` waits for a line that is exactly
  `# `, so every tsv gate refused such a boot as "no prompt", and that is how it
  surfaced. The same boot also exposed a start race: with the panel as the list's
  first line, two boots produced no panel output at all, and 16 `getpid` round
  trips between forks (`rc::settle`) made six of six boots start it. PM and VFS
  each run one request at a time, so a child still inside `exec` when `rc` forks
  again is the likely loser; that half is mitigated, not explained.

  The first fix was a session manager (`/bin/session`) that waits for the prompt,
  writes the newline the shell did not, and only then starts `/etc/session`. That
  is a race, not a fix: the manager's own delay makes the newline arrive at some
  arbitrary moment after the prompt, and the *programs* keep writing whenever they
  have something to say, so their lines can still land inside a prompt. Measured
  on riscv64: the panel's ready line was split by the shell's next prompt
  (`wlpanel: ready pid=# 23`, every write a separate syscall), `test-fbmmap` lost
  its prompt, and the console was garbage.

  What holds is the tty keeping a line to its writer. Every console line has an
  owner: the process that opened it and left it without a terminator. A write from
  another process starts on a line of its own, so the shell's prompt stays `# ` with
  the cursor after it, the editor's echo of what is typed shares the shell's
  endpoint and is untouched, and the panel's line is pushed down. The prompt stays
  inline, which is the only shape a CLI has.

  That needed a wire fix as well: VFS sends the *writer's* endpoint in `m2_i3` of a
  `CDEV_WRITE` (the same field a read carries a reader in, and the id VFS matches
  the reply by), but `do_write` stored the *sender*, which is VFS for every write,
  so all writers looked alike and nothing could tell them apart. `tty_outcaller`
  is the process now; `tty_outgrant` went with it, because the write path carries
  no grant (the chunk is inline in `m2_l3`). The session manager keeps its delay
  for the `exec` overlap only.

  What an interleaved write used to cost, the prompt being pushed up and the command
typed at it left on its own line, is gone as well. The tty counts the takeovers
(`tty_line_taken`, read with the port's own `TIOCGTAKEN`, group `T` rather than a
NetBSD request). The shell stores the count when it draws the prompt and compares
it before acting on each byte it reads; a change means the row it was editing now
belongs to something else, so it reprints `# ` and the text typed so far on a fresh
row. The first command after boot, typed while the session's two lines are on the
screen, therefore still appears after its prompt.

  Gates: `cargo xtask probe rc`, which types nothing and looks for the start line, the
  `# ` prompt as a line of its own, and the panel's ready line, plus every tsv
  scenario, which needs the `# ` prompt.
  (`crates/servers/src/tty.rs`, `crates/userland/src/shell.rs`,
  `crates/minix-std/src/termios.rs`, `crates/userland/src/rc.rs`,
  `crates/boot-image/src/manifest.rs`)
- **A surface's pixels and its hit box came from two different places
  (2026-11-08, fixed).** The server works out where an anchored layer surface
  sits (`wayland::server::place`) and the scene carries it, which is what
  `hit_test` and the focus used. `present` did not read it: a shm commit that was
  not the whole output was blitted at its damage rectangle's own origin, so every
  such commit landed at (0, 0). A toplevel is at the origin, so no window gate
  could see it, and `tools/wlpanel_probe.py` clicked the output's right edge and
  got an answer from a panel drawn in the top-left corner. `present` and
  `present_dmabuf` now take the surface's place and offset the blit by it, and
  the panel probe reads the display itself (a QMP screendump: the strip at the
  right edge, the boot pattern's red still at the origin) so the two cannot part
  again. (`crates/servers/src/wlserver.rs`)
- `[env]` `just test-boot-riscv64`/`test-qemu-riscv64` (and the aarch64
  equivalents) overwrote the normal kernel binary via the shared cargo
  output path, so a later `just build-riscv64` could report "Finished"
  without relinking. The variants are now **distinct cargo bin targets**
  (`crates/kernel-boot/Cargo.toml`: `kernel-boot-riscv64-{boot,test}`,
  `kernel-boot-aarch64-{boot,test}`) that write their own output paths;
  x86 uses the same scheme via mkboot output stems (`kernel-test.bin` +
  `kernel-test-trampoline.elf`, `kernel-boot.bin` +
  `kernel-boot-trampoline.elf`; the normal build keeps `kernel.bin` +
  `trampoline.elf`). No variant build ever touches the normal kernel
  paths, so `rm`/`cp` shims and `cargo clean -p kernel-boot` are gone.
- **The bare-metal suite carried an arch assumption that only a bare-metal run
  can see.** `syscall_brk` in `crates/kernel/src/tests.rs` asserted x86_64's
  heap base as a literal (`0x3FE00000`, which was x86_64's alone — aarch64 is at
  `0x2000_0000`, and riscv64 moved there with `.notes/physmap.md` P4), so `just test-qemu-aarch64` failed at
  `FAIL syscall_brk` while `cargo test -p kernel` stayed green. It stayed green
  because `tests.rs` is behind `kernel`'s `qemu-tests` feature and the host suite
  does not enable it: these tests are compiled by a feature the host build never
  turns on, so a hardcoded address there is invisible until `just test-qemu-<arch>`
  runs. `syscall.rs`'s own brk tests had already been made arch-neutral when the
  handler was; these had not. Now expressed as `hal::user_heap_base()` plus
  `syscall::BRK_WINDOW_SIZE`, so nothing in the suite names an address.
  Worth generalising: the suite is the *only* coverage for several of its own
  tests, so a change to one arch's VA layout has to be followed by all three
  `test-qemu-<arch>` runs, not by the host suite.
- **`just test-coreutils-wedge` is green as of 2026-09-22, and it stays the
  acceptance test for item 12** (allocation-heavy coreutils tools must write
  their output and the next tool must read it back). It was written to go green
  with no edit, and did: the last of item 12 was the kernel clobbering a
  process's live XMM registers, fixed in `crates/kernel/src/fpu.rs`.
- **The gate's prose was stale and is current again (2026-09-23).** The
  `Justfile` recipe comment said "Red as of 2026-09-21" and explained that only
  step 1 passed; `tools/smoke/coreutils-wedge.tsv`'s header said it was "red
  until the cause is fixed" and stopped at step 2. Both are comments, so nothing
  depended on their text — only the recipe's steps are asserted — and both were
  rewritten to describe the green gate while keeping the two rules that still
  matter: every step carries a tab separator, and its readback is a whole line no
  other step can print.
- **`cargo clippy` on the host does not compile `#[cfg(target_os = "minix")]` code.** A new
  `dangerous_implicit_autorefs` error reached through a raw-pointer field in `mfs/path.rs`
  passed the whole workspace clippy cleanly and only appeared when `just image-x86` reached
  the `userland-x86` build. `just check` (host clippy plus a riscv64 *kernel* check) does not
  cover it. Anything touching a server's minix-only path needs a minix-target build —
  `just build-x86` — before a clippy result means anything.
- **A run of that gate must have zero `K:`/`G:` text in its log.** Every
  instrument this chase used printed through the kernel's serial path
  (`K: …` for a probe, `G` for the `#GP` handler), and a probe left in place
  both perturbs the guest and hides a wedge gate that would otherwise pass —
  the rule in this repo is that probes are stripped and the gate re-run before
  hand-back, not that the gate is judged with the probe still in.
- **~~A target C compile is not hermetic: the host's headers answer for
  minix~~ — FIXED (2026-09-24).** `clang --target=x86_64-unknown-none -I
  tools/c-include` also searched `/usr/include`, so any header the port lacked
  was satisfied by glibc and any *description* of it was glibc's: configure
  reported `HAVE_UNION_WAIT`, `HAVE_TERMIOS_H` and `HAVE_STRINGS_H` yes for a
  target that has none of them (the port does ship a `sys/wait.h`, but without
  `union wait`), and bash compiled paths no real system has. It surfaced as
  `locale.h` being rejected: `HAVE_STRINGS_H` came from
  `/usr/include/strings.h`, which pulls `bits/types/locale_t.h`, which collided
  with the port's own `locale_t`. The flags — `-nostdinc -isystem
  <clang resource dir>/include -I tools/c-include` — now live in
  `tools/ccflags.py` for the C project builds and `crates/xtask`'s `cc` module
  for the smoke binaries. A
  missing header is a hard error now, which is the point. What it fixed, in
  order: `_POSIX_VERSION` had to exist for bash to stop using `union wait`;
  `HAVE_TERMIOS_H` answers no; `clock_t` needed a `sys/times.h` to be found
  (bash writes `#define clock_t long` otherwise, which collides with the host's
  typedef in the build tools); and `locale_utf8locale` needed `wcwidth`, without
  which `HANDLE_MULTIBYTE` is off while bash's globbing still uses an identifier
  only the multibyte branch declares. `.notes/c_build.md` has the write-up.
  (`tools/ccflags.py`, `crates/xtask/src/cc.rs`)
- **~~What the hermetic compile then exposed: the port's own missing headers~~
  — FIXED (2026-09-24).** With the host out of the picture the bash build's
  errors became a to-do list, and every entry is closed now: `termios.h` and the
  tty surface behind it (`tcgetattr`/`tcsetattr`/`tcgetpgrp`/`cfmakeraw`, …),
  `sys/ioctl.h`, `sys/param.h`, `utime.h`, `netinet/in.h`/`arpa/inet.h`,
  `mktemp`, `mknod`/`mkfifo`, `times`, `bsearch`, `wcwidth`/`mbstowcs`, and
  `_POSIX_VERSION` in `unistd.h`. `.notes/c_build.md`'s "the missing terminal
  interface" list is the inventory, and bash configuring, compiling and linking
  at all is the check on it (`just build-bash`).
  (`tools/c-include`, `crates/minix-libc`)
- **The C headers are generated and checked, and both sides agree.**
  `tools/gen-c-headers.py` derives the headers from the libc with cbindgen into
  `target/c-include/`; `cargo xtask check headers` asserts the two sides agree and
  now reports 0 in each direction: 363 exports, 359 declarations.
  The checker had been under-reporting in three ways, all fixed: a prototype
  wrapped over two lines was not a declaration to it (`pthread_create`, `qsort`,
  `sendto` and a dozen more read as undeclared while sitting in the headers); a
  struct member ended in `;` and did read as one (`d_ino`, `pw_name`,
  `sa_family`, `ru_utime`, …); and tracking bodies swallowed each header's
  content at its `extern "C" {`. The eleven exports it then reported missing were
  real — `issetugid`, `setegid`, `seteuid`, `setgroups`, `logb`, `pthread_kill`,
  `utime`, `utimes`, `vsscanf`, `vfscanf`, `vscanf` — and are declared now
  (`utime.h` and `sys/times.h` are new headers). `bsearch` was the one *declared*
  function with no implementation, i.e. a link error waiting for the first C
  caller, and is implemented. Retiring `tools/c-include` is still a merge rather
  than a deletion: cbindgen derives declarations but not constants (`EOF`,
  `SEEK_SET`, the errno numbers, struct layouts), so each hand-authored header
  has to keep its types and macros and take the generated declarations, after
  which the check reads the set the compiler actually gets.
  (`tools/gen-c-headers.py`, `cargo xtask check headers`)
- **`/bin/ctest` is embedded but no gate drives it.** `tools/ctest.c` is the C
  smoke test (errno, the malloc family, stdio, strings, pthreads, the `scanf`
  family — the only on-target call of those variadic entry points anywhere in the
  tree — `mkfifo` through the VFS mknod path, the environment through a re-exec of
  itself, and the cwd surface: `getcwd` in both forms, `strerror`'s text, and the
  `stat`/`readdir` dev/ino values a `..` walk compares). Each section prints one
  line only when every check in it held, and prints the failing `__LINE__`
  otherwise, but nothing in `tools/smoke/` runs it — the coverage exists only
  when a human types it at the shell. Verified by hand on 2026-09-24:
  `FEED_SCENARIO=...` with `/bin/ctest` and the lines `scanf: ok`, `mkfifo: ok`,
  `getenv: hello` passes, and the same run with an impossible readback fails, so
  the check itself is sound. A scenario step is what would stop it depending on
  that. (`tools/ctest.c`, `cargo xtask build c-hello`, `tools/smoke/feed.sh`)
- **bash is a committed build with a gate (2026-09-25).** `tools/build-bash.py`
  fetches bash at a pinned upstream commit, rebuilds `minix-libc` with this
  host's stage1, configures against `tools/c-include`, links with
  `tools/cc-minix.py` and publishes `target/bash/<arch>/bash`. On Windows the script
  re-enters WSL by itself (`MINIX_WSL_DISTRO` picks the distribution), because
  the stage1, the rlib and clang all have to be the same host's. `just test-bash`
  injects the result as `/bin/bash` — still not a `BOOT_BINS` entry, so an image
  build never depends on bash having been built — and drives
  `tools/smoke/bash.tsv` in the guest: six steps, all green (the banner, `-c`,
  arithmetic, a loop, a redirect read back through a second process, an external
  command, which is bash's fork+exec path, and `$PWD` from its own startup).
  CI's `bash` job runs that pair for each of the three arches and publishes the
  shell as the `bash-<arch>` artifact; the release workflow downloads it and
  injects the same `/bin/bash` into the image it publishes, so a released image
  carries a shell for scripts. The job is in the release's `needs`, so a C surface
  that builds bash but breaks it blocks a release.

  Both traps this route has are handled by the tools rather than by whoever runs
  them: the **forced relink** (`make` reports success *without* one when only the
  rlib changed — the rlib is a prerequisite of no bash target, so the binary's
  mtime is the only evidence) and the **rlib's two builders**
  (`tools/build-bash.py` deletes the stale rlib and rebuilds with this host's
  stage1, which is what makes `tools/cc-minix.py`'s newest-by-mtime pick the
  right one; otherwise the link fails `E0460: found possibly newer version of
  crate core`).

  **An interactive bash is covered too (2026-10-05).** The `bash -c` scenario
  cannot reach readline: it types into the minix shell and waits for its `#`
  prompt, which bash's `bash-5.3#` replaces. `just test-interactive-bash-<arch>`
  boots the split system image and drives a typed line at `bash-5.3#` through
  `tools/smoke/interactive_bash.py`, exercising readline's raw-mode setup and its
  poll-then-read path. That path *was* broken: the console's bytes sat in the
  kernel serial ring until a blocking `read`, so `do_select` never saw a typed byte
  and readline spun for ever; the tty server now pumps the ring on its poll path
  (`crates/servers/src/tty.rs`, `silent-failure-traps`). All three arches pass.
  (`tools/build-bash.py`, `tools/cc-minix.py`, `Justfile`,
  `tools/smoke/interactive_bash.py`, `crates/servers/src/tty.rs`, `.notes/c_build.md`)
- **~~`signal.h` and `minix-libc` disagree on `sigprocmask`~~ — FIXED
  (2026-09-24).** `minix-std`'s signature is now
  `sigprocmask(how, set_ptr, old_ptr)` (PM's `m2l1`/`m2l2`, both caller
  pointers), the libc export is the POSIX three-argument form, and
  `sigsuspend`/`sigpending` — which PM already implemented as
  `do_sigsuspend`/`do_sigpending` but nothing exposed — are now in `minix-std`,
  the libc and `signal.h`.
  (`tools/c-include/signal.h`, `crates/minix-libc/src/lib.rs`)
