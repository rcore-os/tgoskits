use ax_std::fs;

use crate::TestResult;

const NVME_FILE: &str = "/arceos-nvme-qemu.bin";
const NVME_BYTES: usize = 256 * 1024;

pub fn run() -> TestResult {
    verify_nvme_io()?;
    println!("NVME_QEMU_OK lba=4096 mdts=4");
    Ok(())
}

pub(crate) fn verify_nvme_io() -> TestResult {
    // Each word carries its file offset. A periodic pattern would miss
    // duplicated or reordered DMA pages and MDTS-sized chunks.
    let expected = (0..NVME_BYTES / 8)
        .flat_map(|index| (0xcafe_beef_0000_0000u64 | index as u64).to_le_bytes())
        .collect::<std::vec::Vec<_>>();
    let io_before = nvme_io_stats()?;

    let _ = fs::remove_file(NVME_FILE);
    fs::write(NVME_FILE, &expected).map_err(|_| "NVMe namespace file write failed")?;
    ax_fs_ng::file::sync_all_cached_files(false)
        .map_err(|_| "NVMe namespace file-cache writeback failed")?;
    // Force dirty block-cache folios through the real NVMe request queues.
    // The device fixture limits MDTS to 64 KiB, so each 128 KiB block-cache
    // writeback batch requires driver-side request splitting.
    ax_block::block::sync_all_block_caches().map_err(|_| "NVMe namespace writeback failed")?;
    let io_after_write = nvme_io_stats()?;
    let write_sectors = io_after_write
        .sectors_written
        .saturating_sub(io_before.sectors_written);
    if io_after_write.writes <= io_before.writes
        || io_after_write.sg_writes <= io_before.sg_writes
        || write_sectors < (NVME_BYTES / 512) as u64
        || io_after_write.failed_requests != io_before.failed_requests
    {
        return Err("NVMe file writeback did not complete the expected multi-segment writes");
    }

    // Reclaim all now-clean file pages and block folios, then independently
    // require a full-file sector count from the cold read.
    let reclaimed = ax_fs_ng::file::page_cache_reclaim(usize::MAX);
    if reclaimed < NVME_BYTES / 4096 {
        return Err("NVMe readback could not reclaim enough clean cached pages");
    }
    let io_before_read = nvme_io_stats()?;

    let mut actual = fs::read(NVME_FILE).map_err(|_| "NVMe namespace file read failed")?;
    let io_after_read = nvme_io_stats()?;
    if actual != expected {
        return Err("NVMe namespace readback differed from the written pattern");
    }
    let read_sectors = io_after_read
        .sectors_read
        .saturating_sub(io_before_read.sectors_read);
    if io_after_read.reads <= io_before_read.reads
        || read_sectors < (NVME_BYTES / 512) as u64
        || io_after_read.failed_requests != io_before_read.failed_requests
    {
        return Err("NVMe file readback did not complete the expected cold reads");
    }
    let sg_reads = verify_scatter_read(&mut actual)?;
    println!(
        "NVME_DEVICE_IO read_ios={} read_sectors={} sg_reads={} write_ios={} write_sectors={} \
         sg_writes={}",
        io_after_read.reads.saturating_sub(io_before_read.reads),
        read_sectors,
        sg_reads,
        io_after_read.writes.saturating_sub(io_before.writes),
        write_sectors,
        io_after_write.sg_writes.saturating_sub(io_before.sg_writes),
    );

    fs::remove_file(NVME_FILE).map_err(|_| "NVMe namespace file cleanup failed")?;
    ax_fs_ng::file::sync_all_cached_files(false)
        .map_err(|_| "NVMe namespace cleanup file-cache writeback failed")?;
    ax_block::block::sync_all_block_caches()
        .map_err(|_| "NVMe namespace cleanup writeback failed")?;
    Ok(())
}

// File readback can issue one request per page. Check the multi-page
// path separately, without writing raw sectors of the mounted namespace.
fn verify_scatter_read(scratch: &mut [u8]) -> Result<u64, &'static str> {
    const READ_BYTES: usize = 64 * 1024;
    let disk = ax_fs_ng::root::block_device_nodes()
        .map_err(|_| "cannot enumerate NVMe volume")?
        .into_iter()
        .find(|node| node.path == "/dev/nvme0n1" && node.partition.is_none())
        .ok_or("missing NVMe namespace")?;
    let read =
        |offset, dst: &mut [u8]| match disk.handle.read_volume_at(&disk.descriptor, offset, dst) {
            Ok(n) if n == dst.len() => Ok(()),
            _ => Err("short NVMe volume read"),
        };
    // Direct reads refresh resident cache pages. Capture the reference first
    // so a corrupted SG transfer cannot also overwrite its own oracle.
    let (reference, wide) = scratch[..2 * READ_BYTES].split_at_mut(READ_BYTES);
    for (index, page) in reference.as_chunks_mut::<4096>().0.iter_mut().enumerate() {
        read((index * 4096) as u64, page)?;
    }
    let before = nvme_io_stats()?;
    read(0, wide)?;
    let after = nvme_io_stats()?;
    let count = after.sg_reads.saturating_sub(before.sg_reads);
    if count == 0 || after.failed_requests != before.failed_requests {
        return Err("NVMe volume read did not complete multi-segment DMA");
    }
    if wide != reference {
        return Err("NVMe scatter read differs from individual pages");
    }
    Ok(count)
}

fn nvme_io_stats() -> Result<ax_block::BlockIoStats, &'static str> {
    let (identity, stats) =
        ax_fs_ng::root::root_block_stats().ok_or("NVMe test requires a mounted block root")?;
    if identity.name != "nvme0n1" {
        return Err("NVMe test root is not the fixture namespace");
    }
    Ok(stats)
}
