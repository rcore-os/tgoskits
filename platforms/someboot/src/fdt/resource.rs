pub(super) fn find_enabled_node<'a, T>(
    fdt: &fdt_raw::Fdt<'a>,
    mut select: impl FnMut(&fdt_raw::Node<'a>, &[Bus<'a>]) -> Option<T>,
) -> Option<T> {
    let mut buses = heapless::Vec::<Bus<'a>, 16>::new();
    for node in fdt.all_nodes() {
        let depth = node.level();
        buses.truncate(depth);
        if buses.len() != depth
            || node
                .find_property("status")
                .is_some_and(|p| !matches!(p.as_str(), Some("ok" | "okay")))
        {
            continue;
        }
        if let Some(value) = select(&node, &buses) {
            return Some(value);
        }
        let parent_cells = buses.last().map_or(0, |parent| parent.address_cells);
        let _ = buses.push(Bus {
            #[cfg(any(not(any(target_arch = "riscv32", target_arch = "riscv64")), test))]
            name: node.name(),
            ranges: node.find_property("ranges").map(|p| p.data()),
            address_cells: node.address_cells,
            size_cells: node.size_cells,
            parent_cells,
        });
    }
    None
}

pub(super) struct Bus<'a> {
    #[cfg(any(not(any(target_arch = "riscv32", target_arch = "riscv64")), test))]
    pub(super) name: &'a str,
    ranges: Option<fdt_raw::data::Bytes<'a>>,
    address_cells: u8,
    pub(super) size_cells: u8,
    parent_cells: u8,
}

impl Bus<'_> {
    fn translate(&self, address: u64, length: u64) -> Option<u64> {
        let ranges = self.ranges.as_ref()?;
        if ranges.is_empty() {
            return Some(address);
        }
        if ![self.address_cells, self.size_cells, self.parent_cells]
            .into_iter()
            .all(|n| (1..=2).contains(&n))
        {
            return None;
        }
        let tuple_len = 4 * usize::from(self.address_cells + self.parent_cells + self.size_cells);
        if !ranges.len().is_multiple_of(tuple_len) {
            return None;
        }
        let mut reader = ranges.reader();
        while !reader.remain().is_empty() {
            let child = reader.read_cells(self.address_cells.into())?;
            let parent = reader.read_cells(self.parent_cells.into())?;
            let size = reader.read_cells(self.size_cells.into())?;
            if let Some(offset) = address.checked_sub(child)
                && offset.checked_add(length)? <= size
            {
                return parent.checked_add(offset);
            }
        }
        None
    }
}

/// Translates one full resource span through all ancestors below the root.
pub(super) fn translate_resource(buses: &[Bus<'_>], mut address: u64, len: usize) -> Option<u64> {
    address.checked_add(len as u64)?;
    for bus in buses.iter().skip(1).rev() {
        address = bus.translate(address, len as u64)?;
        address.checked_add(len as u64)?;
    }
    Some(address)
}
