//! Translate retained VFS slots to owned native operations. Neither backend
//! completion nor directory iteration borrows the caller's namespace guard.

use alloc::boxed::Box;

use ::kext4::{Operation, Output};
use axfs_ng_vfs::{
    CanonicalSlot, CreateAttr, CreateSpec, DirEntry, DirEntrySink, DirNodeOps, DirectoryCursor,
    FilesystemOps, InstallEffect, NameKey, NamespaceAccess, NamespaceDirMutOps, NamespaceFuture,
    NamespaceOutcome, NamespaceWrite, NodeType, Reference, RemoveEffect, RenameEffect,
    RenameOptions, SlotAfter, VfsError, VfsFuture, VfsResult, WeakDirEntry,
};

use super::{Inode, wait};

fn emit(entries: &[(::kext4::DirEntry, u64)], sink: &mut dyn DirEntrySink) -> usize {
    let mut count = 0;
    for (record, next) in entries {
        let kind = match record.file_type {
            1 => NodeType::RegularFile,
            2 => NodeType::Directory,
            3 => NodeType::CharacterDevice,
            4 => NodeType::BlockDevice,
            5 => NodeType::Fifo,
            6 => NodeType::Socket,
            7 => NodeType::Symlink,
            _ => NodeType::Unknown,
        };
        if !sink.accept(
            &record.name,
            u64::from(record.ino),
            kind,
            DirectoryCursor::new(*next),
        ) {
            break;
        }
        count += 1;
    }
    count
}

impl DirNodeOps for Inode {
    fn supports_async_namespace(&self) -> bool {
        true
    }

    fn namespace_mut_ops(&self) -> VfsResult<&dyn NamespaceDirMutOps> {
        Ok(self)
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        access.check_domain(self.fs().domain())?;
        self.child(key, self.fs().run(self.lookup_operation(key))?)
    }

    fn lookup_async<'a>(&'a self, key: &'a NameKey) -> VfsFuture<'a, DirEntry> {
        Box::pin(async move {
            let output = self.fs().run_async(self.lookup_operation(key)).await?;
            self.child(key, output)
        })
    }

    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        wait(self.read_page(cursor, sink))
    }

    fn read_dir_async<'a>(
        &'a self,
        cursor: DirectoryCursor,
        sink: &'a mut dyn DirEntrySink,
    ) -> VfsFuture<'a, usize> {
        Box::pin(self.read_page(cursor, sink))
    }

    fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        Ok(DirectoryCursor::new(self.identity.stat_sync()?.size))
    }
}

impl Inode {
    async fn read_page(
        &self,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        let mut offset = cursor.offset();
        loop {
            let (page, first) = self.identity.directory_page(offset).await?;
            let entries = &page.entries[first..];
            if !entries.is_empty() || page.next >= page.end {
                return Ok(emit(entries, sink));
            }
            offset = page.next;
        }
    }

    fn lookup_operation(&self, key: &NameKey) -> Operation {
        Operation::Lookup {
            parent: self.number(),
            name: key.as_str().as_bytes().to_vec(),
        }
    }

    fn child(&self, key: &NameKey, output: Output) -> VfsResult<DirEntry> {
        let parent = self
            .this
            .as_ref()
            .and_then(WeakDirEntry::upgrade)
            .ok_or(VfsError::BadState)?;
        let Output::Metadata(metadata) = output else {
            return Err(VfsError::Io);
        };
        self.fs().entry(parent, key.as_str(), metadata)
    }

    fn create_operation(
        &self,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<Operation> {
        let parent = self.number();
        let name = slot.key().as_str().as_bytes().to_vec();
        let mode = attr.permission.bits();
        let (uid, gid) = (attr.uid, attr.gid);
        Ok(match spec {
            CreateSpec::Regular => Operation::Create {
                parent,
                name,
                mode,
                uid,
                gid,
            },
            CreateSpec::Directory => Operation::Mkdir {
                parent,
                name,
                mode,
                uid,
                gid,
            },
            CreateSpec::Symlink { target } => Operation::Symlink {
                parent,
                name,
                target: target.as_bytes().to_vec(),
                uid,
                gid,
            },
            special => Operation::Mknod {
                parent,
                name,
                uid,
                gid,
                mode: mode | ((special.node_type() as u16) << 12),
                device: u32::try_from(special.device().unwrap_or_default().0)
                    .map_err(|_| VfsError::InvalidInput)?,
            },
        })
    }

    fn link_operation(
        &self,
        slot: &CanonicalSlot<'_>,
        source: &DirEntry,
    ) -> VfsResult<(Operation, DirEntry)> {
        let reference = Reference::new(Some(slot.parent().clone()), slot.key().as_str().into());
        let entry = match source.node_type() {
            NodeType::RegularFile => DirEntry::new_file(source.as_file()?.clone(), reference),
            NodeType::Symlink => DirEntry::new_symlink(source.as_symlink()?.clone(), reference),
            _ => return Err(VfsError::OperationNotSupported),
        };
        let ino = source.downcast::<Self>()?.number();
        let op = Operation::Link {
            parent: self.number(),
            name: slot.key().as_str().as_bytes().to_vec(),
            ino,
        };
        Ok((op, entry))
    }

    fn unlink_operation(&self, slot: &CanonicalSlot<'_>) -> VfsResult<Operation> {
        let entry = slot.entry().ok_or(VfsError::NotFound)?;
        Ok(Operation::Unlink {
            parent: self.number(),
            name: slot.key().as_str().as_bytes().to_vec(),
            directory: entry.is_dir(),
        })
    }

    fn rename_operation(
        &self,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: RenameOptions,
    ) -> VfsResult<Operation> {
        if options.no_replace() && target.entry().is_some() {
            return Err(VfsError::AlreadyExists);
        }
        Ok(Operation::RenameWithFlags {
            no_replace: options.no_replace(),
            exchange: options.exchange(),
            whiteout: options.whiteout(),
            parent: self.number(),
            name: source.key().as_str().as_bytes().to_vec(),
            new_parent: target.parent().downcast::<Self>()?.number(),
            new_name: target.key().as_str().as_bytes().to_vec(),
        })
    }

    fn installed(
        &self,
        slot: &CanonicalSlot<'_>,
        result: VfsResult<Output>,
    ) -> NamespaceOutcome<InstallEffect> {
        match result {
            Ok(output) => match self.child(slot.key(), output) {
                Ok(entry) => NamespaceOutcome::committed(InstallEffect::Installed(entry)),
                Err(error) => NamespaceOutcome::rejected(InstallEffect::Indeterminate, error),
            },
            Err(error) => installation_error(error),
        }
    }

    fn unlinked(&self, result: VfsResult<Output>) -> NamespaceOutcome<RemoveEffect> {
        match result {
            Ok(Output::Done) => NamespaceOutcome::committed(RemoveEffect::Removed),
            Ok(_) | Err(VfsError::Io) => {
                NamespaceOutcome::rejected(RemoveEffect::Indeterminate, VfsError::Io)
            }
            Err(error) => NamespaceOutcome::rejected(RemoveEffect::Unchanged, error),
        }
    }

    async fn mutate(&self, op: Operation, slot: &CanonicalSlot<'_>) -> VfsResult<Output> {
        let peer = match &op {
            Operation::RenameWithFlags { new_parent, .. } if *new_parent != self.number() => {
                Some(self.fs().retain(*new_parent))
            }
            _ => None,
        };
        let affected = match &op {
            Operation::Link { ino, .. } => Some(self.fs().retain(*ino)),
            Operation::Unlink { .. }
            | Operation::RenameWithFlags {
                exchange: false, ..
            } => slot
                .entry()
                .map(|entry| self.fs().retain(entry.inode() as u32)),
            _ => None,
        };
        self.fs()
            .engine
            .namespace(op, self.identity.clone(), peer, affected)
            .await
    }

    async fn move_entry(
        &self,
        op: Operation,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
    ) -> VfsResult<Output> {
        // Rename changes ctime on the moved inode. Drain any earlier
        // logical write before either name can change. Exchange also
        // changes the moved peer without unlinking it.
        if let Some(entry) = source.entry() {
            self.fs().retain(entry.inode() as u32).flush_times().await?;
        }
        if matches!(op, Operation::RenameWithFlags { exchange: true, .. })
            && let Some(entry) = target.entry()
        {
            self.fs().retain(entry.inode() as u32).flush_times().await?;
        }
        self.mutate(op, target).await
    }

    fn renamed(
        &self,
        source: &CanonicalSlot<'_>,
        options: RenameOptions,
        target: &CanonicalSlot<'_>,
        result: VfsResult<Output>,
    ) -> NamespaceOutcome<RenameEffect> {
        match result {
            Ok(output @ Output::Metadata(_)) if options.whiteout() => {
                match self.child(source.key(), output) {
                    Ok(entry) => NamespaceOutcome::committed(RenameEffect {
                        source: SlotAfter::New(entry),
                        target: SlotAfter::Source,
                    }),
                    Err(error) => NamespaceOutcome::rejected(
                        RenameEffect {
                            source: SlotAfter::Indeterminate,
                            target: SlotAfter::Source,
                        },
                        error,
                    ),
                }
            }
            Ok(Output::Done) => NamespaceOutcome::committed(RenameEffect {
                source: if options.exchange() {
                    SlotAfter::Target
                } else {
                    SlotAfter::Absent
                },
                target: SlotAfter::Source,
            }),
            Ok(_) | Err(VfsError::Io) => NamespaceOutcome::rejected(
                RenameEffect {
                    source: SlotAfter::Indeterminate,
                    target: SlotAfter::Indeterminate,
                },
                VfsError::Io,
            ),
            Err(error) => NamespaceOutcome::rejected(
                RenameEffect {
                    source: SlotAfter::Source,
                    target: if target.entry().is_some() {
                        SlotAfter::Target
                    } else {
                        SlotAfter::Absent
                    },
                },
                error,
            ),
        }
    }
}

fn installation_error(error: VfsError) -> NamespaceOutcome<InstallEffect> {
    let effect = if error == VfsError::Io {
        InstallEffect::Indeterminate
    } else {
        InstallEffect::Unchanged
    };
    NamespaceOutcome::rejected(effect, error)
}

fn linked(result: VfsResult<(Output, DirEntry)>) -> NamespaceOutcome<InstallEffect> {
    match result {
        Ok((Output::Done, entry)) => NamespaceOutcome::committed(InstallEffect::Installed(entry)),
        Ok(_) => installation_error(VfsError::Io),
        Err(error) => installation_error(error),
    }
}

impl NamespaceDirMutOps for Inode {
    fn create_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> NamespaceOutcome<InstallEffect> {
        let result = txn
            .access()
            .check_domain(self.fs().domain())
            .and_then(|()| self.create_operation(slot, spec, attr))
            .and_then(|op| wait(self.mutate(op, slot)));
        self.installed(slot, result)
    }

    fn create_async<'a>(
        &'a self,
        slot: &'a CanonicalSlot<'a>,
        spec: CreateSpec<'a>,
        attr: CreateAttr,
    ) -> NamespaceFuture<'a, InstallEffect> {
        Box::pin(async move {
            let result = match self.create_operation(slot, spec, attr) {
                Ok(op) => self.mutate(op, slot).await,
                Err(error) => Err(error),
            };
            self.installed(slot, result)
        })
    }

    fn link_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
        source: &DirEntry,
    ) -> NamespaceOutcome<InstallEffect> {
        linked(
            txn.access()
                .check_domain(self.fs().domain())
                .and_then(|()| self.link_operation(slot, source))
                .and_then(|(op, entry)| Ok((wait(self.mutate(op, slot))?, entry))),
        )
    }

    fn link_async<'a>(
        &'a self,
        slot: &'a CanonicalSlot<'a>,
        source: &'a DirEntry,
    ) -> NamespaceFuture<'a, InstallEffect> {
        Box::pin(async move {
            linked(match self.link_operation(slot, source) {
                Ok((op, entry)) => self.mutate(op, slot).await.map(|output| (output, entry)),
                Err(error) => Err(error),
            })
        })
    }

    fn unlink_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        slot: &CanonicalSlot<'_>,
    ) -> NamespaceOutcome<RemoveEffect> {
        let result = txn
            .access()
            .check_domain(self.fs().domain())
            .and_then(|()| self.unlink_operation(slot))
            .and_then(|op| wait(self.mutate(op, slot)));
        self.unlinked(result)
    }

    fn unlink_async<'a>(
        &'a self,
        slot: &'a CanonicalSlot<'a>,
    ) -> NamespaceFuture<'a, RemoveEffect> {
        Box::pin(async move {
            let result = match self.unlink_operation(slot) {
                Ok(op) => self.mutate(op, slot).await,
                Err(error) => Err(error),
            };
            self.unlinked(result)
        })
    }

    fn rename_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        source: &CanonicalSlot<'_>,
        target: &CanonicalSlot<'_>,
        options: RenameOptions,
    ) -> NamespaceOutcome<RenameEffect> {
        let result = txn
            .access()
            .check_domain(self.fs().domain())
            .and_then(|()| self.rename_operation(source, target, options))
            .and_then(|op| wait(self.move_entry(op, source, target)));
        self.renamed(source, options, target, result)
    }

    fn rename_async<'a>(
        &'a self,
        source: &'a CanonicalSlot<'a>,
        target: &'a CanonicalSlot<'a>,
        options: RenameOptions,
    ) -> NamespaceFuture<'a, RenameEffect> {
        Box::pin(async move {
            let result = match self.rename_operation(source, target, options) {
                Ok(op) => self.move_entry(op, source, target).await,
                Err(error) => Err(error),
            };
            self.renamed(source, options, target, result)
        })
    }
}
