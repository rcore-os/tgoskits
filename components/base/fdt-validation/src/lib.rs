//! Bounded device-tree input shared by firmware loaders and kernels.

#![no_std]

#[cfg(test)]
extern crate alloc;

use core::{ffi::CStr, ops::Range};

use fdt_raw::{
    Token,
    data::{Bytes, Reader},
};
use thiserror::Error;

/// Bytes needed to read a version-17 DTB header before mapping the full blob.
pub const HEADER_BYTES: usize = 40;
/// Maximum blob size, including any capacity introduced by firmware fixups.
pub const MAX_DTB_BYTES: usize = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// A static physical range that the firmware owner must prove is protected.
pub struct MemoryReservation {
    /// First physical byte of the reserved range.
    pub address: u64,
    /// Nonzero length in bytes, with a representable exclusive end.
    pub size: u64,
    /// Requires a range the OS cannot use for normal memory mappings.
    pub no_map: bool,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
/// Reason a blob cannot be used for early memory planning.
pub enum DtbError {
    /// The header is incomplete, incompatible or exceeds the size limit.
    #[error("invalid DTB header")]
    Header,
    /// A block is outside the blob, misaligned or overlaps another block.
    #[error("invalid DTB block range")]
    BlockRange,
    /// The token stream, nesting, property or string reference is invalid.
    #[error("invalid DTB structure")]
    Structure,
    /// A reservation is malformed or its physical range overflows.
    #[error("invalid DTB memory reservation")]
    Reservation,
    /// The reservation uses an unsupported cell width or address translation.
    #[error("unsupported DTB reservation encoding")]
    UnsupportedReservation,
}

/// Checks a readable header and returns the bounded full-blob size.
///
/// This does not prove the returned byte range is readable or validate its
/// blocks. Firmware callers must check their memory map before forming a slice.
pub fn header_total_size(bytes: &[u8]) -> Result<usize, DtbError> {
    let header = fdt_raw::Header::from_bytes(bytes).map_err(|_| DtbError::Header)?;
    let total = header.totalsize as usize;
    if !(HEADER_BYTES..=MAX_DTB_BYTES).contains(&total)
        || header.version < 17
        || header.last_comp_version > 17
        || header.last_comp_version > header.version
    {
        return Err(DtbError::Header);
    }
    Ok(total)
}

/// Validated boot input borrowing at most 16 MiB and 16 nested node levels.
///
/// This validates binary framing and static reservations.
/// It does not validate every device binding or certify the tree fits hardware.
pub struct ValidatedFdt<'a> {
    bytes: &'a [u8],
}

impl<'a> ValidatedFdt<'a> {
    /// Validates all token/name/property bounds before exposing boot fields.
    /// Bytes after `totalsize` are spare buffer capacity and are never parsed.
    /// Dynamic requests are checked but have no physical range before OS
    /// allocation, so they are excluded from static reservation checks. Translated
    /// reserved-memory mappings are rejected.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, DtbError> {
        Self::parse_with(bytes, |_| Ok(()))
    }

    // Visit static ranges in place before an allocator can reuse them.
    fn parse_with(
        bytes: &'a [u8],
        mut visit: impl FnMut(MemoryReservation) -> Result<(), DtbError>,
    ) -> Result<Self, DtbError> {
        let total = header_total_size(bytes)?;
        let bytes = bytes.get(..total).ok_or(DtbError::BlockRange)?;
        let header = fdt_raw::Header::from_bytes(bytes).map_err(|_| DtbError::Header)?;
        let structure = block_range(header.off_dt_struct, header.size_dt_struct, total, 4)?;
        let strings = block_range(header.off_dt_strings, header.size_dt_strings, total, 1)?;
        if structure.is_empty() || overlap(&structure, &strings) {
            return Err(DtbError::BlockRange);
        }
        let reserve_start = header.off_mem_rsvmap as usize;
        if reserve_start < HEADER_BYTES
            || reserve_start >= total
            || !reserve_start.is_multiple_of(8)
        {
            return Err(DtbError::BlockRange);
        }
        let mut reserve_reader = Bytes::new(&bytes[reserve_start..]).reader();
        loop {
            let address = reserve_reader.read_u64().ok_or(DtbError::Reservation)?;
            let size = reserve_reader.read_u64().ok_or(DtbError::Reservation)?;
            if address == 0 && size == 0 {
                break;
            }
            if size != 0 {
                visit(reservation(address, size, false)?)?;
            }
        }
        let reserve_end = reserve_start + reserve_reader.position();
        if overlap(&(reserve_start..reserve_end), &structure)
            || overlap(&(reserve_start..reserve_end), &strings)
        {
            return Err(DtbError::BlockRange);
        }
        validate_structure(&bytes[structure], &bytes[strings], &mut visit)?;
        Ok(Self { bytes })
    }

    /// Returns exactly the validated blob, excluding spare buffer capacity.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Visits the validated root and `/reserved-memory` reservations.
    ///
    /// Replays the validated blob without allocating. Ranges are in input
    /// order and can overlap. Dynamic requests have no physical range yet.
    pub fn for_each_reservation(
        &self,
        mut visit: impl FnMut(MemoryReservation),
    ) -> Result<(), DtbError> {
        Self::parse_with(self.bytes, |reservation| {
            visit(reservation);
            Ok(())
        })?;
        Ok(())
    }

    /// Returns the validated tree for consumers that need the raw iterator
    /// APIs after the shared framing and reservation checks have completed.
    pub fn as_fdt(&self) -> fdt_raw::Fdt<'a> {
        // `parse_with` constructed this value from the same bounded bytes.
        // The raw parser cannot fail for an already validated structure.
        fdt_raw::Fdt::from_bytes(self.bytes).expect("validated FDT must parse")
    }
}

fn validate_structure(
    structure: &[u8],
    strings: &[u8],
    visit: &mut impl FnMut(MemoryReservation) -> Result<(), DtbError>,
) -> Result<(), DtbError> {
    let mut reader = Bytes::new(structure).reader();
    let mut stack = [NodeState::default(); MAX_DEPTH];
    let mut depth = 0usize;
    let mut seen_root = false;
    let mut seen_reserved_memory = false;
    loop {
        match reader.read_token().map_err(|_| DtbError::Structure)? {
            Token::BeginNode => {
                if depth == MAX_DEPTH || (depth == 0 && seen_root) {
                    return Err(DtbError::Structure);
                }
                let name = read_name(&mut reader)?;
                if (depth == 0 && !name.is_empty())
                    || (depth != 0 && (name.is_empty() || name.contains('/')))
                {
                    return Err(DtbError::Structure);
                }
                let parent = depth.checked_sub(1).map(|index| stack[index]);
                if let Some(index) = depth.checked_sub(1) {
                    stack[index].has_children = true;
                }
                let kind = match (depth, name, parent.map(|parent| parent.kind)) {
                    (1, "reserved-memory", _) => NodeKind::ReservedMemory,
                    (_, _, Some(NodeKind::ReservedMemory)) => NodeKind::Reservation,
                    // Only direct children of /reserved-memory describe RAM.
                    // Nested layouts may use offsets within that reservation.
                    _ => NodeKind::Other,
                };
                let mut node = NodeState {
                    kind,
                    ..NodeState::default()
                };
                if node.kind == NodeKind::ReservedMemory
                    && core::mem::replace(&mut seen_reserved_memory, true)
                {
                    return Err(DtbError::Structure);
                }
                if node.kind == NodeKind::Reservation {
                    let parent = parent.ok_or(DtbError::Structure)?;
                    if !parent.ranges
                        || !parent.address_declared
                        || !parent.size_declared
                        || !matches!(parent.address_cells, 1 | 2)
                        || !matches!(parent.size_cells, 1 | 2)
                    {
                        return Err(DtbError::UnsupportedReservation);
                    }
                    node.address_cells = parent.address_cells;
                    node.size_cells = parent.size_cells;
                }
                stack[depth] = node;
                depth += 1;
                seen_root = true;
            }
            Token::Prop => {
                let index = depth.checked_sub(1).ok_or(DtbError::Structure)?;
                let node = &mut stack[index];
                if node.has_children {
                    return Err(DtbError::Structure);
                }
                let length = reader.read_u32().ok_or(DtbError::Structure)? as usize;
                let name_offset = reader.read_u32().ok_or(DtbError::Structure)? as usize;
                let name = property_name(strings, name_offset)?;
                let value = reader.read_bytes(length).ok_or(DtbError::Structure)?;
                skip_padding(&mut reader, length)?;
                let value = value.as_slice();
                match name {
                    "#address-cells" if node.kind == NodeKind::ReservedMemory => {
                        if node.address_declared {
                            return Err(DtbError::Reservation);
                        }
                        node.address_cells = cell_count(value)?;
                        node.address_declared = true;
                    }
                    "#size-cells" if node.kind == NodeKind::ReservedMemory => {
                        if node.size_declared {
                            return Err(DtbError::Reservation);
                        }
                        node.size_cells = cell_count(value)?;
                        node.size_declared = true;
                    }
                    "ranges" if node.kind == NodeKind::ReservedMemory => {
                        if node.ranges || !value.is_empty() {
                            return Err(DtbError::UnsupportedReservation);
                        }
                        node.ranges = true;
                    }
                    "reg" if node.kind == NodeKind::Reservation => {
                        if node.reg.is_some() {
                            return Err(DtbError::Reservation);
                        }
                        node.reg = Some(value);
                    }
                    "size" if node.kind == NodeKind::Reservation => {
                        if node.requested_size.replace(value).is_some() {
                            return Err(DtbError::Reservation);
                        }
                    }
                    "alignment" if node.kind == NodeKind::Reservation => {
                        if node.alignment.replace(value).is_some() {
                            return Err(DtbError::Reservation);
                        }
                    }
                    "alloc-ranges" if node.kind == NodeKind::Reservation => {
                        if node.allocation_ranges.replace(value).is_some() {
                            return Err(DtbError::Reservation);
                        }
                    }
                    "no-map" if node.kind == NodeKind::Reservation => {
                        if !value.is_empty() || node.no_map || node.reusable {
                            return Err(DtbError::Reservation);
                        }
                        node.no_map = true;
                    }
                    "reusable" if node.kind == NodeKind::Reservation => {
                        if !value.is_empty() || node.reusable || node.no_map {
                            return Err(DtbError::Reservation);
                        }
                        node.reusable = true;
                    }
                    "status" if node.kind == NodeKind::Reservation => {
                        if node.status_declared {
                            return Err(DtbError::Reservation);
                        }
                        let status = cstring(value)?;
                        node.disabled = status != "okay" && status != "ok";
                        node.status_declared = true;
                    }
                    _ => {}
                }
            }
            Token::EndNode => {
                depth = depth.checked_sub(1).ok_or(DtbError::Structure)?;
                let node = stack[depth];
                match node.kind {
                    NodeKind::ReservedMemory
                        if !node.ranges || !node.address_declared || !node.size_declared =>
                    {
                        return Err(DtbError::UnsupportedReservation);
                    }
                    NodeKind::Reservation if !node.disabled => {
                        let Some(reg) = node.reg else {
                            validate_dynamic_request(&node)?;
                            continue;
                        };
                        // DTSpec 3.5.2 gives a static reg precedence over size;
                        // no dynamic constraint is used to place this range.
                        let tuple = (node.address_cells + node.size_cells) * 4;
                        if reg.is_empty() || !reg.len().is_multiple_of(tuple) {
                            return Err(DtbError::Reservation);
                        }
                        for tuple in reg.chunks_exact(tuple) {
                            let (address, size) = tuple.split_at(node.address_cells * 4);
                            let size = cells(size);
                            // Firmware may leave empty static placeholders;
                            // they reserve no memory, even with no-map.
                            if size == 0 {
                                continue;
                            }
                            visit(reservation(cells(address), size, node.no_map)?)?;
                        }
                    }
                    _ => {}
                }
            }
            Token::Nop => {}
            Token::End => {
                if !seen_root || depth != 0 || !reader.remain().is_empty() {
                    return Err(DtbError::Structure);
                }
                break;
            }
            Token::Data(_) => return Err(DtbError::Structure),
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum NodeKind {
    #[default]
    Other,
    ReservedMemory,
    Reservation,
}

#[derive(Clone, Copy)]
struct NodeState<'a> {
    kind: NodeKind,
    address_cells: usize,
    size_cells: usize,
    address_declared: bool,
    size_declared: bool,
    has_children: bool,
    ranges: bool,
    requested_size: Option<&'a [u8]>,
    alignment: Option<&'a [u8]>,
    allocation_ranges: Option<&'a [u8]>,
    no_map: bool,
    reusable: bool,
    disabled: bool,
    status_declared: bool,
    reg: Option<&'a [u8]>,
}
impl Default for NodeState<'_> {
    fn default() -> Self {
        Self {
            kind: NodeKind::Other,
            address_cells: 2,
            size_cells: 1,
            address_declared: false,
            size_declared: false,
            has_children: false,
            ranges: false,
            requested_size: None,
            alignment: None,
            allocation_ranges: None,
            no_map: false,
            reusable: false,
            disabled: false,
            status_declared: false,
            reg: None,
        }
    }
}
fn validate_dynamic_request(node: &NodeState<'_>) -> Result<(), DtbError> {
    nonzero_cells(
        node.requested_size.ok_or(DtbError::Reservation)?,
        node.size_cells,
    )?;
    if let Some(alignment) = node.alignment {
        // DTSpec Table 3.5 encodes alignment using the parent's size cells.
        nonzero_cells(alignment, node.size_cells)?;
    }
    if let Some(ranges) = node.allocation_ranges {
        let tuple = (node.address_cells + node.size_cells) * 4;
        if ranges.is_empty() || !ranges.len().is_multiple_of(tuple) {
            return Err(DtbError::Reservation);
        }
        for range in ranges.chunks_exact(tuple) {
            let (address, size) = range.split_at(node.address_cells * 4);
            let size = nonzero_cells(size, node.size_cells)?;
            if cells(address).checked_add(size).is_none() {
                return Err(DtbError::Reservation);
            }
        }
    }
    // DTSpec 3.5.4 leaves dynamic placement to the OS after ExitBootServices.
    // alloc-ranges are candidate bounds, not already occupied physical memory.
    Ok(())
}
fn nonzero_cells(value: &[u8], count: usize) -> Result<u64, DtbError> {
    if value.len() != count * 4 {
        return Err(DtbError::Reservation);
    }
    let value = cells(value);
    if value == 0 {
        return Err(DtbError::Reservation);
    }
    Ok(value)
}
fn block_range(
    offset: u32,
    length: u32,
    total: usize,
    alignment: usize,
) -> Result<Range<usize>, DtbError> {
    let start = offset as usize;
    let end = start
        .checked_add(length as usize)
        .ok_or(DtbError::BlockRange)?;
    if start < HEADER_BYTES
        || end > total
        || !start.is_multiple_of(alignment)
        || !end.is_multiple_of(alignment)
    {
        return Err(DtbError::BlockRange);
    }
    Ok(start..end)
}
fn overlap(first: &Range<usize>, second: &Range<usize>) -> bool {
    !first.is_empty() && !second.is_empty() && first.start < second.end && second.start < first.end
}
fn reservation(address: u64, size: u64, no_map: bool) -> Result<MemoryReservation, DtbError> {
    if size == 0 || address.checked_add(size).is_none() {
        return Err(DtbError::Reservation);
    }
    Ok(MemoryReservation {
        address,
        size,
        no_map,
    })
}
fn read_name<'a>(reader: &mut Reader<'a>) -> Result<&'a str, DtbError> {
    let remaining = reader.remain();
    let value =
        CStr::from_bytes_until_nul(remaining.as_slice()).map_err(|_| DtbError::Structure)?;
    let length = value.to_bytes_with_nul().len();
    reader.read_bytes(length).ok_or(DtbError::Structure)?;
    skip_padding(reader, length)?;
    value.to_str().map_err(|_| DtbError::Structure)
}
fn skip_padding(reader: &mut Reader<'_>, length: usize) -> Result<(), DtbError> {
    let padding = (4 - length % 4) % 4;
    reader.read_bytes(padding).ok_or(DtbError::Structure)?;
    Ok(())
}
fn property_name(strings: &[u8], offset: usize) -> Result<&str, DtbError> {
    let bytes = strings.get(offset..).ok_or(DtbError::Structure)?;
    let name = CStr::from_bytes_until_nul(bytes)
        .map_err(|_| DtbError::Structure)?
        .to_str()
        .map_err(|_| DtbError::Structure)?;
    if name.is_empty() {
        return Err(DtbError::Structure);
    }
    Ok(name)
}
fn cstring(value: &[u8]) -> Result<&str, DtbError> {
    CStr::from_bytes_with_nul(value)
        .map_err(|_| DtbError::Structure)?
        .to_str()
        .map_err(|_| DtbError::Structure)
}
fn scalar(value: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(value.try_into().ok()?))
}
fn cell_count(value: &[u8]) -> Result<usize, DtbError> {
    scalar(value)
        .filter(|value| matches!(value, 1 | 2))
        .map(|value| value as usize)
        .ok_or(DtbError::UnsupportedReservation)
}
fn cells(value: &[u8]) -> u64 {
    value.as_chunks::<4>().0.iter().fold(0, |result, word| {
        (result << 32) | u64::from(u32::from_be_bytes(*word))
    })
}

// fdt-raw 0.3 path lookup may stop at a nested namesake. Keep the
// traversal index so topology can resume at the exact node we validated.
fn root_cpus<'a>(fdt: &fdt_raw::Fdt<'a>) -> Option<(usize, fdt_raw::Node<'a>)> {
    let mut matches = fdt
        .all_nodes()
        .enumerate()
        .filter(|(_, node)| node.level() == 1 && node.name() == "cpus");
    let cpus = matches.next()?;
    matches.next().is_none().then_some(cpus)
}

/// Visits direct children of the unique root `/cpus` node, if present.
pub fn cpu_children(fdt: fdt_raw::Fdt<'_>) -> impl Iterator<Item = fdt_raw::Node<'_>> {
    root_cpus(&fdt).into_iter().flat_map(move |(index, _)| {
        fdt.all_nodes()
            .skip(index + 1)
            .take_while(|node| node.level() > 1)
            .filter(|node| node.level() == 2)
    })
}

/// Returns the single nonzero frequency from the root's direct `cpus` child.
pub fn riscv_timebase_frequency(fdt: &fdt_raw::Fdt<'_>) -> Option<u64> {
    let (_, cpu) = root_cpus(fdt)?;
    let mut clocks = cpu
        .properties()
        .filter(|prop| prop.name() == "timebase-frequency");
    let clock = clocks.next()?;
    let timebase = match clock.len() {
        4 => clock.as_u32().map(u64::from),
        8 => clock.as_u64(),
        _ => None,
    }
    .filter(|hz| *hz != 0)?;
    if clocks.next().is_some() {
        return None;
    }
    Some(timebase)
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use super::*;

    impl ValidatedFdt<'_> {
        fn reservations(&self) -> Vec<MemoryReservation> {
            let mut ranges = Vec::new();
            self.for_each_reservation(|range| ranges.push(range))
                .unwrap();
            ranges
        }
    }

    struct Tree {
        structure: Vec<u8>,
        strings: Vec<u8>,
    }
    impl Tree {
        fn word(&mut self, word: u32) {
            self.structure.extend_from_slice(&word.to_be_bytes());
        }
        fn begin(&mut self, name: &str) {
            self.word(1);
            self.structure.extend_from_slice(name.as_bytes());
            self.structure.push(0);
            while !self.structure.len().is_multiple_of(4) {
                self.structure.push(0);
            }
        }
        fn property(&mut self, name: &str, value: &[u8]) {
            let offset = self.strings.len();
            self.strings.extend_from_slice(name.as_bytes());
            self.strings.push(0);
            self.word(3);
            self.word(value.len() as u32);
            self.word(offset as u32);
            self.structure.extend_from_slice(value);
            while !self.structure.len().is_multiple_of(4) {
                self.structure.push(0);
            }
        }
        fn finish(self) -> Vec<u8> {
            let structure = 72;
            let strings = structure + self.structure.len();
            let total = strings + self.strings.len();
            let mut bytes = vec![0; structure];
            for (index, word) in [
                fdt_raw::FDT_MAGIC,
                total as u32,
                structure as u32,
                strings as u32,
                40,
                17,
                16,
                0,
                self.strings.len() as u32,
                self.structure.len() as u32,
            ]
            .into_iter()
            .enumerate()
            {
                bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
            }
            bytes[40..48].copy_from_slice(&0x9000_0000u64.to_be_bytes());
            bytes[48..56].copy_from_slice(&0x1000u64.to_be_bytes());
            bytes.extend_from_slice(&self.structure);
            bytes.extend_from_slice(&self.strings);
            bytes
        }
    }
    fn tree(address_cells: u32, size_cells: u32, reservation: &str) -> Vec<u8> {
        tree_with_reservation_properties(address_cells, size_cells, reservation, &[])
    }
    fn tree_with_reservation_properties(
        address_cells: u32,
        size_cells: u32,
        reservation: &str,
        properties: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let mut reg = Vec::new();
        if address_cells == 2 {
            reg.extend_from_slice(&0u32.to_be_bytes());
        }
        reg.extend_from_slice(&0x9100_0000u32.to_be_bytes());
        if size_cells == 2 {
            reg.extend_from_slice(&0u32.to_be_bytes());
        }
        reg.extend_from_slice(&0x2000u32.to_be_bytes());
        let mut all = vec![(reservation, reg.as_slice())];
        all.extend_from_slice(properties);
        reservation_tree(address_cells, size_cells, "buffer@91000000", &all)
    }
    fn reservation_node(
        address_cells: u32,
        size_cells: u32,
        name: &str,
        properties: &[(&str, &[u8])],
    ) -> Tree {
        let mut tree = Tree {
            structure: vec![],
            strings: vec![],
        };
        tree.begin("");
        tree.property("#address-cells", &2u32.to_be_bytes());
        tree.property("#size-cells", &2u32.to_be_bytes());
        tree.begin("reserved-memory");
        tree.property("#address-cells", &address_cells.to_be_bytes());
        tree.property("#size-cells", &size_cells.to_be_bytes());
        tree.property("ranges", &[]);
        tree.begin(name);
        for (name, value) in properties {
            tree.property(name, value);
        }
        tree
    }

    fn reservation_tree(
        address_cells: u32,
        size_cells: u32,
        name: &str,
        properties: &[(&str, &[u8])],
    ) -> Vec<u8> {
        finish_reservation(reservation_node(
            address_cells,
            size_cells,
            name,
            properties,
        ))
    }

    fn finish_reservation(mut tree: Tree) -> Vec<u8> {
        tree.word(2);
        tree.word(2);
        tree.word(2);
        tree.word(9);
        tree.finish()
    }

    #[test]
    fn validates_blob_bounds_before_use() {
        let valid = tree(2, 1, "reg");
        let parsed = ValidatedFdt::parse(&valid).unwrap();
        assert_eq!(parsed.as_bytes().len(), valid.len());
        let mut capacity = valid.clone();
        capacity.extend_from_slice(&[0xff; 64]);
        assert_eq!(ValidatedFdt::parse(&capacity).unwrap().as_bytes(), valid);
        let mut malformed = valid.clone();
        let header = fdt_raw::Header::from_bytes(&valid).unwrap();
        let end = header.off_dt_struct as usize + header.size_dt_struct as usize;
        malformed[end - 4..end].copy_from_slice(&0xdeadbeefu32.to_be_bytes());
        assert!(fdt_raw::Fdt::from_bytes(&malformed).is_ok());
        assert!(
            ValidatedFdt::parse(&malformed).is_err(),
            "header-only validation accepted an invalid end token"
        );
        for (offset, word) in [
            (4, (MAX_DTB_BYTES + 1) as u32),
            (8, u32::MAX),
            (12, header.off_dt_struct),
            (16, 41),
            (36, header.size_dt_struct - 4),
        ] {
            let mut malformed = valid.clone();
            malformed[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
            assert!(
                ValidatedFdt::parse(&malformed).is_err(),
                "header field at {offset}"
            );
        }
        for size in [0, 39, valid.len() - 1] {
            assert!(ValidatedFdt::parse(&valid[..size]).is_err());
        }
        // Change a referenced property name offset without changing any block
        // size: a header-only parser cannot notice the unsafe string lookup.
        let mut malformed = valid.clone();
        let property_name_offset = header.off_dt_struct as usize + 8 + 8;
        malformed[property_name_offset..property_name_offset + 4]
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(ValidatedFdt::parse(&malformed).is_err());

        let mut unterminated = valid.clone();
        unterminated[56..72].fill(0xff);
        assert!(ValidatedFdt::parse(&unterminated).is_err());
        let mut overflowing = valid.clone();
        overflowing[40..48].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(ValidatedFdt::parse(&overflowing).is_err());
        let mut oversized_property = valid.clone();
        let length = header.off_dt_struct as usize + 8 + 4;
        oversized_property[length..length + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(ValidatedFdt::parse(&oversized_property).is_err());
        let mut deep = Tree {
            structure: vec![],
            strings: vec![],
        };
        deep.begin("");
        for _ in 0..MAX_DEPTH {
            deep.begin("level");
        }
        for _ in 0..=MAX_DEPTH {
            deep.word(2);
        }
        deep.word(9);
        assert!(matches!(
            ValidatedFdt::parse(&deep.finish()),
            Err(DtbError::Structure)
        ));
    }

    #[test]
    fn static_ranges_preserve_cell_widths_and_mapping_constraints() {
        let valid = tree(2, 1, "reg");
        let parsed = ValidatedFdt::parse(&valid).unwrap();
        assert_eq!(
            parsed.reservations(),
            [
                MemoryReservation {
                    address: 0x9000_0000,
                    size: 0x1000,
                    no_map: false,
                },
                MemoryReservation {
                    address: 0x9100_0000,
                    size: 0x2000,
                    no_map: false,
                },
            ]
        );
        // Empty static tuples reserve no bytes, including no-map placeholders.
        // Keep checking nonempty tuples in the same property against the map.
        let reg = [
            0u32,
            0x9200_0000,
            0,
            0,
            0x9100_0000,
            0x2000,
            0,
            0x9300_0000,
            0,
        ]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
        let placeholders =
            reservation_tree(2, 1, "buffer@92000000", &[("reg", &reg), ("no-map", &[])]);
        let placeholders = ValidatedFdt::parse(&placeholders).unwrap();
        let no_map = tree_with_reservation_properties(2, 1, "reg", &[("no-map", &[])]);
        assert_eq!(
            placeholders.reservations(),
            ValidatedFdt::parse(&no_map).unwrap().reservations()
        );
        // An NVMEM cell offset is relative to the reserved region, not RAM.
        let mut nvmem = reservation_node(
            2,
            1,
            "nvmem@91000000",
            &[
                ("compatible", b"nvmem-rmem\0"),
                ("reg", &[0, 0, 0, 0, 0x91, 0, 0, 0, 0, 0, 0x20, 0]),
            ],
        );
        nvmem.begin("nvmem-layout");
        nvmem.property("compatible", b"fixed-layout\0");
        nvmem.property("#address-cells", &1u32.to_be_bytes());
        nvmem.property("#size-cells", &1u32.to_be_bytes());
        nvmem.begin("serial@10");
        nvmem.property("reg", &[0, 0, 0, 0x10, 0, 0, 0, 8]);
        nvmem.word(2);
        nvmem.word(2);
        assert_eq!(
            ValidatedFdt::parse(&finish_reservation(nvmem))
                .unwrap()
                .reservations(),
            parsed.reservations()
        );
        // Empty memreserve entries must not hide later nonempty reservations.
        let mut empty_reservation = valid.clone();
        empty_reservation.splice(
            40..40,
            u64::MAX.to_be_bytes().into_iter().chain(0u64.to_be_bytes()),
        );
        for offset in [4, 8, 12] {
            let value = u32::from_be_bytes(valid[offset..offset + 4].try_into().unwrap());
            empty_reservation[offset..offset + 4].copy_from_slice(&(value + 16).to_be_bytes());
        }
        assert_eq!(
            ValidatedFdt::parse(&empty_reservation)
                .unwrap()
                .reservations(),
            parsed.reservations()
        );
        for (address_cells, size_cells) in [(1, 1), (2, 2)] {
            let alternative = tree(address_cells, size_cells, "reg");
            assert_eq!(
                ValidatedFdt::parse(&alternative).unwrap().reservations(),
                parsed.reservations()
            );
        }
        for (address_cells, size_cells) in [(3, 1), (1, 0)] {
            assert!(ValidatedFdt::parse(&tree(address_cells, size_cells, "reg")).is_err());
        }
        let invalid_attributes: &[(&str, &[(&str, &[u8])])] = &[
            ("nonempty no-map", &[("no-map", &[1])]),
            ("duplicate no-map", &[("no-map", &[]), ("no-map", &[])]),
            ("nonempty reusable", &[("reusable", &[1])]),
            (
                "duplicate reusable",
                &[("reusable", &[]), ("reusable", &[])],
            ),
            (
                "no-map with reusable",
                &[("no-map", &[]), ("reusable", &[])],
            ),
            (
                "reusable with no-map",
                &[("reusable", &[]), ("no-map", &[])],
            ),
        ];
        let accepted: Vec<_> = invalid_attributes
            .iter()
            .filter_map(|(name, properties)| {
                ValidatedFdt::parse(&tree_with_reservation_properties(2, 1, "reg", properties))
                    .is_ok()
                    .then_some(*name)
            })
            .collect();
        assert!(
            accepted.is_empty(),
            "invalid reservation attributes accepted: {accepted:?}"
        );
        let no_map = tree_with_reservation_properties(2, 1, "reg", &[("no-map", &[])]);
        let no_map_tree = ValidatedFdt::parse(&no_map).unwrap();
        assert_eq!(
            no_map_tree.reservations(),
            [
                MemoryReservation {
                    address: 0x9000_0000,
                    size: 0x1000,
                    no_map: false,
                },
                MemoryReservation {
                    address: 0x9100_0000,
                    size: 0x2000,
                    no_map: true,
                },
            ]
        );
        let reusable = tree_with_reservation_properties(2, 1, "reg", &[("reusable", &[])]);
        assert_eq!(
            ValidatedFdt::parse(&reusable).unwrap().reservations(),
            parsed.reservations()
        );
    }

    #[test]
    fn dynamic_requests_are_validated_without_reserving_physical_memory() {
        let valid = tree(2, 1, "reg");
        let parsed = ValidatedFdt::parse(&valid).unwrap();
        // A request for OS allocation has no physical reservation before EBS.
        // Use an arbitrary node name: this rule is not specific to Linux CMA.
        let requested_size = 0x2000_0000u64.to_be_bytes();
        let alignment = 0x20_0000u64.to_be_bytes();
        let allocation_ranges = [
            1u32.to_be_bytes(),
            0x4000_0000u32.to_be_bytes(),
            0u32.to_be_bytes(),
            0x2000_0000u32.to_be_bytes(),
            2u32.to_be_bytes(),
            0u32.to_be_bytes(),
            0u32.to_be_bytes(),
            0x4000_0000u32.to_be_bytes(),
        ]
        .concat();
        let dynamic_properties: &[(&str, &[u8])] = &[
            ("size", &requested_size),
            ("alignment", &alignment),
            ("alloc-ranges", &allocation_ranges),
            ("reusable", &[]),
        ];
        let dynamic = reservation_tree(2, 2, "dma-pool", dynamic_properties);
        let dynamic_tree = ValidatedFdt::parse(&dynamic)
            .expect("valid dynamic request must not reserve physical memory");
        assert_eq!(dynamic_tree.reservations(), &parsed.reservations()[..1]);
        let without_alignment = [&dynamic_properties[..1], &dynamic_properties[2..]].concat();
        for properties in [&dynamic_properties[..1], &without_alignment] {
            let optional_constraints = reservation_tree(2, 2, "pool", properties);
            assert_eq!(
                ValidatedFdt::parse(&optional_constraints)
                    .unwrap()
                    .reservations(),
                dynamic_tree.reservations()
            );
        }
        for (address_cells, size_cells) in [(1, 1), (1, 2), (2, 1)] {
            let size = &requested_size[8 - size_cells as usize * 4..];
            let boundary = &alignment[8 - size_cells as usize * 4..];
            let range = [
                0x4000_0000u64.to_be_bytes()[8 - address_cells as usize * 4..].to_vec(),
                0x4000_0000u64.to_be_bytes()[8 - size_cells as usize * 4..].to_vec(),
            ]
            .concat();
            let alternate = reservation_tree(
                address_cells,
                size_cells,
                "pool",
                &[
                    ("size", size),
                    ("alignment", boundary),
                    ("alloc-ranges", &range),
                ],
            );
            assert_eq!(
                ValidatedFdt::parse(&alternate).unwrap().reservations(),
                dynamic_tree.reservations()
            );
        }
        let static_with_request = tree_with_reservation_properties(
            2,
            1,
            "reg",
            &[("size", &[]), ("alignment", &[]), ("alloc-ranges", &[])],
        );
        assert_eq!(
            ValidatedFdt::parse(&static_with_request)
                .unwrap()
                .reservations(),
            parsed.reservations()
        );
        let invalid_dynamic: &[(&str, &[(&str, &[u8])])] = &[
            ("missing size", &[]),
            ("short size", &[("size", &[1])]),
            ("zero size", &[("size", &[0; 8])]),
            ("short alignment", &[("alignment", &[1])]),
            ("zero alignment", &[("alignment", &[0; 8])]),
            ("empty ranges", &[("alloc-ranges", &[])]),
            ("short ranges", &[("alloc-ranges", &[1])]),
            ("zero range size", &[("alloc-ranges", &[0; 16])]),
            ("overflowing range", &[("alloc-ranges", &[0xff; 16])]),
            ("duplicate size", &[("size", &requested_size)]),
            (
                "duplicate alignment",
                &[("alignment", &alignment), ("alignment", &alignment)],
            ),
            (
                "duplicate ranges",
                &[
                    ("alloc-ranges", &allocation_ranges),
                    ("alloc-ranges", &allocation_ranges),
                ],
            ),
            ("bad reg cannot fall back to size", &[("reg", &[1])]),
        ];
        for (name, properties) in invalid_dynamic {
            let mut all = vec![("size", requested_size.as_slice())];
            if matches!(*name, "missing size" | "short size" | "zero size") {
                all.clear();
            }
            all.extend_from_slice(properties);
            assert!(
                ValidatedFdt::parse(&reservation_tree(2, 2, "pool", &all)).is_err(),
                "invalid dynamic request accepted: {name}"
            );
        }
    }
}
