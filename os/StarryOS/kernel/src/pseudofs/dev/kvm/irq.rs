//! Single-destination MSI routes. Keep the pending vector separate from
//! the VM memory lock so a VMM thread can signal a running vCPU.

use super::abi::Route;
use crate::{
    Errno, StarryError, StarryResult,
    mm::{VmPtr, vm_load},
    task::UserTaskRef,
};

pub(super) const LINES: usize = 32;

#[derive(Default)]
pub(super) struct Interrupts {
    routes: [Option<u8>; LINES],
    pub pending: Option<u8>,
}

impl Interrupts {
    pub fn routes(task: &UserTaskRef, arg: usize) -> StarryResult<[Option<u8>; LINES]> {
        let [nr, flags] = (arg as *const [u32; 2]).vm_read(task)?;
        if nr as usize > LINES || flags != 0 {
            return Err(StarryError::InvalidInput);
        }
        let ptr = arg.checked_add(8).ok_or(Errno::EFAULT)? as *const Route;
        let mut routes = [None; LINES];
        for route in vm_load(task, ptr, nr as usize)? {
            let Some(slot) = routes.get_mut(route.gsi as usize) else {
                return Err(StarryError::InvalidInput);
            };
            // Fixed, physical delivery to APIC ID 0, edge triggered.
            if slot.is_some()
                || route.kind != 2
                || route.flags != 0
                || route.data[0] != 0xfee00000
                || route.data[1] != 0
                || !(16..=255).contains(&route.data[2])
            {
                return Err(StarryError::InvalidInput);
            }
            *slot = Some(route.data[2] as u8);
        }
        Ok(routes)
    }

    pub fn replace(&mut self, routes: [Option<u8>; LINES]) {
        self.routes = routes;
    }

    pub fn line(&mut self, [line, level]: [u32; 2]) -> StarryResult {
        let vector = self
            .routes
            .get(line as usize)
            .copied()
            .flatten()
            .ok_or(Errno::EINVAL)?;
        if level != 0 {
            self.queue(vector)?;
        }
        Ok(())
    }

    pub fn queue(&mut self, vector: u8) -> StarryResult {
        if self.pending.is_some() {
            return Err(Errno::EEXIST.into());
        }
        self.pending = Some(vector);
        Ok(())
    }
}
