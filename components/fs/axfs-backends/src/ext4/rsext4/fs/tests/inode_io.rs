//! Hardlink mutations retain their shared inode owner through ext4 progress.

use core::cell::RefCell;

use axfs_ng_vfs::{FileRangeOperation, NodePermission};

use super::*;

#[test]
fn prepared_ext4_data_preserves_io_mode_and_open_unlinked_identity() {
    use ax_fs_ng::file::{FileDataHandle, OpenOptions};

    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        let (_filesystem, root, _) = super::sync_policy::background_mount();
        let location = root
            .create(
                "image",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::default(), 0, 0),
            )
            .unwrap();
        let direct = OpenOptions::new()
            .read(true)
            .write(true)
            .direct(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap();
        direct.write_at(b"disk!".as_slice(), 0).unwrap();
        let direct_data = FileDataHandle::from_prepared_backing(&direct).unwrap();
        let cached = OpenOptions::new()
            .read(true)
            .write(true)
            .open_loc(location.clone())
            .unwrap()
            .into_file()
            .unwrap();
        let cached_data = FileDataHandle::from_prepared_backing(&cached).unwrap();
        cached_data.write_at(b"cache", 0).unwrap();
        let mut bytes = [0; 5];
        // Distinguish a real direct read from merely reading a dirty cache
        // hit. Before the read only the cache has changed. Afterwards the
        // backing file must contain those bytes without an explicit fsync.
        assert!(direct_data.cached_mapping().unwrap().is_none());
        assert!(cached_data.cached_mapping().unwrap().is_some());
        let backing = location.entry().as_file().unwrap();
        assert_eq!(backing.read_at(&mut bytes, 0), Ok(5));
        assert_eq!(&bytes, b"disk!");
        assert_eq!(direct_data.read_at(&mut bytes, 0), Ok(5));
        assert_eq!(&bytes, b"cache");
        assert_eq!(backing.read_at(&mut bytes, 0), Ok(5));
        assert_eq!(&bytes, b"cache");
        assert_eq!(direct_data.write_at(b"fresh", 0), Ok(5));
        assert_eq!(backing.read_at(&mut bytes, 0), Ok(5));
        assert_eq!(&bytes, b"fresh");
        assert_eq!(cached_data.read_at(&mut bytes, 0), Ok(5));
        assert_eq!(&bytes, b"fresh");
        cached_data.sync(false).unwrap();
        drop((direct, cached, location));

        root.rename("image", &root, "renamed").unwrap();
        root.unlink("renamed", false).unwrap();
        let replacement = root
            .create(
                "image",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::default(), 0, 0),
            )
            .unwrap();
        replacement
            .entry()
            .as_file()
            .unwrap()
            .write_at(b"fresh", 0)
            .unwrap();
        cached_data.write_at(b"owner", 0).unwrap();
        cached_data.sync(false).unwrap();
        assert_eq!(direct_data.read_at(&mut bytes, 0), Ok(5));
        assert_eq!(&bytes, b"owner");
        assert_eq!(
            replacement
                .entry()
                .as_file()
                .unwrap()
                .read_at(&mut bytes, 0),
            Ok(5)
        );
        assert_eq!(&bytes, b"fresh");
    });
}

std::thread_local! {
    static PROBE: RefCell<Option<MutationProbe>> = const { RefCell::new(None) };
}

struct MutationProbe {
    filesystem: Arc<Ext4Filesystem>,
    inode: Arc<AccessGate>,
    observations: usize,
}

struct ProbeGuard;

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        PROBE.with_borrow_mut(Option::take);
    }
}

pub(super) fn inspect_ext4_lock() {
    PROBE.with_borrow_mut(|slot| {
        if let Some(probe) = slot {
            // Appending and layout selection can fault in cold metadata.
            // Even the first inode probe must be inside the same operation.
            assert_eq!(probe.filesystem.admission.active_count(), 1);
            assert!(
                probe.inode.try_write().is_none(),
                "mutation lost the shared inode owner"
            );
            assert!(
                probe.inode.try_read().unwrap().is_none(),
                "mutation allowed a concurrent content reader"
            );
            probe.observations += 1;
        }
    });
}

#[test]
fn hardlink_write_append_truncate_and_hole_punch_share_inode_exclusion() {
    let (filesystem, root, _) = super::sync_policy::background_mount();
    let input = root
        .create(
            "input",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    let alias = root.link("alias", &input).unwrap();
    let number = InodeNumber::new(input.inode() as u32).unwrap();
    assert_eq!(alias.inode(), input.inode());
    let inode = filesystem.inode_access(number);
    PROBE.with_borrow_mut(|slot| {
        assert!(slot.is_none());
        *slot = Some(MutationProbe {
            filesystem: filesystem.clone(),
            inode,
            observations: 0,
        });
    });
    let _probe = ProbeGuard;
    let file = alias.entry().as_file().unwrap();

    file.write_at(&[0x73; 8192], 0).unwrap();
    require_observed_boundary();
    assert_eq!(file.append(b"tail"), Ok((4, 8196)));
    require_observed_boundary();
    file.set_len(8192).unwrap();
    require_observed_boundary();
    file.operate_range(0, 4096, FileRangeOperation::PunchHole)
        .unwrap();
    require_observed_boundary();
}

fn require_observed_boundary() {
    PROBE.with_borrow_mut(|slot| {
        let probe = slot.as_mut().unwrap();
        assert!(probe.observations > 0, "operation never entered ext4");
        assert_eq!(probe.filesystem.admission.active_count(), 0);
        assert!(
            probe.inode.try_write().is_some(),
            "operation leaked inode exclusion"
        );
        probe.observations = 0;
    });
}
