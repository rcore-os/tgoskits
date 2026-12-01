use alloc::{sync::Arc, vec, vec::Vec};
use core::{num::NonZeroUsize, time::Duration};

use ax_block::os::sync::Mutex;
use axfs_ng_vfs::{DeviceId, Metadata, NodePermission, NodeType, VfsError, VfsResult};
use lru::LruCache;

use super::source::ImageSource;

const CORRUPT: VfsError = VfsError::FilesystemCorrupted;
const META_SIZE: usize = 8192;
const COMPRESSOR_OPTIONS: u16 = 1 << 10;
const MAX_XZ_DICTIONARY_SIZE: usize = 8 * 1024 * 1024;
const NO_FRAGMENT: u32 = u32::MAX;
const UNCOMPRESSED_BLOCK: u32 = 1 << 24;

pub(super) struct Image {
    source: ImageSource,
    pub(super) block_size: u32,
    pub(super) inode_count: u32,
    pub(super) bytes_used: u64,
    pub(super) root: u64,
    inode_table: u64,
    directory_table: u64,
    fragment_table: u64,
    fragment_count: u32,
    id_table: u64,
    id_count: u16,
    xattrs: Option<XattrTable>,
    compression: Compression,
    metadata_cache: Mutex<LruCache<u64, MetadataBlock>>,
    data_cache: Mutex<DataCache>,
}

type MetadataBlock = (Arc<[u8]>, u64);
type DataCache = LruCache<(u64, u32), Arc<[u8]>>;

struct XattrTable {
    offsets: u64,
    entries: u32,
    start: u64,
}

enum Compression {
    Zlib,
    Lzo,
    Xz { dictionary_size: usize },
}

#[derive(Clone)]
pub(super) struct Inode {
    pub(super) metadata: Metadata,
    pub(super) data: InodeData,
    pub(super) xattr: Option<u32>,
}

#[derive(Clone)]
pub(super) enum InodeData {
    Directory {
        block: u32,
        offset: u16,
        parent: u32,
    },
    File {
        start: u64,
        fragment: u32,
        offset: u32,
        list: Position,
    },
    Symlink(Arc<[u8]>),
    Special,
}

#[derive(Clone, Copy)]
pub(super) struct Position {
    block: u64,
    offset: usize,
    end: u64,
}

pub(super) struct DirectoryEntry {
    pub(super) name: Vec<u8>,
    pub(super) reference: u64,
    pub(super) inode: u32,
    pub(super) kind: NodeType,
}

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(core::array::from_fn(|i| bytes[at + i]))
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(core::array::from_fn(|i| bytes[at + i]))
}

fn add(offset: u64, size: u64) -> VfsResult<u64> {
    offset.checked_add(size).ok_or(CORRUPT)
}

fn inode_kind(value: u16) -> VfsResult<NodeType> {
    Ok(match value {
        1 | 8 => NodeType::Directory,
        2 | 9 => NodeType::RegularFile,
        3 | 10 => NodeType::Symlink,
        4 | 11 => NodeType::BlockDevice,
        5 | 12 => NodeType::CharacterDevice,
        6 | 13 => NodeType::Fifo,
        7 | 14 => NodeType::Socket,
        _ => return Err(CORRUPT),
    })
}

impl Image {
    pub(super) fn open(source: ImageSource) -> VfsResult<Self> {
        let mut sb = [0; 96];
        if source.read_at(&mut sb[..], 0)? != sb.len() || &sb[..4] != b"hsqs" {
            return Err(VfsError::InvalidInput);
        }
        if le16(&sb, 28) != 4 || le16(&sb, 30) != 0 {
            return Err(VfsError::OperationNotSupported);
        }
        let compression = match le16(&sb, 20) {
            1 => Compression::Zlib,
            3 => Compression::Lzo,
            4 => Compression::Xz {
                dictionary_size: (le32(&sb, 12) as usize).max(META_SIZE),
            },
            _ => return Err(VfsError::OperationNotSupported),
        };
        let block_size = le32(&sb, 12);
        let bytes_used = le64(&sb, 40);
        let id_table = le64(&sb, 48);
        let xattr_table = le64(&sb, 56);
        let inode_table = le64(&sb, 64);
        let directory_table = le64(&sb, 72);
        let fragment_table = le64(&sb, 80);
        let fragment_count = le32(&sb, 16);
        let id_count = le16(&sb, 26);
        let inode_count = le32(&sb, 4);
        if !(4096..=1 << 20).contains(&block_size)
            || !block_size.is_power_of_two()
            || block_size.ilog2() != u32::from(le16(&sb, 22))
            || inode_count == 0
            || id_count == 0
            || bytes_used > source.byte_len()
            || inode_table < sb.len() as u64
            || inode_table >= directory_table
            || directory_table > id_table
            || id_table >= bytes_used
            || (fragment_count != 0 && !(directory_table..id_table).contains(&fragment_table))
        {
            return Err(CORRUPT);
        }
        let mut image = Self {
            source,
            block_size,
            inode_count,
            bytes_used,
            root: le64(&sb, 32),
            inode_table,
            directory_table,
            fragment_table,
            fragment_count,
            id_table,
            id_count,
            xattrs: None,
            compression,
            metadata_cache: Mutex::new(LruCache::new(NonZeroUsize::new(64).unwrap())),
            data_cache: Mutex::new(LruCache::new(NonZeroUsize::new(8).unwrap())),
        };
        if le16(&sb, 24) & COMPRESSOR_OPTIONS != 0
            && let Compression::Xz { .. } = image.compression
        {
            // Compressor options are stored in a metadata block immediately
            // after the superblock. The XZ dictionary is independent of the
            // data block's maximum decompressed length.
            let mut header = [0; 2];
            image.read_exact(sb.len() as u64, &mut header)?;
            let encoded = le16(&header, 0);
            if encoded & 0x8000 == 0 {
                return Err(VfsError::OperationNotSupported);
            }
            let size = encoded & 0x7fff;
            if size < 8 || add(sb.len() as u64 + 2, u64::from(size))? > inode_table {
                return Err(CORRUPT);
            }
            let mut options = [0; 8];
            image.read_exact(sb.len() as u64 + 2, &mut options)?;
            let dictionary_size = le32(&options, 0) as usize;
            if dictionary_size < 4096
                || !(dictionary_size.is_power_of_two()
                    || (dictionary_size.is_multiple_of(3)
                        && (dictionary_size / 3).is_power_of_two()))
            {
                return Err(CORRUPT);
            }
            if dictionary_size > MAX_XZ_DICTIONARY_SIZE {
                return Err(VfsError::OperationNotSupported);
            }
            image.compression = Compression::Xz { dictionary_size };
        }
        if xattr_table != u64::MAX {
            let mut header = [0; 16];
            image.read_exact(xattr_table, &mut header)?;
            let start = le64(&header, 0);
            let entries = le32(&header, 8);
            if !(id_table..xattr_table).contains(&start) || entries == 0 {
                return Err(CORRUPT);
            }
            image.xattrs = Some(XattrTable {
                start,
                entries,
                offsets: add(xattr_table, 16)?,
            });
        }
        Ok(image)
    }

    fn read_exact(&self, offset: u64, out: &mut [u8]) -> VfsResult<()> {
        if add(offset, out.len() as u64)? > self.bytes_used {
            return Err(CORRUPT);
        }
        let len = out.len();
        if self.source.read_at(out, offset)? != len {
            return Err(CORRUPT);
        }
        Ok(())
    }

    fn block(&self, offset: u64, encoded: u32, raw_bit: u32, max: usize) -> VfsResult<Arc<[u8]>> {
        let size = (encoded & !raw_bit) as usize;
        if size == 0 || size > max {
            return Err(CORRUPT);
        }
        let mut input = vec![0; size];
        self.read_exact(offset, &mut input)?;
        if encoded & raw_bit != 0 {
            return Ok(input.into());
        }

        let output = match self.compression {
            Compression::Zlib => {
                miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&input, max)
                    .map_err(|_| CORRUPT)?
            }
            Compression::Lzo => {
                let mut output = vec![0; max];
                let len =
                    lzokay::decompress::decompress(&input, &mut output).map_err(|_| CORRUPT)?;
                output.truncate(len);
                output
            }
            Compression::Xz { dictionary_size } => {
                let mut decoder =
                    xz4rust::XzDecoder::in_heap_with_alloc_dict_size(4096, dictionary_size);
                let mut out = vec![0; max + 1];
                let mut consumed = 0;
                let mut produced = 0;
                loop {
                    let outcome = decoder
                        .decode(&input[consumed..], &mut out[produced..])
                        .map_err(|_| CORRUPT)?;
                    consumed += outcome.input_consumed();
                    produced += outcome.output_produced();
                    if produced > max || (!outcome.is_end_of_stream() && !outcome.made_progress()) {
                        return Err(CORRUPT);
                    }
                    if outcome.is_end_of_stream() {
                        if consumed != input.len() {
                            return Err(CORRUPT);
                        }
                        break;
                    }
                }
                out.truncate(produced);
                out
            }
        };
        Ok(output.into())
    }

    fn metadata_block(&self, position: Position) -> VfsResult<MetadataBlock> {
        let start = position.block;
        if let Some(block) = self.metadata_cache.lock().get(&start).cloned() {
            return if block.1 <= position.end {
                Ok(block)
            } else {
                Err(CORRUPT)
            };
        }
        let mut header = [0; 2];
        let data_offset = add(start, header.len() as u64)?;
        if data_offset > position.end {
            return Err(CORRUPT);
        }
        self.read_exact(start, &mut header)?;
        let encoded = u32::from(le16(&header, 0));
        let next = add(data_offset, u64::from(encoded & 0x7fff))?;
        if next > position.end {
            return Err(CORRUPT);
        }
        let data = self.block(data_offset, encoded, 1 << 15, META_SIZE)?;
        if data.is_empty() {
            return Err(CORRUPT);
        }
        self.metadata_cache.lock().put(start, (data.clone(), next));
        Ok((data, next))
    }

    fn metadata(&self, position: &mut Position, mut out: &mut [u8]) -> VfsResult<()> {
        while !out.is_empty() {
            let (block, next) = self.metadata_block(*position)?;
            let available = block.get(position.offset..).ok_or(CORRUPT)?;
            let count = available.len().min(out.len());
            let (head, tail) = out.split_at_mut(count);
            head.copy_from_slice(&available[..count]);
            out = tail;
            position.offset += count;
            if position.offset == block.len() {
                position.block = next;
                position.offset = 0;
            }
        }
        Ok(())
    }

    fn entry_position(base: u64, end: u64, reference: u64) -> VfsResult<Position> {
        let offset = (reference & 0xffff) as usize;
        let block = add(base, reference >> 16)?;
        if offset >= META_SIZE || block > end {
            return Err(CORRUPT);
        }
        Ok(Position { block, offset, end })
    }

    fn read_table(&self, table: u64, index: u32, entry: &mut [u8]) -> VfsResult<()> {
        let byte = u64::from(index) * entry.len() as u64;
        let mut raw = [0; 8];
        self.read_exact(add(table, byte / META_SIZE as u64 * 8)?, &mut raw)?;
        let block = le64(&raw, 0);
        if block < self.inode_table || block >= table {
            return Err(CORRUPT);
        }
        self.metadata(
            &mut Position {
                block,
                offset: (byte % META_SIZE as u64) as usize,
                end: table,
            },
            entry,
        )
    }

    fn id(&self, index: u16) -> VfsResult<u32> {
        if index >= self.id_count {
            return Err(CORRUPT);
        }
        let mut id = [0; 4];
        self.read_table(self.id_table, u32::from(index), &mut id)?;
        Ok(le32(&id, 0))
    }

    pub(super) fn inode(&self, reference: u64) -> VfsResult<Inode> {
        let mut position = Self::entry_position(self.inode_table, self.directory_table, reference)?;
        let mut common = [0; 16];
        self.metadata(&mut position, &mut common)?;
        let kind = le16(&common, 0);
        let number = le32(&common, 12);
        if number == 0 || number > self.inode_count {
            return Err(CORRUPT);
        }
        let mtime = Duration::from_secs(u64::from(le32(&common, 8)));
        let mut metadata = Metadata {
            device: 0,
            inode: u64::from(number),
            nlink: 1,
            mode: NodePermission::from_bits_truncate(le16(&common, 2)),
            node_type: inode_kind(kind)?,
            uid: self.id(le16(&common, 4))?,
            gid: self.id(le16(&common, 6))?,
            size: 0,
            block_size: u64::from(self.block_size),
            blocks: 0,
            rdev: DeviceId::default(),
            atime: mtime,
            mtime,
            ctime: mtime,
        };

        let mut raw = [0; 40];
        let mut xattr = u32::MAX;
        let data = match kind {
            1 => {
                self.metadata(&mut position, &mut raw[..16])?;
                metadata.nlink = u64::from(le32(&raw, 4));
                metadata.size = u64::from(le16(&raw, 8));
                InodeData::Directory {
                    block: le32(&raw, 0),
                    offset: le16(&raw, 10),
                    parent: le32(&raw, 12),
                }
            }
            8 => {
                self.metadata(&mut position, &mut raw[..24])?;
                metadata.nlink = u64::from(le32(&raw, 0));
                metadata.size = u64::from(le32(&raw, 4));
                xattr = le32(&raw, 20);
                InodeData::Directory {
                    block: le32(&raw, 8),
                    offset: le16(&raw, 18),
                    parent: le32(&raw, 12),
                }
            }
            2 => {
                self.metadata(&mut position, &mut raw[..16])?;
                metadata.size = u64::from(le32(&raw, 12));
                metadata.blocks = metadata.size.div_ceil(512);
                InodeData::File {
                    start: u64::from(le32(&raw, 0)),
                    fragment: le32(&raw, 4),
                    offset: le32(&raw, 8),
                    list: position,
                }
            }
            9 => {
                self.metadata(&mut position, &mut raw)?;
                metadata.size = le64(&raw, 8);
                metadata.blocks = metadata
                    .size
                    .checked_sub(le64(&raw, 16))
                    .ok_or(CORRUPT)?
                    .div_ceil(512);
                metadata.nlink = u64::from(le32(&raw, 24));
                xattr = le32(&raw, 36);
                InodeData::File {
                    start: le64(&raw, 0),
                    fragment: le32(&raw, 28),
                    offset: le32(&raw, 32),
                    list: position,
                }
            }
            3 | 10 => {
                self.metadata(&mut position, &mut raw[..8])?;
                metadata.nlink = u64::from(le32(&raw, 0));
                metadata.size = u64::from(le32(&raw, 4));
                if metadata.size > 4096 {
                    return Err(CORRUPT);
                }
                let mut target = vec![0; metadata.size as usize];
                self.metadata(&mut position, &mut target)?;
                if kind == 10 {
                    self.metadata(&mut position, &mut raw[..4])?;
                    xattr = le32(&raw, 0);
                }
                InodeData::Symlink(target.into())
            }
            4 | 5 | 11 | 12 => {
                self.metadata(&mut position, &mut raw[..if kind >= 11 { 12 } else { 8 }])?;
                metadata.nlink = u64::from(le32(&raw, 0));
                let id = le32(&raw, 4);
                metadata.rdev =
                    DeviceId::new((id >> 8) & 0xfff, (id & 0xff) | (id >> 12 & 0xfff00));
                if kind >= 11 {
                    xattr = le32(&raw, 8);
                }
                InodeData::Special
            }
            _ => {
                self.metadata(&mut position, &mut raw[..if kind >= 13 { 8 } else { 4 }])?;
                metadata.nlink = u64::from(le32(&raw, 0));
                if kind >= 13 {
                    xattr = le32(&raw, 4);
                }
                InodeData::Special
            }
        };
        Ok(Inode {
            metadata,
            data,
            xattr: (xattr != u32::MAX).then_some(xattr),
        })
    }
}

impl Image {
    pub(super) fn directory(
        &self,
        inode: &Inode,
        mut visit: impl FnMut(DirectoryEntry) -> bool,
    ) -> VfsResult<()> {
        let InodeData::Directory { block, offset, .. } = inode.data else {
            return Err(VfsError::NotADirectory);
        };
        let reference = u64::from(block) << 16 | u64::from(offset);
        let mut position = Self::entry_position(self.directory_table, self.id_table, reference)?;
        let mut remaining = inode.metadata.size.checked_sub(3).ok_or(CORRUPT)?;
        let mut header = [0; 12];
        let mut entry = [0; 8];
        while remaining > 0 {
            remaining = remaining.checked_sub(header.len() as u64).ok_or(CORRUPT)?;
            self.metadata(&mut position, &mut header)?;
            let count = le32(&header, 0);
            if count >= 256 {
                return Err(CORRUPT);
            }
            let child_block = u64::from(le32(&header, 4)) << 16;
            let base_inode = le32(&header, 8);
            for _ in 0..=count {
                remaining = remaining.checked_sub(entry.len() as u64).ok_or(CORRUPT)?;
                self.metadata(&mut position, &mut entry)?;
                let name_len = usize::from(le16(&entry, 6)) + 1;
                if name_len > 256 {
                    return Err(CORRUPT);
                }
                remaining = remaining.checked_sub(name_len as u64).ok_or(CORRUPT)?;
                let mut name = vec![0; name_len];
                self.metadata(&mut position, &mut name)?;
                if name.iter().any(|byte| matches!(byte, b'/' | 0))
                    || matches!(name.as_slice(), b"." | b"..")
                {
                    return Err(CORRUPT);
                }
                let delta = i32::from(le16(&entry, 2) as i16);
                let number = base_inode.checked_add_signed(delta).ok_or(CORRUPT)?;
                if number == 0 || number > self.inode_count {
                    return Err(CORRUPT);
                }
                if !visit(DirectoryEntry {
                    name,
                    reference: child_block | u64::from(le16(&entry, 0)),
                    inode: number,
                    kind: inode_kind(le16(&entry, 4))?,
                }) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn data_block(&self, start: u64, encoded: u32) -> VfsResult<Arc<[u8]>> {
        if start < 96 || add(start, u64::from(encoded & !UNCOMPRESSED_BLOCK))? > self.inode_table {
            return Err(CORRUPT);
        }
        let key = (start, encoded);
        if let Some(block) = self.data_cache.lock().get(&key).cloned() {
            return Ok(block);
        }
        let data = self.block(start, encoded, UNCOMPRESSED_BLOCK, self.block_size as usize)?;
        self.data_cache.lock().put(key, data.clone());
        Ok(data)
    }

    fn fragment(&self, index: u32) -> VfsResult<Arc<[u8]>> {
        if index >= self.fragment_count {
            return Err(CORRUPT);
        }
        let mut entry = [0; 16];
        self.read_table(self.fragment_table, index, &mut entry)?;
        self.data_block(le64(&entry, 0), le32(&entry, 8))
    }

    pub(super) fn read_file(&self, inode: &Inode, offset: u64, out: &mut [u8]) -> VfsResult<usize> {
        let size = inode.metadata.size;
        let wanted = usize::try_from(size.saturating_sub(offset).min(out.len() as u64))
            .map_err(|_| CORRUPT)?;
        let out = &mut out[..wanted];
        if out.is_empty() {
            return Ok(0);
        }
        let InodeData::File {
            mut start,
            fragment,
            offset: fragment_offset,
            mut list,
        } = inode.data
        else {
            return Err(VfsError::InvalidInput);
        };
        let block_size = u64::from(self.block_size);
        let file_blocks = if fragment == NO_FRAGMENT {
            size.div_ceil(block_size)
        } else {
            size / block_size
        };
        let first = offset / block_size;
        // A metadata block starts with a two-byte header and expands to
        // at most META_SIZE bytes. Each file block needs a four-byte record.
        if file_blocks > (list.end - list.block).saturating_mul(META_SIZE as u64 / 8) {
            return Err(CORRUPT);
        }
        let mut encoded = [0; 4];
        for _ in 0..first.min(file_blocks) {
            self.metadata(&mut list, &mut encoded)?;
            start = add(start, u64::from(le32(&encoded, 0) & !UNCOMPRESSED_BLOCK))?;
        }

        let mut done = 0;
        while done < wanted {
            let file_offset = add(offset, done as u64)?;
            let index = file_offset / block_size;
            let block_offset = (file_offset % block_size) as usize;
            let count = (wanted - done).min(block_size as usize - block_offset);
            let dst = &mut out[done..done + count];
            if index == file_blocks {
                let data = self.fragment(fragment)?;
                let lo = (fragment_offset as usize)
                    .checked_add(block_offset)
                    .ok_or(CORRUPT)?;
                let hi = lo.checked_add(count).ok_or(CORRUPT)?;
                dst.copy_from_slice(data.get(lo..hi).ok_or(CORRUPT)?);
            } else {
                self.metadata(&mut list, &mut encoded)?;
                let encoded = le32(&encoded, 0);
                if encoded == 0 {
                    dst.fill(0);
                } else {
                    let data = self.data_block(start, encoded)?;
                    dst.copy_from_slice(
                        data.get(block_offset..block_offset + count)
                            .ok_or(CORRUPT)?,
                    );
                    start = add(start, u64::from(encoded & !UNCOMPRESSED_BLOCK))?;
                }
            }
            done += count;
        }
        Ok(done)
    }

    pub(super) fn find_xattr(&self, inode: &Inode, wanted: &[u8]) -> VfsResult<Vec<u8>> {
        let mut value = None;
        self.xattrs(
            inode,
            |name| name == wanted,
            |_, found| {
                value = Some(found);
                false
            },
        )?;
        value.ok_or(VfsError::DataMissing)
    }

    pub(super) fn list_xattrs(&self, inode: &Inode) -> VfsResult<Vec<Vec<u8>>> {
        let mut names = Vec::new();
        let mut total = 0;
        self.xattrs(
            inode,
            |_| false,
            |name, _| {
                total += name.len() + 1;
                if total > 1 << 16 {
                    return false;
                }
                names.push(name);
                true
            },
        )?;
        if total > 1 << 16 {
            return Err(VfsError::ValueOverflow);
        }
        Ok(names)
    }

    fn xattrs(
        &self,
        inode: &Inode,
        read_value: impl Fn(&[u8]) -> bool,
        mut visit: impl FnMut(Vec<u8>, Vec<u8>) -> bool,
    ) -> VfsResult<()> {
        let Some(index) = inode.xattr else {
            return Ok(());
        };
        let table = self.xattrs.as_ref().ok_or(CORRUPT)?;
        if index >= table.entries {
            return Err(CORRUPT);
        }
        let mut id = [0; 16];
        self.read_table(table.offsets, index, &mut id)?;
        let mut position = Self::entry_position(table.start, table.offsets - 16, le64(&id, 0))?;
        let count = le32(&id, 8);
        if count > 1 << 16 {
            return Err(CORRUPT);
        }
        for _ in 0..count {
            let mut header = [0; 4];
            self.metadata(&mut position, &mut header)?;
            let kind = le16(&header, 0);
            let prefix = match kind & 0xff {
                0 => b"user.".as_slice(),
                1 => b"trusted.",
                2 => b"security.",
                _ => b"",
            };
            let len = usize::from(le16(&header, 2));
            if len == 0 || prefix.len() + len > 255 {
                return Err(CORRUPT);
            }
            let mut name = prefix.to_vec();
            name.resize(prefix.len() + len, 0);
            self.metadata(&mut position, &mut name[prefix.len()..])?;
            self.metadata(&mut position, &mut header)?;
            let len = le32(&header, 0) as usize;
            if len > 1 << 16 || (kind & 0x100 != 0 && len != 8) {
                return Err(CORRUPT);
            }
            let wants_value = !prefix.is_empty() && read_value(&name);
            let mut value = vec![0; len];
            self.metadata(&mut position, &mut value)?;
            if wants_value && kind & 0x100 != 0 {
                let mut overflow =
                    Self::entry_position(table.start, table.offsets - 16, le64(&value, 0))?;
                self.metadata(&mut overflow, &mut header)?;
                let len = le32(&header, 0) as usize;
                if len > 1 << 16 {
                    return Err(CORRUPT);
                }
                value.resize(len, 0);
                self.metadata(&mut overflow, &mut value)?;
            }
            if !prefix.is_empty() && !visit(name, value) {
                break;
            }
        }
        Ok(())
    }
}
