mod direct_dma;

pub(crate) use direct_dma::install_builtin_direct_dma;

/// Errors owned by dynamic-platform device discovery.
#[derive(Debug, thiserror::Error)]
pub enum PlatformProbeError {
    /// A registered platform driver failed while probing devices.
    #[error(transparent)]
    Probe(
        /// Underlying device-probing failure.
        #[from]
        rdrive::ProbeError,
    ),
}

/// Probes every device registered with the dynamic platform.
pub fn probe_all_devices() -> Result<(), PlatformProbeError> {
    if !rdrive::is_initialized() {
        warn!("rdrive is not initialized; skip platform device probe");
        return Ok(());
    }
    rdrive::probe_all(false)?;
    Ok(())
}
