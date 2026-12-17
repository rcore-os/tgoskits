//! Shared buffer sizes and queue limits.
//!
//! These constants define ax-net's default memory budget for protocol sockets,
//! smoltcp packet buffers, listen queues, and pending ARP packets. They are
//! intentionally centralized so embedded targets can
//! audit memory growth without chasing per-protocol magic numbers.
//!
//! # Sizing Policy
//!
//! The values favor predictable bounded memory over unbounded allocation. Socket
//! buffers are large enough for common POSIX workloads. Hardware queue and DMA
//! ring capacities come from `NetPollGroupParts` rather than protocol-layer
//! constants. If a value is raised, consider the total cost across all sockets,
//! not only the cost of one queue.

pub const STANDARD_MTU: usize = 1500;

// The ESP32-S31 board leaves about 1.8 MiB of kernel heap after boot, so
// default desktop-sized socket buffers cannot fit alongside Wi-Fi/BLE.
// The board build selects bounded, small-memory buffers.
#[cfg(feature = "esp32s31-lowmem")]
pub const TCP_RX_BUF_LEN: usize = 16 * 1024;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const TCP_RX_BUF_LEN: usize = 256 * 1024;
#[cfg(feature = "esp32s31-lowmem")]
pub const TCP_TX_BUF_LEN: usize = 16 * 1024;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const TCP_TX_BUF_LEN: usize = 256 * 1024;
#[cfg(feature = "esp32s31-lowmem")]
pub const UDP_RX_BUF_LEN: usize = 16 * 1024;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const UDP_RX_BUF_LEN: usize = 64 * 1024;
#[cfg(feature = "esp32s31-lowmem")]
pub const UDP_TX_BUF_LEN: usize = 16 * 1024;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const UDP_TX_BUF_LEN: usize = 64 * 1024;
#[cfg(feature = "esp32s31-lowmem")]
pub const RAW_RX_BUF_LEN: usize = 8 * 1024;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const RAW_RX_BUF_LEN: usize = 64 * 1024;
#[cfg(feature = "esp32s31-lowmem")]
pub const RAW_TX_BUF_LEN: usize = 8 * 1024;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const RAW_TX_BUF_LEN: usize = 64 * 1024;
#[cfg(feature = "esp32s31-lowmem")]
pub const LISTEN_QUEUE_SIZE: usize = 32;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const LISTEN_QUEUE_SIZE: usize = 512;
#[cfg(feature = "esp32s31-lowmem")]
pub const SOCKET_BUFFER_SIZE: usize = 16;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const SOCKET_BUFFER_SIZE: usize = 64;

/// Kernel stack size for network executor threads.
#[cfg(feature = "esp32s31-lowmem")]
pub const NET_THREAD_STACK_SIZE: usize = 64 * 1024;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const NET_THREAD_STACK_SIZE: usize = 256 * 1024;

/// Number of outbound packets that can be queued while waiting for ARP
/// resolution of the next hop.
///
/// 32 was too small in practice: applications that fan out 10-20 concurrent
/// TCP connections at startup (browsers, HTTP clients, CLIs that talk to an
/// AI/cloud API) overflow the queue with their first SYN burst before the
/// gateway ARP reply arrives, and the excess packets are silently dropped.
/// Long-running streams that outlive [`NEIGHBOR_TTL`] also re-enter the
/// queue when the cached neighbour expires mid-flow.
///
/// 128 slots (~189 KiB at 1514 bytes per packet) covers the bursts these
/// applications produce while keeping the boot-time heap footprint small
/// enough for the 128 MiB QEMU defaults that the test rigs use.
#[cfg(feature = "esp32s31-lowmem")]
pub const ETHERNET_MAX_PENDING_PACKETS: usize = 32;
#[cfg(not(feature = "esp32s31-lowmem"))]
pub const ETHERNET_MAX_PENDING_PACKETS: usize = 128;
