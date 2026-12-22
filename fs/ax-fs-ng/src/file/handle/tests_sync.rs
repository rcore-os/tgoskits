use std::sync::Barrier;

use axfs_ng_vfs::{SpecialNodeKind, WritebackPolicy};

use super::{
    tests::{AppendProviderState, opened_file},
    *,
};

#[test]
fn opened_regular_writes_merge_inode_and_requested_sync() {
    for policy in [WritebackPolicy::empty(), WritebackPolicy::SYNCHRONOUS] {
        for sync in [
            WriteSyncMode::None,
            WriteSyncMode::Data,
            WriteSyncMode::Full,
        ] {
            let expected = match (policy.contains(WritebackPolicy::SYNCHRONOUS), sync) {
                (false, WriteSyncMode::None) => vec![],
                (false, WriteSyncMode::Data) => vec![true],
                _ => vec![false],
            };
            for append in [WriteAppendMode::Disable, WriteAppendMode::Force] {
                let state = Arc::new(AppendProviderState::new());
                let file = opened_file(&state, FileFlags::WRITE, policy, None);
                let options = WriteOptions { append, sync };
                assert_eq!(file.write_at_with_options(&b"x"[..], 0, options), Ok(1));
                assert_eq!(state.sync_calls(), expected);
            }
        }
    }
}

#[test]
fn char_device_write_with_full_sync_never_syncs() {
    let state = Arc::new(AppendProviderState::new());
    let file = opened_file(
        &state,
        FileFlags::WRITE,
        WritebackPolicy::empty(),
        Some(SpecialNodeKind::CharacterDevice),
    );
    let options = WriteOptions {
        append: WriteAppendMode::Disable,
        sync: WriteSyncMode::Full,
    };
    assert_eq!(file.write_at_with_options(&b"x"[..], 0, options), Ok(1));
    assert!(state.sync_calls().is_empty());
    assert_eq!(state.contents.lock().unwrap().as_slice(), b"x");
}

#[test]
fn cursor_rejects_overflow_but_positioned_writes_leave_it_untouched() {
    let state = Arc::new(AppendProviderState::new());
    let file = opened_file(
        &state,
        FileFlags::WRITE | FileFlags::APPEND,
        WritebackPolicy::empty(),
        None,
    );
    let limit = i64::MAX as u64;
    (&file).seek(SeekFrom::Start(limit)).unwrap();
    assert_eq!(file.write(&b"x"[..]), Err(ax_io::Error::InvalidInput));
    assert_eq!(file.position(), Some(limit));
    assert!(state.contents.lock().unwrap().is_empty());

    for (append, offset, byte, expected) in [
        (WriteAppendMode::Force, 0, b'a', b"a".as_slice()),
        (WriteAppendMode::Inherit, 0, b'b', b"ab"),
        (WriteAppendMode::Disable, 1, b'c', b"ac"),
    ] {
        let options = WriteOptions {
            append,
            sync: WriteSyncMode::None,
        };
        assert_eq!(
            file.write_at_with_options(&[byte][..], offset, options),
            Ok(1)
        );
        assert_eq!(file.position(), Some(limit));
        assert_eq!(state.contents.lock().unwrap().as_slice(), expected);
    }
}

#[test]
fn concurrent_cursor_writes_keep_length_and_contents_consistent() {
    const CHUNK: usize = 16;
    const CHUNKS: usize = 64;
    let state = Arc::new(AppendProviderState::new());
    let file = opened_file(&state, FileFlags::WRITE, WritebackPolicy::empty(), None);
    let start = Barrier::new(2);
    std::thread::scope(|scope| {
        for byte in [0xaa_u8, 0xbb] {
            let file = &file;
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for _ in 0..CHUNKS {
                    assert_eq!(file.write(&[byte; CHUNK][..]), Ok(CHUNK));
                }
            });
        }
    });

    let expected = CHUNKS * CHUNK * 2;
    assert_eq!(file.position(), Some(expected as u64));
    let contents = state.contents.lock().unwrap();
    assert_eq!(contents.len(), expected);
    for byte in [0xaa, 0xbb] {
        assert_eq!(
            contents
                .as_chunks::<CHUNK>()
                .0
                .iter()
                .filter(|chunk| **chunk == [byte; CHUNK])
                .count(),
            CHUNKS
        );
    }
}
