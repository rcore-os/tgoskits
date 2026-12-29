//! Unsealed runtime construction controlled by each architecture.

use alloc::{format, sync::Arc};

use axdevice_base::DeviceId;

use crate::*;

/// Builds one `DeviceRuntime` without prescribing architecture device order.
pub struct DeviceRuntimeBuilder {
    runtime: DeviceRuntime,
    stage2_remap: Option<Arc<dyn Stage2Remap>>,
    stage2_port_requests: usize,
}

impl DeviceRuntimeBuilder {
    /// Creates an unsealed runtime with VM access ports attached.
    pub fn new(access_ports: RuntimeAccessPorts) -> Self {
        let mut runtime = DeviceRuntime::empty();
        runtime.attach_access_ports(access_ports);
        Self {
            runtime,
            stage2_remap: None,
            stage2_port_requests: 0,
        }
    }

    /// Attaches the VM-wide stage-2 diagnosis port for direct-mapping devices.
    pub fn with_stage2_remap(mut self, remap: Arc<dyn Stage2Remap>) -> Self {
        self.stage2_remap = Some(remap);
        self
    }

    /// Returns how many device builds asked for the VM-wide stage-2 diagnosis port.
    ///
    /// An assembly that withheld the port must observe zero requests: a request
    /// records that some model needed the port this run never issued.
    pub fn stage2_port_requests(&self) -> usize {
        self.stage2_port_requests
    }

    /// Atomically registers an architecture-created bundle.
    pub fn register_bundle(&mut self, bundle: DeviceBundle) -> DeviceManagerResult {
        self.runtime.register_bundle(bundle)
    }

    /// Builds one resolved graph node with the exact model that declared it.
    pub fn build_graph_node(
        &mut self,
        node: &ResolvedDeviceNode,
        plan: &VmResourcePlan,
    ) -> DeviceManagerResult {
        let Some(model) = node.model() else {
            return Ok(());
        };
        let bundle = {
            let claims = plan.claim_device(node.id().as_str())?;
            let device_id = DeviceId::new(self.runtime.device_count() as u32);
            let work_port = self.runtime.work_port();
            let mut context = DeviceBuildContext::planned(
                self.runtime.interrupt_registry(),
                claims,
                node.pci_host_topology(),
                self.stage2_remap.clone(),
                node.id().clone(),
            )
            .with_work_port(work_port, device_id);
            let built = model.build(&mut context);
            self.stage2_port_requests += context.stage2_requests();
            context.finish(built?)?
        };
        self.runtime.register_graph_bundle(node, bundle)
    }

    /// Builds all resolved graph nodes in order.
    ///
    /// If a later node cannot be built, every lifecycle-capable device already
    /// registered into the unsealed runtime is stopped in reverse registration
    /// order before the original error is returned. A rollback failure is
    /// combined with the build error so preparation cannot report a clean
    /// failure while device resources remain unconfirmed.
    pub fn build_graph_nodes<'a>(
        &mut self,
        nodes: impl IntoIterator<Item = &'a ResolvedDeviceNode>,
        plan: &VmResourcePlan,
    ) -> DeviceManagerResult {
        for node in nodes {
            if let Err(error) = self.build_graph_node(node, plan) {
                return Err(match self.runtime.stop_lifecycle_devices() {
                    Ok(()) => error,
                    Err(rollback) => DeviceManagerError::InvalidState {
                        operation: "roll back unsealed device runtime",
                        detail: format!(
                            "device build failed with {error}; lifecycle rollback failed with \
                             {rollback}"
                        ),
                    },
                });
            }
        }
        Ok(())
    }

    /// Verifies all claims, seals the topology, and returns the runtime.
    pub fn finish(mut self, plan: &VmResourcePlan) -> DeviceManagerResult<DeviceRuntime> {
        if let Err(error) = plan.verify_consumed() {
            return Err(match self.runtime.stop_lifecycle_devices() {
                Ok(()) => error,
                Err(rollback) => DeviceManagerError::InvalidState {
                    operation: "roll back unsealed device runtime",
                    detail: format!(
                        "resource plan verification failed with {error}; lifecycle rollback \
                         failed with {rollback}"
                    ),
                },
            });
        }
        self.runtime.seal();
        Ok(self.runtime)
    }
}
