//! Wires exact AxVM run ports to the ArceOS network policy owner.

use std::sync::{Arc, Weak};

use ax_std::os::arceos::modules::ax_net::{self, managed};
use axvm::{
    ManagedNetworkError, ManagedNetworkFactory, ManagedNetworkIngress, ManagedNetworkLink,
    ManagedNetworkPort,
};
use axvmconfig::{GuestNetworkConfig, GuestNetworkProtocol, GuestNetworkTarget};

pub(crate) fn start() {
    if !axvm::install_managed_network(Arc::new(Factory)) {
        warn!("managed VM network is already installed");
    }
}

struct Factory;

impl ManagedNetworkFactory for Factory {
    fn attach(
        &self,
        port: ManagedNetworkPort,
        mac: [u8; 6],
        config: &GuestNetworkConfig,
        ingress: Weak<dyn ManagedNetworkIngress>,
    ) -> Result<Arc<dyn ManagedNetworkLink>, ManagedNetworkError> {
        let config = managed::ManagedConfig {
            mac,
            links: [config.ipv4, config.ipv6]
                .into_iter()
                .flatten()
                .map(|link| managed::StaticLink {
                    guest: link.guest,
                    gateway: link.gateway,
                    prefix_len: link.prefix_len,
                })
                .collect(),
            allow: config
                .allow
                .iter()
                .map(|rule| managed::ManagedRule {
                    target: match rule.target {
                        GuestNetworkTarget::Host => managed::ManagedTarget::Host,
                        GuestNetworkTarget::Guest => managed::ManagedTarget::Guest,
                        GuestNetworkTarget::External => managed::ManagedTarget::External,
                    },
                    destination: rule.destination,
                    tcp: rule.protocol == GuestNetworkProtocol::Tcp,
                    port: rule.port,
                })
                .collect(),
        };
        let link = ax_net::attach_managed_interface(
            config,
            Box::new(move |bytes| {
                ingress
                    .upgrade()
                    .ok_or(managed::ManagedError::Closed)?
                    .deliver(bytes)
                    .map_err(|error| match error {
                        ManagedNetworkError::Closed => managed::ManagedError::Closed,
                        ManagedNetworkError::Backpressure => managed::ManagedError::Backpressure,
                        ManagedNetworkError::Denied => managed::ManagedError::Denied,
                        ManagedNetworkError::InvalidFrame => managed::ManagedError::InvalidFrame,
                    })
            }),
        )
        .map_err(|error| {
            warn!("managed VM network {port:?} could not attach: {error}");
            ManagedNetworkError::Closed
        })?;
        info!("managed VM network {port:?} attached");
        Ok(Arc::new(Link(link)))
    }
}

struct Link(Arc<managed::ManagedInterface>);

impl ManagedNetworkLink for Link {
    fn transmit(&self, frame: &[u8]) -> Result<(), ManagedNetworkError> {
        self.0.submit(frame).map_err(|error| match error {
            managed::ManagedError::Closed => ManagedNetworkError::Closed,
            managed::ManagedError::Backpressure => ManagedNetworkError::Backpressure,
            managed::ManagedError::Denied => ManagedNetworkError::Denied,
            managed::ManagedError::InvalidFrame => ManagedNetworkError::InvalidFrame,
        })
    }

    fn close(&self) {
        ax_net::detach_managed_interface(&self.0);
    }
}
