//! Translate Linux MSI routes into an interrupt vector for the VM.

use kvm_uapi::{
    KVM_IRQ_ROUTING_MSI, KvmIrqLevel, KvmIrqRoutingEntry as Route, KvmIrqRoutingHeader,
};

use crate::{
    Errno, StarryError, StarryResult,
    mm::{VmPtr, vm_load},
    task::UserTaskRef,
};

pub(super) const LINES: usize = 32;

#[derive(Default)]
pub(super) struct Interrupts {
    routes: [Option<u8>; LINES],
}

impl Interrupts {
    pub fn routes(task: &UserTaskRef, arg: usize) -> StarryResult<[Option<u8>; LINES]> {
        let KvmIrqRoutingHeader { nr, flags } =
            (arg as *const KvmIrqRoutingHeader).vm_read(task)?;
        if nr as usize > LINES || flags != 0 {
            return Err(StarryError::InvalidInput);
        }
        let ptr = arg
            .checked_add(size_of::<KvmIrqRoutingHeader>())
            .ok_or(Errno::EFAULT)? as *const Route;
        let mut routes = [None; LINES];
        for route in vm_load(task, ptr, nr as usize)? {
            let Some(slot) = routes.get_mut(route.gsi as usize) else {
                return Err(StarryError::InvalidInput);
            };
            // Fixed, physical delivery to APIC ID 0, edge triggered.
            let msi = route.msi();
            if slot.is_some()
                || route.entry_type != KVM_IRQ_ROUTING_MSI
                || route.flags != 0
                || msi.address_lo != 0xfee00000
                || msi.address_hi != 0
                || !(16..=255).contains(&msi.data)
            {
                return Err(StarryError::InvalidInput);
            }
            *slot = Some(msi.data as u8);
        }
        Ok(routes)
    }

    pub fn replace(&mut self, routes: [Option<u8>; LINES]) {
        self.routes = routes;
    }

    pub fn line(
        &self,
        KvmIrqLevel {
            irq_or_status: line,
            level,
        }: KvmIrqLevel,
    ) -> StarryResult<Option<u8>> {
        let vector = self
            .routes
            .get(line as usize)
            .copied()
            .flatten()
            .ok_or(Errno::EINVAL)?;
        Ok((level != 0).then_some(vector))
    }
}
