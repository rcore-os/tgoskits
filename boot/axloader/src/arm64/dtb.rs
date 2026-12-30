//! Live and target FDT validation, merging, encoding, and post-encode checks.

mod parse;

use alloc::{string::String, vec::Vec};

use axloader::arm64_image::{self, MAX_DTB_SIZE, MAX_SOURCE_DTB_SIZE};
use fdt_edit::{Fdt as EditableFdt, MemoryReservation, Node, Property};
use fdt_raw::Fdt as RawFdt;
use httpboot_protocol::DeviceOperationError;
use someboot::mem::NoMapRegions;

use self::parse::{
    CellWidths, ReservedMemoryChild, ReservedMemoryTable, collect_memory_ranges,
    collect_memreserve_entries, collect_reserved_memory_table, find_top_level_node,
    node_is_enabled, read_root_cells, read_root_compatibles, reserved_memory_specs_match,
    unique_cstr_property, unique_string_list_property, validate_target_tree,
};
use super::{prepare_error, prepare_image_error};

/// Validated live firmware FDT together with metadata reused across placement,
/// merging, and post-encode verification.
pub(super) struct SourceFdt<'a> {
    bytes: &'a [u8],
    phys: u64,
    root_cells: CellWidths,
    memreserve: Vec<(u64, u64)>,
    reserved_memory: Option<ReservedMemoryTable>,
}

/// Validated explicit target DTB together with metadata reused across
/// placement, merging, and post-encode verification.
pub(super) struct ValidatedTargetFdt<'a> {
    bytes: &'a [u8],
    root_cells: CellWidths,
    memreserve: Vec<(u64, u64)>,
    reserved_memory: Option<ReservedMemoryTable>,
}

impl SourceFdt<'_> {
    pub(super) fn root_address_cells(&self) -> u8 {
        self.root_cells.address
    }
}

impl ValidatedTargetFdt<'_> {
    pub(super) fn root_address_cells(&self) -> u8 {
        self.root_cells.address
    }
}

/// Reads and validates the platform's live firmware DTB.
pub(super) fn read_live_fdt() -> Result<SourceFdt<'static>, DeviceOperationError> {
    let phys = someboot::fdt_addr_phys()
        .ok_or_else(|| prepare_error("platform FDT physical address is unavailable"))?
        as u64;
    let bytes = someboot::fdt_bytes()
        .ok_or_else(|| prepare_error("platform FDT is unavailable or invalid"))?;
    if bytes.len() > MAX_SOURCE_DTB_SIZE {
        return Err(prepare_error("platform FDT size is out of bounds"));
    }
    // Reuse someboot's full framing, block-overlap, memreserve, token, string,
    // and `/reserved-memory` validation rather than parsing raw bytes here.
    NoMapRegions::from_fdt(bytes)
        .map_err(|_| prepare_error("platform FDT failed structural validation"))?;
    let raw = RawFdt::from_bytes(bytes)
        .map_err(|_| prepare_error("platform FDT failed structural parsing"))?;
    let root_cells = read_root_cells(&raw, false)?;
    let memreserve = collect_memreserve_entries(&raw)?;
    let reserved_memory = collect_reserved_memory_table(&raw)?;
    Ok(SourceFdt {
        bytes,
        phys,
        root_cells,
        memreserve,
        reserved_memory,
    })
}

/// Validates an explicit target DTB and checks board compatibility with the
/// live firmware FDT.
pub(super) fn read_target_fdt<'a>(
    target_dtb: &'a [u8],
    source_fdt: &SourceFdt<'_>,
) -> Result<ValidatedTargetFdt<'a>, DeviceOperationError> {
    if target_dtb.is_empty() || target_dtb.len() > MAX_DTB_SIZE {
        return Err(prepare_error("target DTB size is out of bounds"));
    }
    NoMapRegions::from_fdt(target_dtb)
        .map_err(|_| prepare_error("target DTB failed structural validation"))?;
    let target_raw = RawFdt::from_bytes(target_dtb)
        .map_err(|_| prepare_error("target DTB failed structural parsing"))?;
    if target_raw.header().totalsize as usize != target_dtb.len() {
        return Err(prepare_error(
            "target DTB buffer length does not match header totalsize",
        ));
    }

    // Require explicit root cell widths and reject duplicate names/critical
    // properties before `fdt-edit` builds its deduplicated arena.
    let root_cells = read_root_cells(&target_raw, true)?;
    validate_target_tree(&target_raw)?;

    let source_raw = RawFdt::from_bytes(source_fdt.bytes)
        .map_err(|_| prepare_error("platform FDT failed re-parsing"))?;
    let live_compat = read_root_compatibles(&source_raw)?;
    let target_compat = read_root_compatibles(&target_raw)?;
    arm64_image::check_board_compatible(&live_compat, &target_compat)
        .map_err(|_| prepare_error("target DTB is incompatible with the live board"))?;

    let memreserve = collect_memreserve_entries(&target_raw)?;
    let reserved_memory = collect_reserved_memory_table(&target_raw)?;
    Ok(ValidatedTargetFdt {
        bytes: target_dtb,
        root_cells,
        memreserve,
        reserved_memory,
    })
}

/// Collects the live source DTB span and all enabled reservations that
/// prepared handoff buffers must not overlap.
pub(super) fn collect_forbidden_ranges(
    source_fdt: &SourceFdt<'_>,
    target_fdt: Option<&ValidatedTargetFdt<'_>>,
) -> Result<Vec<(u64, u64)>, DeviceOperationError> {
    let source_len = source_fdt.bytes.len() as u64;
    source_fdt
        .phys
        .checked_add(source_len)
        .ok_or_else(|| prepare_error("live source DTB range overflows"))?;

    let target_memreserve_len = target_fdt.map_or(0, |item| item.memreserve.len());
    let mut ranges = Vec::with_capacity(1 + source_fdt.memreserve.len() + target_memreserve_len);
    ranges.push((source_fdt.phys, source_len));
    ranges.extend_from_slice(&source_fdt.memreserve);
    if let Some(table) = source_fdt.reserved_memory.as_ref() {
        table.extend_enabled_reg_ranges(&mut ranges);
    }
    if let Some(target) = target_fdt {
        ranges.extend_from_slice(&target.memreserve);
        if let Some(table) = target.reserved_memory.as_ref() {
            table.extend_enabled_reg_ranges(&mut ranges);
        }
    }
    Ok(ranges)
}

/// Builds, encodes, and re-validates the handoff DTB from the live FDT and an
/// optional static target DTB.
pub(super) fn build_target_dtb(
    source_fdt: &SourceFdt<'_>,
    target_fdt: Option<&ValidatedTargetFdt<'_>>,
    cmdline: Option<&str>,
    initrd: Option<(u64, u64)>,
) -> Result<Vec<u8>, DeviceOperationError> {
    let (mut tree, output_root_cells, source_for_chosen) = match target_fdt {
        None => {
            let tree = EditableFdt::from_bytes(source_fdt.bytes)
                .map_err(|_| prepare_error("failed to clone live FDT"))?;
            (tree, source_fdt.root_cells, None)
        }
        Some(target) => {
            let source_raw = RawFdt::from_bytes(source_fdt.bytes)
                .map_err(|_| prepare_error("source DTB failed re-validation"))?;
            let target_raw = RawFdt::from_bytes(target.bytes)
                .map_err(|_| prepare_error("target DTB failed re-validation"))?;
            let mut tree = EditableFdt::from_bytes(target.bytes)
                .map_err(|_| prepare_error("failed to clone target FDT"))?;
            tree.boot_cpuid_phys = source_raw.header().boot_cpuid_phys;
            merge_memreserves(&mut tree, &source_fdt.memreserve, &target.memreserve)?;
            merge_memory_nodes(
                &mut tree,
                &source_raw,
                source_fdt.root_cells,
                target.root_cells,
            )?;
            merge_reserved_memory(
                &mut tree,
                source_fdt.reserved_memory.as_ref(),
                target.reserved_memory.as_ref(),
            )?;
            merge_psci_node(&mut tree, &source_raw, &target_raw)?;
            (tree, target.root_cells, Some(source_raw))
        }
    };

    rewrite_chosen(
        &mut tree,
        source_for_chosen.as_ref(),
        cmdline,
        initrd,
        output_root_cells.address,
    )?;

    let encoded = tree.encode();
    let bytes = encoded.as_ref();
    if bytes.len() > MAX_DTB_SIZE {
        return Err(prepare_error("encoded target DTB exceeds size limit"));
    }
    NoMapRegions::from_fdt(bytes)
        .map_err(|_| prepare_error("encoded target DTB failed structural validation"))?;
    let parsed = RawFdt::from_bytes(bytes)
        .map_err(|_| prepare_error("encoded target DTB failed validation"))?;

    verify_encoded_dtb(&parsed, source_fdt, target_fdt)?;
    Ok(bytes.to_vec())
}

fn merge_memreserves(
    tree: &mut EditableFdt,
    source_entries: &[(u64, u64)],
    target_entries: &[(u64, u64)],
) -> Result<(), DeviceOperationError> {
    let merged = arm64_image::merge_memreserve_entries(target_entries, source_entries)
        .map_err(prepare_image_error)?;
    tree.memory_reservations = merged
        .into_iter()
        .map(|(address, size)| MemoryReservation { address, size })
        .collect();
    Ok(())
}

fn merge_memory_nodes(
    tree: &mut EditableFdt,
    source_raw: &RawFdt<'_>,
    live_cells: CellWidths,
    target_cells: CellWidths,
) -> Result<(), DeviceOperationError> {
    let live_ranges = collect_memory_ranges(source_raw, live_cells)?;
    if live_ranges.is_empty() {
        return Err(prepare_error("live FDT contains no usable memory ranges"));
    }
    let encoded_reg =
        arm64_image::encode_reg_tuples(&live_ranges, target_cells.address, target_cells.size)
            .map_err(|_| {
                prepare_error("live memory ranges cannot be represented in target DTB root cells")
            })?;

    let root_id = tree.root_id();
    let existing_names: Vec<String> = tree
        .node(root_id)
        .ok_or_else(|| prepare_error("cloned target FDT root node is missing"))?
        .children()
        .iter()
        .filter_map(|&child_id| {
            let child = tree.node(child_id)?;
            let is_mem = child.device_type() == Some("memory")
                || child.name() == "memory"
                || child.name().starts_with("memory@");
            is_mem.then(|| String::from(child.name()))
        })
        .collect();

    if let Some((primary_name, extra_names)) = existing_names.split_first() {
        for extra in extra_names {
            let has_phandle = tree
                .get_by_path_id(&alloc::format!("/{extra}"))
                .and_then(|id| tree.node(id))
                .is_some_and(|node| {
                    node.properties()
                        .iter()
                        .any(|prop| arm64_image::is_phandle_property(prop.name()))
                });
            if has_phandle {
                return Err(prepare_error(
                    "target DTB has multiple memory nodes with phandle references",
                ));
            }
            tree.remove_node(root_id, extra);
        }
        let primary_id = tree
            .get_by_path_id(&alloc::format!("/{primary_name}"))
            .ok_or_else(|| prepare_error("target DTB primary memory node is missing"))?;
        let node = tree
            .node_mut(primary_id)
            .ok_or_else(|| prepare_error("target DTB primary memory node is missing"))?;
        node.set_property(Property::new("device_type", b"memory\0".to_vec()));
        node.set_property(Property::new("reg", encoded_reg));
        node.remove_property("status");
    } else {
        let mut node = Node::new("memory");
        node.set_property(Property::new("device_type", b"memory\0".to_vec()));
        node.set_property(Property::new("reg", encoded_reg));
        tree.add_node(root_id, node);
    }
    Ok(())
}

fn merge_reserved_memory(
    tree: &mut EditableFdt,
    source_table: Option<&ReservedMemoryTable>,
    target_table: Option<&ReservedMemoryTable>,
) -> Result<(), DeviceOperationError> {
    let Some(live_table) = source_table else {
        return Ok(());
    };
    let active_live: Vec<&ReservedMemoryChild> = live_table
        .children
        .iter()
        // Empty firmware placeholders (e.g. an unused DRM logo) own no
        // memory. Importing their node without a reg would be invalid.
        .filter(|child| child.enabled && (child.reg_ranges.is_some() || child.size_val.is_some()))
        .collect();
    if active_live.is_empty() {
        return Ok(());
    }

    let (res_mem_id, target_cells, target_children) = match target_table {
        Some(table) => {
            let id = tree
                .get_by_path_id("/reserved-memory")
                .ok_or_else(|| prepare_error("target DTB /reserved-memory node is missing"))?;
            (id, table.cells, table.children.as_slice())
        }
        None => {
            let mut res_mem = Node::new("reserved-memory");
            res_mem.set_property(Property::new(
                "#address-cells",
                u32::from(live_table.cells.address).to_be_bytes().to_vec(),
            ));
            res_mem.set_property(Property::new(
                "#size-cells",
                u32::from(live_table.cells.size).to_be_bytes().to_vec(),
            ));
            res_mem.set_property(Property::new("ranges", Vec::new()));
            let id = tree.add_node(tree.root_id(), res_mem);
            (id, live_table.cells, &[][..])
        }
    };

    for live_child in active_live {
        if let Some(live_regs) = live_child.reg_ranges.as_deref() {
            arm64_image::encode_reg_tuples(live_regs, target_cells.address, target_cells.size)
                .map_err(|_| {
                    prepare_error(
                        "live /reserved-memory range cannot fit in target /reserved-memory cells",
                    )
                })?;
            for target_child in target_children.iter().filter(|child| child.enabled) {
                if let Some(target_regs) = target_child.reg_ranges.as_deref() {
                    arm64_image::check_reserved_memory_conflict(
                        live_regs,
                        live_child.no_map,
                        target_regs,
                        target_child.no_map,
                    )
                    .map_err(|_| {
                        prepare_error("live and target /reserved-memory disagree on no-map")
                    })?;
                }
            }
        }

        if let Some(existing) = target_children
            .iter()
            .find(|child| child.name == live_child.name)
        {
            if !existing.enabled {
                return Err(prepare_error(alloc::format!(
                    "target DTB disables live /reserved-memory node '{}'",
                    live_child.name
                )));
            }
            // A static reg of all zero-length ranges is a placeholder that
            // firmware fills at boot. Keep the target phandle and update only
            // its address; never replace an actual target allocation.
            if existing.reg_ranges.is_none()
                && existing.size_val.is_none()
                && existing.no_map == live_child.no_map
                && existing.reusable == live_child.reusable
                && let Some(ranges) = &live_child.reg_ranges
            {
                let path = alloc::format!("/reserved-memory/{}", existing.name);
                let node = tree
                    .get_by_path_id(&path)
                    .and_then(|id| tree.node_mut(id))
                    .ok_or_else(|| prepare_error("target reservation placeholder missing"))?;
                let reg =
                    arm64_image::encode_reg_tuples(ranges, target_cells.address, target_cells.size)
                        .map_err(prepare_image_error)?;
                node.set_property(Property::new("reg", reg));
                continue;
            }
            if !reserved_memory_specs_match(live_child, existing) {
                return Err(prepare_error(alloc::format!(
                    "live and target /reserved-memory node '{}' conflict",
                    live_child.name
                )));
            }
            continue;
        }

        let node = build_reserved_memory_child_node(live_child, live_table.cells, target_cells)?;
        tree.add_node(res_mem_id, node);
    }
    Ok(())
}

fn build_reserved_memory_child_node(
    spec: &ReservedMemoryChild,
    live_cells: CellWidths,
    target_cells: CellWidths,
) -> Result<Node, DeviceOperationError> {
    let mut node = Node::new(&spec.name);
    for (name, data) in &spec.properties {
        if arm64_image::is_phandle_property(name) {
            continue;
        }
        let encoded = if name == "reg" {
            let Some(regs) = spec.reg_ranges.as_deref() else {
                continue;
            };
            arm64_image::encode_reg_tuples(regs, target_cells.address, target_cells.size).map_err(
                |_| {
                    prepare_error(
                        "live /reserved-memory reg cannot fit in target /reserved-memory cells",
                    )
                },
            )?
        } else if name == "size" || name == "alignment" {
            let value =
                arm64_image::decode_cells_be(data, live_cells.size).map_err(prepare_image_error)?;
            arm64_image::encode_cells_be(value, target_cells.size).map_err(|_| {
                prepare_error(
                    "live /reserved-memory size/alignment cannot fit in target #size-cells",
                )
            })?
        } else if name == "alloc-ranges" {
            let tuples = arm64_image::decode_reg_tuples(data, live_cells.address, live_cells.size)
                .map_err(prepare_image_error)?;
            arm64_image::encode_reg_tuples(&tuples, target_cells.address, target_cells.size)
                .map_err(|_| {
                    prepare_error("live /reserved-memory alloc-ranges cannot fit in target cells")
                })?
        } else {
            data.clone()
        };
        node.set_property(Property::new(name, encoded));
    }
    Ok(node)
}

fn merge_psci_node(
    tree: &mut EditableFdt,
    source_raw: &RawFdt<'_>,
    target_raw: &RawFdt<'_>,
) -> Result<(), DeviceOperationError> {
    let Some(live_psci) = find_top_level_node(source_raw, "psci") else {
        return Ok(());
    };
    if !node_is_enabled(&live_psci)? {
        return Ok(());
    }
    let Some(target_psci) = find_top_level_node(target_raw, "psci") else {
        let mut node = Node::new("psci");
        for prop in live_psci.properties() {
            if !arm64_image::is_phandle_property(prop.name()) {
                node.set_property(Property::new(prop.name(), prop.data().as_slice().to_vec()));
            }
        }
        tree.add_node(tree.root_id(), node);
        return Ok(());
    };
    if !node_is_enabled(&target_psci)? {
        return Err(prepare_error("target DTB disables live /psci node"));
    }
    let live_method = unique_cstr_property(&live_psci, "method")?;
    let target_method = unique_cstr_property(&target_psci, "method")?;
    if live_method != target_method {
        return Err(prepare_error("target DTB /psci method conflicts with live"));
    }
    let live_compat = unique_string_list_property(&live_psci, "compatible")?;
    let target_compat = unique_string_list_property(&target_psci, "compatible")?;
    if !live_compat
        .iter()
        .any(|entry| target_compat.contains(entry))
    {
        return Err(prepare_error(
            "target DTB /psci compatible conflicts with live",
        ));
    }
    Ok(())
}

fn rewrite_chosen(
    tree: &mut EditableFdt,
    live_for_defaults: Option<&RawFdt<'_>>,
    cmdline: Option<&str>,
    initrd: Option<(u64, u64)>,
    root_addr_cells: u8,
) -> Result<(), DeviceOperationError> {
    let chosen_id = tree
        .get_by_path_id("/chosen")
        .unwrap_or_else(|| tree.add_node(tree.root_id(), Node::new("chosen")));

    let live_stdout = match live_for_defaults {
        Some(source_raw) => {
            let needs_stdout = tree
                .node(chosen_id)
                .is_some_and(|node| node.get_property("stdout-path").is_none());
            if needs_stdout {
                find_top_level_node(source_raw, "chosen")
                    .and_then(|node| unique_cstr_property(&node, "stdout-path").ok().flatten())
                    .filter(|stdout| {
                        let path = stdout.split(':').next().unwrap_or(stdout);
                        !path.is_empty() && tree.get_by_path_id(path).is_some()
                    })
                    .map(String::from)
            } else {
                None
            }
        }
        None => None,
    };

    let chosen = tree
        .node_mut(chosen_id)
        .ok_or_else(|| prepare_error("cloned FDT /chosen node is missing"))?;
    let to_remove: Vec<String> = chosen
        .properties()
        .iter()
        .filter(|prop| arm64_image::is_loader_chosen_property(prop.name()))
        .map(|prop| String::from(prop.name()))
        .collect();
    for name in to_remove {
        chosen.remove_property(&name);
    }

    if let Some(stdout) = live_stdout {
        let mut data = Vec::with_capacity(stdout.len() + 1);
        data.extend_from_slice(stdout.as_bytes());
        data.push(0);
        chosen.set_property(Property::new("stdout-path", data));
    }

    if let Some(value) = cmdline.filter(|value| !value.is_empty()) {
        let mut data = Vec::with_capacity(value.len() + 1);
        data.extend_from_slice(value.as_bytes());
        data.push(0);
        chosen.set_property(Property::new("bootargs", data));
    }

    if let Some((start, len)) = initrd {
        let end = start
            .checked_add(len)
            .ok_or_else(|| prepare_error("initrd end address overflows"))?;
        let start_bytes = arm64_image::encode_cells_be(start, root_addr_cells)
            .map_err(|_| prepare_error("initrd start address cannot fit in root #address-cells"))?;
        let end_bytes = arm64_image::encode_cells_be(end, root_addr_cells)
            .map_err(|_| prepare_error("initrd end address cannot fit in root #address-cells"))?;
        chosen.set_property(Property::new("linux,initrd-start", start_bytes));
        chosen.set_property(Property::new("linux,initrd-end", end_bytes));
    }
    Ok(())
}

fn verify_encoded_dtb(
    output_raw: &RawFdt<'_>,
    source_fdt: &SourceFdt<'_>,
    target_fdt: Option<&ValidatedTargetFdt<'_>>,
) -> Result<(), DeviceOperationError> {
    let expected_root_cells = target_fdt.map_or(source_fdt.root_cells, |item| item.root_cells);
    if target_fdt.is_some() && read_root_cells(output_raw, true)? != expected_root_cells {
        return Err(prepare_error("encoded target DTB altered root cell widths"));
    }
    let output_memreserve = collect_memreserve_entries(output_raw)?;
    for entry in &source_fdt.memreserve {
        if !output_memreserve.contains(entry) {
            return Err(prepare_error(
                "encoded target DTB did not preserve all live memory reservations",
            ));
        }
    }
    let output_table = collect_reserved_memory_table(output_raw)?;
    let output_children = match output_table.as_ref() {
        Some(table) => table.children.as_slice(),
        None => &[],
    };
    if let Some(source_table) = source_fdt.reserved_memory.as_ref() {
        verify_reserved_memory_preserved(&source_table.children, output_children, "live")?;
    }
    if let Some(target) = target_fdt {
        for entry in &target.memreserve {
            if !output_memreserve.contains(entry) {
                return Err(prepare_error(
                    "encoded target DTB did not preserve all target memory reservations",
                ));
            }
        }
        if let Some(target_table) = target.reserved_memory.as_ref() {
            verify_reserved_memory_preserved(&target_table.children, output_children, "target")?;
        }
    }
    Ok(())
}

fn verify_reserved_memory_preserved(
    required: &[ReservedMemoryChild],
    output: &[ReservedMemoryChild],
    label: &str,
) -> Result<(), DeviceOperationError> {
    for child in required {
        if !child.enabled {
            continue;
        }
        let Some(regs) = child.reg_ranges.as_deref() else {
            continue;
        };
        for &(start, len) in regs {
            let preserved = output.iter().any(|candidate| {
                candidate.enabled
                    && (!child.no_map || candidate.no_map)
                    && candidate
                        .reg_ranges
                        .as_deref()
                        .is_some_and(|list| list.contains(&(start, len)))
            });
            if !preserved {
                return Err(prepare_error(alloc::format!(
                    "encoded target DTB dropped {label} reserved-memory entry '{}'",
                    child.name
                )));
            }
        }
    }
    Ok(())
}
