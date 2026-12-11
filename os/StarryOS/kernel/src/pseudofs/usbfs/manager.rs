use alloc::{collections::BTreeMap, sync::Arc, vec, vec::Vec};
use core::{
    cell::Cell,
    future::poll_fn,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
};

use ax_std::os::arceos::task::sync::WaitQueue;
use crab_usb::{
    Device, DeviceInfo, EndpointHandle, InterfaceSession, ProbeChanges,
    usb_if::{
        endpoint::{RequestId, TransferCompletion, TransferRequest},
        err::{TransferError, USBError},
        host::{ControlSetup, hub::Speed},
        transfer::{Direction, Recipient, Request, RequestType},
    },
};
use rdrive::DeviceId as RDriveDeviceId;

use super::{
    descriptor::{
        USBDEVFS_BULK, USBDEVFS_CAP_BULK_CONTINUATION, USBDEVFS_CLAIMINTERFACE,
        USBDEVFS_CLEAR_HALT, USBDEVFS_CONNECTINFO, USBDEVFS_CONTROL, USBDEVFS_GET_CAPABILITIES,
        USBDEVFS_RELEASEINTERFACE, USBDEVFS_RESET, USBDEVFS_SETCONFIGURATION,
        USBDEVFS_SETINTERFACE, UsbDeviceSnapshot, UsbdevfsConnectInfo, read_usbdevfs_bulktransfer,
        read_usbdevfs_ctrltransfer, read_usbdevfs_setinterface, read_usbdevfs_u32,
        root_hub_snapshot, snapshot_probed_device,
    },
    irq::{self, PendingUsbIrqSlot},
    refresh::{HostRefreshCursor, HostRefreshState, RefreshRetryBackoff},
};
use crate::{
    Errno, StarryError, StarryResult,
    mm::{VmMutPtr, vm_load, vm_write_slice},
    sync::{Mutex, RawSpinLock},
    task::future::IrqNotify,
};

const ROOT_HUB_STABLE_DEVICE_ID: usize = usize::MAX;
const USB_REQ_GET_DESCRIPTOR: u8 = 0x06;
const USB_REQ_GET_CONFIGURATION: u8 = 0x08;
const USB_DT_DEVICE: u16 = 0x01;
const USB_DT_CONFIG: u16 = 0x02;
const USBFS_REFRESH_BATCH_LIMIT: usize = 64;

pub(super) struct UsbHostState {
    pub(super) device_id: RDriveDeviceId,
    pub(super) bus_num: u8,
    pub(super) root_hub_speed: Speed,
    pub(super) refresh: HostRefreshState,
    pub(super) next_device_num: u8,
    pub(super) stable_id_to_device_num: BTreeMap<usize, u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RefreshBatchOutcome {
    Idle,
    More,
    Retry,
}

#[derive(Default)]
struct UsbFsState {
    hosts: Vec<UsbHostState>,
    devices: BTreeMap<UsbStableId, UsbDeviceRecord>,
    refresh_cursor: HostRefreshCursor,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct UsbStableId {
    host_device_id: RDriveDeviceId,
    device_id: usize,
}

struct UsbDeviceRecord {
    host_device_id: RDriveDeviceId,
    snapshot: UsbDeviceSnapshot,
    present: bool,
    unopened_info: Option<DeviceInfo>,
    live_device: Option<Arc<LiveDeviceState>>,
    open_count: usize,
    openable: bool,
    synthetic: bool,
    next_session_id: u64,
    generation: u64,
}

struct LiveInterfaceSession {
    owner: u64,
    driver_name: Option<&'static str>,
    session: InterfaceSession,
}

fn check_control_access(
    interfaces: &BTreeMap<u8, LiveInterfaceSession>,
    session_id: u64,
    setup: &ControlSetup,
) -> StarryResult<()> {
    if matches!(setup.request_type, RequestType::Vendor) {
        return Ok(());
    }
    let claimed = match setup.recipient {
        Recipient::Interface => interfaces.get(&(setup.index as u8)),
        Recipient::Endpoint if setup.index as u8 & 0x0f != 0 => interfaces
            .values()
            .find(|claimed| claimed.session.endpoint(setup.index as u8).is_ok()),
        _ => return Ok(()),
    };
    match claimed {
        Some(claimed) if claimed.owner == session_id => Ok(()),
        Some(_) => Err(StarryError::ResourceBusy),
        None => Err(StarryError::OperationNotPermitted),
    }
}

pub(crate) struct LiveDeviceState {
    device: Mutex<Device>,
    interfaces: Mutex<BTreeMap<u8, LiveInterfaceSession>>,
}

pub(super) struct IsoTransferResult {
    pub(super) actual_length: usize,
}

pub(crate) struct SubmittedTransfer {
    pub(crate) inner: SubmittedTransferInner,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SubmittedTransferQueue {
    Endpoint(usize),
    Control(usize),
}

pub(crate) enum SubmittedTransferInner {
    Endpoint {
        endpoint: EndpointHandle,
        request_id: RequestId,
    },
    Control {
        live_device: Arc<LiveDeviceState>,
        request_id: RequestId,
    },
}

impl Clone for SubmittedTransfer {
    fn clone(&self) -> Self {
        let inner = match &self.inner {
            SubmittedTransferInner::Endpoint {
                endpoint,
                request_id,
            } => SubmittedTransferInner::Endpoint {
                endpoint: endpoint.clone(),
                request_id: *request_id,
            },
            SubmittedTransferInner::Control {
                live_device,
                request_id,
            } => SubmittedTransferInner::Control {
                live_device: live_device.clone(),
                request_id: *request_id,
            },
        };
        Self { inner }
    }
}

impl SubmittedTransfer {
    pub(super) fn queue_key(&self) -> SubmittedTransferQueue {
        match &self.inner {
            SubmittedTransferInner::Endpoint { endpoint, .. } => {
                SubmittedTransferQueue::Endpoint(endpoint.info().address.raw() as usize)
            }
            SubmittedTransferInner::Control { live_device, .. } => {
                SubmittedTransferQueue::Control(Arc::as_ptr(live_device) as usize)
            }
        }
    }

    pub(super) fn try_reclaim(&self) -> StarryResult<Option<TransferCompletion>> {
        match &self.inner {
            SubmittedTransferInner::Endpoint {
                endpoint,
                request_id,
            } => endpoint.reclaim(*request_id).map_err(map_transfer_error),
            SubmittedTransferInner::Control {
                live_device,
                request_id,
            } => live_device
                .device
                .lock()
                .ctrl_ep_mut()
                .reclaim(*request_id)
                .map_err(map_transfer_error),
        }
    }

    pub(super) fn poll_reclaim(
        &self,
        cx: &mut Context<'_>,
    ) -> Poll<StarryResult<TransferCompletion>> {
        let result = match &self.inner {
            SubmittedTransferInner::Endpoint {
                endpoint,
                request_id,
            } => endpoint.poll_request(*request_id, cx),
            SubmittedTransferInner::Control {
                live_device,
                request_id,
            } => live_device
                .device
                .lock()
                .ctrl_ep_mut()
                .poll_request(*request_id, cx),
        };
        match result {
            Poll::Ready(result) => Poll::Ready(result.map_err(map_transfer_error)),
            Poll::Pending => Poll::Pending,
        }
    }

    pub(super) fn cancel(&self) -> StarryResult<()> {
        match &self.inner {
            SubmittedTransferInner::Endpoint {
                endpoint,
                request_id,
            } => endpoint.cancel(*request_id).map_err(map_transfer_error),
            SubmittedTransferInner::Control {
                live_device,
                request_id,
            } => live_device
                .device
                .lock()
                .ctrl_ep_mut()
                .cancel(*request_id)
                .map_err(map_transfer_error),
        }
    }
}

fn wait_endpoint(
    endpoint: EndpointHandle,
    request: TransferRequest,
) -> StarryResult<TransferCompletion> {
    let request_id = endpoint.submit(request).map_err(map_transfer_error)?;
    crate::task::future::block_on(poll_fn(|cx| match endpoint.poll_request(request_id, cx) {
        Poll::Ready(result) => Poll::Ready(result.map_err(map_transfer_error)),
        Poll::Pending => Poll::Pending,
    }))
}

fn wait_control(
    live_device: Arc<LiveDeviceState>,
    request: TransferRequest,
) -> StarryResult<TransferCompletion> {
    let request_id = live_device
        .device
        .lock()
        .ctrl_ep_mut()
        .submit(request)
        .map_err(map_transfer_error)?;
    crate::task::future::block_on(poll_fn(|cx| {
        match live_device
            .device
            .lock()
            .ctrl_ep_mut()
            .poll_request(request_id, cx)
        {
            Poll::Ready(result) => Poll::Ready(result.map_err(map_transfer_error)),
            Poll::Pending => Poll::Pending,
        }
    }))
}

pub(super) struct UsbFsManager {
    state: RawSpinLock<UsbFsState>,
    open_lock: Mutex<()>,
    usb_activity: UsbActivity,
    irq_notify: IrqNotify,
    next_connect_generation: AtomicU64,
}

struct UsbActivity {
    seq: AtomicU64,
    waiters: WaitQueue,
}

impl UsbActivity {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            waiters: WaitQueue::new(),
        }
    }
}

pub(super) struct UsbDeviceLease {
    manager: Arc<UsbFsManager>,
    stable_id: UsbStableId,
    session_id: u64,
    driver_name: Option<&'static str>,
    generation: u64,
}

impl UsbDeviceLease {
    fn ensure_current(&self) -> StarryResult<()> {
        let state = self.manager.state.lock_irqsave();
        if state
            .devices
            .get(&self.stable_id)
            .is_some_and(|record| record.present && record.generation == self.generation)
        {
            Ok(())
        } else {
            Err(StarryError::NoSuchDevice)
        }
    }

    pub(super) fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        self.ensure_current()?;
        self.manager
            .opened_device_ioctl(current, self.stable_id, self.session_id, cmd, arg)
    }

    pub(super) fn claim_interface(&self, interface: u8, alternate: u8) -> StarryResult<()> {
        self.ensure_current()?;
        self.manager.live_claim_interface(
            self.stable_id,
            self.session_id,
            self.driver_name,
            interface,
            alternate,
        )
    }

    pub(super) fn set_configuration(&self, configuration: u8) -> StarryResult<()> {
        self.ensure_current()?;
        self.manager
            .live_set_configuration(self.stable_id, configuration)
    }

    pub(super) fn bulk_in(&self, endpoint: u8, data: &mut [u8]) -> StarryResult<usize> {
        self.ensure_current()?;
        self.manager
            .live_bulk_in(self.stable_id, self.session_id, endpoint, data)
    }

    pub(super) fn bulk_out(&self, endpoint: u8, data: &[u8]) -> StarryResult<usize> {
        self.ensure_current()?;
        self.manager
            .live_bulk_out(self.stable_id, self.session_id, endpoint, data)
    }

    pub(super) fn interrupt_in(&self, endpoint: u8, data: &mut [u8]) -> StarryResult<usize> {
        self.ensure_current()?;
        self.manager
            .live_interrupt_in(self.stable_id, self.session_id, endpoint, data)
    }

    pub(super) fn interrupt_out(&self, endpoint: u8, data: &[u8]) -> StarryResult<usize> {
        self.ensure_current()?;
        self.manager
            .live_interrupt_out(self.stable_id, self.session_id, endpoint, data)
    }

    pub(super) fn iso_in(
        &self,
        endpoint: u8,
        data: &mut [u8],
        packet_lengths: &[usize],
    ) -> StarryResult<IsoTransferResult> {
        self.ensure_current()?;
        self.manager.live_iso_in(
            self.stable_id,
            self.session_id,
            endpoint,
            data,
            packet_lengths,
        )
    }

    pub(super) fn iso_out(
        &self,
        endpoint: u8,
        data: &[u8],
        packet_lengths: &[usize],
    ) -> StarryResult<usize> {
        self.ensure_current()?;
        self.manager.live_iso_out(
            self.stable_id,
            self.session_id,
            endpoint,
            data,
            packet_lengths,
        )
    }

    pub(super) fn submit_endpoint_transfer(
        &self,
        endpoint: u8,
        request: TransferRequest,
    ) -> StarryResult<SubmittedTransfer> {
        self.ensure_current()?;
        self.manager.live_submit_endpoint_transfer(
            self.stable_id,
            self.session_id,
            endpoint,
            request,
        )
    }

    pub(super) fn submit_control_transfer(
        &self,
        request: TransferRequest,
    ) -> StarryResult<SubmittedTransfer> {
        self.ensure_current()?;
        self.manager
            .live_submit_control_transfer(self.stable_id, self.session_id, request)
    }

    pub(super) fn control_transfer(
        &self,
        b_request_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        data: &mut [u8],
    ) -> StarryResult<usize> {
        self.ensure_current()?;
        let setup = control_setup_from_raw(b_request_type, b_request, w_value, w_index);
        self.manager.live_control_transfer(
            self.stable_id,
            self.session_id,
            b_request_type,
            setup,
            data,
        )
    }

    pub(super) fn release_interface(&self, interface: u8) -> StarryResult<()> {
        self.ensure_current()?;
        self.manager
            .live_release_interface(self.stable_id, self.session_id, interface)
    }

    pub(super) fn clear_halt(&self, endpoint: u8) -> StarryResult<()> {
        self.ensure_current()?;
        self.manager
            .live_clear_halt(self.stable_id, self.session_id, endpoint)
    }
}

impl Drop for UsbDeviceLease {
    fn drop(&mut self) {
        self.manager
            .release_device(self.stable_id, self.session_id, self.generation);
    }
}

impl UsbFsManager {
    pub(super) fn new(hosts: Vec<UsbHostState>) -> Self {
        let mut hosts = hosts;
        let mut devices = BTreeMap::new();
        for host in &mut hosts {
            host.next_device_num = host.next_device_num.max(2);
            devices.insert(
                UsbStableId {
                    host_device_id: host.device_id,
                    device_id: ROOT_HUB_STABLE_DEVICE_ID,
                },
                UsbDeviceRecord {
                    host_device_id: host.device_id,
                    snapshot: root_hub_snapshot(host.bus_num, host.root_hub_speed),
                    present: true,
                    unopened_info: None,
                    live_device: None,
                    open_count: 0,
                    openable: false,
                    synthetic: true,
                    next_session_id: 1,
                    generation: 0,
                },
            );
        }

        Self {
            state: RawSpinLock::new(UsbFsState {
                hosts,
                devices,
                refresh_cursor: HostRefreshCursor::default(),
            }),
            open_lock: Mutex::new(()),
            usb_activity: UsbActivity::new(),
            irq_notify: IrqNotify::new(),
            next_connect_generation: AtomicU64::new(1),
        }
    }

    pub(super) fn notify_usb_activity_from_irq(&self) {
        self.usb_activity.seq.fetch_add(1, Ordering::AcqRel);
        self.irq_notify.notify_irq();
    }

    pub(super) fn notify_refresh(&self) {
        self.irq_notify.notify();
    }

    pub(super) fn usb_activity_seq(&self) -> u64 {
        self.usb_activity.seq.load(Ordering::Acquire)
    }

    pub(super) fn notify_urb_workers(&self) {
        // Submit and close publish their state before advancing this generation.
        self.usb_activity.seq.fetch_add(1, Ordering::AcqRel);
        self.usb_activity.waiters.notify_all();
    }

    pub(super) fn wait_for_usb_activity(&self, observed: u64, ready: impl Fn() -> bool) {
        self.usb_activity
            .waiters
            .wait_until(|| self.usb_activity_seq() != observed || ready());
    }

    pub(super) fn has_hosts(&self) -> bool {
        self.state
            .lock_irqsave()
            .hosts
            .iter()
            .any(|host| host.refresh.is_enabled())
    }

    fn fold_pending_topology_events(&self) {
        let mut state = self.state.lock_irqsave();
        for host in &mut state.hosts {
            if irq::take_dirty_for_device(host.device_id) {
                host.refresh.mark_dirty();
            }
        }
    }

    fn take_refresh_candidate(&self) -> Option<(RDriveDeviceId, u8)> {
        let mut state = self.state.lock_irqsave();
        let UsbFsState {
            hosts,
            devices,
            refresh_cursor,
        } = &mut *state;
        let host_index = refresh_cursor.claim_next(hosts.len(), |host_index| {
            let device_id = hosts[host_index].device_id;
            let host_is_open = devices
                .values()
                .any(|record| record.host_device_id == device_id && record.open_count > 0);
            if host_is_open {
                return false;
            }
            hosts[host_index].refresh.begin_probe()
        })?;
        let host = &hosts[host_index];
        Some((host.device_id, host.bus_num))
    }

    fn defer_host_refresh(&self, device_id: RDriveDeviceId) {
        let mut state = self.state.lock_irqsave();
        if let Some(host) = state
            .hosts
            .iter_mut()
            .find(|host| host.device_id == device_id)
        {
            host.refresh.defer_probe();
        }
    }

    fn finish_host_refresh(&self, device_id: RDriveDeviceId) {
        let dirty_after_probe = irq::take_dirty_for_device(device_id);
        let mut state = self.state.lock_irqsave();
        let Some(host) = state
            .hosts
            .iter_mut()
            .find(|host| host.device_id == device_id)
        else {
            return;
        };
        if dirty_after_probe {
            host.refresh.mark_dirty();
        }
        host.refresh.finish_probe();
    }

    fn disable_missing_host(&self, device_id: RDriveDeviceId) {
        let mut state = self.state.lock_irqsave();
        if let Some(host) = state
            .hosts
            .iter_mut()
            .find(|host| host.device_id == device_id)
        {
            host.refresh.disable();
        }

        let disconnected = state
            .devices
            .values_mut()
            .filter(|record| record.host_device_id == device_id)
            .filter_map(|record| {
                record.present = false;
                record.openable = false;
                record.unopened_info = None;
                record.live_device.take()
            })
            .collect::<Vec<_>>();
        state
            .devices
            .retain(|_, record| record.host_device_id != device_id || record.open_count != 0);
        drop(state);
        for live_device in disconnected {
            let _ = crate::task::future::block_on(live_device.device.lock().disconnect());
        }
    }

    fn has_runnable_refresh(&self) -> bool {
        let state = self.state.lock_irqsave();
        state.hosts.iter().any(|host| {
            host.refresh.is_queued()
                && !state
                    .devices
                    .values()
                    .any(|record| record.host_device_id == host.device_id && record.open_count > 0)
        })
    }

    fn queue_host_refresh(&self, device_id: RDriveDeviceId) {
        {
            let mut state = self.state.lock_irqsave();
            let Some(host) = state
                .hosts
                .iter_mut()
                .find(|host| host.device_id == device_id)
            else {
                return;
            };
            host.refresh.mark_dirty();
        }
        self.notify_refresh();
    }

    fn begin_initial_probe(&self, device_id: RDriveDeviceId) {
        // The first probe is unconditional, so notifications observed before
        // it starts are covered by that probe rather than scheduling a second
        // pass.
        irq::take_dirty_for_device(device_id);
        let mut state = self.state.lock_irqsave();
        if let Some(host) = state
            .hosts
            .iter_mut()
            .find(|host| host.device_id == device_id)
        {
            debug_assert!(host.refresh.begin_probe());
        }
    }

    fn finish_initial_probe(&self, device_id: RDriveDeviceId) {
        let dirty_during_probe = irq::take_dirty_for_device(device_id);
        let mut state = self.state.lock_irqsave();
        if let Some(host) = state
            .hosts
            .iter_mut()
            .find(|host| host.device_id == device_id)
        {
            if dirty_during_probe {
                host.refresh.mark_dirty();
            }
            host.refresh.finish_initial_probe();
        }
    }

    fn service_refresh_batch(&self) -> RefreshBatchOutcome {
        self.fold_pending_topology_events();

        for _ in 0..USBFS_REFRESH_BATCH_LIMIT {
            // Device opens and topology probes mutate the same host controller
            // state. This sleeping mutex serializes those USBFS operations,
            // while try_lock below avoids spinning behind an external owner.
            let _host_access = self.open_lock.lock();
            self.fold_pending_topology_events();
            let Some((device_id, bus_num)) = self.take_refresh_candidate() else {
                return RefreshBatchOutcome::Idle;
            };

            let host = match rdrive::get::<ax_driver::usb::PlatformUsbHost>(device_id) {
                Ok(host) => host,
                Err(err) => {
                    warn!(
                        "usbfs: failed to reacquire USB host {:?}: {err:?}",
                        device_id
                    );
                    irq::disable_device(device_id);
                    self.disable_missing_host(device_id);
                    irq::free_device_irq(device_id);
                    continue;
                }
            };
            let mut guard = match host.try_lock() {
                Ok(guard) => guard,
                Err(
                    rdrive::GetDeviceError::UsedByOthers(_) | rdrive::GetDeviceError::UsedByUnknown,
                ) => {
                    self.defer_host_refresh(device_id);
                    return RefreshBatchOutcome::Retry;
                }
                Err(err) => {
                    warn!("usbfs: failed to lock USB host {:?}: {err:?}", device_id);
                    irq::disable_device(device_id);
                    self.disable_missing_host(device_id);
                    irq::free_device_irq(device_id);
                    continue;
                }
            };

            let probe_result = crate::task::future::block_on(guard.host_mut().probe_devices());
            drop(guard);
            match probe_result {
                Ok(devices) => {
                    self.apply_probe_results(device_id, bus_num, devices);
                    self.finish_host_refresh(device_id);
                }
                Err(err) => {
                    warn!("usbfs: refresh probe failed on bus {bus_num}: {err:?}");
                    self.defer_host_refresh(device_id);
                    return RefreshBatchOutcome::Retry;
                }
            }
        }

        self.fold_pending_topology_events();
        if self.has_runnable_refresh() {
            RefreshBatchOutcome::More
        } else {
            RefreshBatchOutcome::Idle
        }
    }

    pub(super) fn bus_numbers(&self) -> Vec<u8> {
        let state = self.state.lock_irqsave();
        state
            .hosts
            .iter()
            .filter(|host| host.refresh.is_enabled())
            .map(|host| host.bus_num)
            .collect()
    }

    pub(super) fn device_numbers(&self, bus_num: u8) -> Vec<u8> {
        let state = self.state.lock_irqsave();
        state
            .devices
            .values()
            .filter(|record| record.present && record.snapshot.bus_num == bus_num)
            .map(|record| record.snapshot.device_num)
            .collect()
    }

    pub(super) fn device_snapshot(&self, bus_num: u8, device_num: u8) -> Option<UsbDeviceSnapshot> {
        self.device_snapshot_with_generation(bus_num, device_num)
            .map(|(snapshot, _)| snapshot)
    }

    pub(super) fn device_snapshot_with_generation(
        &self,
        bus_num: u8,
        device_num: u8,
    ) -> Option<(UsbDeviceSnapshot, u64)> {
        self.state
            .lock_irqsave()
            .devices
            .values()
            .find_map(|record| {
                (record.present
                    && record.snapshot.bus_num == bus_num
                    && record.snapshot.device_num == device_num)
                    .then(|| (record.snapshot.clone(), record.generation))
            })
    }

    #[cfg(feature = "uvc")]
    pub(super) fn snapshot_is_current(&self, snapshot: &super::UsbDeviceSnapshotInfo) -> bool {
        self.state.lock_irqsave().devices.values().any(|record| {
            record.present
                && record.generation == snapshot.generation
                && record.snapshot.bus_num == snapshot.bus_num
                && record.snapshot.device_num == snapshot.device_num
                && record.snapshot.descriptor_blob == snapshot.descriptor_blob
        })
    }

    pub(super) fn kernel_driver_name(
        &self,
        bus_num: u8,
        device_num: u8,
        generation: u64,
        interface: u8,
    ) -> Option<&'static str> {
        let live = self
            .state
            .lock_irqsave()
            .devices
            .values()
            .find_map(|record| {
                (record.present
                    && record.snapshot.bus_num == bus_num
                    && record.snapshot.device_num == device_num
                    && record.generation == generation)
                    .then(|| record.live_device.clone())
                    .flatten()
            });
        live.and_then(|device| {
            device
                .interfaces
                .lock()
                .get(&interface)
                .and_then(|session| session.driver_name)
        })
    }

    pub(super) fn acquire_device(
        self: &Arc<Self>,
        bus_num: u8,
        device_num: u8,
        driver_name: Option<&'static str>,
        expected_generation: Option<u64>,
    ) -> StarryResult<UsbDeviceLease> {
        let _open_guard = self.open_lock.lock();
        let stable_id = {
            let state = self.state.lock_irqsave();
            state
                .devices
                .iter()
                .find_map(|(stable_id, record)| {
                    (record.present
                        && record.snapshot.bus_num == bus_num
                        && record.snapshot.device_num == device_num)
                        .then_some((*stable_id, record.generation))
                })
                .ok_or(StarryError::NotFound)?
        };

        if expected_generation.is_some_and(|expected| expected != stable_id.1) {
            return Err(StarryError::NoSuchDevice);
        }
        let stable_id = stable_id.0;

        self.ensure_live_device(stable_id)?;

        let mut state = self.state.lock_irqsave();
        let record = state
            .devices
            .get_mut(&stable_id)
            .ok_or(StarryError::NotFound)?;
        if !record.present
            || expected_generation.is_some_and(|expected| expected != record.generation)
        {
            return Err(StarryError::NoSuchDevice);
        }
        let session_id = record.next_session_id;
        record.next_session_id = record.next_session_id.saturating_add(1).max(1);
        record.open_count = record.open_count.saturating_add(1);
        Ok(UsbDeviceLease {
            manager: self.clone(),
            stable_id,
            session_id,
            driver_name,
            generation: record.generation,
        })
    }

    fn opened_device_ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        stable_id: UsbStableId,
        session_id: u64,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        match cmd {
            USBDEVFS_CONTROL => self.handle_control(current, stable_id, session_id, arg),
            USBDEVFS_CONNECTINFO => {
                let snapshot = self.snapshot_by_id(stable_id)?;
                (arg as *mut UsbdevfsConnectInfo).vm_write(
                    current,
                    UsbdevfsConnectInfo {
                        devnum: snapshot.device_num as u32,
                        slow: 0,
                        _padding: [0; 3],
                    },
                )?;
                Ok(0)
            }
            USBDEVFS_GET_CAPABILITIES => {
                (arg as *mut u32).vm_write(current, USBDEVFS_CAP_BULK_CONTINUATION)?;
                Ok(0)
            }
            USBDEVFS_CLAIMINTERFACE | USBDEVFS_RELEASEINTERFACE => {
                let _ = read_usbdevfs_u32(current, arg)?;
                Err(crate::StarryError::Unsupported)
            }
            USBDEVFS_SETINTERFACE => {
                let _ = read_usbdevfs_setinterface(current, arg)?;
                Err(crate::StarryError::Unsupported)
            }
            USBDEVFS_BULK => {
                let bulk = read_usbdevfs_bulktransfer(current, arg)?;
                let len = bulk.len as usize;
                if len > 0 {
                    crate::mm::check_access(bulk.data as usize, len)?;
                }
                Err(StarryError::Unsupported)
            }
            USBDEVFS_SETCONFIGURATION | USBDEVFS_CLEAR_HALT => {
                let _ = read_usbdevfs_u32(current, arg)?;
                Err(crate::StarryError::Unsupported)
            }
            USBDEVFS_RESET => Err(StarryError::Unsupported),
            _ => Err(StarryError::Unsupported),
        }
    }

    pub(super) fn snapshot_device_ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        bus_num: u8,
        device_num: u8,
        generation: u64,
        cmd: u32,
        arg: usize,
    ) -> StarryResult<usize> {
        let (snapshot, current_generation) = self
            .device_snapshot_with_generation(bus_num, device_num)
            .ok_or(StarryError::NotFound)?;
        if current_generation != generation {
            return Err(StarryError::NoSuchDevice);
        }
        match cmd {
            USBDEVFS_CONTROL => snapshot_control_ioctl(current, &snapshot, arg),
            USBDEVFS_CONNECTINFO => {
                (arg as *mut UsbdevfsConnectInfo).vm_write(
                    current,
                    UsbdevfsConnectInfo {
                        devnum: snapshot.device_num as u32,
                        slow: 0,
                        _padding: [0; 3],
                    },
                )?;
                Ok(0)
            }
            USBDEVFS_GET_CAPABILITIES => {
                (arg as *mut u32).vm_write(current, USBDEVFS_CAP_BULK_CONTINUATION)?;
                Ok(0)
            }
            _ => Err(StarryError::Unsupported),
        }
    }

    fn apply_probe_results(&self, device_id: RDriveDeviceId, bus_num: u8, changes: ProbeChanges) {
        let ProbeChanges {
            connected: devices,
            disconnected,
        } = changes;
        let mut state = self.state.lock_irqsave();
        let Some(host_index) = state
            .hosts
            .iter()
            .position(|host| host.device_id == device_id)
        else {
            return;
        };

        let updates = {
            let host_state = &mut state.hosts[host_index];
            let mut updates = Vec::new();
            for device in devices {
                let stable_id = UsbStableId {
                    host_device_id: device_id,
                    device_id: device.id(),
                };
                let snapshot = snapshot_probed_device(
                    bus_num,
                    &mut host_state.next_device_num,
                    &mut host_state.stable_id_to_device_num,
                    &device,
                );
                let unopened_info = device.into_device_info();
                let openable = unopened_info.is_some();
                updates.push((stable_id, snapshot, unopened_info, openable));
            }
            updates
        };

        let disconnected_devices = disconnected
            .into_iter()
            .filter_map(|disconnected_id| {
                let stable_id = UsbStableId {
                    host_device_id: device_id,
                    device_id: disconnected_id,
                };
                let record = state.devices.get_mut(&stable_id)?;
                record.present = false;
                record.unopened_info = None;
                record.live_device.take()
            })
            .collect::<Vec<_>>();

        for (stable_id, snapshot, unopened_info, openable) in updates {
            let record = state
                .devices
                .entry(stable_id)
                .or_insert_with(|| UsbDeviceRecord {
                    host_device_id: device_id,
                    snapshot: snapshot.clone(),
                    present: true,
                    unopened_info: None,
                    live_device: None,
                    open_count: 0,
                    openable,
                    synthetic: false,
                    next_session_id: 1,
                    generation: self.next_connect_generation.fetch_add(1, Ordering::Relaxed),
                });
            if !record.present {
                record.generation = self.next_connect_generation.fetch_add(1, Ordering::Relaxed);
            }
            record.host_device_id = device_id;
            record.snapshot = snapshot;
            record.present = true;
            record.openable = openable;
            record.unopened_info = unopened_info;
        }
        drop(state);

        for live_device in disconnected_devices {
            let mut device = live_device.device.lock();
            if let Err(err) = crate::task::future::block_on(device.disconnect()) {
                warn!("usbfs: failed to quiesce disconnected USB device: {err:?}");
            }
        }
    }

    fn ensure_live_device(&self, stable_id: UsbStableId) -> crate::StarryResult<()> {
        enum OpenAction {
            Ready,
            Open {
                host_device_id: RDriveDeviceId,
                info: DeviceInfo,
                generation: u64,
            },
            QueueRefresh {
                host_device_id: RDriveDeviceId,
            },
        }

        let action = {
            let mut state = self.state.lock_irqsave();
            let record = state
                .devices
                .get_mut(&stable_id)
                .ok_or(crate::StarryError::NotFound)?;
            if !record.present {
                return Err(crate::StarryError::NoSuchDevice);
            }
            if record.live_device.is_some() {
                OpenAction::Ready
            } else if let Some(info) = record.unopened_info.take() {
                OpenAction::Open {
                    host_device_id: record.host_device_id,
                    info,
                    generation: record.generation,
                }
            } else if record.synthetic || !record.openable {
                return Err(crate::StarryError::Unsupported);
            } else if record.present {
                OpenAction::QueueRefresh {
                    host_device_id: record.host_device_id,
                }
            } else {
                return Err(crate::StarryError::NoSuchDevice);
            }
        };

        match action {
            OpenAction::Ready => Ok(()),
            OpenAction::Open {
                host_device_id,
                info,
                generation,
            } => {
                let mut live_device = match self.open_device(host_device_id, &info) {
                    Ok(device) => device,
                    Err(err) => {
                        let mut state = self.state.lock_irqsave();
                        if let Some(record) = state.devices.get_mut(&stable_id)
                            && record.present
                            && record.generation == generation
                            && record.live_device.is_none()
                            && record.unopened_info.is_none()
                        {
                            record.unopened_info = Some(info);
                        }
                        return Err(err);
                    }
                };
                let mut state = self.state.lock_irqsave();
                let record = state
                    .devices
                    .get_mut(&stable_id)
                    .ok_or(crate::StarryError::NotFound)?;
                if !record.present || record.generation != generation {
                    drop(state);
                    let _ = crate::task::future::block_on(live_device.disconnect());
                    return Err(crate::StarryError::NoSuchDevice);
                }
                record.live_device = Some(Arc::new(LiveDeviceState {
                    device: Mutex::new(live_device),
                    interfaces: Mutex::new(BTreeMap::new()),
                }));
                Ok(())
            }
            OpenAction::QueueRefresh { host_device_id } => {
                self.queue_host_refresh(host_device_id);
                Err(crate::StarryError::WouldBlock)
            }
        }
    }

    fn open_device(
        &self,
        host_device_id: RDriveDeviceId,
        info: &DeviceInfo,
    ) -> StarryResult<Device> {
        let host = rdrive::get::<ax_driver::usb::PlatformUsbHost>(host_device_id)
            .map_err(|_| crate::StarryError::NoSuchDevice)?;
        let mut guard = host.try_lock().map_err(|err| match err {
            rdrive::GetDeviceError::UsedByOthers(_) | rdrive::GetDeviceError::UsedByUnknown => {
                crate::StarryError::WouldBlock
            }
            rdrive::GetDeviceError::DeviceReleased | rdrive::GetDeviceError::NotFound => {
                crate::StarryError::NoSuchDevice
            }
            rdrive::GetDeviceError::TypeNotMatch => crate::StarryError::BadState,
        })?;
        crate::task::future::block_on(guard.host_mut().open_device(info)).map_err(|err| {
            warn!(
                "usbfs: failed to open live device on host {:?} for USB device id {}: {:?}",
                host_device_id,
                info.id(),
                err
            );
            map_usb_error(err)
        })
    }

    fn snapshot_by_id(&self, stable_id: UsbStableId) -> crate::StarryResult<UsbDeviceSnapshot> {
        self.state
            .lock_irqsave()
            .devices
            .get(&stable_id)
            .map(|record| record.snapshot.clone())
            .ok_or(StarryError::NotFound)
    }

    fn live_device_by_id(&self, stable_id: UsbStableId) -> StarryResult<Arc<LiveDeviceState>> {
        self.state
            .lock_irqsave()
            .devices
            .get(&stable_id)
            .and_then(|record| record.live_device.as_ref().cloned())
            .ok_or(StarryError::NoSuchDevice)
    }

    fn live_endpoint(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
    ) -> StarryResult<EndpointHandle> {
        let live_device = self.live_device_by_id(stable_id)?;
        live_device
            .interfaces
            .lock()
            .values()
            .filter(|claimed| claimed.owner == session_id)
            .find_map(|claimed| claimed.session.endpoint(endpoint).ok())
            .ok_or(StarryError::NotFound)
    }

    fn live_control_transfer(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        b_request_type: u8,
        setup: ControlSetup,
        data: &mut [u8],
    ) -> StarryResult<usize> {
        self.live_ensure_configured(stable_id)?;
        let live_device = self.live_device_by_id(stable_id)?;
        let interfaces = live_device.interfaces.lock();
        check_control_access(&interfaces, session_id, &setup)?;
        match direction_from_raw(b_request_type) {
            Direction::In => wait_control(
                live_device.clone(),
                TransferRequest::control_in(setup, data),
            )
            .map(|completion| completion.actual_length),
            Direction::Out => wait_control(
                live_device.clone(),
                TransferRequest::control_out(setup, data),
            )
            .map(|completion| completion.actual_length),
        }
    }

    fn live_clear_halt(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
    ) -> StarryResult<()> {
        self.live_ensure_configured(stable_id)?;
        let live_device = self.live_device_by_id(stable_id)?;
        let endpoint_handle = self.live_endpoint(stable_id, session_id, endpoint)?;

        clear_halt_then_reset(
            || {
                wait_control(
                    live_device,
                    TransferRequest::control_out(clear_halt_setup(endpoint), &[]),
                )
                .map(|_| ())
            },
            || {
                let reset = endpoint_handle.reset();
                crate::task::future::block_on(reset).map_err(map_transfer_error)
            },
        )
    }

    fn live_claim_interface(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        driver_name: Option<&'static str>,
        interface: u8,
        alternate: u8,
    ) -> StarryResult<()> {
        self.live_ensure_configured(stable_id)?;
        let live_device = self.live_device_by_id(stable_id)?;
        let mut interfaces = live_device.interfaces.lock();
        let mut device = live_device.device.lock();
        if let Some(claimed) = interfaces.get_mut(&interface) {
            if claimed.owner != session_id {
                return Err(StarryError::ResourceBusy);
            }
            return crate::task::future::block_on(
                claimed.session.set_alternate(&mut device, alternate),
            )
            .map_err(map_usb_error);
        }
        let session = crate::task::future::block_on(device.claim_interface(interface, alternate))
            .map_err(map_usb_error)?;
        interfaces.insert(
            interface,
            LiveInterfaceSession {
                owner: session_id,
                driver_name,
                session,
            },
        );
        Ok(())
    }

    fn live_ensure_configured(&self, stable_id: UsbStableId) -> StarryResult<()> {
        let live_device = self.live_device_by_id(stable_id)?;
        let mut device = live_device.device.lock();
        if crate::task::future::block_on(device.current_configuration_descriptor()).is_ok() {
            return Ok(());
        }

        let configuration_value = device
            .configurations()
            .first()
            .map(|config| config.configuration_value)
            .ok_or(crate::StarryError::NotFound)?;
        crate::task::future::block_on(device.set_configuration(configuration_value))
            .map_err(map_usb_error)
    }

    fn live_set_configuration(
        &self,
        stable_id: UsbStableId,
        configuration: u8,
    ) -> StarryResult<()> {
        let live_device = self.live_device_by_id(stable_id)?;
        let interfaces = live_device.interfaces.lock();
        // A usbfs file only knows its own claims. Reconfiguration must also
        // respect interfaces held by other files and kernel drivers.
        if !interfaces.is_empty() {
            return Err(StarryError::ResourceBusy);
        }
        let mut device = live_device.device.lock();
        crate::task::future::block_on(device.set_configuration(configuration))
            .map_err(map_usb_error)?;
        Ok(())
    }

    fn live_bulk_in(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
        data: &mut [u8],
    ) -> StarryResult<usize> {
        let endpoint = self.live_endpoint(stable_id, session_id, endpoint)?;
        wait_endpoint(endpoint, TransferRequest::bulk_in(data))
            .map(|completion| completion.actual_length)
    }

    fn live_bulk_out(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
        data: &[u8],
    ) -> StarryResult<usize> {
        let endpoint = self.live_endpoint(stable_id, session_id, endpoint)?;
        wait_endpoint(endpoint, TransferRequest::bulk_out(data))
            .map(|completion| completion.actual_length)
    }

    fn live_interrupt_in(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
        data: &mut [u8],
    ) -> StarryResult<usize> {
        let endpoint = self.live_endpoint(stable_id, session_id, endpoint)?;
        wait_endpoint(endpoint, TransferRequest::interrupt_in(data))
            .map(|completion| completion.actual_length)
    }

    fn live_interrupt_out(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
        data: &[u8],
    ) -> StarryResult<usize> {
        let endpoint = self.live_endpoint(stable_id, session_id, endpoint)?;
        wait_endpoint(endpoint, TransferRequest::interrupt_out(data))
            .map(|completion| completion.actual_length)
    }

    fn live_iso_in(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
        data: &mut [u8],
        packet_lengths: &[usize],
    ) -> StarryResult<IsoTransferResult> {
        let endpoint = self.live_endpoint(stable_id, session_id, endpoint)?;
        wait_endpoint(endpoint, TransferRequest::iso_in(data, packet_lengths)).map(|completion| {
            IsoTransferResult {
                actual_length: completion.actual_length,
            }
        })
    }

    fn live_iso_out(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
        data: &[u8],
        packet_lengths: &[usize],
    ) -> StarryResult<usize> {
        let endpoint = self.live_endpoint(stable_id, session_id, endpoint)?;
        wait_endpoint(endpoint, TransferRequest::iso_out(data, packet_lengths))
            .map(|completion| completion.actual_length)
    }

    fn live_submit_endpoint_transfer(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        endpoint: u8,
        request: TransferRequest,
    ) -> StarryResult<SubmittedTransfer> {
        let endpoint = self.live_endpoint(stable_id, session_id, endpoint)?;
        let request_id = endpoint.submit(request).map_err(map_transfer_error)?;
        Ok(SubmittedTransfer {
            inner: SubmittedTransferInner::Endpoint {
                endpoint,
                request_id,
            },
        })
    }

    fn live_submit_control_transfer(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        request: TransferRequest,
    ) -> StarryResult<SubmittedTransfer> {
        self.live_ensure_configured(stable_id)?;
        let live_device = self.live_device_by_id(stable_id)?;
        let interfaces = live_device.interfaces.lock();
        let TransferRequest::Control { setup, .. } = &request else {
            return Err(StarryError::InvalidInput);
        };
        check_control_access(&interfaces, session_id, setup)?;
        let request_id = live_device
            .device
            .lock()
            .ctrl_ep_mut()
            .submit(request)
            .map_err(map_transfer_error)?;
        Ok(SubmittedTransfer {
            inner: SubmittedTransferInner::Control {
                live_device: live_device.clone(),
                request_id,
            },
        })
    }

    fn live_release_interface(
        &self,
        stable_id: UsbStableId,
        session_id: u64,
        interface: u8,
    ) -> StarryResult<()> {
        let live_device = self.live_device_by_id(stable_id)?;
        let mut interfaces = live_device.interfaces.lock();
        let mut device = live_device.device.lock();
        let claimed = interfaces
            .get_mut(&interface)
            .ok_or(StarryError::InvalidInput)?;
        if claimed.owner != session_id {
            return Err(StarryError::ResourceBusy);
        }
        crate::task::future::block_on(claimed.session.release(&mut device))
            .map_err(map_usb_error)?;
        interfaces.remove(&interface);
        Ok(())
    }

    fn handle_control(
        &self,
        current: &crate::task::UserTaskRef,
        stable_id: UsbStableId,
        session_id: u64,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        let ctrl = read_usbdevfs_ctrltransfer(current, arg)?;
        let setup = control_setup_from_raw(
            ctrl.b_request_type,
            ctrl.b_request,
            ctrl.w_value,
            ctrl.w_index,
        );
        match direction_from_raw(ctrl.b_request_type) {
            Direction::In => {
                let mut data = vec![0; ctrl.w_length as usize];
                let actual = self.live_control_transfer(
                    stable_id,
                    session_id,
                    ctrl.b_request_type,
                    setup,
                    &mut data,
                )?;
                vm_write_slice(current, ctrl.data, &data[..actual])?;
                Ok(actual)
            }
            Direction::Out => {
                let mut data = vm_load(current, ctrl.data as *const u8, ctrl.w_length as usize)?;
                self.live_control_transfer(
                    stable_id,
                    session_id,
                    ctrl.b_request_type,
                    setup,
                    &mut data,
                )
            }
        }
    }

    fn release_device(&self, stable_id: UsbStableId, session_id: u64, generation: u64) {
        let should_notify_refresh = {
            let _open_guard = self.open_lock.lock();
            let live_device =
                self.state
                    .lock_irqsave()
                    .devices
                    .get(&stable_id)
                    .and_then(|record| {
                        if record.generation == generation {
                            record.live_device.clone()
                        } else {
                            None
                        }
                    });
            if let Some(live_device) = live_device {
                let mut interfaces = live_device.interfaces.lock();
                let owned = interfaces
                    .iter()
                    .filter_map(|(interface, claimed)| {
                        (claimed.owner == session_id).then_some(*interface)
                    })
                    .collect::<Vec<_>>();
                if !owned.is_empty() {
                    let mut device = live_device.device.lock();
                    for interface in owned {
                        let released = interfaces.get_mut(&interface).is_some_and(|claimed| {
                            crate::task::future::block_on(claimed.session.release(&mut device))
                                .is_ok()
                        });
                        if released {
                            interfaces.remove(&interface);
                        } else {
                            warn!(
                                "usbfs: could not release interface {interface} for session \
                                 {session_id}"
                            );
                        }
                    }
                }
            }
            let mut state = self.state.lock_irqsave();
            let Some(record) = state.devices.get_mut(&stable_id) else {
                return;
            };
            if record.open_count > 0 {
                record.open_count -= 1;
            }
            let last_lease_released = record.open_count == 0;
            let remove_absent_record = last_lease_released && !record.present;
            if remove_absent_record {
                state.devices.remove(&stable_id);
            }
            last_lease_released
        };
        if should_notify_refresh {
            self.notify_refresh();
        }
    }
}

pub(super) fn is_snapshot_control_ioctl(
    current: &crate::task::UserTaskRef,
    arg: usize,
) -> crate::StarryResult<bool> {
    let ctrl = read_usbdevfs_ctrltransfer(current, arg)?;
    Ok(matches!(
        (ctrl.b_request_type, ctrl.b_request, ctrl.w_value >> 8),
        (0x80, USB_REQ_GET_DESCRIPTOR, USB_DT_DEVICE)
            | (0x80, USB_REQ_GET_DESCRIPTOR, USB_DT_CONFIG)
            | (0x80, USB_REQ_GET_CONFIGURATION, _)
    ))
}

fn snapshot_control_ioctl(
    current: &crate::task::UserTaskRef,
    snapshot: &UsbDeviceSnapshot,
    arg: usize,
) -> crate::StarryResult<usize> {
    let ctrl = read_usbdevfs_ctrltransfer(current, arg)?;
    match (ctrl.b_request_type, ctrl.b_request, ctrl.w_value >> 8) {
        (0x80, USB_REQ_GET_DESCRIPTOR, USB_DT_DEVICE) => {
            let descriptor = &snapshot.descriptor_blob[..snapshot.descriptor_blob.len().min(18)];
            write_control_data(current, ctrl.data, ctrl.w_length as usize, descriptor)
        }
        (0x80, USB_REQ_GET_DESCRIPTOR, USB_DT_CONFIG) => {
            let config_index = (ctrl.w_value & 0xff) as usize;
            let config = snapshot_config_blob(snapshot, config_index)
                .ok_or(crate::StarryError::Unsupported)?;
            write_control_data(current, ctrl.data, ctrl.w_length as usize, config)
        }
        (0x80, USB_REQ_GET_CONFIGURATION, _) => {
            if ctrl.w_length == 0 {
                return Ok(0);
            }
            ctrl.data
                .vm_write(current, snapshot_active_configuration(snapshot))?;
            Ok(1)
        }
        _ => Err(StarryError::Unsupported),
    }
}

fn write_control_data(
    current: &crate::task::UserTaskRef,
    data: *mut u8,
    requested_len: usize,
    source: &[u8],
) -> crate::StarryResult<usize> {
    let len = source.len().min(requested_len);
    if len == 0 {
        return Ok(0);
    }
    vm_write_slice(current, data, &source[..len])?;
    Ok(len)
}

fn snapshot_active_configuration(snapshot: &UsbDeviceSnapshot) -> u8 {
    if snapshot.descriptor_blob.len() > 23
        && snapshot.descriptor_blob[18] == 9
        && snapshot.descriptor_blob[19] == 0x02
    {
        snapshot.descriptor_blob[23]
    } else {
        0
    }
}

fn snapshot_config_blob(snapshot: &UsbDeviceSnapshot, index: usize) -> Option<&[u8]> {
    let mut cursor = 18usize;
    let mut current_index = 0usize;
    while cursor + 9 <= snapshot.descriptor_blob.len() {
        let length = snapshot.descriptor_blob[cursor] as usize;
        let desc_type = snapshot.descriptor_blob[cursor + 1];
        if length == 0 {
            return None;
        }
        if desc_type != 0x02 {
            cursor = cursor.checked_add(length)?;
            continue;
        }
        let total_length = u16::from_le_bytes([
            snapshot.descriptor_blob[cursor + 2],
            snapshot.descriptor_blob[cursor + 3],
        ]) as usize;
        let end = cursor.checked_add(total_length)?;
        if end > snapshot.descriptor_blob.len() {
            return None;
        }
        if current_index == index {
            return Some(&snapshot.descriptor_blob[cursor..end]);
        }
        current_index += 1;
        cursor = end;
    }
    None
}

pub(super) fn usbfs_refresh_task(manager: Arc<UsbFsManager>) {
    let mut retry_backoff = RefreshRetryBackoff::default();
    loop {
        manager.irq_notify.wait();
        manager.usb_activity.waiters.notify_all();
        loop {
            match manager.service_refresh_batch() {
                RefreshBatchOutcome::Idle => {
                    retry_backoff.reset();
                    break;
                }
                RefreshBatchOutcome::More => {
                    retry_backoff.reset();
                    crate::task::yield_now();
                }
                RefreshBatchOutcome::Retry => {
                    crate::task::sleep(retry_backoff.next_delay());
                }
            }
        }
    }
}

fn run_host_initialization<C, D>(
    context: &mut C,
    enable_framework_action: impl FnOnce(&mut C) -> bool,
    initialize_controller: impl FnOnce(&mut C) -> bool,
    bootstrap_events: impl FnOnce(&mut C),
    probe_devices: impl FnOnce(&mut C) -> Option<D>,
    rollback_controller: impl Fn(&mut C),
    rollback_framework_action: impl Fn(&mut C),
) -> Option<D> {
    if !enable_framework_action(context) {
        return None;
    }
    if !initialize_controller(context) {
        rollback_framework_action(context);
        return None;
    }

    bootstrap_events(context);
    let devices = probe_devices(context);
    if devices.is_none() {
        rollback_controller(context);
        rollback_framework_action(context);
    }
    devices
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UsbHostInitFailureStage {
    Reacquire,
    Lock,
    FrameworkAction,
    ControllerInit,
    InitialProbe,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct UsbHostInitFailure {
    pub(super) device_id: RDriveDeviceId,
    pub(super) bus_num: u8,
    pub(super) stage: UsbHostInitFailureStage,
}

#[derive(Debug)]
pub(super) struct UsbHostInitReport {
    pub(super) initialized: usize,
    pub(super) failures: Vec<UsbHostInitFailure>,
}

pub(super) fn initialize_hosts(manager: &UsbFsManager) -> UsbHostInitReport {
    let hosts = {
        let state = manager.state.lock_irqsave();
        state
            .hosts
            .iter()
            .map(|host| (host.device_id, host.bus_num))
            .collect::<Vec<_>>()
    };

    let mut initialized = 0usize;
    let mut failed_device_ids = Vec::new();
    let mut failures = Vec::new();

    for (device_id, bus_num) in hosts {
        let host = match rdrive::get::<ax_driver::usb::PlatformUsbHost>(device_id) {
            Ok(host) => host,
            Err(err) => {
                warn!(
                    "usbfs: failed to reacquire USB host {:?} for init: {err:?}",
                    device_id
                );
                failed_device_ids.push(device_id);
                failures.push(UsbHostInitFailure {
                    device_id,
                    bus_num,
                    stage: UsbHostInitFailureStage::Reacquire,
                });
                continue;
            }
        };

        let mut guard = match host.lock() {
            Ok(guard) => guard,
            Err(err) => {
                warn!(
                    "usbfs: failed to lock USB host {:?} for init: {err:?}",
                    device_id
                );
                failed_device_ids.push(device_id);
                failures.push(UsbHostInitFailure {
                    device_id,
                    bus_num,
                    stage: UsbHostInitFailureStage::Lock,
                });
                continue;
            }
        };

        info!("usbfs: initializing host on bus {}", bus_num);
        let failure_stage = Cell::new(None);
        let devices = run_host_initialization(
            &mut guard,
            |_| {
                let enabled = irq::enable_device_irq(device_id);
                if !enabled {
                    warn!("usbfs: failed to enable framework IRQ for bus {bus_num}");
                    failure_stage.set(Some(UsbHostInitFailureStage::FrameworkAction));
                }
                enabled
            },
            |guard| match crate::task::future::block_on(guard.host_mut().init()) {
                Ok(()) => true,
                Err(err) => {
                    warn!("usbfs: failed to initialize USB host on bus {bus_num}: {err:?}");
                    failure_stage.set(Some(UsbHostInitFailureStage::ControllerInit));
                    false
                }
            },
            |_| {
                irq::bootstrap_device(device_id);
                manager.begin_initial_probe(device_id);
            },
            |guard| match crate::task::future::block_on(guard.host_mut().probe_devices()) {
                Ok(devices) => Some(devices),
                Err(err) => {
                    warn!("usbfs: initial probe failed on bus {bus_num}: {err:?}");
                    failure_stage.set(Some(UsbHostInitFailureStage::InitialProbe));
                    None
                }
            },
            |guard| {
                if let Err(err) = guard.disable_irq() {
                    warn!("usbfs: failed to roll back host IRQ on bus {bus_num}: {err:?}");
                }
            },
            |_| irq::disable_device(device_id),
        );
        let Some(devices) = devices else {
            failed_device_ids.push(device_id);
            failures.push(UsbHostInitFailure {
                device_id,
                bus_num,
                stage: failure_stage
                    .get()
                    .expect("failed host initialization must publish its stage"),
            });
            continue;
        };
        info!("usbfs: host on bus {} initialized", bus_num);
        initialized += 1;
        manager.apply_probe_results(device_id, bus_num, devices);
        manager.finish_initial_probe(device_id);
    }

    if !failed_device_ids.is_empty() {
        let mut state = manager.state.lock_irqsave();
        state
            .hosts
            .retain(|host| !failed_device_ids.contains(&host.device_id));
    }

    for device_id in failed_device_ids {
        irq::free_device_irq(device_id);
    }

    info!("usbfs: {} host(s) ready", initialized);
    UsbHostInitReport {
        initialized,
        failures,
    }
}

fn map_transfer_error(err: TransferError) -> StarryError {
    match err {
        TransferError::Timeout => StarryError::TimedOut,
        TransferError::Cancelled | TransferError::EndpointRevoked => {
            StarryError::from(Errno::ENOENT)
        }
        TransferError::Stall => StarryError::BrokenPipe,
        TransferError::QueueFull => StarryError::ResourceBusy,
        TransferError::InvalidEndpoint => StarryError::InvalidInput,
        TransferError::NoDevice | TransferError::Disconnected => StarryError::NoSuchDevice,
        TransferError::NotSupported => StarryError::Unsupported,
        TransferError::Other(_) => StarryError::Io,
    }
}

fn map_usb_error(err: USBError) -> StarryError {
    match err {
        USBError::Timeout => StarryError::TimedOut,
        USBError::NoMemory => StarryError::NoMemory,
        USBError::TransferError(err) => map_transfer_error(err),
        USBError::NotInitialized | USBError::ConfigurationNotSet => StarryError::BadState,
        USBError::InterfaceBroken => StarryError::Io,
        USBError::NotFound => StarryError::NoSuchDevice,
        USBError::InvalidParameter => StarryError::InvalidInput,
        USBError::SlotLimitReached => StarryError::ResourceBusy,
        USBError::NotSupported => StarryError::Unsupported,
        USBError::Other(_) => StarryError::Io,
    }
}

fn direction_from_raw(raw: u8) -> Direction {
    if raw & 0x80 != 0 {
        Direction::In
    } else {
        Direction::Out
    }
}

pub(super) fn control_setup_from_raw(
    b_request_type: u8,
    b_request: u8,
    w_value: u16,
    w_index: u16,
) -> ControlSetup {
    ControlSetup {
        request_type: request_type_from_raw(b_request_type),
        recipient: recipient_from_raw(b_request_type),
        request: Request::Other(b_request),
        value: w_value,
        index: w_index,
    }
}

fn request_type_from_raw(raw: u8) -> RequestType {
    match (raw >> 5) & 0x03 {
        0 => RequestType::Standard,
        1 => RequestType::Class,
        2 => RequestType::Vendor,
        _ => RequestType::Reserved,
    }
}

fn recipient_from_raw(raw: u8) -> Recipient {
    match raw & 0x1f {
        0 => Recipient::Device,
        1 => Recipient::Interface,
        2 => Recipient::Endpoint,
        _ => Recipient::Other,
    }
}

fn clear_halt_setup(endpoint: u8) -> ControlSetup {
    ControlSetup {
        request_type: RequestType::Standard,
        recipient: Recipient::Endpoint,
        request: Request::ClearFeature,
        value: 0,
        index: endpoint as u16,
    }
}

fn clear_halt_then_reset<E>(
    clear_device_halt: impl FnOnce() -> Result<(), E>,
    reset_host_endpoint: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    clear_device_halt()?;
    reset_host_endpoint()
}

pub(super) fn discover_hosts() -> (Vec<UsbHostState>, Vec<PendingUsbIrqSlot>) {
    let hosts = rdrive::get_list::<ax_driver::usb::PlatformUsbHost>();
    let mut initialized_hosts = Vec::new();
    let mut irq_slots = Vec::new();

    for (index, host) in hosts.into_iter().enumerate() {
        let device_id = host.descriptor().device_id();
        let bus_num = (index + 1) as u8;
        info!("usbfs: preparing host {:?} as bus {}", device_id, bus_num);

        let mut guard = match host.lock() {
            Ok(guard) => guard,
            Err(err) => {
                warn!("usbfs: failed to lock USB host {device_id:?}: {err:?}");
                continue;
            }
        };

        let Some((binding, handler)) = guard.take_binding_irq_handler() else {
            warn!("usbfs: USB host {device_id:?} has no interrupt endpoint");
            continue;
        };
        let host_irq = match ax_runtime::irq::resolve_binding_irq(binding.clone()) {
            Ok(id) => id,
            Err(err) => {
                warn!(
                    "usbfs: failed to resolve IRQ binding {binding:?} for {device_id:?}: {err:?}"
                );
                continue;
            }
        };
        let root_hub_speed = guard.root_hub_speed();
        drop(guard);

        irq_slots.push(PendingUsbIrqSlot {
            irq: host_irq,
            device_id,
            bus_num,
            handler,
        });

        initialized_hosts.push(UsbHostState {
            device_id,
            bus_num,
            root_hub_speed,
            refresh: HostRefreshState::Queued,
            next_device_num: 1,
            stable_id_to_device_num: BTreeMap::new(),
        });
    }

    info!("usbfs: discovered {} USB host(s)", initialized_hosts.len());
    (initialized_hosts, irq_slots)
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use core::cell::{Cell, RefCell};

    use super::*;

    #[test]
    fn framework_action_is_ready_before_controller_initialization() {
        let calls = RefCell::new(Vec::new());
        let mut context = ();

        let result = run_host_initialization(
            &mut context,
            |_| {
                calls.borrow_mut().push("framework-enable");
                true
            },
            |_| {
                calls.borrow_mut().push("host-init");
                true
            },
            |_| calls.borrow_mut().push("bootstrap"),
            |_| {
                calls.borrow_mut().push("probe");
                Some(())
            },
            |_| calls.borrow_mut().push("controller-disable"),
            |_| calls.borrow_mut().push("framework-disable"),
        );

        assert_eq!(result, Some(()));
        assert_eq!(
            *calls.borrow(),
            ["framework-enable", "host-init", "bootstrap", "probe"]
        );
    }

    #[test]
    fn probe_failure_rolls_back_controller_before_framework_action() {
        let calls = RefCell::new(Vec::new());
        let mut context = ();

        let result = run_host_initialization(
            &mut context,
            |_| true,
            |_| true,
            |_| {},
            |_| None::<()>,
            |_| calls.borrow_mut().push("controller-disable"),
            |_| calls.borrow_mut().push("framework-disable"),
        );

        assert_eq!(result, None);
        assert_eq!(*calls.borrow(), ["controller-disable", "framework-disable"]);
    }

    #[test]
    fn clear_halt_uses_standard_endpoint_clear_feature_request() {
        let setup = clear_halt_setup(0x82);
        assert_eq!(setup.request_type as u8, RequestType::Standard as u8);
        assert_eq!(setup.recipient as u8, Recipient::Endpoint as u8);
        assert_eq!(u8::from(setup.request), u8::from(Request::ClearFeature));
        assert_eq!(setup.value, 0);
        assert_eq!(setup.index, 0x82);
    }

    #[test]
    fn clear_halt_does_not_reset_host_endpoint_when_control_request_fails() {
        let reset_called = Cell::new(false);

        let result = clear_halt_then_reset(
            || Err("control request failed"),
            || {
                reset_called.set(true);
                Ok(())
            },
        );

        assert_eq!(result, Err("control request failed"));
        assert!(!reset_called.get());
    }
}
