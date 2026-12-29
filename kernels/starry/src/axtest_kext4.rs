//! Dedicated boot because this case closes the mounted filesystems. The
//! Starry ktest runner supplies a private, discard-on-exit disk overlay.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;

use ax_fs_ng::{OpenOptions, current_fs_context, root::root_block_stats};
use ax_runtime::task::executor::block_on;
use ax_std as _;
use axfs_ng_vfs::{AllowAllPolicy, DirectoryCursor, NodePermission, NodeType, VfsError};
use axplat_arch as _;

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start_kernel_tests(boot: ax_plat::boot::PrimaryBoot) -> ! {
    ax_runtime::start(boot, ax_runtime::RootPolicy::Automatic, main)
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: ax_plat::boot::SecondaryBoot) -> ! {
    ax_runtime::start_secondary(boot)
}

#[axtest::tests]
mod tests {}

#[axtest::axtest]
fn disk_root_round_trip_and_shutdown() {
    const DIR: &str = "/tmp/ax-kext4-round-trip";
    const SOURCE: &str = "/tmp/ax-kext4-round-trip/source";
    const TARGET: &str = "/tmp/ax-kext4-round-trip/target";
    let context = current_fs_context().lock().clone();
    let (identity, before) = root_block_stats().expect("a physical disk root is required");
    let parent = context.resolve("/tmp").unwrap();
    assert_eq!(parent.filesystem().name(), "ext4");
    assert!(
        parent
            .entry()
            .as_dir()
            .unwrap()
            .inner()
            .supports_async_namespace()
    );
    assert_eq!(
        parent.mountpoint().filesystem_id(),
        context.root_dir().mountpoint().filesystem_id()
    );

    // Exclusive creation prevents a dirty fixture from silently passing.
    // Start with a clean volume. Only a non-root parent and its new
    // child will be dirty, so syncing the root inode cannot satisfy this.
    parent.filesystem().flush().unwrap();
    context
        .create_dir(
            DIR,
            NodePermission::from_bits_truncate(0o700),
            0,
            0,
            &AllowAllPolicy,
        )
        .unwrap();
    let pending = root_block_stats().unwrap().1.sectors_written;
    ax_fs_ng::flush_filesystems().unwrap();
    let committed = root_block_stats().unwrap().1.sectors_written;
    ax_std::println!("kext4 nested directory sync sectors={pending}->{committed}");
    assert!(
        committed > pending,
        "global sync did not submit the nested directory transaction"
    );
    context.write(SOURCE, b"first").unwrap();
    let after_sync = root_block_stats().unwrap().1;
    block_on(Box::pin(async {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open_async(&context, SOURCE)
            .await
            .unwrap()
            .into_file()
            .unwrap();
        let mut bytes = [0; 5];
        assert_eq!(file.read_at_async(&mut bytes, 0).await.unwrap(), 5);
        assert_eq!(&bytes, b"first");
        assert_eq!(file.append_async(b"-tail").await.unwrap(), (5, 10));
        file.set_len_async(8).await.unwrap();
        assert_eq!(file.write_at_async(b"F", 0).await.unwrap(), 1);
        file.sync_async(false).await.unwrap();
        drop(file);
        context
            .rename_async(SOURCE, TARGET, &AllowAllPolicy)
            .await
            .unwrap();
        assert_eq!(context.metadata_async(TARGET).await.unwrap().size, 8);
        assert!(matches!(
            context.resolve_async(SOURCE).await,
            Err(VfsError::NotFound)
        ));
        let mut matches = 0;
        context
            .read_dir_async(DIR, DirectoryCursor::START, &mut |name: &[u8], _, ty, _| {
                if name == b"target" && ty == NodeType::RegularFile {
                    matches += 1;
                }
                true
            })
            .await
            .unwrap();
        assert_eq!(matches, 1);
        context
            .write_async(SOURCE, b"created asynchronously")
            .await
            .unwrap();
    }));
    assert_eq!(context.read(TARGET).unwrap(), b"First-ta");
    assert_eq!(context.read(SOURCE).unwrap(), b"created asynchronously");
    context.remove_file(SOURCE, &AllowAllPolicy).unwrap();
    block_on(Box::pin(async {
        context
            .remove_file_async(TARGET, &AllowAllPolicy)
            .await
            .unwrap();
        context
            .remove_dir_async(DIR, &AllowAllPolicy)
            .await
            .unwrap();
    }));
    drop(parent);
    drop(context);
    ax_fs_ng::shutdown_filesystems().unwrap();
    let after = root_block_stats().unwrap().1;
    assert!(after.sectors_written > after_sync.sectors_written);
    assert_eq!(after.failed_requests, before.failed_requests);
    assert_eq!(after.inflight, 0);
    ax_std::println!(
        "kext4 disk={} sectors_written={} shutdown=ok",
        identity.name,
        after.sectors_written - before.sectors_written
    );
}
