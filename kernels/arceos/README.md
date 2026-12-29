<h1 align="center">ArceOS</h1>

<p align="center">An experimental modular operating system (or unikernel) written in Rust</p>

<div align="center">

[![CI](https://github.com/arceos-org/arceos/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/arceos-org/arceos/actions/workflows/build.yml)
[![CI](https://github.com/arceos-org/arceos/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/arceos-org/arceos/actions/workflows/test.yml)
[![Docs](https://img.shields.io/badge/docs-pages-green)](https://arceos-org.github.io/arceos/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

English | [中文](README_CN.md)

ArceOS was inspired a lot by [Unikraft](https://github.com/unikraft/unikraft).

Working in progress.

> **TGOSKits workspace note:** this is the upstream ArceOS README retained in
> the `kernels/arceos` subtree. In this repository the supported build and run entry
> point for Rust and C applications is the root `cargo xtask arceos` command.

## TGOSKits workspace entry points

Run these commands from the TGOSKits workspace root. The Rust application is a
workspace package, so the root `xtask` entry point resolves its build config,
target, and QEMU configuration without the legacy ArceOS Make variables.

```bash
cargo xtask arceos build --package arceos-helloworld --arch aarch64
cargo xtask arceos qemu --package arceos-helloworld --arch aarch64
```

Applications live under [`apps/arceos`](../../apps/arceos) in this workspace.
Use `cargo xtask arceos --help` for the current command and option set.

## Features & TODOs

* [x] Architecture: x86_64, riscv64, aarch64, loongarch64
* [x] Platform: QEMU pc-q35 (x86_64), virt (riscv64/aarch64/loongarch64)
* [x] Multi-thread
* [x] FIFO/RR/CFS scheduler
* [x] VirtIO net/blk/gpu drivers
* [x] TCP/UDP net stack using [smoltcp](https://github.com/smoltcp-rs/smoltcp)
* [x] Synchronization/Mutex
* [x] SMP scheduling with [per-cpu run queue](https://github.com/arceos-org/arceos/discussions/181)
* [x] File system
* [ ] Compatible with Linux apps
* [ ] Interrupt driven device I/O
* [ ] Async I/O

## Quick Start

### Build and Run through Docker

Install [Docker](https://www.docker.com/) in your system.

Build the shared development image from the workspace root:

```bash
docker build -t tgoskits-ci:base -f tools/containers/Dockerfile .
```

Create a container and build/run app:

```bash
docker run -it -v "$(pwd):/workspace" -w /workspace tgoskits-ci:base bash

# Now build/run app in the container
cargo xtask arceos build --package arceos-helloworld --arch aarch64
cargo xtask arceos qemu --package arceos-helloworld --arch aarch64
```

### Manually Build and Run

#### 1. Install Build Dependencies

Install [cargo-binutils](https://github.com/rust-embedded/cargo-binutils) to use `rust-objcopy` and `rust-objdump` tools:

```bash
cargo install cargo-binutils
```

##### Dependencies for running apps

```bash
# for Debian/Ubuntu
sudo apt-get install qemu-system
# for macos
brew install qemu
```

##### Dependencies for building C apps (optional)

Install `libclang-dev`:

```bash
sudo apt install libclang-dev
```

Download & install [musl](https://musl.cc) toolchains:

```bash
# download
wget https://musl.cc/aarch64-linux-musl-cross.tgz
wget https://musl.cc/riscv64-linux-musl-cross.tgz
wget https://musl.cc/x86_64-linux-musl-cross.tgz
wget https://github.com/LoongsonLab/oscomp-toolchains-for-oskernel/releases/download/loongarch64-linux-musl-cross-gcc-13.2.0/loongarch64-linux-musl-cross.tgz
# install
tar zxf aarch64-linux-musl-cross.tgz
tar zxf riscv64-linux-musl-cross.tgz
tar zxf x86_64-linux-musl-cross.tgz
tar zxf loongarch64-linux-musl-cross.tgz
# exec below command in bash OR add below info in ~/.bashrc
export PATH=`pwd`/x86_64-linux-musl-cross/bin:`pwd`/aarch64-linux-musl-cross/bin:`pwd`/riscv64-linux-musl-cross/bin:`pwd`/loongarch64-linux-musl-cross/bin:$PATH
```

Other systems and arch please refer to [Qemu Download](https://www.qemu.org/download/#linux)

#### 2. Build & Run

```bash
# build and run the workspace application through xtask
cargo xtask arceos build --package arceos-helloworld --arch aarch64
cargo xtask arceos qemu --package arceos-helloworld --arch aarch64
```

The current example package is `arceos-helloworld`, located under
`apps/arceos/helloworld`. More examples can be found in
[`apps/arceos`](../../apps/arceos) or the
[arceos-apps](https://github.com/arceos-org/arceos-apps) repository.

`<arch>` should be one of `riscv64`, `aarch64`, `x86_64`, `loongarch64`.

The root `xtask` resolves the application package and its build configuration.
If the generated default is unsuitable, pass an explicit build config with
`--config <path>`; that file selects the logical target, features, log level,
and SMP build settings. Use `cargo xtask arceos --help` for the current command
and option set.

For example, to run the [httpserver](../../apps/arceos/httpserver) on
`qemu-system-aarch64` with 4 cores:

```bash
cargo xtask arceos qemu \
  --package arceos-httpserver \
  --arch aarch64 \
  --smp 4 \
  --qemu-config apps/arceos/httpserver/qemu-aarch64.toml
```

The QEMU config selects devices and boot arguments.

## How to write ArceOS apps

### Rust

An application is a library. The platform calls its public `run` function after the kernel and standard library have initialized. See [Hello World](../../apps/arceos/helloworld) and the [platform binary](../../platforms/axplat-dyn/bin/arceos).

```rust
pub fn run() {
    println!("Hello, world!");
}
```

### C

Put `main.c` and the other C sources in a single source directory. Set `app-c`
to that directory relative to the build configuration file. For example,
`c-app.toml` next to the `my-app` directory can contain:

```toml
app-c = "my-app"
target = "aarch64-unknown-none-softfloat"
features = ["alloc", "paging", "net"]
```

From the workspace root, build and run the application:

```bash
cargo xtask arceos build --config c-app.toml
cargo xtask arceos qemu --config c-app.toml \
  --qemu-config platforms/axplat-dyn/boards/qemu-aarch64/arceos/qemu-aarch64.toml
```

See the [C build configuration](../../docs/docs/build/arceos/build.md#2-c-应用构建)
for source discovery and output formats.

## How to build ArceOS for specific devices

ArceOS now uses the mandatory `axplat-dyn` platform path for supported
architectures. Board-specific support should extend the runtime discovery path
through `somehal`, firmware tables, FDT/ACPI data, or device probes instead of
selecting a platform crate or platform config file in the in-tree build flow.

The build configuration selects the device drivers through `features`. Run
`cargo xtask arceos config ls` to see the available presets.

## How to integrate a platform

Depend on `arceos` and use `#[platform::export] impl platform::Platform for Machine` with `use arceos::platform;` to select the final image's hardware providers. Pass the primary boot token to `arceos::Kernel::<Machine>::new(boot).run(application)`, or use `.run_rust_main()` with `std-compat`. With `smp`, each released CPU passes its own token to `arceos::Kernel::<Machine>::start_secondary(boot)`. The [standalone platform](../../platforms/static-virt) shows both an existing architecture with `builtin-arch` and a platform-supplied CPU backend. See the [kernel manifest](Cargo.toml) for optional capabilities.

## Design

![](doc/figures/ArceOS.svg)
