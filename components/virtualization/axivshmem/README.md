<h1 align="center">axivshmem</h1>

<p align="center">Shared-memory protocol helpers for AxVisor inter-VM communication</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/axivshmem.svg)](https://crates.io/crates/axivshmem)
[![Docs.rs](https://docs.rs/axivshmem/badge.svg)](https://docs.rs/axivshmem)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

English | [中文](README_CN.md)

# Overview

`axivshmem` implements allocation-free Message V1 queues, session handshakes,
and direct shared payloads on ivshmem devices. Each pair of peers exchanges
messages in both directions. Guest adapters own device discovery, mappings,
interrupts, and blocking waits.

# ivshmem Output Regions

Each ivshmem peer supplies its own writable output section and maps the peer's
output section read-only. The first 8192 bytes of each section form the message
channel: a 256-byte atomic header followed by 31 256-byte-aligned slots. That
channel fills exactly two 4 KiB pages with no internal hole, so a page-multiple
lane stride never leaves a gap between the channel and its payload window. The
owner writes its TX tail, RX head, and slots in its own section; reads of the
peer section are restricted to its corresponding atomic fields and slots.

Keep the `IvshmemMessagePort` alive while using its endpoints. After both
peers begin a session, poll the handshake until it returns `Ready`, then
split the endpoints returned by `try_connect` with `into_parts`.

`begin_session` publishes a nonzero incarnation, incrementing the persisted
value and refusing wrap to zero. `begin_session_with_epoch` also publishes the
device-level slot epoch, so a rebuilt peer that restarts its incarnation counter
at one is still recognised as a different session. Each side acknowledges a
stable `(incarnation, peer epoch)` before `try_connect` returns Message V1
endpoints. Every producer or consumer operation then checks both incarnations,
both reciprocal acknowledgements, both published epochs, and the two ring cursor
windows; a restarted or corrupted peer therefore yields
`IvshmemMessageTransferError::SessionLost` or `IvshmemMessageTransferError::CursorOutOfRange` instead of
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

# Nonblocking API

Start a message, then repeatedly provide the unconsumed input suffix:

```rust
# use axivshmem::{IvshmemMessageTransferError, IvshmemMessageSender};
fn send_step(
    sender: &mut IvshmemMessageSender<'_>,
    payload: &[u8],
    consumed: &mut usize,
) -> Result<bool, IvshmemMessageTransferError> {
    let progress = sender.try_write(&payload[*consumed..])?;
    *consumed += progress.consumed();
    // Guest glue may notify once when published_slots() is nonzero.
    Ok(progress.is_complete())
}
```

`try_write` returns zero progress when the ring is full and preserves sender
state for a later retry. A message can therefore exceed both one slot and all
in-flight slots of its ring (31 per lane).

A receiver may inspect untrusted metadata without consuming `FIRST`:

```rust
# use axivshmem::{IvshmemMessageTransferError, IvshmemMessageReceiver};
fn receive_step(
    receiver: &mut IvshmemMessageReceiver<'_>,
    output: &mut [u8],
) -> Result<bool, IvshmemMessageTransferError> {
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

# Compatibility and Limits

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
the Orange Pi native Zephyr-to-Starry benchmark. `ivshmem-mesh` is the only
ivshmem end-to-end case selected by the current AxVisor QEMU CI; it builds 99
ArceOS peers and must cover all 4851 peer pairs and 9702 directed directions.

```bash
cargo fmt
cargo xtask test
cargo xtask clippy --package axivshmem
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mesh
```

`ivshmem-mix` runs ArceOS, Linux, Starry, and Zephyr as four peers and checks all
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
checksummed Starry/Zephyr artifacts. It remains manual because the required
tgosimages bundle and runner inputs are not part of the current CI matrix:

See the [native benchmark input contract](../../../tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md)
for the required artifact layout and checksums.

# License

This project is licensed under the Apache License 2.0. See [LICENSE](./LICENSE)
for details.
