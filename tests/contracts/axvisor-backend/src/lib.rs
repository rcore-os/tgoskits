//! An independent consumer of the Axvisor guest backend contract.

use std::{cell::RefCell, collections::BTreeMap, io};

use axvisor::backend::{
    BuiltinCatalog, GuestBackend, GuestConfig, GuestInfo, GuestOperation, GuestResult,
    StartupSelection,
};

/// In-memory guest state used to check the external contract.
#[derive(Default)]
pub struct ExampleBackend {
    catalog: RefCell<BuiltinCatalog>,
    guests: RefCell<BTreeMap<usize, GuestInfo>>,
}

impl GuestBackend for ExampleBackend {
    fn install_builtin_catalog(&self, catalog: BuiltinCatalog) -> GuestResult<()> {
        self.catalog.replace(catalog);
        Ok(())
    }

    fn start_builtin_guests(&self, selection: &StartupSelection) -> GuestResult<()> {
        let catalog = self.catalog.borrow();
        for &id in selection.prepare().iter().chain(selection.start()) {
            let guest = catalog
                .get(id)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            self.create_guest(&GuestConfig::from_toml(guest.toml())?)?;
        }
        for &id in selection.start() {
            self.control_guest(id, GuestOperation::Start)?;
        }
        Ok(())
    }

    fn create_guest(&self, config: &GuestConfig) -> GuestResult<usize> {
        let id = config.base.id;
        let mut guests = self.guests.borrow_mut();
        let std::collections::btree_map::Entry::Vacant(entry) = guests.entry(id) else {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        };
        entry.insert(GuestInfo {
            id,
            name: config.base.name.clone(),
            state: "ready".into(),
        });
        Ok(id)
    }

    fn control_guest(&self, id: usize, operation: GuestOperation) -> GuestResult<()> {
        if operation == GuestOperation::Start && !self.guests.borrow().contains_key(&id) {
            let config = {
                let catalog = self.catalog.borrow();
                let guest = catalog
                    .get(id)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
                GuestConfig::from_toml(guest.toml())?
            };
            self.create_guest(&config)?;
        }
        let mut guests = self.guests.borrow_mut();
        let state = match operation {
            GuestOperation::Start | GuestOperation::Resume => "running",
            GuestOperation::Pause => "paused",
            GuestOperation::Stop => "stopped",
            GuestOperation::Reset => "ready",
            GuestOperation::Destroy => {
                guests
                    .remove(&id)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
                return Ok(());
            }
        };
        let guest = guests
            .get_mut(&id)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        guest.state = state.into();
        Ok(())
    }

    fn guests(&self) -> Vec<GuestInfo> {
        self.guests.borrow().values().cloned().collect()
    }
}

/// Submits Axvisor's boot selection to an independently supplied backend.
#[cfg(target_env = "musl")]
pub fn boot_example(backend: &ExampleBackend) -> GuestResult<()> {
    axvisor::backend::boot_guests(backend)
}

/// Starts an Axvisor system with the example backend and a management entry.
#[cfg(target_env = "musl")]
pub fn start_example<P>(
    boot: <P as axvisor::platform::Platform>::Boot,
    manage: impl FnOnce(ExampleBackend),
) -> !
where
    P: axvisor::platform::ExportedPlatform,
{
    axvisor::Kernel::<P>::new(boot).run(|| {
        let backend = ExampleBackend::default();
        boot_example(&backend).expect("start example guests");
        manage(backend);
    })
}

#[cfg(target_env = "musl")]
pub fn start_secondary<P>(boot: <P as axvisor::platform::Platform>::Boot) -> !
where
    P: axvisor::platform::ExportedPlatform,
{
    axvisor::Kernel::<P>::start_secondary(boot)
}
