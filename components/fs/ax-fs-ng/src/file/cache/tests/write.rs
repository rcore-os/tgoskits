//! Faultable input, EOF publication and cache backing are one write boundary.

use super::*;
use crate::file::FileBackend;

#[test]
fn a_stream_can_fault_on_its_destination_and_commit_only_a_short_prefix() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0x5a; PAGE_SIZE]));
        let cached = reopen_cached_file(backing.clone());
        let input = |bytes, fail| FaultingSource {
            cached: cached.clone(),
            bytes,
            fail,
        };
        let offset = PAGE_SIZE as u64 + 31;
        assert!(cached.write_at(input(b"", true), offset).is_err());
        assert_eq!(cached.write_at(input(b"", false), offset), Ok(0));
        assert_eq!(cached.len(), PAGE_SIZE as u64);
        assert_eq!(cached.write_at(input(b"abcdefg", true), offset), Ok(7));
        assert_eq!(cached.len(), offset + 7);
        assert_eq!(cached.append(input(b"hijk", false)), Ok((4, offset + 11)));
        cached.sync(false).unwrap();
        let state = backing.state.lock().unwrap();
        assert_eq!(state.logical_len as u64, offset + 11);
        assert!(
            state.physical_data[PAGE_SIZE..offset as usize]
                .iter()
                .all(|&b| b == 0)
        );
        assert_eq!(&state.physical_data[offset as usize..], b"abcdefghijk");
    });
}

#[test]
fn direct_write_reports_the_prefix_before_a_busy_page() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(vec![0; PAGE_SIZE * 2]));
        let cached = reopen_cached_file(backing.clone());
        let pin = cached.pin_page_or_insert(1).unwrap();
        let direct = FileBackend::DirectRegular(cached);
        let data = vec![0x52; PAGE_SIZE * 2];
        assert_eq!(direct.write_at(&data[..], 0), Ok(PAGE_SIZE));
        assert_eq!(
            direct.write_at(&data[..PAGE_SIZE], PAGE_SIZE as u64),
            Err(VfsError::ResourceBusy)
        );
        drop(pin);
        let state = backing.state.lock().unwrap();
        assert!(state.physical_data[..PAGE_SIZE].iter().all(|&b| b == 0x52));
        assert!(state.physical_data[PAGE_SIZE..].iter().all(|&b| b == 0));
    });
}

#[test]
fn a_partial_overwrite_preserves_the_entire_short_read_suffix() {
    with_test_page_provider(true, |_| {
        let backing = Arc::new(CacheTestFile::new(b"abcdefgh".to_vec()));
        backing.state.lock().unwrap().max_read = 2;
        let cached = reopen_cached_file(backing.clone());
        assert_eq!(cached.write_at(&b"XY"[..], 1), Ok(2));
        cached.sync(false).unwrap();
        assert_eq!(backing.state.lock().unwrap().physical_data, b"aXYdefgh");
    });
}

#[test]
fn a_short_backing_extension_publishes_exactly_the_accepted_prefix() {
    with_test_page_provider(true, |_| {
        for committed in [PAGE_SIZE + 11, PAGE_SIZE + 32] {
            let backing = Arc::new(CacheTestFile::new(vec![0x17; PAGE_SIZE]));
            let cached = reopen_cached_file(backing.clone());
            let extension = backing.clone();
            *backing.before_set_len.lock().unwrap() = Some(Box::new(move || {
                extension.state.lock().unwrap().logical_len = committed;
                extension.fail_next_set_len();
            }));
            let bytes = vec![0x91; PAGE_SIZE + 32];
            assert_eq!(cached.write_at(bytes.as_slice(), 0), Ok(committed));
            assert_eq!(cached.len(), committed as u64);
            assert!(
                !cached
                    .shared
                    .mapping_update_in_progress
                    .load(Ordering::Acquire)
            );
            assert!(!cached.shared.layout_pending.load(Ordering::Acquire));
            assert_eq!(cached.append(&b"!"[..]), Ok((1, committed as u64 + 1)));
            cached.sync(false).unwrap();
            let state = backing.state.lock().unwrap();
            assert_eq!(&state.physical_data[..committed], &bytes[..committed]);
            assert_eq!(state.physical_data[committed], b'!');
        }
    });
}

struct FaultingSource {
    cached: CachedFile,
    bytes: &'static [u8],
    fail: bool,
}

impl ax_io::IoBuf for FaultingSource {
    fn remaining(&self) -> usize {
        self.bytes.len() + 2
    }
}

impl ax_io::Read for FaultingSource {
    fn read(&mut self, out: &mut [u8]) -> ax_io::IoResult<usize> {
        assert!(self.cached.shared.mapping_layout_lock_is_free_for_test());
        assert!(!self.cached.shared.updating.load(Ordering::Acquire));
        let mut first = [0];
        assert_eq!(self.cached.read_at(&mut first[..], 0), Ok(1));
        assert_eq!(first, [0x5a]);
        if self.bytes.is_empty() && self.fail {
            return Err(ax_io::Error::InvalidInput);
        }
        let count = self.bytes.len().min(out.len()).min(3);
        out[..count].copy_from_slice(&self.bytes[..count]);
        self.bytes = &self.bytes[count..];
        Ok(count)
    }
}
