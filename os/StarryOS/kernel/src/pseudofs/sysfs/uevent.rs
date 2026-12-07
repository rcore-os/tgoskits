//! Synthetic device events through a sysfs uevent attribute.

use alloc::{format, string::String, sync::Arc, vec::Vec};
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

        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let mut env = format!(
            "ACTION={action}\0DEVPATH={}\0SUBSYSTEM={}\0SEQNUM={sequence}\0",
            self.devpath, self.subsystem
        );
        append_synthetic_fields(&mut env, arguments)?;
        for field in &self.properties {
            if !field.starts_with("SUBSYSTEM=")
                && !(action == "unbind" && field.starts_with("MODALIAS="))
            {
                append_field(&mut env, field)?;
            }
        }
        let mut message = format!("{action}@{}\0", self.devpath);
        message.push_str(&env);
        netlink::broadcast(NETLINK_KOBJECT_UEVENT, GROUP_KERNEL, message.as_bytes());
        Ok(buf.len())
    }
}

fn append_synthetic_fields(env: &mut String, args: Option<&str>) -> VfsResult<()> {
    let Some(args) = args else {
        return append_field(env, "SYNTH_UUID=0");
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
    append_field(env, &format!("SYNTH_UUID={uuid}"))?;
    for pair in parts {
        let (key, value) = pair.split_once('=').ok_or(VfsError::InvalidInput)?;
        let alphanumeric =
            |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_alphanumeric());
        if !alphanumeric(key) || !alphanumeric(value) {
            return Err(VfsError::InvalidInput);
        }
        append_field(env, &format!("SYNTH_ARG_{key}={value}"))?;
    }
    Ok(())
}

fn append_field(env: &mut String, field: &str) -> VfsResult<()> {
    if env.len() + field.len() + 1 > MAX_ENV_BYTES
        || env.bytes().filter(|byte| *byte == 0).count() >= MAX_ENV_FIELDS
        || field.contains('\0')
    {
        return Err(VfsError::InvalidInput);
    }
    env.push_str(field);
    env.push('\0');
    Ok(())
}
