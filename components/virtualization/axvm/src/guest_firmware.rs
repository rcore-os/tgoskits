//! Target-independent firmware-call routing values and guest SCMI proxy state.
//!
//! These helpers stay testable on host builds while AArch64 supplies the
//! architectural trap capture and physical SMC transport.

use std::{
    sync::{Arc, Mutex},
    vec::Vec,
};

use axdevice_base::DeviceError;

use crate::{RunId, native_power::owns_native_power_generation};

pub(crate) const SMCCC_VERSION_FUNCTION: u64 = 0x8000_0000;
pub(crate) const SMCCC_ARCH_FEATURES_FUNCTION: u64 = 0x8000_0001;
pub(crate) const SMCCC_ARCH_SOC_ID_FUNCTION: u64 = 0x8000_0002;
const SMCCC_VERSION_1_2: u64 = 0x0001_0002;
const SMCCC_NOT_SUPPORTED: u64 = (-1i64) as u64;
pub(crate) const SMCCC_INVALID_PARAMETER: u64 = (-3i64) as u64;
pub(crate) const SMCCC_DENIED: u64 = (-4i64) as u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FirmwareCallOutcome {
    Return([u64; 4]),
    NotSupported,
    Denied,
    InvalidParameter,
}

impl FirmwareCallOutcome {
    pub(crate) fn into_registers(self) -> [u64; 4] {
        match self {
            Self::Return(values) => values,
            Self::NotSupported => [SMCCC_NOT_SUPPORTED, 0, 0, 0],
            Self::Denied => [SMCCC_DENIED, 0, 0, 0],
            Self::InvalidParameter => [SMCCC_INVALID_PARAMETER, 0, 0, 0],
        }
    }
}

pub(crate) trait FirmwareCallPort: Send + Sync {
    fn call(
        &self,
        run: RunId,
        vcpu_id: usize,
        function_id: u64,
        args: [u64; 8],
    ) -> FirmwareCallOutcome;
}

/// Handles architectural SMCCC identification queries without reaching a
/// driver or firmware channel.
pub(crate) fn smccc_query(function_id: u64, args: [u64; 8]) -> Option<[u64; 4]> {
    if function_id == SMCCC_VERSION_FUNCTION {
        return Some([SMCCC_VERSION_1_2, 0, 0, 0]);
    }
    if function_id == SMCCC_ARCH_FEATURES_FUNCTION {
        let query = args.get(1).copied().unwrap_or(0);
        return Some(match query {
            SMCCC_VERSION_FUNCTION => [0, 0, 0, 0],
            _ => [SMCCC_NOT_SUPPORTED, 0, 0, 0],
        });
    }
    if function_id == SMCCC_ARCH_SOC_ID_FUNCTION {
        return Some([SMCCC_NOT_SUPPORTED, 0, 0, 0]);
    }
    None
}

/// Strictly validates the exact SCMI doorbell arguments before native owner
/// forwarding: the shared-memory argument may name only the granted window or
/// zero, and no other register may carry an address or command parameter.
pub(crate) fn valid_native_smc_args(
    channel: &rdif_cpufreq::native::NativeFirmwareChannel,
    function_id: u64,
    args: [u64; 8],
) -> bool {
    if args[0] != function_id || function_id != channel.function_id {
        return false;
    }
    if args[1] != 0 && args[1] != channel.shmem.base {
        return false;
    }
    args[2..].iter().all(|&value| value == 0)
}

/// Per-run private SCMI shared-memory state. Every guest access and doorbell
/// transaction holds this mutex, so a request is copied as one bounded
/// snapshot and cannot be modified between validation and host execution.
pub(crate) struct ScmiGuestState {
    vm_id: usize,
    channel: rdif_cpufreq::native::NativeFirmwareChannel,
    proxy: Arc<dyn rdif_cpufreq::native::ScmiProxy>,
    allowed_clock_ids: Vec<u32>,
    buffer: Mutex<Vec<u8>>,
    #[cfg(test)]
    after_transaction_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl ScmiGuestState {
    pub(crate) fn new(
        vm_id: usize,
        channel: rdif_cpufreq::native::NativeFirmwareChannel,
        proxy: Arc<dyn rdif_cpufreq::native::ScmiProxy>,
        allowed_clock_ids: Vec<u32>,
    ) -> Self {
        let length = usize::try_from(channel.shmem.length).unwrap_or(0);
        let mut buffer = vec![0; length];
        // The firmware channel is idle until the guest marks it busy.
        if buffer.len() >= 8 {
            buffer[4..8].copy_from_slice(&1u32.to_le_bytes());
        }
        Self {
            vm_id,
            channel,
            proxy,
            allowed_clock_ids,
            buffer: Mutex::new(buffer),
            #[cfg(test)]
            after_transaction_hook: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_after_transaction_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .after_transaction_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = hook;
    }

    #[cfg(test)]
    pub(crate) fn is_buffer_locked(&self) -> bool {
        self.buffer.try_lock().is_err()
    }

    #[cfg(test)]
    fn run_after_transaction_hook(&self) {
        let hook = self
            .after_transaction_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) fn read(&self, offset: usize, width: usize) -> Result<u64, DeviceError> {
        let buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let end = offset.checked_add(width).ok_or(DeviceError::OutOfRange {
            addr: offset as u64,
        })?;
        let bytes = buffer.get(offset..end).ok_or(DeviceError::OutOfRange {
            addr: offset as u64,
        })?;
        let mut value = 0u64;
        for (index, byte) in bytes.iter().enumerate() {
            value |= u64::from(*byte) << (index * 8);
        }
        Ok(value)
    }

    pub(crate) fn write(&self, offset: usize, width: usize, value: u64) -> Result<(), DeviceError> {
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let end = offset.checked_add(width).ok_or(DeviceError::OutOfRange {
            addr: offset as u64,
        })?;
        let bytes = buffer.get_mut(offset..end).ok_or(DeviceError::OutOfRange {
            addr: offset as u64,
        })?;
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (value >> (index * 8)) as u8;
        }
        Ok(())
    }

    fn transact_locked(&self, buffer: &mut [u8]) -> FirmwareCallOutcome {
        use rdif_cpufreq::native::{
            ScmiMessage, ScmiProxyError, validate_scmi_clock_message, validate_scmi_request_header,
        };

        let window = buffer.len();
        let (header, payload) = match rdif_cpufreq::native::validate_scmi_request(buffer) {
            Ok(value) => value,
            Err(_) => return FirmwareCallOutcome::InvalidParameter,
        };
        let payload_len = payload.len();
        let (protocol, message_id, _words) =
            match validate_scmi_request_header(window, header, payload_len) {
                Ok(value) => value,
                Err(_) => return FirmwareCallOutcome::InvalidParameter,
            };
        let words = || {
            let mut words = Vec::with_capacity(payload.len() / 4);
            let mut index = 0;
            while index + 4 <= payload.len() {
                words.push(u32::from_le_bytes([
                    payload[index],
                    payload[index + 1],
                    payload[index + 2],
                    payload[index + 3],
                ]));
                index += 4;
            }
            words
        };

        match protocol {
            0x10 => {
                // Base protocol discovery is read-only and bounded. Only
                // discovery/version messages are accepted; notification and
                // configuration messages are denied.
                let expected_payload = match message_id {
                    0 | 1 | 3 | 4 | 5 => 0,
                    2 | 6 => 4,
                    _ => return FirmwareCallOutcome::Denied,
                };
                if payload_len != expected_payload {
                    return FirmwareCallOutcome::InvalidParameter;
                }
            }
            0x14 => {
                let expected_payload = match message_id {
                    0 | 1 => 0,
                    2 | 3 | 6 => 4,
                    4 => 8,
                    5 => 16,
                    7 => 8,
                    _ => return FirmwareCallOutcome::Denied,
                };
                if payload_len != expected_payload {
                    return FirmwareCallOutcome::InvalidParameter;
                }
                let payload_words = words();
                let allowed = |clock_id: u32| {
                    self.allowed_clock_ids.contains(&clock_id)
                        && !self.proxy.is_clock_protected(clock_id)
                };
                if let Err(error) = validate_scmi_clock_message(message_id, &payload_words, allowed)
                {
                    return match error {
                        ScmiProxyError::Denied(_) => FirmwareCallOutcome::Denied,
                        ScmiProxyError::InvalidMessage(_) => FirmwareCallOutcome::InvalidParameter,
                        ScmiProxyError::Firmware(_) | ScmiProxyError::Unavailable => {
                            FirmwareCallOutcome::Denied
                        }
                    };
                }
            }
            _ => return FirmwareCallOutcome::Denied,
        }

        let mut response = match self.proxy.transact(&ScmiMessage { header, payload }) {
            Ok(response) => response,
            Err(ScmiProxyError::Denied(_)) => return FirmwareCallOutcome::Denied,
            Err(ScmiProxyError::InvalidMessage(_)) => {
                return FirmwareCallOutcome::InvalidParameter;
            }
            Err(ScmiProxyError::Firmware(_) | ScmiProxyError::Unavailable) => {
                return FirmwareCallOutcome::Denied;
            }
        };
        // Keep Clock protocol discovery consistent with the guest's assigned
        // and unprotected clock subset; the protocol surface only reports
        // synchronous requests, so async capability is cleared as well.
        if protocol == 0x14
            && message_id == 0x1
            && response.payload.len() >= 6
            && response.payload[..4] == [0, 0, 0, 0]
        {
            let host_count = u16::from_le_bytes([response.payload[4], response.payload[5]]);
            let max_allowed = self
                .allowed_clock_ids
                .iter()
                .copied()
                .filter(|clock_id| !self.proxy.is_clock_protected(*clock_id))
                .max();
            let filtered = max_allowed
                .map(|clock_id| clock_id.saturating_add(1))
                .unwrap_or(0)
                .min(u32::from(host_count)) as u16;
            response.payload[4..6].copy_from_slice(&filtered.to_le_bytes());
            if response.payload.len() > 6 {
                response.payload[6] = 0;
            }
        }
        let total = match response.payload.len().checked_add(4) {
            Some(total) if total + 0x1c <= window => total,
            _ => return FirmwareCallOutcome::Denied,
        };
        buffer[0x14..0x18].copy_from_slice(&(total as u32).to_le_bytes());
        buffer[0x18..0x1c].copy_from_slice(&header.to_le_bytes());
        buffer[0x1c..0x1c + response.payload.len()].copy_from_slice(&response.payload);
        FirmwareCallOutcome::Return([0, 0, 0, 0])
    }

    fn complete_locked(buffer: &mut [u8], outcome: FirmwareCallOutcome) -> FirmwareCallOutcome {
        if buffer.len() >= 8 {
            buffer[4..8].copy_from_slice(&1u32.to_le_bytes());
        }
        outcome
    }
}

impl FirmwareCallPort for ScmiGuestState {
    fn call(
        &self,
        run: RunId,
        _vcpu_id: usize,
        function_id: u64,
        _args: [u64; 8],
    ) -> FirmwareCallOutcome {
        if function_id != self.channel.function_id {
            return FirmwareCallOutcome::NotSupported;
        }
        if run.vm().vm_id() != self.vm_id {
            return FirmwareCallOutcome::Denied;
        }
        if rdif_cpufreq::native::is_delegated()
            && !owns_native_power_generation(run.vm().vm_id(), run.vm().generation())
        {
            return FirmwareCallOutcome::Denied;
        }
        let mut buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let outcome = self.transact_locked(&mut buffer);
        #[cfg(test)]
        self.run_after_transaction_hook();
        Self::complete_locked(&mut buffer, outcome)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use rdif_cpufreq::native::{
        NativeFirmwareChannel, NativeMmioRange, ScmiMessage, ScmiProxy, ScmiProxyError,
        ScmiResponse,
    };

    use super::*;
    use crate::{RunId, VmKey, native_power::test_serial_guard};

    const FUNCTION_ID: u64 = 0x8200_0010;

    fn channel() -> NativeFirmwareChannel {
        NativeFirmwareChannel {
            node_path: "/firmware/scmi".into(),
            compatible: "arm,scmi-smc".into(),
            function_id: FUNCTION_ID,
            shmem: NativeMmioRange::new(0x10f000, 0x100),
        }
    }

    struct FakeProxy {
        channel: NativeFirmwareChannel,
        response: Vec<u8>,
        calls: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        fail_next: std::sync::atomic::AtomicBool,
    }

    impl FakeProxy {
        fn with_response(response: Vec<u8>) -> Arc<Self> {
            Arc::new(Self {
                channel: channel(),
                response,
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                fail_next: std::sync::atomic::AtomicBool::new(false),
            })
        }

        fn new() -> Arc<Self> {
            Self::with_response(std::vec![0, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd])
        }

        fn status_only() -> Arc<Self> {
            Self::with_response(std::vec![0, 0, 0, 0])
        }
    }

    impl ScmiProxy for FakeProxy {
        fn channel(&self) -> NativeFirmwareChannel {
            self.channel.clone()
        }

        fn is_clock_protected(&self, clock_id: u32) -> bool {
            clock_id == 5
        }

        fn transact(&self, message: &ScmiMessage) -> Result<ScmiResponse, ScmiProxyError> {
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let fail = self.fail_next.swap(false, Ordering::SeqCst);
            let result = if fail {
                Err(ScmiProxyError::Firmware("injected failure".into()))
            } else {
                Ok(ScmiResponse {
                    header: message.header,
                    payload: self.response.clone(),
                })
            };
            self.active.fetch_sub(1, Ordering::SeqCst);
            result
        }
    }

    fn message_header(protocol: u8, message_id: u8) -> u32 {
        (u32::from(protocol) << 10) | u32::from(message_id)
    }

    fn write_request(state: &ScmiGuestState, protocol: u8, message_id: u8, payload: &[u32]) {
        let length = 4 + (payload.len() * 4) as u32;
        state.write(0x14, 4, u64::from(length)).unwrap();
        let header = message_header(protocol, message_id);
        state.write(0x18, 4, u64::from(header)).unwrap();
        for (index, word) in payload.iter().enumerate() {
            state.write(0x1c + index * 4, 4, u64::from(*word)).unwrap();
        }
    }

    fn run(vm_id: usize, generation: u64, run_generation: u64) -> RunId {
        RunId::new(VmKey::new(vm_id, generation), run_generation)
    }

    #[test]
    fn smccc_queries_are_answered_without_a_port() {
        assert_eq!(
            FirmwareCallOutcome::NotSupported.into_registers(),
            [(-1i64) as u64, 0, 0, 0]
        );
        assert_eq!(
            FirmwareCallOutcome::Denied.into_registers(),
            [SMCCC_DENIED, 0, 0, 0]
        );
        assert_eq!(
            FirmwareCallOutcome::InvalidParameter.into_registers(),
            [SMCCC_INVALID_PARAMETER, 0, 0, 0]
        );
        assert_eq!(
            FirmwareCallOutcome::Return([1, 2, 3, 4]).into_registers(),
            [1, 2, 3, 4]
        );
        assert_eq!(
            smccc_query(SMCCC_VERSION_FUNCTION, [SMCCC_VERSION_FUNCTION; 8]),
            Some([0x0001_0002, 0, 0, 0])
        );
        let mut query = [0u64; 8];
        query[1] = SMCCC_VERSION_FUNCTION;
        assert_eq!(
            smccc_query(SMCCC_ARCH_FEATURES_FUNCTION, query),
            Some([0, 0, 0, 0])
        );
        query[1] = SMCCC_ARCH_SOC_ID_FUNCTION;
        assert_eq!(
            smccc_query(SMCCC_ARCH_FEATURES_FUNCTION, query),
            Some([(-1i64) as u64, 0, 0, 0])
        );
        assert_eq!(
            smccc_query(SMCCC_ARCH_SOC_ID_FUNCTION, [0; 8]),
            Some([(-1i64) as u64, 0, 0, 0])
        );
        assert_eq!(smccc_query(FUNCTION_ID, [0; 8]), None);
    }

    #[test]
    fn native_doorbell_arguments_are_strictly_bounded() {
        let channel = channel();
        let valid_zero = [FUNCTION_ID, 0, 0, 0, 0, 0, 0, 0];
        let valid_shmem = [FUNCTION_ID, 0x10f000, 0, 0, 0, 0, 0, 0];
        assert!(valid_native_smc_args(&channel, FUNCTION_ID, valid_zero));
        assert!(valid_native_smc_args(&channel, FUNCTION_ID, valid_shmem));
        let wrong_phys = [FUNCTION_ID, 0x20_0000, 0, 0, 0, 0, 0, 0];
        assert!(!valid_native_smc_args(&channel, FUNCTION_ID, wrong_phys));
        let nonzero_x2 = [FUNCTION_ID, 0, 1, 0, 0, 0, 0, 0];
        assert!(!valid_native_smc_args(&channel, FUNCTION_ID, nonzero_x2));
        let mismatched = [FUNCTION_ID + 1, 0, 0, 0, 0, 0, 0, 0];
        assert!(!valid_native_smc_args(&channel, FUNCTION_ID, mismatched));
        assert!(!valid_native_smc_args(&channel, 0x84ff_ff00, valid_zero));
    }

    #[test]
    fn scmi_guest_proxy_validates_whitelist_and_writes_response_window() {
        let _guard = test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let proxy = FakeProxy::new();
        let state = ScmiGuestState::new(1, channel(), proxy.clone(), std::vec![4, 5]);
        let request_run = run(1, 1, 1);
        // The emulated channel starts free so the guest's first TX does not
        // stall waiting for firmware to release the window.
        assert_eq!(state.read(0x4, 4).unwrap(), 1);
        // BASE_PROTOCOL_VERSION
        state.write(0x4, 4, 0).unwrap();
        write_request(&state, 0x10, 0, &[]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Return([0, 0, 0, 0])
        );
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 1);
        assert_eq!(state.read(0x14, 4).unwrap(), 12);
        assert_eq!(
            state.read(0x18, 4).unwrap(),
            u64::from(message_header(0x10, 0))
        );
        assert_eq!(state.read(0x1c, 4).unwrap(), 0);
        assert_eq!(state.read(0x20, 4).unwrap(), 0xddcc_bbaa);
        assert_eq!(state.read(0x24, 4).unwrap(), 0);
        assert_eq!(state.read(0x4, 4).unwrap(), 1);

        // CLOCK_RATE_SET for an allowed, unprotected clock id 4.
        write_request(&state, 0x14, 5, &[0, 4, 1_800_000_000, 0]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Return([0, 0, 0, 0])
        );
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 2);

        // Protected clock id 5 is denied even though it is in the guest list,
        // and the rejected request releases the emulated channel again.
        state.write(0x4, 4, 0).unwrap();
        write_request(&state, 0x14, 5, &[0, 5, 1_800_000_000, 0]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Denied
        );
        assert_eq!(state.read(0x4, 4).unwrap(), 1);
        // Clock id 6 is not on this guest's whitelist.
        write_request(&state, 0x14, 5, &[0, 6, 1_800_000_000, 0]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Denied
        );
        // Unknown protocol / async message / wrong message id are rejected.
        write_request(&state, 0x16, 0, &[]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Denied
        );
        write_request(&state, 0x14, 0x40, &[]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::InvalidParameter
        );
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 2);

        // Malicious length or header never reaches the proxy.
        state.write(0x14, 4, 3).unwrap();
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::InvalidParameter
        );
        state.write(0x14, 4, 0x1000).unwrap();
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::InvalidParameter
        );
        state.write(0x14, 4, 4).unwrap();
        state
            .write(0x18, 4, u64::from(message_header(0x14, 3)))
            .unwrap();
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::InvalidParameter
        );
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            state.read(0x100, 4),
            Err(DeviceError::OutOfRange { addr: 0x100 })
        );
        assert!(state.write(0x1fc, 4, 0).is_err());
    }

    #[test]
    fn scmi_guest_proxy_allows_guest_assigned_storage_clock() {
        let _guard = test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let proxy = FakeProxy::status_only();
        let state = ScmiGuestState::new(1, channel(), proxy.clone(), std::vec![0x09, 0x17]);
        let request_run = run(1, 1, 1);
        state.write(0x4, 4, 0).unwrap();
        write_request(&state, 0x14, 7, &[0x17, 1]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Return([0, 0, 0, 0])
        );
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.read(0x18, 4).unwrap(),
            u64::from(message_header(0x14, 7))
        );
        assert_eq!(state.read(0x1c, 4).unwrap(), 0);
    }

    #[test]
    fn scmi_guest_proxy_filters_discovery_and_rejects_agent_probe() {
        let _guard = test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let proxy = FakeProxy::with_response(std::vec![0, 0, 0, 0, 0x18, 0, 1, 0]);
        let state = ScmiGuestState::new(1, channel(), proxy, std::vec![4, 6]);
        let request_run = run(1, 1, 1);
        write_request(&state, 0x14, 1, &[]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Return([0, 0, 0, 0])
        );
        // Allowed clock ids 4 and 6 bound the advertised Clock protocol count
        // to 7, and async capability is cleared for the synchronous-only proxy.
        assert_eq!(state.read(0x20, 4).unwrap(), 7);
        // BASE_DISCOVER_AGENT is not part of the mediated discovery surface.
        write_request(&state, 0x10, 7, &[]);
        assert_eq!(
            state.call(request_run, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Denied
        );
    }

    #[test]
    fn scmi_guest_proxy_checks_channel_owner_and_serializes_concurrent_calls() {
        let _guard = test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let proxy = FakeProxy::status_only();
        let state = Arc::new(ScmiGuestState::new(
            1,
            channel(),
            proxy.clone(),
            std::vec![4],
        ));
        write_request(&state, 0x10, 2, &[0x14]);
        let owner_run = run(1, 1, 1);
        assert_eq!(
            state.call(owner_run, 0, FUNCTION_ID + 1, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::NotSupported
        );
        assert_eq!(
            state.call(run(2, 1, 1), 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Denied
        );
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 0);

        let start = Arc::new(std::sync::Barrier::new(4));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let state = state.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    state.call(owner_run, 0, FUNCTION_ID, [FUNCTION_ID; 8])
                })
            })
            .collect();
        for thread in threads {
            assert_eq!(
                thread.join().unwrap(),
                FirmwareCallOutcome::Return([0, 0, 0, 0])
            );
        }
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 4);
        assert_eq!(proxy.max_active.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn scmi_failure_completion_and_following_request_keep_channel_window() {
        let _guard = test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let proxy = FakeProxy::status_only();
        proxy.fail_next.store(true, Ordering::SeqCst);
        let state = ScmiGuestState::new(1, channel(), proxy.clone(), std::vec![0x17]);
        let owner = run(1, 1, 1);

        state.write(0x4, 4, 0).unwrap();
        write_request(&state, 0x14, 7, &[0x17, 1]);
        assert_eq!(
            state.call(owner, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Denied
        );
        assert_eq!(state.read(0x4, 4).unwrap(), 1);
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 1);

        // The failed transaction finished its channel release before this
        // request began, so the new response and channel status survive.
        state.write(0x4, 4, 0).unwrap();
        write_request(&state, 0x14, 7, &[0x17, 1]);
        assert_eq!(
            state.call(owner, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::Return([0, 0, 0, 0])
        );
        assert_eq!(state.read(0x4, 4).unwrap(), 1);
        assert_eq!(state.read(0x14, 4).unwrap(), 8);
        assert_eq!(
            state.read(0x18, 4).unwrap(),
            u64::from(message_header(0x14, 7))
        );
        assert_eq!(state.read(0x1c, 4).unwrap(), 0);
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 2);

        // A malformed request also releases the channel under the same lock
        // and leaves the next valid transaction intact.
        state.write(0x4, 4, 0).unwrap();
        state.write(0x14, 4, 4).unwrap();
        state
            .write(0x18, 4, u64::from(message_header(0x14, 7)))
            .unwrap();
        assert_eq!(
            state.call(owner, 0, FUNCTION_ID, [FUNCTION_ID; 8]),
            FirmwareCallOutcome::InvalidParameter
        );
        assert_eq!(state.read(0x4, 4).unwrap(), 1);
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn scmi_failed_and_following_calls_are_serialized_by_one_transaction() {
        let _guard = test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let proxy = FakeProxy::status_only();
        proxy.fail_next.store(true, Ordering::SeqCst);
        let state = Arc::new(ScmiGuestState::new(
            1,
            channel(),
            proxy.clone(),
            std::vec![0x17],
        ));
        let owner = run(1, 1, 1);
        state.write(0x4, 4, 0).unwrap();
        write_request(&state, 0x14, 7, &[0x17, 1]);
        let gate = Arc::new(std::sync::Barrier::new(3));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let state = state.clone();
                let gate = gate.clone();
                std::thread::spawn(move || {
                    gate.wait();
                    state.call(owner, 0, FUNCTION_ID, [FUNCTION_ID; 8])
                })
            })
            .collect();
        gate.wait();
        let mut failed = 0;
        let mut succeeded = 0;
        for thread in threads {
            match thread.join().unwrap() {
                FirmwareCallOutcome::Denied => failed += 1,
                FirmwareCallOutcome::Return(registers) => {
                    assert_eq!(registers, [0, 0, 0, 0]);
                    succeeded += 1;
                }
                other => panic!("unexpected outcome: {other:?}"),
            }
        }
        assert_eq!((failed, succeeded), (1, 1));
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 2);
        assert_eq!(proxy.max_active.load(Ordering::SeqCst), 1);
        assert_eq!(state.read(0x4, 4).unwrap(), 1);
        assert_eq!(state.read(0x14, 4).unwrap(), 8);
        assert_eq!(state.read(0x1c, 4).unwrap(), 0);
    }

    #[test]
    fn scmi_failed_completion_blocks_next_request_window_rewrite() {
        let _guard = test_serial_guard();
        rdif_cpufreq::native::reset_host_state_for_test();
        let proxy = FakeProxy::status_only();
        proxy.fail_next.store(true, Ordering::SeqCst);
        let state = Arc::new(ScmiGuestState::new(
            1,
            channel(),
            proxy.clone(),
            std::vec![0x17],
        ));
        let owner = run(1, 1, 1);
        state.write(0x4, 4, 0).unwrap();
        write_request(&state, 0x14, 7, &[0x17, 1]);

        let hook_entered = Arc::new(std::sync::Barrier::new(2));
        let hook_release = Arc::new(std::sync::Barrier::new(2));
        let entered_thread = hook_entered.clone();
        let release_thread = hook_release.clone();
        state.set_after_transaction_hook(Some(Arc::new(move || {
            entered_thread.wait();
            release_thread.wait();
        })));

        let failing_state = state.clone();
        let failing =
            std::thread::spawn(move || failing_state.call(owner, 0, FUNCTION_ID, [FUNCTION_ID; 8]));
        hook_entered.wait();
        state.set_after_transaction_hook(None);

        let next_state = state.clone();
        let (attempted, observed) = std::sync::mpsc::channel();
        let next_request = std::thread::spawn(move || {
            attempted.send(next_state.is_buffer_locked()).unwrap();
            next_state.write(0x4, 4, 0).unwrap();
            write_request(&next_state, 0x10, 0, &[]);
            next_state.call(owner, 0, FUNCTION_ID, [FUNCTION_ID; 8])
        });
        let blocked = observed.recv_timeout(std::time::Duration::from_secs(2));
        hook_release.wait();

        assert_eq!(failing.join().unwrap(), FirmwareCallOutcome::Denied);
        assert_eq!(
            next_request.join().unwrap(),
            FirmwareCallOutcome::Return([0, 0, 0, 0])
        );
        assert_eq!(
            blocked,
            Ok(true),
            "next writer must find the transaction locked"
        );
        assert_eq!(state.read(0x4, 4).unwrap(), 1);
        assert_eq!(state.read(0x14, 4).unwrap(), 8);
        assert_eq!(
            state.read(0x18, 4).unwrap(),
            u64::from(message_header(0x10, 0))
        );
        assert_eq!(state.read(0x1c, 4).unwrap(), 0);
        assert_eq!(proxy.calls.load(Ordering::SeqCst), 2);
    }
}
