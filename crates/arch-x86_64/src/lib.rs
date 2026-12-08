//! x86_64-specific kernel code.
//!
//! These modules port the Minix 3.3.0 i386 headers to x86_64, adapting
//! for:
//! - 4-level page tables (PML4→PDPT→PD→PT) instead of 2-level
//! - 64-bit PTEs with NX bit (bit 63), 8 bytes per entry
//! - 16-byte IDT gate descriptors (64-bit offset split across two qwords)
//! - 64-bit TSS with RSP0/1/2 and IST1-7 fields
//! - `syscall`/`sysret` MSR-based syscall (not `int 0x80`)
//! - Full 16 GPR register set (rax–r15)
//! - System V AMD64 calling convention (not cdecl)
//! - Region descriptor with 64-bit base for LGDT/LIDT
//! - `swapgs`-based per-CPU data access via GS segment

#![no_std]

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

pub mod acpi;
pub mod alloc;
pub mod ap_trampoline;
pub mod apic;
pub mod arch_proc;
pub mod arch_syscall;
pub mod asm;
pub mod cpu_msr;
pub mod cpulocals;
pub mod cpuvar;
pub mod frame;
pub mod hal;
pub mod hw;
pub mod idt;
pub mod interrupt;
pub mod mcontext;
pub mod multiboot;
pub mod param;
pub mod pcb;
pub mod pci;
pub mod psl;
pub mod pte;
pub mod segments;
pub mod spinlock;
pub mod tss;
pub mod vmparam;

/// The CR3 value used during boot (identity-mapped page table).
/// Set during `init()` to the current CR3 value.
/// Used by syscall dispatch to switch between per-process and kernel
/// page tables.
pub static BOOT_CR3: AtomicU64 = AtomicU64::new(0);

/// Initialize x86_64 architecture subsystem.
pub fn init() {
    // Save the boot CR3 value for per-process page table management
    let cr3 = unsafe { asm::read_cr3() };
    BOOT_CR3.store(cr3, Ordering::Relaxed);

    // Enable NX and SCE (required for sysretq to work)
    unsafe {
        cpu_msr::enable_nxe_and_sce();
    }

    // Initialize the IDT with default interrupt gates and load via lidt.
    unsafe {
        idt::init_idt();
    }

    // Set up syscall MSRs (STAR, LSTAR, SF_MASK) for syscall/sysret.
    // The LSTAR entry point will be filled in when the syscall handler
    // is registered; for now we write 0 as a placeholder.
    unsafe {
        arch_syscall::setup_syscall_msrs(0);
    }
}

/// Per-CPU boot stacks for ring-3 to ring-0 transitions (RSP0) and the IST
/// exception stacks.
///
/// Only the BSP's stacks are static: keeping one 64 KiB kernel stack and two
/// small IST stacks in the image keeps the kernel's `.bss` footprint at its
/// pre-SMP size, which the allocator's free-frame layout depends on. Application
/// processors get their stacks from the frame allocator at start time (see
/// [`prepare_ap_stacks`]); their tops live in the `AP_*_TOP` tables.
struct BootStackCell<const N: usize>(UnsafeCell<[u8; N]>);
unsafe impl<const N: usize> Sync for BootStackCell<N> {}
impl<const N: usize> BootStackCell<N> {
    const fn new(val: [u8; N]) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut [u8; N] {
        self.0.get()
    }
    const fn size(&self) -> usize {
        N
    }
}

// 64 KiB: syscall/interrupt handlers share this stack, and deep kernel
// operations (e.g. the exec loader's page-table walk + stack setup) exceed the
// previous 4 KiB, overflowing into adjacent kernel data and corrupting caller
// registers.
static BOOT_KSTACK: BootStackCell<65536> = BootStackCell::new([0u8; 65536]);
/// IST1 stack for the page fault handler (BSP).
static BOOT_IST1_STACK: BootStackCell<4096> = BootStackCell::new([0u8; 4096]);
/// IST2 stack for the double fault handler (BSP).
static BOOT_IST2_STACK: BootStackCell<4096> = BootStackCell::new([0u8; 4096]);

/// Pages backing one AP's kernel stack: 16 pages is 64 KiB, matching the BSP's
/// static stack.
const AP_KSTACK_PAGES: usize = 16;
/// Size in bytes of one AP's kernel stack, matching [`BOOT_KSTACK`].
const AP_KSTACK_BYTES: u64 = (AP_KSTACK_PAGES * 4096) as u64;
/// Size in bytes of one AP IST stack, matching the BSP's IST stacks.
const AP_IST_BYTES: u64 = 4096;

/// Top of each AP's dynamically allocated kernel stack; 0 means not allocated.
/// Index 0 is never used because the BSP keeps the static [`BOOT_KSTACK`].
static AP_KSTACK_TOP: [AtomicU64; crate::cpulocals::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::cpulocals::MAX_CPUS];
/// Top of each AP's dynamically allocated IST1 stack; 0 means not allocated.
static AP_IST1_TOP: [AtomicU64; crate::cpulocals::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::cpulocals::MAX_CPUS];
/// Top of each AP's dynamically allocated IST2 stack; 0 means not allocated.
static AP_IST2_TOP: [AtomicU64; crate::cpulocals::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::cpulocals::MAX_CPUS];

/// Top of a boot stack, truncated to a 16-byte boundary.
///
/// `syscall_entry` pushes 14 regs (112 bytes) + 32 bytes of shadow space = 144
/// bytes before `call`, and the call pushes 8 more, so the callee expects
/// RSP = 8 (mod 16) and therefore the kernel stack top must be 0 (mod 16).
/// `BootStackCell` is only byte-aligned, so truncate down.
fn stack_cell_top<const N: usize>(cell: &BootStackCell<N>) -> u64 {
    (cell.get() as *mut u8 as u64 + cell.size() as u64) & !0x0F_u64
}

/// Top of logical CPU `cpu`'s kernel stack, 16-byte aligned.
///
/// The BSP (CPU 0) uses the static stack; an AP returns its allocated top, or
/// `None` before [`prepare_ap_stacks`]. A `cpu >= MAX_CPUS` is also `None`.
pub fn kstack_top(cpu: usize) -> Option<u64> {
    if cpu >= crate::cpulocals::MAX_CPUS {
        return None;
    }
    if cpu == 0 {
        return Some(stack_cell_top(&BOOT_KSTACK));
    }
    match AP_KSTACK_TOP[cpu].load(Ordering::Relaxed) {
        0 => None,
        top => Some(top),
    }
}

/// Base of logical CPU `cpu`'s per-CPU GDT, which the AP loads once it reaches
/// long mode and which carries that CPU's TSS descriptor.
///
/// Returns `None` when `cpu >= MAX_CPUS`, so the start path can skip a CPU it
/// has no storage for rather than publishing a bad mailbox.
pub fn boot_gdt_base(cpu: usize) -> Option<u64> {
    BOOT_GDT.get(cpu).map(|cell| cell.get() as u64)
}

/// Top of logical CPU `cpu`'s IST stack `n` (1 or 2), 16-byte aligned.
///
/// The BSP uses the static IST stacks; an AP returns its allocated top, or
/// `None` before [`prepare_ap_stacks`]. Returns `None` for an out-of-range CPU
/// or an `n` other than 1 or 2.
pub fn ist_top(cpu: usize, n: u32) -> Option<u64> {
    if cpu >= crate::cpulocals::MAX_CPUS {
        return None;
    }
    if cpu == 0 {
        let cell = match n {
            1 => &BOOT_IST1_STACK,
            2 => &BOOT_IST2_STACK,
            _ => return None,
        };
        return Some(stack_cell_top(cell));
    }
    let table = match n {
        1 => &AP_IST1_TOP,
        2 => &AP_IST2_TOP,
        _ => return None,
    };
    match table[cpu].load(Ordering::Relaxed) {
        0 => None,
        top => Some(top),
    }
}

/// Allocate this AP's kernel and IST stacks and record their tops.
///
/// Called on the BSP before starting the AP. Returns `true` for the BSP (its
/// stacks are static) and when the AP already has stacks, `false` for an
/// out-of-range CPU or when the frame allocator cannot supply the frames (the
/// AP is then skipped). On a partial failure it frees whatever it took.
///
/// Must run with the frame allocator initialized, on the BSP only: it allocates
/// before any AP exists, so the allocator is still single-writer here.
pub fn prepare_ap_stacks(cpu: usize) -> bool {
    if cpu == 0 {
        // The BSP already has the static stacks.
        return true;
    }
    if cpu >= crate::cpulocals::MAX_CPUS {
        return false;
    }
    if AP_KSTACK_TOP[cpu].load(Ordering::Relaxed) != 0 {
        return true;
    }

    // The frame allocator is initialized before the start path runs, and only
    // the BSP allocates here, so its page state has a single writer.
    let Some(kstack) = crate::alloc::alloc_phys_contig(AP_KSTACK_PAGES) else {
        return false;
    };
    let Some(ist1) = crate::alloc::alloc_phys_page() else {
        crate::alloc::free_phys_contig(kstack, AP_KSTACK_PAGES);
        return false;
    };
    let Some(ist2) = crate::alloc::alloc_phys_page() else {
        crate::alloc::free_phys_page(ist1);
        crate::alloc::free_phys_contig(kstack, AP_KSTACK_PAGES);
        return false;
    };

    // The physmap maps every physical frame in `BOOT_CR3` and in each process's
    // page tables, so the top of each frame is a valid AP stack address.
    let kstack_top = crate::hal::phys_to_virt(kstack + AP_KSTACK_BYTES) & !0x0F_u64;
    let ist1_top = crate::hal::phys_to_virt(ist1 + AP_IST_BYTES) & !0x0F_u64;
    let ist2_top = crate::hal::phys_to_virt(ist2 + AP_IST_BYTES) & !0x0F_u64;

    AP_KSTACK_TOP[cpu].store(kstack_top, Ordering::Relaxed);
    AP_IST1_TOP[cpu].store(ist1_top, Ordering::Relaxed);
    AP_IST2_TOP[cpu].store(ist2_top, Ordering::Relaxed);
    true
}

struct BootTssCell(UnsafeCell<crate::tss::Tss64>);
unsafe impl Sync for BootTssCell {}
impl BootTssCell {
    const fn new(val: crate::tss::Tss64) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut crate::tss::Tss64 {
        self.0.get()
    }
}
/// Per-CPU Task State Segment.
static BOOT_TSS: [BootTssCell; crate::cpulocals::MAX_CPUS] =
    [const { BootTssCell::new(crate::tss::Tss64::new_zeroed()) }; crate::cpulocals::MAX_CPUS];

struct BootGdtCell(UnsafeCell<[u64; segments::NGDT as usize]>);
unsafe impl Sync for BootGdtCell {}
impl BootGdtCell {
    const fn new(val: [u64; segments::NGDT as usize]) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut [u64; segments::NGDT as usize] {
        self.0.get()
    }
}

/// Initial GDT contents shared by every CPU. Entry 7 (the TSS descriptor) is
/// filled per CPU at runtime with that CPU's TSS address.
const BOOT_GDT_TEMPLATE: [u64; segments::NGDT as usize] = [
    0x0000000000000000, // 0: NULL
    0x00AF9A0000000000, // 1: kernel code (sel 0x08)
    0x00CFF2000000FFFF, // 2: user data (sel 0x13)
    0x00AFFA000000FFFF, // 3: user code (sel 0x1B)
    0x00CF920000000000, // 4: kernel data (sel 0x23)
    0,                  // 5: LDT (unused)
    0,                  // 6: CPU (unused)
    0,                  // 7: TSS (filled at runtime)
    0,                  // 8: user FS (unused)
    0,                  // 9: user GS (unused)
    0,
    0,
    0,
    0,
    0,
    0,
];

/// Per-CPU GDT (16 entries); entry 7 carries this CPU's TSS descriptor.
static BOOT_GDT: [BootGdtCell; crate::cpulocals::MAX_CPUS] =
    [const { BootGdtCell::new(BOOT_GDT_TEMPLATE) }; crate::cpulocals::MAX_CPUS];

/// Set up logical CPU `cpu`'s TSS, GDT, IDT and GS base for ring-3 entry.
///
/// Loads that CPU's own GDT (with its TSS descriptor) and the shared IDT, seeds
/// the per-CPU record, and points `IA32_GS_BASE` at it so `swapgs` and the
/// GS-relative syscall entry read this CPU's state. Does nothing when
/// `cpu >= MAX_CPUS`, or when the CPU has no stack (an AP whose stacks were
/// never allocated should not have been started).
///
/// # Safety
///
/// Must be called in ring 0. Executes the privileged instructions `lgdt`,
/// `ltr`, `lidt` and `wrmsr`.
pub unsafe fn init_tss_for_cpu(cpu: usize) {
    use core::ptr;
    use segments::GTSS_SEL;

    if cpu >= crate::cpulocals::MAX_CPUS {
        return;
    }
    // A missing stack means the AP was not prepared (or its allocation failed),
    // so leave its TSS untouched rather than point RSP0/IST at zero.
    let Some(rsp0) = kstack_top(cpu) else {
        return;
    };
    let Some(ist1_top) = ist_top(cpu, 1) else {
        return;
    };
    let Some(ist2_top) = ist_top(cpu, 2) else {
        return;
    };

    // SAFETY: `cpu < MAX_CPUS`, so every index below is in range and the
    // static pointers are valid; the privileged instructions require ring 0,
    // which the caller guarantees.
    unsafe {
        // Fill this CPU's TSS.
        let tss = BOOT_TSS[cpu].get();
        (*tss).set_rsp0(rsp0);
        (*tss).set_ist(1, ist1_top);
        (*tss).set_ist(2, ist2_top);

        // Write this CPU's TSS descriptor at GTSS_SEL in its GDT.
        let gdt = BOOT_GDT[cpu].get() as *mut u8;
        let tss_addr = tss as u64;
        let tss_limit = 103u32;
        let tss_desc = gdt.add(GTSS_SEL as usize * 8);
        let low: u64 = (tss_limit as u64 & 0xFFFF)
            | ((tss_addr & 0xFFFF) << 16)
            | (((tss_addr >> 16) & 0xFF) << 32)
            | (0x89u64 << 40)
            | ((((tss_limit >> 16) as u64) & 0x0F) << 48)
            | (((tss_addr >> 24) & 0xFF) << 56);
        let high: u64 = (tss_addr >> 32) & 0xFFFFFFFF;
        ptr::write_unaligned(tss_desc as *mut u64, low);
        ptr::write_unaligned(tss_desc.add(8) as *mut u64, high);

        // Load this CPU's GDT.
        let gdt_base = gdt as u64;
        let gdt_limit = ((segments::NGDT as usize * 8) - 1) as u16;
        let mut gdtr = [0u8; 10];
        ptr::write_unaligned(gdtr.as_mut_ptr() as *mut u16, gdt_limit);
        ptr::write_unaligned(gdtr.as_mut_ptr().add(2) as *mut u64, gdt_base);
        crate::asm::lgdt(&gdtr);

        // Load this CPU's task register.
        crate::asm::ltr(GTSS_SEL << 3);

        // IDTR is per CPU; load the shared IDT the same way `init_idt` does.
        let idtr = segments::RegionDescriptor64 {
            limit: (core::mem::size_of::<idt::Idt>() - 1) as u16,
            base: idt::IDT.get() as *const idt::Idt as u64,
        };
        crate::asm::lidt(&*(core::ptr::addr_of!(idtr) as *const [u8; 10]));

        // Seed the per-CPU record and point GS at it so `swapgs` and the
        // GS-relative syscall entry resolve this CPU's fields.
        let vars = crate::cpulocals::cpu_local_vars(cpu);
        if !vars.is_null() {
            (*vars).kernel_stack_top = rsp0;
            (*vars).cpu_index = cpu as u32;
            // A fresh CPU has no captured syscall frame; seed it explicitly so
            // a re-init cannot inherit a stale user RSP.
            (*vars).saved_user_rsp = 0;
            crate::asm::wrmsr(cpu_msr::msr::GS_BASE, vars as u64);
            crate::asm::wrmsr(cpu_msr::msr::KERNEL_GS_BASE, 0);
        }
    }
}

/// Set up the BSP's TSS and GDT required for ring-3 interrupts.
///
/// Must be called once during boot, on the BSP, before entering user mode.
/// This is logical CPU 0's per-CPU setup, including the `IA32_GS_BASE` that the
/// GS-relative syscall entry reads.
///
/// # Safety
///
/// Must be called in ring 0.
#[cfg(target_os = "minix")]
pub unsafe fn init_tss_for_boot() {
    // SAFETY: privileged setup, caller in ring 0; logical CPU 0 is always a
    // valid index.
    unsafe {
        init_tss_for_cpu(0);
    }
}

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn boot_cr3_initialized() {
        // init() is not called in tests; verify default.
        assert_eq!(BOOT_CR3.load(core::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn modules_compile() {
        // Verify all new modules export their expected public items.
        let _ = arch_syscall::SYSCALL_CS;
        let _ = arch_syscall::SYSRET_CS;
        // IDT is a mutable static; just check address exists.
        #[allow(static_mut_refs)]
        let _ = core::ptr::addr_of!(idt::IDT);
    }

    #[test]
    fn kstack_top_is_aligned_and_bsp_only() {
        let s0 = kstack_top(0).expect("cpu 0 kernel stack exists");
        assert_eq!(s0 % 16, 0, "cpu 0 kstack top must be 16-byte aligned");
        // An AP's stack is allocated at start time by `prepare_ap_stacks`; before
        // that (and on the host, where the allocator never runs) there is none.
        assert!(kstack_top(1).is_none(), "cpu 1 has no stack before it is prepared");
    }

    #[test]
    fn kstack_top_out_of_range_is_none() {
        assert!(kstack_top(cpulocals::MAX_CPUS).is_none());
    }

    #[test]
    fn boot_gdt_base_is_per_cpu_and_checked() {
        let g0 = boot_gdt_base(0).expect("cpu 0 gdt exists");
        let g1 = boot_gdt_base(1).expect("cpu 1 gdt exists");
        assert_ne!(g0, g1, "each CPU gets its own GDT");
        assert!(boot_gdt_base(cpulocals::MAX_CPUS).is_none());
    }

    #[test]
    fn ist_top_is_aligned_for_the_bsp() {
        let a = ist_top(0, 1).expect("cpu 0 IST1 exists");
        let b = ist_top(0, 2).expect("cpu 0 IST2 exists");
        assert_eq!(a % 16, 0, "IST1 top must be 16-byte aligned");
        assert_eq!(b % 16, 0, "IST2 top must be 16-byte aligned");
        assert_ne!(a, b, "IST1 and IST2 are distinct stacks");
        // AP IST stacks are allocated at start time.
        assert!(ist_top(1, 1).is_none());
        assert!(ist_top(1, 2).is_none());
    }

    #[test]
    fn ist_top_invalid_args_are_none() {
        // Only IST slots 1 and 2 exist.
        assert!(ist_top(0, 0).is_none());
        assert!(ist_top(0, 3).is_none());
        // Out-of-range CPU.
        assert!(ist_top(cpulocals::MAX_CPUS, 1).is_none());
    }
}
