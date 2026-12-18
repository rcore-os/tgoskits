#![no_std]
//! StarFive JH7110 wrapper around the portable DesignWare MMC host driver.
//!
//! The wrapper applies JH7110 default clock and FIFO settings and rejects bus
//! operations outside the board-configured width and signaling capabilities.

#[cfg(test)]
extern crate std;

use core::ptr::NonNull;

use dma_api::{CompletedDma, DeviceDma};
use dwmmc_host::{DwMmc, DwMmcIrq, Event, FifoConfig, FifoDataWidth};
use sdmmc_host::{
    AdvanceRequestError, BusOp, BusWidth, Error as Host2Error, ProgressCause, RawResponse,
    RequestProgress, SdMmcHost, SignalVoltage, SubmitTransactionError, Transaction,
};
use sdmmc_protocol::{Error, sdio::host::SdMmcIrqHost};

/// Default JH7110 reference clock frequency in hertz.
pub const JH7110_STABLE_REFERENCE_CLOCK_HZ: u32 = 50_000_000;
/// Native JH7110 controller FIFO depth in 32-bit words.
pub const JH7110_FIFO_DEPTH_WORDS: u16 = 32;
/// Validated JH7110 FIFO capability with 32-bit entries and 32-word depth.
pub const JH7110_FIFO_CONFIG: FifoConfig =
    match FifoConfig::new(JH7110_FIFO_DEPTH_WORDS, FifoDataWidth::Bits32) {
        Some(config) => config,
        None => panic!("JH7110 FIFO capability is invalid"),
    };
/// Device name exposed by this JH7110 MMC driver.
pub const DEVICE_NAME: &str = "starfive-jh7110-mmc";

/// JH7110 clock, FIFO, bus-width, and voltage policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Jh7110DwMmcConfig {
    reference_clock_hz: u32,
    fifo_config: FifoConfig,
    max_bus_width: BusWidth,
    supports_1v8: bool,
}

impl Default for Jh7110DwMmcConfig {
    fn default() -> Self {
        Self {
            reference_clock_hz: JH7110_STABLE_REFERENCE_CLOCK_HZ,
            fifo_config: JH7110_FIFO_CONFIG,
            max_bus_width: BusWidth::Bit4,
            supports_1v8: false,
        }
    }
}

impl Jh7110DwMmcConfig {
    /// Creates the default JH7110 configuration.
    pub const fn new() -> Self {
        Self {
            reference_clock_hz: JH7110_STABLE_REFERENCE_CLOCK_HZ,
            fifo_config: JH7110_FIFO_CONFIG,
            max_bus_width: BusWidth::Bit4,
            supports_1v8: false,
        }
    }

    /// Sets the controller reference clock in hertz.
    ///
    /// A value of zero selects [`JH7110_STABLE_REFERENCE_CLOCK_HZ`] when the
    /// configuration is applied.
    pub const fn with_reference_clock_hz(mut self, reference_clock_hz: u32) -> Self {
        self.reference_clock_hz = reference_clock_hz;
        self
    }

    /// Sets the widest data bus width accepted by the host.
    pub const fn with_max_bus_width(mut self, max_bus_width: BusWidth) -> Self {
        self.max_bus_width = max_bus_width;
        self
    }

    /// Replaces the FIFO depth and data-width capability.
    pub const fn with_fifo_config(mut self, fifo_config: FifoConfig) -> Self {
        self.fifo_config = fifo_config;
        self
    }

    /// Enables or disables 1.8 V and switch-voltage bus operations.
    pub const fn with_1v8_support(mut self, supports_1v8: bool) -> Self {
        self.supports_1v8 = supports_1v8;
        self
    }

    /// Returns the effective reference clock in hertz.
    ///
    /// Returns [`JH7110_STABLE_REFERENCE_CLOCK_HZ`] when configured as zero.
    pub const fn reference_clock_hz(&self) -> u32 {
        if self.reference_clock_hz == 0 {
            JH7110_STABLE_REFERENCE_CLOCK_HZ
        } else {
            self.reference_clock_hz
        }
    }

    /// Returns the widest supported data bus width.
    pub const fn max_bus_width(&self) -> BusWidth {
        self.max_bus_width
    }

    /// Returns the configured FIFO capability.
    pub const fn fifo_config(&self) -> FifoConfig {
        self.fifo_config
    }

    /// Returns whether 1.8 V signaling and voltage switching are supported.
    pub const fn supports_1v8(&self) -> bool {
        self.supports_1v8
    }

    fn validate_bus_op(self, op: BusOp) -> Result<(), Host2Error> {
        match op {
            BusOp::SetBusWidth(BusWidth::Bit8) if !matches!(self.max_bus_width, BusWidth::Bit8) => {
                Err(Host2Error::Unsupported)
            }
            BusOp::SetSignalVoltage(SignalVoltage::V180 | SignalVoltage::V120)
            | BusOp::SwitchSdVoltage
                if !self.supports_1v8 =>
            {
                Err(Host2Error::Unsupported)
            }
            _ => Ok(()),
        }
    }
}

/// JH7110 SD/MMC host endpoint with board-level capability enforcement.
pub struct Jh7110DwMmc {
    inner: DwMmc,
    config: Jh7110DwMmcConfig,
}

impl Jh7110DwMmc {
    /// Construct a JH7110 DWMMC host over an already mapped MMIO register file.
    ///
    /// # Safety
    ///
    /// `base` must point to a valid JH7110 DWMMC register file that the caller
    /// has mapped and owns exclusively for the host lifetime.
    pub unsafe fn new(base: NonNull<u8>, config: Jh7110DwMmcConfig) -> Self {
        let normalized_config = config
            .with_reference_clock_hz(config.reference_clock_hz())
            .with_fifo_config(config.fifo_config())
            .with_max_bus_width(config.max_bus_width())
            .with_1v8_support(config.supports_1v8());
        let mut inner = unsafe { DwMmc::new(base) };
        inner.set_reference_clock(normalized_config.reference_clock_hz());
        inner.set_fifo_config(normalized_config.fifo_config());
        Self {
            inner,
            config: normalized_config,
        }
    }

    /// Returns the normalized configuration applied to the controller.
    pub const fn config(&self) -> Jh7110DwMmcConfig {
        self.config
    }

    /// Borrows the underlying portable DesignWare host.
    pub const fn inner(&self) -> &DwMmc {
        &self.inner
    }

    /// Mutably borrows the underlying portable DesignWare host.
    pub fn inner_mut(&mut self) -> &mut DwMmc {
        &mut self.inner
    }

    /// Consumes the JH7110 wrapper and returns the portable DesignWare host.
    pub fn into_inner(self) -> DwMmc {
        self.inner
    }

    /// Resets the controller and performs initial controller setup.
    pub fn reset_and_init(&mut self) -> Result<(), Error> {
        self.inner.reset_and_init()
    }
}

impl SdMmcHost for Jh7110DwMmc {
    type TransactionRequest<'a>
        = <DwMmc as SdMmcHost>::TransactionRequest<'a>
    where
        Self: 'a;

    type BusRequest = <DwMmc as SdMmcHost>::BusRequest;

    unsafe fn submit_transaction<'a>(
        &mut self,
        transaction: Transaction<'a>,
    ) -> Result<Self::TransactionRequest<'a>, Host2Error>
    where
        Self: 'a,
    {
        unsafe { self.inner.submit_transaction(transaction) }
    }

    unsafe fn submit_transaction_owned<'a>(
        &mut self,
        transaction: Transaction<'a>,
    ) -> Result<Self::TransactionRequest<'a>, SubmitTransactionError<'a>>
    where
        Self: 'a,
    {
        unsafe { self.inner.submit_transaction_owned(transaction) }
    }

    fn advance_transaction<'a>(
        &mut self,
        request: &mut Self::TransactionRequest<'a>,
        cause: ProgressCause,
    ) -> Result<RequestProgress<RawResponse>, AdvanceRequestError>
    where
        Self: 'a,
    {
        self.inner.advance_transaction(request, cause)
    }

    fn abort_transaction<'a>(
        &mut self,
        request: &mut Self::TransactionRequest<'a>,
    ) -> Result<(), Host2Error>
    where
        Self: 'a,
    {
        self.inner.abort_transaction(request)
    }

    fn take_completed_dma<'a>(
        &mut self,
        request: &mut Self::TransactionRequest<'a>,
    ) -> Option<CompletedDma>
    where
        Self: 'a,
    {
        self.inner.take_completed_dma(request)
    }

    unsafe fn submit_bus_op(&mut self, op: BusOp) -> Result<Self::BusRequest, Host2Error> {
        self.config.validate_bus_op(op)?;
        unsafe { self.inner.submit_bus_op(op) }
    }

    fn advance_bus_op(
        &mut self,
        request: &mut Self::BusRequest,
        cause: ProgressCause,
    ) -> Result<RequestProgress<()>, AdvanceRequestError> {
        self.inner.advance_bus_op(request, cause)
    }

    fn abort_bus_op(&mut self, request: &mut Self::BusRequest) -> Result<(), Host2Error> {
        self.inner.abort_bus_op(request)
    }

    fn now_ms(&self) -> Option<u64> {
        self.inner.now_ms()
    }
}

impl SdMmcIrqHost for Jh7110DwMmc {
    type Event = Event;
    type IrqHandle = DwMmcIrq;
    type CardIrq = ();

    fn completion_irq_enabled(&self) -> bool {
        self.inner.completion_irq_enabled()
    }

    fn enable_completion_irq(&mut self) -> Result<(), Error> {
        self.inner.enable_completion_irq();
        Ok(())
    }

    fn disable_completion_irq(&mut self) -> Result<(), Error> {
        self.inner.disable_completion_irq();
        Ok(())
    }

    fn into_parts(self) -> sdmmc_host::HostParts<Self, Self::IrqHandle, Self::CardIrq> {
        let Jh7110DwMmc { inner, config } = self;
        let parts = <DwMmc as SdMmcIrqHost>::into_parts(inner);
        sdmmc_host::HostParts {
            bus: Jh7110DwMmc {
                inner: parts.bus,
                config,
            },
            irq: parts.irq,
            card_irq: None,
        }
    }

    fn device_dma(&self) -> Result<&DeviceDma, Error> {
        <DwMmc as SdMmcIrqHost>::device_dma(&self.inner)
    }

    fn progress_wait_kind(&self) -> sdmmc_protocol::sdio::HostProgressWait {
        <DwMmc as SdMmcIrqHost>::progress_wait_kind(&self.inner)
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::NonNull;
    use std::{vec, vec::Vec};

    use sdmmc_host::{BusOp, BusWidth, SdMmcHost, SignalVoltage};
    use sdmmc_protocol::sdio::host::SdMmcIrqHost;

    use super::*;

    fn fake_mmio() -> (Vec<u32>, NonNull<u8>) {
        let mut regs = vec![0_u32; 256];
        let ptr = NonNull::new(regs.as_mut_ptr().cast::<u8>()).unwrap();
        (regs, ptr)
    }

    #[test]
    fn constructor_applies_reference_clock_policy() {
        let (_regs, mmio) = fake_mmio();
        let host = unsafe { Jh7110DwMmc::new(mmio, Jh7110DwMmcConfig::default()) };

        assert_eq!(
            host.inner().reference_clock(),
            JH7110_STABLE_REFERENCE_CLOCK_HZ
        );
        assert_eq!(host.inner().fifo_config().depth_words(), 32);
        assert_eq!(
            host.inner().fifo_config().data_width(),
            FifoDataWidth::Bits32
        );
    }

    #[test]
    fn bus_policy_rejects_8bit_and_1v8_requests() {
        let (_regs, mmio) = fake_mmio();
        let mut host = unsafe { Jh7110DwMmc::new(mmio, Jh7110DwMmcConfig::default()) };

        assert!(matches!(
            unsafe { host.submit_bus_op(BusOp::SetBusWidth(BusWidth::Bit8)) },
            Err(sdmmc_host::Error::Unsupported)
        ));
        assert!(matches!(
            unsafe { host.submit_bus_op(BusOp::SetSignalVoltage(SignalVoltage::V180)) },
            Err(sdmmc_host::Error::Unsupported)
        ));
    }

    #[test]
    fn device_dma_is_explicitly_unavailable_before_configuration() {
        let (_regs, mmio) = fake_mmio();
        let host = unsafe { Jh7110DwMmc::new(mmio, Jh7110DwMmcConfig::default()) };

        assert!(matches!(host.device_dma(), Err(Error::UnsupportedCommand)));
    }
}
