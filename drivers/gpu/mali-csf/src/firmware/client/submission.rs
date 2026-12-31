//! Synchronous application queues. The root is replaced only when the
//! previous CALL has retired. A failed transition leaves every pin in Space.

use alloc::{sync::Arc, vec::Vec};

use super::{
    BootError, ClientRegion, DeviceDma, Gpu, Interface, Renderer, Space, TilerHeap,
    memory::ClientMap,
};

/// Exclusive ownership of the firmware queue. Dropping the last owner
/// requires a fresh CSG start before another context can submit.
pub struct ClientQueue {
    index: usize,
    owner: Arc<()>,
    cache: Option<ClientMap>,
}

/// A single CALL and the complete address space visible to that call.
pub struct ClientJob {
    /// GPU VA of the first command (64-byte aligned).
    pub address: u64,
    /// Command stream size in bytes, a nonzero multiple of eight.
    pub size: u32,
    /// Latest flush identifier read by the user-mode driver.
    pub latest_flush: u32,
    /// Ascending private mappings, immutable until the next VM bind.
    pub private: Arc<Vec<ClientRegion>>,
    /// Ascending shared mappings, pinned for this submission only.
    pub shared: Vec<ClientRegion>,
    /// VM tiler heaps in ascending slot order.
    pub heaps: [Option<Arc<TilerHeap>>; TilerHeap::SLOTS],
}

impl Space {
    fn restart_client(
        &mut self,
        iface: Interface,
        gpu: &Gpu,
        delay: &mut impl FnMut(),
    ) -> Result<(), BootError> {
        self.clients[iface.index].ready = false;
        // Retire the previous register file and exception handler before
        // the next open can reuse any of its shader or command addresses.
        self.write(iface.group_in, self.read(iface.group_in) & !7);
        self.notify_client(iface, gpu);
        gpu.wait("CSG stop", delay, || self.read(iface.group_out) & 7 == 0)
            .map_err(|_| self.client_error(iface, gpu, "stop"))?;
        self.write(iface.insert(), 0);
        self.write(iface.extract(), 0);
        let c = &mut self.clients[iface.index];
        c.insert = 0;
        c.status.complete_for_cpu(0..128);
        for i in 0..32 {
            c.status.set_cpu(i, 0);
        }
        c.status.prepare_for_device(0..128);
        self.activate_client(iface, gpu, delay)
    }
}

impl Renderer {
    /// Reserve the application queue after a successful probe. No transfer
    /// to a new owner takes place on an unconfirmed stop or restart.
    pub fn acquire_client(&mut self, mut delay: impl FnMut()) -> Result<ClientQueue, BootError> {
        let space = &mut *self.space;
        if !self.running
            || space.clients.len() != super::CHANNELS
            || !space.clients.iter().all(|c| c.ready)
        {
            return Err(BootError::Busy);
        }
        let channel = space
            .clients
            .iter()
            .find(|c| {
                c.owner
                    .as_ref()
                    .is_none_or(|owner| owner.strong_count() == 0)
            })
            .ok_or(BootError::Busy)?;
        let iface = channel.iface;
        let owner = Arc::new(());
        if channel.owner.is_some() {
            space.restart_client(iface, &self.gpu, &mut delay)?;
        }
        space.clients[iface.index].owner = Some(Arc::downgrade(&owner));
        Ok(ClientQueue {
            index: iface.index,
            owner,
            cache: None,
        })
    }

    /// Return only after the firmware consumed the entire wrapper, wrote
    /// its marker and the MMU no longer translates any of the application's pages.
    pub fn submit_client(
        &mut self,
        queue: &mut ClientQueue,
        dma: &DeviceDma,
        job: ClientJob,
        mut delay: impl FnMut(),
    ) -> Result<(), BootError> {
        let gpu = &self.gpu;
        let space = &mut *self.space;
        let channel = space.clients.get_mut(queue.index).ok_or(BootError::Busy)?;
        if !self.running
            || !channel.ready
            || !channel.tables[0].belongs_to(dma)
            || !channel
                .owner
                .as_ref()
                .is_some_and(|weak| weak.ptr_eq(&Arc::downgrade(&queue.owner)))
        {
            return Err(BootError::Busy);
        }
        let end = job
            .address
            .checked_add(u64::from(job.size))
            .ok_or(BootError::InvalidJob)?;
        if job.address == 0
            || !job.address.is_multiple_of(64)
            || job.size == 0
            || !job.size.is_multiple_of(8)
        {
            return Err(BootError::InvalidJob);
        }
        let map = ClientMap::prepare(
            queue.cache.take(),
            dma,
            channel.tables[1].dma_addr(),
            &job,
            job.address..end,
        )?;
        let root = map.root();
        let idle_root = channel.tables[0].dma_addr().as_u64();
        let next = channel.append(job.address, job.size, job.latest_flush)?;
        let iface = channel.iface;
        // After this point every error (including a failed restore) poisons
        // this channel and pins both roots until a confirmed device reset.
        channel.active = Some((map, job));
        channel.ready = false;
        gpu.replace_root(iface.registers(), root, &mut delay)?;
        space.write(iface.insert(), next);
        iface.ring(gpu);
        gpu.wait("CSG render", &mut delay, || {
            space.read(iface.extract()) == next
                && space.clients[iface.index].read_status(0) == [next, 0]
        })
        .map_err(|_| {
            let status = !space.read(iface.group_out) & 32;
            space.write(iface.group_in, (space.read(iface.group_in) & !32) | status);
            space.notify_client(iface, gpu);
            let _ = gpu.wait("CSG status", &mut delay, || {
                space.read(iface.group_out) & 32 == status
            });
            space.client_error(iface, gpu, "render")
        })?;
        if (space.read(iface.cs_out) ^ space.read(iface.cs_in)) & (3 << 30) != 0 {
            return Err(space.client_error(iface, gpu, "fault"));
        }
        gpu.replace_root(iface.registers(), idle_root, &mut delay)?;
        let channel = &mut space.clients[iface.index];
        // Give back only the inactive page tables. Release the DMA leases
        // after the flush and root switch, including on cache hits.
        queue.cache = channel.active.take().map(|(map, _)| map);
        channel.ready = true;
        Ok(())
    }
}
