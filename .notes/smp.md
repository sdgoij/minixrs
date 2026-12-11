# smp.md: symmetric multiprocessing across the hardware arches

Status: **Implemented** for `x86_64`, `riscv64` and `aarch64`, with `arch-sim`
and `arch-wasm32` kept single-CPU behind the same interface.
`.notes/smp_workplan.md` is the chunk tracker with the deferred list and the gate
evidence, and `.notes/sched_placement.md` covers the SCHED placement that landed
last. The sections below are the proposal as written, so their "current state"
and estimates describe the starting point, not the result.

The port is uniprocessor today in more places than the `CONFIG_SMP` constant
suggests: the BKL is a no-op, per-CPU locals are one static, the scheduler
enqueues on the calling CPU instead of `p_cpu`, the clock handler assumes it is
the BSP, and none of the three arch boot paths starts a second core.

## 1. Goals and non-goals

**Goal.** N CPUs run user processes in parallel while the kernel provides
per-CPU scheduling, timer interrupts, inter-processor interrupts, TLB
maintenance, and SMP-safe entry and exit.

**In scope.** `x86_64`, `riscv64`, `aarch64`; the generic scheduler, IPC, clock,
VM/VMCTL and procfs paths; the user-space scheduler and libc CPU-count
interfaces.

**Out of scope, stated once.** `arch-sim` and `arch-wasm32` stay one CPU. A
parallel wasm build needs Workers, `SharedArrayBuffer`, atomic RMW in the host
link, and a shared allocator across kernel instances, and it changes the host
integration rather than the kernel. The interface below still applies to them:
they report `MAX_CPUS = 1` and every SMP path becomes a checked no-op. The wasm
worker design remains the stretch item already recorded in
`.notes/arch_wasm32.md`.

**Non-goal.** Replacing the big kernel lock with fine-grained locks. The kernel
stays non-preemptible and serialized; user mode is where parallelism lives.
That is the MINIX 3.3.0 model and it is the only one that fits the current
process-table and IPC code.

## 2. Current state, measured

| | `x86_64` | `riscv64` | `aarch64` |
|---|---|---|---|
| Boot CPUs | one; `_start` to `kmain_body` | one; `hart_id != 0` parks in `wfi` (`arch-riscv64/src/boot.rs:80`, `kernel-boot/src/riscv64.rs:59`) | one; `_start` clears BSS and calls `kmain` (`kernel-boot/src/aarch64.rs:23`) |
| Timer | 8259 PIC + PIT, 100 Hz | `stimecmp` (SSTC) or SBI `set_timer`, 100 Hz | `CNTP_*_EL0`, 100 Hz |
| Interrupt controller | PIC in use; `apic.rs` exists but is not activated. No LAPIC timer, no ICR/IPI, x2APIC access is not implemented | PLIC, hard-coded to hart 0 S-mode context (`arch-riscv64/src/plic.rs`) | GICv2, distributor `0x0800_0000`, CPU interface `0x0801_0000` |
| Per-CPU storage | one `CPU_LOCAL_VARS` static behind `CPU_LOCAL_STORAGE` (`arch-x86_64/src/cpulocals.rs:358`); GS base is never written | `BOOT_CPU_STORAGE` only; `tp_ptr()` deliberately returns the boot storage because `tp` is user TLS (`arch-riscv64/src/cpulocals.rs:94`) | one `BOOT_CPU_STORAGE` static (`arch-aarch64/src/cpulocals.rs:53`) |
| Per-CPU hardware state | one GDT, one TSS, one IST set, one kernel stack, one `lidt` | one `stvec`, one `sscratch`, `satp` on the current hart | one `VBAR_EL1`, one stack, `TTBR0` per process |
| CPU count exposed | `Machine::new` hard-codes 1 (`kernel/src/glo.rs:325`); `NCPUS = 1`; `sysconf` hard-codes 1 (`minix-libc/src/c_sys.rs:557`) | same | same |

Generic state:

- `CONFIG_SMP = false`, `CONFIG_MAX_CPUS = 1` (`arch-x86_64/src/spinlock.rs:16`), so every `Spinlock` and the BKL compile to no-ops.
- `arch-x86_64/src/cpuvar.rs` has a 32-entry `CPU_INFO`, but nothing uses it.
- `kernel/src/smp.rs` has `CPUS`, `NCPUS`, `BSP_CPU_ID`, `SCHED_IPI_DATA`, `wait_for_aps_to_finish_booting`, `smp_sched_handler`, and `smp_ipi_sched_handler`, but `smp_schedule`, `smp_ipi_halt_handler` and the send side are `todo!()`, and nothing calls the helpers.
- `kernel/src/sched.rs:45` enqueues and dequeues on the calling CPU's queues; `p_cpu` is never assigned anywhere except inside the unused `smp.rs`.
- `kernel/src/system.rs:4835` reads and discards the CPU argument in `SYS_SCHEDULE`; `do_schedctl` does the same.
- `servers/src/sched.rs:320` has a `pick_cpu` behind a `smp` feature but it always returns 0.
- `kernel/src/clock.rs:310` updates monotonic time, realtime, the boot watchdog and the global timer list on every CPU that ticks.
- `kernel/src/interrupt.rs` has `hw_intr_*` stubs; the arches route IRQs directly.

The reference (`.refs/minix-3.3.0/minix/kernel/smp.c`,
`arch/i386/arch_smp.c`, `arch/i386/arch_clock.c`) is the model for the generic
control flow. The port keeps its naming where it still fits.

## 3. Execution model and invariants

These are the rules a change must not break. They are the contract the tests are
written against.

1. **The kernel is serialized by the BKL.** At most one CPU executes kernel code
   at a time. User-mode code runs on every CPU.
2. **A runnable process belongs to exactly one CPU**, named by `p_cpu`. Its queue
   entry lives only in that CPU's run queue.
3. **Per-CPU state is private to its CPU**, except for documented control blocks
   (`SCHED_IPI_DATA`, CPU ready flags, `p_stale_tlb`) that are BKL-protected or
   atomic.
4. **A CPU in user mode holds no kernel lock.** A CPU in kernel mode holds the
   BKL except at the documented safe points: return to user, idle halt,
   `context_stop`, and the `smp_schedule_sync` wait loops.
5. **Only the BSP advances global time.** Every CPU accounts for its own current
   process and picks the next process from its own queue.
6. **Device IRQs are pinned to the BSP.** APs take only their local timer and
   IPIs. This keeps every unmodified driver single-threaded.
7. **Every page-table change ends in a TLB shootdown** for every CPU that may
   hold a stale translation.
8. **The kernel runs on the current process's page tables.** That is per CPU
   already, because the page-table root is a per-CPU register. Every address
   space contains the kernel image and the physmap, so a CPU can enter from any
   process.
9. **An AP allocates nothing before the BSP publishes the allocator.** AP entry
   uses a static stack, static per-CPU state, and the BSP's page tables.

Lock order, strongest first:

```
BKL > physical-allocator lock > vm-allocator lock > leaf state
```

No path takes a second lock while holding a lower one. There is no sleeping in
kernel mode; a blocked process is context-switched out, which releases the BKL.

### 3.1 BKL placement, concretely

- Acquire on kernel entry: syscall, trap, exception, and IRQ taken from user
  mode, after the trap frame is saved and with interrupts already off.
- Release immediately before the switch to user and before an idle `hlt`/`wfi`.
- Drop and reacquire around accounting that can call the user scheduler
  (`context_stop`), around the wait loops in `smp_schedule_sync`, and around
  idle. A wait loop that drops the BKL also enables interrupts so its own
  pending IPI can be taken, and disables them again before reacquiring.
- An interrupt taken while the kernel is running on the same CPU does not
  reacquire. That is consistent with the entry rule because the BKL is already
  held and the same-CPU interrupt cannot run kernel code in parallel with
  itself. The first implementation keeps interrupts disabled in kernel mode, so
  this case is mostly unreachable; the rule is stated so a later "enable
  interrupts in long kernel paths" change does not silently break the lock.
- A CPU spins on the BKL with `spin_loop`/`pause`/`yield`. It must not spin with
  a resource the holder needs. The allocator lock is a leaf, so it cannot.

## 4. Generic design

### 4.1 CPU identity and topology

Logical CPU IDs are `0..N-1`; the BSP is logical 0 by convention, but code
tests `bsp_id` rather than assuming it. Hardware IDs are the APIC ID, MPIDR or
hart ID, and are only used by the arch layer and by `/proc/cpuinfo`.

```rust
// arch-common or kernel
pub struct CpuDesc {
    pub hw_id: u32,
    pub is_bsp: bool,
    pub freq_hz: u64,
    pub vendor: CpuVendor,
    pub family: u8,
    pub model: u8,
    pub stepping: u8,
    pub flags: [u32; 2],
}

pub const fn max_cpus() -> usize;          // per arch
pub fn discover_cpus(out: &mut [CpuDesc]) -> usize;  // per arch
pub fn start_cpu(cpu: u32) -> Result<(), StartError>; // per arch
pub fn current_cpu_id() -> u32;            // logical, per arch
pub fn cpu_hw_id(cpu: u32) -> u32;
```

`NCPUS` is the number of discovered CPUs; `machine.processors_count` is the
number that reached `CPU_IS_READY`. A CPU that fails to start is excluded from
scheduling, not fatal.

States per CPU, in `CPUS[cpu].flags`:

```
CPU_IS_BOOTING  set before INIT/SIPI/CPU_ON/hart_start
CPU_IS_READY    set by the AP after its timer and per-CPU state are live
CPU_IS_STOPPED  set by halt/shutdown
```

### 4.2 Per-CPU state

One struct per CPU, with the same fields on all three arches. The arch decides
how a CPU finds its instance:

| Arch | Lookup |
|---|---|
| `x86_64` | `IA32_GS_BASE` holds the struct pointer; `swapgs` already brackets syscall and exception entry. Add `self_ptr` at offset 0 so `mov rax, gs:[0]` recovers the struct base and the rest can use ordinary pointer accesses. |
| `riscv64` | `mhartid` indexes a `[PerCpuStorage; MAX_CPUS]` array. `tp` stays user TLS; the trap frame already restores it. |
| `aarch64` | `TPIDR_EL1` holds the per-CPU pointer; `TPIDR_EL0` stays user TLS. |
| sim / wasm | one static instance, index ignored. |

Fields (superset; the unused ones on an arch stay zero):

```rust
#[repr(C)]
pub struct CpuLocalVars {
    pub self_ptr: *mut CpuLocalVars,     // offset 0, base recovery
    pub cpu_id: u32,
    pub _pad: u32,
    pub proc_ptr: *mut c_void,           // current process
    pub bill_ptr: *mut c_void,
    pub idle_proc: [u8; IDLE_PROC_SIZE], // one idle Proc per CPU
    pub run_q_head: [*mut c_void; NR_SCHED_QUEUES],
    pub run_q_tail: [*mut c_void; NR_SCHED_QUEUES],
    pub cpu_is_idle: AtomicU32,
    pub idle_interrupted: AtomicU32,
    pub pagefault_handled: i32,
    pub ptproc: *mut c_void,
    pub tsc_ctr_switch: u64,
    pub cpu_last_tsc: u64,
    pub cpu_last_idle: u64,
    pub fpu_presence: u8,
    pub fpu_owner: *mut c_void,
}
```

`CPU_LOCAL_VARS` becomes `[CpuLocalVars; MAX_CPUS]`, reached by the mechanism
above. The existing zero-argument HAL accessors keep their meaning ("the
calling CPU") and gain indexed siblings for cross-CPU work:

```rust
pub fn sched_run_q_head() -> *mut [*mut c_void; 16];          // current CPU
pub fn sched_run_q_head_cpu(cpu: u32) -> *mut [*mut c_void; 16];
pub fn sched_run_q_tail_cpu(cpu: u32) -> *mut [*mut c_void; 16];
pub fn sched_current_proc_cpu(cpu: u32) -> *mut c_void;
pub fn sched_idle_proc_cpu(cpu: u32) -> *mut c_void;
pub fn sched_set_cpu_idle(cpu: u32, idle: bool);
pub fn sched_cpu_is_idle(cpu: u32) -> bool;
```

The scheduler uses the indexed forms with `rp->p_cpu`; `pick_proc` keeps using
the current-CPU forms.

### 4.3 Spinlocks and the BKL

Make `SPINLOCKS_ACTIVE = CONFIG_SMP && CONFIG_MAX_CPUS > 1` and implement the
lock. A ticket lock avoids the starvation of test-and-set under many CPUs:

```rust
pub struct Spinlock { next: AtomicU32, owner: AtomicU32 }

unsafe fn lock(&self) {
    let ticket = self.next.fetch_add(1, Ordering::Relaxed);
    while self.owner.load(Ordering::Acquire) != ticket {
        core::hint::spin_loop();   // pause / yield / nop per arch
    }
}

unsafe fn unlock(&self) {
    self.owner.fetch_add(1, Ordering::Release);
}
```

The BKL is a single `Spinlock`. The `BKL_TICKS`/`BKL_TRIES`/`BKL_SUCC` counters
already in `kernel/src/glo.rs` become live when `DEBUG_LOCK_CHECK` is on.

`arch-sim` and `arch-wasm32` keep the compile-time no-op because
`MAX_CPUS == 1` there.

### 4.4 Lifecycle

```
BSP
  allocator, physmap, IDT/GDT/TSS for CPU 0
  discover_cpus(&mut topo)
  smp_init(topo)
    set NCPUS, BSP_CPU_ID
    init per-CPU state for CPU 0
    for each non-BSP cpu: start_cpu(cpu)
  wait_for_aps_to_finish_booting()   // bounded, per-CPU timeout
  Machine.processors_count = ready count
  bsp_finish_booting()               // global clock timer on the BSP

AP (arch entry, then common)
  ap_main(cpu)
    set current_cpu_id, self pointer
    per-CPU arch init: GDT/TSS/IST, IDT, GS/TPIDR/mhartid, FPU, local timer
    install timer and IPI vectors
    BKL acquire, CPU_IS_READY, ap_boot_finished(cpu), BKL release
    enter schedule loop
```

`smp_init` is idempotent on a CPU that fails to start: the BSP continues with
the CPUs that did become ready. This is the reference's `uniproc_fallback`
behaviour without the complicated reset.

```mermaid
flowchart TD
    A[BSP: allocator, physmap, CPU 0 state] --> B[discover_cpus]
    B --> C[smp_init: NCPUS, BSP_CPU_ID]
    C --> D[start_cpu for each non-BSP CPU]
    D --> E[AP arch entry]
    E --> F[ap_main: per-CPU state, timer, IPIs]
    F --> G[CPU_IS_READY and ap_boot_finished]
    G --> H[AP schedule loop]
    C --> I[wait for CPUs to become ready]
    I --> J[Machine.processors_count = ready count]
    J --> K[BSP: global clock and schedule loop]
```

### 4.5 Scheduling

- `enqueue(rp)` uses `rp->p_cpu`'s queues. If `rp->p_cpu` is the current CPU,
  keep the existing preemption check. Otherwise, if the target CPU is idle, send
  a schedule IPI.
- `dequeue(rp)` and `enqueue_head(rp)` use `rp->p_cpu`'s queues.
- `pick_proc()` reads the current CPU's queues and sets the current CPU's
  `bill_ptr`.
- `proc_no_time` and `notify_scheduler` operate on the process's CPU.
- `sched_proc(rp, priority, quantum, cpu)` validates `cpu` against `NCPUS` and
  `cpu_is_ready`, treats `-1` as "keep", and migrates a runnable process with
  `smp_schedule_migrate_proc` before changing `p_cpu`. This mirrors
  `.refs/minix-3.3.0/minix/kernel/system.c:621`.
- `SYS_SCHEDULE` and `SYS_SCHEDCTL` pass the CPU through instead of discarding
  it.
- Idle is per CPU: set `proc_ptr`/`bill_ptr` to this CPU's idle proc, set
  `cpu_is_idle`, release the BKL and halt. A schedule IPI wakes it.

The user-space scheduler owns placement policy. Start with all system processes
pinned to the BSP (they are the ones with device IRQs), and a simple
fewest-processes choice for user processes. The affinity mask already exists in
`SchedProc`.

### 4.6 Clock and timer

Split `timer_int_handler` into two layers:

```rust
fn clock_tick_global(mono: u64) {
    // BSP only: MONOTONIC, REALTIME, adjtime, bootwatch, CLOCK_TIMERS
}

fn clock_tick_cpu(cpu: u32) {
    // Every CPU: context_stop, user/sys accounting, virtual/profile timers,
    // quantum expiry, load sample contribution
}
```

The timer ISR calls `clock_tick_global` only when `cpu == bsp_id` and
`clock_tick_cpu` always. This is exactly the `cpu_is_bsp(cpuid)` guard in
`.refs/minix-3.3.0/minix/kernel/clock.c:95`.

Per-CPU timers:

- x86: add a LAPIC timer. Calibrate once on the BSP against the PIT, then
  program the same periodic count on every CPU. Mask the PIT IRQ once the LAPIC
  timer is live.
- riscv: each hart programs its own `stimecmp` (or SBI `set_timer`).
- aarch64: each core programs its own `CNTP_CVAL_EL0`.

Follow the reference's idle rule: an AP stops its local timer when it goes idle
and restarts it when switching to a user process; the BSP keeps ticking so
global time and the watchdog advance. A CPU that is running a user process
takes timer preemption normally.

### 4.7 IPC and cross-CPU control

The process table and IPC queues stay BKL-protected, so no IPC data structure
needs its own lock. The new work is placement and wakeup:

- `mini_send`/`mini_receive` deliver to a process on another CPU by setting
  `DELIVERMSG` and enqueuing it on `p_cpu`'s queue; `enqueue` sends the wake IPI.
- Direct `RTS_PROC_STOP` and `RTS_VMINHIBIT` writes in `do_vmctl`, exit/kill,
  and update paths route through `smp_schedule_stop_proc`,
  `smp_schedule_vminhibit`, and `smp_schedule_migrate_proc` when SMP is on.
  Those functions post to `SCHED_IPI_DATA[target]` and IPI the target; the
  target's `smp_sched_handler` runs under the BKL and applies the flags.
- `smp_ipi_sched_handler` acks the IPI and marks the interrupted user process
  preempted, matching `smp.c`.
- A process that blocks in a kernel call goes through the normal context-switch
  path, which releases the BKL. There is no kernel mutex to hold across a
  block.

### 4.8 TLB maintenance

Add two kernel-private fields to `Proc`:

```rust
p_cpu_mask: u32,    // allowed CPUs (SCHED affinity), initial 0xFFFF_FFFF
p_stale_tlb: u32,   // CPUs whose TLB may be stale for this process
```

Rules:

- Any mapping change for process P marks the current CPU's bit in
  `P.p_stale_tlb` if P is not the current process, and sends a TLB IPI to the
  CPU running P.
- `VMCTL_FLUSHTLB` sets all bits, and `lin_lin_copy` clears its own bit before
  using the address space. This is the reference's mechanism in
  `.refs/minix-3.3.0/minix/kernel/arch/i386/memory.c:176`.
- The kernel must not free a page-table page until every CPU that could walk it
  has acknowledged the shootdown. Holding the BKL prevents a concurrent walk by
  another CPU, but not a stale TLB entry.
- Per arch:
  - x86: `invlpg` for a VA, reload CR3 for a full flush, in the IPI handler.
  - riscv: `sfence.vma` (with `vaddr`/`asid` where useful) in the IPI handler.
  - aarch64: `tlbi ...is` is already broadcast to the inner-shareable domain,
    so `tlbi vmalle1is` / `tlbi vaae1is` need no IPI. The cost is that it
    flushes every CPU and every ASID; use the targeted forms once the first SMP
    pass is stable.

### 4.9 Floating point and per-CPU hardware

The FPU state is per process and must be saved and restored on the CPU that
runs it. The existing per-arch mechanisms stay, with the CPU-local parts made
per CPU:

- x86: `CR0`/`CR4`/`EFER` setup on each AP; `fpu_owner` is already in
  `CpuLocalVars`.
- riscv: set `mstatus.FS` on each hart; the existing switch-point saves stay.
- aarch64: set `CPACR_EL1` on each core; the frame SIMD area stays per process.

All of this happens in `ap_main` before the CPU is marked ready.

### 4.10 Allocators

The physical allocator and the VM bitmap allocator are global. Put a
`Spinlock` inside each public allocation path, ordered after the BKL, so AP
initialization and any future non-BKL caller cannot race. The current
`&mut self` API is not enough: two CPUs can reach the global pointer.

### 4.11 Panic, halt and shutdown

- `panic` publishes the CPU ID, sends a halt IPI/NMI to every ready CPU, waits
  briefly for `CPU_IS_STOPPED`, then halts. A CPU that does not stop is
  reported, not hidden.
- `smp_ipi_halt_handler` acks, stops its local timer, releases the BKL, and
  halts, matching `smp.c`.
- Shutdown stops APs before the reset, so a reset cannot be issued from a
  machine where an AP still holds the BKL.

### 4.12 Shared device buffers and the console

Device IRQs are pinned to the BSP, but a syscall can run on an AP and touch the
same device. The serial path is the one that exists today and it is not SMP
safe as written:

- `kernel/src/ser_input.rs` is a single-producer/single-consumer ring. The
  producer is the BSP serial ISR, but `read_blocking` also calls
  `hal::poll_console()` and `push_byte` while draining the UART from a syscall,
  and that syscall can run on an AP. Two producers race the `WRITE_IDX`
  protocol even though the indices are atomic.
- The x86 timer callback and the AArch64 IRQ handler drain the UART on every
  tick. If every CPU does that, an AP and the BSP read the same FIFO.

Resolution: make the UART and its ring BSP-only at both ends. The console
driver's kernel calls are handled on the BSP (or take a dedicated console lock),
the timer drain is `if cpu == bsp_id`, and an AP's `read_blocking` waits for the
BSP to feed the ring instead of polling the port itself. The same rule applies
to any future driver whose state is touched from a syscall path: the device IRQ
CPU and the syscall CPU must be the same, or the path needs a lock that the
driver documents.

## 5. Per-arch implementation

### 5.1 x86_64

**Topology.** Add `arch-x86_64/src/acpi.rs`: scan the EBDA and the BIOS area for
`RSD PTR `, walk RSDT/XSDT, then MADT. Parse LAPIC (type 0), I/O APIC (type 1),
interrupt source override (type 2), and x2APIC LAPIC (type 9) entries. Expose a
pure parser (`parse_madt(&[u8]) -> Topology`) so the host suite can run it on a
synthetic table. Our multiboot trampoline does not pass an ACPI pointer, so the
scan is the portable path.

**APIC activation.** `apic.rs` already detects the base, xAPIC/x2APIC and the
I/O APIC. Add:

- x2APIC register access (MSR `0x800 + (offset >> 4)`) for ICR, EOI, SVR, LVT.
- `send_ipi(dest, vector, delivery)` through the ICR (or the x2APIC ICR MSR).
- LAPIC timer (`APIC_TIMER_INITCNT`/`CURRCNT`/`DIV`), periodic mode, vector.
- LAPIC EOI in the IRQ path instead of the PIC EOI when APIC is enabled.
- I/O APIC RTE destination = BSP LAPIC ID for IRQ 1/4/12 (keyboard, serial,
  mouse), delivery fixed, physical destination.

If the MADT is absent or APIC init fails, keep the PIC/PIT path and boot one
CPU, printing a warning. This is the `no_apic` fallback.

**Per-CPU hardware.** Replace the single `BOOT_KSTACK`, `BOOT_IST1_STACK`,
`BOOT_IST2_STACK`, `BOOT_TSS`, `BOOT_GDT` with arrays of `MAX_CPUS`. Make the
syscall entry pointers per-CPU too: `syscall_abi::KERNEL_STACK_TOP` and
`SAVED_USER_RSP` are globals today (`arch-x86_64/src/asm.rs:1136,1143`), and two
CPUs entering `syscall_entry` would overwrite each other's kernel stack pointer
and saved user RSP. Read them through GS (or an indexed array) in the entry
stub, and make `save_proc_regs` read the current CPU's saved RSP. Each AP:

- loads its own TSS (`ltr`), points `rsp0` at its kernel stack and the IST
  entries at its exception stacks;
- executes `lidt` with the shared IDT (IDTR is per CPU);
- writes `IA32_GS_BASE = percpu`, `IA32_KERNEL_GS_BASE = 0`;
- writes `EFER` (`SCE`, `NXE`), `STAR`/`LSTAR`/`SFMASK`, `CR4` SSE bits;
- programs its LAPIC SVR, LINT0, LAPIC timer and enables interrupts.

The `swapgs` in `syscall_entry` and the conditional `swapgs` in `restore` and
the exception entries already assume GS holds the kernel pointer, so this makes
an existing assumption true rather than adding a new one.

**AP start.** A small real-mode-to-long-mode trampoline, copied to a free page
below 1 MiB (`0x8000` is a good default), with a mailbox holding the page-table
root, stack, 64-bit entry point, and CPU index. The BSP writes the mailbox,
`mfence`, then sends INIT followed by two SIPIs. The AP entry enables PAE,
paging and long mode, loads the 64-bit GDT, sets `rsp`, and calls
`ap_main(cpu)`. QEMU starts APs in the SIPI wait state, so this path is required
on every hypervisor.

**IPIs.** Add IDT vectors for schedule, halt and TLB shootdown. The handlers run
under the BKL (or before it is acquired, for halt), call `smp_sched_handler` /
`smp_ipi_sched_handler`, and EOI the LAPIC.

**Risks.** The GS-base change is the one that can expose latent assumptions;
land it with `-smp 1` first and add a per-CPU canary read through the same
path every entry uses.

### 5.2 riscv64

**Topology.** Extend `arch-common/src/fdt.rs` to enumerate `/cpus/cpu@N`:
`reg` is the hart ID, `status` says disabled, `riscv,isa` supplies the ISA
string. Keep the parser pure and host-testable. The BSP is the hart that
reaches `kmain` first.

**AP start.** Add SBI HSM calls to `arch-riscv64/src/sbi.rs`:
`sbi_hart_start(hartid, start_pc, opaque)` (EID `0x48534D`, FID 0) and
`sbi_hart_status` (FID 2). OpenSBI holds secondary harts in the STOPPED state,
so the BSP starts each one at `ap_entry`. If a platform instead enters all harts
at `_start`, the existing non-zero-hart park becomes a mailbox wait and the BSP
wakes it with an IPI rather than `hart_start`; detect `SBI_ERR_ALREADY_STARTED`
and take that path.

`ap_entry` must not clear BSS. It gets `a0 = hartid`, sets its own static stack
from a per-hart array, sets `stvec` and `sscratch`, enables SV39 with the boot
page table (`satp = BOOT_CR3`, then `sfence.vma`), sets `mstatus.FS`, enables
`sie.STIE|SEIE`, initializes its PLIC context, and calls `ap_main(cpu)`.

**Per-CPU state.** A `[PerCpuStorage; MAX_CPUS]` array indexed by
`mhartid` mapped through a small hw-to-logical table. `tp` remains the user
thread pointer and must not be repurposed; the trap entry already restores it
from the frame.

**PLIC.** Replace the hard-coded hart-0 constants with `plic_context(hart) =
2 * hart + 1` (M-mode context 0, S-mode context 1 on QEMU's `sifive_plic`).
Only the BSP enables UART IRQ 10 and claims external interrupts. An AP that
takes an external interrupt with no enabled source completes 0 and returns.

**IPIs.** Add `sbi_send_ipi(hart_mask, hart_mask_base)` (EID `0x735049`,
FID 0). The trap handler dispatches `scause == 1` (supervisor software
interrupt) to `smp_ipi_handler`, clearing `sip.SSIP` and then running the
schedule/halt/TLB action.

**TLB.** `satp` is per hart, and `sfence.vma` is local. Remote changes use the
TLB IPI (or SBI remote `sfence.vma`); `p_stale_tlb` decides when it is needed.
Use ASIDs once the basic path is stable, so a context switch does not require a
full flush.

**Risks.** OpenSBI version and HSM availability. Detect the extension at boot
and fall back to uniprocessor with a named warning if it is missing; do not hang
waiting for a hart that will never start.

### 5.3 aarch64

**Topology.** Parse the DTB `/cpus` node and each `cpu@N` `reg` (the MPIDR
affinity), plus `/psci` `method` (`hvc` or `smc`). QEMU `virt` with
`cortex-a57` and our current command line gives GICv2 and PSCI.

**AP start.** PSCI `CPU_ON` (`0xC4000003`) with `(target_mpidr,
entry_physical, context)`. The entry must be a physical address in the
identity-mapped window. Add a separate `ap_entry` assembly symbol: it must not
clear BSS, and it must handle the possible EL2 entry the way `kmain` does
before dropping to EL1. It then sets its per-CPU stack, `tpidr_el1`, `mair_el1`,
`ttbr0_el1 = boot_pgd`, `sctlr_el1.M`, `vbar_el1`, `cpacr_el1` (FP/SIMD),
`daifclr`, and calls `ap_main(cpu)`.

The boot PGD physical address is read from `TTBR0_EL1` on the BSP after
`enable_mmu` and published in a static; the APs share it. Kernel mappings are
present in every process's TTBR0, so the AP can switch to a process table when
it first schedules one.

**Per-CPU state.** `TPIDR_EL1` points at the per-CPU struct. `TPIDR_EL0` stays
the user thread pointer, loaded by `switch_to_user`.

**GIC.** GICv2 CPU-interface registers are banked per core. The BSP enables the
distributor once; each AP enables its own `GICC_CTLR`, sets `GICC_PMR`, and
enables PPI 30. SGI 0 is used for IPIs through `GICD_SGIR` with a one-CPU target
list, and is enabled in `GICD_ISENABLER0` for each CPU. The IRQ handler must
change: read `GICC_IAR`, dispatch INTID 30 (timer), 0 (IPI), 33 (UART on the
BSP), then write `GICC_EOIR`. The current handler acknowledges only the timer
through `CNTP_CTL_EL0` and would never see an SGI. Keep UART SPI 33 enabled only
on the BSP.

**Timer.** Each core programs `CNTP_CVAL_EL0`; the BSP advances global time.
The AP stops `CNTP_CTL_EL0` when idle and restarts it on the switch to a user
process.

**TLB.** `TLBI ...IS` already broadcasts to the inner-shareable domain, so the
current `vmalle1is`/`vaae1is` flushes are system-wide and correct. Keep them in
the first pass, then move to ASID-targeted `tlbi aside1is` once the scheduler is
stable.

**Risks.** The GICv2 banked-CPU-interface assumption and the PSCI conduit. Pin
the QEMU machine and CPU in the gate (as `crates/xtask/src/gate.rs` already
does) and fail with a clear message if GICv3 or a different conduit appears,
rather than misrouting interrupts.

### 5.4 sim and wasm32

`MAX_CPUS = 1`. `discover_cpus` reports the single CPU, `start_cpu` returns
`Unsupported`, and all SMP helpers take the no-op branch. `smp` must not be in
their feature set; a compile-time assertion makes that explicit. The host test
suite still exercises the generic topology, queue-selection and IPI-flag logic
through the simulator's per-CPU array with one entry.

The wasm worker design is a separate project: a shared linear memory,
`SharedArrayBuffer`, atomics in the link, and a host scheduler. It is not part
of this proposal and is not required for "all supported archs" to be honest.

## 6. Userland and ABI

- `Machine.processors_count` and `bsp_id` are filled by `bsp_finish_booting`
  from `NCPUS`/ready count. `Machine.apic_enabled` is set when APIC is active.
- The SCHED server fills `pick_cpu` with real load data from the per-CPU
  process counts, honours `cpu_mask`, keeps system processes on the BSP, and
  sends the chosen CPU in `SYS_SCHEDULE`/`SYS_SCHEDCTL`.
- RS accepts and validates the CPU hint (`RS_CPU_BSP`, `RS_CPU_DEFAULT`, and a
  concrete id below `processors_count`).
- procfs `/proc/cpuinfo` prints one block per online CPU, and a per-process
  `p_cpu` field is added to the process status file so a test (and a user) can
  observe placement.
- `sysconf(_SC_NPROCESSORS_CONF/ONLN)` reads the kernel count instead of the
  hard-coded 1 in `minix-libc/src/c_sys.rs:559`. The std PAL's
  `available_parallelism` follows.
- `GET_CPUINFO` is wired if it is not already.
- `Proc` gains only kernel-private fields (`p_cpu_mask`, `p_stale_tlb`); the
  public ABI does not change. The `Proc` size assertion against
  `IDLE_PROC_SIZE` in `kernel/src/proc.rs` must still hold.

## 7. Tests and gates

The host suite tests only pure logic, and each test must fail before its
change.

- Synthetic MADT and DTB buffers: CPU enumeration, BSP identification, hw-to-
  logical mapping, disabled-CPU handling.
- Ticket lock: a host test that spawns two scoped threads against the same lock
  and asserts mutual exclusion. `RUST_TEST_THREADS = 1` does not forbid an
  explicit thread inside one test.
- IPI handshake: post a flag, simulate the target handler, assert the sender
  only proceeds after the clear.
- Queue selection: with the simulator, set `p_cpu` to 0 and 1 and assert
  `enqueue` lands in the right array and `pick_proc` reads the local one.
- Clock split: assert that the timer dispatch calls `clock_tick_global` only
  when `cpu == bsp_id` and calls `clock_tick_cpu` on every CPU.

QEMU gates:

- Keep every existing gate at its current CPU count (`-smp 1` implicitly), so
  the UP path stays a regression suite.
- Add `cargo xtask gate smp --arch <arch> --cpus 4`, which passes `-smp 4` to
  QEMU (x86_64, riscv64, aarch64) and runs a scenario with these expectations:
  - `SMP: 4/4 CPUs online` on the serial log.
  - `nproc`/`sysconf`/`/proc/cpuinfo` report 4.
  - Four CPU-bound children, pinned one per CPU, all run and finish; their
    observed `p_cpu` values cover 0..3.
  - A cross-CPU request/reply pair (client pinned to one CPU, server to another)
    completes under a timeout.
  - A TLB stress loop maps and unmaps a page while a process on another CPU
    reads and writes it; no stale write is observed and no CPU hangs.
  - AP failure: a run with `-smp 1` still boots and `processors_count` is 1.
- Run the `smp` gate on all three hardware arches; the wasm and sim harnesses
  keep the one-CPU contract.
- Long-running soak: a bounded multi-hour `-smp 8` loop, not a per-edit gate.

Every gate prints a verdict and times out. A missing marker is a failure; a
serial log that stops is a failure, never a reason to raise the timeout.

## 8. Phased plan and acceptance

**M0, mechanics, no behaviour change.**
`MAX_CPUS` per arch; per-CPU arrays behind the existing accessors; indexed
queue accessors; a real ticket lock behind `SPINLOCKS_ACTIVE`; `cpu_id()`
returns a logical id. Acceptance: `cargo test --workspace`, clippy, and every
gate still pass at one CPU.

**M1, generic core.**
Topology structs, `smp_init`, `ap_main`, ready handshake, `smp_schedule`, IPI
handlers, BKL placement, per-CPU clock split, idle loop. The arches return one
CPU and their `start_cpu` is `Unsupported`. Acceptance: host tests for the
handshake and clock split, all UP gates green.

**M2, x86_64.**
ACPI/MADT, APIC activation, LAPIC timer, per-CPU GDT/TSS/IST/stacks, GS bases,
AP trampoline, IPIs, TLB shootdown. Acceptance: `-smp 2` boots, both CPUs
online, two CPU-bound user processes run concurrently, `-smp 1` still green.

**M3, riscv64.**
DTB CPU parse, SBI HSM, `ap_entry`, per-hart `stvec`/`sscratch`/`satp`, PLIC
contexts, IPI dispatch. Acceptance: same `-smp 2` scenario.

**M4, aarch64.**
DTB CPU parse, PSCI `CPU_ON`, `ap_entry`, TPIDR_EL1, per-core GICv2 and CNTP,
IAR/EOIR dispatch. Acceptance: same `-smp 2` scenario.

**M5, scheduler and userland.**
`p_cpu` honoured in enqueue/dequeue/schedule, SCHED `pick_cpu`, RS CPU hints,
procfs per-CPU output, `sysconf`/`nproc`. Acceptance: four processes land on
four CPUs under the `-smp 4` gate.

**M6, memory and stress.**
`p_stale_tlb`, remote TLB shootdown, allocator locks, cross-CPU IPC and stop/
migrate stress. Acceptance: the full `-smp 4` gate on all three arches, plus
the soak.

**M7, cleanup.**
Delete the `todo!()` paths, the duplicate `smp::cpu_set_freq`/`glo::cpu_set_freq`
split, and the misleading "SMP later" comments. Update
`.notes/porting_plan.md`, `KNOWN_ISSUES.md` and the skills. Decide whether SMP
is default-on or still selected by a boot variable.

Each milestone needs a test that fails without it. A boot with `-smp 4` is
evidence; the gate assertion is the regression test.

## 9. Risks and mitigations

- **x86 GS base.** `swapgs` is already in the entry paths but both bases are
  zero today. Set them and add a per-CPU canary that every entry/exit path
  reads. Land at `-smp 1` first.
- **BKL deadlock.** Document the lock order, keep the allocator a leaf lock,
  turn on `DEBUG_LOCK_CHECK`, and add a watchdog that prints the CPU holding
  the BKL. Never spin with a resource the holder needs.
- **Time inflation.** Only the BSP advances `MONOTONIC`/`REALTIME`; the AP
  timer is stopped when idle. Test the tick rate.
- **Interrupt misrouting.** APs take only timer and IPI. Assert that a device
  IRQ is handled on the BSP, and fail loudly if a GIC version or PSCI conduit
  differs from the pinned QEMU configuration.
- **Stale TLB entries.** `p_stale_tlb` plus shootdown, with a stress test that
  maps and unmaps while another CPU reads. Free no page-table page before the
  shootdown is acknowledged.
- **AP startup portability.** Bounded waits per CPU, a named warning, and a
  working UP fallback. Never hang on a hart or AP that will not start.
- **Allocator races.** A lock inside each allocator, after the BKL.
- **Kernel latency.** The BKL serializes kernel entry. Accept it for the first
  pass; the long-term remedy is per-subsystem locks, not a different model.
- **Scope creep into wasm.** Explicitly out of scope; the interface keeps wasm
  honest at one CPU.

## 10. Open decisions

- `MAX_CPUS` defaults: 32 for x86_64 (matching the C constant), 8 for riscv64
  and aarch64 (matching QEMU and the SCHED server's buffer). A boot variable or
  build option can lower it.
- Whether SMP becomes default-on at M7 or stays behind a boot flag
  (`smp=on`) for one release.
- xAPIC first or x2APIC first on x86. Recommendation: xAPIC first because
  `apic.rs` already models it, then add x2APIC once IPIs work.
- ASID/PCID in the first pass. Recommendation: no. Flush broadly first, then
  narrow after the scheduler is stable.
- Per-CPU idle timer stop versus keeping every AP tick. Recommendation: follow
  the reference (stop on AP idle) to keep time exact and idle cheap.
- Whether `arch-sim` ever gets threads. Recommendation: no; it exists to test
  pure logic, and the lock and queue tests can spawn their own host threads.

## 11. Acceptance criteria

- `-smp 4` boots on x86_64, riscv64 and aarch64; all four CPUs report ready;
  the full boot and userspace scenario passes.
- `-smp 1` remains green on every arch and every gate.
- Cross-CPU IPC, stop/migrate, and TLB shootdown stress pass under the new gate.
- Monotonic time advances at the configured rate, not N times faster.
- No `todo!()`, no "SMP later" comment, no hard-coded CPU 0 in scheduler, timer
  or IPC placement paths.
- A failed AP boot produces a named warning and a working uniprocessor system,
  never a hang.
- `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`,
  `just check`, `cargo xtask gate-arches`, and the new `smp` gate all pass.
