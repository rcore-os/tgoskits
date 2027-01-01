use alloc::sync::Weak;
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use axfs_ng_vfs::{
    DirEntry, FilesystemOps, Mountpoint, StatFs, VfsDomain,
    tree::{DirSchema, SimpleDir, SimpleFs},
};

use super::*;

#[test]
fn shutdown_pins_failed_and_unvisited_owners_and_never_retries_closed_children() {
    let registry = Arc::new(MountRegistry::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let domain = VfsDomain::with_mount_admission(Some(registry.clone()));
    let first = test_filesystem(&domain, "first", &registry, &calls);
    let middle = test_filesystem(&domain, "middle", &registry, &calls);
    let last = test_filesystem(&domain, "last", &registry, &calls);
    middle.fail.store(true, Ordering::Release);
    let publication = registry.begin().unwrap();
    let root = Filesystem::new(&domain, first.clone());
    publication.retain(&root);
    let dynamic = Filesystem::new(&domain, middle.clone());
    publication.track(&dynamic);
    publication.retain(&Filesystem::new(&domain, last.clone()));
    // Reusing a mounted volume must not move it past a dependent mount.
    publication.track(&root);
    let middle_lifetime = Arc::downgrade(&middle);
    let first_lifetime = Arc::downgrade(&first);
    let last_lifetime = Arc::downgrade(&last);
    drop((first, middle, last, root, publication));

    // A failed flush must still reach backing stores, without changing
    // the later shutdown order or duplicating a bind-mounted instance.
    assert_eq!(registry.flush(), Err(VfsError::Io));
    assert_eq!(*calls.lock().unwrap(), ["last", "middle", "first"]);
    calls.lock().unwrap().clear();
    assert_eq!(registry.shutdown(|| Ok(())), Err(VfsError::Io));
    drop(dynamic);
    assert_eq!(*calls.lock().unwrap(), ["last", "middle"]);
    assert!(last_lifetime.upgrade().is_none());
    assert!(first_lifetime.upgrade().is_some());
    assert!(matches!(registry.begin(), Err(VfsError::ResourceBusy)));
    middle_lifetime
        .upgrade()
        .unwrap()
        .fail
        .store(false, Ordering::Release);

    let retry = registry
        .prepare_shutdown(|| panic!("retry flushed a closed child"))
        .unwrap();
    drop(retry);
    assert!(matches!(registry.begin(), Err(VfsError::ResourceBusy)));
    registry
        .shutdown(|| panic!("retry touched closed children"))
        .unwrap();
    registry.shutdown(|| panic!("prepared twice")).unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        ["last", "middle", "middle", "first"]
    );
    assert!(first_lifetime.upgrade().is_none());
    assert!(middle_lifetime.upgrade().is_none());
}

#[test]
fn publication_excludes_shutdown_and_preparation_excludes_real_mounts() {
    let registry = Arc::new(MountRegistry::new());
    let domain = VfsDomain::with_mount_admission(Some(registry.clone()));
    let anchor = SimpleFs::new_with(&domain, "anchor".into(), 0, |fs| {
        SimpleDir::new_maker(fs, Arc::new(DirSchema::new()))
    });
    let target = Mountpoint::new_root(&anchor).root_location();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let late = Filesystem::new(&domain, test_filesystem(&domain, "late", &registry, &calls));
    let publication = registry.begin().unwrap();
    assert_eq!(
        registry.shutdown(|| panic!("raced publication")),
        Err(VfsError::ResourceBusy)
    );
    drop(publication);
    let reject = || {
        // The fixture panics in root_dir if admission came too late.
        assert!(matches!(target.mount(&late), Err(VfsError::ResourceBusy)));
        assert!(!target.is_mountpoint());
    };
    assert_eq!(
        registry.shutdown(|| {
            reject();
            Err(VfsError::Io)
        }),
        Err(VfsError::Io)
    );
    let publication = registry.begin().unwrap();
    publication.retain(&late);
    drop(publication);
    let reserved = registry.prepare_shutdown(|| Ok(())).unwrap();
    reject();
    assert_eq!(registry.shutdown(|| Ok(())), Err(VfsError::ResourceBusy));
    drop(reserved);
    assert!(calls.lock().unwrap().is_empty());
    drop(registry.begin().unwrap());
    registry
        .prepare_shutdown(|| Ok(()))
        .unwrap()
        .commit()
        .unwrap();
    reject();
    assert_eq!(*calls.lock().unwrap(), ["late"]);
}

struct ShutdownFilesystem {
    domain: Arc<axfs_ng_vfs::VfsDomain>,
    name: &'static str,
    fail: AtomicBool,
    registry: Weak<MountRegistry>,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

fn test_filesystem(
    domain: &Arc<VfsDomain>,
    name: &'static str,
    registry: &Arc<MountRegistry>,
    calls: &Arc<Mutex<Vec<&'static str>>>,
) -> Arc<ShutdownFilesystem> {
    Arc::new(ShutdownFilesystem {
        domain: domain.clone(),
        name,
        fail: AtomicBool::new(false),
        registry: Arc::downgrade(registry),
        calls: calls.clone(),
    })
}

impl FilesystemOps for ShutdownFilesystem {
    fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
        &self.domain
    }

    fn name(&self) -> &str {
        self.name
    }

    fn root_dir(&self) -> DirEntry {
        panic!("shutdown must not create a new root inode")
    }

    fn stat(&self) -> VfsResult<StatFs> {
        Err(VfsError::Unsupported)
    }

    fn flush(&self) -> VfsResult<()> {
        let registry = self.registry.upgrade().unwrap();
        assert!(registry.0.try_lock().is_some());
        assert_eq!(registry.shutdown(|| Ok(())), Err(VfsError::ResourceBusy));
        self.record_call()
    }

    fn shutdown(&self) -> VfsResult<()> {
        let registry = self.registry.upgrade().unwrap();
        assert!(
            registry.0.try_lock().is_some(),
            "shutdown holds registration lock"
        );
        assert!(matches!(registry.begin(), Err(VfsError::ResourceBusy)));
        assert_eq!(registry.shutdown(|| Ok(())), Err(VfsError::ResourceBusy));
        self.record_call()
    }
}

impl ShutdownFilesystem {
    fn record_call(&self) -> VfsResult<()> {
        self.calls.lock().unwrap().push(self.name);
        if self.fail.load(Ordering::Acquire) {
            Err(VfsError::Io)
        } else {
            Ok(())
        }
    }
}

impl Drop for ShutdownFilesystem {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            assert!(
                registry.0.try_lock().is_some(),
                "final owner dropped under registry lock"
            );
        }
    }
}
