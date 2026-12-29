use arceos_ivshmem_pci::{
    IvshmemDevice, IvshmemError, IvshmemSession, ivshmem_close, ivshmem_list_peers,
    ivshmem_open_peer, ivshmem_recv, ivshmem_send,
};
use ax_std::{
    format, println,
    string::{String, ToString},
    thread,
    time::{Duration, Instant},
    vec::Vec,
};

const MESH_MAGIC: [u8; 4] = [0x49, 0x56, 0x43, 0x50];
const RECORD_LEN: usize = 16;
const KIND_DATA: u8 = 1;
const KIND_ACK: u8 = 2;
const NONBLOCKING_TIMEOUT_MS: i32 = 0;

#[derive(Clone, Copy)]
pub(super) struct Topology {
    pub(super) max_peers: u32,
    pub(super) timeout: Duration,
    pub(super) reopen_pending_lane: bool,
}

pub(super) fn run(topology: Topology) -> Result<(), String> {
    let result = run_inner(topology);
    if let Err(error) = &result {
        println!("IVSHMEM_PAIRWISE_FAIL reason={error}");
    }
    result
}

fn run_inner(topology: Topology) -> Result<(), String> {
    let device = IvshmemDevice::discover().map_err(stringify)?;
    let info = device.info();
    let local_peer = u16::try_from(info.peer_id())
        .map_err(|_| format!("peer id {} exceeds u16", info.peer_id()))?;
    if info.max_peers() != topology.max_peers {
        return Err(format!(
            "profile peer={local_peer} max_peers={} expected={}",
            info.max_peers(),
            topology.max_peers
        ));
    }

    let expected = expected_remotes(local_peer, topology.max_peers)?;
    let listed = ivshmem_list_peers(&device).collect::<Vec<_>>();
    if listed != expected {
        return Err(format!(
            "peer list mismatch local={local_peer} listed={listed:?} expected={expected:?}"
        ));
    }

    if topology.reopen_pending_lane {
        let peer_id = *expected.first().ok_or_else(|| {
            format!("no remote peer available for the reopen check on peer {local_peer}")
        })?;
        // Opening does not poll the handshake. Dropping this pending handle
        // must let the exchange below reopen the same lane on this device.
        let pending = ivshmem_open_peer(&device, peer_id).map_err(stringify)?;
        drop(pending);
    }

    let mut lanes = MeshLanes::open(&device, &expected)?;
    println!(
        "IVSHMEM_PAIRWISE_START peer={local_peer} peers={} handles={}",
        topology.max_peers,
        lanes.len()
    );

    let started = Instant::now();
    exchange(&mut lanes, local_peer, topology.timeout, started)?;
    let (rx, ack) = lanes.verify_complete(local_peer, topology.max_peers)?;
    println!(
        "IVSHMEM_PAIRWISE_PASS peer={local_peer} peers={} rx={rx} ack={ack}",
        topology.max_peers
    );
    // The QEMU fixture uses this line as a stable point to detach the console
    // while every lane remains live for a later reader.
    println!("IVSHMEM_PAIRWISE_READY peer={local_peer}");
    keep_handles_alive()
}

fn exchange(
    lanes: &mut MeshLanes<'_>,
    local_peer: u16,
    timeout: Duration,
    started: Instant,
) -> Result<(), String> {
    let mut cursor = 0;
    while !lanes.is_complete() {
        let mut progressed = false;
        for _ in 0..lanes.len() {
            let index = cursor;
            cursor = (cursor + 1) % lanes.len();
            let lane = &mut lanes.lanes[index];

            if !lane.data_sent {
                let frame = encode_frame(local_peer, lane.peer_id, KIND_DATA);
                match ivshmem_send(&mut lane.session, &frame, NONBLOCKING_TIMEOUT_MS) {
                    Ok(()) => {
                        lane.data_sent = true;
                        progressed = true;
                    }
                    Err(IvshmemError::TimedOut) => {}
                    Err(error) => {
                        return Err(format!(
                            "send DATA local={local_peer} remote={} failed: {error}",
                            lane.peer_id
                        ));
                    }
                }
            }

            if lane.data_received && !lane.ack_sent {
                let frame = encode_frame(local_peer, lane.peer_id, KIND_ACK);
                match ivshmem_send(&mut lane.session, &frame, NONBLOCKING_TIMEOUT_MS) {
                    Ok(()) => {
                        lane.ack_sent = true;
                        progressed = true;
                    }
                    Err(IvshmemError::TimedOut) => {}
                    Err(error) => {
                        return Err(format!(
                            "send ACK local={local_peer} remote={} failed: {error}",
                            lane.peer_id
                        ));
                    }
                }
            }

            let mut frame = [0u8; RECORD_LEN];
            match ivshmem_recv(&mut lane.session, &mut frame, NONBLOCKING_TIMEOUT_MS) {
                Ok(len) => {
                    if len != RECORD_LEN {
                        return Err(format!(
                            "record length mismatch local={local_peer} remote={} len={len} \
                             expected={RECORD_LEN}",
                            lane.peer_id
                        ));
                    }
                    lane.accept_frame(local_peer, &frame)?;
                    progressed = true;
                }
                Err(IvshmemError::TimedOut) => {}
                Err(error) => {
                    return Err(format!(
                        "receive local={local_peer} remote={} failed: {error}",
                        lane.peer_id
                    ));
                }
            }
        }

        if started.elapsed() >= timeout {
            return Err(format!(
                "pairwise exchange timed out after {timeout:?} local={local_peer} sent={} rx={} \
                 ack_sent={} ack={}",
                lanes.data_sent_count(),
                lanes.data_received_count(),
                lanes.ack_sent_count(),
                lanes.ack_received_count()
            ));
        }
        if !progressed {
            thread::yield_now();
        }
    }
    Ok(())
}

struct MeshLanes<'a> {
    lanes: Vec<Lane<'a>>,
}

struct Lane<'a> {
    peer_id: u16,
    session: IvshmemSession<'a>,
    data_sent: bool,
    data_received: bool,
    ack_sent: bool,
    ack_received: bool,
}

impl<'a> MeshLanes<'a> {
    fn open(device: &'a IvshmemDevice, peer_ids: &[u16]) -> Result<Self, String> {
        let mut lanes = Vec::with_capacity(peer_ids.len());
        for &peer_id in peer_ids {
            match ivshmem_open_peer(device, peer_id) {
                Ok(session) => lanes.push(Lane {
                    peer_id,
                    session,
                    data_sent: false,
                    data_received: false,
                    ack_sent: false,
                    ack_received: false,
                }),
                Err(error) => {
                    close_lanes(lanes);
                    return Err(format!("open peer {peer_id} failed: {error}"));
                }
            }
        }
        Ok(Self { lanes })
    }

    fn len(&self) -> usize {
        self.lanes.len()
    }

    fn is_complete(&self) -> bool {
        self.lanes.iter().all(Lane::is_complete)
    }

    fn data_sent_count(&self) -> usize {
        self.lanes.iter().filter(|lane| lane.data_sent).count()
    }

    fn data_received_count(&self) -> usize {
        self.lanes.iter().filter(|lane| lane.data_received).count()
    }

    fn ack_sent_count(&self) -> usize {
        self.lanes.iter().filter(|lane| lane.ack_sent).count()
    }

    fn ack_received_count(&self) -> usize {
        self.lanes.iter().filter(|lane| lane.ack_received).count()
    }

    fn verify_complete(&self, local_peer: u16, max_peers: u32) -> Result<(usize, usize), String> {
        let expected = max_peers
            .checked_sub(1)
            .and_then(|count| usize::try_from(count).ok())
            .ok_or_else(|| format!("invalid peer count {max_peers}"))?;
        let rx = self.data_received_count();
        let ack = self.ack_received_count();
        if self.len() != expected {
            return Err(format!(
                "local={local_peer} opened {} handles expected={expected}",
                self.len()
            ));
        }
        for lane in &self.lanes {
            if !lane.is_complete() {
                return Err(format!(
                    "local={local_peer} peer={} incomplete data_sent={} rx={} ack_sent={} ack={}",
                    lane.peer_id,
                    lane.data_sent,
                    lane.data_received,
                    lane.ack_sent,
                    lane.ack_received
                ));
            }
        }
        if rx != expected || ack != expected {
            return Err(format!(
                "local={local_peer} delivered rx={rx} ack={ack} expected={expected}"
            ));
        }
        Ok((rx, ack))
    }
}

impl Lane<'_> {
    fn is_complete(&self) -> bool {
        self.data_sent && self.data_received && self.ack_sent && self.ack_received
    }

    fn accept_frame(&mut self, local_peer: u16, frame: &[u8; RECORD_LEN]) -> Result<(), String> {
        validate_header(self.peer_id, local_peer, frame)?;
        match frame[8] {
            KIND_DATA => {
                validate_check_bytes(self.peer_id, local_peer, KIND_DATA, frame)?;
                if self.data_received {
                    return Err(format!(
                        "duplicate DATA local={local_peer} remote={}",
                        self.peer_id
                    ));
                }
                self.data_received = true;
            }
            KIND_ACK => {
                validate_check_bytes(self.peer_id, local_peer, KIND_ACK, frame)?;
                if self.ack_received {
                    return Err(format!(
                        "duplicate ACK local={local_peer} remote={}",
                        self.peer_id
                    ));
                }
                self.ack_received = true;
            }
            kind => {
                return Err(format!(
                    "unexpected kind={kind} local={local_peer} remote={}",
                    self.peer_id
                ));
            }
        }
        Ok(())
    }
}

fn expected_remotes(local_peer: u16, max_peers: u32) -> Result<Vec<u16>, String> {
    let max_peers =
        u16::try_from(max_peers).map_err(|_| format!("max_peers={max_peers} exceeds u16"))?;
    if local_peer >= max_peers {
        return Err(format!("local peer {local_peer} is outside 0..{max_peers}"));
    }
    Ok((0..max_peers)
        .filter(|peer_id| *peer_id != local_peer)
        .collect())
}

fn encode_frame(source: u16, destination: u16, kind: u8) -> [u8; RECORD_LEN] {
    let mut frame = [0u8; RECORD_LEN];
    frame[..4].copy_from_slice(&MESH_MAGIC);
    frame[4..6].copy_from_slice(&source.to_le_bytes());
    frame[6..8].copy_from_slice(&destination.to_le_bytes());
    frame[8] = kind;
    for (index, byte) in frame[9..].iter_mut().enumerate() {
        *byte = check_byte(source, destination, kind, 9 + index);
    }
    frame
}

fn validate_header(
    expected_source: u16,
    expected_destination: u16,
    frame: &[u8; RECORD_LEN],
) -> Result<(), String> {
    if !frame.starts_with(&MESH_MAGIC) {
        return Err(format!(
            "invalid magic local={expected_destination} remote={expected_source} magic={:?}",
            &frame[..4]
        ));
    }
    let source = u16::from_le_bytes([frame[4], frame[5]]);
    let destination = u16::from_le_bytes([frame[6], frame[7]]);
    if source != expected_source || destination != expected_destination {
        return Err(format!(
            "header mismatch expected={expected_source}->{expected_destination} \
             actual={source}->{destination}"
        ));
    }
    Ok(())
}

fn validate_check_bytes(
    source: u16,
    destination: u16,
    kind: u8,
    frame: &[u8; RECORD_LEN],
) -> Result<(), String> {
    for (index, &actual) in frame[9..].iter().enumerate() {
        let byte_index = 9 + index;
        let expected = check_byte(source, destination, kind, byte_index);
        if actual != expected {
            return Err(format!(
                "check byte mismatch index={byte_index} source={source} destination={destination} \
                 kind={kind} actual={actual:#04x} expected={expected:#04x}"
            ));
        }
    }
    Ok(())
}

fn check_byte(source: u16, destination: u16, kind: u8, index: usize) -> u8 {
    // `index` is the absolute record byte offset (9..=15), matching the shared
    // cross-system wire contract.
    (source.wrapping_mul(17)
        ^ destination.wrapping_mul(31)
        ^ u16::from(kind).wrapping_mul(13)
        ^ index as u16) as u8
}

fn close_lanes(lanes: Vec<Lane<'_>>) {
    for lane in lanes {
        let _ = ivshmem_close(lane.session);
    }
}

fn keep_handles_alive() -> ! {
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn stringify(error: impl ToString) -> String {
    error.to_string()
}
