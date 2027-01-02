use alloc::{
    borrow::ToOwned,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use axfs_ng_vfs::{
    CanonicalSlot, CreateAttr, CreateSpec, FileTime, InstallEffect, NameKey, NamespaceAccess,
    NamespaceDirMutOps, NamespaceOutcome, NamespaceWrite, RemoveEffect, RenameEffect, SlotAfter,
};

#[path = "support/host_sync.rs"]
mod host_sync;

extern crate alloc;

fn leaf_entry(
    file: axfs_ng_vfs::FileNode,
    kind: axfs_ng_vfs::NodeType,
    reference: axfs_ng_vfs::Reference,
) -> axfs_ng_vfs::DirEntry {
    use axfs_ng_vfs::{DirEntry, NodeType};

    match kind {
        NodeType::RegularFile => DirEntry::new_file(file, reference),
        special => {
            DirEntry::new_special(file.inner().clone(), special.try_into().unwrap(), reference)
        }
    }
}

#[test]
fn axfs_ng_vfs_path_rules_hold() {
    use axfs_ng_vfs::path::{Component, Path, PathBuf};

    let path = Path::new("/alpha/./beta//gamma/");
    let components: Vec<_> = path
        .components()
        .map(|component| component.as_str())
        .collect();
    assert_eq!(components.as_slice(), ["/", "alpha", "beta", "gamma"]);
    assert!(path.has_trailing_slash());
    assert!(!Path::new("/").has_trailing_slash());
    assert_eq!(Path::new("../a/b/c").file_name(), Some("c"));
    assert_eq!(Path::new("a/..").file_name(), None);
    assert_eq!(Path::new("/a/b").parent().map(Path::as_str), Some("/a/"));
    assert!(Path::new("/a/b").is_absolute());
    assert!(!Path::new("a/b").is_absolute());

    let normalized = Path::new("/a/./b/../c").normalize().unwrap();
    assert_eq!(normalized.as_str(), "/a/c");
    assert!(Path::new("a/../..").normalize().is_none());

    let mut path_buf = PathBuf::from("var");
    path_buf.push("log");
    assert_eq!(path_buf.as_str(), "var/log");
    assert!(path_buf.pop());
    assert_eq!(path_buf.as_str(), "var/");

    let components: Vec<_> = Path::new("./fs").components().rev().collect();
    assert_eq!(
        components.as_slice(),
        [Component::Normal("fs"), Component::CurDir]
    );
}

#[test]
fn axfs_ng_vfs_path_ownership_and_join_rules_hold() {
    use alloc::sync::Arc;

    use axfs_ng_vfs::path::{Component, Path, PathBuf};

    let path = Path::new("alpha/beta");
    assert_eq!(path.as_bytes(), b"alpha/beta");
    assert_eq!(path.parent().map(Path::as_str), Some("alpha/"));
    assert_eq!(Path::new("/").parent(), None);
    assert_eq!(Path::new(".").parent().map(Path::as_str), Some(""));
    assert_eq!(Path::new("..").parent().map(Path::as_str), Some(""));

    let owned = path.to_owned();
    assert_eq!(owned.as_str(), "alpha/beta");
    assert_eq!(<PathBuf as AsRef<str>>::as_ref(&owned), "alpha/beta");

    let arc_path: Arc<Path> = Arc::from(path);
    assert_eq!(arc_path.as_str(), "alpha/beta");

    let collected: PathBuf = ["var", "log", "/tmp", "trace"].into_iter().collect();
    assert_eq!(collected.as_str(), "/tmp/trace");

    let mut empty = PathBuf::new();
    empty.push("");
    assert_eq!(empty.as_str(), "");
    empty.push("/root");
    assert_eq!(empty.as_str(), "/root");
    empty.push("child");
    assert_eq!(empty.as_str(), "/root/child");
    assert!(empty.pop());
    assert_eq!(empty.as_str(), "/root/");
    assert!(empty.pop());
    assert_eq!(empty.as_str(), "/");
    assert!(!empty.pop());

    let joined = Path::new("/root").join("leaf");
    assert_eq!(joined.as_str(), "/root/leaf");

    let components: Vec<_> = Path::new("../fds/").components().collect();
    let mut reversed: Vec<_> = Path::new("../fds/").components().rev().collect();
    reversed.reverse();
    assert_eq!(components, reversed);
    assert_eq!(
        components.as_slice(),
        [Component::ParentDir, Component::Normal("fds")]
    );
}

#[test]
fn axfs_ng_vfs_type_rules_hold() {
    use axfs_ng_vfs::{DeviceId, NodePermission, NodeType, TypeMap};

    assert_eq!(NodeType::from(0o10), NodeType::RegularFile);
    assert_eq!(NodeType::from(0o12), NodeType::Symlink);
    assert_eq!(NodeType::from(0xff), NodeType::Unknown);
    assert_eq!(NodePermission::default().bits(), 0o666);
    assert!(
        (NodePermission::OWNER_READ | NodePermission::OWNER_WRITE)
            .contains(NodePermission::OWNER_WRITE)
    );

    let device = DeviceId::new(0x12345, 0x6789ab);
    assert_eq!(device.major(), 0x12345);
    assert_eq!(device.minor(), 0x6789ab);

    let mut type_map = TypeMap::new();
    assert!(type_map.get::<u32>().is_none());
    type_map.insert(42_u32);
    assert_eq!(*type_map.get::<u32>().unwrap(), 42);
    assert_eq!(*type_map.get_or_insert_with(|| 7_u32), 42);
}

#[test]
fn axfs_ng_vfs_file_node_defaults_hold() {
    use axfs_ng_vfs::{
        DeviceId, DirEntry, FileNode, Filesystem, FilesystemOps, Metadata, MetadataUpdate,
        NodeFlags, NodeOps, NodePermission, NodeType, Reference, RegularFileOps, StatFs, VfsError,
        VfsResult,
    };

    #[derive(Debug)]
    struct TestFilesystem {
        domain: Arc<axfs_ng_vfs::VfsDomain>,
    }

    impl FilesystemOps for TestFilesystem {
        fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
            &self.domain
        }
        fn name(&self) -> &str {
            "coveragefs"
        }

        fn root_dir(&self) -> DirEntry {
            panic!("root_dir is not needed by this coverage test")
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Ok(StatFs {
                fs_type: 0xCAFE,
                block_size: 4096,
                blocks: 16,
                blocks_free: 8,
                blocks_available: 7,
                file_count: 4,
                free_file_count: 3,
                name_length: 255,
                fragment_size: 4096,
            })
        }
    }

    #[derive(Debug)]
    struct TestFile {
        filesystem: Arc<TestFilesystem>,
        inode: u64,
        data: &'static [u8],
    }

    impl NodeOps for TestFile {
        fn inode(&self) -> u64 {
            self.inode
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(Metadata {
                device: 1,
                inode: self.inode,
                nlink: 1,
                mode: NodePermission::default(),
                node_type: NodeType::RegularFile,
                uid: 1000,
                gid: 1000,
                size: self.data.len() as u64,
                block_size: 4096,
                blocks: 1,
                rdev: DeviceId::default(),
                atime: FileTime::from_secs(1),
                mtime: FileTime::from_secs(2),
                ctime: FileTime::from_secs(3),
            })
        }

        fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
            assert!(update.mode.is_none());
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &*self.filesystem
        }

        fn sync(&self, data_only: bool) -> VfsResult<()> {
            assert!(!data_only);
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }

        fn flags(&self) -> NodeFlags {
            NodeFlags::NON_CACHEABLE | NodeFlags::BLOCKING
        }
    }

    impl RegularFileOps for TestFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
            let start = offset as usize;
            if start >= self.data.len() {
                return Ok(0);
            }
            let readable = self.data.len() - start;
            let copied = readable.min(buf.len());
            buf[..copied].copy_from_slice(&self.data[start..start + copied]);
            Ok(copied)
        }

        fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn set_len(&self, _len: u64) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    impl axfs_ng_vfs::SymlinkOps for TestFile {
        fn read_link(&self) -> VfsResult<String> {
            Ok("target-path".into())
        }
    }

    let domain = axfs_ng_vfs::VfsDomain::new();
    let fs_ops = Arc::new(TestFilesystem {
        domain: domain.clone(),
    });
    let ops = Arc::new(TestFile {
        filesystem: fs_ops.clone(),
        inode: 99,
        data: b"target-path",
    });
    let file_node = Arc::new(FileNode::new(ops.clone()));
    assert_eq!(file_node.inode(), 99);
    assert_eq!(file_node.len().unwrap(), 11);
    assert!(file_node.flags().contains(NodeFlags::NON_CACHEABLE));
    assert!(Arc::ptr_eq(
        &file_node.downcast::<TestFile>().unwrap(),
        &ops
    ));

    let entry = DirEntry::new_symlink(ops.clone(), Reference::new(None, "link".into()));
    assert!(!entry.is_file());
    assert!(!entry.is_dir());
    assert_eq!(entry.node_type(), NodeType::Symlink);
    assert_eq!(entry.name().as_ref(), "link");
    assert!(matches!(
        entry.position(),
        axfs_ng_vfs::DentryPosition::Anonymous { .. }
    ));
    assert_eq!(entry.metadata().unwrap().node_type, NodeType::Symlink);
    assert_eq!(entry.read_link().unwrap(), "target-path");
    assert!(matches!(entry.as_dir(), Err(VfsError::NotADirectory)));
    assert!(entry.as_file().is_err());
    assert!(entry.downcast::<TestFile>().is_ok());
    assert!(entry.is_root_of_mount());
    assert_eq!(entry.absolute_path().unwrap().as_str(), "/link");
    assert!(entry.downgrade().upgrade().unwrap().ptr_eq(&entry));

    let mut user_data = entry.user_data();
    user_data.insert(vec![1_u8, 2, 3]);
    assert_eq!(user_data.get::<Vec<u8>>().unwrap().as_slice(), [1, 2, 3]);

    let filesystem = Filesystem::new(&domain, fs_ops.clone());
    assert_eq!(filesystem.name(), "coveragefs");
    assert!(!filesystem.is_readonly());
    assert_eq!(filesystem.stat().unwrap().fs_type, 0xCAFE);
    assert_eq!(fs_ops.flush(), Ok(()));
}

#[test]
fn axfs_ng_vfs_dir_node_cache_and_mutation_rules_hold() {
    use axfs_ng_vfs::{
        DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor, FileNode,
        FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, NodePermission, NodeType,
        RawSpinLock, Reference, RegularFileOps, VfsError, VfsResult, WeakDirEntry,
    };

    #[derive(Debug)]
    struct DirTestFilesystem {
        domain: Arc<axfs_ng_vfs::VfsDomain>,
    }

    impl FilesystemOps for DirTestFilesystem {
        fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
            &self.domain
        }
        fn name(&self) -> &str {
            "dir-coveragefs"
        }

        fn root_dir(&self) -> DirEntry {
            panic!("root_dir is not needed by this coverage test")
        }

        fn stat(&self) -> VfsResult<axfs_ng_vfs::StatFs> {
            Err(VfsError::Unsupported)
        }
    }

    #[derive(Debug)]
    struct DirTestFile {
        filesystem: Arc<DirTestFilesystem>,
        inode: u64,
    }

    impl NodeOps for DirTestFile {
        fn inode(&self) -> u64 {
            self.inode
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(Metadata {
                device: 2,
                inode: self.inode,
                nlink: 1,
                mode: NodePermission::default(),
                node_type: NodeType::RegularFile,
                uid: 0,
                gid: 0,
                size: 0,
                block_size: 4096,
                blocks: 0,
                rdev: DeviceId::default(),
                atime: FileTime::ZERO,
                mtime: FileTime::ZERO,
                ctime: FileTime::ZERO,
            })
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &*self.filesystem
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl RegularFileOps for DirTestFile {
        fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
            Ok(0)
        }

        fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn set_len(&self, _len: u64) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    struct DirTestDir {
        filesystem: Arc<DirTestFilesystem>,
        inode: u64,
        self_ref: WeakDirEntry,
        children: RawSpinLock<Vec<(String, DirEntry)>>,
        next_inode: AtomicU64,
        lookup_count: AtomicUsize,
    }

    impl DirTestDir {
        fn parent(&self) -> Option<DirEntry> {
            self.self_ref.upgrade()
        }

        fn make_file_entry(&self, name: &str, node_type: NodeType) -> DirEntry {
            let inode = self.next_inode.fetch_add(1, Ordering::AcqRel);
            let file = FileNode::new(Arc::new(DirTestFile {
                filesystem: self.filesystem.clone(),
                inode,
            }));
            leaf_entry(file, node_type, Reference::new(self.parent(), name.into()))
        }
    }

    impl NodeOps for DirTestDir {
        fn inode(&self) -> u64 {
            self.inode
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(Metadata {
                device: 2,
                inode: self.inode,
                nlink: 2,
                mode: NodePermission::default(),
                node_type: NodeType::Directory,
                uid: 0,
                gid: 0,
                size: 0,
                block_size: 4096,
                blocks: 0,
                rdev: DeviceId::default(),
                atime: FileTime::ZERO,
                mtime: FileTime::ZERO,
                ctime: FileTime::ZERO,
            })
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &*self.filesystem
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }

        fn flags(&self) -> NodeFlags {
            NodeFlags::ALWAYS_CACHE
        }
    }

    impl DirNodeOps for DirTestDir {
        fn read_dir(
            &self,
            cursor: DirectoryCursor,
            sink: &mut dyn DirEntrySink,
        ) -> VfsResult<usize> {
            let mut emitted = 0;
            let entries = self.children.lock();
            let mut all_entries = Vec::new();
            all_entries.push((".".to_string(), self.inode, NodeType::Directory));
            all_entries.push(("..".to_string(), self.inode, NodeType::Directory));
            for (name, entry) in entries.iter() {
                all_entries.push((name.clone(), entry.inode(), entry.node_type()));
            }
            for (index, (name, inode, node_type)) in all_entries.into_iter().enumerate() {
                if index < cursor.offset() as usize {
                    continue;
                }
                if !sink.accept(
                    name.as_bytes(),
                    inode,
                    node_type,
                    DirectoryCursor::new(index as u64 + 1),
                ) {
                    break;
                }
                emitted += 1;
            }
            Ok(emitted)
        }

        fn lookup_in(&self, _: NamespaceAccess<'_>, name: &NameKey) -> VfsResult<DirEntry> {
            let name = name.as_str();
            self.lookup_count.fetch_add(1, Ordering::AcqRel);
            self.children
                .lock()
                .iter()
                .find_map(|(child_name, entry)| (child_name == name).then(|| entry.clone()))
                .ok_or(VfsError::NotFound)
        }

        fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
            Ok(self)
        }
    }

    impl NamespaceDirMutOps for DirTestDir {
        fn create_in(
            &self,
            _: &mut NamespaceWrite<'_>,
            slot: &CanonicalSlot<'_>,
            spec: CreateSpec<'_>,
            _: CreateAttr,
        ) -> NamespaceOutcome<InstallEffect> {
            let name = slot.key().as_str();
            if matches!(spec, CreateSpec::Symlink { .. }) {
                return NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::Unsupported);
            }
            let entry = self.make_file_entry(name, spec.node_type());
            self.children.lock().push((name.into(), entry.clone()));
            NamespaceOutcome::committed(InstallEffect::Installed(entry))
        }
        fn link_in(
            &self,
            _: &mut NamespaceWrite<'_>,
            slot: &CanonicalSlot<'_>,
            node: &axfs_ng_vfs::DirEntry,
        ) -> NamespaceOutcome<InstallEffect> {
            let name = slot.key().as_str();
            let file = node.as_file().unwrap().clone();
            let entry = leaf_entry(
                file,
                node.node_type(),
                Reference::new(self.parent(), name.into()),
            );
            self.children.lock().push((name.into(), entry.clone()));
            NamespaceOutcome::committed(InstallEffect::Installed(entry))
        }
        fn unlink_in(
            &self,
            _: &mut NamespaceWrite<'_>,
            slot: &CanonicalSlot<'_>,
        ) -> NamespaceOutcome<RemoveEffect> {
            let mut children = self.children.lock();
            let index = children
                .iter()
                .position(|(name, _)| name == slot.key().as_str())
                .unwrap();
            children.remove(index);
            NamespaceOutcome::committed(RemoveEffect::Removed)
        }
    }

    let test_filesystem = Arc::new(DirTestFilesystem {
        domain: axfs_ng_vfs::VfsDomain::new(),
    });
    let root = DirEntry::new_dir(
        |weak| {
            DirNode::new(Arc::new(DirTestDir {
                filesystem: test_filesystem.clone(),
                inode: 10,
                self_ref: weak,
                children: RawSpinLock::new_initialized(Vec::new()),
                next_inode: AtomicU64::new(100),
                lookup_count: AtomicUsize::new(0),
            }))
        },
        Reference::root(),
    );
    let dir = root.as_dir().unwrap();
    let ops = dir.downcast::<DirTestDir>().unwrap();

    // Existing backends do not opt into negative caching implicitly.
    let before = ops.lookup_count.load(Ordering::Acquire);
    assert!(matches!(dir.lookup("missing"), Err(VfsError::NotFound)));
    assert!(matches!(dir.lookup("missing"), Err(VfsError::NotFound)));
    assert_eq!(ops.lookup_count.load(Ordering::Acquire), before + 2);

    assert!(root.is_dir());
    assert!(root.is_root_of_mount());
    assert!(root.flags().contains(NodeFlags::ALWAYS_CACHE));
    assert!(!dir.has_children().unwrap());
    assert!(matches!(dir.lookup("."), Err(VfsError::InvalidInput)));
    assert!(matches!(
        dir.lookup("bad/name"),
        Err(VfsError::InvalidInput)
    ));
    assert!(matches!(
        dir.lookup("bad\0name"),
        Err(VfsError::InvalidInput)
    ));
    assert!(matches!(
        dir.lookup(&"x".repeat(axfs_ng_vfs::path::MAX_NAME_LEN + 1)),
        Err(VfsError::NameTooLong)
    ));

    let child = dir
        .create(
            "child",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 1, 2),
        )
        .unwrap();
    assert!(dir.has_children().unwrap());
    assert_eq!(child.parent().unwrap().as_ptr(), root.as_ptr());
    assert!(root.is_ancestor_of(&child).unwrap());
    assert!(!child.is_ancestor_of(&root).unwrap());
    assert_eq!(child.absolute_path().unwrap().as_str(), "/child");
    assert!(dir.lookup_cache("child").is_some());

    let lookup_count = ops.lookup_count.load(Ordering::Acquire);
    assert!(dir.lookup("child").unwrap().ptr_eq(&child));
    assert_eq!(ops.lookup_count.load(Ordering::Acquire), lookup_count);

    {
        let mut child_data = child.user_data();
        child_data.insert(123_u32);
    }
    let hard_link = dir.link("hard", &child).unwrap();
    assert_eq!(*hard_link.user_data().get::<u32>().unwrap(), 123);
    assert!(dir.lookup_cache("hard").is_some());

    assert!(matches!(
        dir.create(
            "child",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 11, 12)
        ),
        Err(VfsError::AlreadyExists)
    ));

    assert_eq!(dir.unlink("child", true), Err(VfsError::NotADirectory));
    dir.unlink("child", false).unwrap();
    assert!(dir.lookup_cache("child").is_none());
    assert!(matches!(dir.lookup("child"), Err(VfsError::NotFound)));
}

#[test]
fn axfs_ng_vfs_mount_tree_rules_hold() {
    use axfs_ng_vfs::{
        DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor, FileNode,
        Filesystem, FilesystemOps, Metadata, MetadataUpdate, Mountpoint, NodeOps, NodePermission,
        NodeType, RawSpinLock, Reference, RegularFileOps, StatFs, VfsError, VfsResult,
    };

    #[derive(Debug)]
    struct MountNodeFilesystem {
        domain: Arc<axfs_ng_vfs::VfsDomain>,
    }

    impl FilesystemOps for MountNodeFilesystem {
        fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
            &self.domain
        }
        fn name(&self) -> &str {
            "mount-nodefs"
        }

        fn root_dir(&self) -> DirEntry {
            panic!("root_dir is not used through node filesystem references")
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::Unsupported)
        }
    }

    #[derive(Debug)]
    struct MountTestFs {
        domain: Arc<axfs_ng_vfs::VfsDomain>,
        name: &'static str,
        root: DirEntry,
        readonly: bool,
    }

    impl FilesystemOps for MountTestFs {
        fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
            &self.domain
        }
        fn name(&self) -> &str {
            self.name
        }

        fn is_readonly(&self) -> bool {
            self.readonly
        }

        fn root_dir(&self) -> DirEntry {
            self.root.clone()
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Ok(StatFs {
                fs_type: 0xABCD,
                block_size: 4096,
                blocks: 32,
                blocks_free: 16,
                blocks_available: 15,
                file_count: 8,
                free_file_count: 4,
                name_length: 255,
                fragment_size: 4096,
            })
        }
    }

    #[derive(Debug)]
    struct MountTestFile {
        filesystem: Arc<MountNodeFilesystem>,
        inode: u64,
    }

    impl NodeOps for MountTestFile {
        fn inode(&self) -> u64 {
            self.inode
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(test_metadata(self.inode, NodeType::RegularFile))
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &*self.filesystem
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl RegularFileOps for MountTestFile {
        fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
            Ok(0)
        }

        fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn set_len(&self, _len: u64) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    struct MountTestDir {
        filesystem: Arc<MountNodeFilesystem>,
        inode: u64,
        self_ref: axfs_ng_vfs::WeakDirEntry,
        children: RawSpinLock<Vec<(String, DirEntry)>>,
        next_inode: AtomicU64,
    }

    impl MountTestDir {
        fn parent(&self) -> Option<DirEntry> {
            self.self_ref.upgrade()
        }

        fn make_entry(&self, name: &str, node_type: NodeType) -> DirEntry {
            let inode = self.next_inode.fetch_add(1, Ordering::AcqRel);
            match node_type {
                NodeType::Directory => DirEntry::new_dir(
                    |weak| {
                        DirNode::new(Arc::new(MountTestDir {
                            filesystem: self.filesystem.clone(),
                            inode,
                            self_ref: weak,
                            children: RawSpinLock::new_initialized(Vec::new()),
                            next_inode: AtomicU64::new(inode * 10),
                        }))
                    },
                    Reference::new(self.parent(), name.into()),
                ),
                _ => {
                    let file = FileNode::new(Arc::new(MountTestFile {
                        filesystem: self.filesystem.clone(),
                        inode,
                    }));
                    leaf_entry(file, node_type, Reference::new(self.parent(), name.into()))
                }
            }
        }
    }

    impl NodeOps for MountTestDir {
        fn inode(&self) -> u64 {
            self.inode
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(test_metadata(self.inode, NodeType::Directory))
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &*self.filesystem
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl DirNodeOps for MountTestDir {
        fn read_dir(
            &self,
            cursor: DirectoryCursor,
            sink: &mut dyn DirEntrySink,
        ) -> VfsResult<usize> {
            let children = self.children.lock();
            let mut entries = Vec::new();
            entries.push((".".to_string(), self.inode, NodeType::Directory));
            entries.push(("..".to_string(), self.inode, NodeType::Directory));
            for (name, entry) in children.iter() {
                entries.push((name.clone(), entry.inode(), entry.node_type()));
            }

            let mut emitted = 0;
            for (index, (name, inode, node_type)) in entries.into_iter().enumerate() {
                if index < cursor.offset() as usize {
                    continue;
                }
                if !sink.accept(
                    name.as_bytes(),
                    inode,
                    node_type,
                    DirectoryCursor::new(index as u64 + 1),
                ) {
                    break;
                }
                emitted += 1;
            }
            Ok(emitted)
        }

        fn lookup_in(&self, _: NamespaceAccess<'_>, name: &NameKey) -> VfsResult<DirEntry> {
            let name = name.as_str();
            self.children
                .lock()
                .iter()
                .find_map(|(child_name, entry)| (child_name == name).then(|| entry.clone()))
                .ok_or(VfsError::NotFound)
        }

        fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
            Ok(self)
        }
    }

    impl NamespaceDirMutOps for MountTestDir {
        fn create_in(
            &self,
            _: &mut NamespaceWrite<'_>,
            slot: &CanonicalSlot<'_>,
            spec: CreateSpec<'_>,
            _: CreateAttr,
        ) -> NamespaceOutcome<InstallEffect> {
            let name = slot.key().as_str();
            if matches!(spec, CreateSpec::Symlink { .. }) {
                return NamespaceOutcome::rejected(InstallEffect::Unchanged, VfsError::Unsupported);
            }
            let entry = self.make_entry(name, spec.node_type());
            self.children.lock().push((name.into(), entry.clone()));
            NamespaceOutcome::committed(InstallEffect::Installed(entry))
        }
        fn unlink_in(
            &self,
            _: &mut NamespaceWrite<'_>,
            slot: &CanonicalSlot<'_>,
        ) -> NamespaceOutcome<RemoveEffect> {
            let mut children = self.children.lock();
            let index = children
                .iter()
                .position(|(name, _)| name == slot.key().as_str())
                .unwrap();
            children.remove(index);
            NamespaceOutcome::committed(RemoveEffect::Removed)
        }
    }

    fn test_metadata(inode: u64, node_type: NodeType) -> Metadata {
        Metadata {
            device: 0,
            inode,
            nlink: 1,
            mode: NodePermission::default(),
            node_type,
            uid: 0,
            gid: 0,
            size: 0,
            block_size: 4096,
            blocks: 0,
            rdev: DeviceId::default(),
            atime: FileTime::ZERO,
            mtime: FileTime::ZERO,
            ctime: FileTime::ZERO,
        }
    }

    fn new_root_entry(
        domain: &Arc<axfs_ng_vfs::VfsDomain>,
        inode: u64,
        child_dirs: &[&str],
    ) -> DirEntry {
        let filesystem = Arc::new(MountNodeFilesystem {
            domain: domain.clone(),
        });
        let root = DirEntry::new_dir(
            |weak| {
                DirNode::new(Arc::new(MountTestDir {
                    filesystem: filesystem.clone(),
                    inode,
                    self_ref: weak,
                    children: RawSpinLock::new_initialized(Vec::new()),
                    next_inode: AtomicU64::new(inode * 10),
                }))
            },
            Reference::root(),
        );
        let root_dir = root.as_dir().unwrap();
        for name in child_dirs {
            root_dir
                .create(
                    name,
                    CreateSpec::Directory,
                    CreateAttr::new(NodePermission::default(), 0, 0),
                )
                .unwrap();
        }
        root
    }

    fn new_fs(
        domain: &Arc<axfs_ng_vfs::VfsDomain>,
        name: &'static str,
        readonly: bool,
        inode: u64,
        child_dirs: &[&str],
    ) -> Filesystem {
        Filesystem::new(
            domain,
            Arc::new(MountTestFs {
                name,
                domain: domain.clone(),
                root: new_root_entry(domain, inode, child_dirs),
                readonly,
            }),
        )
    }

    let domain = axfs_ng_vfs::VfsDomain::new();
    let root_fs = new_fs(
        &domain,
        "rootfs",
        false,
        10,
        &["mnt", "bind", "move-target", "put-old"],
    );
    let root_mount = Mountpoint::new_root(&root_fs);
    let root = root_mount.root_location();
    assert!(root.is_root());
    assert!(root_mount.is_root());
    assert_eq!(root.metadata().unwrap().device, root_mount.device());
    assert!(!root_mount.mark_expired());
    assert!(root_mount.mark_expired());
    root_mount.clear_expired();
    assert!(!root_mount.mark_expired());

    root.create(
        "created",
        CreateSpec::Regular,
        CreateAttr::new(NodePermission::default(), 0, 0),
    )
    .unwrap();
    assert!(root.lookup_no_follow("created").unwrap().is_file());
    assert!(matches!(
        root.create_transient_mount_dir("transient", NodePermission::default(), 1, 2),
        Err(VfsError::InvalidInput)
    ));

    root_mount.set_readonly(true).unwrap();
    assert!(matches!(
        root.create(
            "blocked",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0)
        ),
        Err(VfsError::ReadOnlyFilesystem)
    ));
    let transient = root
        .create_transient_mount_dir("transient", NodePermission::default(), 1, 2)
        .unwrap();
    assert!(transient.is_dir());
    assert_eq!(transient.name(), "transient");
    assert_eq!(
        root.lookup_no_follow("transient").unwrap().inode(),
        transient.inode()
    );
    root_mount.set_readonly(false).unwrap();

    let child_fs = new_fs(&domain, "childfs", false, 20, &["put-old", "inside"]);
    let mnt = root.lookup_no_follow("mnt").unwrap();
    let before_mount = domain.namespace_epoch();
    assert!(
        root.lookup_cached_at("mnt", before_mount)
            .unwrap()
            .entry()
            .ptr_eq(mnt.entry())
    );
    let child_mount = mnt.mount(&child_fs).unwrap();
    assert!(root.lookup_cached_at("created", before_mount).is_none());
    assert!(
        root.lookup_cached_at("created", domain.namespace_epoch())
            .is_some()
    );
    let covered = root
        .lookup_cached_at("mnt", domain.namespace_epoch())
        .unwrap();
    assert!(covered.ptr_eq(&child_mount.root_location()));
    assert!(covered.has_stable_origin(&domain, domain.namespace_epoch()));
    assert!(!covered.has_stable_origin(&domain, before_mount));
    assert!(!covered.has_stable_origin(&axfs_ng_vfs::VfsDomain::new(), domain.namespace_epoch()));
    assert!(
        root.lookup_cached_at("transient", domain.namespace_epoch())
            .is_none()
    );
    assert!(mnt.is_mountpoint());
    assert_eq!(root_mount.children().len(), 1);
    assert!(matches!(mnt.mount(&child_fs), Err(VfsError::ResourceBusy)));

    let mounted_root = root.lookup_no_follow("mnt").unwrap();
    assert!(mounted_root.is_root_of_mount());
    assert_eq!(mounted_root.name(), "mnt");
    assert_eq!(
        mounted_root.metadata().unwrap().device,
        child_mount.device()
    );
    assert_eq!(mounted_root.absolute_path().unwrap().as_str(), "/mnt");

    let bind_target = root.lookup_no_follow("bind").unwrap();
    let bind_mount = bind_target
        .bind_mount(&child_mount.root_location(), true)
        .unwrap();
    assert_eq!(bind_mount.device(), child_mount.device());
    assert!(matches!(
        bind_target.bind_mount(&child_mount.root_location(), false),
        Err(VfsError::ResourceBusy)
    ));
    assert!(root.lookup_no_follow("bind").unwrap().is_root_of_mount());

    let bind_root = root.lookup_no_follow("bind").unwrap();
    let move_target = root.lookup_no_follow("move-target").unwrap();
    bind_root.move_mount(&move_target).unwrap();
    assert!(!bind_target.is_mountpoint());
    let moved_root = root.lookup_no_follow("move-target").unwrap();
    assert!(moved_root.is_root_of_mount());
    assert_eq!(moved_root.name(), "move-target");
    moved_root.detach_mount().unwrap();
    assert!(!move_target.is_mountpoint());

    let cloned_root = root_mount.clone_tree();
    assert!(cloned_root.is_root());
    assert_eq!(cloned_root.children().len(), root_mount.children().len());

    let put_old = mounted_root.lookup_no_follow("put-old").unwrap();
    root_mount
        .pivot_mount(mounted_root.mountpoint(), &put_old)
        .unwrap();
    assert!(mounted_root.mountpoint().is_root());
    assert!(!root_mount.is_root());
    assert_eq!(root_mount.location().unwrap().name(), "put-old");

    root_mount.root_location().unmount_all().unwrap();
}

#[derive(Debug)]
struct MoreNodeFilesystem {
    domain: Arc<axfs_ng_vfs::VfsDomain>,
}

impl axfs_ng_vfs::FilesystemOps for MoreNodeFilesystem {
    fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
        &self.domain
    }
    fn name(&self) -> &str {
        "more-nodefs"
    }

    fn root_dir(&self) -> axfs_ng_vfs::DirEntry {
        panic!("root_dir is not used through standalone node references")
    }

    fn stat(&self) -> axfs_ng_vfs::VfsResult<axfs_ng_vfs::StatFs> {
        Err(axfs_ng_vfs::VfsError::Unsupported)
    }
}

#[derive(Debug)]
struct MoreTestFs {
    domain: Arc<axfs_ng_vfs::VfsDomain>,
    name: &'static str,
    root: axfs_ng_vfs::DirEntry,
    readonly: bool,
}

impl axfs_ng_vfs::FilesystemOps for MoreTestFs {
    fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
        &self.domain
    }
    fn name(&self) -> &str {
        self.name
    }

    fn is_readonly(&self) -> bool {
        self.readonly
    }

    fn root_dir(&self) -> axfs_ng_vfs::DirEntry {
        self.root.clone()
    }

    fn stat(&self) -> axfs_ng_vfs::VfsResult<axfs_ng_vfs::StatFs> {
        Ok(axfs_ng_vfs::StatFs {
            fs_type: 0xF500,
            block_size: 4096,
            blocks: 64,
            blocks_free: 32,
            blocks_available: 31,
            file_count: 16,
            free_file_count: 8,
            name_length: 255,
            fragment_size: 4096,
        })
    }
}

#[derive(Debug)]
struct MoreTestFile {
    filesystem: Arc<MoreNodeFilesystem>,
    inode: u64,
    symlink: Option<String>,
}

impl axfs_ng_vfs::NodeOps for MoreTestFile {
    fn inode(&self) -> u64 {
        self.inode
    }

    fn metadata(&self) -> axfs_ng_vfs::VfsResult<axfs_ng_vfs::Metadata> {
        let mut metadata = more_metadata(
            self.inode,
            if self.symlink.is_some() {
                axfs_ng_vfs::NodeType::Symlink
            } else {
                axfs_ng_vfs::NodeType::RegularFile
            },
        );
        metadata.size = self
            .symlink
            .as_ref()
            .map_or(0, |target| target.len() as u64);
        Ok(metadata)
    }

    fn update_metadata(&self, _update: axfs_ng_vfs::MetadataUpdate) -> axfs_ng_vfs::VfsResult<()> {
        Ok(())
    }

    fn filesystem(&self) -> &dyn axfs_ng_vfs::FilesystemOps {
        &*self.filesystem
    }

    fn sync(&self, _data_only: bool) -> axfs_ng_vfs::VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl axfs_ng_vfs::SymlinkOps for MoreTestFile {
    fn read_link(&self) -> axfs_ng_vfs::VfsResult<String> {
        self.symlink
            .clone()
            .ok_or(axfs_ng_vfs::VfsError::InvalidData)
    }
}

impl axfs_ng_vfs::RegularFileOps for MoreTestFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> axfs_ng_vfs::VfsResult<usize> {
        let Some(target) = self.symlink.as_deref() else {
            return Ok(0);
        };
        let start = offset as usize;
        if start >= target.len() {
            return Ok(0);
        }
        let bytes = target.as_bytes();
        let copied = buf.len().min(bytes.len() - start);
        buf[..copied].copy_from_slice(&bytes[start..start + copied]);
        Ok(copied)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> axfs_ng_vfs::VfsResult<usize> {
        Err(axfs_ng_vfs::VfsError::ReadOnlyFilesystem)
    }

    fn append(&self, _buf: &[u8]) -> axfs_ng_vfs::VfsResult<(usize, u64)> {
        Err(axfs_ng_vfs::VfsError::ReadOnlyFilesystem)
    }

    fn set_len(&self, _len: u64) -> axfs_ng_vfs::VfsResult<()> {
        Err(axfs_ng_vfs::VfsError::ReadOnlyFilesystem)
    }
}

struct MoreTestDir {
    filesystem: Arc<MoreNodeFilesystem>,
    inode: u64,
    self_ref: axfs_ng_vfs::WeakDirEntry,
    children: axfs_ng_vfs::RawSpinLock<Vec<(String, axfs_ng_vfs::DirEntry)>>,
    next_inode: AtomicU64,
}

impl MoreTestDir {
    fn parent(&self) -> Option<axfs_ng_vfs::DirEntry> {
        self.self_ref.upgrade()
    }

    fn make_entry(&self, name: &str, node_type: axfs_ng_vfs::NodeType) -> axfs_ng_vfs::DirEntry {
        let inode = self.next_inode.fetch_add(1, Ordering::AcqRel);
        match node_type {
            axfs_ng_vfs::NodeType::Directory => axfs_ng_vfs::DirEntry::new_dir(
                |weak| {
                    axfs_ng_vfs::DirNode::new(Arc::new(MoreTestDir {
                        filesystem: self.filesystem.clone(),
                        inode,
                        self_ref: weak,
                        children: axfs_ng_vfs::RawSpinLock::new_initialized(Vec::new()),
                        next_inode: AtomicU64::new(inode * 10),
                    }))
                },
                axfs_ng_vfs::Reference::new(self.parent(), name.into()),
            ),
            axfs_ng_vfs::NodeType::Symlink => axfs_ng_vfs::DirEntry::new_symlink(
                Arc::new(MoreTestFile {
                    filesystem: self.filesystem.clone(),
                    inode,
                    symlink: Some("/target".into()),
                }),
                axfs_ng_vfs::Reference::new(self.parent(), name.into()),
            ),
            _ => {
                let file = axfs_ng_vfs::FileNode::new(Arc::new(MoreTestFile {
                    filesystem: self.filesystem.clone(),
                    inode,
                    symlink: None,
                }));
                leaf_entry(
                    file,
                    node_type,
                    axfs_ng_vfs::Reference::new(self.parent(), name.into()),
                )
            }
        }
    }

    fn remove_child(&self, name: &str) -> axfs_ng_vfs::VfsResult<axfs_ng_vfs::DirEntry> {
        let mut children = self.children.lock();
        let Some(index) = children
            .iter()
            .position(|(child_name, _)| child_name == name)
        else {
            return Err(axfs_ng_vfs::VfsError::NotFound);
        };
        Ok(children.remove(index).1)
    }
}

impl axfs_ng_vfs::NodeOps for MoreTestDir {
    fn inode(&self) -> u64 {
        self.inode
    }

    fn metadata(&self) -> axfs_ng_vfs::VfsResult<axfs_ng_vfs::Metadata> {
        Ok(more_metadata(self.inode, axfs_ng_vfs::NodeType::Directory))
    }

    fn update_metadata(&self, _update: axfs_ng_vfs::MetadataUpdate) -> axfs_ng_vfs::VfsResult<()> {
        Ok(())
    }

    fn filesystem(&self) -> &dyn axfs_ng_vfs::FilesystemOps {
        &*self.filesystem
    }

    fn sync(&self, _data_only: bool) -> axfs_ng_vfs::VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl axfs_ng_vfs::DirNodeOps for MoreTestDir {
    fn read_dir(
        &self,
        cursor: axfs_ng_vfs::DirectoryCursor,
        sink: &mut dyn axfs_ng_vfs::DirEntrySink,
    ) -> axfs_ng_vfs::VfsResult<usize> {
        let children = self.children.lock();
        let mut entries = Vec::new();
        entries.push((".".into(), self.inode, axfs_ng_vfs::NodeType::Directory));
        entries.push(("..".into(), self.inode, axfs_ng_vfs::NodeType::Directory));
        for (name, entry) in children.iter() {
            entries.push((name.clone(), entry.inode(), entry.node_type()));
        }

        let mut emitted = 0;
        for (index, (name, inode, node_type)) in entries.into_iter().enumerate() {
            if index < cursor.offset() as usize {
                continue;
            }
            if !sink.accept(
                name.as_bytes(),
                inode,
                node_type,
                axfs_ng_vfs::DirectoryCursor::new(index as u64 + 1),
            ) {
                break;
            }
            emitted += 1;
        }
        Ok(emitted)
    }

    fn lookup_in(
        &self,
        _: NamespaceAccess<'_>,
        name: &NameKey,
    ) -> axfs_ng_vfs::VfsResult<axfs_ng_vfs::DirEntry> {
        let name = name.as_str();
        self.children
            .lock()
            .iter()
            .find_map(|(child_name, entry)| (child_name == name).then(|| entry.clone()))
            .ok_or(axfs_ng_vfs::VfsError::NotFound)
    }

    fn namespace_mut_ops(&self) -> axfs_ng_vfs::VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }
}

impl NamespaceDirMutOps for MoreTestDir {
    fn create_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        _: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let name = slot.key().as_str();
        let entry = if let CreateSpec::Symlink { target } = spec {
            let inode = self.next_inode.fetch_add(1, Ordering::AcqRel);
            axfs_ng_vfs::DirEntry::new_symlink(
                Arc::new(MoreTestFile {
                    filesystem: self.filesystem.clone(),
                    inode,
                    symlink: Some(target.into()),
                }),
                axfs_ng_vfs::Reference::new(self.parent(), name.into()),
            )
        } else {
            self.make_entry(name, spec.node_type())
        };
        self.children.lock().push((name.into(), entry.clone()));
        NamespaceOutcome::committed(InstallEffect::Installed(entry))
    }
    fn link_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        node: &axfs_ng_vfs::DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        let name = slot.key().as_str();
        let reference = axfs_ng_vfs::Reference::new(self.parent(), name.into());
        let entry = if node.node_type() == axfs_ng_vfs::NodeType::Symlink {
            axfs_ng_vfs::DirEntry::new_symlink(node.as_symlink().unwrap().clone(), reference)
        } else {
            leaf_entry(node.as_file().unwrap().clone(), node.node_type(), reference)
        };
        self.children.lock().push((name.into(), entry.clone()));
        NamespaceOutcome::committed(InstallEffect::Installed(entry))
    }
    fn unlink_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let mut children = self.children.lock();
        let index = children
            .iter()
            .position(|(name, _)| name == slot.key().as_str())
            .unwrap();
        children.remove(index);
        NamespaceOutcome::committed(RemoveEffect::Removed)
    }
    fn rename_in(
        &self,
        _: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: axfs_ng_vfs::RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        assert_eq!(options, axfs_ng_vfs::RenameOptions::REPLACE);
        let dst = target.directory().downcast::<Self>().unwrap();
        let entry = self.remove_child(source.key().as_str()).unwrap();
        if target.entry().is_some() {
            dst.remove_child(target.key().as_str()).unwrap();
        }
        dst.children
            .lock()
            .push((target.key().as_str().into(), entry));
        NamespaceOutcome::committed(RenameEffect {
            source: SlotAfter::Absent,
            target: SlotAfter::Source,
        })
    }
}

fn more_metadata(inode: u64, node_type: axfs_ng_vfs::NodeType) -> axfs_ng_vfs::Metadata {
    axfs_ng_vfs::Metadata {
        device: 0,
        inode,
        nlink: 1,
        mode: axfs_ng_vfs::NodePermission::default(),
        node_type,
        uid: 0,
        gid: 0,
        size: 0,
        block_size: 4096,
        blocks: 0,
        rdev: axfs_ng_vfs::DeviceId::default(),
        atime: FileTime::ZERO,
        mtime: FileTime::ZERO,
        ctime: FileTime::ZERO,
    }
}

fn new_more_root(
    domain: &Arc<axfs_ng_vfs::VfsDomain>,
    inode: u64,
    child_dirs: &[&str],
    child_files: &[&str],
) -> axfs_ng_vfs::DirEntry {
    let filesystem = Arc::new(MoreNodeFilesystem {
        domain: domain.clone(),
    });
    let root = axfs_ng_vfs::DirEntry::new_dir(
        |weak| {
            axfs_ng_vfs::DirNode::new(Arc::new(MoreTestDir {
                filesystem: filesystem.clone(),
                inode,
                self_ref: weak,
                children: axfs_ng_vfs::RawSpinLock::new_initialized(Vec::new()),
                next_inode: AtomicU64::new(inode * 10),
            }))
        },
        axfs_ng_vfs::Reference::root(),
    );
    let root_dir = root.as_dir().unwrap();
    for name in child_dirs {
        root_dir
            .create(
                name,
                CreateSpec::Directory,
                CreateAttr::new(axfs_ng_vfs::NodePermission::default(), 0, 0),
            )
            .unwrap();
    }
    for name in child_files {
        root_dir
            .create(
                name,
                CreateSpec::Regular,
                CreateAttr::new(axfs_ng_vfs::NodePermission::default(), 0, 0),
            )
            .unwrap();
    }
    root
}

fn new_more_fs(
    domain: &Arc<axfs_ng_vfs::VfsDomain>,
    name: &'static str,
    readonly: bool,
    inode: u64,
    child_dirs: &[&str],
    child_files: &[&str],
) -> axfs_ng_vfs::Filesystem {
    axfs_ng_vfs::Filesystem::new(
        domain,
        Arc::new(MoreTestFs {
            name,
            domain: domain.clone(),
            root: new_more_root(domain, inode, child_dirs, child_files),
            readonly,
        }),
    )
}

#[test]
fn independent_domains_reject_cross_domain_mounts() {
    use axfs_ng_vfs::{DetachedMount, MountOptions, Mountpoint, VfsDomain, VfsError};

    let first = VfsDomain::new();
    let second = VfsDomain::new();
    let first_fs = new_more_fs(&first, "first", false, 100, &["target"], &[]);
    let second_fs = new_more_fs(&second, "second", false, 200, &[], &[]);
    let root = Mountpoint::new_root(&first_fs);
    let detached_handle = DetachedMount::new(&second_fs, "second", MountOptions::default());
    let detached = detached_handle.root_location().mountpoint().clone();
    let target = root.root_location().lookup_no_follow("target").unwrap();

    assert!(matches!(
        target.mount(&second_fs),
        Err(VfsError::CrossesDevices)
    ));
    assert!(matches!(
        target.bind_mount(&detached.root_location(), false),
        Err(VfsError::CrossesDevices)
    ));
    assert_eq!(
        detached_handle.attach(&target),
        Err(VfsError::CrossesDevices)
    );
    root.set_shared();
    assert_eq!(
        detached.join_shared_group(&root),
        Err(VfsError::CrossesDevices)
    );
    assert!(root.children().is_empty());
    assert!(detached.is_root());
    assert!(!detached.is_shared());

    let same_domain = new_more_fs(&first, "peer", false, 300, &[], &[]);
    let peer = Mountpoint::new_root(&same_domain);
    peer.join_shared_group(&root).unwrap();
    assert_eq!(peer.peer_group_id(), root.peer_group_id());
}

#[test]
fn axfs_ng_vfs_shared_mount_propagation_rules_hold() {
    use axfs_ng_vfs::{Mountpoint, NodePermission, VfsError};

    let domain = axfs_ng_vfs::VfsDomain::new();
    let source_fs = new_more_fs(&domain, "source-root", false, 100, &["target", "left"], &[]);
    let peer_fs = new_more_fs(&domain, "peer-root", false, 200, &["target", "left"], &[]);
    let slave_fs = new_more_fs(&domain, "slave-root", false, 300, &["target", "left"], &[]);
    let child_fs = new_more_fs(&domain, "child", false, 400, &["inside"], &["leaf"]);

    let source_mount = Mountpoint::new_root(&source_fs);
    let peer_mount = Mountpoint::new_root(&peer_fs);
    let slave_mount = Mountpoint::new_root(&slave_fs);
    source_mount.set_shared();
    peer_mount.join_shared_group(&source_mount).unwrap();
    slave_mount.join_shared_group(&source_mount).unwrap();
    slave_mount.set_slave();

    assert!(source_mount.is_shared());
    assert!(peer_mount.is_shared());
    assert!(slave_mount.is_slave());

    let source_root = source_mount.root_location();
    let peer_root = peer_mount.root_location();
    let slave_root = slave_mount.root_location();
    let source_target = source_root.lookup_no_follow("target").unwrap();
    let peer_target = peer_root.lookup_no_follow("target").unwrap();
    let slave_target = slave_root.lookup_no_follow("target").unwrap();
    let child_mount = source_target.mount(&child_fs).unwrap();

    assert!(source_target.is_mountpoint());
    assert!(peer_target.is_mountpoint());
    assert!(slave_target.is_mountpoint());
    assert_eq!(
        source_root
            .lookup_no_follow("target")
            .unwrap()
            .mountpoint()
            .device(),
        child_mount.device()
    );
    assert_eq!(
        peer_root
            .lookup_no_follow("target")
            .unwrap()
            .mountpoint()
            .device(),
        child_mount.device()
    );
    assert_eq!(
        slave_root
            .lookup_no_follow("target")
            .unwrap()
            .mountpoint()
            .device(),
        child_mount.device()
    );
    assert_eq!(
        peer_root
            .lookup_no_follow("target")
            .unwrap()
            .absolute_path()
            .unwrap()
            .as_str(),
        "/target"
    );
    assert!(
        peer_root
            .lookup_no_follow("target")
            .unwrap()
            .is_root_of_mount()
    );
    assert!(
        slave_root
            .lookup_no_follow("target")
            .unwrap()
            .is_root_of_mount()
    );

    assert!(matches!(
        source_target.create(
            "blocked",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0)
        ),
        Err(VfsError::ReadOnlyFilesystem) | Ok(_)
    ));
}

#[test]
fn file_bind_anchor_does_not_keep_its_containing_mount_alive() {
    use axfs_ng_vfs::Mountpoint;

    let domain = axfs_ng_vfs::VfsDomain::new();
    let fs = new_more_fs(&domain, "files", false, 100, &[], &["source", "target"]);
    let parent = Mountpoint::new_root(&fs);
    let root = parent.root_location();
    let source = root.lookup_no_follow("source").unwrap();
    let target = root.lookup_no_follow("target").unwrap();
    let bound = target.bind_mount(&source, false).unwrap();
    let visible = root.lookup_no_follow("target").unwrap();
    assert!(visible.ptr_eq(&bound.root_location()));
    assert!(visible.entry().ptr_eq(source.entry()));
    assert_eq!(visible.name(), "target");
    assert!(visible.parent().unwrap().ptr_eq(&root));
    assert_eq!(visible.absolute_path().unwrap().as_str(), "/target");

    // A bind root has its own stack slot, even when its backing dentry is
    // not a filesystem root. A tree copy must rebase both attachments.
    let stacked = visible.bind_mount(&target, false).unwrap();
    assert!(
        root.lookup_no_follow("target")
            .unwrap()
            .ptr_eq(&stacked.root_location())
    );
    let copy = parent.clone_tree();
    let copy_root = copy.root_location();
    let copied_stack = copy_root.lookup_no_follow("target").unwrap();
    assert!(copied_stack.entry().ptr_eq(target.entry()));
    assert_eq!(
        copied_stack.path_from(&copy_root).unwrap().as_str(),
        "/target"
    );
    assert!(copied_stack.parent().unwrap().ptr_eq(&copy_root));
    copied_stack.unmount().unwrap();
    assert!(
        copy_root
            .lookup_no_follow("target")
            .unwrap()
            .entry()
            .ptr_eq(source.entry())
    );
    assert!(
        root.lookup_no_follow("target")
            .unwrap()
            .ptr_eq(&stacked.root_location())
    );
    stacked.root_location().unmount().unwrap();

    // A reference to the bound file is independent of ownership of the
    // containing mount tree; the file survives loss of the root.
    let retired = Arc::downgrade(&parent);
    drop((parent, root, source, target));
    let leaked = retired.upgrade();
    if leaked.is_some() {
        visible.detach_mount().unwrap();
    }
    assert!(
        leaked.is_none(),
        "the file bind retained its containing mount"
    );
    assert!(bound.location().is_none());
    assert!(visible.parent().is_none());
    assert!(visible.check_is_file().is_ok());
}

#[test]
fn detached_file_mount_propagates_only_after_all_targets_are_validated() {
    use axfs_ng_vfs::{Mountpoint, VfsError};

    let domain = axfs_ng_vfs::VfsDomain::new();
    let files = new_more_fs(
        &domain,
        "files",
        false,
        100,
        &[],
        &["source", "target", "later"],
    );
    let directories = new_more_fs(&domain, "directories", false, 200, &["target"], &[]);
    let source = Mountpoint::new_root(&files);
    let peer = Mountpoint::new_root(&files);
    let mismatched = Mountpoint::new_root(&directories);
    source.set_shared();
    mismatched.join_shared_group(&source).unwrap();
    peer.join_shared_group(&source).unwrap();

    let from = source.root_location().lookup_no_follow("source").unwrap();
    let target = source.root_location().lookup_no_follow("target").unwrap();
    let peer_target = peer.root_location().lookup_no_follow("target").unwrap();
    let anonymous_target = target.clone_detached_mount(false).unwrap();
    let detached = from.clone_detached_mount(false).unwrap();

    assert_eq!(detached.attach(&target), Err(VfsError::NotADirectory));
    assert!(!target.is_mountpoint());
    assert!(!peer_target.is_mountpoint());
    assert!(mismatched.children().is_empty());
    assert!(detached.root_location().mountpoint().is_root());

    mismatched.set_private();
    detached.attach(&target).unwrap();
    for parent in [&source, &peer] {
        let mounted = parent.root_location().lookup_no_follow("target").unwrap();
        assert!(mounted.is_root_of_mount());
        assert!(mounted.entry().ptr_eq(from.entry()));
    }
    assert!(
        anonymous_target
            .root_location()
            .resolve_mountpoint()
            .entry()
            .ptr_eq(target.entry()),
        "an anonymous peer keeps its original file view until attachment"
    );

    let later_target = source.root_location().lookup_no_follow("later").unwrap();
    let later = from.clone_detached_mount(false).unwrap();
    later.attach(&later_target).unwrap();
    for parent in [&source, &peer] {
        let mounted = parent.root_location().lookup_no_follow("later").unwrap();
        assert!(mounted.is_root_of_mount());
        assert!(mounted.entry().ptr_eq(from.entry()));
    }
    later_target.resolve_mountpoint().detach_mount().unwrap();
    drop(later);
    drop(detached);
    target.resolve_mountpoint().detach_mount().unwrap();
    assert!(!peer_target.is_mountpoint());
}

#[test]
fn shared_subdirectory_bind_receives_only_mounts_below_its_root() {
    use axfs_ng_vfs::{Mountpoint, VfsDomain};

    let domain = VfsDomain::new();
    let fs = new_more_fs(&domain, "shared", false, 100, &["user", "other"], &[]);
    let outer = new_more_fs(&domain, "outer", false, 200, &["bind"], &[]);
    let inner = new_more_fs(&domain, "inner", false, 300, &[], &[]);
    let root = Mountpoint::new_root(&fs);
    let destination = Mountpoint::new_root(&outer);
    root.set_shared();
    let source = root.root_location();
    let user = source.lookup_no_follow("user").unwrap();
    user.entry()
        .as_dir()
        .unwrap()
        .create(
            "session",
            CreateSpec::Directory,
            CreateAttr::new(axfs_ng_vfs::NodePermission::default(), 0, 0),
        )
        .unwrap();
    let bound = destination
        .root_location()
        .lookup_no_follow("bind")
        .unwrap()
        .bind_mount(&user, false)
        .unwrap();
    let alias = bound.root_location();
    let outside = source
        .lookup_no_follow("other")
        .unwrap()
        .mount(&inner)
        .unwrap();
    assert!(bound.children().is_empty());
    let target = user.lookup_no_follow("session").unwrap();
    let mounted = target.mount(&inner).unwrap();
    let counterpart = alias.lookup_no_follow("session").unwrap();
    assert!(counterpart.is_root_of_mount());
    assert_eq!(counterpart.mountpoint().device(), mounted.device());
    mounted.root_location().unmount().unwrap();
    assert!(bound.children().is_empty());
    outside.root_location().unmount().unwrap();
}

#[test]
fn axfs_ng_vfs_bind_mount_propagation_and_unbindable_rules_hold() {
    use axfs_ng_vfs::{Mountpoint, VfsError};

    let domain = axfs_ng_vfs::VfsDomain::new();
    let source_fs = new_more_fs(&domain, "bind-source", false, 500, &["sub", "skip"], &[]);
    let target_fs = new_more_fs(
        &domain,
        "bind-target",
        false,
        600,
        &["bind", "recursive"],
        &[],
    );
    let nested_fs = new_more_fs(&domain, "nested", false, 700, &["deep"], &[]);
    let skipped_fs = new_more_fs(&domain, "skipped", false, 800, &["hidden"], &[]);

    let source_mount = Mountpoint::new_root(&source_fs);
    let source_root = source_mount.root_location();
    let nested_mount = source_root
        .lookup_no_follow("sub")
        .unwrap()
        .mount(&nested_fs)
        .unwrap();
    let skipped_mount = source_root
        .lookup_no_follow("skip")
        .unwrap()
        .mount(&skipped_fs)
        .unwrap();
    skipped_mount.set_unbindable();
    assert!(skipped_mount.is_unbindable());

    let target_mount = Mountpoint::new_root(&target_fs);
    let target_root = target_mount.root_location();
    let bind_mount = target_root
        .lookup_no_follow("recursive")
        .unwrap()
        .bind_mount(&source_root, true)
        .unwrap();
    assert_eq!(bind_mount.device(), source_mount.device());
    assert_eq!(bind_mount.children().len(), 1);
    let bound_root = target_root.lookup_no_follow("recursive").unwrap();
    assert!(
        bound_root
            .lookup_no_follow("sub")
            .unwrap()
            .is_root_of_mount()
    );
    assert!(
        !bound_root
            .lookup_no_follow("skip")
            .unwrap()
            .is_root_of_mount()
    );
    assert_eq!(
        bound_root
            .lookup_no_follow("sub")
            .unwrap()
            .mountpoint()
            .device(),
        nested_mount.device()
    );

    source_mount.set_shared();
    let shared_target_fs = new_more_fs(&domain, "shared-bind-target", false, 900, &["bind"], &[]);
    let shared_target_mount = Mountpoint::new_root(&shared_target_fs);
    let shared_bind = shared_target_mount
        .root_location()
        .lookup_no_follow("bind")
        .unwrap()
        .bind_mount(&source_root, false)
        .unwrap();
    assert!(shared_bind.is_shared());

    shared_bind.set_slave();
    assert!(shared_bind.is_slave());
    let slave_target_fs = new_more_fs(&domain, "slave-bind-target", false, 1000, &["bind"], &[]);
    let slave_target_mount = Mountpoint::new_root(&slave_target_fs);
    let slave_bind = slave_target_mount
        .root_location()
        .lookup_no_follow("bind")
        .unwrap()
        .bind_mount(
            &shared_target_mount
                .root_location()
                .lookup_no_follow("bind")
                .unwrap(),
            false,
        )
        .unwrap();
    assert!(slave_bind.is_slave());

    assert!(matches!(
        target_root
            .lookup_no_follow("bind")
            .unwrap()
            .bind_mount(&skipped_mount.root_location(), false),
        Err(VfsError::InvalidInput)
    ));
}

#[test]
fn axfs_ng_vfs_mount_move_detach_and_error_rules_hold() {
    use axfs_ng_vfs::{Mountpoint, NodePermission, VfsError};

    let domain = axfs_ng_vfs::VfsDomain::new();
    let root_fs = new_more_fs(
        &domain,
        "move-root",
        false,
        1100,
        &["first", "second", "plain", "nested-target"],
        &["file-target"],
    );
    let child_fs = new_more_fs(&domain, "move-child", false, 1200, &["inner"], &[]);
    let busy_fs = new_more_fs(&domain, "busy-child", false, 1250, &[], &[]);
    let root_mount = Mountpoint::new_root(&root_fs);
    let root = root_mount.root_location();
    let child_mount = root
        .lookup_no_follow("first")
        .unwrap()
        .mount(&child_fs)
        .unwrap();
    let busy_target = root.lookup_no_follow("nested-target").unwrap();
    busy_target.mount(&busy_fs).unwrap();
    let child_root = root.lookup_no_follow("first").unwrap();

    assert!(matches!(
        root.lookup_no_follow("plain")
            .unwrap()
            .move_mount(&root.lookup_no_follow("second").unwrap()),
        Err(VfsError::InvalidInput)
    ));
    assert!(matches!(
        child_root.move_mount(&busy_target),
        Err(VfsError::ResourceBusy)
    ));
    assert!(matches!(
        child_root.move_mount(&child_root.lookup_no_follow("inner").unwrap()),
        Err(VfsError::FilesystemLoop)
    ));
    assert!(matches!(
        child_root.move_mount(&root.lookup_no_follow("file-target").unwrap()),
        Err(VfsError::NotADirectory)
    ));

    child_root
        .move_mount(&root.lookup_no_follow("second").unwrap())
        .unwrap();
    assert!(!root.lookup_no_follow("first").unwrap().is_root_of_mount());
    let moved = root.lookup_no_follow("second").unwrap();
    assert!(moved.is_root_of_mount());
    assert_eq!(moved.mountpoint().device(), child_mount.device());
    assert_eq!(moved.name(), "second");
    assert_eq!(
        moved.parent().unwrap().absolute_path().unwrap().as_str(),
        "/"
    );
    moved.detach_mount().unwrap();
    assert!(!root.lookup_no_follow("second").unwrap().is_root_of_mount());

    let readonly_fs = new_more_fs(&domain, "readonly-root", true, 1300, &["mnt"], &["file"]);
    let readonly_mount = Mountpoint::new_root(&readonly_fs);
    let readonly_root = readonly_mount.root_location();
    assert!(readonly_root.is_readonly());
    assert!(matches!(
        readonly_root.update_metadata(axfs_ng_vfs::MetadataUpdate::default()),
        Err(VfsError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        readonly_root.create(
            "new",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::default(), 0, 0)
        ),
        Err(VfsError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        readonly_root.link("linked", &root.lookup_no_follow("plain").unwrap()),
        Err(VfsError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        readonly_root.rename("file", &readonly_root, "renamed"),
        Err(VfsError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        readonly_root.unlink("file", false),
        Err(VfsError::ReadOnlyFilesystem)
    ));
}

#[test]
fn axfs_ng_vfs_location_link_rename_and_transient_rules_hold() {
    use axfs_ng_vfs::{Mountpoint, NodePermission, VfsError};

    let domain = axfs_ng_vfs::VfsDomain::new();
    let left_fs = new_more_fs(
        &domain,
        "left-root",
        false,
        1400,
        &["dir", "other", "mount-target"],
        &["file", "replace"],
    );
    let right_fs = new_more_fs(&domain, "right-root", false, 1500, &["dir"], &["file"]);
    let mounted_fs = new_more_fs(&domain, "mounted-root", false, 1600, &["inside"], &[]);
    let left_mount = Mountpoint::new_root(&left_fs);
    let right_mount = Mountpoint::new_root(&right_fs);
    let left_root = left_mount.root_location();
    let right_root = right_mount.root_location();

    let file = left_root.lookup_no_follow("file").unwrap();
    let linked = left_root.link("linked", &file).unwrap();
    assert_eq!(linked.name(), "linked");
    assert!(left_root.lookup_no_follow("linked").unwrap().is_file());
    assert!(matches!(
        left_root.link("cross", &right_root.lookup_no_follow("file").unwrap()),
        Err(VfsError::CrossesDevices)
    ));

    left_root.rename("linked", &left_root, "renamed").unwrap();
    assert!(
        left_root
            .lookup_no_follow("renamed")
            .unwrap()
            .ptr_eq(&linked)
    );
    assert!(matches!(
        left_root.lookup_no_follow("linked"),
        Err(VfsError::NotFound)
    ));
    assert!(left_root.lookup_no_follow("renamed").unwrap().is_file());
    left_root.rename("renamed", &left_root, "replace").unwrap();
    assert!(left_root.lookup_no_follow("replace").unwrap().is_file());
    assert!(matches!(
        left_root.rename("dir", &left_root, "replace"),
        Err(VfsError::NotADirectory)
    ));
    assert!(matches!(
        left_root.rename("file", &right_root, "cross"),
        Err(VfsError::CrossesDevices)
    ));

    let dir = left_root.lookup_no_follow("dir").unwrap();
    let subdir = dir
        .create(
            "child",
            CreateSpec::Directory,
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    assert!(matches!(
        left_root.rename("dir", &subdir, "loop"),
        Err(VfsError::InvalidInput)
    ));

    let link = left_root
        .create(
            "new-link",
            CreateSpec::Symlink {
                target: "/typed-target",
            },
            CreateAttr::new(NodePermission::default(), 0, 0),
        )
        .unwrap();
    assert_eq!(link.read_link().unwrap(), "/typed-target");

    left_root
        .lookup_no_follow("mount-target")
        .unwrap()
        .mount(&mounted_fs)
        .unwrap();
    let mounted = left_root.lookup_no_follow("mount-target").unwrap();
    assert!(mounted.is_root_of_mount());
    assert_eq!(
        mounted.lookup_no_follow(".").unwrap().inode(),
        mounted.inode()
    );
    assert_eq!(
        mounted
            .lookup_no_follow("..")
            .unwrap()
            .absolute_path()
            .unwrap()
            .as_str(),
        "/"
    );

    let readonly_fs = new_more_fs(
        &domain,
        "transient-root",
        true,
        1700,
        &["existing"],
        &["file"],
    );
    let readonly_mount = Mountpoint::new_root(&readonly_fs);
    let readonly_root = readonly_mount.root_location();
    let existing = readonly_root
        .create_transient_mount_dir("existing", NodePermission::default(), 1, 2)
        .unwrap();
    assert!(existing.is_dir());
    let transient = readonly_root
        .create_transient_mount_dir("file", NodePermission::default(), 1, 2)
        .unwrap();
    assert!(transient.is_dir());
    assert_eq!(transient.name(), "file");
    assert!(matches!(
        readonly_root.create_transient_mount_dir("bad/name", NodePermission::default(), 1, 2),
        Err(VfsError::InvalidInput)
    ));
}

#[test]
fn axfs_ng_vfs_policy_create_link_and_rename_hooks_guard_mutations() {
    use core::sync::atomic::{AtomicBool, Ordering};

    use axfs_ng_vfs::{
        AccessPolicy, Location, Mountpoint, NodePermission, NodeType, RenameOptions, VfsError,
        VfsResult,
    };

    struct Policy {
        deny_create: bool,
        deny_same_dir_link: bool,
        deny_replace_rename: bool,
        deny_exchange: bool,
        saw_none_parent: AtomicBool,
        saw_link_source_regular: AtomicBool,
        saw_replace_target_regular: AtomicBool,
        saw_exchange_dir_target: AtomicBool,
    }
    impl Policy {
        fn new() -> Self {
            Self {
                deny_create: false,
                deny_same_dir_link: false,
                deny_replace_rename: false,
                deny_exchange: false,
                saw_none_parent: AtomicBool::new(false),
                saw_link_source_regular: AtomicBool::new(false),
                saw_replace_target_regular: AtomicBool::new(false),
                saw_exchange_dir_target: AtomicBool::new(false),
            }
        }
    }
    impl AccessPolicy for Policy {
        fn check_access(&self, _: &Location, _: NodePermission) -> VfsResult<()> {
            Ok(())
        }
        fn check_create(&self, _: &Location, _: CreateSpec<'_>) -> VfsResult<()> {
            if self.deny_create {
                Err(VfsError::PermissionDenied)
            } else {
                Ok(())
            }
        }
        fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
            Ok(())
        }
        fn check_link(&self, source: &Location, destination_dir: &Location) -> VfsResult<()> {
            if source.node_type() == NodeType::RegularFile {
                self.saw_link_source_regular.store(true, Ordering::Relaxed);
            }
            let Some(source_parent) = source.parent() else {
                self.saw_none_parent.store(true, Ordering::Relaxed);
                return Err(VfsError::CrossesDevices);
            };
            if !source_parent.ptr_eq(destination_dir) {
                return Err(VfsError::CrossesDevices);
            }
            if self.deny_same_dir_link {
                return Err(VfsError::PermissionDenied);
            }
            Ok(())
        }
        fn check_rename(
            &self,
            source_dir: &Location,
            _source: &Location,
            target_dir: &Location,
            target: Option<&Location>,
            options: RenameOptions,
        ) -> VfsResult<()> {
            if !source_dir.ptr_eq(target_dir) {
                return Err(VfsError::CrossesDevices);
            }
            if options.exchange() {
                if target.is_some_and(|loc| loc.node_type() == NodeType::Directory) {
                    self.saw_exchange_dir_target.store(true, Ordering::Relaxed);
                }
                if self.deny_exchange {
                    return Err(VfsError::PermissionDenied);
                }
            } else if let Some(target) = target {
                if target.node_type() == NodeType::RegularFile {
                    self.saw_replace_target_regular
                        .store(true, Ordering::Relaxed);
                }
                if self.deny_replace_rename {
                    return Err(VfsError::PermissionDenied);
                }
            }
            Ok(())
        }
    }

    let domain = axfs_ng_vfs::VfsDomain::new();
    let fs = new_more_fs(&domain, "policy-root", false, 1800, &["src", "dst"], &[]);
    let root = Mountpoint::new_root(&fs).root_location();
    let src = root.lookup_no_follow("src").unwrap();
    let dst = root.lookup_no_follow("dst").unwrap();
    let attr = CreateAttr::new(NodePermission::default(), 0, 0);
    let item = src.create("item", CreateSpec::Regular, attr).unwrap();
    let existing_target = src.create("victim", CreateSpec::Regular, attr).unwrap();
    let exchange_dir = src.create("swapdir", CreateSpec::Directory, attr).unwrap();

    let mut deny_create = Policy::new();
    deny_create.deny_create = true;
    {
        let mut txn = domain.write_namespace();
        let outcome = src
            .create_checked_in(&mut txn, "blocked", CreateSpec::Regular, attr, &deny_create)
            .unwrap();
        assert_eq!(outcome.status, Err(VfsError::PermissionDenied));
        assert!(matches!(
            src.lookup_no_follow_in(txn.access(), "blocked"),
            Err(VfsError::NotFound)
        ));
    }

    // Same-directory link denial leaves the destination slot absent.
    let mut deny_link = Policy::new();
    deny_link.deny_same_dir_link = true;
    {
        let mut txn = domain.write_namespace();
        assert_eq!(
            src.link_checked_in(&mut txn, "blocked-link", &item, &deny_link)
                .unwrap()
                .status,
            Err(VfsError::PermissionDenied)
        );
        assert!(deny_link.saw_link_source_regular.load(Ordering::Relaxed));
        assert!(matches!(
            src.lookup_no_follow_in(txn.access(), "blocked-link"),
            Err(VfsError::NotFound)
        ));
    }

    // Same-directory overwrite rename and RENAME_EXCHANGE pass target + options,
    // and rejections leave both bindings untouched.
    let mut deny_replace = Policy::new();
    deny_replace.deny_replace_rename = true;
    let mut deny_exchange = Policy::new();
    deny_exchange.deny_exchange = true;
    {
        let mut txn = domain.write_namespace();
        assert_eq!(
            src.rename_checked_in(
                &mut txn,
                "item",
                (&src, "victim"),
                RenameOptions::REPLACE,
                &deny_replace,
            )
            .unwrap_err(),
            VfsError::PermissionDenied
        );
        assert!(
            deny_replace
                .saw_replace_target_regular
                .load(Ordering::Relaxed)
        );
        assert!(
            src.lookup_no_follow_in(txn.access(), "item")
                .unwrap()
                .ptr_eq(&item)
        );
        assert!(
            src.lookup_no_follow_in(txn.access(), "victim")
                .unwrap()
                .ptr_eq(&existing_target)
        );

        assert_eq!(
            src.rename_checked_in(
                &mut txn,
                "item",
                (&src, "swapdir"),
                RenameOptions::EXCHANGE,
                &deny_exchange,
            )
            .unwrap_err(),
            VfsError::PermissionDenied
        );
        assert!(
            deny_exchange
                .saw_exchange_dir_target
                .load(Ordering::Relaxed)
        );
        assert!(
            src.lookup_no_follow_in(txn.access(), "item")
                .unwrap()
                .ptr_eq(&item)
        );
        assert!(
            src.lookup_no_follow_in(txn.access(), "swapdir")
                .unwrap()
                .ptr_eq(&exchange_dir)
        );
    }

    let allow_same_dir = Policy::new();
    {
        let mut txn = domain.write_namespace();
        src.rename_checked_in(
            &mut txn,
            "item",
            (&src, "renamed"),
            RenameOptions::REPLACE,
            &allow_same_dir,
        )
        .unwrap()
        .status
        .unwrap();
        let renamed = src.lookup_no_follow_in(txn.access(), "renamed").unwrap();
        src.link_checked_in(&mut txn, "linked", &renamed, &allow_same_dir)
            .unwrap()
            .status
            .unwrap();

        // Cross-directory rename and link reject without mutating either directory.
        assert_eq!(
            src.rename_checked_in(
                &mut txn,
                "renamed",
                (&dst, "moved"),
                RenameOptions::REPLACE,
                &allow_same_dir,
            )
            .unwrap_err(),
            VfsError::CrossesDevices
        );
        assert!(
            src.lookup_no_follow_in(txn.access(), "renamed")
                .unwrap()
                .ptr_eq(&renamed)
        );
        assert!(matches!(
            dst.lookup_no_follow_in(txn.access(), "moved"),
            Err(VfsError::NotFound)
        ));
        assert_eq!(
            dst.link_checked_in(&mut txn, "cross-link", &renamed, &allow_same_dir)
                .unwrap()
                .status,
            Err(VfsError::CrossesDevices)
        );
        assert!(matches!(
            dst.lookup_no_follow_in(txn.access(), "cross-link"),
            Err(VfsError::NotFound)
        ));

        // Linking a parentless (anonymous) object exposes source.parent() == None.
        let anon_entry = axfs_ng_vfs::DirEntry::new_file(
            item.entry().as_file().unwrap().clone(),
            axfs_ng_vfs::Reference::new(None, String::from("anon")),
        );
        let anon = Location::new(root.mountpoint().clone(), anon_entry);
        assert_eq!(
            dst.link_checked_in(&mut txn, "reattach", &anon, &allow_same_dir)
                .unwrap()
                .status,
            Err(VfsError::CrossesDevices)
        );
        assert!(allow_same_dir.saw_none_parent.load(Ordering::Relaxed));
    }
}

#[test]
fn declared_tree_agrees_on_lookup_and_directory_entries() {
    use axfs_ng_vfs::{
        DirectoryCursor, NodeType, VfsDomain, VfsError,
        tree::{DirSchema, SimpleDir, SimpleFile, SimpleFs, SimpleSymlink},
    };

    let domain = VfsDomain::new();
    let filesystem = SimpleFs::new_with(&domain, "schema".into(), 1, |fs| {
        let mut root = DirSchema::new();
        root.add("value", SimpleFile::new_regular(fs.clone(), || Ok("value")));
        root.add_dynamic("alias", {
            let fs = fs.clone();
            move || SimpleSymlink::new(fs.clone(), || Ok("value")).into()
        });
        SimpleDir::new_maker(fs, Arc::new(root))
    });
    let entry = filesystem.root_dir();
    let root = entry.as_dir().unwrap();
    let read = domain.read_namespace();
    let first = root.lookup_in(read.access(), "value").unwrap();
    assert!(
        root.lookup_in(read.access(), "value")
            .unwrap()
            .ptr_eq(&first)
    );
    assert!(matches!(
        root.lookup_in(read.access(), "absent"),
        Err(VfsError::NotFound)
    ));
    drop(read);
    root.clear_cached_entries();
    assert!(root.lookup("value").unwrap().ptr_eq(&first));
    drop(first);
    let mut seen = Vec::new();
    root.read_dir(
        DirectoryCursor::START,
        &mut |name: &[u8], inode, kind, _| {
            seen.push((String::from_utf8(name.to_vec()).unwrap(), inode, kind));
            true
        },
    )
    .unwrap();

    assert_eq!(
        seen.iter()
            .map(|(name, ..)| name.as_str())
            .collect::<Vec<_>>(),
        [".", "..", "alias", "value"]
    );
    for (name, inode, kind) in &seen[2..] {
        let child = root.lookup(name).unwrap();
        assert_eq!((child.inode(), child.node_type()), (*inode, *kind));
    }
    let link = root.lookup("alias").unwrap();
    assert_eq!(link.node_type(), NodeType::Symlink);
    assert_eq!(link.read_link().unwrap(), "value");

    let weak_root = entry.downgrade();
    let weak_link = link.downgrade();
    drop(link);
    drop(entry);
    drop(filesystem);
    assert!(weak_root.upgrade().is_none());
    assert!(weak_link.upgrade().is_none());
}

#[test]
fn namespace_lookup_prepares_outside_the_guard_and_checks_the_held_owner() {
    use std::{
        borrow::Cow,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    use axfs_ng_vfs::{
        DirEntry, Mountpoint, NamespaceAccess, VfsDomain, VfsError, VfsResult,
        tree::{NodeOpsMux, SimpleDir, SimpleDirOps, SimpleFile, SimpleFs},
    };

    struct StagedDir {
        domain: Arc<VfsDomain>,
        live: Arc<AtomicUsize>,
        owners: [Arc<SimpleFile>; 2],
        prepared: Mutex<Option<usize>>,
    }

    impl SimpleDirOps for StagedDir {
        fn child_names(&self) -> Box<dyn Iterator<Item = Cow<'_, str>> + '_> {
            Box::new(core::iter::once(Cow::Borrowed("staged")))
        }

        fn is_cacheable(&self) -> bool {
            false
        }

        fn prepare_namespace_lookup(&self, name: &str) -> VfsResult<()> {
            if name == "staged" {
                let _write = self.domain.write_namespace();
                *self.prepared.lock().unwrap() = Some(self.live.load(Ordering::Relaxed));
            }
            Ok(())
        }

        fn lookup_child(&self, _name: &str) -> VfsResult<NodeOpsMux> {
            Err(VfsError::OperationNotSupported)
        }

        fn lookup_child_in(
            &self,
            _access: NamespaceAccess<'_>,
            name: &str,
        ) -> VfsResult<NodeOpsMux> {
            if name != "staged" {
                return Err(VfsError::NotFound);
            }
            let live = self.live.load(Ordering::Relaxed);
            if *self.prepared.lock().unwrap() != Some(live) {
                return Err(VfsError::WouldBlock);
            }
            Ok(NodeOpsMux::File(self.owners[live].clone()))
        }

        fn revalidate_child_in(
            &self,
            _access: NamespaceAccess<'_>,
            _name: &str,
            expected: &DirEntry,
        ) -> VfsResult<bool> {
            let live = self.live.load(Ordering::Relaxed);
            Ok(*self.prepared.lock().unwrap() == Some(live)
                && Arc::ptr_eq(&expected.downcast::<SimpleFile>()?, &self.owners[live]))
        }
    }

    // The bounded receive diagnoses a guard re-entry without hanging the suite.
    let (done, result) = mpsc::channel();
    let worker = thread::spawn(move || {
        let domain = VfsDomain::new();
        let live = Arc::new(AtomicUsize::new(0));
        let fs = SimpleFs::new_with(&domain, "staged".into(), 1, |fs| {
            SimpleDir::new_maker(
                fs.clone(),
                Arc::new(StagedDir {
                    domain: domain.clone(),
                    live: live.clone(),
                    owners: [
                        SimpleFile::new_regular(fs.clone(), || Ok("first")),
                        SimpleFile::new_regular(fs, || Ok("second")),
                    ],
                    prepared: Mutex::new(None),
                }),
            )
        });
        let root = Mountpoint::new_root(&fs).root_location();
        let read = domain.read_namespace();
        assert!(matches!(
            root.lookup_no_follow_in(read.access(), "staged"),
            Err(VfsError::WouldBlock)
        ));
        drop(read);

        let dir = root.entry().as_dir().unwrap();
        let first = dir.lookup("staged").unwrap();
        let first = first.downcast::<SimpleFile>().unwrap();
        let held = root.lookup_no_follow("staged").unwrap();
        assert!(Arc::ptr_eq(
            &held.entry().downcast::<SimpleFile>().unwrap(),
            &first
        ));

        live.store(1, Ordering::Relaxed);
        {
            let read = domain.read_namespace();
            assert!(matches!(
                root.lookup_no_follow_in(read.access(), "staged"),
                Err(VfsError::WouldBlock)
            ));
            assert_eq!(
                held.validate_namespace_origin_in(read.access()),
                Err(VfsError::NotFound)
            );
        }
        assert!(matches!(
            root.unlink("staged", false),
            Err(VfsError::OperationNotPermitted)
        ));

        root.prepare_namespace_lookup("staged").unwrap();
        let read = domain.read_namespace();
        let second = root.lookup_no_follow_in(read.access(), "staged").unwrap();
        assert!(!Arc::ptr_eq(
            &second.entry().downcast::<SimpleFile>().unwrap(),
            &first
        ));
        second.validate_namespace_origin_in(read.access()).unwrap();
        assert_eq!(
            held.validate_namespace_origin_in(read.access()),
            Err(VfsError::NotFound)
        );
        done.send(()).unwrap();
    });
    assert!(
        result.recv_timeout(Duration::from_secs(5)).is_ok(),
        "staged lookup failed or its preparation re-entered the namespace guard"
    );
    worker.join().unwrap();
}

mod seq_object_tests {
    use alloc::{borrow::Cow, sync::Arc, vec::Vec};
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axfs_ng_vfs::{
        OpenAccess, VfsError, VfsResult,
        tree::{
            DirectRwFsFileOps, SeqErrorAction, SeqFileOps, SeqObject, SeqRecord, SimpleFileOps,
        },
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct ContextEpoch(usize);

    struct DynamicSeqOps {
        version: Arc<AtomicUsize>,
        generations: Arc<AtomicUsize>,
        validations: Arc<AtomicUsize>,
        allowed: Arc<AtomicBool>,
        context_epoch: Arc<AtomicUsize>,
        interrupt_next_validate: Arc<AtomicBool>,
        interrupt_next_read: Arc<AtomicBool>,
        wouldblock_next_read: Arc<AtomicBool>,
        wouldblock_next_validate: Arc<AtomicBool>,
    }

    impl SeqFileOps for DynamicSeqOps {
        type Validation = ContextEpoch;

        fn read_record(&self) -> VfsResult<SeqRecord<ContextEpoch>> {
            if self.interrupt_next_read.swap(false, Ordering::AcqRel) {
                return Err(VfsError::Interrupted);
            }
            if self.wouldblock_next_read.swap(false, Ordering::AcqRel) {
                return Err(VfsError::WouldBlock);
            }
            if !self.allowed.load(Ordering::Acquire) {
                return Err(VfsError::OperationNotPermitted);
            }
            let epoch = ContextEpoch(self.context_epoch.load(Ordering::Acquire));
            self.generations.fetch_add(1, Ordering::AcqRel);
            let bytes = match self.version.load(Ordering::Acquire) {
                0 => Cow::Borrowed(&b"alpha-12345\n"[..]),
                1 => Cow::Owned(b"beta-99999\n".to_vec()),
                2 => Cow::Borrowed(&b"12345678"[..]),
                3 => Cow::Borrowed(&b"0123456789abcdefghij"[..]),
                _ => Cow::Borrowed(&b"short\n"[..]),
            };
            Ok(SeqRecord::with_validation(bytes, epoch))
        }

        fn validate_record(&self, cached_epoch: &ContextEpoch) -> VfsResult<()> {
            self.validations.fetch_add(1, Ordering::AcqRel);
            if self.interrupt_next_validate.swap(false, Ordering::AcqRel) {
                return Err(VfsError::Interrupted);
            }
            if self.wouldblock_next_validate.swap(false, Ordering::AcqRel) {
                return Err(VfsError::WouldBlock);
            }
            if !self.allowed.load(Ordering::Acquire) {
                return Err(VfsError::OperationNotPermitted);
            }
            if cached_epoch.0 != self.context_epoch.load(Ordering::Acquire) {
                return Err(VfsError::OperationNotPermitted);
            }
            Ok(())
        }

        fn classify_error(&self, err: VfsError) -> SeqErrorAction {
            match err {
                VfsError::Interrupted | VfsError::WouldBlock => SeqErrorAction::Retry,
                _ => SeqErrorAction::Invalidate,
            }
        }
    }

    struct SeqFixture {
        version: Arc<AtomicUsize>,
        generations: Arc<AtomicUsize>,
        validations: Arc<AtomicUsize>,
        allowed: Arc<AtomicBool>,
        context_epoch: Arc<AtomicUsize>,
        interrupt_next_validate: Arc<AtomicBool>,
        interrupt_next_read: Arc<AtomicBool>,
        wouldblock_next_read: Arc<AtomicBool>,
        wouldblock_next_validate: Arc<AtomicBool>,
        template: SeqObject<DynamicSeqOps>,
    }

    impl SeqFixture {
        fn new(initial_version: usize) -> Self {
            let version = Arc::new(AtomicUsize::new(initial_version));
            let generations = Arc::new(AtomicUsize::new(0));
            let validations = Arc::new(AtomicUsize::new(0));
            let allowed = Arc::new(AtomicBool::new(true));
            let context_epoch = Arc::new(AtomicUsize::new(1));
            let interrupt_next_validate = Arc::new(AtomicBool::new(false));
            let interrupt_next_read = Arc::new(AtomicBool::new(false));
            let wouldblock_next_read = Arc::new(AtomicBool::new(false));
            let wouldblock_next_validate = Arc::new(AtomicBool::new(false));
            let template = SeqObject::from_ops(DynamicSeqOps {
                version: version.clone(),
                generations: generations.clone(),
                validations: validations.clone(),
                allowed: allowed.clone(),
                context_epoch: context_epoch.clone(),
                interrupt_next_validate: interrupt_next_validate.clone(),
                interrupt_next_read: interrupt_next_read.clone(),
                wouldblock_next_read: wouldblock_next_read.clone(),
                wouldblock_next_validate: wouldblock_next_validate.clone(),
            });
            Self {
                version,
                generations,
                validations,
                allowed,
                context_epoch,
                interrupt_next_validate,
                interrupt_next_read,
                wouldblock_next_read,
                wouldblock_next_validate,
                template,
            }
        }

        fn open(&self) -> Arc<SeqObject<DynamicSeqOps>> {
            Arc::new(self.template.open(OpenAccess::READ).unwrap().unwrap())
        }

        fn generations(&self) -> usize {
            self.generations.load(Ordering::Acquire)
        }

        fn validations(&self) -> usize {
            self.validations.load(Ordering::Acquire)
        }
    }

    #[test]
    fn seq_object_shared_description_isolation_zero_len_and_discontinuous_refresh() {
        let fx = SeqFixture::new(0);
        let fd1 = fx.open();
        let fd1_dup = Arc::clone(&fd1);
        let fd2 = fx.open();
        let mut buf = [0u8; 32];

        // Zero-length read must not generate content or change cursor state.
        assert_eq!(fd1.read_at(&mut [], 0).unwrap(), 0);
        assert_eq!(fx.generations(), 0);

        assert_eq!(fd1.read_at(&mut buf[..6], 0).unwrap(), 6);
        assert_eq!(&buf[..6], b"alpha-");
        assert_eq!(fx.generations(), 1);

        // Advance source within the same security context.
        fx.version.store(1, Ordering::Release);

        // Independent open reads fresh version 1 without disturbing fd1's cache.
        let n2 = fd2.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n2], b"beta-99999\n");
        assert_eq!(fx.generations(), 2);

        // Shared open description finishes version 0 and EOF without regenerating.
        let val_before = fx.validations();
        let n_tail = fd1_dup.read_at(&mut buf, 6).unwrap();
        assert_eq!(&buf[..n_tail], b"12345\n");
        assert_eq!(fd1.read_at(&mut buf, 12).unwrap(), 0);
        assert_eq!(fx.generations(), 2);
        assert_eq!(fx.validations() - val_before, 2);

        // Discontinuous non-zero pread regenerates version 1.
        let n_jump = fd1.read_at(&mut buf, 5).unwrap();
        assert_eq!(&buf[..n_jump], b"99999\n");
        assert_eq!(fx.generations(), 3);
    }

    #[test]
    fn seq_object_first_nonzero_eof_and_huge_offset() {
        let fx = SeqFixture::new(2);
        let fd = fx.open();
        let mut buf = [0u8; 32];

        // First non-zero pread past EOF generates once and keeps logical read_pos = 10.
        assert_eq!(fd.read_at(&mut buf, 10).unwrap(), 0);
        assert_eq!(fx.generations(), 1);

        // Growing the source keeps contiguous offset 10 at EOF without regenerating.
        fx.version.store(3, Ordering::Release);
        assert_eq!(fd.read_at(&mut buf, 10).unwrap(), 0);
        assert_eq!(fx.generations(), 1);

        // Moving to offset 8 is discontinuous (8 != 10) and regenerates the grown record.
        let n_grown = fd.read_at(&mut buf, 8).unwrap();
        assert_eq!(&buf[..n_grown], b"89abcdefghij");
        assert_eq!(fx.generations(), 2);

        // Huge offset returns 0 and stays contiguous on repeat.
        assert_eq!(fd.read_at(&mut buf, u64::MAX).unwrap(), 0);
        assert_eq!(fx.generations(), 3);
        assert_eq!(fd.read_at(&mut buf, u64::MAX).unwrap(), 0);
        assert_eq!(fx.generations(), 3);
    }

    #[test]
    fn seq_object_continuation_validation_denial_and_context_switch() {
        // 1. Authorization denial on continuation invalidates non-zero reads until offset 0.
        let fx_auth = SeqFixture::new(4);
        let fd = fx_auth.open();
        let mut buf = [0u8; 32];

        assert_eq!(fd.read_at(&mut buf[..2], 0).unwrap(), 2);
        assert_eq!(&buf[..2], b"sh");
        assert_eq!(fx_auth.generations(), 1);

        fx_auth.version.store(3, Ordering::Release);
        fx_auth.allowed.store(false, Ordering::Release);
        assert_eq!(
            fd.read_at(&mut buf, 2),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(fx_auth.validations(), 1);

        fx_auth.allowed.store(true, Ordering::Release);
        assert_eq!(
            fd.read_at(&mut buf, 2),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(fx_auth.generations(), 1);

        let n_recovered = fd.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_recovered], b"0123456789abcdefghij");
        assert_eq!(fx_auth.generations(), 2);

        // 2. Security-context switch while reader remains authorized.
        let fx_ctx = SeqFixture::new(0);
        let fd_ctx = fx_ctx.open();

        assert_eq!(fd_ctx.read_at(&mut buf[..6], 0).unwrap(), 6);
        assert_eq!(&buf[..6], b"alpha-");
        assert_eq!(fx_ctx.generations(), 1);

        fx_ctx.version.store(1, Ordering::Release);
        fx_ctx.context_epoch.store(2, Ordering::Release);
        assert_eq!(
            fd_ctx.read_at(&mut buf, 6),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(
            fd_ctx.read_at(&mut buf, 6),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(fx_ctx.generations(), 1);

        let n_fresh = fd_ctx.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_fresh], b"beta-99999\n");
        assert_eq!(fx_ctx.generations(), 2);
    }

    #[test]
    fn seq_object_interrupted_continuation_preserves_record_and_revalidates() {
        // 1. Interrupted continuation preserves state and resumes original tail on retry.
        let fx_ok = SeqFixture::new(0);
        let fd_ok = fx_ok.open();
        let mut buf = [0u8; 32];

        assert_eq!(fd_ok.read_at(&mut buf[..6], 0).unwrap(), 6);
        assert_eq!(&buf[..6], b"alpha-");
        assert_eq!(fx_ok.generations(), 1);

        fx_ok.version.store(1, Ordering::Release);
        fx_ok.interrupt_next_validate.store(true, Ordering::Release);
        assert_eq!(fd_ok.read_at(&mut buf, 6), Err(VfsError::Interrupted));
        assert_eq!(fx_ok.validations(), 1);
        assert_eq!(fx_ok.generations(), 1);

        let n_resumed = fd_ok.read_at(&mut buf, 6).unwrap();
        assert_eq!(&buf[..n_resumed], b"12345\n");
        assert_eq!(fx_ok.validations(), 2);
        assert_eq!(fx_ok.generations(), 1);
        assert_eq!(fd_ok.read_at(&mut buf, 12).unwrap(), 0);
        assert_eq!(fx_ok.generations(), 1);

        // 2. Interrupted continuation followed by revocation invalidates non-zero retries.
        let fx_rev = SeqFixture::new(0);
        let fd_rev = fx_rev.open();

        assert_eq!(fd_rev.read_at(&mut buf[..6], 0).unwrap(), 6);
        assert_eq!(&buf[..6], b"alpha-");
        assert_eq!(fx_rev.generations(), 1);

        fx_rev.version.store(1, Ordering::Release);
        fx_rev
            .interrupt_next_validate
            .store(true, Ordering::Release);
        assert_eq!(fd_rev.read_at(&mut buf, 6), Err(VfsError::Interrupted));
        assert_eq!(fx_rev.generations(), 1);

        fx_rev.allowed.store(false, Ordering::Release);
        assert_eq!(
            fd_rev.read_at(&mut buf, 6),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(fx_rev.generations(), 1);

        fx_rev.allowed.store(true, Ordering::Release);
        assert_eq!(
            fd_rev.read_at(&mut buf, 6),
            Err(VfsError::OperationNotPermitted)
        );

        fx_rev.interrupt_next_read.store(true, Ordering::Release);
        assert_eq!(fd_rev.read_at(&mut buf, 0), Err(VfsError::Interrupted));
        assert_eq!(
            fd_rev.read_at(&mut buf, 6),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(fx_rev.generations(), 1);

        let n_recovered = fd_rev.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_recovered], b"beta-99999\n");
        assert_eq!(fx_rev.generations(), 2);
    }

    #[test]
    fn seq_object_refresh_failure_invalidates_protected_record_against_splicing() {
        // 1. Denied offset=0 refresh on a shared open description must invalidate
        //    the previously cached prefix so a later read at offset 6 cannot splice
        //    the tail of a newly generated record after authorization returns.
        let fx = SeqFixture::new(0);
        let fd1 = fx.open();
        let fd1_dup = Arc::clone(&fd1);
        let fd_independent = fx.open();
        let mut buf = [0u8; 32];

        assert_eq!(fd1.read_at(&mut buf[..6], 0).unwrap(), 6);
        assert_eq!(&buf[..6], b"alpha-");
        assert_eq!(fx.generations(), 1);

        fx.allowed.store(false, Ordering::Release);
        assert_eq!(
            fd1_dup.read_at(&mut buf, 0),
            Err(VfsError::OperationNotPermitted)
        );

        fx.allowed.store(true, Ordering::Release);
        fx.version.store(1, Ordering::Release);
        assert_eq!(
            fd1.read_at(&mut buf, 6),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(fx.generations(), 1);

        // An independent open description must remain unaffected.
        let n_ind = fd_independent.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_ind], b"beta-99999\n");
        assert_eq!(fx.generations(), 2);

        // Interrupted offset=0 refresh while invalidated must keep non-zero reads
        // rejected; only a successful offset=0 read recovers.
        fx.interrupt_next_read.store(true, Ordering::Release);
        assert_eq!(fd1.read_at(&mut buf, 0), Err(VfsError::Interrupted));
        assert_eq!(
            fd1.read_at(&mut buf, 6),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(fx.generations(), 2);

        let n_rec = fd1.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_rec], b"beta-99999\n");
        assert_eq!(fx.generations(), 3);

        // 2. Denied discontinuous non-zero refresh on a Ready protected record
        //    must also transition to Invalidated and block later non-zero reads.
        let fx2 = SeqFixture::new(0);
        let fd2 = fx2.open();
        assert_eq!(fd2.read_at(&mut buf[..6], 0).unwrap(), 6);
        assert_eq!(&buf[..6], b"alpha-");
        assert_eq!(fx2.generations(), 1);

        fx2.allowed.store(false, Ordering::Release);
        assert_eq!(
            fd2.read_at(&mut buf, 2),
            Err(VfsError::OperationNotPermitted)
        );

        fx2.allowed.store(true, Ordering::Release);
        fx2.version.store(1, Ordering::Release);
        assert_eq!(
            fd2.read_at(&mut buf, 6),
            Err(VfsError::OperationNotPermitted)
        );
        assert_eq!(fx2.generations(), 1);

        let n_rec2 = fd2.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_rec2], b"beta-99999\n");
        assert_eq!(fx2.generations(), 2);
    }

    #[test]
    fn seq_object_retryable_errors_preserve_protected_state_and_revalidate() {
        let fx = SeqFixture::new(0);
        let fd = fx.open();
        let mut buf = [0u8; 32];

        assert_eq!(fd.read_at(&mut buf[..6], 0).unwrap(), 6);
        assert_eq!(&buf[..6], b"alpha-");
        assert_eq!(fx.generations(), 1);

        // Retryable WouldBlock on refresh (e.g. bounded sampling retry exhaustion)
        // must not destroy the cached record or lock out continuation reads.
        fx.version.store(1, Ordering::Release);
        fx.wouldblock_next_read.store(true, Ordering::Release);
        assert_eq!(fd.read_at(&mut buf, 0), Err(VfsError::WouldBlock));
        assert_eq!(fx.generations(), 1);

        // Retryable WouldBlock on continuation preserves record and re-validates on retry.
        fx.wouldblock_next_validate.store(true, Ordering::Release);
        assert_eq!(fd.read_at(&mut buf, 6), Err(VfsError::WouldBlock));
        assert_eq!(fx.validations(), 1);
        assert_eq!(fx.generations(), 1);

        let n_tail = fd.read_at(&mut buf, 6).unwrap();
        assert_eq!(&buf[..n_tail], b"12345\n");
        assert_eq!(fx.validations(), 2);
        assert_eq!(fx.generations(), 1);
    }

    #[test]
    fn seq_object_ordinary_closure_static_borrow_and_custom_simple_file_ops() {
        // 1. Ordinary closure via SeqObject::new: per-open cache, refresh, and
        //    transient generation errors do not permanently lock out non-zero reads.
        let count = Arc::new(AtomicUsize::new(0));
        let fail_next = Arc::new(AtomicBool::new(false));
        let ordinary = SeqObject::new({
            let count = count.clone();
            let fail_next = fail_next.clone();
            move || -> VfsResult<Vec<u8>> {
                if fail_next.swap(false, Ordering::AcqRel) {
                    return Err(VfsError::Io);
                }
                let n = count.fetch_add(1, Ordering::AcqRel);
                Ok(alloc::format!("gen-{n}\n").into_bytes())
            }
        });
        let fd_a = ordinary.open(OpenAccess::READ).unwrap().unwrap();
        let fd_b = ordinary.open(OpenAccess::READ).unwrap().unwrap();
        let mut buf = [0u8; 32];

        assert_eq!(fd_a.read_at(&mut buf[..4], 0).unwrap(), 4);
        assert_eq!(&buf[..4], b"gen-");
        assert_eq!(count.load(Ordering::Acquire), 1);

        // Transient error on refresh preserves cached record on ordinary file.
        fail_next.store(true, Ordering::Release);
        assert_eq!(fd_a.read_at(&mut buf, 0), Err(VfsError::Io));
        let n_tail = fd_a.read_at(&mut buf, 4).unwrap();
        assert_eq!(&buf[..n_tail], b"0\n");
        assert_eq!(count.load(Ordering::Acquire), 1);

        // Independent open gets fresh generation; offset 0 on fd_a refreshes too.
        let n_b = fd_b.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_b], b"gen-1\n");
        let n_a2 = fd_a.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_a2], b"gen-2\n");

        // 2. Static closure via SeqObject::from_ops keeps Cow::Borrowed without copying.
        static STATIC_BYTES: &[u8] = b"static-payload\n";
        let static_record = (|| -> VfsResult<&'static [u8]> { Ok(STATIC_BYTES) })
            .read_record()
            .unwrap();
        assert_eq!(static_record.bytes().as_ptr(), STATIC_BYTES.as_ptr());
        let static_seq = SeqObject::from_ops(|| Ok("static-payload\n"));
        let fd_static = static_seq.open(OpenAccess::READ).unwrap().unwrap();
        let n_static = fd_static.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_static], b"static-payload\n");

        // 3. Custom SimpleFileOps returning a short-lived borrow tied to `&self`
        //    compiles with SeqObject::new via PlainSeq and refreshes cleanly.
        struct BorrowedSimpleOps {
            payload: Vec<u8>,
            fail_next: Arc<AtomicBool>,
            reads: Arc<AtomicUsize>,
        }

        impl SimpleFileOps for BorrowedSimpleOps {
            fn read_all(&self) -> VfsResult<Cow<'_, [u8]>> {
                if self.fail_next.swap(false, Ordering::AcqRel) {
                    return Err(VfsError::Io);
                }
                self.reads.fetch_add(1, Ordering::AcqRel);
                Ok(Cow::Borrowed(&self.payload))
            }
        }

        let custom_fail = Arc::new(AtomicBool::new(false));
        let custom_reads = Arc::new(AtomicUsize::new(0));
        let custom_seq = SeqObject::new(BorrowedSimpleOps {
            payload: b"custom-ops\n".to_vec(),
            fail_next: custom_fail.clone(),
            reads: custom_reads.clone(),
        });
        let fd_custom = custom_seq.open(OpenAccess::READ).unwrap().unwrap();
        assert_eq!(fd_custom.read_at(&mut buf[..7], 0).unwrap(), 7);
        assert_eq!(&buf[..7], b"custom-");
        assert_eq!(custom_reads.load(Ordering::Acquire), 1);

        custom_fail.store(true, Ordering::Release);
        assert_eq!(fd_custom.read_at(&mut buf, 0), Err(VfsError::Io));
        let n_rest = fd_custom.read_at(&mut buf, 7).unwrap();
        assert_eq!(&buf[..n_rest], b"ops\n");
        assert_eq!(custom_reads.load(Ordering::Acquire), 1);

        let n_refreshed = fd_custom.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..n_refreshed], b"custom-ops\n");
        assert_eq!(custom_reads.load(Ordering::Acquire), 2);
    }
}
