//! Namespace and data I/O over a real resident ext4 image.

use core::ops::ControlFlow;

use ax_fs_ng::{
    BlockFilesystemType, DefaultLinkResolver, FsContext, LinkResolver, ResolveFlags,
    file::{FileDataHandle, OpenOptions},
};
use axfs_ng_vfs::{AllowAllPolicy, DirectoryCursor, Location, Mountpoint, NodePermission};

use super::*;

fn with_resident_ext4(test: impl FnOnce(Location)) {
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
        let data = FileDataHandle::from_prepared_backing(&image_handle).unwrap();
        let filesystem = ax_fs_ng::vfs::new_filesystem_from_file(
            data,
            "resident-image".into(),
            BlockFilesystemType::new("ext4"),
            alloc::sync::Arc::new(ax_block::VolumeAccess::ReadWrite),
            false,
        )
        .unwrap();
        // Only the prepared device is allowed to keep the image open now.
        drop((opened, image_handle));
        let root = Mountpoint::new_root(&filesystem).root_location();
        test(root);
    });
}

#[test]
fn resident_loop_ext4_writer_publishes_an_openable_object() {
    with_resident_ext4(|root| {
        let mut writer = root.mountpoint().domain().write_namespace();
        let entry = root
            .create_in(
                &mut writer,
                "created",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
            )
            .into_result()
            .unwrap();
        let location = root
            .lookup_no_follow_in(writer.access(), "created")
            .unwrap();
        assert!(entry.ptr_eq(location.entry()));
        drop(writer);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .direct(true)
            .open_loc(location)
            .unwrap()
            .into_file()
            .unwrap();
        assert_resident_readback(&root, &file);
    });
}

#[test]
fn resident_loop_ext4_scoped_create_publishes_the_opened_object() {
    // This path must pass after the scoped-open consumer adopts the writer;
    // the direct writer test above is not a substitute for scoped admission.
    with_resident_ext4(|root| {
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
        assert_resident_readback(&root, &file);
    });
}

fn assert_resident_readback(root: &Location, file: &ax_fs_ng::file::File) {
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
}
