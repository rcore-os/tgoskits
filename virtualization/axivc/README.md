<h1 align="center">axivc</h1>

<p align="center">Shared-memory protocol helpers for AxVisor inter-VM communication</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/axivc.svg)](https://crates.io/crates/axivc)
[![Docs.rs](https://docs.rs/axivc/badge.svg)](https://docs.rs/axivc)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

English | [中文](README_CN.md)

# Overview

`axivc` is a `#![no_std]` shared-memory protocol crate used after AxVisor maps
one IVC channel into a publisher and a subscriber. It provides:

- two independent single-producer/single-consumer directions;
- fixed-size opaque slot rings with Release/Acquire publication;
- Message V1 framing, validation, fragmentation, reassembly, and aborts;
- nonblocking partial-progress APIs for messages larger than the whole ring;
- owner-only ivshmem output-region transport with per-session incarnation
  handshakes;
- peer-event helpers for IRQ wakeup with bounded fallback polling.

Hypercalls, GPA mapping, IRQ registration, blocking waits, notifications, and
application protocols remain in guest OS glue. In particular, request/ack kinds
and application sequence numbers are payload bytes; they are not transport
fields.

# Layering

```text
application payload (RPC, request/ack, file chunk, ...)
IvcMessageSender / IvcMessageReceiver (Message V1 slots)
opaque SPSC rings in IvcRegion
IvshmemMessagePort (owner-writable TX / peer-read-only RX regions)
AxVisor HVC mapping and guest notify glue
```

The ring never interprets a slot. Message framing never invokes a hypercall or
runtime service.

# ivshmem Output Regions

Each ivshmem peer supplies its own writable output section and maps the peer's
output section read-only. The first 8192 bytes of each section form the message
channel: a 256-byte atomic header followed by 31 256-byte-aligned slots. That
channel fills exactly two 4 KiB pages with no internal hole, so a page-multiple
lane stride never leaves a gap between the channel and its payload window. The
owner writes its TX tail, RX head, and slots in its own section; reads of the
peer section are restricted to its corresponding atomic fields and slots.

```rust
# use axivc::{IvshmemMessageError, IvshmemMessagePort};
unsafe fn connect<'a>(
    local_output: *mut u8,
    local_len: usize,
    peer_output: *const u8,
    peer_len: usize,
) -> Result<axivc::IvcEndpoints<'a>, IvshmemMessageError> {
    // SAFETY: the device layer supplies coherent, non-overlapping mappings and
    // this peer is the sole writer of `local_output`.
    let mut port = IvshmemMessagePort::attach(local_output, local_len, peer_output, peer_len)?;
    // SAFETY: this function's caller guarantees no endpoint from an older
    // generation remains live.
    unsafe { port.begin_session() }?;
    port.try_connect()
}
```

`begin_session` publishes a nonzero incarnation, incrementing the persisted
value and refusing wrap to zero. `begin_session_with_epoch` also publishes the
device-level slot epoch, so a rebuilt peer that restarts its incarnation counter
at one is still recognised as a different session. Each side acknowledges a
stable `(incarnation, peer epoch)` before `try_connect` returns Message V1
endpoints. Every producer or consumer operation then checks both incarnations,
both reciprocal acknowledgements, both published epochs, and the two ring cursor
windows; a restarted or corrupted peer therefore yields
`IvcMessageError::SessionLost` or `IvcMessageError::CursorOutOfRange` instead of
reusing old cursors or slots, and never a silently empty ring. `Drop` invalidates
a session that the port still owns. PCI discovery, BAR mapping, doorbells,
State transitions, and non-coherent cache maintenance remain device/OS
responsibilities.

# Message V1

Each 256-byte slot starts with a manually encoded 24-byte little-endian header:

| Offset | Size | Field |
|---:|---:|---|
| `0x00` | 1 | version (`1`) |
| `0x01` | 1 | `FIRST`, `LAST`, `ABORT` flags |
| `0x02` | 2 | header length (`24`) |
| `0x04` | 4 | fragment length |
| `0x08` | 8 | transport message ID |
| `0x10` | 8 | complete payload length |
| `0x18` | up to 232 | fragment bytes |

Frames of one message are contiguous. The sender assigns nonzero transport IDs,
automatically writes flags and lengths, and never interleaves messages. The
receiver rejects unknown versions/flags, malformed lengths, changed IDs or total
lengths, and incorrect `LAST` boundaries.

The shared region layout version is **3**, incompatible with the old v2
fixed-request/ack slot format. A v2 peer and a v3 peer explicitly reject each
other. The publish/subscribe/notify HVC ABI is unchanged.

# Nonblocking API

Start a message, then repeatedly provide the unconsumed input suffix:

```rust
# use axivc::{IvcMessageError, IvcMessageSender};
fn send_step(
    sender: &mut IvcMessageSender<'_>,
    payload: &[u8],
    consumed: &mut usize,
) -> Result<bool, IvcMessageError> {
    let progress = sender.try_write(&payload[*consumed..])?;
    *consumed += progress.consumed();
    // Guest glue may notify once when published_slots() is nonzero.
    Ok(progress.is_complete())
}
```

`try_write` returns zero progress when the ring is full and preserves sender
state for a later retry. A message can therefore exceed both one slot and all
in-flight slots of its ring (32 for an HVC ring, 31 for an ivshmem lane).

A receiver may inspect untrusted metadata without consuming `FIRST`:

```rust
# use axivc::{IvcMessageError, IvcMessageReceiver};
fn receive_step(
    receiver: &mut IvcMessageReceiver<'_>,
    output: &mut [u8],
) -> Result<bool, IvcMessageError> {
    let progress = receiver.try_read(output)?;
    // Append only output[..progress.written()] to the application sink.
    Ok(progress.is_complete())
}
```

A slot fragment is never partially consumed. If the first available fragment
does not fit, `BufferTooSmall` is returned and the ring head is unchanged. Use
`try_discard` to drain a message rejected by application resource policy.
Callers that need application-level atomic visibility must stage streaming
output themselves until `LAST` is observed.

# Guest Flow

1. Publish or subscribe with `axhvc` and map the returned GPA.
2. The publisher calls `unsafe { region.initialize() }` exactly once for a
   fresh channel generation, before either role attaches.
3. The subscriber validates `channel_header_matches`, then waits for
   `protocol_header_matches`.
4. Attach exactly once with `publisher_endpoints` or `subscriber_endpoints`.
5. Split with `IvcEndpoints::into_parts` and move sender/receiver into their
   owning tasks.
6. Notify the peer after publishing slots or releasing ring capacity; wait or
   poll when an operation makes no progress.

The publisher now uses a shared `&IvcRegion` mapping. Initialization therefore
expresses its uniqueness requirement as an unsafe caller contract instead of
requiring an exclusive `&mut IvcRegion`. Axvisor's fresh backing is fully zeroed
and its host header is installed before publication; this does not mean guest
protocol initialization is complete. A subscriber may poll the atomic protocol
metadata while the publisher initializes, but it must observe the final Release
magic before attaching.

A region may be initialized again only after every endpoint and in-flight slot
operation in every address space has stopped and no new attachment or stale
readiness result can race with the reset. Dropping a local endpoint or clearing
the magic does not prove that condition. The unsafe initialization and
attachment contracts together prevent a reset from racing with producers and
consumers on `UnsafeCell` slot bytes.

# Compatibility and Limits

- Each HVC channel currently admits one publisher and one subscriber because
  both rings are single-producer/single-consumer. Multi-peer support is tracked
  in [tgoskits#1238](https://github.com/rcore-os/tgoskits/issues/1238) and will
  require a versioned per-peer memory layout.
- `IVC_SLOT_SIZE` is 256 bytes, `IVC_SLOT_FRAGMENT_CAPACITY` is 232 bytes,
  and `IVC_RING_CAPACITY` is 32. Each slot is 256-byte aligned.
- `IvcRegion` occupies 17152 bytes with rings at offsets 256 and 8704;
  each ring occupies 8448 bytes and its slots begin at offset 256.
  `protocol_header_matches` rejects incompatible v3 layouts as well as v2.
- Message V1 does not interleave messages, retransmit, reorder, or allocate.
- Peers must use the same region layout and slot parameters; matching region
  versions alone does not guarantee compatibility.
- ivshmem message layout version 2 supports one SPSC lane per peer output pair.
  A lane channel is 8192 bytes (`IVSHMEM_MESSAGE_CHANNEL_SIZE`) with
  `IVSHMEM_RING_CAPACITY` = 31 slots, and every lane reserves its payload window
  at byte 8192 (`IVSHMEM_LANE_PAYLOAD_OFFSET`). A 16 KiB lane stride therefore
  offers an 8 KiB payload window.
- `IvshmemMessagePort::attach_lane` is the guarded entry point for multi-peer
  profiles: it rejects any range that is not exactly `IvshmemLaneLayout::lane_stride`
  bytes, so a whole owner output cannot be attached as one lane.
- Direct payloads are accessed only through bounded safe methods
  (`IvshmemPayloadWriter::write_bytes`, `fill_bytes`, `IvshmemPayloadView::read_bytes`).
  No API hands out `&[u8]` or `&mut [u8]` over peer-visible memory; `as_ptr` and
  `as_mut_ptr` stay `unsafe` for zero-copy C callers. The raw read-only peer view
  requires 32-bit atomics and the documented read-only-memory guarantee for
  small Relaxed atomic loads; Acquire loads use a Relaxed load followed by an
  Acquire fence. PCI BARs, doorbells, MSI-X, mapping, and State lifecycle are
  outside this protocol revision.
- `PeerEpochTracker`, `MessageRecordEndpoint`, and `RecordProgress` are exported
  so every guest adapter shares one epoch tracker and one record-streaming trait
  instead of importing another application crate.

# Development

Use the workspace `xtask` flow for validation. The active end-to-end targets are
`qemu/aarch64/ivshmem-mesh`, the prepared-input-only `qemu/aarch64/ivshmem-mix`, and
the Orange Pi native Zephyr-to-StarryOS benchmark. `ivshmem-mesh` is the only
ivshmem end-to-end case selected by the current AxVisor QEMU CI; it builds 99
ArceOS peers and must cover all 4851 peer pairs and 9702 directed directions.

```bash
cargo fmt
cargo xtask test
cargo xtask clippy --package axivc
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mesh
```

`ivshmem-mix` runs ArceOS, Linux, StarryOS, and Zephyr as four peers and checks all
six peer pairs in both directions. It is a manual case until CI has validated,
bundled inputs. Before running it, provide an Image and matching KDIR for the
Linux guest, build `ivshmem.ko` against that exact KDIR, and provide a matching
Zephyr SDK, Zephyr source tree, and guest artifacts built from the same source
state. Missing or mismatched prerequisites must fail before guest startup:

```bash
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mix
```

The native board benchmark requires a physical Orange Pi 5 Plus and prepared,
checksummed StarryOS/Zephyr artifacts. It remains manual because the required
tgosimages bundle and runner inputs are not part of the current CI matrix:

```bash
AXIVC_BENCH_ARTIFACT_DIR=/path/to/ivc-stage \
  cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

See the [native benchmark input contract](../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md)
for the required artifact layout and checksums.

# License

This project is licensed under the Apache License 2.0. See [LICENSE](./LICENSE)
for details.
