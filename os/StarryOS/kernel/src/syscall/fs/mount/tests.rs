use alloc::sync::Arc;

use axfs_backends::memory;
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DetachedMount, Location, MountOptions, Mountpoint, NodePermission,
    UnmountKind, VfsError,
};

fn directory(parent: &Location, name: &str) -> Location {
    parent
        .create(
            name,
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
        )
        .expect("create mount directory")
}

fn mounted_tree() -> (Location, Arc<Mountpoint>) {
    let root = Mountpoint::new_root(&memory::tmpfs()).root_location();
    let mounted = directory(&root, "mnt")
        .mount(&memory::tmpfs())
        .expect("mount tmpfs");
    (root, mounted)
}

fn mounted_handle_tree() -> (Location, DetachedMount) {
    let root = Mountpoint::new_root(&memory::tmpfs()).root_location();
    let target = directory(&root, "mnt");
    let mount = DetachedMount::new(&memory::tmpfs(), "tmpfs", MountOptions::default());
    mount.attach(&target).expect("attach anonymous tmpfs");
    (root, mount)
}

#[axtest::axtest]
fn admitted_unmount_survives_unrelated_namespace_clone() {
    let (root, mounted) = mounted_tree();
    let plan = mounted
        .plan_unmount(UnmountKind::Normal)
        .expect("admit unmount");

    // Reproduce the exact plan/commit interleaving without scheduling luck.
    // This is a separate tree with no propagation relationship to the target.
    let unrelated = Mountpoint::new_root(&memory::tmpfs());
    let cloned_namespace = unrelated.clone_tree();
    mounted
        .root_location()
        .commit_unmount(plan)
        .expect("unrelated namespace mutation must not cause EBUSY");

    assert!(!root.lookup_no_follow("mnt").unwrap().is_root_of_mount());
    assert!(mounted.location().is_none());
    assert!(cloned_namespace.is_root());
}

#[axtest::axtest]
fn admitted_unmount_rejects_moved_target() {
    let (root, mounted) = mounted_tree();
    let destination = directory(&root, "moved");
    let plan = mounted
        .plan_unmount(UnmountKind::Normal)
        .expect("admit unmount");
    mounted
        .root_location()
        .move_mount(&destination)
        .expect("move target");

    assert_eq!(
        mounted.root_location().commit_unmount(plan),
        Err(VfsError::ResourceBusy)
    );
    assert!(root.lookup_no_follow("moved").unwrap().is_root_of_mount());
    mounted
        .root_location()
        .unmount()
        .expect("unmount with fresh admission");
}

#[axtest::axtest]
fn admitted_unmount_rejects_new_propagation_target() {
    let (root, mounted) = mounted_tree();
    root.mountpoint().set_shared();
    let plan = mounted
        .plan_unmount(UnmountKind::Normal)
        .expect("admit unmount");
    let peer_namespace = root.mountpoint().clone_tree();

    assert_eq!(
        mounted.root_location().commit_unmount(plan),
        Err(VfsError::ResourceBusy)
    );
    assert!(root.lookup_no_follow("mnt").unwrap().is_root_of_mount());
    assert!(
        peer_namespace
            .root_location()
            .lookup_no_follow("mnt")
            .unwrap()
            .is_root_of_mount()
    );
    mounted
        .root_location()
        .unmount()
        .expect("unmount both peers with fresh admission");
}

#[axtest::axtest]
fn admitted_unmount_rejects_new_child_mount() {
    let (root, mounted) = mounted_tree();
    let child_dir = directory(&mounted.root_location(), "child");
    let plan = mounted
        .plan_unmount(UnmountKind::Normal)
        .expect("admit unmount");
    let child = child_dir.mount(&memory::tmpfs()).expect("mount child");

    assert_eq!(
        mounted.root_location().commit_unmount(plan),
        Err(VfsError::ResourceBusy)
    );
    assert!(root.lookup_no_follow("mnt").unwrap().is_root_of_mount());
    assert!(child.location().is_some());
    child.root_location().unmount().expect("unmount child");
    mounted
        .root_location()
        .unmount()
        .expect("unmount parent with fresh admission");
}

#[axtest::axtest]
fn active_use_revalidates_normal_unmount_and_rejects_late_admission() {
    let (_root, handle) = mounted_handle_tree();
    let mount = handle.root_location().mountpoint().clone();
    let location = mount.location().unwrap();
    let plan = mount.plan_unmount(UnmountKind::Normal).unwrap();
    let active = mount.acquire_use().unwrap();
    assert!(matches!(
        mount.plan_unmount(UnmountKind::Normal),
        Err(VfsError::ResourceBusy)
    ));
    // The use appeared after planning but before the post-flush commit.
    assert_eq!(
        mount.root_location().commit_unmount(plan),
        Err(VfsError::ResourceBusy)
    );
    drop(active);
    mount.root_location().unmount().unwrap();
    assert!(matches!(mount.acquire_use(), Err(VfsError::NotFound)));
    assert_eq!(handle.attach(&location), Err(VfsError::InvalidInput));
}

#[axtest::axtest]
fn active_use_survives_lazy_detach_without_reusing_anonymous_handle() {
    let (_root, handle) = mounted_handle_tree();
    let mount = handle.root_location().mountpoint().clone();
    let location = mount.location().unwrap();
    let active = mount.acquire_use().unwrap();
    mount.detach().unwrap();
    let detached_use = mount.acquire_use().unwrap();
    assert_eq!(handle.attach(&location), Err(VfsError::InvalidInput));
    assert!(matches!(
        mount.plan_unmount(UnmountKind::Normal),
        Err(VfsError::InvalidInput)
    ));
    drop(detached_use);
    drop(active);
}

#[axtest::axtest]
fn writable_remount_preserves_concurrent_file_admission() {
    use core::sync::atomic::{AtomicBool, Ordering};

    use ax_std::thread;
    use axfs_ng_vfs::CachedWriteGuard;

    let root = ax_fs_ng::vfs::current_fs_context()
        .lock()
        .root_dir()
        .filesystem()
        .root_dir();
    let directory = root.as_dir().unwrap();
    let filesystem = directory.filesystem();
    assert_eq!(filesystem.name(), "ext4", "this case needs the disk root");
    assert!(!filesystem.is_readonly());

    // Retain a real cached mutation across remount. The old implementation
    // must close admission and wait here; the corrected no-op must finish.
    let active = CachedWriteGuard::acquire(filesystem).unwrap();
    let completed = Arc::new(AtomicBool::new(false));
    let worker_done = completed.clone();
    let worker_root = root.clone();
    let worker = thread::spawn(move || {
        let result = worker_root
            .as_dir()
            .unwrap()
            .filesystem()
            .remount_read_write();
        worker_done.store(true, Ordering::Release);
        result
    });

    // Either remount completes without disturbing admission, or its closing
    // state becomes observable. Holding `active` prevents the bad window from
    // disappearing, so this is independent of timer and scheduler timing.
    let concurrent = loop {
        let result = CachedWriteGuard::acquire(filesystem);
        if result.is_err() || completed.load(Ordering::Acquire) {
            break result.map(drop);
        }
        drop(result);
        thread::yield_now();
    };
    drop(active);
    assert_eq!(worker.join().unwrap(), Ok(()));
    assert_eq!(
        concurrent,
        Ok(()),
        "remount rejected an unrelated file write"
    );
    axtest::axtest_println!("WRITABLE_REMOUNT_CONCURRENCY_PASSED");
}
