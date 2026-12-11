//! One real resident image -> ext4 -> scoped open -> readback path.

use core::ops::ControlFlow;

use ax_fs_ng::{
    BlockFilesystemType, DefaultLinkResolver, FsContext, LinkResolver, ResolveFlags,
    file::OpenOptions,
};
use axfs_ng_vfs::{AllowAllPolicy, DirectoryCursor, Mountpoint, NodePermission};

use super::*;

#[test]
fn resident_loop_ext4_scoped_create_publishes_the_opened_object() {
    ax_fs_ng::os::memory::test_support::with_test_page_provider(true, |_| {
        crate::ext4::test_register_ext4();
        let (bytes, _) = formatted_test_storage();
        let memory = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
        let image = memory
            .create(
                "image",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
            )
            .unwrap();
        let image_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open_loc(image)
            .unwrap()
            .into_file()
            .unwrap();
        let opened = image_handle.backend().unwrap().clone();
        {
            let bytes = bytes.lock().unwrap();
            opened.set_len(bytes.len() as u64).unwrap();
            assert_eq!(opened.write_at(&bytes[..], 0).unwrap(), bytes.len());
        }
        let binding = opened
            .resident_loop_binding(false)
            .expect("actual native resident storage");
        let filesystem = ax_fs_ng::vfs::new_filesystem_from_resident_loop(
            opened,
            binding.endpoint(),
            BlockFilesystemType::new("ext4"),
            false,
        )
        .unwrap();
        let root = Mountpoint::new_root(&filesystem).root_location();
        assert!(
            root.entry()
                .as_dir()
                .unwrap()
                .inner()
                .ordered_namespace()
                .is_some()
        );
        let context = FsContext::new(root.clone()).unwrap();
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .create_new(true)
            .direct(true);
        let ControlFlow::Continue((result, created)) = options
            .open_with_options_and_status(
                &context,
                "created",
                &AllowAllPolicy,
                ResolveFlags::BENEATH,
                &mut DefaultLinkResolver as &mut dyn LinkResolver,
            )
            .unwrap();
        assert!(created);
        let file = result.into_file().unwrap();
        let selected = root.lookup_no_follow("created").unwrap();
        assert!(file.location().ptr_eq(&selected));
        assert_eq!(file.write_at(&b"resident"[..], 0), Ok(8));
        let mut names = Vec::new();
        root.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
            names.push(name.to_vec());
            true
        })
        .unwrap();
        assert!(names.iter().any(|name| name == b"created"));
        let reader = OpenOptions::new()
            .read(true)
            .direct(true)
            .open_loc(selected)
            .unwrap()
            .into_file()
            .unwrap();
        let mut content = [0; 8];
        assert_eq!(reader.read_at(&mut content[..], 0), Ok(8));
        assert_eq!(&content, b"resident");
        // Keep the real binding controller alive through all filesystem I/O.
        drop((reader, file, context, root, filesystem));
        drop(binding);
    });
}
