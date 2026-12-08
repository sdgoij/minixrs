//! ACPI discovery for x86_64 SMP bring-up.
//!
//! The boot path currently starts one CPU. To start the others, the kernel has
//! to know which CPUs exist and where the I/O APIC sits, and on this platform
//! that information comes from the ACPI MADT ("APIC") table.
//!
//! The multiboot trampoline does not hand us an ACPI pointer, so [`discover`]
//! finds the RSDP in the EBDA/BIOS area and walks RSDT/XSDT to the MADT. The
//! table parsing itself is a pure function over bytes ([`parse_madt`],
//! [`parse_rsdp`]) so the host suite can exercise it on synthetic tables,
//! without firmware memory and without a physmap.
//!
//! Nothing here starts an AP or touches the scheduler. It only reports the
//! topology that the later AP bring-up and the APIC wiring will consume.

/// Maximum number of logical CPUs the parser will report.
///
/// Matches `cpulocals::MAX_CPUS`; a table with more entries is truncated rather
/// than grown, because the per-CPU storage has a fixed size.
pub const MAX_CPUS: usize = 32;

/// Maximum number of I/O APICs the parser will report.
pub const MAX_IOAPICS: usize = 8;

/// The ACPI common header is 36 bytes. The MADT adds the local APIC address and
/// the flags, so its body starts at offset 44.
const ACPI_HEADER_LEN: usize = 36;
const MADT_MIN_LEN: usize = 44;

const RSDP_V1_LEN: usize = 20;
const RSDP_V2_LEN: usize = 36;

const RSDT_ENTRY_SIZE: usize = 4;
const XSDT_ENTRY_SIZE: usize = 8;

/// A sanity cap on a table's declared length.
///
/// The physmap covers 32 GiB, so a corrupt length would otherwise let a walk
/// checksum gigabytes of firmware memory. Real RSDT/XSDT and MADT tables are
/// kilobytes; 16 MiB rejects the nonsense while leaving ample headroom.
const MAX_ACPI_TABLE_LEN: usize = 0x0100_0000;

/// The RSDP signature, 8 bytes at the start of the structure.
const RSDP_SIGNATURE: &[u8; 8] = b"RSD PTR ";

/// Physical ranges searched for the RSDP, from the ACPI specification.
/// The first is the extended BIOS data area, the second the BIOS ROM. Both are
/// scanned at 16-byte alignment.
const RSDP_SCAN: [(u64, u64); 2] = [(0x0009_FC00, 0x000A_0000), (0x000E_0000, 0x0010_0000)];

/// MADT record type: Processor Local APIC.
const RECORD_LAPIC: u8 = 0;
/// MADT record type: I/O APIC.
const RECORD_IOAPIC: u8 = 1;
/// MADT record type: Processor Local x2APIC.
const RECORD_X2APIC: u8 = 9;

/// Flag bit 0 of a LAPIC/x2APIC record: the CPU is enabled.
const CPU_FLAG_ENABLED: u32 = 1;

/// One logical CPU, identified by its hardware APIC id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuEntry {
    pub apic_id: u32,
    pub enabled: bool,
}

impl CpuEntry {
    /// Placeholder used to fill the fixed-size table before parsing.
    pub const EMPTY: CpuEntry = CpuEntry {
        apic_id: 0,
        enabled: false,
    };
}

/// One I/O APIC, with its MMIO address and the first global system interrupt it
/// handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoApicEntry {
    pub id: u8,
    pub address: u32,
    pub gsi_base: u32,
}

impl IoApicEntry {
    /// Placeholder used to fill the fixed-size table before parsing.
    pub const EMPTY: IoApicEntry = IoApicEntry {
        id: 0,
        address: 0,
        gsi_base: 0,
    };
}

/// The parsed MADT: the local APIC base, the enabled CPUs, and the I/O APICs.
///
/// Only enabled CPUs are recorded, so `cpus` holds the schedulable set. The
/// fixed arrays keep this `no_std` and allocation-free; `cpu_count` and
/// `ioapic_count` say how much is valid.
#[derive(Debug, Clone, Copy)]
pub struct MadtInfo {
    pub local_apic_base: u32,
    pub cpus: [CpuEntry; MAX_CPUS],
    pub cpu_count: usize,
    pub ioapics: [IoApicEntry; MAX_IOAPICS],
    pub ioapic_count: usize,
}

impl MadtInfo {
    fn empty(local_apic_base: u32) -> Self {
        Self {
            local_apic_base,
            cpus: [CpuEntry::EMPTY; MAX_CPUS],
            cpu_count: 0,
            ioapics: [IoApicEntry::EMPTY; MAX_IOAPICS],
            ioapic_count: 0,
        }
    }

    /// Record an enabled CPU, ignoring duplicates and anything past [`MAX_CPUS`].
    ///
    /// The MADT is supposed to list each CPU once, but firmware and the two
    /// LAPIC record types can both name the same id, so deduplication is by
    /// hardware id rather than by record position.
    fn push_cpu(&mut self, apic_id: u32) {
        if self.cpu_count >= MAX_CPUS {
            return;
        }
        if self.cpus[..self.cpu_count]
            .iter()
            .any(|entry| entry.apic_id == apic_id)
        {
            return;
        }
        self.cpus[self.cpu_count] = CpuEntry {
            apic_id,
            enabled: true,
        };
        self.cpu_count += 1;
    }

    /// Type 0: Processor Local APIC.
    ///
    /// Record layout (record offset, then payload offset where the payload
    /// starts after the 2-byte type/length prefix):
    /// - 2 (payload 0): ACPI processor id, one byte, unused here
    /// - 3 (payload 1): APIC id, one byte
    /// - 4 (payload 2): flags, u32
    fn add_lapic(&mut self, payload: &[u8]) -> Option<()> {
        let apic_id = read_u8(payload, 1)? as u32;
        let flags = read_u32(payload, 2)?;
        if flags & CPU_FLAG_ENABLED != 0 {
            self.push_cpu(apic_id);
        }
        Some(())
    }

    /// Type 9: Processor Local x2APIC.
    ///
    /// Record layout:
    /// - 2 (payload 0): reserved, u16
    /// - 4 (payload 2): x2APIC id, u32
    /// - 8 (payload 6): flags, u32
    /// - 12 (payload 10): ACPI processor uid, u32, unused here
    ///
    /// The task brief wrote "payload 4/8" for the id and flags; the ACPI
    /// specification puts them at record offsets 4 and 8 (payload 2 and 6),
    /// which is what firmware emits and what this reads.
    fn add_x2apic(&mut self, payload: &[u8]) -> Option<()> {
        let apic_id = read_u32(payload, 2)?;
        let flags = read_u32(payload, 6)?;
        if flags & CPU_FLAG_ENABLED != 0 {
            self.push_cpu(apic_id);
        }
        Some(())
    }

    /// Type 1: I/O APIC.
    ///
    /// Record layout:
    /// - 2 (payload 0): I/O APIC id, one byte
    /// - 3 (payload 1): reserved
    /// - 4 (payload 2): I/O APIC address, u32
    /// - 8 (payload 6): global system interrupt base, u32
    fn add_ioapic(&mut self, payload: &[u8]) -> Option<()> {
        let id = read_u8(payload, 0)?;
        let address = read_u32(payload, 2)?;
        let gsi_base = read_u32(payload, 6)?;
        if self.ioapic_count < MAX_IOAPICS {
            self.ioapics[self.ioapic_count] = IoApicEntry {
                id,
                address,
                gsi_base,
            };
            self.ioapic_count += 1;
        }
        Some(())
    }
}

/// Parse the Multiple APIC Description Table (MADT, signature `APIC`).
///
/// Returns `None` for a malformed header or record, a bad checksum, or a table
/// that is too short to be a MADT. An empty CPU list is a valid parse: the
/// caller then knows only that no enabled processors were advertised.
pub fn parse_madt(bytes: &[u8]) -> Option<MadtInfo> {
    if bytes.len() < MADT_MIN_LEN {
        return None;
    }
    if !bytes.starts_with(b"APIC") {
        return None;
    }
    let length = read_u32(bytes, 4)? as usize;
    if !(MADT_MIN_LEN..=bytes.len()).contains(&length) {
        return None;
    }
    if checksum(bytes.get(..length)?) != 0 {
        return None;
    }

    let local_apic_base = read_u32(bytes, ACPI_HEADER_LEN)?;
    let mut info = MadtInfo::empty(local_apic_base);

    let mut offset = MADT_MIN_LEN;
    while offset + 2 <= length {
        let record_type = read_u8(bytes, offset)?;
        let record_len = read_u8(bytes, offset + 1)? as usize;
        // A record shorter than its own header cannot be walked; one that
        // overruns the table is the classic corrupt-length case.
        if record_len < 2 || offset + record_len > length {
            return None;
        }
        let payload = bytes.get(offset + 2..offset + record_len)?;
        match record_type {
            RECORD_LAPIC => info.add_lapic(payload)?,
            RECORD_IOAPIC => info.add_ioapic(payload)?,
            RECORD_X2APIC => info.add_x2apic(payload)?,
            _ => {}
        }
        offset += record_len;
    }
    // A leftover byte or two would mean the record list does not tile the
    // table exactly, which is malformed rather than worth guessing at.
    if offset != length {
        return None;
    }

    Some(info)
}

/// The Root System Description Pointer: where to find the RSDT/XSDT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsdpInfo {
    pub revision: u8,
    pub rsdt_address: u32,
    pub xsdt_address: u64,
}

impl RsdpInfo {
    /// The root table to walk and whether it is the 64-bit XSDT.
    ///
    /// ACPI 2.0 and later carry an XSDT whose entries are 64-bit; older tables
    /// only have the 32-bit RSDT. A zero XSDT address falls back to the RSDT.
    pub fn root(&self) -> (u64, bool) {
        if self.revision >= 2 && self.xsdt_address != 0 {
            (self.xsdt_address, true)
        } else {
            (self.rsdt_address as u64, false)
        }
    }
}

/// Parse an RSDP in either the 20-byte ACPI 1.0 form or the 36-byte ACPI 2.0
/// form.
///
/// The first checksum covers 20 bytes and must be zero. When the revision is 2
/// or later the buffer must also reach the extended fields and the 36-byte
/// checksum must be zero, so a truncated v2 structure is rejected rather than
/// half-read.
pub fn parse_rsdp(bytes: &[u8]) -> Option<RsdpInfo> {
    if bytes.len() < RSDP_V1_LEN {
        return None;
    }
    if !bytes.starts_with(RSDP_SIGNATURE) {
        return None;
    }
    if checksum(bytes.get(..RSDP_V1_LEN)?) != 0 {
        return None;
    }

    let revision = read_u8(bytes, 15)?;
    let rsdt_address = read_u32(bytes, 16)?;
    let mut xsdt_address = 0u64;
    if revision >= 2 {
        if bytes.len() < RSDP_V2_LEN {
            return None;
        }
        xsdt_address = read_u64(bytes, 24)?;
        if checksum(bytes.get(..RSDP_V2_LEN)?) != 0 {
            return None;
        }
    }

    Some(RsdpInfo {
        revision,
        rsdt_address,
        xsdt_address,
    })
}

/// Find the MADT and return its topology.
///
/// # Safety
///
/// The caller must have installed the physmap so that the low 1 MiB (the RSDP
/// scan) and the firmware's ACPI tables are readable through
/// [`crate::hal::phys_to_virt`]. This reads arbitrary physical memory; calling
/// it before the physmap exists is undefined behaviour.
pub unsafe fn discover() -> Option<MadtInfo> {
    // SAFETY: the caller installed the physmap.
    let rsdp = unsafe { find_rsdp() }?;
    let (root_pa, is_xsdt) = rsdp.root();
    // SAFETY: the caller installed the physmap over the ACPI tables.
    unsafe { find_madt_in_root(root_pa, is_xsdt) }
}

/// Scan the EBDA and BIOS ROM for the RSDP.
///
/// # Safety
///
/// The physmap must be installed over the scanned low memory.
unsafe fn find_rsdp() -> Option<RsdpInfo> {
    for (start, end) in RSDP_SCAN {
        let mut pa = start;
        // Test every 16-byte-aligned start; the structure itself may run a few
        // bytes past `end` into low RAM, which is still inside the physmap.
        while pa < end {
            // SAFETY: the scan range is inside the installed physmap.
            let v1 = unsafe { table_slice(pa, RSDP_V1_LEN) }?;
            if v1.starts_with(RSDP_SIGNATURE) {
                // A v2 RSDP needs the extended checksum, so read the full
                // structure before handing it to the parser.
                let revision = v1[15];
                let bytes = if revision >= 2 {
                    // SAFETY: as above; the low memory stays inside the physmap.
                    unsafe { table_slice(pa, RSDP_V2_LEN)? }
                } else {
                    v1
                };
                if let Some(info) = parse_rsdp(bytes) {
                    return Some(info);
                }
            }
            pa += 16;
        }
    }
    None
}

/// Walk an RSDT or XSDT and parse the first MADT it points at.
///
/// # Safety
///
/// The physmap must be installed over the root table and the tables it links.
unsafe fn find_madt_in_root(root_pa: u64, is_xsdt: bool) -> Option<MadtInfo> {
    if root_pa == 0 {
        return None;
    }
    // SAFETY: the caller installed the physmap; `table_slice` bounds the range.
    let header = unsafe { table_slice(root_pa, ACPI_HEADER_LEN) }?;
    let signature: &[u8] = if is_xsdt { b"XSDT" } else { b"RSDT" };
    if !header.starts_with(signature) {
        return None;
    }
    let length = read_u32(header, 4)? as usize;
    if !(ACPI_HEADER_LEN..=MAX_ACPI_TABLE_LEN).contains(&length) {
        return None;
    }
    // SAFETY: as above.
    let table = unsafe { table_slice(root_pa, length) }?;
    if checksum(table) != 0 {
        return None;
    }

    let entry_size = if is_xsdt {
        XSDT_ENTRY_SIZE
    } else {
        RSDT_ENTRY_SIZE
    };
    let mut offset = ACPI_HEADER_LEN;
    while offset + entry_size <= length {
        let entry_pa = if is_xsdt {
            read_u64(table, offset)?
        } else {
            read_u32(table, offset)? as u64
        };
        offset += entry_size;
        if entry_pa == 0 {
            continue;
        }

        // Peek at the signature and length before mapping the whole table, so a
        // pointer to a non-APIC table costs only a header read.
        // SAFETY: the physmap covers the table; the bounds are checked.
        let Some(candidate) = (unsafe { table_slice(entry_pa, 8) }) else {
            continue;
        };
        if !candidate.starts_with(b"APIC") {
            continue;
        }
        let madt_len = read_u32(candidate, 4)? as usize;
        if !(MADT_MIN_LEN..=MAX_ACPI_TABLE_LEN).contains(&madt_len) {
            continue;
        }
        // SAFETY: as above.
        let Some(madt) = (unsafe { table_slice(entry_pa, madt_len) }) else {
            continue;
        };
        if let Some(info) = parse_madt(madt) {
            return Some(info);
        }
    }

    None
}

/// A byte view of `len` bytes of physical memory starting at `pa`.
///
/// Returns `None` when the range is not wholly inside the physmap or when the
/// length overflows, so a corrupt table length cannot produce an out-of-window
/// slice.
///
/// # Safety
///
/// The caller must have installed the physmap, and `[pa, pa + len)` must be
/// stable physical memory for the lifetime of the borrow.
unsafe fn table_slice<'a>(pa: u64, len: usize) -> Option<&'a [u8]> {
    let end = pa.checked_add(len as u64)?;
    if end > crate::hal::physmap_size() {
        return None;
    }
    // SAFETY: the physmap maps physical `0..physmap_size()` contiguously at
    // `physmap_base()`, so this range is one contiguous readable window.
    Some(unsafe { core::slice::from_raw_parts(crate::hal::phys_to_virt(pa) as *const u8, len) })
}

fn read_u8(bytes: &[u8], offset: usize) -> Option<u8> {
    bytes.get(offset).copied()
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let slice = bytes.get(offset..end)?;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

/// The ACPI 8-bit checksum: the bytes must sum to zero modulo 256.
fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, byte| acc.wrapping_add(*byte))
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    // Builders for synthetic tables. They lay the bytes out exactly as the ACPI
    // specification does so the parser is exercised against the real offsets.

    fn fix_madt_checksum(table: &mut [u8]) {
        table[9] = 0;
        let mut sum = 0u8;
        for byte in table.iter() {
            sum = sum.wrapping_add(*byte);
        }
        table[9] = 0u8.wrapping_sub(sum);
    }

    fn madt(local_apic_base: u32, records: &[Vec<u8>]) -> Vec<u8> {
        let mut table = std::vec![0u8; MADT_MIN_LEN];
        table[0..4].copy_from_slice(b"APIC");
        table[8] = 1; // revision
        table[36..40].copy_from_slice(&local_apic_base.to_le_bytes());
        // Header flags at 40..44 stay zero; the parser ignores them.
        for record in records {
            table.extend_from_slice(record);
        }
        let length = table.len() as u32;
        table[4..8].copy_from_slice(&length.to_le_bytes());
        fix_madt_checksum(&mut table);
        table
    }

    fn lapic(processor_id: u8, apic_id: u8, flags: u32) -> Vec<u8> {
        let mut record = std::vec![0u8; 8];
        record[0] = RECORD_LAPIC;
        record[1] = 8;
        record[2] = processor_id;
        record[3] = apic_id;
        record[4..8].copy_from_slice(&flags.to_le_bytes());
        record
    }

    fn x2apic(apic_id: u32, flags: u32) -> Vec<u8> {
        let mut record = std::vec![0u8; 16];
        record[0] = RECORD_X2APIC;
        record[1] = 16;
        record[4..8].copy_from_slice(&apic_id.to_le_bytes());
        record[8..12].copy_from_slice(&flags.to_le_bytes());
        record
    }

    fn ioapic(id: u8, address: u32, gsi_base: u32) -> Vec<u8> {
        let mut record = std::vec![0u8; 12];
        record[0] = RECORD_IOAPIC;
        record[1] = 12;
        record[2] = id;
        record[4..8].copy_from_slice(&address.to_le_bytes());
        record[8..12].copy_from_slice(&gsi_base.to_le_bytes());
        record
    }

    #[test]
    fn parses_lapics_and_skips_disabled() {
        let table = madt(
            0xFEE0_0000,
            &[lapic(0, 0, 1), lapic(1, 3, 1), lapic(2, 5, 0)],
        );
        let info = parse_madt(&table).expect("valid MADT");
        assert_eq!(info.local_apic_base, 0xFEE0_0000);
        assert_eq!(info.cpu_count, 2);
        assert_eq!(
            info.cpus[0],
            CpuEntry {
                apic_id: 0,
                enabled: true
            }
        );
        assert_eq!(
            info.cpus[1],
            CpuEntry {
                apic_id: 3,
                enabled: true
            }
        );
        assert_eq!(info.ioapic_count, 0);
    }

    #[test]
    fn parses_ioapic() {
        let table = madt(0, &[lapic(0, 0, 1), ioapic(2, 0xFEC0_0000, 24)]);
        let info = parse_madt(&table).expect("valid MADT");
        assert_eq!(info.ioapic_count, 1);
        assert_eq!(
            info.ioapics[0],
            IoApicEntry {
                id: 2,
                address: 0xFEC0_0000,
                gsi_base: 24,
            }
        );
    }

    #[test]
    fn parses_x2apics() {
        let table = madt(0, &[x2apic(0x80, 1), x2apic(0x81, 1)]);
        let info = parse_madt(&table).expect("valid MADT");
        assert_eq!(info.cpu_count, 2);
        assert_eq!(info.cpus[0].apic_id, 0x80);
        assert_eq!(info.cpus[1].apic_id, 0x81);
    }

    #[test]
    fn deduplicates_by_apic_id() {
        // The same hardware id from both LAPIC and x2APIC forms is one CPU.
        let table = madt(0, &[lapic(0, 7, 1), lapic(1, 7, 1), x2apic(7, 1)]);
        let info = parse_madt(&table).expect("valid MADT");
        assert_eq!(info.cpu_count, 1);
        assert_eq!(info.cpus[0].apic_id, 7);
    }

    #[test]
    fn empty_cpu_list_is_valid() {
        let table = madt(0xFEE0_0000, &[]);
        let info = parse_madt(&table).expect("a MADT with no records still parses");
        assert_eq!(info.cpu_count, 0);
        assert_eq!(info.local_apic_base, 0xFEE0_0000);
    }

    #[test]
    fn skips_unknown_record_types() {
        let mut unknown = std::vec![0u8; 6];
        unknown[0] = 0x7F;
        unknown[1] = 6;
        let table = madt(0, &[unknown, lapic(0, 0, 1)]);
        let info = parse_madt(&table).expect("valid MADT");
        assert_eq!(info.cpu_count, 1);
        assert_eq!(info.cpus[0].apic_id, 0);
    }

    #[test]
    fn rejects_bad_signature() {
        let mut table = madt(0, &[lapic(0, 0, 1)]);
        table[0] = b'X';
        fix_madt_checksum(&mut table);
        assert!(parse_madt(&table).is_none());
    }

    #[test]
    fn rejects_bad_checksum() {
        let mut table = madt(0, &[lapic(0, 0, 1)]);
        table[9] ^= 0xFF;
        assert!(parse_madt(&table).is_none());
    }

    #[test]
    fn rejects_short_header() {
        let table = madt(0, &[]);
        assert!(parse_madt(&table[..43]).is_none());
        let empty: &[u8] = &[];
        assert!(parse_madt(empty).is_none());
    }

    #[test]
    fn rejects_length_beyond_buffer() {
        let mut table = madt(0, &[lapic(0, 0, 1)]);
        let too_long = (table.len() as u32 + 8).to_le_bytes();
        table[4..8].copy_from_slice(&too_long);
        fix_madt_checksum(&mut table);
        assert!(parse_madt(&table).is_none());
    }

    #[test]
    fn rejects_record_past_table_end() {
        let mut table = madt(0, &[lapic(0, 0, 1)]);
        // The single record starts at 44, so its length byte is at 45.
        table[45] = 200;
        fix_madt_checksum(&mut table);
        assert!(parse_madt(&table).is_none());
    }

    #[test]
    fn rejects_zero_and_one_byte_records() {
        for len in [0u8, 1u8] {
            let mut table = madt(0, &[lapic(0, 0, 1)]);
            table[45] = len;
            fix_madt_checksum(&mut table);
            assert!(parse_madt(&table).is_none(), "record length {len} must fail");
        }
    }

    #[test]
    fn rejects_short_known_record() {
        // A type 0 record that fits the table but is too short for its flags.
        let mut record = std::vec![0u8; 4];
        record[0] = RECORD_LAPIC;
        record[1] = 4;
        let table = madt(0, &[record]);
        assert!(parse_madt(&table).is_none());
    }

    #[test]
    fn truncates_cpu_list_at_max() {
        let mut records = Vec::new();
        for id in 0..(MAX_CPUS as u32 + 5) {
            records.push(x2apic(id, 1));
        }
        let table = madt(0, &records);
        let info = parse_madt(&table).expect("valid MADT");
        assert_eq!(info.cpu_count, MAX_CPUS);
        for (index, entry) in info.cpus[..MAX_CPUS].iter().enumerate() {
            assert_eq!(entry.apic_id, index as u32);
        }
    }

    #[test]
    fn truncates_ioapic_list_at_max() {
        let mut records = Vec::new();
        for i in 0..(MAX_IOAPICS as u8 + 2) {
            records.push(ioapic(i, 0xFEC0_0000 + (i as u32) * 0x1000, (i as u32) * 24));
        }
        let table = madt(0, &records);
        let info = parse_madt(&table).expect("valid MADT");
        assert_eq!(info.ioapic_count, MAX_IOAPICS);
    }

    // RSDP builders.

    fn fix_rsdp_v1_checksum(bytes: &mut [u8]) {
        bytes[8] = 0;
        let mut sum = 0u8;
        for byte in &bytes[..RSDP_V1_LEN] {
            sum = sum.wrapping_add(*byte);
        }
        bytes[8] = 0u8.wrapping_sub(sum);
    }

    fn rsdp_v1(rsdt: u32) -> Vec<u8> {
        let mut bytes = std::vec![0u8; RSDP_V1_LEN];
        bytes[0..8].copy_from_slice(RSDP_SIGNATURE);
        bytes[15] = 0;
        bytes[16..20].copy_from_slice(&rsdt.to_le_bytes());
        fix_rsdp_v1_checksum(&mut bytes);
        bytes
    }

    fn fix_rsdp_v2_checksum(bytes: &mut [u8]) {
        fix_rsdp_v1_checksum(bytes);
        bytes[32] = 0;
        let mut sum = 0u8;
        for byte in &bytes[..RSDP_V2_LEN] {
            sum = sum.wrapping_add(*byte);
        }
        bytes[32] = 0u8.wrapping_sub(sum);
    }

    fn rsdp_v2(rsdt: u32, xsdt: u64) -> Vec<u8> {
        let mut bytes = std::vec![0u8; RSDP_V2_LEN];
        bytes[0..8].copy_from_slice(RSDP_SIGNATURE);
        bytes[15] = 2;
        bytes[16..20].copy_from_slice(&rsdt.to_le_bytes());
        bytes[20..24].copy_from_slice(&(RSDP_V2_LEN as u32).to_le_bytes());
        bytes[24..32].copy_from_slice(&xsdt.to_le_bytes());
        fix_rsdp_v2_checksum(&mut bytes);
        bytes
    }

    #[test]
    fn parses_rsdp_v1() {
        let info = parse_rsdp(&rsdp_v1(0x1234_5000)).expect("valid v1 RSDP");
        assert_eq!(info.revision, 0);
        assert_eq!(info.rsdt_address, 0x1234_5000);
        let (root, is_xsdt) = info.root();
        assert_eq!(root, 0x1234_5000);
        assert!(!is_xsdt);
    }

    #[test]
    fn parses_rsdp_v2() {
        let info = parse_rsdp(&rsdp_v2(0x1234_5000, 0x1_2345_6000)).expect("valid v2 RSDP");
        assert_eq!(info.revision, 2);
        assert_eq!(info.rsdt_address, 0x1234_5000);
        assert_eq!(info.xsdt_address, 0x1_2345_6000);
        let (root, is_xsdt) = info.root();
        assert_eq!(root, 0x1_2345_6000);
        assert!(is_xsdt);
    }

    #[test]
    fn rejects_short_rsdp() {
        let empty: &[u8] = &[];
        assert!(parse_rsdp(empty).is_none());
        assert!(parse_rsdp(&[0u8; 19]).is_none());
    }

    #[test]
    fn rejects_rsdp_bad_signature() {
        let mut bytes = rsdp_v1(0x1000);
        bytes[0] = b'X';
        fix_rsdp_v1_checksum(&mut bytes);
        assert!(parse_rsdp(&bytes).is_none());
    }

    #[test]
    fn rejects_rsdp_bad_checksum() {
        let mut bytes = rsdp_v1(0x1000);
        bytes[8] ^= 0xFF;
        assert!(parse_rsdp(&bytes).is_none());
    }

    #[test]
    fn rejects_rsdp_v2_bad_extended_checksum() {
        let mut bytes = rsdp_v2(0x1000, 0x2000);
        // The 20-byte checksum still holds; only the extended one is broken.
        bytes[32] ^= 0xFF;
        assert!(parse_rsdp(&bytes).is_none());
    }

    #[test]
    fn rejects_truncated_rsdp_v2() {
        let bytes = rsdp_v2(0x1000, 0x2000);
        // Revision 2 but only the ACPI 1.0 portion present.
        assert!(parse_rsdp(&bytes[..RSDP_V1_LEN]).is_none());
    }
}
