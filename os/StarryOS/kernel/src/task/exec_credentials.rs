//! Fallible preparation of credentials before an exec image is committed.

use alloc::{sync::Arc, vec::Vec};

use axfs_ng_vfs::{Location, MountFlags, NodeType, VfsError, VfsResult};

use super::{Cred, Thread, allocation::try_arc};
use crate::{StarryError, StarryResult, namespace::UserNamespace, sync::RawSpinLock};

/// Immutable caller state captured before the loader can block on file I/O.
pub(crate) struct ExecCredentialContext {
    old: Arc<Cred>,
    user_namespace: Arc<RawSpinLock<UserNamespace>>,
    initial_user_namespace: bool,
    single_threaded: bool,
    no_new_privs: bool,
}

/// An allocated credential image that can be published without further I/O.
pub(crate) struct PreparedExecCredentials {
    cred: Arc<Cred>,
}

impl ExecCredentialContext {
    pub(crate) fn capture(thread: &Thread) -> Self {
        // Count first: if a former sibling replaced namespaces and then
        // exited, the subsequent snapshot must observe that replacement.
        let single_threaded = thread.proc_data.proc.threads().len() == 1;
        let namespaces = thread.proc_data.namespace_snapshot();
        Self {
            old: thread.cred(),
            user_namespace: namespaces.user_ns.clone(),
            initial_user_namespace: namespaces.in_initial_user_ns(),
            single_threaded,
            no_new_privs: thread.no_new_privs(),
        }
    }

    pub(crate) fn old(&self) -> &Cred {
        &self.old
    }

    pub(crate) fn user_namespace(&self) -> &RawSpinLock<UserNamespace> {
        &self.user_namespace
    }

    /// Prepares the final ELF rather than an intermediate shebang script.
    pub(crate) fn prepare(&self, executable: &Location) -> StarryResult<PreparedExecCredentials> {
        let old = self.old();
        let mut new = old.clone();
        let mut changed = new.clear_exec_keep_capabilities();

        // Root compatibility and file-granted transitions have separate rules.
        // This stage only changes a non-root ordinary image's P/E sets. An
        // already unchanged P/E image retains its existing execution behavior.
        if old.uid != 0
            && old.euid != 0
            && (old.cap_permitted != old.cap_ambient || old.cap_effective != old.cap_ambient)
        {
            self.check_ordinary_transition(executable)?;
            if old.cap_ambient & !(old.cap_permitted & old.cap_inheritable) != 0 {
                return Err(StarryError::OperationNotPermitted);
            }
            new.cap_permitted = old.cap_ambient;
            new.cap_effective = old.cap_ambient;
            changed = true;
        }

        let cred = if changed {
            try_arc(new)?
        } else {
            self.old.clone()
        };
        Ok(PreparedExecCredentials { cred })
    }

    fn check_ordinary_transition(&self, executable: &Location) -> StarryResult<()> {
        self.check_scope()?;
        let old = self.old();

        let metadata = executable.metadata()?;
        if metadata.node_type != NodeType::RegularFile {
            return Err(StarryError::PermissionDenied);
        }
        let flags = executable.mountpoint().mount_options().flags;
        let mode = metadata.mode.bits();
        let changes_uid = mode & 0o4000 != 0 && metadata.uid != old.euid;
        let changes_gid = mode & 0o2010 == 0o2010 && metadata.gid != old.egid;
        if !self.no_new_privs
            && !flags.contains(MountFlags::NO_SUID)
            && (changes_uid || changes_gid)
        {
            return Err(StarryError::OperationNotSupported);
        }

        // NO_SUID suppresses file capabilities as well as file identities.
        // NNP alone does not mean an existing file capability can be ignored.
        if !flags.contains(MountFlags::NO_SUID) {
            require_file_capability_absent(executable.get_xattr(b"security.capability"))?;
        }
        Ok(())
    }

    fn check_scope(&self) -> StarryResult<()> {
        let old = self.old();
        // With one thread, no sibling can replace this process's user namespace
        // during loading. Do not pretend that process-wide namespace state is
        // already a Linux per-task credential owner in the other cases.
        if !self.initial_user_namespace
            || !self.single_threaded
            || old.uid != old.euid
            || old.uid != old.suid
            || old.uid != old.fsuid
            || old.gid != old.egid
            || old.gid != old.sgid
            || old.gid != old.fsgid
        {
            return Err(StarryError::OperationNotSupported);
        }

        Ok(())
    }
}

// A namespace that the backend cannot read is not evidence of absence.
fn require_file_capability_absent(attribute: VfsResult<Vec<u8>>) -> StarryResult<()> {
    match attribute {
        Err(VfsError::DataMissing) => Ok(()),
        Ok(_) => Err(StarryError::OperationNotSupported),
        Err(error) => Err(error.into()),
    }
}

impl PreparedExecCredentials {
    pub(crate) fn cred(&self) -> &Cred {
        &self.cred
    }

    pub(crate) fn into_cred(self) -> Arc<Cred> {
        self.cred
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{sync::Arc, vec};

    use axfs_ng_vfs::{
        CreateAttr, CreateSpec, Location, Mountpoint, NodePermission, VfsError, XattrSetMode,
    };

    use super::{ExecCredentialContext, require_file_capability_absent};
    use crate::{StarryError, namespace::ROOT_USER_NS, task::Cred};

    fn ordinary_context() -> ExecCredentialContext {
        let mut old = Cred::root();
        old.uid = 1000;
        old.euid = 1000;
        old.suid = 1000;
        old.fsuid = 1000;
        old.gid = 1000;
        old.egid = 1000;
        old.sgid = 1000;
        old.fsgid = 1000;
        ExecCredentialContext {
            old: Arc::new(old),
            user_namespace: ROOT_USER_NS.clone(),
            initial_user_namespace: true,
            single_threaded: true,
            no_new_privs: false,
        }
    }

    #[test]
    fn ordinary_transition_requires_a_stable_initial_identity() {
        assert!(ordinary_context().check_scope().is_ok());
        let unsupported: [fn(&mut ExecCredentialContext); 4] = [
            |context| context.single_threaded = false,
            |context| context.initial_user_namespace = false,
            |context| Arc::make_mut(&mut context.old).suid = 1001,
            |context| Arc::make_mut(&mut context.old).fsgid = 1001,
        ];
        for change in unsupported {
            let mut context = ordinary_context();
            change(&mut context);
            assert!(matches!(
                context.check_scope(),
                Err(StarryError::OperationNotSupported)
            ));
        }
    }

    #[test]
    fn ordinary_exec_requires_proven_absence_of_file_capabilities() {
        let filesystem = axfs_backends::memory::ramfs();
        let root = Location::new(Mountpoint::new_root(&filesystem), filesystem.root_dir());
        let executable = root
            .create(
                "ordinary",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
            )
            .unwrap();
        let mut context = ordinary_context();
        let old = Arc::make_mut(&mut context.old);
        old.cap_ambient = 1 << 10;
        old.cap_inheritable = old.cap_ambient;
        old.cap_permitted = old.cap_ambient | (1 << 8);
        old.cap_effective = 0;
        let prepared = context.prepare(&executable).unwrap().into_cred();
        assert_eq!(prepared.cap_permitted, context.old.cap_ambient);
        assert_eq!(prepared.cap_effective, context.old.cap_ambient);
        assert_eq!(prepared.cap_bounding, context.old.cap_bounding);
        assert_eq!(context.old.cap_effective, 0);

        executable
            .set_xattr(b"security.capability", &[0; 20], XattrSetMode::Upsert)
            .unwrap();
        assert!(matches!(
            context.prepare(&executable),
            Err(StarryError::OperationNotSupported)
        ));

        for error in [VfsError::OperationNotSupported, VfsError::Io] {
            assert!(matches!(
                require_file_capability_absent(Err(error)),
                Err(StarryError::Vfs(actual)) if actual == error
            ));
        }
        assert!(matches!(
            require_file_capability_absent(Ok(vec![0; 20])),
            Err(StarryError::OperationNotSupported)
        ));
    }
}
