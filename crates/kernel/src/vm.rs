//! Physical memory manager — adapted from `minix/servers/vm/alloc.c`

use arch_common::spinlock::Spinlock;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicI32, Ordering};

pub const VM_PAGE_SIZE: usize = 4096;
// Written through u64 so the 32 GiB figure survives a 32-bit `usize`; the
// quotient (8 Mi pages) fits either way, the intermediate literal does not.
pub const NR_PHYS_PAGES: usize = (0x8_0000_0000u64 / VM_PAGE_SIZE as u64) as usize;
pub const TOTAL_PHYS_MEM: u64 = 0x8_0000_0000;
pub const NR_MEMS: usize = 8;
const BITCHUNK_BITS: usize = 32;
const PAGE_BITMAP_CHUNKS: usize = NR_PHYS_PAGES.div_ceil(BITCHUNK_BITS);
const PAGE_CACHE_MAX: usize = 10000;

pub const PAF_ALIGN64K: u32 = 0x01;
pub const PAF_ALIGN16K: u32 = 0x02;
pub const PAF_CLEAR: u32 = 0x04;
pub const PAF_LOWER16MB: u32 = 0x08;
pub const PAF_LOWER1MB: u32 = 0x10;

#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct MemoryChunk {
    pub base: u64,
    pub size: u64,
}

pub const NO_MEM: u64 = u64::MAX;

struct BitsCell(UnsafeCell<[u32; PAGE_BITMAP_CHUNKS]>);
unsafe impl Sync for BitsCell {}
impl BitsCell {
    const fn new(val: [u32; PAGE_BITMAP_CHUNKS]) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut [u32; PAGE_BITMAP_CHUNKS] {
        self.0.get()
    }
}

struct CacheCell(UnsafeCell<[i32; PAGE_CACHE_MAX]>);
unsafe impl Sync for CacheCell {}
impl CacheCell {
    const fn new(val: [i32; PAGE_CACHE_MAX]) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut [i32; PAGE_CACHE_MAX] {
        self.0.get()
    }
}

struct KernPhysMapCell(UnsafeCell<[KernPhysMapEntry; KERN_PHYS_MAP_ENTRIES]>);
unsafe impl Sync for KernPhysMapCell {}
impl KernPhysMapCell {
    const fn new(val: [KernPhysMapEntry; KERN_PHYS_MAP_ENTRIES]) -> Self {
        Self(UnsafeCell::new(val))
    }
    fn get(&self) -> *mut [KernPhysMapEntry; KERN_PHYS_MAP_ENTRIES] {
        self.0.get()
    }
}

static BITS: BitsCell = BitsCell::new([0u32; PAGE_BITMAP_CHUNKS]);
static CACHE: CacheCell = CacheCell::new([0i32; PAGE_CACHE_MAX]);
static CACHE_SZ: AtomicI32 = AtomicI32::new(0);
static TOTAL: AtomicI32 = AtomicI32::new(0);
static LAST_SCAN: AtomicI32 = AtomicI32::new(-1);

/// Serializes the free list and page cache. Leaf lock: no locked body takes the
/// BKL or another allocator, and the internal `alloc_pages_raw`/`free_pages_raw`
/// helpers never lock, so the public entry points cannot re-enter it.
static ALLOC_LOCK: Spinlock = Spinlock::new();

pub fn total_pages() -> i32 {
    TOTAL.load(Ordering::Relaxed)
}

/// Number of physical pages currently free, from the arch allocator that
/// actually backs all runtime allocations (the BITS bitmap above is the
/// ported VM-server allocator; runtime allocs go through `hal`). Used for
/// the `memstat` diagnostics and the per-exec leak checks.
pub fn phys_free_pages() -> usize {
    crate::hal::phys_free_pages()
}

fn page_free(p: usize) -> bool {
    if p >= NR_PHYS_PAGES {
        return false;
    }
    unsafe { ((*BITS.get())[p / 32] & (1u32 << (p % 32))) != 0 }
}

fn set_free(p: usize) {
    if p < NR_PHYS_PAGES {
        unsafe {
            (*BITS.get())[p / 32] |= 1u32 << (p % 32);
        }
    }
}

fn set_used(p: usize) {
    if p < NR_PHYS_PAGES {
        unsafe {
            (*BITS.get())[p / 32] &= !(1u32 << (p % 32));
        }
    }
}

fn find_run(start: usize, n: usize) -> u64 {
    let mut run = 0usize;
    let mut i = start;
    loop {
        if !page_free(i) {
            run = 0;
            if i == 0 {
                break;
            }
            i -= 1;
            continue;
        }
        run += 1;
        if run == n {
            return i as u64;
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    NO_MEM
}

unsafe fn alloc_pages_raw(n: usize, flags: u32) -> u64 {
    let max = if flags & PAF_LOWER16MB != 0 {
        16 * 1024 * 1024 / VM_PAGE_SIZE - 1
    } else if flags & PAF_LOWER1MB != 0 {
        1024 * 1024 / VM_PAGE_SIZE - 1
    } else {
        NR_PHYS_PAGES - 1
    };

    if n == 1 && flags & (PAF_LOWER16MB | PAF_LOWER1MB) == 0 {
        while CACHE_SZ.load(Ordering::Relaxed) > 0 {
            CACHE_SZ.fetch_sub(1, Ordering::Relaxed);
            let sz = CACHE_SZ.load(Ordering::Relaxed);
            let p = unsafe { (*CACHE.get())[sz as usize] } as usize;
            if p < NR_PHYS_PAGES && page_free(p) {
                set_used(p);
                return p as u64;
            }
        }
    }

    let start = if LAST_SCAN.load(Ordering::Relaxed) >= 0
        && (LAST_SCAN.load(Ordering::Relaxed) as usize) <= max
    {
        LAST_SCAN.load(Ordering::Relaxed) as usize
    } else {
        max
    };
    let mut p = find_run(start, n);
    if p == NO_MEM {
        p = find_run(max, n);
    }
    if p == NO_MEM {
        return NO_MEM;
    }
    for i in p as usize..p as usize + n {
        set_used(i);
    }
    LAST_SCAN.store(p as i32, Ordering::Relaxed);
    p
}

unsafe fn free_pages_raw(pageno: usize, n: usize) {
    for i in pageno..pageno + n {
        set_free(i);
        if CACHE_SZ.load(Ordering::Relaxed) < PAGE_CACHE_MAX as i32 {
            unsafe {
                let sz = CACHE_SZ.load(Ordering::Relaxed);
                (*CACHE.get())[sz as usize] = i as i32;
                CACHE_SZ.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// # Safety
///
/// Must be called exactly once during boot, before any alloc/free.
pub unsafe fn mem_init(chunks: &[MemoryChunk]) {
    unsafe {
        ALLOC_LOCK.lock();
    }
    unsafe {
        (*BITS.get()).fill(0);
    }
    CACHE_SZ.store(0, Ordering::Relaxed);
    LAST_SCAN.store(-1, Ordering::Relaxed);
    TOTAL.store(0, Ordering::Relaxed);
    for chunk in chunks.iter().rev() {
        if chunk.size > 0 {
            unsafe {
                free_pages_raw(chunk.base as usize, chunk.size as usize);
            }
            TOTAL.fetch_add(chunk.size as i32, Ordering::Relaxed);
        }
    }
    unsafe {
        ALLOC_LOCK.unlock();
    }
}

/// # Safety
///
/// `clicks` must be > 0. Returned address must be freed with `free_mem`.
pub unsafe fn alloc_mem(clicks: usize, flags: u32) -> u64 {
    if clicks == 0 {
        return NO_MEM;
    }
    unsafe {
        ALLOC_LOCK.lock();
    }
    let align = if flags & PAF_ALIGN64K != 0 {
        64 * 1024 / VM_PAGE_SIZE
    } else if flags & PAF_ALIGN16K != 0 {
        16 * 1024 / VM_PAGE_SIZE
    } else {
        0
    };
    let need = clicks + align;
    let mut page = unsafe { alloc_pages_raw(need, flags) };
    if page == NO_MEM {
        unsafe {
            ALLOC_LOCK.unlock();
        }
        return NO_MEM;
    }
    if align > 0 {
        let o = page % align as u64;
        if o > 0 {
            unsafe {
                free_pages_raw(page as usize, (align as u64 - o) as usize);
            }
            page += align as u64 - o;
        }
    }
    unsafe {
        ALLOC_LOCK.unlock();
    }
    page
}

/// # Safety
///
/// `base` must have been returned by a previous `alloc_mem` call.
pub unsafe fn free_mem(base: u64, clicks: u64) {
    if clicks == 0 {
        return;
    }
    unsafe {
        ALLOC_LOCK.lock();
        free_pages_raw(base as usize, clicks as usize);
        ALLOC_LOCK.unlock();
    }
}

/// # Safety
///
/// Must only be called during boot initialization.
pub unsafe fn mem_add_total_pages(pages: i32) {
    TOTAL.fetch_add(pages, Ordering::Relaxed);
}

// Kernel physical mapping table (Phase 6.4 — port of vm_kern.c)

pub const KERN_PHYS_MAP_ENTRIES: usize = 16;

/// A single entry in the kernel physical mapping table.
#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct KernPhysMapEntry {
    pub kpme_physaddr: u64,
    pub kpme_virtaddr: u64,
    pub kpme_len: u64,
}

/// Kernel physical mapping table — 16 entries, used for mapping physical
/// memory into the kernel's address space for temporary access.
const KERN_PHYS_MAP_INIT: KernPhysMapEntry = KernPhysMapEntry {
    kpme_physaddr: 0,
    kpme_virtaddr: 0,
    kpme_len: 0,
};

static KERN_PHYS_MAP: KernPhysMapCell =
    KernPhysMapCell::new([KERN_PHYS_MAP_INIT; KERN_PHYS_MAP_ENTRIES]);

/// Find and reserve a free entry in the kernel physical mapping table.
///
/// Returns 0 on success, -1 if table is full.
///
/// # Safety
///
/// Requires exclusive access to the mutable static `KERN_PHYS_MAP`.
pub unsafe fn kern_map(physaddr: u64, virtaddr: u64, len: u64) -> i32 {
    for entry in unsafe { (*KERN_PHYS_MAP.get()).iter_mut() } {
        if entry.kpme_physaddr == 0 && entry.kpme_virtaddr == 0 {
            entry.kpme_physaddr = physaddr;
            entry.kpme_virtaddr = virtaddr;
            entry.kpme_len = len;
            return 0;
        }
    }
    -1
}

/// Remove a mapping by virtual address.
///
/// Returns 0 on success, -1 if not found.
///
/// # Safety
///
/// Requires exclusive access to the mutable static `KERN_PHYS_MAP`.
pub unsafe fn kern_unmap(virtaddr: u64, len: u64) -> i32 {
    for entry in unsafe { (*KERN_PHYS_MAP.get()).iter_mut() } {
        if entry.kpme_virtaddr == virtaddr && entry.kpme_len == len {
            entry.kpme_physaddr = 0;
            entry.kpme_virtaddr = 0;
            entry.kpme_len = 0;
            return 0;
        }
    }
    -1
}

/// Add a physical mapping — delegates to kern_map.
///
/// # Safety
///
/// Requires exclusive access to the mutable static `KERN_PHYS_MAP`.
pub unsafe fn phys_map_add(physaddr: u64, virtaddr: u64, len: u64) -> i32 {
    unsafe { kern_map(physaddr, virtaddr, len) }
}

/// Remove a physical mapping by physical address.
///
/// Returns 0 on success, -1 if not found.
///
/// # Safety
///
/// Requires exclusive access to the mutable static `KERN_PHYS_MAP`.
pub unsafe fn phys_map_remove(physaddr: u64, _len: u64) -> i32 {
    for entry in unsafe { (*KERN_PHYS_MAP.get()).iter_mut() } {
        if entry.kpme_physaddr == physaddr {
            entry.kpme_physaddr = 0;
            entry.kpme_virtaddr = 0;
            entry.kpme_len = 0;
            return 0;
        }
    }
    -1
}

/// Translate a virtual address to a physical address for a given process.
///
/// Walks the process's page table to translate `virtaddr` to its physical
/// frame. Returns the physical address on success, `NO_MEM` on failure.
///
/// # Safety
///
/// The process must have a valid page table (`p_cr3 != 0`). This function
/// reads another process's `p_seg.p_cr3`, which is only valid on bare metal
/// (it is a physical address). In test mode, accessing it would read garbage.
pub unsafe fn vm_lookup(proc_nr: i32, virtaddr: u64) -> u64 {
    unsafe {
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() {
            return NO_MEM;
        }
        let cr3 = (*rp).p_seg.p_cr3;
        if cr3 == 0 {
            return NO_MEM;
        }
        match crate::pagetable::walk(cr3, virtaddr) {
            Ok(result) => {
                let offset = virtaddr & 0xFFF;
                (crate::hal::pte_to_phys(result.pte_value)) + offset
            }
            Err(_) => NO_MEM,
        }
    }
}

/// Fill `count` bytes of `proc`'s memory at `vaddr` with the byte `c`.
///
/// `proc` is a process number, or the kernel's own space ([`KERNEL_ADDRESS_SPACE`]), and the
/// address is C's `vm_memset(caller, who, ph, c, count)`'s `ph`: **physical** when the target is
/// the kernel's own space, and a virtual address in that process's space otherwise. C never
/// dereferences it — it maps the page into a scratch window (`createpde`) and writes through the
/// mapping — so neither does this: the physical case goes through the physmap, and the other
/// through [`write_to_proc`] where the arch says the copy is not the kernel's to make.
///
/// Returns 0, or a negative errno.
///
/// # Safety
///
/// The range must be valid for `proc`.
pub unsafe fn vm_memset(proc: i32, vaddr: u64, c: u8, count: usize) -> i32 {
    unsafe {
        if count == 0 {
            return 0;
        }
        // The kernel's own space on an arch that has a physmap: `ph` is physical, and the physmap
        // is how the kernel writes a physical address. Dereferencing it directly assumes the
        // identity map answers for it, and a user window shadows the identity map wherever the two
        // share an address (`KNOWN_ISSUES.md` item 38, `.notes/physmap.md` P3). An arch whose address
        // spaces are separate memories has no such window and no physmap, so there the kernel's own
        // space still goes to the copy seam below.
        if crate::hal::CROSS_ADDRESS_SPACE_COPY.is_none()
            && proc == arch_common::safecopies::KERNEL_ADDRESS_SPACE
        {
            core::ptr::write_bytes(crate::pagetable::frame_ptr(vaddr), c, count);
            return 0;
        }
        // Everything left is a *process*'s space, where the address is a virtual one in that
        // process and only lands in it if its tables are loaded. `write_to_proc` is the port's
        // answer to that, and C's is to map the page into a scratch window (`createpde`) and write
        // through the mapping — neither dereferences the address. The direct write this used to
        // end with assumed the caller had already switched, so a caller that had not wrote the
        // running process's memory at that address instead (`KNOWN_ISSUES.md` item 15's shape).
        // Chunked because `write_to_proc` copies a byte range and this can be called with a count
        // it would not be safe to stage in one buffer.
        const CHUNK: usize = 256;
        let buf = [c; CHUNK];
        let mut done = 0usize;
        while done < count {
            let n = core::cmp::min(count - done, CHUNK);
            let r = write_to_proc(proc, vaddr + done as u64, buf.as_ptr(), n);
            if r != 0 {
                return r;
            }
            done += n;
        }
        0
    }
}

/// Check if a virtual address range is validly mapped in a process's address space.
///
/// Walks the process's page table for each page in `addr..addr+bytes`
/// and verifies it is present. Returns true only if ALL pages are mapped.
///
/// # Safety
///
/// `caller` must point to a valid Proc.
pub unsafe fn vm_check_range(caller: *mut crate::proc::Proc, addr: u64, bytes: u64) -> bool {
    unsafe {
        if caller.is_null() {
            return false;
        }
        let cr3 = (*caller).p_seg.p_cr3;
        if cr3 == 0 {
            // No per-process page table — uses BOOT_CR3. Can't validate per-page
            // permissions beyond the old KERNBASE check. Return true so kernel
            // tasks (init, etc.) continue to work.
            return true;
        }
        if crate::hal::pt_levels() == 0 {
            // An arch with no page-table levels has nothing to walk, so this question cannot be
            // answered here at all: the process's address space is a memory the kernel cannot
            // inspect, and `p_cr3` holds an opaque handle rather than a root. Walking it anyway
            // answers "not mapped" for every address — which is safe, in that nothing
            // dereferences a derived address, but it is a *false* answer, and every caller here
            // treats it as authoritative. The cost was an exec that failed with EFAULT before a
            // byte moved: VFS fetches the frame and the path out of the exec'ing process with
            // `sys_vircopy`, whose pre-check denied both, so a forked child could not become
            // another program (finding 40). Whether an address is valid on such an arch is the
            // copy seam's business — it is the only layer that can see both memories, and it
            // answers EFAULT itself.
            return true;
        }
        if bytes == 0 {
            return true;
        }
        let start = addr & !0xFFF;
        let end_va = addr.saturating_add(bytes);
        let end = ((end_va + 0xFFF) & !0xFFF).min(crate::hal::MAX_USER_ADDRESS);
        let mut va = start;
        while va < end {
            if crate::pagetable::walk(cr3, va).is_err() {
                return false;
            }
            va += 0x1000;
        }
        true
    }
}

/// Frames whose copy-on-write sharing the kernel ended itself.
///
/// The kernel has to write into a process's memory in places a page fault cannot
/// resolve: it switches to the target's tables and stores, in the middle of a copy
/// it cannot abandon and resume (a grant write, a message, a signal frame). A
/// present, read-only user page there is a page shared with another process after a
/// fork, so it is copied before the store, and the frame it was sharing goes on
/// this ring for VM, which owns the reference counts, to dereference.
const COW_DISCARDS: usize = 1024;

struct DiscardRing {
    frames: [u64; COW_DISCARDS],
    /// Next slot to fill.
    head: usize,
    /// Next slot to take.
    tail: usize,
}

struct DiscardCell(UnsafeCell<DiscardRing>);
unsafe impl Sync for DiscardCell {}
impl DiscardCell {
    const fn new() -> Self {
        Self(UnsafeCell::new(DiscardRing {
            frames: [0; COW_DISCARDS],
            head: 0,
            tail: 0,
        }))
    }
    fn get(&self) -> *mut DiscardRing {
        self.0.get()
    }
}

static COW_DISCARD_RING: DiscardCell = DiscardCell::new();

/// Take one frame off the discard ring. VM drains it after a fork notification.
pub fn cow_discard_pop() -> Option<u64> {
    let ring = unsafe { &mut *COW_DISCARD_RING.get() };
    if ring.head == ring.tail {
        return None;
    }
    let frame = ring.frames[ring.tail];
    ring.tail = (ring.tail + 1) % COW_DISCARDS;
    Some(frame)
}

fn cow_discard_push(frame: u64) {
    let ring = unsafe { &mut *COW_DISCARD_RING.get() };
    let next = (ring.head + 1) % COW_DISCARDS;
    if next == ring.tail {
        // Full. Overwriting a record VM has not taken would lose a reference it
        // still owes a dereference, so the frame is left allocated instead: this
        // is the failure that leaks one page rather than the one that frees a
        // frame twice.
        return;
    }
    let was_empty = ring.head == ring.tail;
    ring.frames[ring.head] = frame;
    ring.head = next;
    if was_empty {
        // The same notification that tells VM a page fault is pending wakes it to
        // drain this ring; a notification that arrives while VM is busy becomes a
        // pending bit, so nothing is lost.
        let _ = unsafe {
            crate::ipc::mini_notify(arch_common::com::SYSTEM, arch_common::com::VM_PROC_NR)
        };
    }
}

/// Give `proc_nr` a private writable copy of every page in `[addr, addr+bytes)`
/// that the kernel is about to write through a read-only mapping.
///
/// After a fork both processes map their writable pages read-only and share the
/// frames (`vm_paging_fork`), and a kernel store through such a mapping reaches the
/// frame the other process still maps. The write-protect bit is clear on x86, and on
/// RISC-V and AArch64 a leaf's permissions bind supervisor accesses too, so this is
/// broken here, before the copy, where the kernel still knows which process it is
/// writing for: a fault in the middle of the copy could not be resumed in the
/// right address space.
///
/// A page that is not present is left alone: the copy faults as it always did, and
/// that failure is the caller's to report.
///
/// # Safety
///
/// `proc_nr` must name a live process; `addr` need not be valid (an unmapped page
/// is skipped), but the caller must be the one about to write there.
pub unsafe fn cow_prepare_write(proc_nr: i32, addr: u64, bytes: usize) -> i32 {
    unsafe {
        if bytes == 0 {
            return 0;
        }
        let rp = crate::table::proc_addr(proc_nr);
        if rp.is_null() {
            return 0;
        }
        // A process with no table of its own (a kernel task, a boot process still
        // on the boot tables) shares nothing copy-on-write.
        let cr3 = (*rp).p_seg.p_cr3;
        if cr3 == 0 {
            return 0;
        }

        let end = addr.saturating_add(bytes as u64);
        let mut va = addr & !(VM_PAGE_SIZE as u64 - 1);
        while va < end {
            if let Ok(result) = crate::pagetable::walk(cr3, va) {
                let pte = result.pte_value;
                // `walk` reports a 4KB leaf as level 1 (and a huge leaf one level
                // up from where it lives). Only a 4KB leaf is a page a process
                // shares copy-on-write: a block entry is the kernel's own identity
                // map or a device block.
                if result.level == 1
                    && pte & crate::pagetable::PG_P != 0
                    && crate::hal::pte_is_user(pte)
                    && !crate::hal::pte_is_writable(pte)
                {
                    let r = break_cow(va, &result);
                    if r != 0 {
                        return r;
                    }
                }
            }
            va += VM_PAGE_SIZE as u64;
        }
        0
    }
}

/// Replace the frame `result` maps with a private copy and stop sharing it.
unsafe fn break_cow(va: u64, result: &crate::pagetable::PageWalkResult) -> i32 {
    unsafe {
        let old = result.pte_value;
        let old_pa = crate::hal::pte_to_phys(old);
        let new_pa = match crate::hal::alloc_phys_page() {
            Some(pa) => pa,
            None => return crate::ipc::ENOMEM,
        };
        core::ptr::copy_nonoverlapping(
            crate::pagetable::frame_ptr(old_pa) as *const u8,
            crate::pagetable::frame_ptr(new_pa),
            VM_PAGE_SIZE,
        );
        // The writable bit, and every other attribute, comes from the entry being
        // replaced; only the frame it points at changes.
        let new_pte = crate::hal::pte_set_frame(crate::hal::pte_set_writable(old), new_pa);
        core::ptr::write(result.pte_virt, new_pte);
        crate::hal::tlb_flush_page(va);
        cow_discard_push(old_pa);
        0
    }
}

/// Copy data between two address spaces using CR3 switching.
///
/// Copies `bytes` from `src_proc`'s virtual address `src_addr` to
/// `dst_proc`'s virtual address `dst_addr` by temporarily switching
/// CR3 to each process's page table.
///
/// Where the arch has no page tables to switch — so the two address spaces are
/// genuinely separate memories — the copy is delegated to the HAL, because the
/// only layer that can reach both is then outside the kernel (§5.1 of
/// `.notes/arch_wasm32.md`). The caller cannot tell the difference, which is the point:
/// this is the single choke point for cross-address-space movement, so IPC
/// payloads, `sys_vircopy` and the grant table all start working on such an arch
/// at once.
///
/// # Safety
///
/// Both processes must have valid page tables. Addresses must be valid
/// mapped regions in their respective address spaces.
pub unsafe fn virtual_copy(
    src_proc: i32,
    src_addr: u64,
    dst_proc: i32,
    dst_addr: u64,
    bytes: usize,
) -> i32 {
    unsafe {
        if bytes == 0 {
            return 0;
        }

        // A read-only destination page is a frame another process shares, and this
        // copy cannot stop halfway through to take a fault for it.
        if dst_proc >= 0 {
            let broken = cow_prepare_write(dst_proc, dst_addr, bytes);
            if broken != 0 {
                return broken;
            }
        }

        if let Some(copy) = crate::hal::CROSS_ADDRESS_SPACE_COPY {
            // SAFETY: the HAL hook has the same contract as this function, and
            // this body is already inside an `unsafe` block.
            return copy(src_proc, src_addr, dst_proc, dst_addr, bytes);
        }

        let src_rp = crate::table::proc_addr(src_proc);
        let dst_rp = crate::table::proc_addr(dst_proc);
        if src_rp.is_null() || dst_rp.is_null() {
            return -1;
        }

        let mut src_cr3 = (*src_rp).p_seg.p_cr3;
        let mut dst_cr3 = (*dst_rp).p_seg.p_cr3;

        // Kernel tasks (proc_nr < 0) always use boot_cr3. Their p_seg.p_cr3
        // may contain garbage from adjacent register saves or other corruption.
        if src_proc < 0 {
            src_cr3 = 0;
        }
        if dst_proc < 0 {
            dst_cr3 = 0;
        }

        let boot_cr3 = crate::hal::boot_cr3();
        if boot_cr3 == 0 {
            return -1;
        }

        // Boot processes (init, VFS, MFS, etc.) use the identity-mapped
        // boot CR3 (p_cr3 == 0). Fall back to boot_cr3 for them.
        if src_cr3 == 0 {
            src_cr3 = boot_cr3;
        }
        if dst_cr3 == 0 {
            dst_cr3 = boot_cr3;
        }

        // Save the current CR3 so we can restore it after the copy.
        // On the boot path this is boot_cr3; on a server path (VFS, MFS)
        // this is the server's per-process CR3. Restoring boot_cr3 would
        // switch the server to the identity map and crash it.
        let saved_cr3 = crate::hal::read_cr3();

        // When both src and dst are kernel tasks (physical addresses only),
        // always restore boot_cr3. The saved_cr3 might be garbage if a
        // previous CR3 switch wasn't properly restored.
        let restore_cr3 = if src_proc < 0 && dst_proc < 0 {
            boot_cr3
        } else {
            saved_cr3
        };

        // Use a small stack buffer for the bounce
        let mut buf = [0u8; 256];
        let mut remaining = bytes;
        let mut src_va = src_addr;
        let mut dst_va = dst_addr;

        use core::sync::atomic::{Ordering, compiler_fence};

        while remaining > 0 {
            let chunk = core::cmp::min(remaining, buf.len());

            // Switch to source, read
            compiler_fence(Ordering::SeqCst);
            crate::hal::write_cr3(src_cr3);
            compiler_fence(Ordering::SeqCst);
            core::ptr::copy_nonoverlapping(src_va as *const u8, buf.as_mut_ptr(), chunk);

            // Switch to destination, write
            compiler_fence(Ordering::SeqCst);
            crate::hal::write_cr3(dst_cr3);
            compiler_fence(Ordering::SeqCst);
            core::ptr::copy_nonoverlapping(buf.as_ptr(), dst_va as *mut u8, chunk);
            compiler_fence(Ordering::SeqCst);
            crate::hal::write_cr3(restore_cr3);
            compiler_fence(Ordering::SeqCst);

            remaining -= chunk;
            src_va += chunk as u64;
            dst_va += chunk as u64;
        }

        0
    }
}

/// Read `bytes` from `proc`'s address space at `addr` into kernel memory.
///
/// Returns 0, or a negative errno. The sibling of [`virtual_copy`] for transfers
/// that have a kernel buffer on one side: on an arch whose page tables cannot
/// reach the process, the read goes through the HAL, and where they can, the
/// kernel reads the address directly (the caller's page table being active during
/// a kernel call is what makes that work).
///
/// It exists so call sites do not each have to ask which kind of arch they are
/// on — the question has one answer and it belongs here.
///
/// Read `bytes` from `proc`'s address space at `addr` into kernel memory.
///
/// Returns 0, or a negative errno.
///
/// The kernel runs on the *current* process's page tables, and this copy is addressed to `proc`'s —
/// which is not the same process whenever a caller reads on another's behalf (the grant-table read
/// below, the exec frame, `vm_memset`). With no copy seam of its own the arch has to switch to the
/// target's root for the copy and restore the caller's, exactly as `delivermsg` does, or the copy
/// resolves `addr` in whatever address space happens to be loaded: a caller that did not switch
/// first reads (or writes) the running process's memory at that address instead. On every hardware
/// port that was the old behaviour, and `grants.rs`'s `verify_grant` only worked because the
/// granter's `s_grant_pa` is physical and the identity map reaches it.
///
/// # Safety
///
/// `addr` must be valid for `proc`; `dst` must have `bytes` writable bytes.
pub unsafe fn read_from_proc(proc: i32, addr: u64, dst: *mut u8, bytes: usize) -> i32 {
    unsafe {
        if let Some(copy) = crate::hal::CROSS_ADDRESS_SPACE_COPY {
            return copy(
                proc,
                addr,
                arch_common::safecopies::KERNEL_ADDRESS_SPACE,
                dst as u64,
                bytes,
            );
        }
        // `boot_cr3() == 0` means the arch is not paging through process roots (host tests, before
        // init), where the bare copy is the only thing that can work.
        if crate::hal::boot_cr3() != 0 {
            let target = crate::table::proc_addr(proc);
            let target_cr3 = if target.is_null() {
                0
            } else {
                (*target).p_seg.p_cr3
            };
            let saved = crate::hal::read_cr3();
            if target_cr3 != 0 && target_cr3 != saved {
                crate::hal::write_cr3(target_cr3);
                core::ptr::copy_nonoverlapping(addr as *const u8, dst, bytes);
                crate::hal::write_cr3(saved);
                return 0;
            }
        }
        core::ptr::copy_nonoverlapping(addr as *const u8, dst, bytes);
        0
    }
}

/// Write `bytes` from kernel memory into `proc`'s address space at `addr`.
///
/// Returns 0, or a negative errno. See [`read_from_proc`] for why the target's root is loaded for
/// the copy: without it, a caller that has not already switched writes the running process's memory
/// at `addr`, which is how one process's message buffer came to sit inside another's freshly mapped
/// page (KNOWN_ISSUES 15).
///
/// # Safety
///
/// `addr` must be valid for `proc`; `src` must have `bytes` readable bytes.
pub unsafe fn write_to_proc(proc: i32, addr: u64, src: *const u8, bytes: usize) -> i32 {
    unsafe {
        let broken = cow_prepare_write(proc, addr, bytes);
        if broken != 0 {
            return broken;
        }
        if let Some(copy) = crate::hal::CROSS_ADDRESS_SPACE_COPY {
            return copy(
                arch_common::safecopies::KERNEL_ADDRESS_SPACE,
                src as u64,
                proc,
                addr,
                bytes,
            );
        }
        if crate::hal::boot_cr3() != 0 {
            let target = crate::table::proc_addr(proc);
            let target_cr3 = if target.is_null() {
                0
            } else {
                (*target).p_seg.p_cr3
            };
            let saved = crate::hal::read_cr3();
            if target_cr3 != 0 && target_cr3 != saved {
                crate::hal::write_cr3(target_cr3);
                core::ptr::copy_nonoverlapping(src, addr as *mut u8, bytes);
                crate::hal::write_cr3(saved);
                return 0;
            }
        }
        core::ptr::copy_nonoverlapping(src, addr as *mut u8, bytes);
        0
    }
}

/// Look up a contiguous physical region starting at a virtual address.
///
/// Walks the process's page table at `vaddr` and returns the size of the
/// contiguous physical mapping (up to `max_size`). Stores the physical
/// address in `phys_addr`.
///
/// Returns the contiguous chunk size in bytes, or 0 if the page is not mapped.
///
/// # Safety
///
/// `proc` must point to a valid Proc with a page table.
pub unsafe fn vm_lookup_range(
    proc: *mut crate::proc::Proc,
    vaddr: u64,
    phys_addr: &mut u64,
    max_size: u64,
) -> u64 {
    unsafe {
        if proc.is_null() {
            return 0;
        }
        let cr3 = (*proc).p_seg.p_cr3;
        if cr3 == 0 {
            return 0;
        }

        let result = match crate::pagetable::walk(cr3, vaddr) {
            Ok(r) => r,
            Err(_) => return 0,
        };

        let frame = crate::hal::pte_to_phys(result.pte_value);
        let offset = vaddr & 0xFFF;
        *phys_addr = frame + offset;

        match result.level {
            1 => {
                // 4KB page — can map up to 4KB
                let remaining_in_page = 0x1000 - offset;
                remaining_in_page.min(max_size)
            }
            2 => {
                // 2MB huge page — can map up to 2MB
                let base = vaddr & !((1 << 21) - 1);
                let remaining = (1 << 21) - (vaddr - base);
                remaining.min(max_size)
            }
            3 => {
                // 1GB huge page — can map up to 1GB
                let base = vaddr & !((1 << 30) - 1);
                let remaining = (1 << 30) - (vaddr - base);
                remaining.min(max_size)
            }
            _ => 0,
        }
    }
}

pub fn mem_stats() -> (i32, i32, i32) {
    let mut nodes = 0i32;
    let mut free = 0i32;
    let mut large = 0i32;
    let mut i = 0usize;
    while i < NR_PHYS_PAGES {
        if page_free(i) {
            let s = i;
            while i < NR_PHYS_PAGES && page_free(i) {
                i += 1;
            }
            let sz = (i - s) as i32;
            nodes += 1;
            free += sz;
            if sz > large {
                large = sz;
            }
        } else {
            i += 1;
        }
    }
    (nodes, free, large)
}

/// Number of process slots for page fault info storage.
const PF_INFO_SLOTS: usize = 256;

/// A single page fault record, indexed by process slot.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct PfInfo {
    /// Faulting virtual address (from CR2).
    pub fault_addr: u64,
    /// Page fault error code (pushed by CPU).
    pub error_code: u32,
    /// Non-zero when a fault is pending for this slot.
    pub valid: u32,
}

/// Storage for pending page faults.
/// Written by the #PF interrupt handler (handle_page_fault),
/// read by VM server via pf_info_read / VMCTL_MEMREQ_GET.
struct PfInfoCell(UnsafeCell<[PfInfo; PF_INFO_SLOTS]>);
unsafe impl Sync for PfInfoCell {}
impl PfInfoCell {
    const fn new() -> Self {
        const EMPTY: PfInfo = PfInfo {
            fault_addr: 0,
            error_code: 0,
            valid: 0,
        };
        Self(UnsafeCell::new([EMPTY; PF_INFO_SLOTS]))
    }
    fn get(&self) -> *mut [PfInfo; PF_INFO_SLOTS] {
        self.0.get()
    }
}

static PAGE_FAULT_INFO: PfInfoCell = PfInfoCell::new();

/// Read a pending page fault record for a given process slot.
///
/// Returns `Some((fault_addr, error_code))` if a fault is pending.
/// Returns `None` if no fault is pending or the slot is out of range.
///
/// The record is **not** cleared by this call; the caller must call
/// `pf_info_clear()` after processing the fault.
pub fn pf_info_read(slot: usize) -> Option<(u64, u32)> {
    if slot >= PF_INFO_SLOTS {
        return None;
    }
    let info = unsafe { &(*PAGE_FAULT_INFO.get())[slot] };
    if info.valid != 0 {
        Some((info.fault_addr, info.error_code))
    } else {
        None
    }
}

/// Clear a pending page fault record for a given process slot.
pub fn pf_info_clear(slot: usize) {
    if slot < PF_INFO_SLOTS {
        let info = unsafe { &mut (*PAGE_FAULT_INFO.get())[slot] };
        info.valid = 0;
    }
}

/// Called from the #PF assembly handler (IST1, interrupts disabled).
///
/// For page faults on user-range addresses (below `MAX_USER_ADDRESS`),
/// stores the fault info, sets `RTS_PAGEFAULT` on the faulting process
/// (blocking it), and sends a notification to the VM server. Returns 0
/// (handled).
///
/// The gate is address-based, not mode-based: the kernel copies user
/// memory from kernel mode (grant writes, the SYS_EXEC_LOAD image copy,
/// vircopy), and a page fault taken there must be resolved by VM and the
/// faulting instruction retried rather than treated as fatal.
///
/// For kernel-address faults (kernel BSS, stacks, device regions), returns
/// -1 (fatal), causing the asm handler to cli + hlt.
///
/// # Safety
///
/// Must only be called from the #PF interrupt handler.
/// Interrupts must be disabled.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn handle_page_fault(fault_addr: u64, error_code: u32) -> i32 {
    unsafe {
        // Get the faulting process.
        let rp = crate::ipc::current_proc();
        if rp.is_null() {
            return -1;
        }

        // Forward page faults on user-range addresses to VM for resolution,
        // regardless of the mode that took them. The kernel copies user
        // memory from kernel mode (grant writes, the SYS_EXEC_LOAD image
        // copy, vircopy); those faults must be resolved by VM and the
        // faulting instruction retried, not treated as fatal.
        if fault_addr < crate::hal::MAX_USER_ADDRESS {
            // Record the fault under the process's main slot: VM queries by
            // endpoint (which maps to the main slot), so a fault from a
            // worker thread would otherwise be invisible to it. The PAGEFAULT
            // flag stays on the faulting thread so only that thread blocks;
            // VMCTL_CLEAR_PAGEFAULT sweeps the whole group, letting each
            // still-unresolved thread re-fault and get its turn.
            let main = (*rp).group();
            let slot = (*main).p_nr as usize;
            if slot < PF_INFO_SLOTS {
                let info = &mut (*PAGE_FAULT_INFO.get())[slot];
                info.fault_addr = fault_addr;
                info.error_code = error_code;
                info.valid = 1;
            }

            // Block the process until VM clears the fault.
            // RTS_SET semantics: set flag, dequeue if was runnable.
            let old = (*rp)
                .p_rts_flags
                .fetch_or(crate::proc::RtsFlags::PAGEFAULT.bits(), Ordering::Relaxed);
            if old == 0 {
                crate::sched::dequeue(rp);
            }

            // Notify VM server that a page fault is pending.
            let _ = crate::ipc::mini_notify(arch_common::com::SYSTEM, arch_common::com::VM_PROC_NR);

            return 0; // handled — scheduler will switch to another process
        }

        // Kernel-address page fault: fatal.
        -1
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn test_vm_allocator() {
        unsafe {
            let chunks = [MemoryChunk {
                base: 0x1000,
                size: 0x10000,
            }];
            mem_init(&chunks);
            assert!(total_pages() > 0);
            let (nodes, free, _) = mem_stats();
            assert_eq!(nodes, 1);
            assert_eq!(free, 0x10000);
            assert_eq!(free, total_pages());

            let a = alloc_mem(1, 0);
            assert!(a != NO_MEM);
            assert!((0x1000..0x1000 + 0x10000).contains(&a));
            let (_, f2, _) = mem_stats();
            assert_eq!(f2, total_pages() - 1);

            free_mem(a, 1);
            let (_, f3, _) = mem_stats();
            assert_eq!(f3, total_pages());

            let b = alloc_mem(10, 0);
            assert!(b != NO_MEM);
            let (_, f4, _) = mem_stats();
            assert_eq!(f4, total_pages() - 10);
            free_mem(b, 10);
            let (_, f5, _) = mem_stats();
            assert_eq!(f5, total_pages());

            let _x = alloc_mem(1, 0);
            let y = alloc_mem(1, 0);
            let _z = alloc_mem(1, 0);
            free_mem(y, 1);
            let r = alloc_mem(1, 0);
            assert_eq!(r, y);

            assert_eq!(alloc_mem(1, PAF_LOWER16MB), NO_MEM);
            assert_eq!(alloc_mem(0, 0), NO_MEM);
        }
    }

    #[test]
    fn test_kern_phys_map_operations() {
        unsafe {
            // kern_map should succeed
            assert_eq!(kern_map(0x1000, 0xFFFF800000000000, 0x1000), 0);
            assert_eq!(kern_map(0x2000, 0xFFFF800000001000, 0x2000), 0);

            // kern_unmap should find by virtaddr + len
            assert_eq!(kern_unmap(0xFFFF800000001000, 0x2000), 0);

            // kern_unmap on already-unmapped entry should fail
            assert_eq!(kern_unmap(0xFFFF800000001000, 0x2000), -1);

            // phys_map_add delegates to kern_map
            assert_eq!(phys_map_add(0x3000, 0xFFFF800000003000, 0x1000), 0);

            // phys_map_remove finds by physaddr
            assert_eq!(phys_map_remove(0x1000, 0x1000), 0);

            // phys_map_remove on already-removed entry should fail
            assert_eq!(phys_map_remove(0x1000, 0x1000), -1);

            // Fill the table to capacity
            let mut i = 0;
            for _ in 0..KERN_PHYS_MAP_ENTRIES {
                let p = 0x5000 + i as u64 * 0x1000;
                let v = 0xFFFF800000100000 + i as u64 * 0x1000;
                let r = kern_map(p, v, 0x1000);
                if r == 0 {
                    i += 1;
                }
            }
            // Now the table should be full (2 already used after unmaps, but
            // some were freed, so we can fill more)
        }
    }

    #[test]
    fn test_kern_phys_map_empty() {
        // Without any mappings, kern_unmap and phys_map_remove should fail
        unsafe {
            assert_eq!(kern_unmap(0xDEAD, 0x1000), -1);
            assert_eq!(phys_map_remove(0xDEAD, 0x1000), -1);
        }
    }

    #[test]
    fn test_kern_phys_map_entries_const() {
        assert_eq!(KERN_PHYS_MAP_ENTRIES, 16);
    }

    #[test]
    fn test_vm_lookup_invalid_proc_returns_no_mem() {
        unsafe {
            let r = vm_lookup(9999, 0x1000);
            assert_eq!(r, NO_MEM);
        }
    }

    #[test]
    fn test_vm_lookup_zero_cr3_returns_no_mem() {
        unsafe {
            crate::table::proc_init();
            let r = vm_lookup(0, 0x1000);
            assert_eq!(r, NO_MEM, "zero CR3 should fail");
        }
    }

    #[test]
    fn test_vm_memset_zero_count() {
        unsafe {
            assert_eq!(vm_memset(-1, 0x1000, 0xAA, 0), 0);
        }
    }

    #[test]
    fn test_vm_memset_writes_pattern() {
        unsafe {
            let mut buf = [0u8; 64];
            let addr = buf.as_mut_ptr() as u64;
            // `-1` is the kernel's own space, whose address is *physical* (C's `ph`). On an arch
            // with no copy seam that write goes through the physmap; a host test has none, so it
            // gives the buffer's own address, which is what the conversion passes through there.
            assert_eq!(vm_memset(-1, addr, 0xAB, 64), 0);
            for (i, &byte) in buf.iter().enumerate() {
                assert_eq!(byte, 0xAB, "byte {} mismatch", i);
            }
        }
    }

    #[test]
    fn test_virtual_copy_zero_bytes() {
        unsafe {
            assert_eq!(virtual_copy(0, 0, 0, 0, 0), 0);
        }
    }

    #[test]
    fn test_virtual_copy_null_procs() {
        unsafe {
            assert_eq!(virtual_copy(9999, 0x1000, 9998, 0x2000, 16), -1);
        }
    }

    #[test]
    fn test_vm_exhaustion() {
        unsafe {
            let chunks = [MemoryChunk {
                base: 0x1000,
                size: 0x10000,
            }];
            mem_init(&chunks);
            let total = total_pages() as usize;
            let mut allocd = 0usize;
            loop {
                if alloc_mem(1, 0) == NO_MEM {
                    break;
                }
                allocd += 1;
            }
            assert_eq!(allocd, total);
            let (_, free, _) = mem_stats();
            assert_eq!(free, 0);
        }
    }

    #[test]
    fn test_vm_check_range_null_caller() {
        unsafe {
            assert!(!vm_check_range(core::ptr::null_mut(), 0x1000, 64));
        }
    }

    #[test]
    fn test_vm_check_range_zero_bytes() {
        unsafe {
            crate::table::proc_init();
            let rp = crate::table::proc_addr(0);
            assert!(vm_check_range(rp, 0x1000, 0));
        }
    }

    #[test]
    fn test_vm_check_range_kernel_task_fallback() {
        unsafe {
            crate::table::proc_init();
            let rp = crate::table::proc_addr(0);
            // With zero CR3 (kernel task without per-process PT), returns true
            (*rp).p_seg.p_cr3 = 0;
            assert!(vm_check_range(rp, 0x1000, 64));
        }
    }

    /// Set up a minimal current process so `handle_page_fault` reaches its
    /// forwarding gate (mirrors `ipc.rs`'s `setup_proc`).
    unsafe fn setup_faulting_proc(nr: i32) -> *mut crate::proc::Proc {
        unsafe {
            crate::table::proc_init();
            crate::hal::init_cpulocals();
            let rp = crate::table::proc_addr(nr);
            (*rp)
                .p_rts_flags
                .store(0, core::sync::atomic::Ordering::Relaxed);
            (*rp)
                .p_misc_flags
                .store(0, core::sync::atomic::Ordering::Relaxed);
            (*rp).p_nr = nr;
            (*rp).p_endpoint = nr;
            (*rp).p_group = core::ptr::null_mut();
            crate::ipc::set_current_proc(rp);
            rp
        }
    }

    #[test]
    fn test_page_fault_gate_is_address_based() {
        unsafe {
            let rp = setup_faulting_proc(5);
            let _ = rp;

            // A kernel-mode fault (error code WITHOUT the user bit) on a
            // user-range address is forwarded to VM, not fatal — this is the
            // Phase 1 change: the gate keys on the faulting address, not the
            // mode that took the fault.
            let r = handle_page_fault(0x1000, 0x2);
            assert_eq!(r, 0);
            assert_eq!(pf_info_read(5), Some((0x1000, 0x2)));
            pf_info_clear(5);

            // A fault at the user/kernel boundary (just below the split) is
            // also forwardable, even with a bare error code.
            let r = handle_page_fault(crate::hal::MAX_USER_ADDRESS - 1, 0x0);
            assert_eq!(r, 0);
            pf_info_clear(5);

            // A fault on a kernel-range address stays fatal even with the
            // user bit set — real kernel bugs are not papered over.
            let r = handle_page_fault(crate::hal::MAX_USER_ADDRESS, 0x7);
            assert_eq!(r, -1);

            crate::ipc::set_current_proc(core::ptr::null_mut());
        }
    }

    /// Cross-CPU stress: several host threads hammer `alloc_mem`/`free_mem`.
    /// The suite runs single-threaded, but an explicit thread here is allowed.
    ///
    /// Two invariants are checked. First, no page is ever handed to two threads
    /// at once: each thread registers every page of its block in a shared set
    /// before freeing it and removes them just before the free, so a duplicate
    /// insert means the allocator returned a page that was still in use. Second,
    /// the free-page count returns to its starting value, so the lock loses no
    /// pages under contention.
    #[test]
    fn test_vm_alloc_concurrent() {
        use self::std::collections::HashSet;
        use self::std::sync::{Arc, Mutex};
        use self::std::thread;
        use self::std::vec::Vec;

        unsafe {
            let chunks = [MemoryChunk {
                base: 0x1000,
                size: 0x10000,
            }];
            mem_init(&chunks);
        }

        let before = mem_stats().1;
        let held: Arc<Mutex<HashSet<u64>>> = Arc::new(Mutex::new(HashSet::new()));

        let mut handles = Vec::new();
        for t in 0..4u32 {
            let held = Arc::clone(&held);
            handles.push(thread::spawn(move || {
                for i in 0..1_000u32 {
                    let n = 1 + ((i + t) % 4) as usize;
                    let page = unsafe { alloc_mem(n, 0) };
                    assert!(page != NO_MEM, "allocation failed under contention");
                    {
                        let mut set = held.lock().expect("held-set mutex poisoned");
                        for p in page..page + n as u64 {
                            assert!(set.insert(p), "page {p} handed out twice");
                        }
                    }
                    {
                        let mut set = held.lock().expect("held-set mutex poisoned");
                        for p in page..page + n as u64 {
                            set.remove(&p);
                        }
                    }
                    unsafe { free_mem(page, n as u64) };
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread panicked");
        }

        let after = mem_stats().1;
        assert_eq!(after, before, "free page count did not return to its start");
    }
}
