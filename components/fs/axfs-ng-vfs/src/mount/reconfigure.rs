use super::*;

// Serialize backend changes with the admission of namespace writers without
// holding a spinlock or the topology lock over backend I/O.
struct Reconfiguration<'a>(&'a FilesystemMountState);

impl Drop for Reconfiguration<'_> {
    fn drop(&mut self) {
        self.0.write_policy.lock().reconfiguring = false;
    }
}

impl MountNamespace {
    /// Reconfigures one admitted mount and its shared filesystem instance.
    ///
    /// `configure` runs without topology held and returns the instance's new
    /// read-only state. On error, it must leave the backend unchanged. Instance
    /// reconfiguration is serialized across every alias. Concurrent detachment
    /// is allowed: the admitted mount remains live and receives the successful
    /// update, just as a retained Linux mount path does.
    pub fn reconfigure_mount(
        &self,
        mountpoint: &Arc<Mountpoint>,
        options: MountOptions,
        configure: impl FnOnce() -> VfsResult<bool>,
    ) -> VfsResult<()> {
        let root = self.root_mount();
        root.check_domain(mountpoint)?;
        let configuration = mountpoint.filesystem_state.lock_reconfiguration();
        {
            let _topology = root.domain().topology.lock();
            if !self.contains_mountpoint_locked(mountpoint) {
                return Err(VfsError::InvalidInput);
            }
            mountpoint.check_mount_options_locked(options)?;
        }

        let reservation = {
            let mut policy = mountpoint.filesystem_state.write_policy.lock();
            if policy.namespace_writers != 0 {
                return Err(VfsError::ResourceBusy);
            }
            policy.reconfiguring = true;
            Reconfiguration(&mountpoint.filesystem_state)
        };
        let readonly = configure()?;

        let mut topology = TopologyUpdate::publication(root.domain());
        // Attribute locks are immutable after publication. Only fresh clones
        // and never-attached anonymous roots acquire new attribute locks.
        // Membership may change during I/O, so it is intentionally not tested
        // again after a successful backend operation.
        mountpoint.publish_options(
            &mut mountpoint.filesystem_state.write_policy.lock(),
            options,
            Some(readonly),
        )?;
        topology.changed_at(mountpoint);
        // Observer callbacks run when topology drops; do not invoke them while
        // holding the per-instance reconfiguration mutex.
        drop(reservation);
        drop(configuration);
        drop(topology);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{DirSchema, SimpleDir, SimpleFs};

    #[test]
    fn reconfiguration_commits_to_retained_mount_after_detach() {
        let domain = VfsDomain::new();
        let outer = SimpleFs::new_with(&domain, "outer".into(), 0, |fs| {
            let mut schema = DirSchema::new();
            for name in ["target", "alias"] {
                schema.add(
                    name,
                    SimpleDir::new_maker(fs.clone(), Arc::new(DirSchema::new())),
                );
            }
            SimpleDir::new_maker(fs, Arc::new(schema))
        });
        let inner = SimpleFs::new_with(&domain, "inner".into(), 0, |fs| {
            SimpleDir::new_maker(fs, Arc::new(DirSchema::new()))
        });
        let root = Mountpoint::new_root(&outer);
        let namespace = MountNamespace::from_location(&root.root_location());
        let mount_at = |name| {
            let entry = root.root.as_dir().unwrap().lookup(name).unwrap();
            Location::new(root.clone(), entry).mount(&inner).unwrap()
        };
        let target = mount_at("target");
        let alias = mount_at("alias");
        let options = MountOptions {
            flags: MountFlags::NO_DEV,
            ..Default::default()
        };
        assert_eq!(target.device(), alias.device());
        let writer = alias.reserve_namespace_write().unwrap();
        assert_eq!(
            namespace
                .reconfigure_mount(&target, options, || panic!("backend entered with a writer")),
            Err(VfsError::ResourceBusy)
        );
        drop(writer);
        namespace
            .reconfigure_mount(&target, options, || {
                assert!(matches!(
                    alias.reserve_namespace_write(),
                    Err(VfsError::ResourceBusy)
                ));
                // Model the actual legal interleaving at the callback boundary.
                // This also proves backend work does not hold the topology lock.
                target.detach_in(&namespace)?;
                Ok(true)
            })
            .unwrap();

        assert!(!namespace.contains_mountpoint(&target));
        assert_eq!(target.mount_options(), options);
        assert!(target.is_filesystem_readonly());
        assert!(alias.is_filesystem_readonly());

        let alias_options = alias.mount_options();
        assert_eq!(
            namespace.reconfigure_mount(&alias, options, || Err(VfsError::Io)),
            Err(VfsError::Io)
        );
        assert_eq!(alias.mount_options(), alias_options);
        assert!(alias.is_filesystem_readonly());
    }
}
