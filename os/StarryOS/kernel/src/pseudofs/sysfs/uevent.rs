//! Synthetic device events through a sysfs uevent attribute.

use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, Ordering};

use axfs_ng_vfs::{NodePermission, VfsError, VfsResult};
use linux_raw_sys::netlink::NETLINK_KOBJECT_UEVENT;

use crate::{
    file::netlink,
    pseudofs::{DirectRwFsFileOps, SimpleFs, SpecialFsFile},
};

const GROUP_KERNEL: u32 = 1;
const MAX_ENV_BYTES: usize = 2048;
const MAX_ENV_FIELDS: usize = 63;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(super) struct UeventFile {
    devpath: String,
    subsystem: &'static str,
    properties: Vec<String>,
    readable: String,
}

impl UeventFile {
    pub(super) fn new_node(
        fs: Arc<SimpleFs>,
        devpath: String,
        subsystem: &'static str,
        properties: Vec<String>,
    ) -> Arc<SpecialFsFile<Self>> {
        let mut readable = properties.join("\n");
        readable.push('\n');
        SpecialFsFile::new_regular_with_perm(
            fs,
            Self {
                devpath,
                subsystem,
                properties,
                readable,
            },
            NodePermission::from_bits_truncate(0o644),
        )
    }
}

impl DirectRwFsFileOps for UeventFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let available =
            &self.readable.as_bytes()[offset.min(self.readable.len() as u64) as usize..];
        let len = buf.len().min(available.len());
        buf[..len].copy_from_slice(&available[..len]);
        Ok(len)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        let (action, arguments) = parse_request(buf)?;
        let message = self.message(action, arguments)?;
        netlink::broadcast(NETLINK_KOBJECT_UEVENT, GROUP_KERNEL, message.as_bytes());
        Ok(buf.len())
    }
}

fn parse_request(buf: &[u8]) -> VfsResult<(&str, Option<&str>)> {
    if buf.len() > MAX_ENV_BYTES {
        return Err(VfsError::InvalidInput);
    }
    let input = core::str::from_utf8(buf).map_err(|_| VfsError::InvalidInput)?;
    let input = input.strip_suffix(['\n', '\0']).unwrap_or(input);
    let (action, arguments) = input
        .split_once(' ')
        .map_or((input, None), |(action, args)| (action, Some(args)));
    if !matches!(
        action,
        "add" | "remove" | "change" | "move" | "online" | "offline" | "bind" | "unbind"
    ) {
        return Err(VfsError::InvalidInput);
    }

    Ok((action, arguments))
}

impl UeventFile {
    fn message(&self, action: &str, arguments: Option<&str>) -> VfsResult<String> {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let mut message = format!("{action}@{}\0", self.devpath);
        // Linux limits only the environment following the action@path header.
        let env_start = message.len();
        let mut fields = 0;
        let mut append = |prefix: &str, value: &str| {
            if message.len() - env_start + prefix.len() + value.len() + 1 > MAX_ENV_BYTES
                || fields >= MAX_ENV_FIELDS
                || value.contains('\0')
            {
                return Err(VfsError::InvalidInput);
            }
            message.push_str(prefix);
            message.push_str(value);
            message.push('\0');
            fields += 1;
            Ok(())
        };
        append("ACTION=", action)?;
        append("DEVPATH=", &self.devpath)?;
        append("SUBSYSTEM=", self.subsystem)?;
        append("SEQNUM=", &sequence.to_string())?;
        append_synthetic_fields(arguments, &mut append)?;
        for field in &self.properties {
            if !field.starts_with("SUBSYSTEM=")
                && !(action == "unbind" && field.starts_with("MODALIAS="))
            {
                append("", field)?;
            }
        }
        Ok(message)
    }
}

fn append_synthetic_fields(
    args: Option<&str>,
    mut append: impl FnMut(&str, &str) -> VfsResult<()>,
) -> VfsResult<()> {
    let Some(args) = args else {
        return append("SYNTH_UUID=", "0");
    };
    let mut parts = args.split(' ');
    let uuid = parts.next().ok_or(VfsError::InvalidInput)?;
    if uuid.len() != 36
        || !uuid.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
    {
        return Err(VfsError::InvalidInput);
    }
    append("SYNTH_UUID=", uuid)?;
    for pair in parts {
        let (key, value) = pair.split_once('=').ok_or(VfsError::InvalidInput)?;
        let alphanumeric =
            |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_alphanumeric());
        if !alphanumeric(key) || !alphanumeric(value) {
            return Err(VfsError::InvalidInput);
        }
        append("SYNTH_ARG_", pair)?;
    }
    Ok(())
}
