//! AArch64 physical memory allocator.
//!
//! Port of the RISC-V buddy allocator, adjusted for QEMU virt
//! physical memory layout (RAM at 0x40000000, 256MB).

use core::cell::UnsafeCell;
use core::cmp::min;

use arch_common::spinlock::Spinlock;

/// A contiguous range of physical memory.
#[derive(Debug, Clone, Copy)]
pub struct MemoryRange {
    pub start: u64,
    pub end: u64, // exclusive
}

/// Physical memory map (collection of free ranges).
pub struct PhysicalMemoryMap {
    ranges: [MemoryRange; 16],
    count: usize,
}

impl PhysicalMemoryMap {
    pub const fn new() -> Self {
        Self {
            ranges: [MemoryRange { start: 0, end: 0 }; 16],
            count: 0,
        }
    }

    pub fn add(&mut self, start: u64, end: u64) {
        if self.count < self.ranges.len() && start < end {
            self.ranges[self.count] = MemoryRange { start, end };
            self.count += 1;
        }
    }

    pub fn total_available(&self) -> u64 {
        self.ranges[..self.count]
            .iter()
            .map(|r| r.end - r.start)
            .sum()
    }
}

impl Default for PhysicalMemoryMap {
    fn default() -> Self {
        Self::new()
    }
}

struct AllocState {
    bitmap_len: usize,
    base: u64,
    total_pages: usize,
}

struct AllocCell(UnsafeCell<AllocState>);
unsafe impl Sync for AllocCell {}

impl AllocCell {
    const fn new() -> Self {
        Self(UnsafeCell::new(AllocState {
            bitmap_len: 0,
            base: 0,
            total_pages: 0,
        }))
    }

    fn get(&self) -> *mut AllocState {
        self.0.get()
    }
}

/// The page bitmap, held in the kernel image rather than at the top of RAM.
///
/// It used to be placed at the top of the free range and reached through a raw pointer holding its
/// physical address — the identity map, which `.notes/physmap.md` P4 shrinks to the kernel image. It cannot
/// simply become `phys_to_virt(bitmap_pa)`: `init_allocator` runs *before* the window is installed
/// and uses the bitmap then. A static in `.bss` is inside the kernel image, so the same address
/// works before the window exists and after, and nothing has to recover a physical address from a
/// pointer (which the old `usable_size` did). The kernel image is excluded from the allocator's
/// range — `kernel-boot` starts it at `kernel_end` — so the frames the bitmap occupies are never
/// handed out.
const MAX_PAGES: usize = 8_388_608; // 32 GiB / 4 KiB, the span RISC-V's bitmap covers
const BITMAP_WORDS: usize = MAX_PAGES / 64;

struct AllocBitmapCell(UnsafeCell<[u64; BITMAP_WORDS]>);
unsafe impl Sync for AllocBitmapCell {}

impl AllocBitmapCell {
    const fn new() -> Self {
        Self(UnsafeCell::new([0u64; BITMAP_WORDS]))
    }

    fn get(&self) -> *mut u64 {
        self.0.get() as *mut u64
    }
}

static ALLOC_BITMAP: AllocBitmapCell = AllocBitmapCell::new();

static ALLOC: AllocCell = AllocCell::new();

/// Serializes the bitmap. Leaf lock: the locked bodies only touch the bitmap and
/// the state accessors, and never call another public alloc action. `alloc_phys_page`
/// shares `alloc_phys_contig`'s body through an unlocked helper so it cannot re-enter.
static ALLOC_LOCK: Spinlock = Spinlock::new();

fn read_field<T>(ptr: *const T) -> T {
    unsafe { core::ptr::read_volatile(ptr) }
}

fn write_field<T>(ptr: *mut T, val: T) {
    unsafe { core::ptr::write_volatile(ptr, val) }
}

/// Initialize the physical page allocator.
///
/// # Safety
///
/// Must be called once during boot, before any allocations.
pub unsafe fn init_allocator(mmap: &PhysicalMemoryMap) {
    let range = mmap.ranges[0];
    let base = (range.start + 4095) & !4095;
    let end = range.end & !4095;
    if base >= end {
        return;
    }
    // The bitmap is a fixed static, so the range it covers is bounded. A machine larger than
    // `MAX_PAGES` keeps the low `MAX_PAGES` rather than losing the allocator; the boot banner prints
    // the detected size, so a shortfall is visible there.
    let total_pages = min(((end - base) / 4096) as usize, MAX_PAGES);
    let bitmap_words = total_pages.div_ceil(64);

    let bitmap = ALLOC_BITMAP.get();

    // Zero the bitmap with a manual loop (avoids compiler_builtins memset).
    for i in 0..bitmap_words {
        unsafe {
            core::ptr::write_volatile(bitmap.add(i), 0);
        }
    }

    // Mark every page in the range free. The kernel image, and the bitmap inside it, are not in the
    // range, so nothing here has to be excluded.
    for i in 0..total_pages {
        unsafe {
            let word = bitmap.add(i / 64);
            core::ptr::write_volatile(word, core::ptr::read_volatile(word) | (1u64 << (i % 64)));
        }
    }

    let state = ALLOC.get();
    unsafe {
        write_field(&raw mut (*state).bitmap_len, bitmap_words);
        write_field(&raw mut (*state).base, base);
        write_field(&raw mut (*state).total_pages, total_pages);
    }
}

/// Get the bitmap slice.
///
/// # Safety
///
/// Must be called after init_allocator.
unsafe fn bitmap_slice() -> &'static mut [u64] {
    let state = ALLOC.get();
    let len = unsafe { read_field(&raw const (*state).bitmap_len) };
    unsafe { core::slice::from_raw_parts_mut(ALLOC_BITMAP.get(), len) }
}

pub fn total_pages() -> usize {
    let state = ALLOC.get();
    unsafe { read_field(&raw const (*state).total_pages) }
}

/// Size (bytes) of the free-RAM window the allocator hands out.
///
/// Equals `end - base` of the range it was given: the bitmap used to sit at the top of the window
/// and be subtracted here, and it is now a static in the kernel image, which is outside the range.
pub fn usable_size() -> u64 {
    total_pages() as u64 * 4096
}

pub fn base() -> u64 {
    let state = ALLOC.get();
    unsafe { read_field(&raw const (*state).base) }
}

/// Allocate a single physical page.
pub fn alloc_phys_page() -> Option<u64> {
    unsafe {
        ALLOC_LOCK.lock();
    }
    let result = alloc_phys_contig_locked(1);
    unsafe {
        ALLOC_LOCK.unlock();
    }
    result
}

/// Allocate `count` contiguous physical pages.
pub fn alloc_phys_contig(count: usize) -> Option<u64> {
    unsafe {
        ALLOC_LOCK.lock();
    }
    let result = alloc_phys_contig_locked(count);
    unsafe {
        ALLOC_LOCK.unlock();
    }
    result
}

/// Body of `alloc_phys_contig`, run with `ALLOC_LOCK` held.
fn alloc_phys_contig_locked(count: usize) -> Option<u64> {
    let total = total_pages();
    let base_addr = base();

    if count == 0 || count > total {
        return None;
    }

    let bitmap = unsafe { bitmap_slice() };
    let words = bitmap.len();
    let mut run = 0usize;
    let mut start_idx = 0usize;

    for word_idx in 0..words {
        let mut word = bitmap[word_idx];
        let base_idx = word_idx * 64;
        for bit in 0..64 {
            let global_idx = base_idx + bit;
            if global_idx >= total {
                return None;
            }
            if word & 1 != 0 {
                if run == 0 {
                    start_idx = global_idx;
                }
                run += 1;
                if run >= count {
                    for j in 0..count {
                        let idx = start_idx + j;
                        bitmap[idx / 64] &= !(1u64 << (idx % 64));
                    }
                    return Some(base_addr + (start_idx as u64) * 4096);
                }
            } else {
                run = 0;
            }
            word >>= 1;
        }
    }
    None
}

/// Cached low-GB alias window geometry. The kernel builds the alias tables
/// from its own physical allocator (`create_low_gb_pmd_table`), and VM's
/// teardown walks must use the SAME window to recognize alias leaves. VM's
/// copy of the arch allocator is never initialized (aarch64 `init_phys_alloc`
/// is a no-op), so `crate::alloc::base()`/`usable_size()` read zeros there;
/// both sides therefore read this cache, set by the kernel at boot and by VM
/// via the VM_PAGING_MEMINFO kernel call.
static ALIAS_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static ALIAS_USABLE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Record the low-GB alias window: `base` is the kernel allocator's first
/// frame, `usable` its bitmap-excluded size. Must be called by the kernel
/// after `init_allocator` and by VM after querying the kernel.
pub fn set_alias_window(base: u64, usable: u64) {
    ALIAS_BASE.store(base, core::sync::atomic::Ordering::Relaxed);
    ALIAS_USABLE.store(usable, core::sync::atomic::Ordering::Relaxed);
}

/// Return the cached (base, usable) alias window.
pub fn alias_window() -> (u64, u64) {
    (
        ALIAS_BASE.load(core::sync::atomic::Ordering::Relaxed),
        ALIAS_USABLE.load(core::sync::atomic::Ordering::Relaxed),
    )
}

/// True when `frame` is a shared low-GB alias/identity frame for user VA
/// `va` — a frame no process owns: the RAM identity case (`frame == va`,
/// which covers the virtio-mmio window), or a RAM alias frame from
/// `create_low_gb_pmd_table`. Single source of truth for `pte_user_owned`
/// (teardown walks must not free these) and the aarch64 fork (alias leaves
/// are shared verbatim, not deep-copied). Returns false when the window is
/// unknown (host builds — the cache is never set), so callers fall back to
/// treating the page as process-owned.
pub fn is_alias_frame(frame: u64, va: u64) -> bool {
    const USER_LOW: u64 = 0x100_0000;
    if frame == va {
        return true; // identity mapping (RAM identity or the device window)
    }
    if va < USER_LOW {
        return false;
    }
    let (win_base, usable) = alias_window();
    let win_size = (usable / 0x20_0000) * 0x20_0000;
    win_size != 0 && frame == win_base + ((va - USER_LOW) % win_size)
}

/// Free `count` contiguous physical pages.
///
/// # Safety
///
/// `addr` must have been previously allocated via `alloc_phys_contig`.
pub unsafe fn free_phys_contig(addr: u64, count: usize) {
    unsafe {
        ALLOC_LOCK.lock();
    }
    let base_addr = base();
    let total = total_pages();
    let bitmap = unsafe { bitmap_slice() };
    let start_idx = ((addr - base_addr) / 4096) as usize;
    for j in 0..count {
        let idx = start_idx + j;
        if idx < total {
            bitmap[idx / 64] |= 1u64 << (idx % 64);
        }
    }
    unsafe {
        ALLOC_LOCK.unlock();
    }
}

/// Return (total_pages, free_pages) for diagnostic use.
pub fn stats() -> (usize, usize) {
    unsafe {
        ALLOC_LOCK.lock();
    }
    let total = total_pages();
    let bitmap = unsafe { bitmap_slice() };
    let mut free = 0usize;
    for chunk in bitmap.iter() {
        free += chunk.count_ones() as usize;
    }
    unsafe {
        ALLOC_LOCK.unlock();
    }
    (total, free)
}

/// Serializes tests that mutate the shared alias-window cache (the cache is
/// a process-global, and cargo runs the crate's tests in parallel).
/// no_std-compatible spinlock with a Drop guard (a panic releases it).
#[cfg(test)]
pub(crate) struct WindowTestLock(core::sync::atomic::AtomicBool);

#[cfg(test)]
impl WindowTestLock {
    pub(crate) const fn new() -> Self {
        Self(core::sync::atomic::AtomicBool::new(false))
    }

    pub(crate) fn lock(&self) -> WindowTestGuard<'_> {
        while self.0.swap(true, core::sync::atomic::Ordering::Acquire) {
            core::hint::spin_loop();
        }
        WindowTestGuard(self)
    }
}

#[cfg(test)]
pub(crate) struct WindowTestGuard<'a>(&'a WindowTestLock);

#[cfg(test)]
impl Drop for WindowTestGuard<'_> {
    fn drop(&mut self) {
        self.0.0.store(false, core::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
pub(crate) static WINDOW_TEST_LOCK: WindowTestLock = WindowTestLock::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_memory_range_basics() {
        let mut mmap = PhysicalMemoryMap::new();
        mmap.add(0x40000000, 0x50000000);
        assert_eq!(mmap.count, 1);
        assert_eq!(mmap.ranges[0].start, 0x40000000);
        assert_eq!(mmap.ranges[0].end, 0x50000000);
    }

    #[test]
    fn test_is_alias_frame() {
        let _guard = super::WINDOW_TEST_LOCK.lock();
        // Unknown window (host default) — nothing is an alias.
        set_alias_window(0, 0);
        assert!(!is_alias_frame(0x5000, 0x1000000));
        assert!(!is_alias_frame(0x5000, 0x20000000));

        let base = 0x40_0000_0000u64;
        let usable = 0x1000_0000u64; // 256 MiB -> window 0x10000000
        set_alias_window(base, usable);

        // RAM alias frame: win_base + ((va - USER_LOW) % win_size).
        let va = 0x2000_0000u64;
        let alias = base + ((va - 0x100_0000) % 0x1000_0000);
        assert!(is_alias_frame(alias, va));
        assert!(
            !is_alias_frame(alias + 0x1000, va),
            "neighbor frame is owned"
        );

        // The virtio-mmio leaf is identity, so it is shared. There is no blanket device-window
        // case any more: the GIC and the PL011 are reached through the physmap now, and their VAs
        // alias RAM like every other VA above `user_low`.
        assert!(is_alias_frame(0xa00_0000, 0xa00_0000));
        assert!(
            !is_alias_frame(0x7000, 0x0800_0000),
            "the GIC VA is an ordinary alias VA, not a blanket device window"
        );

        // Identity (frame == va) is shared.
        assert!(is_alias_frame(0x0123_4000, 0x0123_4000));

        // Below USER_LOW: never an alias.
        assert!(!is_alias_frame(base, 0x1000));

        set_alias_window(0, 0);
    }
}
