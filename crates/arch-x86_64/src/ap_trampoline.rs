//! Application-processor startup trampoline and its mailbox.
//!
//! The trampoline itself is assembled by the `kernel-boot` crate's build script
//! and linked at [`AP_BASE`]; this crate owns only the mailbox layout and the
//! copy helper. The BSP copies the blob to [`AP_BASE`] and writes an
//! [`ApMailbox`] just past it before sending INIT/SIPI. A SIPI starts the AP at
//! `CS = vector << 8, IP = 0`, so the blob begins executing at physical
//! `0x8000`; see `.notes/smp.md` 5.1.
//!
//! The mailbox is not part of the copied binary: it lives at
//! `AP_BASE + MAILBOX_OFFSET` and is written by the BSP. The assembly reads it
//! at fixed offsets, so the [`ApMailbox`] layout is a contract pinned by the
//! host tests below.

/// Physical address the trampoline is assembled and linked at.
pub const AP_BASE: u64 = 0x8000;

/// Offset from [`AP_BASE`] to the mailbox, which the BSP writes and the blob
/// reads. It must sit past the end of the copied binary.
pub const MAILBOX_OFFSET: u64 = 0x0F00;

/// The value the BSP writes into [`ApMailbox::magic`].
pub const MAILBOX_MAGIC: u32 = 0x5A5A_C3C3;

/// Mailbox the BSP fills before starting an AP.
///
/// The field offsets are fixed by `ap_trampoline.S`, which reads them with
/// literal displacements. `ready` is stamped by `ap_main` once the AP's
/// per-CPU state is live; the BSP polls it. The layout is `repr(C)` so the
/// two `u32` fields sit ahead of the naturally aligned `u64` fields.
#[repr(C)]
pub struct ApMailbox {
    /// [`MAILBOX_MAGIC`], so a stale or partially written mailbox is detectable.
    pub magic: u32,
    /// Logical CPU index for this AP.
    pub cpu_index: u32,
    /// Page-table root to load before paging is enabled.
    pub cr3: u64,
    /// Kernel stack top the AP switches to in long mode.
    pub stack_top: u64,
    /// Address of the 64-bit kernel entry, entered with `rdi = cpu_index`.
    pub entry: u64,
    /// Base of the real per-CPU GDT the AP loads at the end of the trampoline.
    pub gdt_base: u64,
    /// Zero before start; `cpu_index + 1` once the AP has finished its init.
    pub ready: u64,
}

/// Copy the supplied trampoline blob to its low physical address.
///
/// The blob is owned by the kernel-boot crate (assembled there so the host
/// test/clippy and userland builds never need clang), and passed in here. This
/// returns false if the blob would overrun the mailbox, which means the build
/// is inconsistent and the AP must not be started.
///
/// # Safety
///
/// Must be called in ring 0 once the physmap is installed and before any AP is
/// started. The destination region `[AP_BASE, AP_BASE + MAILBOX_OFFSET)` must
/// be unused.
#[cfg(target_os = "minix")]
pub unsafe fn copy_to_low_memory(blob: &[u8]) -> bool {
    if blob.len() > MAILBOX_OFFSET as usize {
        return false;
    }
    // SAFETY: the slice length is within the region we were given (checked
    // above), and the caller guarantees the destination is unused and mapped.
    unsafe {
        let dst = crate::hal::phys_to_virt(AP_BASE) as *mut u8;
        core::ptr::copy_nonoverlapping(blob.as_ptr(), dst, blob.len());
    }
    true
}

/// Write the mailbox for the AP at `cpu_index`.
///
/// `ready` is zeroed so a poll cannot observe a stale value from a previous
/// start.
///
/// # Safety
///
/// Must be called in ring 0 with the physmap installed and the trampoline
/// already copied. The `entry`, `stack_top` and `gdt_base` addresses must be
/// valid for the AP once it reaches long mode.
#[cfg(target_os = "minix")]
pub unsafe fn write_mailbox(
    cpu_index: u32,
    cr3: u64,
    stack_top: u64,
    entry: u64,
    gdt_base: u64,
) {
    let mailbox = ApMailbox {
        magic: MAILBOX_MAGIC,
        cpu_index,
        cr3,
        stack_top,
        entry,
        gdt_base,
        ready: 0,
    };
    // SAFETY: the caller guarantees the physmap is live; the mailbox offset is
    // past the copied binary and is written before any AP is started.
    unsafe {
        let dst = crate::hal::phys_to_virt(AP_BASE + MAILBOX_OFFSET) as *mut ApMailbox;
        core::ptr::write_volatile(dst, mailbox);
    }
}

/// Read the `ready` stamp the AP writes after its per-CPU init.
///
/// # Safety
///
/// Must be called in ring 0 with the physmap installed. A value of
/// `cpu_index + 1` means the AP finished; zero means it has not started or is
/// still initialising.
#[cfg(target_os = "minix")]
pub unsafe fn read_ready() -> u64 {
    // SAFETY: the caller guarantees the physmap is live, so the mailbox is
    // mapped. The field offset comes from the same struct the BSP writes.
    unsafe {
        let base = crate::hal::phys_to_virt(AP_BASE + MAILBOX_OFFSET) as *const u8;
        let ready = base.add(core::mem::offset_of!(ApMailbox, ready)) as *const u64;
        core::ptr::read_volatile(ready)
    }
}

/// Stamp `ready = cpu_index + 1` for the AP at `cpu`, so the BSP's poll in
/// `start_aps` observes that this CPU finished its per-CPU init.
///
/// The `+ 1` distinguishes a finished AP from the zero the BSP writes when it
/// fills the mailbox, so a poll cannot mistake a stale value for readiness.
///
/// # Safety
///
/// Must be called in ring 0 with the physmap installed, on the AP itself, after
/// the arch entry has set up that CPU.
#[cfg(target_os = "minix")]
pub unsafe fn write_ready(cpu: u32) {
    // SAFETY: the caller guarantees the physmap is live; the mailbox offset and
    // field offset match the layout `read_ready` and the blob use.
    unsafe {
        let base = crate::hal::phys_to_virt(AP_BASE + MAILBOX_OFFSET) as *const u8;
        let ready = base.add(core::mem::offset_of!(ApMailbox, ready)) as *mut u64;
        core::ptr::write_volatile(ready, cpu as u64 + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[test]
    fn mailbox_field_offsets_match_the_assembly() {
        assert_eq!(offset_of!(ApMailbox, magic), 0x00);
        assert_eq!(offset_of!(ApMailbox, cpu_index), 0x04);
        assert_eq!(offset_of!(ApMailbox, cr3), 0x08);
        assert_eq!(offset_of!(ApMailbox, stack_top), 0x10);
        assert_eq!(offset_of!(ApMailbox, entry), 0x18);
        assert_eq!(offset_of!(ApMailbox, gdt_base), 0x20);
        assert_eq!(offset_of!(ApMailbox, ready), 0x28);
    }

    #[test]
    fn mailbox_size_is_0x30() {
        assert_eq!(size_of::<ApMailbox>(), 0x30);
    }

    #[test]
    fn magic_matches_the_documented_value() {
        assert_eq!(MAILBOX_MAGIC, 0x5A5A_C3C3);
    }

    #[test]
    fn mailbox_sits_past_the_copied_region() {
        assert_eq!(AP_BASE, 0x8000);
        assert_eq!(MAILBOX_OFFSET, 0x0F00);
        assert_eq!(AP_BASE + MAILBOX_OFFSET, 0x8F00);
    }
}
