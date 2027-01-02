use alloc::{borrow::Cow, string::ToString, sync::Arc, vec, vec::Vec};

use axfs_ng_vfs::{
    DirEntry, DirEntrySink, DirectoryCursor, NamespaceAccess, NodeType, Reference, VfsError,
    VfsResult,
};

use super::{
    directory::{PROC_DIR_BATCH, ProcDirOps, ProcDirectory, static_name_batch},
    system::render_diskstats_row,
};
use crate::{
    pseudofs::{
        NodeOpsMux, SimpleFile, SimpleFs,
        static_dir::{FIRST_CHILD, make_entry},
    },
    sync::Mutex,
};

fn mountinfo_matches_linux() -> bool {
    let ctx_arc = ax_fs_ng::vfs::current_fs_context();
    let ctx = ctx_arc.lock();
    let text =
        crate::pseudofs::proc_mountinfo::render_mountinfo(ctx.mount_namespace(), ctx.root_dir());
    !text.is_empty()
        && text.lines().any(|line| line.contains(" / / "))
        && text.lines().all(|line| {
            let Some((pre_separator, post_separator)) = line.split_once(" - ") else {
                return false;
            };
            pre_separator.split_whitespace().count() >= 6
                && post_separator.split_whitespace().count() >= 3
        })
}

/// Records accepted entries and refuses further ones past `capacity`.
struct RecordingSink {
    capacity: usize,
    accepted: Vec<(Vec<u8>, u64, u64)>,
}

impl RecordingSink {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            accepted: Vec::new(),
        }
    }
}

impl DirEntrySink for RecordingSink {
    fn accept(
        &mut self,
        name: &[u8],
        ino: u64,
        _node_type: NodeType,
        cursor: DirectoryCursor,
    ) -> bool {
        if self.accepted.len() >= self.capacity {
            return false;
        }
        self.accepted.push((name.to_vec(), ino, cursor.offset()));
        true
    }
}

/// A synthetic dynamic directory handing out `children` numeric names
/// with independently computed cookies. It records every bounded fetch
/// so tests can observe the reader's resume behavior.
struct BatchedTestDir {
    children: usize,
    fs: Mutex<Option<Arc<SimpleFs>>>,
    fetches: Mutex<Vec<(u64, usize)>>,
}

impl ProcDirOps for Arc<BatchedTestDir> {
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>> {
        self.fetches.lock().push((after, limit));
        let mut batch = Vec::new();
        for index in 0..self.children {
            let cookie = FIRST_CHILD + index as u64;
            if cookie > after {
                batch.push((cookie, Cow::Owned(index.to_string())));
                if batch.len() == limit {
                    break;
                }
            }
        }
        Ok(batch)
    }

    fn end_cookie(&self) -> u64 {
        FIRST_CHILD + self.children as u64
    }

    fn lookup_child(
        &self,
        name: &str,
        reference: Reference,
        _access: NamespaceAccess<'_>,
    ) -> VfsResult<DirEntry> {
        let index: usize = name.parse().map_err(|_| VfsError::NotFound)?;
        if index >= self.children {
            return Err(VfsError::NotFound);
        }
        let fs = self
            .fs
            .lock()
            .as_ref()
            .expect("mounted test directory")
            .clone();
        let file = SimpleFile::new_regular(fs, || Ok(Vec::new()));
        Ok(make_entry(NodeOpsMux::File(file), reference))
    }
}

fn mount_batched_directory(children: usize) -> (DirEntry, Arc<BatchedTestDir>) {
    let ops = Arc::new(BatchedTestDir {
        children,
        fs: Mutex::new(None),
        fetches: Mutex::new(Vec::new()),
    });
    let filesystem = SimpleFs::new_with(
        ax_fs_ng::filesystem_domain(),
        "proc-batch-test".into(),
        0,
        |fs| {
            *ops.fs.lock() = Some(fs.clone());
            ProcDirectory::maker(fs, 0o555, ops.clone())
        },
    );
    let root = filesystem.root_dir();
    (root, ops)
}

#[axtest::axtest]
fn dynamic_directory_read_dir_resumes_and_exhausts_in_batches() {
    const CHILDREN: usize = PROC_DIR_BATCH + 10;
    let (root, ops) = mount_batched_directory(CHILDREN);
    let dir = root.as_dir().expect("test directory");
    let mut sink = RecordingSink::with_capacity(usize::MAX);
    let mut cursor = DirectoryCursor::START;
    loop {
        let accepted = dir.read_dir(cursor, &mut sink).expect("read_dir");
        if accepted == 0 {
            break;
        }
        cursor = DirectoryCursor::new(sink.accepted.last().expect("progress").2);
    }
    // `.` and `..` precede every child exactly once, in ascending order.
    let names: Vec<Vec<u8>> = sink
        .accepted
        .iter()
        .map(|(name, ..)| name.clone())
        .collect();
    let mut expected = vec![b".".to_vec(), b"..".to_vec()];
    expected.extend((0..CHILDREN).map(|index| index.to_string().into_bytes()));
    assert_eq!(names, expected);
    // Each accepted entry hands the caller the cookie just past itself.
    for (position, (_, _, next_offset)) in sink.accepted.iter().enumerate() {
        assert_eq!(*next_offset, position as u64 + 1);
    }
    // Fetches stay within the batch cap and resume exactly after the
    // last consumed cookie instead of restarting the directory.
    let fetches = ops.fetches.lock().clone();
    assert!(
        fetches.len() >= 2,
        "a multi-batch directory needs several fetches"
    );
    let mut expected_after = 1;
    let mut remaining = CHILDREN as u64;
    for (after, limit) in &fetches {
        assert!(*limit <= PROC_DIR_BATCH);
        assert_eq!(*after, expected_after);
        let delivered = (*limit as u64).min(remaining);
        expected_after += delivered;
        remaining -= delivered;
    }
    assert_eq!(remaining, 0);
    // The reader probes once more past the end before giving up.
    assert_eq!(
        fetches.last().expect("at least one fetch").0,
        1 + CHILDREN as u64
    );
}

#[axtest::axtest]
fn dynamic_directory_small_sink_stops_at_capacity_and_resumes() {
    const CHILDREN: usize = 7;
    let (root, ops) = mount_batched_directory(CHILDREN);
    let dir = root.as_dir().expect("test directory");
    let mut sink = RecordingSink::with_capacity(4);
    let cursor = DirectoryCursor::START;
    let accepted = dir.read_dir(cursor, &mut sink).expect("read_dir");
    assert_eq!(accepted, 4);
    assert_eq!(
        sink.accepted.last().map(|(name, ..)| name.as_slice()),
        Some(b"1".as_slice())
    );
    // The continuation cookie rides on the sink, so the next read resumes
    // from the last consumed entry without rescanning earlier names.
    let resume = DirectoryCursor::new(sink.accepted.last().expect("progress").2);
    let mut sink = RecordingSink::with_capacity(usize::MAX);
    let remaining = dir.read_dir(resume, &mut sink).expect("read_dir");
    assert_eq!(remaining, CHILDREN + 2 - 4);
    let names: Vec<Vec<u8>> = sink
        .accepted
        .iter()
        .map(|(name, ..)| name.clone())
        .collect();
    assert_eq!(
        names,
        (2..CHILDREN)
            .map(|index| index.to_string().into_bytes())
            .collect::<Vec<_>>()
    );
    let fetches = ops.fetches.lock().clone();
    assert!(fetches.iter().all(|(after, _)| *after >= 1));
}

#[axtest::axtest]
fn static_name_batch_slices_fixed_lists_by_cookie() {
    let names = ["a", "b", "c"];
    let from_start = static_name_batch(names.into_iter(), 1, 10);
    assert_eq!(
        from_start,
        vec![
            (FIRST_CHILD, Cow::<str>::Borrowed("a")),
            (FIRST_CHILD + 1, Cow::Borrowed("b")),
            (FIRST_CHILD + 2, Cow::Borrowed("c")),
        ]
    );
    let resumed = static_name_batch(names.into_iter(), FIRST_CHILD, 1);
    assert_eq!(resumed, vec![(FIRST_CHILD + 1, Cow::Borrowed("b"))]);
    let exhausted = static_name_batch(names.into_iter(), FIRST_CHILD + 3, 10);
    assert!(exhausted.is_empty());
}

#[axtest::axtest]
fn diskstats_row_preserves_linux_columns_and_truncates_milliseconds() {
    let identity = ax_fs_ng::root::RootBlockIdentity {
        name: "sample0".into(),
        major: 253,
        minor: 7,
    };
    let stats = ax_block::BlockIoStats {
        sg_reads: 7,
        sg_writes: 13,
        reads: 11,
        sectors_read: 17,
        read_ns: 999_999,
        writes: 23,
        sectors_written: 29,
        write_ns: 1_999_999,
        flushes: 31,
        flush_ns: 5_999_999,
        failed_requests: 37,
        inflight: 3,
        busy_ns: 8_000_000,
        weighted_ns: 13_999_999,
    };
    // Linux v6.12 block/genhd.c: diskstats_show. Keep identity, all 17
    // counters, unsupported merge/discard slots, and the final newline.
    // Distinct times include a sub-millisecond value and fractional parts.
    assert_eq!(
        render_diskstats_row(&identity, &stats),
        "253 7 sample0 11 0 17 0 23 0 29 1 3 8 13 0 0 0 0 31 5\n"
    );
}

#[axtest::axtest]
fn proc_mountinfo_lines_match_linux_layout() {
    assert!(mountinfo_matches_linux());
}
