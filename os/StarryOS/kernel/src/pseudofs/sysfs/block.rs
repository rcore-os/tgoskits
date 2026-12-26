//! Sysfs projection of the registered block devices and their partitions.

use alloc::{format, string::String, sync::Arc};

use ax_fs_ng::root::{BlockDeviceNode, block_device_nodes};

use super::uevent::UeventFile;
use crate::pseudofs::{DirMaker, DirSchema, SimpleDir, SimpleFile, SimpleFs, SimpleSymlink};

pub(super) struct BlockTree {
    pub(super) class: DirMaker,
    pub(super) whole_disks: DirMaker,
    pub(super) devnum: DirMaker,
    pub(super) devices: DirMaker,
}

impl BlockTree {
    pub(super) fn new(fs: &Arc<SimpleFs>) -> Self {
        let nodes = block_device_nodes().unwrap_or_else(|error| {
            warn!("cannot describe sysfs block devices: {error:?}");
            alloc::vec::Vec::new()
        });
        let mut class = DirSchema::new();
        let mut whole_disks = DirSchema::new();
        let mut devnum = DirSchema::new();
        let mut devices = DirSchema::new();
        for disk in nodes.iter().filter(|node| node.partition.is_none()) {
            let name = device_name(disk);
            let mut disk_dir = attributes(fs, disk, name, "../../../..");
            add_device_links(fs, &mut class, &mut devnum, disk, name);
            whole_disks.add(name, link(fs, format!("../devices/virtual/block/{name}")));
            for node in nodes.iter().filter(|node| {
                node.partition
                    .as_ref()
                    .is_some_and(|part| part.disk == disk.device)
            }) {
                let part_name = device_name(node);
                let path = format!("{name}/{part_name}");
                add_device_links(fs, &mut class, &mut devnum, node, &path);
                disk_dir.add(
                    part_name,
                    SimpleDir::new_maker(
                        fs.clone(),
                        Arc::new(attributes(fs, node, &path, "../../../../..")),
                    ),
                );
            }
            devices.add(name, SimpleDir::new_maker(fs.clone(), Arc::new(disk_dir)));
        }
        Self {
            class: SimpleDir::new_maker(fs.clone(), Arc::new(class)),
            whole_disks: SimpleDir::new_maker(fs.clone(), Arc::new(whole_disks)),
            devnum: SimpleDir::new_maker(fs.clone(), Arc::new(devnum)),
            devices: SimpleDir::new_maker(fs.clone(), Arc::new(devices)),
        }
    }
}

fn device_name(node: &BlockDeviceNode) -> &str {
    node.path.strip_prefix("/dev/").expect("block device path")
}

fn add_device_links(
    fs: &Arc<SimpleFs>,
    class: &mut DirSchema,
    devnum: &mut DirSchema,
    node: &BlockDeviceNode,
    path: &str,
) {
    let syspath = format!("../../devices/virtual/block/{path}");
    class.add(device_name(node), link(fs, syspath.clone()));
    devnum.add(device_number(node), link(fs, syspath));
}

fn device_number(node: &BlockDeviceNode) -> String {
    format!("{}:{}", node.device.major(), node.device.minor())
}

fn link(fs: &Arc<SimpleFs>, target: String) -> Arc<SimpleSymlink> {
    SimpleSymlink::new(fs.clone(), move || Ok(target.clone()))
}

fn text(fs: &Arc<SimpleFs>, value: String) -> Arc<SimpleFile> {
    SimpleFile::new_regular(fs.clone(), move || Ok(value.clone()))
}

fn attributes(
    fs: &Arc<SimpleFs>,
    node: &BlockDeviceNode,
    device_path: &str,
    sysfs_root: &str,
) -> DirSchema {
    let mut dir = DirSchema::new();
    let info = node.handle.device_info();
    // The sysfs block ABI uses 512-byte sectors for both size and start.
    let sectors_per_block = (info.logical_block_size / 512) as u64;
    dir.add("dev", text(fs, format!("{}\n", device_number(node))));
    dir.add("ro", text(fs, format!("{}\n", u8::from(info.read_only))));
    dir.add(
        "size",
        text(
            fs,
            format!("{}\n", node.region.num_blocks() * sectors_per_block),
        ),
    );
    dir.add("subsystem", link(fs, format!("{sysfs_root}/class/block")));
    let devtype = if node.partition.is_some() {
        "partition"
    } else {
        "disk"
    };
    let mut uevent = alloc::vec![
        format!("MAJOR={}", node.device.major()),
        format!("MINOR={}", node.device.minor()),
        format!("DEVNAME={}", device_name(node)),
        format!("DEVTYPE={devtype}"),
    ];
    if let Some(part) = &node.partition {
        dir.add("partition", text(fs, format!("{}\n", part.number)));
        dir.add(
            "start",
            text(
                fs,
                format!("{}\n", node.region.start_lba * sectors_per_block),
            ),
        );
        uevent.push(format!("PARTN={}", part.number));
        if let Some(name) = &part.name {
            uevent.push(format!("PARTNAME={name}"));
        }
        if let Some(uuid) = &part.uuid {
            uevent.push(format!("PARTUUID={uuid}"));
        }
    }
    dir.add(
        "uevent",
        UeventFile::new_node(
            fs.clone(),
            format!("/devices/virtual/block/{device_path}"),
            "block",
            uevent,
        ),
    );
    dir
}
