use ax_std::{string::String, time::Duration};

mod mesh;

// Ninety-nine peers form C(99, 2) = 4,851 unordered pairs.
const WIDE_MAX_PEERS: u32 = 99;
const WIDE_TIMEOUT: Duration = Duration::from_secs(600);
const MIXED_MAX_PEERS: u32 = 4;
const MIXED_TIMEOUT: Duration = Duration::from_secs(60);

pub fn run_wide() -> Result<(), String> {
    mesh::run(mesh::Topology {
        max_peers: WIDE_MAX_PEERS,
        timeout: WIDE_TIMEOUT,
        reopen_pending_lane: false,
    })
}

pub fn run_mixed() -> Result<(), String> {
    mesh::run(mesh::Topology {
        max_peers: MIXED_MAX_PEERS,
        timeout: MIXED_TIMEOUT,
        reopen_pending_lane: true,
    })
}
