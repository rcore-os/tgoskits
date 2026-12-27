<h1 align="center">TGOSKits</h1>

<p align="center">A Rust workspace for ArceOS, StarryOS and Axvisor</p>

<div align="center">

[![Build & Test](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml/badge.svg)](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml)
[![Nightly Benchmarks](https://img.shields.io/badge/nightly-benchmarks-blueviolet.svg)](https://rcore-os.cn/tgoskits/benchmark/)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

English | [中文](README_CN.md) · [Website](https://rcore-os.cn/tgoskits/) · [Overview](https://rcore-os.cn/tgoskits/docs/introduction/overview)

## 1. Quick start

Boot StarryOS in QEMU and explore its interactive shell. No board is required. Clone the repository on a Linux development machine, or open the root of an existing checkout.

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits
```

### 1.1 Run with Studio

Open the repository in a coding assistant that supports project skills. The [Studio skill](.agents/skills/studio/SKILL.md) is included. **Send this line in chat.**

```text
$studio Run StarryOS
```

The assistant prepares an experiment and boots StarryOS. If asked, specify your browser’s operating system, shell and SSH destination. Paste the returned command into **a terminal on the computer running your browser**. Open the active experiment on the Studio overview. When you see `root@starry:~#`, select **Take control** (接管输入). Refreshing or closing the page leaves the guest running. Select **Stop** (停止) to end the session.

To prepare an experiment without starting QEMU, ask `$studio Configure StarryOS`. Select **Run** in Experiments when ready. You can also request a development task such as `$studio Develop an RK3588 Ethernet driver`. See the [Studio quick start](https://rcore-os.cn/tgoskits/agent) and [connection guide](tools/hardware-kit/README.md).

### 1.2 Run in a terminal

With the [toolchain and x86_64 QEMU](https://rcore-os.cn/tgoskits/docs/quickstart/overview) installed, run these commands from the repository root. The first updates the workspace’s default build configuration. The second boots StarryOS into its shell.

```bash
cargo xtask starry defconfig qemu-x86_64
cargo xtask starry qemu
```

To run the automated Rust Hello World test, use `cargo xtask starry app qemu -t qemu/rust-hello --arch x86_64`. This test checks the output and exits.

## 2. Development environment

ArceOS, StarryOS and Axvisor share the `cargo xtask` commands for builds, QEMU runs and tests. The first Studio installation also requires Python 3, Node.js (24 recommended) and npm.

### 2.1 Environment Setup

The project container includes Rust, QEMU and cross-compilation tools. Start it from the repository root, then run the `defconfig` and `qemu` commands above inside the container.

```bash
docker pull ghcr.io/rcore-os/tgoskits-container:latest
docker run -it --rm \
  -v "$(pwd)":/workspace \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest
```

If you do not use the container, prepare at least Rust, basic build tools, and common QEMU packages. The recommended QEMU version is 11.1.1, matching the container and CI environment; distribution packages are usually enough for quick trials, but switch to the container if a target is missing or behavior differs. On Ubuntu, install the host tools with the following commands.

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
sudo apt update
sudo apt install -y cmake make ninja-build pkg-config e2fsprogs fakeroot
sudo apt install -y qemu-system-arm qemu-system-riscv64 qemu-system-x86
cargo install cargo-binutils
```

See [quick start overview](https://rcore-os.cn/tgoskits/docs/quickstart/overview) and [container images](https://rcore-os.cn/tgoskits/docs/ci/publishing/containers) for the full environment guide.

### 2.2 QEMU Verification

First confirm that common QEMU commands are available, preferably matching QEMU 11.1.1 from the container and CI environment.

```bash
qemu-system-riscv64 --version
qemu-system-aarch64 --version
qemu-system-x86_64 --version
qemu-system-loongarch64 --version
```

Run the following commands from the repository root to boot each system on AArch64 QEMU.

```bash
# ArceOS: run the default Hello World
cargo xtask arceos qemu --arch aarch64

# StarryOS: prepare rootfs before the first run
cargo xtask starry rootfs --arch aarch64
cargo xtask starry qemu --arch aarch64

# Axvisor: run a Hypervisor QEMU scenario
cargo xtask axvisor qemu --arch aarch64
```

For an interactive ArceOS shell, pass `--package arceos-shell`. For more systems, architecture combinations, and QEMU options, see the [quick start overview](https://rcore-os.cn/tgoskits/docs/quickstart/overview) and the [command reference](https://rcore-os.cn/tgoskits/docs/build/commands).

## 3. Repository

TGOSKits brings multiple standalone subprojects into the root repository through Git Subtree and provides unified entry points for building, running, testing, and documentation. The directories group code by system, component and tool.

```text
tgoskits/
├── apps/                      # ArceOS and StarryOS application packages
├── benchmarks/                # benchmark suites and reports
├── bootloader/                # UEFI and platform bootloaders
├── components/                # reusable component crates
├── container/                 # CI and development container images
├── drivers/                   # reusable drivers and driver subsystems
├── fs/                        # filesystem crates
├── memory/                    # memory-management crates
├── net/                       # networking crates
├── os/
│   ├── arceos/                # ArceOS modular kernel
│   ├── StarryOS/              # StarryOS Linux-compatible OS
│   └── axvisor/               # Axvisor Type-I Hypervisor
├── platforms/                 # platform and board support crates
├── test-suit/                 # system-level test cases
├── tools/                     # repository and development tools
├── virtualization/            # virtualization support crates
├── xtask/                     # unified root command entry
├── scripts/                   # repository maintenance, test, and sync scripts
└── docs/                      # Docusaurus documentation site
```

For subtree synchronization, component layering, and development conventions, see [repository structure and collaboration](https://rcore-os.cn/tgoskits/docs/contributing/repo) and the [architecture overview](https://rcore-os.cn/tgoskits/docs/architecture/overview).

## 4. Contributing

The scope of your change determines whether to open an issue before submitting a pull request.

1. Open a PR directly for a small, clearly scoped bug fix. If you only want to report a bug, open an issue. For a larger fix or a new feature, discuss and agree on the approach in an issue before implementing it or opening a PR.
2. Develop from `dev`.
3. Include "current problem", "proposed changes", and "validation" in the PR body. For bug fixes, describe the trigger, impact, and reproduction or regression evidence.
4. Run the checks needed for the change and record actual results and any unverified scope in the PR.

See the [contribution guide](./docs/community/contributing.md) for reporting issues, preparing changes, and following up on PR reviews.

## 5. License

TGOSKits as a whole is licensed under [Apache-2.0](./LICENSE). Some subtree components may include their own license files; if there is any difference, use the license file in the component directory as the source of truth.
