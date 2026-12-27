//! Check Live roots with the same compression boundaries as ax-fs-ng.
use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use flate2::bufread::GzDecoder;
use ruzstd::decoding::StreamingDecoder;

use super::live::Rootfs;

const MAX_BYTES: u64 = 1 << 30;
const MAX_WINDOW: u64 = 32 << 20;

enum Entry {
    Link(String),
    Executable(Option<u16>),
}

type Entries = HashMap<String, Entry>;

pub(super) fn check(path: &Path, rootfs: Rootfs, machine: u16) -> Result<()> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    ensure!(
        (1..=MAX_BYTES).contains(&len),
        "invalid UEFI initramfs size: {len}"
    );
    let mut src = BufReader::new(file);
    let mut entries = Entries::new();
    while src.stream_position()? < len {
        let mut magic = [0; 4];
        src.read_exact(&mut magic)?;
        src.seek_relative(-4)?;
        match magic {
            [0x1f, 0x8b, ..] => {
                inspect(GzDecoder::new(&mut src), &mut entries)?;
            }
            [0x28, 0xb5, 0x2f, 0xfd] => {
                let mut frame = StreamingDecoder::new_with_max_window_size(&mut src, MAX_WINDOW)?;
                let size = frame.decoder.content_size();
                ensure!(size <= MAX_BYTES, "zstd frame exceeds 1 GiB");
                let read = inspect(&mut frame, &mut entries)?;
                ensure!(size == 0 || size == read, "zstd frame length mismatch");
                if let Some(sum) = frame.decoder.get_checksum_from_data() {
                    ensure!(
                        Some(sum) == frame.decoder.get_calculated_checksum(),
                        "zstd checksum mismatch"
                    );
                }
            }
            _ => {
                inspect(&mut src, &mut entries)?;
            }
        }
    }
    let (programs, elf): (&[&str], &str) = match rootfs {
        Rootfs::Busybox => (&["init", "bin/sh"], "bin/busybox"),
        Rootfs::Ubuntu => (
            &["sbin/init", "usr/sbin/gdm3", "usr/bin/gnome-shell"],
            "usr/lib/systemd/systemd",
        ),
    };
    for program in programs {
        resolve(&entries, program)?;
    }
    ensure!(
        resolve(&entries, elf)? == Some(machine),
        "expected ELF machine {machine} for /{elf}"
    );
    Ok(())
}

// A compressed member may contain several complete archives, but no entry may
// straddle two members. Keep the executable index across archive boundaries.
fn inspect(reader: impl Read, entries: &mut Entries) -> Result<u64> {
    let mut src = BufReader::new(reader.take(MAX_BYTES + 1));
    let mut trailer = false;
    while !src.fill_buf()?.is_empty() {
        if trailer && src.fill_buf()?[0] == 0 {
            padding(&mut src, 4)?;
            continue;
        }
        let mut header = [0; 110];
        src.read_exact(&mut header)
            .context("truncated newc header")?;
        ensure!(&header[..6] == b"070701", "expected a newc archive");
        let mut fields = [0u32; 13];
        for (field, bytes) in fields.iter_mut().zip(header[6..].as_chunks::<8>().0) {
            *field = u32::from_str_radix(std::str::from_utf8(bytes)?, 16)?;
        }
        let mode = fields[1];
        let size = u64::from(fields[6]);
        let len = fields[11] as usize;
        ensure!(
            (1..=4096).contains(&len) && size <= MAX_BYTES,
            "invalid newc entry size"
        );
        let mut name = vec![0; len];
        src.read_exact(&mut name)?;
        ensure!(
            name.pop() == Some(0) && !name.contains(&0),
            "invalid newc name"
        );
        let name = std::str::from_utf8(&name)?.trim_start_matches("./");
        padding(&mut src, (110 + len).next_multiple_of(4) - (110 + len))?;
        trailer = name == "TRAILER!!!";
        if trailer {
            ensure!(size == 0, "newc trailer contains data");
            continue;
        }
        ensure!(
            name == "."
                || name.is_empty()
                || !name.split('/').any(|part| part == ".." || part.is_empty()),
            "invalid newc path: {name}"
        );
        let mut data = (&mut src).take(size);
        entries.remove(name);
        match mode & 0o170000 {
            0o120000 => {
                ensure!((1..=4096).contains(&size), "invalid link: {name}");
                let mut link = String::new();
                data.read_to_string(&mut link)?;
                entries.insert(name.into(), Entry::Link(link));
            }
            0o100000 if mode & 0o111 != 0 && size > 0 => {
                let mut prefix = [0; 20];
                if size >= 20 {
                    data.read_exact(&mut prefix)?;
                }
                let machine = prefix
                    .starts_with(b"\x7fELF\x02\x01")
                    .then(|| u16::from_le_bytes([prefix[18], prefix[19]]));
                entries.insert(name.into(), Entry::Executable(machine));
            }
            _ => {}
        }
        io::copy(&mut data, &mut io::sink())?;
        ensure!(data.limit() == 0, "truncated newc entry: {name}");
        padding(&mut src, (size.next_multiple_of(4) - size) as usize)?;
    }
    let read = MAX_BYTES + 1 - src.into_inner().limit();
    ensure!(read <= MAX_BYTES, "inflated member exceeds 1 GiB");
    ensure!(trailer, "missing newc trailer in initramfs member");
    Ok(read)
}

fn padding(src: &mut impl Read, count: usize) -> Result<()> {
    let mut bytes = [0; 4];
    src.read_exact(&mut bytes[..count])?;
    ensure!(bytes == [0; 4], "nonzero newc padding");
    Ok(())
}

// Resolve both directory links (/sbin -> usr/sbin) and the final init link
// within the guest. Never follow these paths on the host.
fn resolve(entries: &Entries, path: &str) -> Result<Option<u16>> {
    let mut pending: Vec<_> = path.rsplit('/').collect();
    let mut parts = Vec::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop();
                continue;
            }
            _ => parts.push(part),
        }
        match entries.get(&parts.join("/")) {
            Some(Entry::Link(target)) => {
                links += 1;
                ensure!(links <= 40, "too many links resolving /{path}");
                parts.pop();
                if target.starts_with('/') {
                    parts.clear();
                }
                pending.extend(target.rsplit('/'));
            }
            Some(Entry::Executable(machine)) if pending.is_empty() => return Ok(*machine),
            _ => {}
        }
    }
    bail!("missing executable /{path}")
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write};

    use flate2::{Compression, write::GzEncoder};
    use tempfile::tempdir;

    use super::*;
    use crate::image::{InitramfsBuilder, InitramfsCompression};

    #[test]
    fn ubuntu_requires_a_resolvable_init_across_members() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("root.gz");
        let mut root = InitramfsBuilder::new();
        let mut elf = [0; 20];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[18..].copy_from_slice(&62u16.to_le_bytes());
        root.add_file("usr/lib/systemd/systemd", &elf, 0o755)?;
        root.add_file("usr/sbin/gdm3", &elf, 0o755)?;
        root.add_file("usr/bin/gnome-shell", &elf, 0o755)?;
        root.add_symlink("usr/sbin/init", "../lib/systemd/systemd", 0o777)?;
        let gzip = || InitramfsCompression::Gzip(Compression::fast());
        let mut data = root.build(gzip())?;
        fs::write(&path, &data)?;
        let error = check(&path, Rootfs::Ubuntu, 62).unwrap_err();
        assert!(error.to_string().contains("/sbin/init"));
        let mut links = InitramfsBuilder::new();
        links.add_symlink("sbin", "/usr/sbin", 0o777)?;
        data.extend(links.build(gzip())?);
        fs::write(&path, data)?;
        check(&path, Rootfs::Ubuntu, 62)
    }

    #[test]
    fn compressed_members_cannot_split_a_newc_entry() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("root.gz");
        let mut root = InitramfsBuilder::new();
        root.add_file("init", b"shell script", 0o755)?;
        let archive = root.build(InitramfsCompression::None)?;
        let split = archive
            .windows(5)
            .position(|bytes| bytes == b"shell")
            .unwrap()
            + 2;
        let mut data = Vec::new();
        for part in [&archive[..split], &archive[split..]] {
            let mut member = GzEncoder::new(&mut data, Compression::fast());
            member.write_all(part)?;
            member.finish()?;
        }
        fs::write(&path, data)?;
        let error = check(&path, Rootfs::Busybox, 243).unwrap_err();
        assert!(error.to_string().contains("truncated newc entry: init"));
        Ok(())
    }
}
