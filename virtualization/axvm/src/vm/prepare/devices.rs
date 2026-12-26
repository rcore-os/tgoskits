//! Device construction for VM preparation.

use std::sync::Arc;

use axdevice::{
    DeviceManagerError, DeviceManagerResult, DeviceRuntime, DeviceRuntimeBuilder,
    RuntimeAccessPorts, Stage2Remap,
};

use super::super::AxVMResources;
use crate::{AxVmError, AxVmResult};

fn rollback_failure(error: DeviceManagerError, rollback: DeviceManagerResult) -> AxVmError {
    match rollback {
        Ok(()) => error.into(),
        Err(rollback) => DeviceManagerError::InvalidState {
            operation: "roll back prepared devices",
            detail: std::format!("{error}; lifecycle rollback failed with {rollback}"),
        }
        .into(),
    }
}

pub(crate) struct PreparedDevices {
    pub(crate) devices: DeviceRuntime,
}

impl PreparedDevices {
    pub(crate) fn build_planned(
        resources: &mut AxVMResources,
        access_ports: RuntimeAccessPorts,
    ) -> AxVmResult<Self> {
        let devices = {
            let graph = resources.planned_devices().graph();
            let issue_port = graph.declares_runtime_direct_mapping_writer();
            let mut builder = DeviceRuntimeBuilder::new(access_ports);
            if issue_port {
                builder = builder
                    .with_stage2_remap(Arc::clone(&resources.stage2_remap) as Arc<dyn Stage2Remap>);
            }
            builder.build_graph_nodes(graph.nodes(), graph.resource_plan())?;
            let requests = builder.stage2_port_requests();
            let devices = builder.finish(graph.resource_plan())?;
            if !issue_port && (requests != 0 || !devices.direct_mappings().is_empty()) {
                let error = DeviceManagerError::InvalidState {
                    operation: "build prepared devices",
                    detail: "a device requested an undeclared stage-2 mapping".into(),
                };
                return Err(rollback_failure(error, devices.stop_lifecycle_devices()));
            }
            devices
        };
        Ok(Self { devices })
    }

    pub(crate) const fn devices(&self) -> &DeviceRuntime {
        &self.devices
    }

    pub(crate) fn into_inner(self) -> DeviceRuntime {
        self.devices
    }
}
