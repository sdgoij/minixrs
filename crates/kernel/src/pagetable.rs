//! Page table management (x86_64: 4-level PML4→PDPT→PD→PT).
//!
//! Provides page table allocation, walking, mapping, and unmapping.
//! Architecture-specific constants and operations come from `crate::hal`.

// Re-export page table constants and basic operations from hal
pub use crate::hal::{
    MAP_EXEC, MAP_NX, MAP_PRESENT, MAP_READ, MAP_USER, MAP_WRITE, MAX_USER_ADDRESS, PAGE_SIZE,
    boot_cr3, write_cr3,
};

/// Page table entry type (arch-specific, provided by HAL).
pub use crate::hal::PtEntry;

// PTE index extraction via generic HAL function.
// Convenience wrappers for each level (name matches x86_64 convention).
pub const fn pml4_index(va: u64) -> usize {
    crate::hal::pt_index(va, 3)
}
pub const fn pdpt_index(va: u64) -> usize {
    crate::hal::pt_index(va, 2)
}
pub const fn pd_index(va: u64) -> usize {
    crate::hal::pt_index(va, 1)
}
pub const fn pt_l0_index(va: u64) -> usize {
    crate::hal::pt_index(va, 0)
}

// PTE bit masks (now delegated to HAL so pagetable.rs is arch-agnostic)
pub const PG_P: u64 = crate::hal::pte_present();
pub const PG_RW: u64 = crate::hal::pte_writable();
pub const PG_U: u64 = crate::hal::pte_user();
pub const PG_PS: u64 = crate::hal::pte_large_page();
pub const PG_G: u64 = crate::hal::pte_global();
pub const PG_FRAME: u64 = crate::hal::pte_frame_mask();
pub const PG_PTEMASK: u64 = crate::hal::pte_flags_mask();

/// Error indicating the virtual address is not mapped in the page table.
pub use crate::hal::PageNotMapped;

/// Clear the write bit in a leaf PTE for a given CR3 and VA.
/// This makes the page read-only for COW.
/// Returns Ok if the PTE was updated, Err if the page is not mapped.
pub use crate::hal::clear_rw;

/// Return the saved CR3 value for a process, or 0 if the process has no
/// per-process page table.
pub fn get_proc_cr3(ep: i32) -> u64 {
    let slot = crate::table::endpoint_slot(ep);
    let rp = crate::table::proc_addr(slot);
    if rp.is_null() {
        return 0;
    }
    unsafe { (*rp).p_seg.p_cr3 }
}

// PTE index extraction via generic HAL function.
// Convenience wrappers for each level (name matches x86_64 convention).
#[derive(Debug, Clone, Copy)]
pub struct PageWalkResult {
    /// The *physical* address of the entry, so a caller can put it back in a PTE.
    pub pte_phys: u64,
    /// The kernel's pointer to that same entry, through the physmap — what a caller writes to.
    /// It is deliberately not `pte_phys` as a pointer: the identity address of a table page is
    /// one a user window can occupy (`.notes/physmap.md` D4).
    pub pte_virt: *mut u64,
    pub pte_value: u64,
    pub level: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageTableError {
    OutOfMemory,
    NotMapped,
    AlreadyMapped,
    InvalidArgument,
}

pub(crate) unsafe fn alloc_pt_page() -> Result<u64, PageTableError> {
    unsafe {
        match crate::hal::alloc_phys_page() {
            Some(addr) => Ok(addr),
            None => Err(PageTableError::OutOfMemory),
        }
    }
}

/// Release a page-table page allocated by [`alloc_pt_page`].
///
/// The arch HAL's `free_phys_contig` is the same operation; this names the one-page case the
/// page-table allocator hands out, so a caller that allocated a root with `alloc_pt_page` does not
/// have to spell "one page" itself.
pub(crate) unsafe fn free_pt_page(pa: u64) {
    unsafe { crate::hal::free_phys_contig(pa, 1) };
}

/// The kernel's pointer to the page table at physical address `table_phys`.
///
/// Every table access goes through the physmap rather than through the identity map. The kernel
/// runs on the calling process's page tables, so the *identity* address of a table page is a
/// virtual address that process's own window can occupy — and a table page the allocator hands out
/// inside that window would make every walk in the system read whatever the process put there,
/// silently (`KNOWN_ISSUES.md` item 38, `.notes/physmap.md` D4). The physmap is above every user address,
/// so it cannot be shadowed.
///
/// Host tests are the exception, and deliberately so: they have no physmap and fabricate tables in
/// ordinary buffers whose "physical" address is the buffer's own (see `fill_fake_pt` in `grants`
/// and `ipc`), so there the identity is what keeps those fixtures working. The kernel, the QEMU
/// suite and the boot tests all take the translation, which is the behaviour that matters.
///
/// This is the only sanctioned way to turn a physical address into a pointer, in this crate and in
/// `kernel-boot`: a caller that derefs a `pte_to_phys`/`alloc_phys_*` result directly is reaching
/// through the identity map, which is the map `.notes/physmap.md` P4 shrinks.
#[inline]
pub fn table_ptr(table_phys: u64) -> *mut PtEntry {
    #[cfg(test)]
    let ptr = table_phys as *mut PtEntry; // physmap-ok: host fixtures have no physmap; the arm below is the conversion
    #[cfg(not(test))]
    let ptr = crate::hal::phys_to_virt(table_phys) as *mut PtEntry;
    ptr
}

/// The kernel's pointer to the physical *frame* at `pa` — data, not a page table.
///
/// The same conversion, and the same host-test exception, as [`table_ptr`]: the kernel reaches a
/// physical frame through the physmap, and a host test has no physmap and hands over the address of
/// an ordinary buffer. Frames are P3's work in `.notes/physmap.md`, tables P2b's.
#[inline]
pub fn frame_ptr(pa: u64) -> *mut u8 {
    #[cfg(test)]
    let ptr = pa as *mut u8; // physmap-ok: host fixtures have no physmap; the arm below is the conversion
    #[cfg(not(test))]
    let ptr = crate::hal::phys_to_virt(pa) as *mut u8;
    ptr
}

unsafe fn read_pte(pt_virt: *const PtEntry) -> PtEntry {
    unsafe { core::ptr::read(pt_virt) }
}

unsafe fn write_pte(pt_virt: *mut PtEntry, value: PtEntry) {
    unsafe {
        core::ptr::write(pt_virt, value);
    }
}

/// Walk the page table to find the PTE for a virtual address.
///
/// Uses `hal::pt_levels()` and `hal::pt_index()` for an arch-generic walk.
/// Returns `level` in the range 1..=N where N = `hal::pt_levels()`:
/// - level 1 = PT (4KB page)
/// - level 2 = PD (x86_64) / PMD (SV39) — 2MB huge page
/// - level 3 = PDPT (x86_64) / PUD (SV39) — 1GB huge page
///
/// `cr3` is the physical address of the root page table.
///
/// # Safety
///
/// `cr3` must point to a valid, identity-mapped root page table.
pub unsafe fn walk(cr3: u64, va: u64) -> Result<PageWalkResult, PageTableError> {
    unsafe {
        let levels = crate::hal::pt_levels();
        let mut table_phys = cr3;

        // Walk from the top non-leaf level down to level 1 (just above PT).
        for level in (1..levels).rev() {
            let idx = crate::hal::pt_index(va, level);
            let pte_addr = table_ptr(table_phys).add(idx);
            let pte = read_pte(pte_addr);

            if pte & PG_P == 0 {
                return Err(PageTableError::NotMapped);
            }

            // If this is a huge page (PG_PS set at a non-leaf level), return here.
            if pte & PG_PS != 0 {
                return Ok(PageWalkResult {
                    pte_phys: table_phys + (idx as u64) * 8,
                    pte_virt: pte_addr,
                    pte_value: pte,
                    level: level + 1,
                });
            }

            table_phys = crate::hal::pte_to_phys(pte);
        }

        // Level 0 (PT — 4KB page).
        let idx = crate::hal::pt_index(va, 0);
        let pte_addr = table_ptr(table_phys).add(idx);
        let pte = read_pte(pte_addr);

        if pte & PG_P == 0 {
            return Err(PageTableError::NotMapped);
        }

        Ok(PageWalkResult {
            pte_phys: table_phys + (idx as u64) * 8,
            pte_virt: pte_addr,
            pte_value: pte,
            level: 1,
        })
    }
}

/// Map a 4KB page. Allocates intermediate page tables as needed.
///
/// Uses `hal::pt_levels()` and `hal::pt_index()` for an arch-generic walk.
/// If a huge page is encountered at a non-leaf level, it is split into
/// 512 × 4KB PTEs before the requested page is mapped.
///
/// # Safety
///
/// `cr3` must point to a valid, identity-mapped root page table.
pub unsafe fn map_page(cr3: u64, va: u64, pa: u64, flags: u64) -> Result<(), PageTableError> {
    unsafe {
        let levels = crate::hal::pt_levels();
        let pte_flags = (flags & PG_PTEMASK) | PG_P | crate::hal::pte_leaf_flags();
        let pte_val = crate::hal::build_pte(pa, pte_flags);
        let mut table_phys = cr3;
        // A split replaces one huge entry with 512 small ones covering the whole 2 MiB (or 1 GiB)
        // range it mapped, so flushing the one address below is not enough: every other translation
        // in that range keeps whatever the CPU already holds for it, and an access through the stale
        // entry neither takes the new permissions nor faults where the new entries say it should.
        // The range is recorded here so the split path can invalidate all of it.
        let mut split = false;

        // Walk from the top non-leaf level down to level 1.
        for level in (1..levels).rev() {
            // Validate table_phys before dereferencing.
            // Physical addresses must be within the identity-mapped range.
            if !crate::hal::pte_is_valid_phys(table_phys) {
                return Err(PageTableError::InvalidArgument);
            }
            let table = table_ptr(table_phys);
            let idx = crate::hal::pt_index(va, level);
            let pte_addr = table.add(idx);
            let pte = read_pte(pte_addr);

            table_phys = if pte & PG_P == 0 {
                // No entry — allocate a new page table page and zero it.
                let p = alloc_pt_page()?;
                // Zero the entire page so stale data doesn't masquerade as
                // valid PTEs on subsequent lookups at different indices.
                #[cfg(not(target_arch = "aarch64"))]
                core::ptr::write_bytes(table_ptr(p) as *mut u8, 0, 4096);
                #[cfg(target_arch = "aarch64")]
                for i in 0..512 {
                    core::ptr::write_volatile((table_ptr(p)).add(i), 0);
                }
                let branch_flags = crate::hal::pte_nonleaf_flags();
                write_pte(pte_addr, crate::hal::build_pte(p, branch_flags));
                p
            } else if pte & PG_PS != 0 {
                // Huge page — split into 512 entries at the next level down.
                // The step size depends on the level being created:
                //   level-1 = 0: 4KB entries (leaf, L0/PT)
                //   level-1 = 1: 2MB entries (PD/L1)
                //   level-1 = 2: 1GB entries (PDPT/L2)
                split = true;
                let pt_phys = alloc_pt_page()?;
                let base_pa = crate::hal::pte_to_phys(pte);
                let next_level = level - 1;
                let step = crate::hal::PAGE_SIZE << (next_level * 9);
                // Permissions from the original huge page, arch-adjusted.
                let pte_flags_src = crate::hal::pte_split_flags(pte, next_level);
                let pt_virt = table_ptr(pt_phys);
                for i in 0..512u64 {
                    let pte_pa = base_pa + i * step;
                    write_pte(
                        pt_virt.add(i as usize),
                        crate::hal::build_pte(pte_pa, pte_flags_src),
                    );
                }
                write_pte(
                    pte_addr,
                    crate::hal::build_pte(pt_phys, crate::hal::pte_nonleaf_flags()),
                );
                pt_phys
            } else {
                crate::hal::pte_to_phys(pte)
            };
        }

        // Level 0 (PT — write the final PTE).
        let pt = table_ptr(table_phys);
        let idx = crate::hal::pt_index(va, 0);
        let pte_addr = pt.add(idx);
        write_pte(pte_addr, pte_val);
        // Flush so the new mapping is visible. Without this, stale read-only TLB entries (e.g.,
        // from COW protection) persist and cause repeated page faults. A split changed 512
        // translations, not one, so it takes the full flush.
        if split {
            crate::hal::tlb_flush();
        } else {
            crate::hal::tlb_flush_page(va);
        }
        Ok(())
    }
}

/// CPUs (other than `mycpu`) whose current process runs page-table root `root`.
/// `root_of(cpu)` returns the root a CPU currently runs, or `None` to skip it
/// (idle, offline). Loading a different root evicts the old one, and the BKL
/// serialises kernel-mode root switches against this mapping change, so only a
/// CPU actively running `root` can serve a stale translation.
#[cfg(any(
    test,
    all(
        target_os = "minix",
        any(target_arch = "x86_64", target_arch = "riscv64")
    )
))]
fn shootdown_mask_for(
    root: u64,
    ncpus: u32,
    mycpu: u32,
    root_of: impl Fn(u32) -> Option<u64>,
) -> u32 {
    let mut mask = 0u32;
    for cpu in 0..ncpus.min(32) {
        if cpu == mycpu {
            continue;
        }
        if root_of(cpu) == Some(root) {
            mask |= 1u32 << cpu;
        }
    }
    mask
}

/// Flush the TLBs of the other CPUs that are running `root` after a local
/// mapping change.
///
/// Only a CPU actively running the changed address space can hold a stale
/// translation: loading any other root evicts the old entries, and the BKL
/// serialises a kernel-mode temporary switch against this change. So the IPI is
/// narrowed to the CPUs whose current process uses `root` rather than every
/// ready CPU. x86_64 rings a TLB IPI per such CPU and waits for each
/// acknowledgement, and riscv64 does the same over its single software
/// interrupt, whose SBI delivery carries a pending-work bit. aarch64's
/// `tlbi ...is` is already broadcast to the inner-shareable domain by the local
/// flush, so it compiles to nothing here. A uniprocessor boot, or a target that
/// never came online, is skipped.
///
/// # Safety
///
/// Must be called with the BKL held at recursion depth one and interrupts
/// disabled; the shootdown drops and reacquires the BKL around its wait.
#[cfg(all(
    target_os = "minix",
    any(target_arch = "x86_64", target_arch = "riscv64")
))]
unsafe fn shoot_down_other_cpus(root: u64) {
    let ncpus = crate::smp::NCPUS
        .load(core::sync::atomic::Ordering::Relaxed)
        .min(crate::smp::CONFIG_MAX_CPUS as u32);
    if ncpus <= 1 {
        return;
    }
    let mycpu = unsafe { crate::smp::cpu_id() };
    let mask = shootdown_mask_for(root, ncpus, mycpu, |cpu| {
        if !crate::smp::cpu_is_ready(cpu) {
            return None;
        }
        let p = crate::hal::sched_current_proc_cpu(cpu) as *mut crate::proc::Proc;
        if p.is_null() {
            return None;
        }
        // SAFETY: the BKL is held, so the proc table entry is stable.
        Some(unsafe { (*p).p_seg.p_cr3 })
    });
    if mask != 0 {
        // SAFETY: the caller holds the BKL at depth one.
        unsafe { crate::smp::smp_tlb_shootdown(mask) };
    }
}

/// This arch has no remote TLB shootdown here.
///
/// # Safety
///
/// No preconditions; aarch64's local `tlbi ...is` already broadcasts to every
/// CPU that could cache the entry, so no IPI is needed.
#[cfg(not(all(
    target_os = "minix",
    any(target_arch = "x86_64", target_arch = "riscv64")
)))]
unsafe fn shoot_down_other_cpus(_root: u64) {}

/// Unmap a single 4KB page. Returns the old PTE value.
///
/// # Safety
///
/// `cr3` must point to a valid PML4.
pub unsafe fn unmap_page(cr3: u64, va: u64) -> Result<u64, PageTableError> {
    unsafe {
        let result = walk(cr3, va)?;
        if result.level != 1 {
            return Err(PageTableError::InvalidArgument);
        }
        write_pte(result.pte_virt, 0);
        crate::hal::tlb_flush_page(va);
        // The local flush only covers this CPU; a CPU still running this
        // address space may have cached the entry and must be invalidated
        // before the frame is reused.
        shoot_down_other_cpus(cr3);
        Ok(result.pte_value)
    }
}

/// Clear the page-table entry for a 4KB page, splitting any covering huge
/// page into 4KB entries first. Unlike `unmap_page`, which rejects huge
/// pages, this leaves the range genuinely unmapped so any later access
/// (user or kernel mode) faults.
///
/// Used by lazy mmap: per-process page tables copy the kernel's identity
/// map, and windows above 1 GiB are supervisor-only. A kernel-mode copy
/// into such a page does not fault — it silently aliases the identity
/// mapping (writes land beyond RAM, reads return garbage). Splitting and
/// clearing the entries makes the region fault on every access.
///
/// Returns `Ok` if the page was already unmapped.
///
/// # Safety
///
/// `cr3` must point to a valid root page table, and the caller must hold the
/// BKL at recursion depth one with interrupts disabled: on x86_64 and riscv64
/// the remote shootdown drops and reacquires the lock around its wait. Both
/// callers (the exec path and `VM_PAGING_CLEAR`) run inside a syscall or kernel
/// call handler with that invariant.
pub unsafe fn clear_page(cr3: u64, va: u64) -> Result<(), PageTableError> {
    unsafe {
        let levels = crate::hal::pt_levels();
        let mut table_phys = cr3;
        // As in `map_page`: a split rewrites 512 translations at once, so only a full flush makes
        // the cleared range fault the way this function promises it will.
        let mut split = false;

        // Walk from the top non-leaf level down to level 1, splitting any
        // huge page that covers `va` into its children on the way down.
        for level in (1..levels).rev() {
            if !crate::hal::pte_is_valid_phys(table_phys) {
                return Err(PageTableError::InvalidArgument);
            }
            let table = table_ptr(table_phys);
            let idx = crate::hal::pt_index(va, level);
            let pte_addr = table.add(idx);
            let pte = read_pte(pte_addr as *const PtEntry);

            if pte & PG_P == 0 {
                // Nothing mapped here — already clear.
                return Ok(());
            }

            if pte & PG_PS != 0 {
                // Huge page covering va: split into 512 children, preserving
                // the original page's flags (mirrors map_page's split).
                split = true;
                let pt_phys = alloc_pt_page()?;
                let base_pa = crate::hal::pte_to_phys(pte);
                let next_level = level - 1;
                let step = crate::hal::PAGE_SIZE << (next_level * 9);
                let pte_flags_src = crate::hal::pte_split_flags(pte, next_level);
                let pt_virt = table_ptr(pt_phys);
                for i in 0..512u64 {
                    write_pte(
                        pt_virt.add(i as usize),
                        crate::hal::build_pte(base_pa + i * step, pte_flags_src),
                    );
                }
                write_pte(
                    pte_addr,
                    crate::hal::build_pte(pt_phys, crate::hal::pte_nonleaf_flags()),
                );
                table_phys = pt_phys;
            } else {
                table_phys = crate::hal::pte_to_phys(pte);
            }
        }

        // Level 0 — clear the leaf entry.
        let pt = table_ptr(table_phys);
        let idx = crate::hal::pt_index(va, 0);
        write_pte(pt.add(idx), 0);
        if split {
            crate::hal::tlb_flush();
        } else {
            crate::hal::tlb_flush_page(va);
        }
        // The local flush covers only this CPU. A CPU still running this address
        // space can hold the cleared translation and must be invalidated before
        // the page is reused, exactly as `unmap_page` does. The exec call site
        // clears a fresh root no CPU runs, so the mask is empty there; the
        // `VM_PAGING_CLEAR` call site clears a live `cr3` and needs the IPI.
        shoot_down_other_cpus(cr3);
        Ok(())
    }
}

/// Unmap a range of pages.
///
/// # Safety
///
/// `cr3` must point to a valid PML4.
pub unsafe fn unmap_range(cr3: u64, va: u64, size: u64) -> Result<(), PageTableError> {
    unsafe {
        let start = va & !0xFFF;
        let end = ((va + size + 0xFFF) & !0xFFF).min(MAX_USER_ADDRESS);
        let mut cur = start;
        while cur < end {
            let _ = unmap_page(cr3, cur);
            cur += 0x1000;
        }
        Ok(())
    }
}

pub const PF_PRESENT: u32 = 0x01;
pub const PF_WRITE: u32 = 0x02;
pub const PF_USER: u32 = 0x04;
pub const PF_RESERVED: u32 = 0x08;
pub const PF_INSTR: u32 = 0x10;

/// Page fault information for diagnostic / signal delivery.
#[derive(Debug, Clone, Copy)]
pub struct PageFaultInfo {
    pub va: u64,
    pub present: bool,
    pub write: bool,
    pub user: bool,
    pub reserved: bool,
    pub instruction: bool,
    pub protection: bool,
}

/// Decode a page fault error code into structured information.
pub fn decode_page_fault(va: u64, err: u32) -> PageFaultInfo {
    PageFaultInfo {
        va,
        present: err & PF_PRESENT != 0,
        write: err & PF_WRITE != 0,
        user: err & PF_USER != 0,
        reserved: err & PF_RESERVED != 0,
        instruction: err & PF_INSTR != 0,
        protection: err & PF_PRESENT != 0 && err & PF_WRITE != 0,
    }
}

/// Apply NX permissions to kernel BSS pages in a per-process page table.
///
/// The kernel is identity-mapped at virtual address 0x200000 as a single 2MB
/// huge page. This function splits that 2MB PDE into 512 × 4KB PTEs so that
/// per-page attributes can be applied, then:
///   - Sets `PG_NX` on BSS pages (preventing code execution from BSS)
///   - Clears `PG_G` on BSS entries (so TLB entries are flushed on CR3 switch).
///
/// Splits the kernel's 2MB identity-mapped huge page into 4KB PTEs and
/// sets NX on BSS pages (if the kernel is mapped as a huge page at boot).
///
/// The kernel virtual address is obtained from `hal::kern_vaddr()`.
///
/// # Safety
///
/// `cr3` must point to a valid, identity-mapped root page table.
pub unsafe fn pt_mapkernel(cr3: u64) -> Result<(), PageTableError> {
    if cr3 == 0 {
        return Err(PageTableError::InvalidArgument);
    }
    unsafe {
        let kern_start = crate::hal::kern_vaddr();

        // Walk to find the PDE for the kernel 2MB identity mapping
        let result = walk(cr3, kern_start)?;

        if result.level != 2 {
            return Err(PageTableError::InvalidArgument);
        }
        if result.pte_value & PG_PS == 0 {
            return Err(PageTableError::InvalidArgument);
        }

        let base_pa = crate::hal::pte_to_phys(result.pte_value);

        // Attributes to propagate to each 4KB PTE.
        let exclude_mask = crate::hal::pte_pd_split_exclude_mask();
        let attrs = result.pte_value & !exclude_mask;

        // Allocate a 4KB page table to hold the split PTEs
        let pt_phys = alloc_pt_page()?;
        let pt = table_ptr(pt_phys);

        // Populate the new page table with 512 × 4KB entries
        for i in 0..512 {
            let pa = base_pa + (i as u64) * 0x1000;
            let pte_val = crate::hal::build_pte(pa, attrs);
            write_pte(pt.add(i), pte_val);
        }

        // Replace the PDE to point to the new page table.
        let clear_mask = crate::hal::pte_pd_split_clear_mask();
        let pde_flags = (result.pte_value & PG_PTEMASK) & !clear_mask;
        let new_pde = crate::hal::build_pte(pt_phys, pde_flags);
        write_pte(result.pte_virt, new_pde);

        // Set NX on BSS pages

        let bss_start = crate::hal::bss_start();
        let bss_end = crate::hal::bss_end();

        // BSS must be within the kernel 2MB region
        if bss_start < kern_start || bss_end > kern_start + (512 * 0x1000) {
            return Err(PageTableError::InvalidArgument);
        }

        let bss_start_offset = bss_start - kern_start;
        let bss_end_offset = bss_end - kern_start;

        let first_bss_page = (bss_start_offset / 0x1000) as usize;
        let last_bss_page = bss_end_offset.div_ceil(0x1000) as usize;

        for i in first_bss_page..last_bss_page {
            let mut pte_val = read_pte(pt.add(i));
            pte_val |= crate::hal::MAP_NX;
            pte_val &= !PG_G;
            write_pte(pt.add(i), pte_val);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::vm::{self, NO_MEM};
    /// Initialize the VM allocator with a test memory chunk.
    unsafe fn init_vm() {
        let chunks = [vm::MemoryChunk {
            base: 0x1000,
            size: 0x10000,
        }];
        unsafe { vm::mem_init(&chunks) }
    }

    #[allow(unused)]
    unsafe fn setup_test_mapping() -> (u64, u64, u64) {
        unsafe {
            init_vm();
            let test_va = 0x10000000u64;
            let test_pa = 0x200000u64;
            let cr3 = vm::alloc_mem(1, 0);
            assert!(cr3 != NO_MEM, "failed to alloc PML4");
            let cr3_phys = cr3 * 4096;
            let r = map_page(cr3_phys, test_va, test_pa, MAP_PRESENT | MAP_WRITE);
            assert!(r.is_ok(), "map_page failed: {:?}", r);
            (cr3_phys, test_va, test_pa)
        }
    }

    #[test]
    fn test_constants() {
        assert_eq!(MAP_PRESENT, 0x001);
        assert_eq!(MAP_WRITE, 0x002);
        assert_eq!(MAP_USER, 0x004);
        #[cfg(target_arch = "riscv64")]
        assert_eq!(MAP_EXEC, 0x008);
        #[cfg(not(target_arch = "riscv64"))]
        assert_eq!(MAP_EXEC, 0);
        assert_eq!(PF_PRESENT, 0x01);
        assert_eq!(PF_WRITE, 0x02);
        assert_eq!(PF_USER, 0x04);
        assert_eq!(PF_INSTR, 0x10);
    }

    #[test]
    fn test_decode_page_fault() {
        let info = decode_page_fault(0xdead, PF_WRITE | PF_USER);
        assert_eq!(info.va, 0xdead);
        assert!(!info.present);
        assert!(info.write);
        assert!(info.user);
        assert!(!info.reserved);
        assert!(!info.instruction);
    }

    #[test]
    fn test_decode_page_fault_protection() {
        // Protection fault: present + write
        let info = decode_page_fault(0x1000, PF_PRESENT | PF_WRITE);
        assert!(info.present);
        assert!(info.write);
        assert!(info.protection);
    }

    #[test]
    fn test_decode_page_fault_nx() {
        let info = decode_page_fault(0x2000, PF_INSTR);
        assert!(info.instruction);
        assert!(!info.protection, "NX fault is not a protection fault");
    }

    #[test]
    fn test_page_fault_handler_returns_minus_one() {
        // Without a valid current process, handle_page_fault should
        // return -1 (fatal).
        let result =
            std::panic::catch_unwind(|| unsafe { crate::vm::handle_page_fault(0x1000, 0x7) });
        if let Ok(val) = result {
            assert_eq!(val, -1) // no current process → fatal
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_alloc_pt_page_after_arch_init() {
        // alloc_pt_page now uses the arch allocator (not VM).
        // Initialize a minimal allocator, then verify allocation works.
        unsafe {
            let mut mmap = arch_x86_64::alloc::PhysicalMemoryMap::new();
            mmap.add(0x100000, 0x200000);
            arch_x86_64::alloc::init_allocator(&mmap);
            let r = alloc_pt_page();
            assert!(r.is_ok());
        }
    }

    #[test]
    fn test_types_are_send() {
        fn _assert_send<T: Send>() {}
        _assert_send::<PageTableError>();
    }

    // pt_mapkernel tests

    #[test]
    fn test_pt_mapkernel_invalid_cr3_returns_err() {
        // A CR3 of 0 (no page table) should fail
        unsafe {
            let r = pt_mapkernel(0);
            assert!(r.is_err(), "CR3=0 should be invalid");
        }
    }

    // Hardware-dependent tests: require bare metal (identity-mapped physical
    // memory) or QEMU. Gated to prevent crash on host test binaries.
    // See .notes/porting_plan.md Phase 6.2: "Hardware-dependent tests require
    // bare-metal or QEMU execution; gated from host test runner."

    #[test]
    #[cfg(target_os = "minix")]
    fn test_pt_mapkernel_unmapped_address() {
        unsafe {
            init_vm();
            let cr3_page = vm::alloc_mem(1, 0);
            assert!(cr3_page != NO_MEM);
            let cr3_phys = cr3_page * 4096;
            core::ptr::write_bytes(cr3_phys as *mut u8, 0, 4096);
            let r = pt_mapkernel(cr3_phys);
            assert!(r.is_err(), "unmapped kernel range should fail");
        }
    }

    #[test]
    #[cfg(target_os = "minix")]
    fn test_pt_mapkernel_splits_hugepage() {
        unsafe {
            init_vm();
            let cr3_page = vm::alloc_mem(1, 0);
            assert!(cr3_page != NO_MEM);
            let cr3_phys = cr3_page * 4096;
            core::ptr::write_bytes(cr3_phys as *mut u8, 0, 4096);

            let pdpt_page = vm::alloc_mem(1, 0);
            let pdpt_phys = pdpt_page * 4096;
            core::ptr::write_bytes(pdpt_phys as *mut u8, 0, 4096);
            let pml4 = cr3_phys as *mut u64;
            core::ptr::write(pml4, pdpt_phys | PG_P | PG_RW | PG_U);

            let pd_page = vm::alloc_mem(1, 0);
            let pd_phys = pd_page * 4096;
            core::ptr::write_bytes(pd_phys as *mut u8, 0, 4096);
            let pdpt = pdpt_phys as *mut u64;
            core::ptr::write(pdpt, pd_phys | PG_P | PG_RW | PG_U);

            let pd = pd_phys as *mut u64;
            let pde_val = (0x200000u64 & PG_FRAME) | PG_P | PG_RW | PG_PS | PG_G;
            core::ptr::write(pd, pde_val);

            let r = pt_mapkernel(cr3_phys);
            assert!(r.is_ok(), "pt_mapkernel should succeed on valid PD");

            let updated_pde = core::ptr::read(pd);
            assert_eq!(updated_pde & PG_PS, 0, "PG_PS should be cleared");
        }
    }

    #[test]
    fn test_shootdown_mask_selects_matching_root() {
        let roots = [0xAAAu64, 0xAAA, 0xBBB, 0xAAA];
        let mask = shootdown_mask_for(0xAAA, 4, 0, |cpu| Some(roots[cpu as usize]));
        // Self bit 0 is excluded and the non-matching bit 2 is excluded.
        assert_eq!(mask, 0b1010);
    }

    #[test]
    fn test_shootdown_mask_skips_idle_and_mismatch() {
        let roots = [Some(0xAAAu64), None, Some(0xBBB), None];
        let mask = shootdown_mask_for(0xAAA, 4, 0, |cpu| roots[cpu as usize]);
        assert_eq!(mask, 0);
    }

    #[test]
    fn test_shootdown_mask_caps_at_32_cpus() {
        let mask = shootdown_mask_for(1, 40, 0, |_| Some(1));
        // Bits 1..=31 set: bit 0 is self and bit 32 would be a shift overflow.
        assert_eq!(mask, 0xFFFF_FFFE);
    }
}
