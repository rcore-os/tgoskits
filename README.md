<h1 align="center">TGOSKits</h1>

<p align="center">An integrated Rust workspace for operating system and virtualization development</p>

<div align="center">

[![Build & Test](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml/badge.svg)](https://github.com/rcore-os/tgoskits/actions/workflows/ci.yml)
[![Nightly Benchmarks](https://img.shields.io/badge/nightly-benchmarks-blueviolet.svg)](https://rcore-os.cn/tgoskits/benchmark/)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

English | [中文](README_CN.md)

## Quick start

Choose the path that fits your workflow. Studio discovers existing test configurations and can create an isolated experiment from a board preset without changing the source configuration.

<table>
<tr>
<th>Manual use</th>
<th>Use an AI Agent</th>
</tr>
<tr>
<td valign="top">

On Linux, install the pinned Rust toolchain, Node.js 22.12+ and npm, then run:

```bash
cargo xtask studio
```

Open the printed `url` and enter the single-use pairing code within two minutes. In Studio, run existing ArceOS, StarryOS, or Axvisor cases, or create an isolated experiment from a preset, edit its configuration, preview the diff, and run it. Each checkout has its own port, and each run can select a local or remote server.

</td>
<td valign="top">

Copy the prompt below to Claude Code, Codex, Cursor, Trae, GitHub Copilot, or another AI Agent. The agent reads the repository rules and hardware skill, then returns a Studio link, run reference, and log location.

```text
Complete a reproducible hardware or virtual-board test in the current TGOSKits checkout:
1. Read AGENTS.md and .agents/skills/hardware-adaptation/SKILL.md.
2. Start cargo xtask studio. If the checkout is remote, establish SSH forwarding and give me a browser-ready link.
3. Discover existing ArceOS, StarryOS, and Axvisor cases and available servers first.
4. Prefer an isolated experiment created from the qemu-aarch64 preset. Do not modify existing test configurations. For a physical board, select the server for this run.
5. Run the test, update progress in Studio, and show the logs. Return the run reference, final status, failure reason if any, and log path.
```

</td>
</tr>
</table>

Reopen the agent after setup to continue the same workflow. See [hardware adaptation and replay](tools/hardware-kit/README.md) for remote access, board prerequisites, and CLI examples.

## 1. Introduction

TGOSKits is an integrated repository for operating system and virtualization development. It brings together ArceOS, StarryOS, Axvisor, shared components, platform crates, and driver infrastructure in one workspace. A unified `cargo xtask` entry point is used for build, run, debug, and test workflows, making the repository suitable for component development, cross-system integration, and system-level validation.

Project site: [https://rcore-os.cn/tgoskits/](https://rcore-os.cn/tgoskits/). To understand the project scope and system relationships, start from the [TGOSKits documentation](https://rcore-os.cn/tgoskits/docs/introduction).

## 2. Repository

TGOSKits brings multiple standalone subprojects into the root repository through Git Subtree and provides unified entry points for building, running, testing, and documentation. The main directories are:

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

## 3. Quick Experience

### 3.1 Environment Setup

For a first run, the recommended path is to use the project container image. It already includes the Rust toolchain, QEMU, and common cross-compilation dependencies, matching the CI environment:

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits

docker pull ghcr.io/rcore-os/tgoskits-container:latest
docker run -it --rm \
  -v "$(pwd)":/workspace \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest
```

If you do not use the container, prepare at least Rust, basic build tools, and common QEMU packages. The recommended QEMU version is 11.1.1, matching the container and CI environment; distribution packages are usually enough for quick trials, but switch to the container if a target is missing or behavior differs:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
sudo apt update
sudo apt install -y cmake make ninja-build pkg-config e2fsprogs fakeroot
sudo apt install -y qemu-system-arm qemu-system-riscv64 qemu-system-x86
cargo install cargo-binutils
```

See [quick start overview](https://rcore-os.cn/tgoskits/docs/quickstart/overview) and [CI and container images](https://rcore-os.cn/tgoskits/docs/build/ci) for the full environment guide.

### 3.2 QEMU Verification

First confirm that common QEMU commands are available, preferably matching QEMU 11.1.1 from the container and CI environment:

```bash
qemu-system-riscv64 --version
qemu-system-aarch64 --version
qemu-system-x86_64 --version
qemu-system-loongarch64 --version
```

Then use the unified `cargo xtask` entry point to run the three system paths:

```bash
# ArceOS: run the default Hello World
cargo xtask arceos qemu --arch aarch64

# StarryOS: prepare rootfs before the first run
cargo xtask starry rootfs --arch aarch64
cargo xtask starry qemu --arch aarch64

# Axvisor: run a Hypervisor QEMU scenario
cargo xtask axvisor qemu --arch aarch64
```

If you only want the shortest path to a successful run, start with the default ArceOS Hello World app. Pass `--package arceos-shell` when you specifically need the interactive Shell. For more systems, architecture combinations, and QEMU options, see the [quick start overview](https://rcore-os.cn/tgoskits/docs/quickstart/overview) and the [command reference](https://rcore-os.cn/tgoskits/docs/build/commands).

## 4. Contributing

Contributions through issues and pull requests should follow these rules:

1. Open a PR directly for a small, clearly scoped bug fix. If you only want to report a bug, open an issue. For a larger fix or a new feature, discuss and agree on the approach in an issue before implementing it or opening a PR.
2. Develop from `dev`.
3. Include "current problem", "proposed changes", and "validation" in the PR body. For bug fixes, describe the trigger, impact, and reproduction or regression evidence.
4. Run the checks needed for the change and record actual results and any unverified scope in the PR.

See the [contribution guide](./docs/community/contributing.md) for reporting issues, preparing changes, and following up on PR reviews.

## 5. License

TGOSKits as a whole is licensed under [Apache-2.0](./LICENSE). Some subtree components may include their own license files; if there is any difference, use the license file in the component directory as the source of truth.
