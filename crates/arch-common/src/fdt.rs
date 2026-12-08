//! Minimal FDT (Flattened Device Tree) parser.
//!
//! Shared by the RISC-V and AArch64 boots, which both receive a DTB pointer
//! from QEMU (x0/a1) and need the RAM size from the `/memory` node before
//! sizing their physical allocators.

/// FDT header (big-endian).
#[repr(C)]
struct FdtHeader {
    magic: u32,          // 0xD00DFEED
    totalsize: u32,      // total size of DT blob
    off_dt_struct: u32,  // offset to structure block
    off_dt_strings: u32, // offset to strings block
    off_mem_rsvmap: u32, // offset to memory reserve map
    version: u32,        // should be >= 17
    last_comp_version: u32,
    boot_cpuid_phys: u32,
    size_dt_strings: u32, // size of strings block
    size_dt_struct: u32,  // size of structure block
}

const FDT_MAGIC: u32 = 0xD00DFEED;

// FDT tokens
const FDT_BEGIN_NODE: u32 = 0x00000001;
const FDT_END_NODE: u32 = 0x00000002;
const FDT_PROP: u32 = 0x00000003;
const FDT_NOP: u32 = 0x00000004;
const FDT_END: u32 = 0x00000009;

/// Read a big-endian u32 from a byte slice.
fn be_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(buf[offset..offset + 4].try_into().unwrap())
}

/// Read a big-endian u64 from a byte slice.
fn be_u64(buf: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes(buf[offset..offset + 8].try_into().unwrap())
}

/// Parse memory information from the FDT.
/// Returns (base, size) of the first memory region found.
///
/// # Safety
///
/// `dtb` must point to a valid, accessible FDT blob.
pub unsafe fn parse_fdt_memory(dtb: *const u8) -> Option<(u64, u64)> {
    unsafe {
        // Read header
        let hdr = &*(dtb as *const FdtHeader);
        if u32::from_be(hdr.magic) != FDT_MAGIC {
            return None;
        }
        let struct_off = u32::from_be(hdr.off_dt_struct) as usize;
        let strings_off = u32::from_be(hdr.off_dt_strings) as usize;
        let totalsize = u32::from_be(hdr.totalsize) as usize;
        let dtb_slice = core::slice::from_raw_parts(dtb, totalsize);

        // Walk the structure block looking for a /memory node with a reg property
        let mut pos = struct_off;
        let mut depth = 0i32;
        let mut in_memory_node = false;
        let mut reg_addr = 0u64;
        let mut reg_size = 0u64;
        let mut reg_addr_cells = 2; // default: 2 cells for 64-bit address
        let mut reg_size_cells = 2; // default: 2 cells for 64-bit size

        while pos + 4 <= struct_off + usize::try_from(u32::from_be(hdr.size_dt_struct)).unwrap_or(0)
        {
            let token = be_u32(dtb_slice, pos);
            pos += 4;

            match token {
                FDT_BEGIN_NODE => {
                    depth += 1;
                    // Node name starts at pos, null-terminated
                    let name_start = pos;
                    while pos < dtb_slice.len() && dtb_slice[pos] != 0 {
                        pos += 1;
                    }
                    pos += 1; // skip null
                    // Align to 4 bytes
                    pos = (pos + 3) & !3;

                    // Check if this is a memory node
                    let name = core::str::from_utf8_unchecked(&dtb_slice[name_start..pos - 1]);
                    in_memory_node = name.starts_with("memory@")
                        || name == "memory"
                        || depth == 1 && name.starts_with("memory");
                }
                FDT_END_NODE => {
                    depth -= 1;
                    in_memory_node = false;
                }
                FDT_PROP => {
                    let prop_len = be_u32(dtb_slice, pos) as usize;
                    let name_off = be_u32(dtb_slice, pos + 4) as usize;
                    pos += 8;
                    let prop_data = pos;
                    pos = (pos + prop_len + 3) & !3; // align to 4

                    if in_memory_node {
                        // Property names are NUL-terminated strings in the
                        // strings block; scan for the terminator. QEMU packs
                        // the strings block densely, so a fixed-width window
                        // would bleed into the next name and never match.
                        let name_start = strings_off + name_off;
                        let mut name_end = name_start;
                        while name_end < dtb_slice.len() && dtb_slice[name_end] != 0 {
                            name_end += 1;
                        }
                        let prop_name =
                            core::str::from_utf8_unchecked(&dtb_slice[name_start..name_end]);

                        match prop_name {
                            "reg" if prop_len >= 8 => {
                                // Address and size are encoded using #address-cells
                                // and #size-cells from the parent node.
                                let addr_bytes = reg_addr_cells * 4;
                                let size_bytes = reg_size_cells * 4;
                                if prop_len >= addr_bytes + size_bytes {
                                    if addr_bytes == 8 {
                                        reg_addr = be_u64(dtb_slice, prop_data);
                                    } else if addr_bytes == 4 {
                                        reg_addr = be_u32(dtb_slice, prop_data) as u64;
                                    }
                                    if size_bytes == 8 {
                                        reg_size = be_u64(dtb_slice, prop_data + addr_bytes);
                                    } else if size_bytes == 4 {
                                        reg_size = be_u32(dtb_slice, prop_data + addr_bytes) as u64;
                                    }
                                    return Some((reg_addr, reg_size));
                                }
                            }
                            "#address-cells" if prop_len >= 4 => {
                                reg_addr_cells = be_u32(dtb_slice, prop_data) as usize;
                            }
                            "#size-cells" if prop_len >= 4 => {
                                reg_size_cells = be_u32(dtb_slice, prop_data) as usize;
                            }
                            _ => {}
                        }
                    }
                }
                FDT_NOP => {}
                FDT_END => break,
                _ => {
                    // Unknown token — should not happen but skip it
                }
            }
        }
        None
    }
}

/// Maximum number of CPUs this parser reports. The boots size their
/// hardware-id-to-logical tables from this bound.
pub const MAX_FDT_CPUS: usize = 32;

/// One CPU discovered under `/cpus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FdtCpu {
    /// The node's `reg` value: the hart id on RISC-V, the MPIDR on AArch64.
    pub hw_id: u64,
    /// False only when `status` is "disabled" or "fail"; a missing status is on.
    pub enabled: bool,
}

impl FdtCpu {
    pub const EMPTY: FdtCpu = FdtCpu {
        hw_id: 0,
        enabled: false,
    };
}

/// The CPUs found under `/cpus`, in tree order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FdtCpus {
    pub cpus: [FdtCpu; MAX_FDT_CPUS],
    pub count: usize,
}

/// Size of the fixed FDT header: ten big-endian u32 words.
const FDT_HEADER_SIZE: usize = 40;

/// Read a big-endian u32, or `None` if `off..off + 4` is out of bounds.
///
/// The existing `be_u32`/`be_u64` helpers index directly and `unwrap`, so they
/// are only usable after a length check; this parser instead takes a byte slice
/// straight from the boot and must not panic on a malformed tree.
fn read_be_u32(buf: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let b = buf.get(off..end)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Combine `cells` big-endian 4-byte cells into one u64, the first cell the
/// high part, the way a `reg` value is read. The `#address-cells` property of
/// the parent decides how many cells there are.
fn be_cells_to_u64(buf: &[u8], cells: usize) -> Option<u64> {
    // More than four cells cannot fit a u64 meaningfully; treat it as
    // malformed rather than silently keeping only the low bits.
    if cells == 0 || cells > 4 {
        return None;
    }
    if buf.len() < cells * 4 {
        return None;
    }
    let mut value = 0u64;
    for i in 0..cells {
        value = (value << 32) | u64::from(read_be_u32(buf, i * 4)?);
    }
    Some(value)
}

/// Look up a property name in the strings block, stopping at its NUL.
///
/// QEMU packs the strings block densely, so a fixed-width window would bleed
/// into the next name; scan for the terminator instead.
fn prop_name(
    blob: &[u8],
    strings_off: usize,
    strings_end: usize,
    name_off: usize,
) -> Option<&[u8]> {
    let start = strings_off.checked_add(name_off)?;
    if start >= strings_end {
        return None;
    }
    let mut end = start;
    while end < strings_end && blob[end] != 0 {
        end += 1;
    }
    blob.get(start..end)
}

fn is_cpu_node_name(name: &[u8]) -> bool {
    name == &b"cpu"[..] || name.starts_with(b"cpu@")
}

/// Enumerate `/cpus/cpu@N` children of a device tree.
///
/// Pure: it reads only the supplied blob, so a malformed tree cannot reach a
/// panic through it. Returns `Some` with `count == 0` for a valid tree with no
/// `/cpus` node, and `None` only when the header is unusable.
pub fn parse_fdt_cpus(dtb: &[u8]) -> Option<FdtCpus> {
    if read_be_u32(dtb, 0)? != FDT_MAGIC {
        return None;
    }
    let totalsize = read_be_u32(dtb, 4)? as usize;
    if totalsize < FDT_HEADER_SIZE || totalsize > dtb.len() {
        return None;
    }
    let blob = &dtb[..totalsize];

    let struct_off = read_be_u32(blob, 8)? as usize;
    let strings_off = read_be_u32(blob, 12)? as usize;
    let size_dt_strings = read_be_u32(blob, 32)? as usize;
    let size_dt_struct = read_be_u32(blob, 36)? as usize;

    let struct_end = struct_off.checked_add(size_dt_struct)?;
    if struct_end > totalsize {
        return None;
    }
    let strings_end = strings_off
        .checked_add(size_dt_strings)
        .map_or(totalsize, |e| e.min(totalsize));

    let mut result = FdtCpus {
        cpus: [FdtCpu::EMPTY; MAX_FDT_CPUS],
        count: 0,
    };

    // `depth` is the index of the node now open: root is 0, `/cpus` is 1, a
    // CPU is 2. Starting below the root makes the first BEGIN_NODE land on 0.
    let mut depth: isize = -1;
    let mut in_cpus = false;
    let mut cpus_depth = 0isize;
    let mut addr_cells = 1usize;
    let mut in_cpu = false;
    let mut cpu_depth = 0isize;
    let mut cpu_reg = None;
    let mut cpu_enabled = true;

    let mut pos = struct_off;
    while pos + 4 <= struct_end {
        let token = match read_be_u32(blob, pos) {
            Some(t) => t,
            None => break,
        };
        pos += 4;

        match token {
            FDT_BEGIN_NODE => {
                depth += 1;
                let name_start = pos;
                let mut name_end = pos;
                while name_end < struct_end && blob[name_end] != 0 {
                    name_end += 1;
                }
                // A name with no NUL before the block ends is malformed; stop
                // with what was parsed rather than reading past the block.
                if name_end >= struct_end {
                    break;
                }
                let name = &blob[name_start..name_end];
                pos = (name_end + 1 + 3) & !3;

                if !in_cpus && depth == 1 && name == &b"cpus"[..] {
                    in_cpus = true;
                    cpus_depth = depth;
                    addr_cells = 1;
                } else if in_cpus && depth == cpus_depth + 1 && is_cpu_node_name(name) {
                    in_cpu = true;
                    cpu_depth = depth;
                    cpu_reg = None;
                    cpu_enabled = true;
                }
            }
            FDT_END_NODE => {
                // A CPU record is finalized on its own END_NODE, the one seen
                // at the depth the CPU began. A nested child's END_NODE lands
                // deeper and must not close the CPU, so compare `cpu_depth`.
                if in_cpu && depth == cpu_depth {
                    if let Some(hw_id) = cpu_reg {
                        let duplicate =
                            result.cpus[..result.count].iter().any(|c| c.hw_id == hw_id);
                        if !duplicate && result.count < MAX_FDT_CPUS {
                            result.cpus[result.count] = FdtCpu {
                                hw_id,
                                enabled: cpu_enabled,
                            };
                            result.count += 1;
                        }
                    }
                    in_cpu = false;
                }
                if in_cpus && depth == cpus_depth {
                    in_cpus = false;
                }
                depth -= 1;
                if depth < 0 {
                    break;
                }
            }
            FDT_PROP => {
                if pos + 8 > struct_end {
                    break;
                }
                let prop_len = match read_be_u32(blob, pos) {
                    Some(v) => v as usize,
                    None => break,
                };
                let name_off = match read_be_u32(blob, pos + 4) {
                    Some(v) => v as usize,
                    None => break,
                };
                let prop_data = pos + 8;
                let prop_end = match prop_data.checked_add(prop_len) {
                    Some(e) => e,
                    None => break,
                };
                let next = match prop_end.checked_add(3) {
                    Some(e) => e & !3,
                    None => break,
                };
                if prop_end > struct_end || next > struct_end {
                    break;
                }
                let value = &blob[prop_data..prop_end];
                let pname = prop_name(blob, strings_off, strings_end, name_off).unwrap_or(&[]);

                // Properties belong to the node now open, so only read this
                // `/cpus` node's `#address-cells` at `cpus_depth`, and a
                // CPU's own `reg`/`status` at `cpu_depth` (never a nested
                // child's property, which sits one level deeper).
                if in_cpus && depth == cpus_depth && pname == &b"#address-cells"[..] && prop_len >= 4 {
                    addr_cells = read_be_u32(value, 0).map_or(addr_cells, |c| c as usize);
                }
                if in_cpu && depth == cpu_depth {
                    if pname == &b"reg"[..] {
                        if let Some(hw_id) = be_cells_to_u64(value, addr_cells) {
                            cpu_reg = Some(hw_id);
                        }
                    } else if pname == &b"status"[..] {
                        // The value is a NUL-terminated string; drop the
                        // terminator so both forms compare correctly.
                        let mut s = value;
                        while s.last() == Some(&0) {
                            s = &s[..s.len() - 1];
                        }
                        cpu_enabled = !(s == &b"disabled"[..] || s == &b"fail"[..]);
                    }
                }

                pos = next;
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => {}
        }
    }

    Some(result)
}

/// Parse `/cpus` from an FDT blob reached through a raw boot pointer.
///
/// # Safety
///
/// `dtb` must point to a readable, well-formed FDT blob: its header must be
/// readable, and the blob's own `totalsize` bytes must all be readable.
pub unsafe fn parse_fdt_cpus_ptr(dtb: *const u8) -> Option<FdtCpus> {
    if dtb.is_null() {
        return None;
    }
    // Read the header field by field before forming a slice, so a bogus
    // `totalsize` cannot describe memory past the real blob.
    // SAFETY: the caller guarantees the header (at least 8 bytes) is readable.
    let magic = u32::from_be(unsafe { core::ptr::read_unaligned(dtb as *const u32) });
    if magic != FDT_MAGIC {
        return None;
    }
    // SAFETY: same as above; `totalsize` lives at offset 4 of the header.
    let totalsize =
        u32::from_be(unsafe { core::ptr::read_unaligned(dtb.add(4) as *const u32) }) as usize;
    if totalsize < FDT_HEADER_SIZE {
        return None;
    }
    // SAFETY: the caller guarantees `dtb..dtb + totalsize` is readable.
    let blob = unsafe { core::slice::from_raw_parts(dtb, totalsize) };
    parse_fdt_cpus(blob)
}

/// The PSCI conduit a device tree asks the kernel to use.
///
/// The `/psci` node's `method` property selects it: `hvc` when PSCI is
/// implemented at EL2 (QEMU virt's default) and `smc` when it is at EL3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsciMethod {
    /// `method = "hvc"`: call PSCI with `hvc`.
    Hvc,
    /// `method = "smc"`: call PSCI with `smc`.
    Smc,
}

/// Find the `/psci` node's `method` string.
///
/// Returns `None` when there is no `/psci` node, when it has no `method`
/// property, or when the value is neither `hvc` nor `smc`. Pure: it reads only
/// the supplied blob, so a malformed tree cannot reach a panic through it.
pub fn parse_fdt_psci_method(dtb: &[u8]) -> Option<PsciMethod> {
    if read_be_u32(dtb, 0)? != FDT_MAGIC {
        return None;
    }
    let totalsize = read_be_u32(dtb, 4)? as usize;
    if totalsize < FDT_HEADER_SIZE || totalsize > dtb.len() {
        return None;
    }
    let blob = &dtb[..totalsize];

    let struct_off = read_be_u32(blob, 8)? as usize;
    let strings_off = read_be_u32(blob, 12)? as usize;
    let size_dt_strings = read_be_u32(blob, 32)? as usize;
    let size_dt_struct = read_be_u32(blob, 36)? as usize;

    let struct_end = struct_off.checked_add(size_dt_struct)?;
    if struct_end > totalsize {
        return None;
    }
    let strings_end = strings_off
        .checked_add(size_dt_strings)
        .map_or(totalsize, |e| e.min(totalsize));

    // `/psci` is a direct child of the root, so its node sits at depth 1. Only
    // its own `method` property counts; a same-named property on a nested child
    // is one level deeper and is skipped.
    let mut depth: isize = -1;
    let mut in_psci = false;
    let mut psci_depth = 0isize;

    let mut pos = struct_off;
    while pos + 4 <= struct_end {
        let token = match read_be_u32(blob, pos) {
            Some(t) => t,
            None => break,
        };
        pos += 4;

        match token {
            FDT_BEGIN_NODE => {
                depth += 1;
                let name_start = pos;
                let mut name_end = pos;
                while name_end < struct_end && blob[name_end] != 0 {
                    name_end += 1;
                }
                // A name with no NUL before the block ends is malformed; stop
                // rather than reading past the block.
                if name_end >= struct_end {
                    break;
                }
                let name = &blob[name_start..name_end];
                pos = (name_end + 1 + 3) & !3;

                if !in_psci && depth == 1 && name == &b"psci"[..] {
                    in_psci = true;
                    psci_depth = depth;
                }
            }
            FDT_END_NODE => {
                if in_psci && depth == psci_depth {
                    in_psci = false;
                }
                depth -= 1;
                if depth < 0 {
                    break;
                }
            }
            FDT_PROP => {
                if pos + 8 > struct_end {
                    break;
                }
                let prop_len = match read_be_u32(blob, pos) {
                    Some(v) => v as usize,
                    None => break,
                };
                let name_off = match read_be_u32(blob, pos + 4) {
                    Some(v) => v as usize,
                    None => break,
                };
                let prop_data = pos + 8;
                let prop_end = match prop_data.checked_add(prop_len) {
                    Some(e) => e,
                    None => break,
                };
                let next = match prop_end.checked_add(3) {
                    Some(e) => e & !3,
                    None => break,
                };
                if prop_end > struct_end || next > struct_end {
                    break;
                }
                let value = &blob[prop_data..prop_end];
                let pname = prop_name(blob, strings_off, strings_end, name_off).unwrap_or(&[]);

                if in_psci && depth == psci_depth && pname == &b"method"[..] {
                    // The value is a NUL-terminated string; drop the
                    // terminator before comparing.
                    let mut s = value;
                    while s.last() == Some(&0) {
                        s = &s[..s.len() - 1];
                    }
                    return match s {
                        b"hvc" => Some(PsciMethod::Hvc),
                        b"smc" => Some(PsciMethod::Smc),
                        _ => None,
                    };
                }

                pos = next;
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => {}
        }
    }

    None
}

/// Parse the `/psci` method from an FDT blob reached through a raw boot
/// pointer.
///
/// # Safety
///
/// `dtb` must point to a readable, well-formed FDT blob: its header must be
/// readable, and the blob's own `totalsize` bytes must all be readable.
pub unsafe fn parse_fdt_psci_method_ptr(dtb: *const u8) -> Option<PsciMethod> {
    if dtb.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees the header (at least 8 bytes) is readable.
    let magic = u32::from_be(unsafe { core::ptr::read_unaligned(dtb as *const u32) });
    if magic != FDT_MAGIC {
        return None;
    }
    // SAFETY: same as above; `totalsize` lives at offset 4 of the header.
    let totalsize =
        u32::from_be(unsafe { core::ptr::read_unaligned(dtb.add(4) as *const u32) }) as usize;
    if totalsize < FDT_HEADER_SIZE {
        return None;
    }
    // SAFETY: the caller guarantees `dtb..dtb + totalsize` is readable.
    let blob = unsafe { core::slice::from_raw_parts(dtb, totalsize) };
    parse_fdt_psci_method(blob)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_reg_with_densely_packed_strings_block() {
        // Minimal FDT: root node, one memory node, and a strings block where
        // the `reg` name is immediately followed by another string (QEMU
        // packs the block densely). Reading a fixed 32-byte window from the
        // name would bleed into the next string and never match "reg".
        // `dtb` must be 4-byte aligned for the `FdtHeader` deref in the parser.
        #[repr(align(8))]
        struct Aligned([u8; 126]);
        let mut aligned = Aligned([0; 126]);
        let dtb = &mut aligned.0[..];
        let w = |b: &mut [u8], off: usize, v: u32| {
            b[off..off + 4].copy_from_slice(&v.to_be_bytes());
        };
        w(dtb, 0, 0xD00D_FEED); // magic
        w(dtb, 4, 126); // totalsize
        w(dtb, 8, 40); // off_dt_struct
        w(dtb, 12, 112); // off_dt_strings
        w(dtb, 20, 17); // version
        w(dtb, 24, 16); // last_comp_version
        w(dtb, 32, 14); // size_dt_strings
        w(dtb, 36, 72); // size_dt_struct

        let mut pos = 40;
        let tok = |b: &mut [u8], p: &mut usize, t: u32, name: &[u8]| {
            b[*p..*p + 4].copy_from_slice(&t.to_be_bytes());
            *p += 4;
            b[*p..*p + name.len()].copy_from_slice(name);
            *p += name.len() + 1; // NUL terminator
            *p = (*p + 3) & !3;
        };
        tok(dtb, &mut pos, 1, b""); // root node
        tok(dtb, &mut pos, 1, b"memory@80000000");
        // reg property: addr 0x80000000, size 0x10000000
        dtb[pos..pos + 4].copy_from_slice(&3u32.to_be_bytes()); // PROP
        dtb[pos + 4..pos + 8].copy_from_slice(&16u32.to_be_bytes()); // prop_len
        dtb[pos + 8..pos + 12].copy_from_slice(&0u32.to_be_bytes()); // name_off -> "reg"
        dtb[pos + 12..pos + 20].copy_from_slice(&0x8000_0000u64.to_be_bytes());
        dtb[pos + 20..pos + 28].copy_from_slice(&0x1000_0000u64.to_be_bytes());
        pos += 28;
        for _ in 0..2 {
            dtb[pos..pos + 4].copy_from_slice(&2u32.to_be_bytes()); // END_NODE
            pos += 4;
        }
        dtb[pos..pos + 4].copy_from_slice(&9u32.to_be_bytes()); // FDT_END
        // strings block @ 112: "reg" immediately followed by another string
        dtb[112..116].copy_from_slice(b"reg\0");
        dtb[116..].copy_from_slice(b"always-on\0");

        let info = unsafe { parse_fdt_memory(dtb.as_ptr()) };
        assert_eq!(info, Some((0x8000_0000, 0x1000_0000)), "got {info:?}");
    }

    // A tiny DTB writer for the `/cpus` tests. The structure block starts at
    // STRUCT_OFF (past a one-entry, all-zero reserve map) and the strings block
    // is pinned at STRINGS_OFF, so assembly is a matter of two fixed regions.
    const STRUCT_OFF: usize = 56;
    const STRINGS_OFF: usize = 512;

    struct Dtb {
        buf: [u8; 1024],
        s_pos: usize,
        st_pos: usize,
    }

    impl Default for Dtb {
        fn default() -> Self {
            Self {
                buf: [0; 1024],
                s_pos: STRUCT_OFF,
                st_pos: STRINGS_OFF,
            }
        }
    }

    impl Dtb {
        fn put_u32(&mut self, off: usize, v: u32) {
            self.buf[off..off + 4].copy_from_slice(&v.to_be_bytes());
        }

        fn begin(&mut self, name: &str) {
            let p = self.s_pos;
            self.put_u32(p, FDT_BEGIN_NODE);
            let mut q = p + 4;
            self.buf[q..q + name.len()].copy_from_slice(name.as_bytes());
            q += name.len();
            self.buf[q] = 0;
            q += 1;
            self.s_pos = (q + 3) & !3;
        }

        fn end(&mut self) {
            let p = self.s_pos;
            self.put_u32(p, FDT_END_NODE);
            self.s_pos = p + 4;
        }

        fn prop(&mut self, name: &str, data: &[u8]) {
            // Append a fresh copy of the name so repeated properties still
            // resolve; duplicate strings in the block are harmless.
            let name_off = (self.st_pos - STRINGS_OFF) as u32;
            self.buf[self.st_pos..self.st_pos + name.len()].copy_from_slice(name.as_bytes());
            self.st_pos += name.len();
            self.buf[self.st_pos] = 0;
            self.st_pos += 1;

            let p = self.s_pos;
            self.put_u32(p, FDT_PROP);
            self.put_u32(p + 4, data.len() as u32);
            self.put_u32(p + 8, name_off);
            let data_start = p + 12;
            self.buf[data_start..data_start + data.len()].copy_from_slice(data);
            let q = data_start + data.len();
            self.s_pos = (q + 3) & !3;
        }

        fn finish(mut self) -> [u8; 1024] {
            let end_pos = self.s_pos;
            self.put_u32(end_pos, FDT_END);
            let struct_len = end_pos + 4 - STRUCT_OFF;
            let strings_len = self.st_pos - STRINGS_OFF;
            let totalsize = self.st_pos;
            self.put_u32(0, FDT_MAGIC);
            self.put_u32(4, totalsize as u32);
            self.put_u32(8, STRUCT_OFF as u32);
            self.put_u32(12, STRINGS_OFF as u32);
            self.put_u32(16, 40); // off_mem_rsvmap, right after the header
            self.put_u32(20, 17); // version
            self.put_u32(24, 16); // last_comp_version
            self.put_u32(28, 0); // boot_cpuid_phys
            self.put_u32(32, strings_len as u32);
            self.put_u32(36, struct_len as u32);
            self.buf
        }
    }

    #[test]
    fn parses_cpu_ids_and_status() {
        let mut b = Dtb::default();
        b.begin(""); // root
        b.begin("cpus");
        b.prop("#address-cells", &1u32.to_be_bytes());
        b.begin("cpu@0");
        b.prop("reg", &0u32.to_be_bytes());
        b.end();
        b.begin("cpu@1");
        b.prop("reg", &1u32.to_be_bytes());
        b.end();
        b.begin("cpu@2");
        b.prop("reg", &2u32.to_be_bytes());
        b.prop("status", b"disabled\0");
        b.end();
        b.end(); // cpus
        b.end(); // root
        let dtb = b.finish();

        let cpus = parse_fdt_cpus(&dtb).expect("valid dtb");
        assert_eq!(cpus.count, 3, "got {cpus:?}");
        assert_eq!(cpus.cpus[0], FdtCpu { hw_id: 0, enabled: true });
        assert_eq!(cpus.cpus[1], FdtCpu { hw_id: 1, enabled: true });
        assert_eq!(cpus.cpus[2], FdtCpu { hw_id: 2, enabled: false });
    }

    #[test]
    fn nested_cpu_child_does_not_close_or_override() {
        // The interrupt-controller child carries its own `reg`, which must not
        // be read as the CPU's, and its END_NODE must not finalize the CPU.
        let mut b = Dtb::default();
        b.begin("");
        b.begin("cpus");
        b.prop("#address-cells", &1u32.to_be_bytes());
        b.begin("cpu@0");
        b.prop("reg", &0u32.to_be_bytes());
        b.begin("interrupt-controller");
        b.prop("reg", &0x99u32.to_be_bytes());
        b.end(); // interrupt-controller
        b.end(); // cpu@0
        b.begin("cpu@1");
        b.prop("reg", &1u32.to_be_bytes());
        b.end();
        b.end(); // cpus
        b.end(); // root
        let dtb = b.finish();

        let cpus = parse_fdt_cpus(&dtb).expect("valid dtb");
        assert_eq!(cpus.count, 2, "got {cpus:?}");
        assert_eq!(cpus.cpus[0].hw_id, 0);
        assert_eq!(cpus.cpus[1].hw_id, 1);
    }

    #[test]
    fn valid_tree_without_cpus_is_empty() {
        let mut b = Dtb::default();
        b.begin("");
        b.begin("memory@80000000");
        b.prop("reg", &0x8000_0000u64.to_be_bytes());
        b.end();
        b.end();
        let dtb = b.finish();

        let cpus = parse_fdt_cpus(&dtb).expect("valid dtb");
        assert_eq!(cpus.count, 0, "got {cpus:?}");
    }

    #[test]
    fn two_cell_reg_combines_big_endian() {
        let mut b = Dtb::default();
        b.begin("");
        b.begin("cpus");
        b.prop("#address-cells", &2u32.to_be_bytes());
        b.begin("cpu@1");
        let mut reg = [0u8; 8];
        reg[..4].copy_from_slice(&1u32.to_be_bytes());
        reg[4..].copy_from_slice(&2u32.to_be_bytes());
        b.prop("reg", &reg);
        b.end();
        b.end(); // cpus
        b.end(); // root
        let dtb = b.finish();

        let cpus = parse_fdt_cpus(&dtb).expect("valid dtb");
        assert_eq!(cpus.count, 1, "got {cpus:?}");
        assert_eq!(cpus.cpus[0].hw_id, 0x0000_0001_0000_0002);
    }

    #[test]
    fn parses_cpus_through_pointer_wrapper() {
        let mut b = Dtb::default();
        b.begin("");
        b.begin("cpus");
        b.prop("#address-cells", &1u32.to_be_bytes());
        b.begin("cpu@0");
        b.prop("reg", &7u32.to_be_bytes());
        b.end();
        b.end();
        b.end();
        let dtb = b.finish();

        // SAFETY: `dtb` is a complete, well-formed buffer that outlives the call.
        let cpus = unsafe { parse_fdt_cpus_ptr(dtb.as_ptr()) }.expect("valid dtb");
        assert_eq!(cpus.count, 1, "got {cpus:?}");
        assert_eq!(cpus.cpus[0].hw_id, 7);
    }

    #[test]
    fn parses_psci_method_hvc() {
        let mut b = Dtb::default();
        b.begin("");
        b.begin("psci");
        b.prop("method", b"hvc\0");
        b.end();
        b.end();
        let dtb = b.finish();

        assert_eq!(parse_fdt_psci_method(&dtb), Some(PsciMethod::Hvc));
    }

    #[test]
    fn parses_psci_method_smc() {
        let mut b = Dtb::default();
        b.begin("");
        b.begin("psci");
        b.prop("method", b"smc\0");
        b.end();
        b.end();
        let dtb = b.finish();

        assert_eq!(parse_fdt_psci_method(&dtb), Some(PsciMethod::Smc));
    }

    #[test]
    fn tree_without_psci_node_has_no_method() {
        let mut b = Dtb::default();
        b.begin("");
        b.begin("cpus");
        b.end();
        b.end();
        let dtb = b.finish();

        assert_eq!(parse_fdt_psci_method(&dtb), None);
    }

    #[test]
    fn unrecognised_psci_method_is_none() {
        // A `method` value other than `hvc`/`smc` is unrecognised.
        let mut c = Dtb::default();
        c.begin("");
        c.begin("psci");
        c.prop("method", b"qemu\0");
        c.end();
        c.end();
        let dtb = c.finish();
        assert_eq!(parse_fdt_psci_method(&dtb), None);
    }
}
