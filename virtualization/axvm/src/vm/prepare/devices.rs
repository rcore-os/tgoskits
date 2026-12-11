//! Device construction for VM preparation.

use std::sync::Arc;

use axdevice::{DeviceRuntime, DeviceRuntimeBuilder, RuntimeAccessPorts, Stage2Remap};

use super::super::{AxVMResources, Stage2WriterProvenance};
use crate::{AxVmError, AxVmResult};

pub(crate) struct PreparedDevices {
    pub(crate) devices: DeviceRuntime,
}

impl PreparedDevices {
    pub(crate) fn build_planned(
        resources: &mut AxVMResources,
        access_ports: RuntimeAccessPorts,
    ) -> AxVmResult<Self> {
        let (devices, provenance) = {
            let graph = resources.planned_devices().graph();
            // The port follows the final prepared graph and nothing else. A PCI host
            // or a planned host mapping keeps the legacy writer, so a BAR-capable
            // device keeps it even while it reports no mapping.
            let issue_port = graph.declares_runtime_direct_mapping_writer();
            let mut builder = DeviceRuntimeBuilder::new(access_ports);
            if issue_port {
                builder = builder
                    .with_stage2_remap(Arc::clone(&resources.stage2_remap) as Arc<dyn Stage2Remap>);
            }
            for node in graph.nodes() {
                builder.build_graph_node(node, graph.resource_plan())?;
            }
            let requests = builder.stage2_port_requests();
            let devices = builder.finish(graph.resource_plan())?;
            if issue_port {
                (devices, Stage2WriterProvenance::Issued)
            } else {
                // Nonissuance is only true for an assembly that never asked for the
                // port and registered no mapping: either would mean a device needed
                // authority this run did not grant.
                if requests != 0 || !devices.direct_mappings().is_empty() {
                    return Err(AxVmError::invalid_state(
                        "build prepared devices",
                        "a device asked for stage-2 mappings in a run that issued no update port",
                    ));
                }
                (devices, Stage2WriterProvenance::Withheld)
            }
        };
        resources.stage2_writer = provenance;

        Ok(Self { devices })
    }

    pub(crate) const fn devices(&self) -> &DeviceRuntime {
        &self.devices
    }

    pub(crate) fn into_inner(self) -> DeviceRuntime {
        self.devices
    }
}
