<h1 align="center">rsext4</h1>

<p align="center">A lightweight ext4 file system</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/rsext4.svg)](https://crates.io/crates/rsext4)
[![Docs.rs](https://docs.rs/rsext4/badge.svg)](https://docs.rs/rsext4)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

English | [中文](README_CN.md)

# Introduction

`rsext4` provides A lightweight ext4 file system. It is maintained as part of the TGOSKits component set and is intended for Rust projects that integrate with ArceOS, AxVisor, or related low-level systems software.

## Quick Start

### Installation

Add this crate to your `Cargo.toml`:

```toml
[dependencies]
rsext4 = "0.3.0"
```

### Run Check and Test

```bash
# Enter the crate directory
cd components/fs/rsext4

# Format code
cargo fmt --all

# Run clippy
cargo clippy --all-targets --all-features

# Run tests
cargo test --all-features

# Build documentation
cargo doc --no-deps
```

## Integration

### Synchronization provider

`rsext4` requires only a non-recursive exclusive mutex. It does not require the
backend to sleep, provide priority inheritance, or be IRQ-safe. Applications
must bind one provider at the final link boundary through `rsext4::sync`.

| Contract | rsext4 requirement |
| --- | --- |
| Minimum capability | Exclusive ownership, Acquire on success, Release on unlock, nonblocking `try_lock`, and one paired release per successful acquisition |
| Call contexts | `try_get` never waits; writer and snapshot paths must be able to complete the work performed while holding the mutex |
| Work inside the lock | Mutation may grow, allocate/free, iterate, or copy the complete inode `BTreeMap` |
| Failure fallback | `try_get` attempts once; contention, paused transactions, invisible entries, and cache misses use the serialized filesystem path |
| Provider responsibility | Audit allocator blocking, callbacks, lock order, interrupt reentrancy, owner progress, and maximum IRQ-off duration |

`Mutex` allows callers to wait; this does not require the backend itself to
sleep. Do not put these writer paths under a non-sleeping lock if allocation can
sleep. On one CPU, a high-priority spinning waiter must not starve the owner.
An IRQ-saving backend is valid only when allocation cannot block, there is no
reentrancy, the owner can progress, and IRQ-off latency is acceptable.

- **Accept an IRQ-saving mutex** only after proving that allocation does not
  block in these call paths, there is no interrupt re-entry, a waiter cannot
  starve the owner on one CPU, and the worst IRQ-off duration is acceptable.
  The backend must restore the exact prior interrupt state.
- **Reject a non-sleeping backend** when inode-map growth can sleep, or when a
  high-priority spinner can prevent a lower-priority owner from running on one
  CPU. Switching to IRQ-save does not make blocking allocation or excessive
  IRQ-off time safe.

With a `lock_api` 0.5 provider, enable `lock-api` and bind exactly one mutex:

```toml
[dependencies]
rsext4 = { version = "0.10", features = ["lock-api"] }
```

```rust
// SAFETY: The backend is valid for all rsext4 callers, including map
// allocation and snapshot copying while the mutex is held.
rsext4::sync::bind_mutex!(unsafe crate::kernel::Rsext4RawMutex);
```

Call `bind_mutex!` once in the final program even when multiple libraries
re-export the mutex interface. A library that needs spin or rwlock capabilities
binds those separate families only when it actually uses them.

Trait checking proves the raw API shape, not scheduler, allocator, IRQ, or
reentrancy safety. The provider owner must review those runtime obligations.
The standalone, independent-workspace fixture under
`fixtures/lock-provider/` formats a real in-memory disk, mounts it, and reads a
known inode after linking a 0.5 backend. See its README for exact commands.

### Example

```rust
use rsext4 as _;

fn main() {
    // Integrate `rsext4` into your project here.
}
```

### Documentation

Generate and view API documentation:

```bash
cargo doc --no-deps --open
```

Online documentation: [docs.rs/rsext4](https://docs.rs/rsext4)

# Contributing

1. Fork the repository and create a branch
2. Run local format and checks
3. Run local tests relevant to this crate
4. Submit a PR and ensure CI passes

# License

Licensed under the Apache License, Version 2.0. See [LICENSE](./LICENSE) for details.
