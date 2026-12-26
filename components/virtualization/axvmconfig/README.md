<h1 align="center">axvmconfig</h1>

<p align="center">A VM configuration library for ArceOS-Hypervisor</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/axvmconfig.svg)](https://crates.io/crates/axvmconfig)
[![Docs.rs](https://docs.rs/axvmconfig/badge.svg)](https://docs.rs/axvmconfig)
[![Rust](https://img.shields.io/badge/edition-2021-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

English | [中文](README_CN.md)

# Introduction

`axvmconfig` provides VM configuration types and validation for ArceOS-Hypervisor. It is maintained as part of the TGOSKits component set and is intended for Rust projects that integrate with ArceOS, AxVisor, or related low-level systems software.

## Quick Start

### Installation

Add this crate to your `Cargo.toml`:

```toml
[dependencies]
axvmconfig = "0.4.2"
```

### Run Check and Test

```bash
# Enter the crate directory
cd components/virtualization/axvmconfig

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

### Example

```rust
use axvmconfig as _;

fn main() {
    // Integrate `axvmconfig` into your project here.
}
```

### Documentation

Generate and view API documentation:

```bash
cargo doc --no-deps --open
```

Online documentation: [docs.rs/axvmconfig](https://docs.rs/axvmconfig)

# Contributing

1. Fork the repository and create a branch
2. Run local format and checks
3. Run local tests relevant to this crate
4. Submit a PR and ensure CI passes

# License

Licensed under the Apache License, Version 2.0. See [LICENSE](./LICENSE) for details.
