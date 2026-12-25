//! Allocation-free parsing of aligned newc members.
#![no_std]

use core::str;

const CPIO_HEADER_LEN: usize = 110;
const MAX_NAME: usize = 4096;
const ZSTD_MAGIC: &[u8] = b"\x28\xb5\x2f\xfd";

/// Structural failures, independent of filesystem policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Invalid field, checksum or padding.
    Corrupt(&'static str),
    /// Name cannot be represented as UTF-8.
    InvalidText,
    /// Overflow in archive offsets.
    TooLarge,
}

/// A borrowed record and its Unix metadata.
pub struct Entry<'a> {
    /// Member name without the final NUL.
    pub name: &'a str,
    /// Unpadded payload.
    pub data: &'a [u8],
    /// Inode number.
    pub ino: u32,
    /// Unix mode including file type.
    pub mode: u32,
    /// Owner ID.
    pub uid: u32,
    /// Group ID.
    pub gid: u32,
    /// Link count.
    pub nlink: u32,
    /// Modification time in seconds.
    pub mtime: u32,
    /// Containing device major.
    pub dev_major: u32,
    /// Containing device minor.
    pub dev_minor: u32,
    /// Special device major.
    pub rdev_major: u32,
    /// Special device minor.
    pub rdev_minor: u32,
}

/// Visit a single archive. Returns consumed bytes and number of non-trailer entries.
pub fn parse_newc<'a, E: From<Error>>(
    input: &'a [u8],
    mut consume: impl FnMut(Entry<'a>) -> Result<(), E>,
) -> Result<(usize, usize), E> {
    let mut pos = 0;
    let mut entries = 0;
    while let Some(entry) = next(input, &mut pos)? {
        consume(entry)?;
        entries += 1;
    }
    Ok((pos, entries))
}

fn next<'a>(input: &'a [u8], cursor: &mut usize) -> Result<Option<Entry<'a>>, Error> {
    let mut pos = *cursor;
    if pos == input.len()
        || input.get(pos) == Some(&0)
        || input[pos..].starts_with(&[0x1f, 0x8b])
        || input[pos..].starts_with(ZSTD_MAGIC)
    {
        *cursor = pos;
        return Ok(None);
    }
    let hdr = input
        .get(pos..pos.checked_add(CPIO_HEADER_LEN).ok_or(Error::TooLarge)?)
        .ok_or(Error::Corrupt("truncated cpio header"))?;
    let checksum = match &hdr[..6] {
        b"070701" => false,
        b"070702" => true,
        _ => return Err(Error::Corrupt("invalid cpio magic")),
    };
    let mut fields = [0u32; 13];
    for (index, field) in fields.iter_mut().enumerate() {
        *field = u32::from_str_radix(
            str::from_utf8(&hdr[6 + index * 8..14 + index * 8])
                .map_err(|_| Error::Corrupt("non-hex cpio field"))?,
            16,
        )
        .map_err(|_| Error::Corrupt("non-hex cpio field"))?;
    }
    let name_len = usize::try_from(fields[11]).map_err(|_| Error::TooLarge)?;
    if !(1..=MAX_NAME).contains(&name_len) {
        return Err(Error::Corrupt("invalid cpio name length"));
    }
    let name_start = pos.checked_add(CPIO_HEADER_LEN).ok_or(Error::TooLarge)?;
    let name_end = name_start.checked_add(name_len).ok_or(Error::TooLarge)?;
    let name = input
        .get(name_start..name_end)
        .ok_or(Error::Corrupt("truncated cpio filename"))?;
    if name.last() != Some(&0) || name[..name_len - 1].contains(&0) {
        return Err(Error::Corrupt("invalid cpio filename terminator"));
    }
    let name = str::from_utf8(&name[..name_len - 1]).map_err(|_| Error::InvalidText)?;
    let data_start = align4(name_end)?;
    if !input
        .get(name_end..data_start)
        .is_some_and(|padding| padding.iter().all(|byte| *byte == 0))
    {
        return Err(Error::Corrupt("nonzero cpio name padding"));
    }
    let data_end = data_start
        .checked_add(fields[6] as usize)
        .ok_or(Error::TooLarge)?;
    let data = input
        .get(data_start..data_end)
        .ok_or(Error::Corrupt("truncated cpio data"))?;
    if checksum
        && data
            .iter()
            .fold(0u32, |acc, byte| acc.wrapping_add(*byte as u32))
            != fields[12]
    {
        return Err(Error::Corrupt("cpio checksum mismatch"));
    }
    pos = align4(data_end)?;
    if pos > input.len() {
        return Err(Error::Corrupt("truncated cpio padding"));
    }
    if input[data_end..pos].iter().any(|byte| *byte != 0) {
        return Err(Error::Corrupt("nonzero cpio data padding"));
    }
    if name == "TRAILER!!!" {
        if !data.is_empty() {
            return Err(Error::Corrupt("trailer contains data"));
        }
        *cursor = pos;
        return Ok(None);
    }
    *cursor = pos;
    Ok(Some(Entry {
        name,
        data,
        ino: fields[0],
        mode: fields[1],
        uid: fields[2],
        gid: fields[3],
        nlink: fields[4],
        mtime: fields[5],
        dev_major: fields[7],
        dev_minor: fields[8],
        rdev_major: fields[9],
        rdev_minor: fields[10],
    }))
}

fn align4(position: usize) -> Result<usize, Error> {
    position
        .checked_add(3)
        .map(|position| position & !3)
        .ok_or(Error::TooLarge)
}

/// Largest prefix inspected before the allocator starts.
pub const MAX_ASSETS: usize = 4 << 20;

/// A closed, data-only subset of newc. No links, device nodes or executable
/// paths can pass from a separately loaded theme to the filesystem.
#[derive(Default, Clone, Copy)]
pub struct BootAssets<'a> {
    logos: [Option<&'a [u8]>; 3],
    footer: Option<&'a [u8]>,
    theme: Option<&'a [u8]>,
    font: Option<&'a [u8]>,
    len: usize,
}

impl<'a> BootAssets<'a> {
    /// Match only an entire, terminated first member. Never scan the root image.
    pub fn open(input: &'a [u8]) -> Option<Self> {
        let bytes = &input[..input.len().min(MAX_ASSETS)];
        let mut assets = Self::default();
        let mut pos = 0;
        for _ in 0..16 {
            let start = pos;
            let Some(entry) = next(bytes, &mut pos).ok()? else {
                if pos == start || assets.theme.is_none() {
                    return None;
                }
                assets.len = pos;
                return Some(assets);
            };
            if entry.mode & 0o170000 == 0o040000
                && entry.data.is_empty()
                && matches!(
                    entry.name,
                    "." | "boot"
                        | "boot/splash"
                        | "boot/splash/arceos"
                        | "boot/splash/starryos"
                        | "boot/splash/axvisor"
                        | "boot/splash/common"
                )
            {
                continue;
            }
            if entry.mode & 0o170000 != 0o100000 || entry.nlink != 1 {
                return None;
            }
            let slot = match entry.name {
                "boot/splash/arceos/logo.bmp" => &mut assets.logos[0],
                "boot/splash/starryos/logo.bmp" => &mut assets.logos[1],
                "boot/splash/axvisor/logo.bmp" => &mut assets.logos[2],
                "boot/splash/common/powered-by.bmp" => &mut assets.footer,
                "boot/splash/common/font.psf" => &mut assets.font,
                "boot/splash/theme" if entry.data.len() <= 256 => &mut assets.theme,
                _ => return None,
            };
            if slot.replace(entry.data).is_some() {
                return None;
            }
        }
        None
    }

    /// Size through the aligned trailer, excluding any following root archive.
    pub fn prefix_len(self) -> usize {
        self.len
    }
    /// Product logo in the native bitmap format.
    pub fn logo(self, product: &str) -> Option<&'a [u8]> {
        match product {
            "ArceOS" => self.logos[0],
            "StarryOS" => self.logos[1],
            "Axvisor" => self.logos[2],
            _ => None,
        }
    }
    /// Optional footer bitmap.
    pub fn footer(self) -> Option<&'a [u8]> {
        self.footer
    }
    /// Normalized theme parameters from the host.
    pub fn theme(self) -> Option<&'a [u8]> {
        self.theme
    }
    /// Optional console font.
    pub fn font(self) -> Option<&'a [u8]> {
        self.font
    }
}
