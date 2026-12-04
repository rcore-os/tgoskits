//! Per-open user namespace map targets and their immutable authorization context.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::fmt::Write;

use axfs_ng_vfs::{
    MetadataUpdate, NodeFlags, NodeOps, NodePermission, OpenAccess, VfsError, VfsResult,
};
use linux_raw_sys::general::{CAP_SETFCAP, CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN};

use super::require_proc_task;
use crate::{
    namespace::{IdMapExtent, UserIdMap, UserNamespace, UserNamespaceRef},
    pseudofs::{DirectRwFsFileOps, NodeOpsMux, SimpleFs, SpecialFsFile},
    task::{Cred, UserTaskRef, WeakUserTaskRef, current_user_task},
};

#[derive(Clone, Copy)]
pub(super) enum IdMapKind {
    Uid,
    Gid,
    Setgroups,
}

impl IdMapKind {
    fn snapshot(self, namespace: &UserNamespace) -> UserIdMap {
        match self {
            Self::Uid => namespace.uid_map_snapshot(),
            Self::Gid => namespace.gid_map_snapshot(),
            Self::Setgroups => unreachable!("setgroups has no ID map"),
        }
    }

    fn is_set(self, namespace: &UserNamespace) -> bool {
        match self {
            Self::Uid => namespace.uid_map_is_set(),
            Self::Gid => namespace.gid_map_is_set(),
            Self::Setgroups => unreachable!("setgroups has no ID map"),
        }
    }

    fn capability(self) -> u32 {
        match self {
            Self::Uid => CAP_SETUID,
            Self::Gid => CAP_SETGID,
            Self::Setgroups => unreachable!("policy is authorized at open"),
        }
    }
}

struct IdMapOpen {
    target: UserNamespaceRef,
    opener: Arc<Cred>,
}

struct IdMapFile {
    task: WeakUserTaskRef,
    kind: IdMapKind,
    opened: Option<IdMapOpen>,
}

impl IdMapFile {
    fn read_map(&self, opened: &IdMapOpen) -> Vec<u8> {
        let (map, observer) = {
            let target = opened.target.lock_irqsave();
            let observer = if Arc::ptr_eq(&opened.target, opened.opener.user_namespace()) {
                target
                    .parent()
                    .unwrap_or_else(|| opened.opener.user_namespace().clone())
            } else {
                opened.opener.user_namespace().clone()
            };
            (self.kind.snapshot(&target), observer)
        };
        let observer = self.kind.snapshot(&observer.lock_irqsave());
        let mut output = String::new();
        for extent in map.projected_extents(&observer) {
            writeln!(
                output,
                "{:10} {:10} {:10}",
                extent.inside, extent.outside, extent.count
            )
            .expect("writing a String cannot fail");
        }
        output.into_bytes()
    }

    fn may_install(
        &self,
        opened: &IdMapOpen,
        parent: &UserNamespaceRef,
        parent_map: &UserIdMap,
        extents: &[IdMapExtent],
    ) -> bool {
        let (owner, parent_could_setfcap, setgroups_allowed) = {
            let target = opened.target.lock_irqsave();
            (
                target.owner_uid(),
                target.parent_could_setfcap(),
                target.setgroups_policy_allows(),
            )
        };
        let opener = &opened.opener;
        // Linux verify_root_map precedes the unprivileged own-ID exception.
        if matches!(self.kind, IdMapKind::Uid) && extents.iter().any(|extent| extent.outside == 0) {
            if Arc::ptr_eq(opener.user_namespace(), &opened.target) {
                if !parent_could_setfcap {
                    return false;
                }
            } else if !opener.has_cap_in(parent, CAP_SETFCAP) {
                return false;
            }
        }
        if extents.len() == 1 && extents[0].count == 1 && owner == opener.euid {
            let own = match self.kind {
                IdMapKind::Uid => Some(opener.euid),
                IdMapKind::Gid if !setgroups_allowed => Some(opener.egid),
                _ => None,
            };
            if own.is_some() && parent_map.to_kernel(extents[0].outside) == own {
                return true;
            }
        }
        let current = current_user_task().as_thread().cred();
        current.has_cap_in(parent, self.kind.capability())
            && opener.has_cap_in(parent, self.kind.capability())
    }
}

impl DirectRwFsFileOps for IdMapFile {
    fn flags(&self) -> NodeFlags {
        // Each proc write is one transaction, including writes larger than an I/O chunk.
        NodeFlags::NON_CACHEABLE | NodeFlags::PACKET
    }

    fn open(&self, access: OpenAccess) -> VfsResult<Option<Self>> {
        let target = require_proc_task(&self.task)?
            .as_thread()
            .cred()
            .user_namespace()
            .clone();
        let opener = current_user_task().as_thread().cred();
        if matches!(self.kind, IdMapKind::Setgroups)
            && access.contains(OpenAccess::WRITE)
            && !opener.has_cap_in(&target, CAP_SYS_ADMIN)
        {
            return Err(VfsError::PermissionDenied);
        }
        Ok(Some(Self {
            task: self.task,
            kind: self.kind,
            opened: Some(IdMapOpen { target, opener }),
        }))
    }

    fn read_at(&self, buffer: &mut [u8], offset: u64) -> VfsResult<usize> {
        let opened = self.opened.as_ref().ok_or(VfsError::BadFileDescriptor)?;
        let content = if matches!(self.kind, IdMapKind::Setgroups) {
            if opened.target.lock_irqsave().setgroups_policy_allows() {
                b"allow\n".to_vec()
            } else {
                b"deny\n".to_vec()
            }
        } else {
            self.read_map(opened)
        };
        if offset >= content.len() as u64 {
            return Ok(0);
        }
        let content = &content[offset as usize..];
        let count = buffer.len().min(content.len());
        buffer[..count].copy_from_slice(&content[..count]);
        Ok(count)
    }

    fn write_at(&self, input: &[u8], offset: u64) -> VfsResult<usize> {
        let opened = self.opened.as_ref().ok_or(VfsError::BadFileDescriptor)?;
        if matches!(self.kind, IdMapKind::Setgroups) {
            if offset != 0 || input.len() >= 8 {
                return Err(VfsError::InvalidInput);
            }
            let mut policy = c_string(input);
            while policy.last().is_some_and(|byte| ascii_space(*byte)) {
                policy = &policy[..policy.len() - 1];
            }
            let allow = match policy {
                b"allow" => true,
                b"deny" => false,
                _ => return Err(VfsError::InvalidInput),
            };
            opened
                .target
                .lock_irqsave()
                .configure_setgroups(allow)
                .map_err(VfsError::from)?;
            return Ok(input.len());
        }
        // The proc wrappers reject a root target and unrelated opener before map_write.
        let parent = opened
            .target
            .lock_irqsave()
            .parent()
            .ok_or(VfsError::OperationNotPermitted)?;
        if !Arc::ptr_eq(opened.opener.user_namespace(), &opened.target)
            && !Arc::ptr_eq(opened.opener.user_namespace(), &parent)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        if offset != 0 || input.len() >= 4096 {
            return Err(VfsError::InvalidInput);
        }
        let already_set = { self.kind.is_set(&opened.target.lock_irqsave()) };
        if already_set || !opened.opener.has_cap_in(&opened.target, CAP_SYS_ADMIN) {
            return Err(VfsError::OperationNotPermitted);
        }
        let extents = parse_id_map(input)?;
        let parent_map = self.kind.snapshot(&parent.lock_irqsave());
        if !self.may_install(opened, &parent, &parent_map, &extents) {
            return Err(VfsError::OperationNotPermitted);
        }
        let mut prepared = Some(UserIdMap::prepare(&extents, &parent_map).map_err(VfsError::from)?);
        let result = {
            let mut namespace = opened.target.lock_irqsave();
            match self.kind {
                IdMapKind::Uid => namespace.install_uid_map(&mut prepared),
                IdMapKind::Gid => namespace.install_gid_map(&mut prepared),
                IdMapKind::Setgroups => unreachable!("policy writes return above"),
            }
        };
        // A concurrent losing writer retires its allocation after dropping the lock.
        result.map_err(VfsError::from)?;
        Ok(input.len())
    }
}

fn c_string(input: &[u8]) -> &[u8] {
    input.split(|byte| *byte == 0).next().unwrap_or_default()
}

fn ascii_space(byte: u8) -> bool {
    byte == b' ' || (b'\t'..=b'\r').contains(&byte)
}

fn skip_spaces(input: &mut &[u8]) {
    while input.first().is_some_and(|byte| ascii_space(*byte)) {
        *input = &input[1..];
    }
}

fn decimal(input: &mut &[u8]) -> u32 {
    let mut value = 0u64;
    while let Some(digit) = input.first().filter(|byte| byte.is_ascii_digit()) {
        // Linux simple_strtoul consumes all digits, then stores into a u32 extent.
        value = value.wrapping_mul(10).wrapping_add((*digit - b'0') as u64);
        *input = &input[1..];
    }
    value as u32
}

fn parse_id_map(input: &[u8]) -> VfsResult<Vec<IdMapExtent>> {
    let input = c_string(input);
    let input = input.strip_suffix(b"\n").unwrap_or(input);
    let mut extents = Vec::new();
    for mut line in input.split(|byte| *byte == b'\n') {
        skip_spaces(&mut line);
        let inside = decimal(&mut line);
        if !line.first().is_some_and(|byte| ascii_space(*byte)) {
            return Err(VfsError::InvalidInput);
        }
        skip_spaces(&mut line);
        let outside = decimal(&mut line);
        if !line.first().is_some_and(|byte| ascii_space(*byte)) {
            return Err(VfsError::InvalidInput);
        }
        skip_spaces(&mut line);
        let count = decimal(&mut line);
        skip_spaces(&mut line);
        if !line.is_empty() {
            return Err(VfsError::InvalidInput);
        }
        extents.push(IdMapExtent {
            inside,
            outside,
            count,
        });
    }
    IdMapExtent::validate(&extents).map_err(VfsError::from)?;
    Ok(extents)
}

pub(super) fn id_map_node(
    fs: Arc<SimpleFs>,
    task: &UserTaskRef,
    kind: IdMapKind,
) -> VfsResult<NodeOpsMux> {
    let credentials = task.as_thread().cred();
    let file = SpecialFsFile::new_regular_with_perm(
        fs,
        IdMapFile {
            task: task.downgrade(),
            kind,
            opened: None,
        },
        NodePermission::from_bits_truncate(0o644),
    );
    file.update_metadata(MetadataUpdate {
        owner: Some((credentials.euid, credentials.egid)),
        ..Default::default()
    })?;
    Ok(file.into())
}
