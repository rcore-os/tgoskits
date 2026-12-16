//! Integration tests for axvirtio-net (plan sections 13.3-13.6).

mod common;

use std::sync::{Arc, Mutex};

use ax_memory_addr::PhysAddr;
use axaddrspace::GuestMemoryAccessor;
use axdevice_base::{
    BusKind, ControllerInputId, Device, DeviceAccess, DeviceId, DeviceVcpuId,
    InterruptControllerId, InterruptTriggerMode, IrqResult, NoopDeviceContext, Resource,
    WiredIrqInput, WiredIrqSink,
};
use axvirtio_common::GuestMemory;
// Re-export the MMIO register offsets from the common constants.
use axvirtio_common::constants as vc;
use axvirtio_net::{
    DeviceEvent, LinkStatus, ManagedVirtioNetDevice, NetError, NetworkBackend, NetworkBackendError,
    RxOutcome, VirtioError, VirtioMmioNetDevice, VirtioNetConfig, VirtioResult,
};
use axvm_types::{AccessWidth, GuestPhysAddr};

const BASE_IPA: usize = 0x0a00_0000;
const REGION_LEN: usize = 0x200;
const DEFAULT_QSIZE: u16 = 4;
const NEGOTIATED_HEADER_SIZE: usize = axvirtio_net::VIRTIO_NET_HDR_MODERN_SIZE;

/// Mock guest memory: flat backing buffer, guest phys -> real host pointer.
#[derive(Clone)]
struct MockMem {
    buf: Vec<u8>,
}

impl MockMem {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0u8; len],
        }
    }
    fn put(&self, off: usize, bytes: &[u8]) {
        self.write_buffer(GuestPhysAddr::from(off), bytes).unwrap();
    }
    fn peek(&self, off: usize, len: usize) -> Vec<u8> {
        self.buf[off..off + len].to_vec()
    }
}

impl GuestMemoryAccessor for MockMem {
    fn translate_and_get_limit(&self, guest_addr: GuestPhysAddr) -> Option<(PhysAddr, usize)> {
        let off = guest_addr.as_usize();
        if off < self.buf.len() {
            Some((
                PhysAddr::from(self.buf.as_ptr() as usize + off),
                self.buf.len() - off,
            ))
        } else {
            None
        }
    }
}

/// Guest-memory adapter that partially accesses one chosen range and then
/// returns an error, leaving the caller's destination/source state observable.
struct FaultingMemory<'a> {
    mem: &'a MockMem,
    fail_read_at: Option<usize>,
    fail_write_at: Option<usize>,
}

impl GuestMemory for FaultingMemory<'_> {
    fn read(&mut self, guest_addr: GuestPhysAddr, data: &mut [u8]) -> VirtioResult<()> {
        if self.fail_read_at == Some(guest_addr.as_usize()) {
            self.fail_read_at = None;
            let partial = data.len() / 2;
            data[..partial].fill(0xee);
            return Err(VirtioError::InvalidAddress);
        }
        self.mem
            .read_buffer(guest_addr, data)
            .map_err(|_| VirtioError::InvalidAddress)
    }

    fn write(&mut self, guest_addr: GuestPhysAddr, data: &[u8]) -> VirtioResult<()> {
        if self.fail_write_at == Some(guest_addr.as_usize()) {
            self.fail_write_at = None;
            let partial = data.len() / 2;
            self.mem
                .write_buffer(guest_addr, &data[..partial])
                .map_err(|_| VirtioError::InvalidAddress)?;
            return Err(VirtioError::InvalidAddress);
        }
        self.mem
            .write_buffer(guest_addr, data)
            .map_err(|_| VirtioError::InvalidAddress)
    }
}

// The device wraps the accessor in its own `Arc`; sharing one buffer between the
// test and the device requires the accessor to be a cheap clone of the same
// allocation. A newtype around `Arc<MockMem>` satisfies the orphan rules.
#[derive(Clone)]
struct SharedMem(Arc<MockMem>);

impl GuestMemoryAccessor for SharedMem {
    fn translate_and_get_limit(&self, guest_addr: GuestPhysAddr) -> Option<(PhysAddr, usize)> {
        self.0.translate_and_get_limit(guest_addr)
    }
}

/// Recording TX backend shared between the device and the test.
#[derive(Clone)]
struct RecordBackend {
    frames: Arc<Mutex<Vec<Vec<u8>>>>,
    fail_next: Arc<Mutex<bool>>,
}

impl RecordBackend {
    fn new() -> (Self, Arc<Mutex<Vec<Vec<u8>>>>) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                frames: frames.clone(),
                fail_next: Arc::new(Mutex::new(false)),
            },
            frames,
        )
    }
    fn fail_next(&self) {
        *self.fail_next.lock().unwrap() = true;
    }
    fn calls(&self) -> usize {
        self.frames.lock().unwrap().len()
    }
}

impl NetworkBackend for RecordBackend {
    fn transmit(&self, frame: &[u8]) -> Result<(), NetworkBackendError> {
        if *self.fail_next.lock().unwrap() {
            return Err(NetworkBackendError::TransmitFailed);
        }
        self.frames.lock().unwrap().push(frame.to_vec());
        Ok(())
    }
}

/// A guest-mem layout for one queue (desc | avail | used), 16-byte aligned.
fn queue_layout(base: usize, size: u16) -> (usize, usize, usize, usize) {
    let desc = base;
    let desc_size = size as usize * 16;
    let avail = align16(desc + desc_size);
    let avail_size = 4 + size as usize * 2 + 2;
    let used = align16(avail + avail_size);
    let used_size = 4 + size as usize * 8 + 2;
    let end = align16(used + used_size);
    (desc, avail, used, end)
}

fn align16(v: usize) -> usize {
    v.div_ceil(16) * 16
}

/// Test harness wiring a device plus two queues in guest memory.
struct Harness {
    mem: Arc<MockMem>,
    device: VirtioMmioNetDevice<RecordBackend, SharedMem>,
    backend: RecordBackend,
    rx_desc: usize,
    rx_avail: usize,
    rx_used: usize,
    tx_desc: usize,
    tx_avail: usize,
    tx_used: usize,
    size: u16,
}

impl Harness {
    fn new() -> Self {
        let size = DEFAULT_QSIZE;
        // RX queue at 0x4000, TX queue at 0x8000.
        let (rx_desc, rx_avail, rx_used, rx_end) = queue_layout(0x4000, size);
        let (tx_desc, tx_avail, tx_used, tx_end) = queue_layout(0x8000, size);
        let mem: Arc<MockMem> = Arc::new(MockMem::new(rx_end.max(tx_end) + 0x1000));
        let (backend, _frames) = RecordBackend::new();
        let device = VirtioMmioNetDevice::new(
            GuestPhysAddr::from(BASE_IPA),
            REGION_LEN,
            backend.clone(),
            VirtioNetConfig::default(),
            SharedMem(mem.clone()),
        )
        .unwrap();
        Self {
            mem,
            device,
            backend,
            rx_desc,
            rx_avail,
            rx_used,
            tx_desc,
            tx_avail,
            tx_used,
            size,
        }
    }

    fn w(&self, reg: usize, val: u32) -> DeviceEvent {
        self.device
            .mmio_write(
                GuestPhysAddr::from(BASE_IPA + reg),
                AccessWidth::Dword,
                val as usize,
            )
            .unwrap()
    }
    fn r(&self, reg: usize) -> u32 {
        self.device
            .mmio_read(GuestPhysAddr::from(BASE_IPA + reg), AccessWidth::Dword)
            .unwrap() as u32
    }

    /// Program one queue (desc/avail/used addresses + ready) via MMIO.
    fn setup_queue(&self, qidx: u16, desc: usize, avail: usize, used: usize) {
        self.w(vc::VIRTIO_MMIO_QUEUE_SEL, qidx as u32);
        self.w(vc::VIRTIO_MMIO_QUEUE_NUM, self.size as u32);
        self.w(vc::VIRTIO_MMIO_QUEUE_DESC_LOW, desc as u32);
        self.w(vc::VIRTIO_MMIO_QUEUE_DESC_HIGH, (desc >> 32) as u32);
        self.w(vc::VIRTIO_MMIO_QUEUE_AVAIL_LOW, avail as u32);
        self.w(vc::VIRTIO_MMIO_QUEUE_AVAIL_HIGH, (avail >> 32) as u32);
        self.w(vc::VIRTIO_MMIO_QUEUE_USED_LOW, used as u32);
        self.w(vc::VIRTIO_MMIO_QUEUE_USED_HIGH, (used >> 32) as u32);
        self.w(vc::VIRTIO_MMIO_QUEUE_READY, 1);
    }

    /// Full guest driver bring-up: ACK, DRIVER, negotiate features, FEATURES_OK,
    /// configure both queues, DRIVER_OK. Status bits are written cumulatively
    /// (the device sets status to the written value, per the VirtIO spec).
    fn bring_up(&self) {
        // Negotiate all advertised features.
        let lo = self.r(vc::VIRTIO_MMIO_DEVICE_FEATURES);
        self.w(vc::VIRTIO_MMIO_DRIVER_FEATURES_SEL, 0);
        self.w(vc::VIRTIO_MMIO_DRIVER_FEATURES, lo);
        let hi = {
            self.w(vc::VIRTIO_MMIO_DEVICE_FEATURES_SEL, 1);
            self.r(vc::VIRTIO_MMIO_DEVICE_FEATURES)
        };
        self.w(vc::VIRTIO_MMIO_DRIVER_FEATURES_SEL, 1);
        self.w(vc::VIRTIO_MMIO_DRIVER_FEATURES, hi);

        self.w(
            vc::VIRTIO_MMIO_STATUS,
            vc::VIRTIO_STATUS_ACKNOWLEDGE
                | vc::VIRTIO_STATUS_DRIVER
                | vc::VIRTIO_STATUS_FEATURES_OK,
        );
        self.setup_queue(0, self.rx_desc, self.rx_avail, self.rx_used);
        self.setup_queue(1, self.tx_desc, self.tx_avail, self.tx_used);
        self.w(
            vc::VIRTIO_MMIO_STATUS,
            vc::VIRTIO_STATUS_ACKNOWLEDGE
                | vc::VIRTIO_STATUS_DRIVER
                | vc::VIRTIO_STATUS_FEATURES_OK
                | vc::VIRTIO_STATUS_DRIVER_OK,
        );
    }

    fn write_desc(&self, table: usize, idx: u16, addr: usize, len: u32, flags: u16, next: u16) {
        let off = table + idx as usize * 16;
        let mut b = [0u8; 16];
        b[0..8].copy_from_slice(&(addr as u64).to_le_bytes());
        b[8..12].copy_from_slice(&len.to_le_bytes());
        b[12..14].copy_from_slice(&flags.to_le_bytes());
        b[14..16].copy_from_slice(&next.to_le_bytes());
        self.mem.put(off, &b);
    }
    fn set_avail_head(&self, avail: usize, pos: u16, head: u16) {
        let mut e = [0u8; 2];
        e.copy_from_slice(&head.to_le_bytes());
        self.mem.put(avail + 4 + pos as usize * 2, &e);
    }
    fn set_avail_idx(&self, avail: usize, idx: u16) {
        self.mem.put(avail + 2, &idx.to_le_bytes());
    }
    fn set_avail(&self, avail: usize, pos: u16, head: u16, idx: u16) {
        self.mem.put(avail, &0u16.to_le_bytes());
        self.set_avail_head(avail, pos, head);
        self.set_avail_idx(avail, idx);
    }
    fn used_idx(&self, used: usize) -> u16 {
        u16::from_le_bytes([self.mem.buf[used + 2], self.mem.buf[used + 3]])
    }
    fn used_elem(&self, used: usize, pos: u16) -> (u32, u32) {
        let off = used + 4 + pos as usize * 8;
        let id = u32::from_le_bytes(self.mem.buf[off..off + 4].try_into().unwrap());
        let len = u32::from_le_bytes(self.mem.buf[off + 4..off + 8].try_into().unwrap());
        (id, len)
    }
}

// ---------------------------------------------------------------------------
// Identity and configuration (13.3)
// ---------------------------------------------------------------------------

#[test]
fn device_identity_and_features() {
    let h = Harness::new();
    assert_eq!(h.r(vc::VIRTIO_MMIO_MAGIC_VALUE), vc::MMIO_MAGIC_VALUE);
    assert_eq!(h.r(vc::VIRTIO_MMIO_VERSION), vc::MMIO_VERSION);
    assert_eq!(h.r(vc::VIRTIO_MMIO_DEVICE_ID), 1); // Network
    assert_eq!(h.r(vc::VIRTIO_MMIO_VENDOR_ID), vc::VIRTIO_VENDOR_ID);

    // Advertised features: VERSION_1 (hi) | MAC | STATUS (lo).
    h.w(vc::VIRTIO_MMIO_DEVICE_FEATURES_SEL, 0);
    let lo = h.r(vc::VIRTIO_MMIO_DEVICE_FEATURES);
    h.w(vc::VIRTIO_MMIO_DEVICE_FEATURES_SEL, 1);
    let hi = h.r(vc::VIRTIO_MMIO_DEVICE_FEATURES);
    let feats = lo as u64 | ((hi as u64) << 32);
    assert_eq!(feats, axvirtio_net::AXVIRTIO_NET_FEATURES);
    assert_eq!(
        feats & axvirtio_net::VIRTIO_NET_F_MAC,
        axvirtio_net::VIRTIO_NET_F_MAC
    );
    assert_eq!(
        feats & axvirtio_net::VIRTIO_NET_F_STATUS,
        axvirtio_net::VIRTIO_NET_F_STATUS
    );
    assert_eq!(
        feats & vc::VIRTIO_F_RING_EVENT_IDX,
        0,
        "EVENT_IDX stays disabled until drain rearm and guest-driver wrap/mask prerequisites hold"
    );
}

#[test]
fn mac_and_status_config_reads() {
    let mem = Arc::new(MockMem::new(0x3000));
    let cfg = VirtioNetConfig::new([0x00, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let (backend, _) = RecordBackend::new();
    let dev = VirtioMmioNetDevice::new(
        GuestPhysAddr::from(BASE_IPA),
        REGION_LEN,
        backend,
        cfg,
        (*mem).clone(),
    )
    .unwrap();
    // MAC byte 0 at config offset 0 (byte access).
    let v = dev
        .mmio_read(
            GuestPhysAddr::from(BASE_IPA + vc::VIRTIO_MMIO_CONFIG_OFFSET),
            AccessWidth::Byte,
        )
        .unwrap();
    assert_eq!(v as u8, 0x00);
    // MAC bytes 4..6 as a word at config offset 4.
    let v = dev
        .mmio_read(
            GuestPhysAddr::from(BASE_IPA + vc::VIRTIO_MMIO_CONFIG_OFFSET + 4),
            AccessWidth::Word,
        )
        .unwrap();
    assert_eq!(v as u16, u16::from_le_bytes([0x44, 0x55]));
    // Status (u16) at config offset 6, link up by default.
    let v = dev
        .mmio_read(
            GuestPhysAddr::from(BASE_IPA + vc::VIRTIO_MMIO_CONFIG_OFFSET + 6),
            AccessWidth::Word,
        )
        .unwrap();
    assert_eq!(v as u16, axvirtio_net::VIRTIO_NET_S_LINK_UP);
}

#[test]
fn link_status_change_bumps_generation_and_config_interrupt() {
    let h = Harness::new();
    let gen0 = h.r(vc::VIRTIO_MMIO_CONFIG_GENERATION);
    let ev = h.device.set_link_status(LinkStatus::Down);
    assert_eq!(ev, DeviceEvent::InterruptPending);
    assert!(h.r(vc::VIRTIO_MMIO_INTERRUPT_STATUS) & vc::VIRTIO_MMIO_INT_CONFIG != 0);
    assert_ne!(h.r(vc::VIRTIO_MMIO_CONFIG_GENERATION), gen0);
    // Status field now reports link down.
    let v = h.r(vc::VIRTIO_MMIO_CONFIG_OFFSET + 6);
    assert_eq!(v as u16, 0);
}

#[test]
fn feature_negotiation_rejects_unsupported_bits() {
    let h = Harness::new();
    h.w(
        vc::VIRTIO_MMIO_STATUS,
        vc::VIRTIO_STATUS_ACKNOWLEDGE | vc::VIRTIO_STATUS_DRIVER,
    );
    // EVENT_IDX is intentionally unadvertised: even combined with otherwise
    // valid advertised features, negotiating it must fail.
    h.w(vc::VIRTIO_MMIO_DRIVER_FEATURES_SEL, 0);
    let advertised_lo = h.r(vc::VIRTIO_MMIO_DEVICE_FEATURES);
    assert_eq!(advertised_lo & vc::VIRTIO_F_RING_EVENT_IDX as u32, 0);
    h.w(
        vc::VIRTIO_MMIO_DRIVER_FEATURES,
        advertised_lo | vc::VIRTIO_F_RING_EVENT_IDX as u32,
    );
    h.w(vc::VIRTIO_MMIO_STATUS, vc::VIRTIO_STATUS_FEATURES_OK);
    let status = h.r(vc::VIRTIO_MMIO_STATUS);
    assert_eq!(
        status & vc::VIRTIO_STATUS_FEATURES_OK,
        0,
        "FEATURES_OK must be cleared"
    );
    assert_ne!(status & vc::VIRTIO_STATUS_FAILED, 0, "FAILED must be set");
}

// ---------------------------------------------------------------------------
// TX (13.4, subset)
// ---------------------------------------------------------------------------

#[test]
fn tx_header_split_from_payload_across_descriptors() {
    let h = Harness::new();
    h.bring_up();

    // TX chain: desc0 readable = base header, desc1 readable = payload.
    let payload = [0xde, 0xad, 0xbe, 0xef, 0xc0, 0xfe];
    let hdr_bytes = [0u8; NEGOTIATED_HEADER_SIZE];
    h.write_desc(
        h.tx_desc,
        0,
        h.tx_desc + 0x100,
        NEGOTIATED_HEADER_SIZE as u32,
        vc::VIRTQ_DESC_F_NEXT,
        1,
    );
    h.write_desc(h.tx_desc, 1, h.tx_desc + 0x200, payload.len() as u32, 0, 0);
    h.mem.put(h.tx_desc + 0x100, &hdr_bytes);
    h.mem.put(h.tx_desc + 0x200, &payload);
    h.set_avail(h.tx_avail, 0, 0, 1);

    let ev = h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1);
    assert_eq!(ev, DeviceEvent::InterruptPending);
    // Backend received exactly the payload (no header).
    let frames = h.backend.frames.lock().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0], &payload[..]);
    drop(frames);
    // Used ring: one completion for head 0.
    assert_eq!(h.used_idx(h.tx_used), 1);
    let (id, len) = h.used_elem(h.tx_used, 0);
    assert_eq!(id, 0);
    assert_eq!(len, 0);
}

#[test]
fn tx_version_1_uses_workspace_driver_header() {
    let h = Harness::new();
    h.bring_up();

    // virtio-drivers 0.13.0 emits its 12-byte header after negotiating
    // VERSION_1, even though this device does not advertise MRG_RXBUF.
    let payload = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x52, 0x54];
    let mut combined = vec![0u8; NEGOTIATED_HEADER_SIZE];
    combined.extend_from_slice(&payload);
    h.write_desc(h.tx_desc, 0, h.tx_desc + 0x300, combined.len() as u32, 0, 0);
    h.mem.put(h.tx_desc + 0x300, &combined);
    h.set_avail(h.tx_avail, 0, 0, 1);

    let _ = h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1);

    let frames = h.backend.frames.lock().unwrap();
    assert_eq!(frames.as_slice(), &[payload.as_slice()]);
}

#[test]
fn tx_unsupported_offload_is_rejected_without_backend_call() {
    let h = Harness::new();
    h.bring_up();

    // Header with a non-zero gso_type requests an unsupported offload.
    let mut hdr_bytes = [0u8; NEGOTIATED_HEADER_SIZE];
    hdr_bytes[1] = 1; // gso_type != NONE
    h.write_desc(
        h.tx_desc,
        0,
        h.tx_desc + 0x100,
        NEGOTIATED_HEADER_SIZE as u32,
        0,
        0,
    );
    h.mem.put(h.tx_desc + 0x100, &hdr_bytes);
    h.set_avail(h.tx_avail, 0, 0, 1);

    let _ = h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1);
    assert_eq!(
        h.backend.calls(),
        0,
        "backend must not be called for bad header"
    );
    // Head is still consumed and completed with len 0 so the queue advances.
    assert_eq!(h.used_idx(h.tx_used), 1);
}

#[test]
fn tx_writable_descriptor_rejected() {
    let h = Harness::new();
    h.bring_up();
    // A writable-only "TX" buffer is not device-readable -> rejected.
    h.write_desc(
        h.tx_desc,
        0,
        h.tx_desc + 0x100,
        16,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );
    h.set_avail(h.tx_avail, 0, 0, 1);
    let _ = h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1);
    assert_eq!(h.backend.calls(), 0);
    assert_eq!(h.used_idx(h.tx_used), 1);
}

#[test]
fn tx_backend_error_still_completes_used() {
    let h = Harness::new();
    h.bring_up();
    h.backend.fail_next();

    let payload = [0xff; 4];
    let mut combined = vec![0u8; NEGOTIATED_HEADER_SIZE];
    combined.extend_from_slice(&payload);
    h.write_desc(h.tx_desc, 0, h.tx_desc + 0x300, combined.len() as u32, 0, 0);
    h.mem.put(h.tx_desc + 0x300, &combined);
    h.set_avail(h.tx_avail, 0, 0, 1);

    let _ = h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1);
    // Backend refused: nothing recorded ...
    assert_eq!(h.backend.calls(), 0);
    // ... but the head is still completed (len 0) so the guest reclaims the buffer
    // and the queue is not stalled.
    assert_eq!(h.used_idx(h.tx_used), 1);
}

#[test]
fn tx_batch_reuses_scratch_and_preserves_progress() {
    let h = Harness::new();
    h.bring_up();

    let payloads = [vec![0x11; 1024], vec![0x22; 17], vec![0x33; 64]];
    let make_frame = |payload: &[u8], offload: bool| {
        let mut frame = vec![0u8; NEGOTIATED_HEADER_SIZE];
        if offload {
            frame[1] = 1; // unsupported gso_type
        } else {
            frame.extend_from_slice(payload);
        }
        frame
    };
    let frames = [
        make_frame(payloads[0].as_slice(), false),
        make_frame(payloads[1].as_slice(), false),
        make_frame(&[], true),
        make_frame(payloads[2].as_slice(), false),
    ];
    let offsets = [0x200usize, 0x700, 0x800, 0x900];
    for (index, frame) in frames.iter().enumerate() {
        let addr = h.tx_desc + offsets[index];
        h.write_desc(h.tx_desc, index as u16, addr, frame.len() as u32, 0, 0);
        h.mem.put(addr, frame);
        h.set_avail_head(h.tx_avail, index as u16, index as u16);
    }
    h.set_avail_idx(h.tx_avail, frames.len() as u16);

    assert_eq!(
        h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1),
        DeviceEvent::InterruptPending
    );
    {
        let sent = h.backend.frames.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].as_slice(), payloads[0].as_slice());
        assert_eq!(sent[1].as_slice(), payloads[1].as_slice());
        assert_eq!(sent[2].as_slice(), payloads[2].as_slice());
    }
    assert_eq!(h.used_idx(h.tx_used), 4);
    for index in 0..4u16 {
        assert_eq!(h.used_elem(h.tx_used, index), (index as u32, 0));
    }
    assert_ne!(
        h.r(vc::VIRTIO_MMIO_INTERRUPT_STATUS) & vc::VIRTIO_MMIO_INT_VRING,
        0
    );

    // Wrap the available ring and reuse descriptor 0 for the batch tail.
    let tail_payload = [0x44; 8];
    let tail_frame = make_frame(&tail_payload[..], false);
    let tail_addr = h.tx_desc + 0xA00;
    h.write_desc(h.tx_desc, 0, tail_addr, tail_frame.len() as u32, 0, 0);
    h.mem.put(tail_addr, &tail_frame);
    h.set_avail_head(h.tx_avail, 0, 0);
    h.set_avail_idx(h.tx_avail, 5);
    assert_eq!(
        h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1),
        DeviceEvent::InterruptPending
    );
    {
        let sent = h.backend.frames.lock().unwrap();
        assert_eq!(sent.len(), 4);
        assert_eq!(sent[3].as_slice(), &tail_payload[..]);
    }
    assert_eq!(h.used_idx(h.tx_used), 5);
    assert_eq!(h.used_elem(h.tx_used, 0), (0, 0));
}

#[test]
fn tx_scratch_reuse_does_not_leak_after_partial_guest_read() {
    let h = Harness::new();
    h.bring_up();

    let warmup_payload = vec![0x5a; 512];
    let mut warmup = vec![0u8; NEGOTIATED_HEADER_SIZE];
    warmup.extend_from_slice(&warmup_payload);
    h.write_desc(h.tx_desc, 0, h.tx_desc + 0x100, warmup.len() as u32, 0, 0);
    h.mem.put(h.tx_desc + 0x100, &warmup);
    h.set_avail(h.tx_avail, 0, 0, 1);
    assert_eq!(
        h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1),
        DeviceEvent::InterruptPending
    );
    assert_eq!(h.backend.calls(), 1);

    // The second descriptor fails after half of its destination slice has
    // been overwritten, leaving a mixture of old and new bytes in scratch.
    let failed_header = [0u8; NEGOTIATED_HEADER_SIZE];
    let failed_payload = [0x3c; 256];
    h.write_desc(
        h.tx_desc,
        1,
        h.tx_desc + 0x300,
        failed_header.len() as u32,
        vc::VIRTQ_DESC_F_NEXT,
        2,
    );
    h.write_desc(
        h.tx_desc,
        2,
        h.tx_desc + 0x400,
        failed_payload.len() as u32,
        0,
        0,
    );
    h.mem.put(h.tx_desc + 0x300, &failed_header);
    h.mem.put(h.tx_desc + 0x400, &failed_payload);
    h.set_avail_head(h.tx_avail, 1, 1);
    h.set_avail_idx(h.tx_avail, 2);

    let mut failing = FaultingMemory {
        mem: h.mem.as_ref(),
        fail_read_at: Some(h.tx_desc + 0x400),
        fail_write_at: None,
    };
    assert_eq!(
        h.device
            .mmio_write_with_memory(
                GuestPhysAddr::from(BASE_IPA + vc::VIRTIO_MMIO_QUEUE_NOTIFY),
                AccessWidth::Dword,
                1,
                &mut failing,
            )
            .unwrap(),
        DeviceEvent::InterruptPending
    );
    assert_eq!(
        h.backend.calls(),
        1,
        "the failed TX frame must not reach the backend"
    );
    assert_eq!(h.used_idx(h.tx_used), 2);
    assert_eq!(h.used_elem(h.tx_used, 1), (1, 0));

    // Reuse the scratch for a shorter frame and then grow back to the warm-up
    // size. Any stale byte from either prior frame would leak into the payload.
    let short_payload = [0x11; 64];
    let mut short = vec![0u8; NEGOTIATED_HEADER_SIZE];
    short.extend_from_slice(&short_payload);
    h.write_desc(h.tx_desc, 3, h.tx_desc + 0x500, short.len() as u32, 0, 0);
    h.mem.put(h.tx_desc + 0x500, &short);
    h.set_avail_head(h.tx_avail, 2, 3);
    h.set_avail_idx(h.tx_avail, 3);
    let _ = h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1);

    let full_payload = [0x22; 512];
    let mut full = vec![0u8; NEGOTIATED_HEADER_SIZE];
    full.extend_from_slice(&full_payload);
    h.write_desc(h.tx_desc, 0, h.tx_desc + 0x600, full.len() as u32, 0, 0);
    h.mem.put(h.tx_desc + 0x600, &full);
    h.set_avail_head(h.tx_avail, 3, 0);
    h.set_avail_idx(h.tx_avail, 4);
    let _ = h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1);

    let sent = h.backend.frames.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].as_slice(), &warmup_payload[..]);
    assert_eq!(sent[1].as_slice(), &short_payload[..]);
    assert_eq!(sent[2].as_slice(), &full_payload[..]);
    drop(sent);
    assert_eq!(h.used_idx(h.tx_used), 4);
}

#[test]
fn tx_avail_pre_read_failure_faults_queue_and_stops_drain() {
    let h = Harness::new();
    h.bring_up();
    // Post one valid TX frame first so the TX queue has a non-zero last-consumed
    // index: a silent "empty queue" fallback could otherwise mask the failure
    // by reporting pending == 0.
    let payload = [1, 2, 3, 4];
    let mut frame = vec![0u8; NEGOTIATED_HEADER_SIZE];
    frame.extend_from_slice(&payload);
    h.write_desc(h.tx_desc, 0, h.tx_desc + 0x100, frame.len() as u32, 0, 0);
    h.mem.put(h.tx_desc + 0x100, &frame);
    h.set_avail(h.tx_avail, 0, 0, 1);
    assert_eq!(
        h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1),
        DeviceEvent::InterruptPending
    );
    assert_eq!(h.backend.calls(), 1, "sanity: one TX frame is transmitted");
    assert_eq!(
        h.used_idx(h.tx_used),
        1,
        "sanity: the TX frame is completed"
    );
    // A second request is now visible (avail.idx ahead of last-consumed index 1).
    h.set_avail(h.tx_avail, 0, 0, 2);
    // Rewrite the TX avail-ring address to a region whose `idx` field (base + 2)
    // is unmapped (well beyond the mock backing). The address write alone keeps
    // the queue ready; the layout check runs on QUEUE_READY, not on address
    // writes.
    h.w(vc::VIRTIO_MMIO_QUEUE_SEL, 1);
    h.w(vc::VIRTIO_MMIO_QUEUE_AVAIL_LOW, 0xffff_fffe);
    h.w(vc::VIRTIO_MMIO_QUEUE_AVAIL_HIGH, 0);

    // The pre-read fails: the queue is faulted and the drain must not silently
    // treat the queue as empty.
    let ev = h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1);
    assert_eq!(ev, DeviceEvent::None);
    assert_eq!(
        h.backend.calls(),
        1,
        "no TX may be transmitted from a faulted queue"
    );
    // No completion is written and the queue is not consumed.
    assert_eq!(h.used_idx(h.tx_used), 1);
    // The queue is latched into the faulted state until the guest resets the
    // device; the TX path observes it.
    assert!(
        h.device.is_queue_faulted(1),
        "the unreadable avail ring must latch the queue faulted"
    );
    // Every later kick repeats the same rejection instead of re-failing per
    // entry: the queue stays faulted until the guest resets the device.
    assert_eq!(h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1), DeviceEvent::None);
    assert_eq!(h.used_idx(h.tx_used), 1);
    assert_eq!(h.backend.calls(), 1);
    // A guest reset clears the fault and the queue serves requests again.
    h.w(vc::VIRTIO_MMIO_STATUS, 0);
    assert!(!h.device.is_queue_faulted(1));
}

// ---------------------------------------------------------------------------
// RX (13.5, subset)
// ---------------------------------------------------------------------------

#[test]
fn rx_no_guest_buffer_is_flow_control() {
    let h = Harness::new();
    h.bring_up();
    // No RX buffer posted.
    let outcome = h.device.receive_frame(&[1, 2, 3]).unwrap();
    assert_eq!(outcome, RxOutcome::NoGuestBuffer);
    // Ring untouched.
    assert_eq!(h.used_idx(h.rx_used), 0);
}

#[test]
fn rx_delivers_header_plus_frame() {
    let h = Harness::new();
    h.bring_up();
    let frame = [0xaa, 0xbb, 0xcc, 0xdd];
    // RX buffer: one writable descriptor holding header + frame.
    h.write_desc(
        h.rx_desc,
        0,
        h.rx_desc + 0x100,
        (NEGOTIATED_HEADER_SIZE + frame.len()) as u32,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );
    h.set_avail(h.rx_avail, 0, 0, 1);

    let outcome = h.device.receive_frame(&frame).unwrap();
    assert_eq!(
        outcome,
        RxOutcome::Delivered {
            frame_len: frame.len(),
            notify: true,
        }
    );

    // Guest memory: 10 zero header bytes followed by the frame.
    let got = h
        .mem
        .peek(h.rx_desc + 0x100, NEGOTIATED_HEADER_SIZE + frame.len());
    assert!(got[..NEGOTIATED_HEADER_SIZE].iter().all(|&b| b == 0));
    assert_eq!(&got[NEGOTIATED_HEADER_SIZE..], &frame[..]);

    // Used: written length is header + frame, and an interrupt is pending.
    let (id, len) = h.used_elem(h.rx_used, 0);
    assert_eq!(id, 0);
    assert_eq!(len as usize, NEGOTIATED_HEADER_SIZE + frame.len());
    assert!(h.r(vc::VIRTIO_MMIO_INTERRUPT_STATUS) & vc::VIRTIO_MMIO_INT_VRING != 0);
}

#[test]
fn rx_reuses_scratch_and_splits_across_descriptors() {
    let h = Harness::new();
    h.bring_up();

    let first_frame = vec![0x5a; 2048];
    let second_frame = vec![0xa5; 128];
    let first_total = NEGOTIATED_HEADER_SIZE + first_frame.len();
    let second_total = NEGOTIATED_HEADER_SIZE + second_frame.len();

    let first_addr = h.rx_desc + 0x1000;
    h.write_desc(
        h.rx_desc,
        0,
        first_addr,
        first_total as u32,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );

    // Split the 12-byte header and 128-byte payload across three writable
    // descriptors: 5 + 20 + 115 bytes.
    let split_lengths = [5usize, 20, second_total - 25];
    let second_addrs = [h.rx_desc + 0x2000, h.rx_desc + 0x2100, h.rx_desc + 0x2200];
    for index in 0..3usize {
        let desc_index = (index + 1) as u16;
        let next = if index < 2 { desc_index + 1 } else { 0 };
        let mut flags = vc::VIRTQ_DESC_F_WRITE;
        if index < 2 {
            flags |= vc::VIRTQ_DESC_F_NEXT;
        }
        h.write_desc(
            h.rx_desc,
            desc_index,
            second_addrs[index],
            split_lengths[index] as u32,
            flags,
            next,
        );
    }
    h.set_avail_head(h.rx_avail, 0, 0);
    h.set_avail_head(h.rx_avail, 1, 1);
    h.set_avail_idx(h.rx_avail, 2);

    assert_eq!(
        h.device.receive_frame(&first_frame).unwrap(),
        RxOutcome::Delivered {
            frame_len: first_frame.len(),
            notify: true,
        }
    );
    assert_eq!(
        h.device.receive_frame(&second_frame).unwrap(),
        RxOutcome::Delivered {
            frame_len: second_frame.len(),
            notify: true,
        }
    );

    assert_eq!(h.used_idx(h.rx_used), 2);
    assert_eq!(h.used_elem(h.rx_used, 0), (0, first_total as u32));
    assert_eq!(h.used_elem(h.rx_used, 1), (1, second_total as u32));

    let first_got = h.mem.peek(first_addr, first_total);
    assert!(first_got[..NEGOTIATED_HEADER_SIZE].iter().all(|&b| b == 0));
    assert_eq!(&first_got[NEGOTIATED_HEADER_SIZE..], &first_frame[..]);

    let mut second_got = Vec::with_capacity(second_total);
    for (addr, len) in second_addrs.iter().zip(split_lengths) {
        second_got.extend_from_slice(&h.mem.peek(*addr, len));
    }
    assert!(second_got[..NEGOTIATED_HEADER_SIZE].iter().all(|&b| b == 0));
    assert_eq!(&second_got[NEGOTIATED_HEADER_SIZE..], &second_frame[..]);
}

#[test]
fn rx_scratch_reuse_does_not_leak_after_partial_guest_write() {
    let h = Harness::new();
    h.bring_up();

    let first_frame = vec![0x5a; 512];
    let first_total = NEGOTIATED_HEADER_SIZE + first_frame.len();
    h.write_desc(
        h.rx_desc,
        0,
        h.rx_desc + 0x1000,
        first_total as u32,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );
    h.set_avail(h.rx_avail, 0, 0, 1);
    assert_eq!(
        h.device.receive_frame(&first_frame).unwrap(),
        RxOutcome::Delivered {
            frame_len: first_frame.len(),
            notify: true,
        }
    );

    // Split the failed delivery across two writable descriptors. The second
    // write commits half of its payload before returning an error.
    let failed_frame = vec![0x3c; 256];
    let failed_total = NEGOTIATED_HEADER_SIZE + failed_frame.len();
    let first_chunk = 16usize;
    h.write_desc(
        h.rx_desc,
        1,
        h.rx_desc + 0x2000,
        first_chunk as u32,
        vc::VIRTQ_DESC_F_WRITE | vc::VIRTQ_DESC_F_NEXT,
        2,
    );
    h.write_desc(
        h.rx_desc,
        2,
        h.rx_desc + 0x2100,
        (failed_total - first_chunk) as u32,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );
    h.set_avail_head(h.rx_avail, 1, 1);
    h.set_avail_idx(h.rx_avail, 2);

    let mut failing = FaultingMemory {
        mem: h.mem.as_ref(),
        fail_read_at: None,
        fail_write_at: Some(h.rx_desc + 0x2100),
    };
    let err = h
        .device
        .receive_frame_with_memory(&failed_frame, &mut failing)
        .unwrap_err();
    assert!(
        matches!(err, NetError::GuestMemoryFault),
        "expected a guest-memory write failure, got {err:?}"
    );
    assert_eq!(
        h.used_idx(h.rx_used),
        1,
        "a partially written frame must not complete its RX head"
    );

    // The next smaller frame must rebuild its zero header and overwrite the
    // whole payload even though scratch still holds bytes from both attempts.
    let next_frame = vec![0xa5; 64];
    let next_total = NEGOTIATED_HEADER_SIZE + next_frame.len();
    let next_capacity = 1024usize;
    let next_addr = h.rx_desc + 0x3000;
    h.mem.put(next_addr, &[0x77; 1024]);
    h.write_desc(
        h.rx_desc,
        3,
        next_addr,
        next_capacity as u32,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );
    h.set_avail_head(h.rx_avail, 2, 3);
    h.set_avail_idx(h.rx_avail, 3);
    assert_eq!(
        h.device.receive_frame(&next_frame).unwrap(),
        RxOutcome::Delivered {
            frame_len: next_frame.len(),
            notify: true,
        }
    );

    assert_eq!(h.used_idx(h.rx_used), 2);
    assert_eq!(h.used_elem(h.rx_used, 1), (3, next_total as u32));
    let got = h.mem.peek(next_addr, next_capacity);
    assert!(got[..NEGOTIATED_HEADER_SIZE].iter().all(|&b| b == 0));
    assert_eq!(&got[NEGOTIATED_HEADER_SIZE..next_total], &next_frame[..]);
    assert!(got[next_total..].iter().all(|&b| b == 0x77));
}

#[test]
fn rx_no_interrupt_flag_is_reported_to_runtime() {
    let h = Harness::new();
    h.bring_up();
    let frame = [0xaa, 0xbb, 0xcc, 0xdd];
    h.write_desc(
        h.rx_desc,
        0,
        h.rx_desc + 0x100,
        (NEGOTIATED_HEADER_SIZE + frame.len()) as u32,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );
    h.set_avail(h.rx_avail, 0, 0, 1);
    h.mem
        .put(h.rx_avail, &vc::VIRTQ_AVAIL_F_NO_INTERRUPT.to_le_bytes());

    let outcome = h.device.receive_frame(&frame).unwrap();

    assert_eq!(
        outcome,
        RxOutcome::Delivered {
            frame_len: frame.len(),
            notify: false,
        }
    );
    assert_eq!(h.used_idx(h.rx_used), 1);
    assert_eq!(h.r(vc::VIRTIO_MMIO_INTERRUPT_STATUS), 0);
}

#[test]
fn rx_too_small_buffer_does_not_advance_ring() {
    let h = Harness::new();
    h.bring_up();
    let frame = [0; 32];
    // Buffer holds header but is 1 byte short of header + frame.
    h.write_desc(
        h.rx_desc,
        0,
        h.rx_desc + 0x100,
        (NEGOTIATED_HEADER_SIZE + frame.len() - 1) as u32,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );
    h.set_avail(h.rx_avail, 0, 0, 1);

    let err = h.device.receive_frame(&frame).unwrap_err();
    assert!(matches!(err, NetError::FrameTooLarge), "got {err:?}");
    // Ring must not have advanced.
    assert_eq!(h.used_idx(h.rx_used), 0);
}

#[test]
fn rx_readable_descriptor_rejected() {
    let h = Harness::new();
    h.bring_up();
    // A non-writable (readable) RX buffer is invalid.
    h.write_desc(h.rx_desc, 0, h.rx_desc + 0x100, 64, 0, 0);
    h.set_avail(h.rx_avail, 0, 0, 1);
    let err = h.device.receive_frame(&[0; 4]).unwrap_err();
    assert!(matches!(err, NetError::InvalidDescriptor), "got {err:?}");
    assert_eq!(h.used_idx(h.rx_used), 0);
}

#[test]
fn rx_avail_pre_read_failure_faults_queue_and_rejects_frames() {
    let h = Harness::new();
    h.bring_up();
    // Rewrite the RX avail-ring address to a region whose `idx` field (base + 2)
    // is unmapped. The address write alone keeps the queue ready; the layout
    // check runs on QUEUE_READY, not on address writes.
    h.w(vc::VIRTIO_MMIO_QUEUE_SEL, 0);
    h.w(vc::VIRTIO_MMIO_QUEUE_AVAIL_LOW, 0xffff_fffe);
    h.w(vc::VIRTIO_MMIO_QUEUE_AVAIL_HIGH, 0);
    // The queue stays faulted: `receive_frame` must return an error instead of
    // silently treating the unreadable ring as empty. (The exact variant is the
    // pre-existing `VirtioError -> NetError` mapping; the guarantee under test
    // is the error itself plus the latch.)
    let err = h.device.receive_frame(&[1, 2, 3]).unwrap_err();
    assert!(
        matches!(err, NetError::Queue(_) | NetError::GuestMemoryFault),
        "got {err:?}"
    );
    assert_eq!(h.used_idx(h.rx_used), 0, "no RX completion may be written");
    // The unreadable avail ring latches the queue faulted; the RX path observes
    // it (the old behavior never latched and only reported flow control).
    assert!(
        h.device.is_queue_faulted(0),
        "the unreadable avail ring must latch the queue faulted"
    );
    // Every later delivery repeats the same rejection.
    let err = h.device.receive_frame(&[4, 5, 6]).unwrap_err();
    assert!(
        matches!(err, NetError::Queue(_) | NetError::GuestMemoryFault),
        "got {err:?}"
    );
    assert_eq!(h.used_idx(h.rx_used), 0);
    // A guest reset clears the fault and the queue accepts deliveries again.
    h.w(vc::VIRTIO_MMIO_STATUS, 0);
    assert!(!h.device.is_queue_faulted(0));
}

// ---------------------------------------------------------------------------
// End-to-end guest sequence (13.6)
// ---------------------------------------------------------------------------

#[test]
fn end_to_end_guest_tx_rx_ack_reset() {
    let h = Harness::new();

    // 2-7. Bring up the guest driver and queues.
    h.bring_up();
    assert_ne!(h.r(vc::VIRTIO_MMIO_STATUS) & vc::VIRTIO_STATUS_DRIVER_OK, 0);
    assert_ne!(
        h.r(vc::VIRTIO_MMIO_STATUS) & vc::VIRTIO_STATUS_FEATURES_OK,
        0
    );

    // 8-9. TX: submit a frame and notify queue 1.
    let payload = [1, 2, 3, 4, 5, 6, 7, 8];
    let hdr = [0u8; NEGOTIATED_HEADER_SIZE];
    let mut combined = Vec::new();
    combined.extend_from_slice(&hdr);
    combined.extend_from_slice(&payload);
    h.write_desc(h.tx_desc, 0, h.tx_desc + 0x300, combined.len() as u32, 0, 0);
    h.mem.put(h.tx_desc + 0x300, &combined);
    h.set_avail(h.tx_avail, 0, 0, 1);
    assert_eq!(
        h.w(vc::VIRTIO_MMIO_QUEUE_NOTIFY, 1),
        DeviceEvent::InterruptPending
    );
    {
        let frames = h.backend.frames.lock().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], &payload[..]);
    }

    // 10. ACK the TX interrupt.
    assert_ne!(
        h.r(vc::VIRTIO_MMIO_INTERRUPT_STATUS) & vc::VIRTIO_MMIO_INT_VRING,
        0
    );
    h.w(vc::VIRTIO_MMIO_INTERRUPT_ACK, vc::VIRTIO_MMIO_INT_VRING);
    assert_eq!(h.r(vc::VIRTIO_MMIO_INTERRUPT_STATUS), 0);

    // 11-12. RX: post a buffer and deliver a frame from the host.
    let rx_frame = [9, 9, 9, 9];
    h.write_desc(
        h.rx_desc,
        0,
        h.rx_desc + 0x300,
        (NEGOTIATED_HEADER_SIZE + rx_frame.len()) as u32,
        vc::VIRTQ_DESC_F_WRITE,
        0,
    );
    h.set_avail(h.rx_avail, 0, 0, 1);
    let outcome = h.device.receive_frame(&rx_frame).unwrap();
    assert_eq!(
        outcome,
        RxOutcome::Delivered {
            frame_len: rx_frame.len(),
            notify: true,
        }
    );
    let got = h
        .mem
        .peek(h.rx_desc + 0x300, NEGOTIATED_HEADER_SIZE + rx_frame.len());
    assert_eq!(&got[NEGOTIATED_HEADER_SIZE..], &rx_frame[..]);
    assert!(h.r(vc::VIRTIO_MMIO_INTERRUPT_STATUS) & vc::VIRTIO_MMIO_INT_VRING != 0);

    // 13. Reset.
    assert_eq!(h.w(vc::VIRTIO_MMIO_STATUS, 0), DeviceEvent::Reset);
    assert_eq!(h.r(vc::VIRTIO_MMIO_STATUS), 0);
    assert_eq!(h.r(vc::VIRTIO_MMIO_INTERRUPT_STATUS), 0);
}

struct NoopIrqSink;

impl WiredIrqSink for NoopIrqSink {
    fn set_level(&self, _input: ControllerInputId, _asserted: bool) -> IrqResult {
        Ok(())
    }

    fn pulse(&self, _input: ControllerInputId) -> IrqResult {
        Ok(())
    }
}

#[test]
fn managed_device_declares_resources_and_routes_mmio() {
    let mem = Arc::new(MockMem::new(0x1_0000));
    let (backend, _) = RecordBackend::new();
    let model = Arc::new(
        VirtioMmioNetDevice::new(
            GuestPhysAddr::from(BASE_IPA),
            REGION_LEN,
            backend,
            VirtioNetConfig::new([0x02, 0, 0, 0, 0, 1]),
            SharedMem(mem),
        )
        .unwrap(),
    );
    let irq = WiredIrqInput::new(
        InterruptControllerId::new(0),
        ControllerInputId::new(48),
        InterruptTriggerMode::EdgeTriggered,
        Arc::new(NoopIrqSink),
    )
    .connect()
    .unwrap();
    let device = ManagedVirtioNetDevice::new(
        "virtio-net0".into(),
        model,
        irq,
        BASE_IPA as u64,
        REGION_LEN as u64,
        48,
    );

    assert_eq!(
        device.resources(),
        &[
            Resource::MmioRange {
                base: BASE_IPA as u64,
                size: REGION_LEN as u64,
            },
            Resource::IrqLine {
                line: 48,
                trigger: InterruptTriggerMode::EdgeTriggered,
            },
        ]
    );
    let mut context = NoopDeviceContext::new(DeviceId::new(0));
    let value = device
        .read(
            &DeviceAccess::new(
                DeviceVcpuId::new(0),
                BusKind::Mmio,
                BASE_IPA as u64,
                AccessWidth::Dword,
            ),
            &mut context,
        )
        .unwrap();
    assert_eq!(value, vc::MMIO_MAGIC_VALUE as u64);
}
