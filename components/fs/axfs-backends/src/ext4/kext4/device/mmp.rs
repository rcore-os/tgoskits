//! Verify ownership before replay, keep it through the last checkpoint, and
//! never clear a record after another machine has changed it.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{sync::atomic::Ordering, time::Duration};

use ::kext4::{
    Error, Filesystem, MountPlan,
    disk::mmp::{Config, Lease},
    io::IoOperation,
};
use ax_block::os::{BlockNotification, BlockThread, runtime_ops, sync::Mutex, time};
use ax_fs_ng::block_error_to_vfs_error;
use axfs_ng_vfs::{VfsError, VfsResult};

use super::{
    super::{vfs_error, wait},
    Volume, Worker,
};

pub(super) struct Guard {
    lease: Arc<Mutex<Arc<Lease>>>,
    stop: Arc<dyn BlockNotification>,
    thread: Box<dyn BlockThread>,
}

impl Volume {
    /// Recovery and offline growth can re-open the same volume repeatedly.
    /// Only the first open may claim the record.
    pub(in super::super) async fn open(self: &Arc<Self>, readonly: bool) -> VfsResult<Filesystem> {
        let plan = self.plan(readonly).await?;
        let existing = self
            .mmp
            .lock()
            .as_ref()
            .map(|guard| guard.lease.lock().clone());
        if let Some(lease) = existing {
            self.check_lease()?;
            return plan.open(Some(&lease)).map_err(vfs_error);
        }
        let Some(config) = plan.required_lease() else {
            return plan.open(None).map_err(vfs_error);
        };
        if !self.flush_supported || !time::has_time_provider() {
            return Err(VfsError::OperationNotSupported);
        }
        let mut random = [0; 4];
        ax_fs_ng::os::fill_entropy(&mut random)?;
        let lease = self.claim(config, u32::from_le_bytes(random)).await?;
        // A previously active host may have completed a transaction during
        // the observation interval. Never replay the pre-claim snapshot.
        let fresh = self.plan(readonly).await?;
        self.check_lease()?;
        let fs = fresh.open(Some(&lease)).map_err(vfs_error)?;
        let guard = Guard::start(self, lease)?;
        *self.mmp.lock() = Some(guard);
        Ok(fs)
    }

    async fn plan(&self, readonly: bool) -> VfsResult<MountPlan> {
        MountPlan::decode(&self.superblock().await?, self.bytes, self.sector, readonly)
            .map_err(vfs_error)
    }

    async fn claim(&self, config: Config, random: u32) -> VfsResult<Lease> {
        let mut bytes = self.read_record(config).await?;
        let probe = config.probe(&bytes).map_err(record_error)?;
        if probe.delay() != 0 {
            delay(probe.delay()).await?;
            bytes = self.read_record(config).await?;
        }
        let claim = probe
            .claim(&mut bytes, random, time::wall_time().as_secs())
            .map_err(record_error)?;
        self.persist_record(config, bytes).await?;
        if claim.delay() != 0 {
            delay(claim.delay()).await?;
        }
        let expires = config.deadline_secs(time::monotonic_time().as_secs());
        let lease = claim
            .confirm(&self.read_record(config).await?)
            .map_err(record_error)?;
        self.deadline.store(expires, Ordering::Release);
        self.check_lease()?;
        Ok(lease)
    }

    pub(in super::super) fn check_lease(&self) -> VfsResult<()> {
        let deadline = self.deadline.load(Ordering::Acquire);
        if deadline != u64::MAX && time::monotonic_time().as_secs() >= deadline {
            return Err(VfsError::Io);
        }
        Ok(())
    }

    pub(in super::super) fn release_mmp(&self) -> VfsResult<()> {
        let Some(guard) = self.mmp.lock().take() else {
            return Ok(());
        };
        guard.stop.notify();
        guard.thread.join();
        self.check_lease()?;
        let lease = guard.lease.lock().clone();
        wait(async {
            let config = lease.config();
            let mut bytes = self.read_record(config).await?;
            lease
                .release(&mut bytes, time::wall_time().as_secs())
                .map_err(record_error)?;
            self.check_lease()?;
            self.persist_record(config, bytes).await?;
            self.check_lease()
        })
    }

    async fn renew(&self, lease: &Lease) -> VfsResult<Lease> {
        self.check_lease()?;
        let config = lease.config();
        let mut bytes = self.read_record(config).await?;
        let next = lease
            .refresh(&mut bytes, time::wall_time().as_secs())
            .map_err(record_error)?;
        self.check_lease()?;
        let expires = config.deadline_secs(time::monotonic_time().as_secs());
        self.persist_record(config, bytes).await?;
        self.check_lease()?;
        self.deadline.store(expires, Ordering::Release);
        Ok(next)
    }

    async fn read_record(&self, config: Config) -> VfsResult<Vec<u8>> {
        self.raw_transfer(
            config.size(),
            IoOperation::Read {
                block: config.block(),
                bytes: config.size(),
            },
        )
        .await
    }

    async fn persist_record(&self, config: Config, data: Vec<u8>) -> VfsResult<()> {
        self.raw_transfer(
            config.size(),
            IoOperation::Write {
                block: config.block(),
                data,
            },
        )
        .await?;
        self.raw_transfer(config.size(), IoOperation::Flush)
            .await
            .map(|_| ())
    }
}

impl Guard {
    fn start(volume: &Arc<Volume>, lease: Lease) -> VfsResult<Self> {
        let runtime = runtime_ops().map_err(block_error_to_vfs_error)?;
        let config = lease.config();
        let interval = Duration::from_secs(config.renew_after_secs());
        volume.check_lease()?;
        let weak = Arc::downgrade(volume);
        let lease = Arc::new(Mutex::new_initialized(Arc::new(lease)));
        let current = lease.clone();
        let stop = runtime.notification();
        let signal = stop.clone();
        let thread = runtime
            .spawn_pinned(
                "ext4-mmp".into(),
                runtime.current_cpu(),
                Box::new(move || {
                    while signal.wait_timeout(interval) {
                        let Some(volume) = weak.upgrade() else { break };
                        let old = current.lock().clone();
                        match wait(volume.renew(&old)) {
                            Ok(next) => *current.lock() = Arc::new(next),
                            Err(error) => {
                                volume.deadline.store(0, Ordering::Release);
                                log::error!("kext4 lost multi-mount protection: {error}");
                                break;
                            }
                        }
                    }
                }),
            )
            .map_err(block_error_to_vfs_error)?;
        Ok(Self {
            lease,
            stop,
            thread,
        })
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.stop.notify();
    }
}

async fn delay(seconds: u64) -> VfsResult<()> {
    let signal = runtime_ops()
        .map_err(block_error_to_vfs_error)?
        .notification();
    Worker::start("ext4-probe")?
        .call(move || {
            if signal.wait_timeout(Duration::from_secs(seconds)) {
                Ok(())
            } else {
                Err(VfsError::Interrupted)
            }
        })
        .await
}

fn record_error(error: Error) -> VfsError {
    if error == Error::Busy {
        VfsError::ResourceBusy
    } else {
        vfs_error(error)
    }
}
