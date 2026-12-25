use rsext4::{Ext4FileSystem, Jbd2Dev, dir, mkfile, mkfs, read_inode_data_into};

use crate::block_device::MemoryDisk;

const EXPECTED: &[u8] = b"rsext4 external mutex provider\n";

/// Runs the same real ext4 format, mount, known-inode lookup and read in each mode.
pub(crate) fn exercise_filesystem() {
    crate::provider::verify_irq_state_transitions();

    let mut device = Jbd2Dev::initial_jbd2dev(0, MemoryDisk::new(), true);
    mkfs(&mut device).expect("format in-memory ext4 disk");
    let mut filesystem = Ext4FileSystem::mount(&mut device).expect("mount in-memory ext4 disk");
    mkfile(
        &mut device,
        &mut filesystem,
        "/known-inode",
        Some(EXPECTED),
        None,
    )
    .expect("create known inode");

    let (inode_number, _) = dir::get_inode_with_num(&mut filesystem, &mut device, "/known-inode")
        .expect("look up known path")
        .expect("known inode exists");
    let mut actual = [0; 64];
    let count = read_inode_data_into(&mut device, &mut filesystem, inode_number, 0, &mut actual)
        .expect("read known inode");
    assert_eq!(&actual[..count], EXPECTED);
}
