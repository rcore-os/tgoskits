use alloc::sync::Arc;

use axfs_ng_vfs::{Mountpoint, VfsError};

use super::{ProcRootDir, directory::ProcDirectory, inode::ProcInodes};
use crate::{
    pseudofs::{DirSchema, SimpleFs},
    task::{PidView, ROOT_PID_NS},
};

#[test]
fn proc_sysctl_paths_reuse_static_dentries_under_namespace_access() {
    let domain = axfs_ng_vfs::VfsDomain::new();
    let observer = ROOT_PID_NS.clone();
    let fs = SimpleFs::new_with(&domain, "proc-sysctl".into(), 0x9fa0, move |fs| {
        let mut static_nodes = DirSchema::new();
        static_nodes.add("sys", super::sysctl::root(&fs));
        ProcDirectory::maker(
            fs.clone(),
            0o555,
            ProcRootDir {
                inodes: Arc::new(ProcInodes::new(fs)),
                static_nodes,
                view: PidView::new(observer.clone()),
                observer,
            },
        )
    });
    let root = Mountpoint::new_root(&fs).root_location();
    let read = domain.read_namespace();
    root.validate_namespace_origin_in(read.access()).unwrap();
    let sys = root.lookup_no_follow_in(read.access(), "sys").unwrap();
    let kernel = sys.lookup_no_follow_in(read.access(), "kernel").unwrap();
    let value = kernel
        .lookup_no_follow_in(read.access(), "pid_max")
        .unwrap();
    value.validate_namespace_origin_in(read.access()).unwrap();
    assert!(matches!(
        root.lookup_no_follow_in(read.access(), "0"),
        Err(VfsError::NotFound)
    ));
    drop(read);

    root.entry().as_dir().unwrap().clear_cached_entries();
    let read = domain.read_namespace();
    let sys = root.lookup_no_follow_in(read.access(), "sys").unwrap();
    let kernel = sys.lookup_no_follow_in(read.access(), "kernel").unwrap();
    assert!(
        kernel
            .lookup_no_follow_in(read.access(), "pid_max")
            .unwrap()
            .ptr_eq(&value)
    );
}

#[test]
fn proc_iomem_formats_inclusive_ranges_and_masks_without_cap_sys_admin() {
    use ax_plat::mem::{MemRegionFlags, PhysAddr, PhysMemRegion};

    let regions = [
        PhysMemRegion::new_mmio(0x0900_0000, 0x1000, "mmio"),
        PhysMemRegion::new_reserved(0x8000_0000, 0x0004_0000, "reserved"),
        PhysMemRegion {
            paddr: PhysAddr::from_usize(0x8004_0000),
            size: 0x001c_0000,
            flags: MemRegionFlags::RESERVED | MemRegionFlags::NO_MAP,
            name: "reserved",
        },
        PhysMemRegion::new_ram(0x8020_0000, 0x0fe0_0000, "free memory"),
        PhysMemRegion::new_ram(0x1_0000_0000, 0x4000_0000, "free memory"),
        PhysMemRegion::new_ram(0x2_0000_0000, 0, "empty"),
    ];

    let privileged = super::system::render_iomem_from_regions(&regions, true);
    assert_eq!(
        privileged,
        "\
09000000-09000fff : mmio
80000000-8003ffff : reserved
80040000-801fffff : reserved
80200000-8fffffff : System RAM
100000000-13fffffff : System RAM
"
    );

    let unprivileged = super::system::render_iomem_from_regions(&regions, false);
    assert_eq!(
        unprivileged,
        "\
00000000-00000000 : mmio
00000000-00000000 : reserved
00000000-00000000 : reserved
00000000-00000000 : System RAM
00000000-00000000 : System RAM
"
    );
}
