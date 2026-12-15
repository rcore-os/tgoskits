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
                fs,
                inodes: Arc::new(ProcInodes::new()),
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
