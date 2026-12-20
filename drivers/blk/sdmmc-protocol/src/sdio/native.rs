//! Card-facing SD/MMC command and block I/O wrapper.

use alloc::string::String;
use core::num::NonZeroU16;

use dma_api::{CompletedDma, CpuDmaBuffer};
use log::warn;
use sdmmc_host::ProgressCause;

use super::{
    host::{BusWidth, SdMmcIrqHost},
    init::{MmcSwitchRequest, MmcSwitchRequestState, MmcSwitchTiming, mmc_switch_deadline_passed},
    nonzero_block_size,
    transport::{DmaSubmitError, ProtocolDataRequest, ProtocolHost},
};
use crate::{
    block::{CommandResponseProgress, DataCommandProgress, OperationProgress},
    cmd::Command,
    common::block_addr_of,
    error::{Error, ErrorContext, Phase},
    response::{CardState, CidResponse, Response},
};

/// Card-facing SD/MMC protocol state machine attached to one host controller.
pub struct SdMmcCard<H: SdMmcIrqHost + 'static> {
    pub(super) host: ProtocolHost<H>,
    pub(super) rca: u16,
    pub(super) high_capacity: bool,
    pub(super) bus_width: BusWidth,
    pub(super) kind: CardKind,
    pub(super) sd_speed_selection_enabled: bool,
    pub(super) sd_uhs_selection_enabled: bool,
    pub(super) diagnostic_identity: Option<String>,
}

/// In-flight borrowed-buffer block request tied to the caller's slice lifetime.
pub struct SdMmcDataRequest<'a, H: SdMmcIrqHost + 'static> {
    pub(super) inner: ProtocolDataRequest<'a, H>,
}

impl<H: SdMmcIrqHost + 'static> SdMmcDataRequest<'static, H> {
    pub(super) fn take_completed_dma(&mut self) -> Option<CompletedDma> {
        self.inner.take_completed_dma()
    }
}

/// Submitted SDIO command transaction.
pub struct SdMmcCommandRequest;

/// Submitted `CMD13 SEND_STATUS` transaction.
pub struct SdMmcStatusRequest {
    pub(super) inner: SdMmcCommandRequest,
}

/// Submitted MMC `CMD8 SEND_EXT_CSD` data transaction.
pub struct ExtCsdRequest<'a, H: SdMmcIrqHost + 'static> {
    pub(super) inner: SdMmcDataRequest<'a, H>,
}

/// Submitted SD `CMD6 SWITCH_FUNC` data transaction.
pub struct SwitchFunctionRequest<'a, H: SdMmcIrqHost + 'static> {
    pub(super) inner: SdMmcDataRequest<'a, H>,
}

impl<H: SdMmcIrqHost + 'static> SdMmcCard<H> {
    /// Creates an uninitialized card endpoint around the supplied host.
    ///
    /// Initialization starts with SD defaults: 1-bit bus, no assigned RCA, and
    /// standard-capacity addressing.
    pub fn new(host: H) -> Self {
        Self {
            host: ProtocolHost::new(host),
            rca: 0,
            high_capacity: false,
            bus_width: BusWidth::Bit1,
            kind: CardKind::Sd,
            sd_speed_selection_enabled: true,
            sd_uhs_selection_enabled: true,
            diagnostic_identity: None,
        }
    }

    /// Sets the platform-provided controller identity used in protocol logs.
    ///
    /// Portable protocol code treats this as an opaque diagnostic label. OS
    /// glue may include firmware identity such as an FDT path without making
    /// the driver core depend on firmware or probe APIs.
    pub fn set_diagnostic_identity(&mut self, identity: impl Into<String>) {
        self.diagnostic_identity = Some(identity.into());
    }

    /// Returns the platform-provided controller identity, when available.
    pub fn diagnostic_identity(&self) -> Option<&str> {
        self.diagnostic_identity.as_deref()
    }

    /// Returns mutable access to the underlying SDIO host controller.
    pub fn host_mut(&mut self) -> &mut H {
        self.host.inner_mut()
    }

    /// Returns shared access to the underlying SDIO host controller.
    pub fn host(&self) -> &H {
        self.host.inner()
    }

    #[cfg(any(feature = "rdif", test))]
    pub(crate) fn protocol_host_mut(&mut self) -> &mut ProtocolHost<H> {
        &mut self.host
    }

    #[cfg(any(feature = "rdif", test))]
    pub(crate) const fn protocol_progress_wait(&self) -> super::host::HostProgressWait {
        self.host.progress_wait()
    }

    /// Returns whether the initialized card uses sector addressing.
    pub fn is_high_capacity(&self) -> bool {
        self.high_capacity
    }

    /// Enable or disable optional SD CMD6 speed-mode selection.
    ///
    /// When disabled, SD cards still leave identification mode and run at
    /// default speed, but the driver does not switch the card to HighSpeed or
    /// UHS-I timing.
    pub fn set_sd_speed_selection_enabled(&mut self, enabled: bool) {
        self.sd_speed_selection_enabled = enabled;
    }

    /// Enable or disable UHS-I SD access-mode selection.
    ///
    /// When disabled while SD speed selection remains enabled, initialization
    /// still uses CMD6 to select legacy HighSpeed when the card supports it,
    /// but it does not try CMD11 voltage switching, SDR50, SDR104, DDR50, or
    /// tuning.
    pub fn set_sd_uhs_selection_enabled(&mut self, enabled: bool) {
        self.sd_uhs_selection_enabled = enabled;
    }

    pub(super) fn mmc_tuning_block_size(&self) -> Result<NonZeroU16, Error> {
        let bytes = if matches!(self.bus_width, BusWidth::Bit8) {
            crate::cmd::MMC_TUNING_BLOCK_SIZE_8BIT
        } else {
            crate::cmd::SD_TUNING_BLOCK_SIZE
        };
        nonzero_block_size(bytes)
    }

    pub(super) fn sd_tuning_block_size(&self) -> Result<NonZeroU16, Error> {
        nonzero_block_size(crate::cmd::SD_TUNING_BLOCK_SIZE)
    }

    /// Which card family the driver detected. Meaningful only after a
    /// successful [`init`](Self::init); defaults to [`CardKind::Sd`].
    pub fn kind(&self) -> CardKind {
        self.kind
    }

    /// Currently published Relative Card Address. `0` until [`init`](Self::init)
    /// has run successfully.
    pub fn rca(&self) -> u16 {
        self.rca
    }

    /// Submits a block read into a borrowed buffer.
    ///
    /// `addr` is a logical 512-byte block index. `buf.len()` must be a nonzero
    /// multiple of 512 bytes; the driver selects CMD17 for one block or CMD18
    /// for multiple blocks. The returned request borrows `buf` until completion
    /// or abort.
    pub fn submit_read_blocks_into<'a>(
        &mut self,
        addr: u32,
        buf: &'a mut [u8],
    ) -> Result<SdMmcDataRequest<'a, H>, Error>
    where
        H: 'a,
    {
        let count = block_count_from_len(buf.len())?;
        let block_addr = block_addr_of(addr, self.high_capacity);
        let cmd = if count == 1 {
            crate::cmd::cmd17(block_addr)
        } else {
            crate::cmd::cmd18(block_addr)
        };
        let inner = self.host.submit_read_data(&cmd, buf, 512, count)?;
        Ok(SdMmcDataRequest { inner })
    }

    /// Submits a block write from a borrowed buffer.
    ///
    /// `addr` is a logical 512-byte block index. `buf.len()` must be a nonzero
    /// multiple of 512 bytes; the driver selects CMD24 for one block or CMD25
    /// for multiple blocks. The returned request borrows `buf` until completion
    /// or abort.
    pub fn submit_write_blocks_from<'a>(
        &mut self,
        addr: u32,
        buf: &'a [u8],
    ) -> Result<SdMmcDataRequest<'a, H>, Error>
    where
        H: 'a,
    {
        let count = block_count_from_len(buf.len())?;
        let block_addr = block_addr_of(addr, self.high_capacity);
        let cmd = if count == 1 {
            crate::cmd::cmd24(block_addr)
        } else {
            crate::cmd::cmd25(block_addr)
        };
        let inner = self.host.submit_write_data(&cmd, buf, 512, count)?;
        Ok(SdMmcDataRequest { inner })
    }

    /// Advances a borrowed-buffer data request for an explicit progress cause.
    ///
    /// Returns [`DataCommandProgress::Pending`] until the data phase reaches a
    /// terminal state, and an error if the request fails. The caller must
    /// continue advancing or abort the request before dropping it.
    pub fn advance_data_request<'a>(
        &mut self,
        request: &mut SdMmcDataRequest<'a, H>,
        cause: ProgressCause,
    ) -> Result<DataCommandProgress, Error>
    where
        H: 'a,
    {
        self.host.advance_data_request(&mut request.inner, cause)
    }

    pub(crate) fn abort_data_request(
        &mut self,
        request: &mut SdMmcDataRequest<'_, H>,
    ) -> (Result<(), Error>, Option<CompletedDma>) {
        let result = self.host.abort_data_request(&mut request.inner);
        let completed = request.inner.take_completed_dma();
        (result, completed)
    }

    #[cfg(feature = "rdif")]
    pub(crate) fn abort_maintenance_command(&mut self) -> Result<(), Error> {
        self.host.abort_command_request()
    }

    /// Submits a data-less command and returns its progress handle.
    pub fn submit_command_request(&mut self, cmd: &Command) -> Result<SdMmcCommandRequest, Error> {
        self.host.submit_command(cmd)?;
        Ok(SdMmcCommandRequest)
    }

    /// Advances a submitted data-less command and harvests its response once ready.
    pub fn advance_command_request(
        &mut self,
        _request: &mut SdMmcCommandRequest,
        cause: ProgressCause,
    ) -> Result<CommandResponseProgress, Error> {
        self.host.advance_command_response(cause)
    }

    /// Submits CMD13 `SEND_STATUS` for the card's current relative address.
    pub fn submit_status(&mut self) -> Result<SdMmcStatusRequest, Error> {
        let cmd = crate::cmd::cmd13(self.rca);
        let inner = self.submit_command_request(&cmd)?;
        Ok(SdMmcStatusRequest { inner })
    }

    /// Advances a CMD13 status request and returns the decoded card state.
    ///
    /// Returns [`Error::BadResponse`] if the command completes without an R1
    /// response.
    pub fn advance_status_request(
        &mut self,
        request: &mut SdMmcStatusRequest,
        cause: ProgressCause,
    ) -> Result<OperationProgress<CardState>, Error> {
        match self.advance_command_request(&mut request.inner, cause)? {
            CommandResponseProgress::Pending => Ok(OperationProgress::Pending),
            CommandResponseProgress::Complete(Response::R1(r1)) => {
                Ok(OperationProgress::Complete(r1.current_state()))
            }
            CommandResponseProgress::Complete(_) => Err(Error::BadResponse(ErrorContext::for_cmd(
                Phase::ResponseWait,
                13,
            ))),
        }
    }

    #[cfg(any(feature = "rdif", test))]
    pub(crate) fn abort_status_request(
        &mut self,
        _request: &mut SdMmcStatusRequest,
    ) -> Result<(), Error> {
        self.host.abort_command_request()
    }

    /// Submits a generic command with a caller-borrowed read data phase.
    ///
    /// The host validates that `buf` has length `block_size * block_count` and
    /// matches the command's data direction. The returned request borrows
    /// `buf` until completion or abort.
    pub fn submit_read_data_command<'a>(
        &mut self,
        cmd: &Command,
        buf: &'a mut [u8],
        block_size: u32,
        block_count: u32,
    ) -> Result<SdMmcDataRequest<'a, H>, Error>
    where
        H: 'a,
    {
        let inner = self
            .host
            .submit_read_data(cmd, buf, block_size, block_count)?;
        Ok(SdMmcDataRequest { inner })
    }

    /// Submits MMC CMD8 `SEND_EXT_CSD` into a 512-byte caller buffer.
    pub fn submit_read_ext_csd<'a>(
        &mut self,
        buf: &'a mut [u8; 512],
    ) -> Result<ExtCsdRequest<'a, H>, Error>
    where
        H: 'a,
    {
        let inner = self.submit_read_data_command(&crate::cmd::CMD8_MMC, buf, 512, 1)?;
        Ok(ExtCsdRequest { inner })
    }

    pub(super) fn submit_read_ext_csd_dma(
        &mut self,
        buffer: CpuDmaBuffer,
    ) -> Result<ExtCsdRequest<'static, H>, DmaSubmitError> {
        let inner = self.host.submit_dma_data(
            &crate::cmd::CMD8_MMC,
            sdmmc_host::DataDirection::Read,
            buffer.prepare_for_device(),
            512,
            1,
        )?;
        Ok(ExtCsdRequest {
            inner: SdMmcDataRequest { inner },
        })
    }

    /// Advances a `SEND_EXT_CSD` request until its data phase is complete.
    pub fn advance_ext_csd_request<'a>(
        &mut self,
        request: &mut ExtCsdRequest<'a, H>,
        cause: ProgressCause,
    ) -> Result<OperationProgress<()>, Error>
    where
        H: 'a,
    {
        match self.advance_data_request(&mut request.inner, cause)? {
            DataCommandProgress::Pending => Ok(OperationProgress::Pending),
            DataCommandProgress::Complete(_) => Ok(OperationProgress::Complete(())),
        }
    }

    /// Submits SD CMD6 `SWITCH_FUNC` and receives its 64-byte status block.
    pub fn submit_switch_function<'a>(
        &mut self,
        cmd: &Command,
        buf: &'a mut [u8; 64],
    ) -> Result<SwitchFunctionRequest<'a, H>, Error>
    where
        H: 'a,
    {
        let inner = self.submit_read_data_command(cmd, buf, 64, 1)?;
        Ok(SwitchFunctionRequest { inner })
    }

    pub(super) fn submit_switch_function_dma(
        &mut self,
        cmd: &Command,
        buffer: CpuDmaBuffer,
    ) -> Result<SwitchFunctionRequest<'static, H>, DmaSubmitError> {
        let inner = self.host.submit_dma_data(
            cmd,
            sdmmc_host::DataDirection::Read,
            buffer.prepare_for_device(),
            64,
            1,
        )?;
        Ok(SwitchFunctionRequest {
            inner: SdMmcDataRequest { inner },
        })
    }

    /// Advances an SD CMD6 switch-status request until the data phase completes.
    pub fn advance_switch_function_request<'a>(
        &mut self,
        request: &mut SwitchFunctionRequest<'a, H>,
        cause: ProgressCause,
    ) -> Result<OperationProgress<()>, Error>
    where
        H: 'a,
    {
        match self.advance_data_request(&mut request.inner, cause)? {
            DataCommandProgress::Pending => Ok(OperationProgress::Pending),
            DataCommandProgress::Complete(_) => Ok(OperationProgress::Complete(())),
        }
    }

    /// Submits an MMC CMD6 switch using the default busy timeout.
    ///
    /// `access` selects write/set/clear semantics, `index` is the EXT_CSD byte
    /// offset, and `value` is the byte to apply. Polling is performed only
    /// through [`Self::advance_mmc_switch_request`].
    pub fn submit_mmc_switch(
        &mut self,
        access: u8,
        index: u8,
        value: u8,
    ) -> Result<MmcSwitchRequest, Error> {
        self.submit_mmc_switch_with_timeout(access, index, value, MmcSwitchTiming::TIMEOUT_MS)
    }

    /// Submits CMD6 with a fixed busy budget in ms, without polling inline.
    /// A zero budget is invalid. The caller must retain the request until
    /// ready+TRAN, terminal failure, or explicit abort; IRQ queries never
    /// extend the deadline. Hosts without a clock retain a finite query bound.
    pub fn submit_mmc_switch_with_timeout(
        &mut self,
        access: u8,
        index: u8,
        value: u8,
        timeout_ms: u64,
    ) -> Result<MmcSwitchRequest, Error> {
        if timeout_ms == 0 {
            return Err(Error::InvalidArgument);
        }
        let cmd = crate::cmd::cmd6_mmc_switch(access, index, value);
        let started_ms = self.host.now_ms();
        self.host.submit_command(&cmd)?;
        Ok(MmcSwitchRequest {
            rca: self.rca,
            index,
            value,
            polls: 0,
            started_ms,
            timeout_ms,
            rejection_seen: false,
            rejection_confirmed: false,
            state: MmcSwitchRequestState::PollSwitch,
        })
    }

    /// Advances an MMC CMD6 switch through CMD13 busy/status polling.
    ///
    /// Returns [`OperationProgress::Pending`] while the card is busy,
    /// [`OperationProgress::Complete`] once the card is ready and back in the
    /// transfer state, or an error on rejection, malformed response, or timeout.
    /// An error leaves the request terminal.
    pub fn advance_mmc_switch_request(
        &mut self,
        request: &mut MmcSwitchRequest,
        cause: ProgressCause,
    ) -> Result<OperationProgress<()>, Error> {
        let result = self.advance_mmc_switch_inner(request, cause);
        if result.is_err() {
            request.state = MmcSwitchRequestState::Terminal;
        }
        result
    }

    /// Advances one command stage while retaining the source of a refusal.
    fn advance_mmc_switch_inner(
        &mut self,
        request: &mut MmcSwitchRequest,
        cause: ProgressCause,
    ) -> Result<OperationProgress<()>, Error> {
        match request.state {
            MmcSwitchRequestState::PollSwitch => {
                match self.host.advance_command_response(cause) {
                    Ok(CommandResponseProgress::Pending) => Ok(OperationProgress::Pending),
                    Ok(CommandResponseProgress::Complete(Response::R1(r1) | Response::R1b(r1))) => {
                        request.rejection_seen |= r1.switch_error();
                        let cmd = crate::cmd::cmd13(request.rca);
                        self.host.submit_command(&cmd)?;
                        request.state = MmcSwitchRequestState::PollStatus;
                        Ok(OperationProgress::Pending)
                    }
                    // An error in CMD6's own response explicitly rejects it.
                    // The same error from CMD13 below must remain fatal and
                    // must never confirm refusal of the preceding CMD6.
                    Err(Error::CardError(crate::error::CardError::IllegalCommand)) => {
                        request.rejection_seen = true;
                        let cmd = crate::cmd::cmd13(request.rca);
                        self.host.submit_command(&cmd)?;
                        request.state = MmcSwitchRequestState::PollStatus;
                        Ok(OperationProgress::Pending)
                    }
                    Ok(CommandResponseProgress::Complete(_)) => {
                        Err(Error::BadResponse(ErrorContext::for_cmd(Phase::Switch, 6)))
                    }
                    Err(error) => Err(error),
                }
            }
            MmcSwitchRequestState::PollStatus => {
                match self.host.advance_command_response(cause)? {
                    CommandResponseProgress::Pending => Ok(OperationProgress::Pending),
                    CommandResponseProgress::Complete(Response::R1(r1)) => {
                        request.rejection_seen |= r1.switch_error();
                        if r1.ready_for_data() && matches!(r1.current_state(), CardState::Transfer)
                        {
                            request.state = MmcSwitchRequestState::Terminal;
                            if request.rejection_seen {
                                request.rejection_confirmed = true;
                                warn!(
                                    "sdio: CMD6 refused idx={} val={} after ready status",
                                    request.index, request.value
                                );
                                return Err(Error::CardError(
                                    crate::error::CardError::IllegalCommand,
                                ));
                            }
                            return Ok(OperationProgress::Complete(()));
                        }
                        if mmc_switch_deadline_passed(self.host.inner(), request) {
                            return Err(Error::Timeout(ErrorContext::for_cmd(Phase::Init, 6)));
                        }
                        request.polls = request.polls.saturating_add(1);
                        let cmd = crate::cmd::cmd13(request.rca);
                        self.host.submit_command(&cmd)?;
                        Ok(OperationProgress::Pending)
                    }
                    CommandResponseProgress::Complete(_) => {
                        Err(Error::BadResponse(ErrorContext::for_cmd(Phase::Switch, 13)))
                    }
                }
            }
            MmcSwitchRequestState::Terminal => Err(Error::InvalidArgument),
        }
    }

    #[cfg(any(feature = "rdif", test))]
    pub(crate) fn abort_mmc_switch_request(
        &mut self,
        _request: &mut MmcSwitchRequest,
    ) -> Result<(), Error> {
        self.host.abort_command_request()
    }
}

/// Card identity, capacity, and capability data captured during initialization.
#[derive(Debug, Clone)]
pub struct CardInfo {
    /// Which physical-layer protocol the card speaks. SD vs eMMC matters
    /// for follow-up steps the protocol layer can't generalize over —
    /// e.g. EXT_CSD reads, 8-bit bus switching, HS200 tuning.
    pub kind: CardKind,
    /// True when the card responded to CMD8 with a valid R7 echo
    /// (SD physical layer 2.0+). Always `false` for eMMC.
    pub sd_v2: bool,
    /// True when the card uses block addressing rather than byte addresses.
    pub high_capacity: bool,
    /// Raw OCR response bits captured during initialization.
    pub ocr: u32,
    /// Published relative card address, or zero before assignment.
    pub rca: u16,
    /// User-data capacity in 512-byte blocks, parsed from the CSD.
    /// `None` if the CSD reports a structure version we do not yet support.
    pub capacity_blocks: Option<u64>,
    /// Card identification register (manufacturer / OEM / serial / date).
    /// `None` if the host returned an unexpected response type to CMD2.
    pub cid: Option<CidResponse>,
    /// Decoded EXT_CSD register, present only for [`CardKind::Mmc`]
    /// after a successful init. Lets callers introspect HS200/HS400
    /// support, partition geometry, etc., without re-reading the card.
    pub ext_csd: Option<crate::ext_csd::ExtCsd>,
}

/// Which physical-layer family the card belongs to.
///
/// The SD vs MMC split is decided during `init()`:
///
/// - CMD8 echoes a valid R7 → SD v2 (SDHC/SDXC)
/// - CMD8 has no response, but ACMD41 succeeds → SD v1 (legacy SDSC)
/// - CMD8 has no response and ACMD41 also fails, but CMD1 reports
///   power-up → eMMC / MMC
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CardKind {
    /// SD memory card (SDSC / SDHC / SDXC).
    Sd,
    /// Embedded MMC or removable MMC card.
    Mmc,
}

pub(super) fn block_count_from_len(len: usize) -> Result<u32, Error> {
    if len == 0 || !len.is_multiple_of(512) {
        return Err(Error::Misaligned);
    }
    u32::try_from(len / 512).map_err(|_| Error::InvalidArgument)
}
