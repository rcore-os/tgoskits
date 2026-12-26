<h1 align="center">AxVisor</h1>

<p align="center">A unified modular Type I hypervisor</p>

<div align="center">

[![GitHub stars](https://img.shields.io/github/stars/arceos-hypervisor/axvisor?logo=github)](https://github.com/arceos-hypervisor/axvisor/stargazers)
[![GitHub forks](https://img.shields.io/github/forks/arceos-hypervisor/axvisor?logo=github)](https://github.com/arceos-hypervisor/axvisor/network)
[![license](https://img.shields.io/github/license/arceos-hypervisor/axvisor)](https://github.com/arceos-hypervisor/axvisor/blob/master/LICENSE)

</div>

English | [中文](README_CN.md)

# Introduction

AxVisor is a Hypervisor implemented based on the ArceOS kernel. Its goal is to leverage the basic operating system functionalities provided by ArceOS as a foundation to implement a lightweight unified modular Hypervisor.

- **Unified** means using the same codebase to support three architectures: x86_64, Arm (aarch64), and RISC-V, maximizing the reuse of architecture-agnostic code and simplifying development and maintenance costs.

- **Modular** means that the Hypervisor's functionalities are decomposed into multiple independently usable components. Each component implements a specific function, and components communicate through standardized interfaces to achieve decoupling and reusability.

## Architecture

The software architecture of AxVisor is divided into five layers as shown in the diagram below. Each box represents an independent component, and components communicate with each other through standard interfaces. The complete architecture description can be found in the [documentation](https://arceos-hypervisor.github.io/axvisorbook/docs/overview).

![Architecture](https://arceos-hypervisor.github.io/doc/assets/arceos-hypervisor-architecture.png)

## Hardware Platforms

AxVisor has been verified on multiple hardware platforms, covering extensive support from virtualization environments to actual physical devices. To facilitate rapid user deployment, we provide one-click build scripts for each platform in the [axvisor-guest](https://github.com/arceos-hypervisor/axvisor-guest) repository, which can automatically generate corresponding image files.

| Platform Name | Architecture Support | Key Features |
|---------------|---------------------|--------------|
| QEMU | ARM64, x86_64 | Virtualization platform, supports multiple architectures, for development and testing |
| Orange Pi 5 Plus | ARM64 | Development board based on Rockchip RK3588, high-performance ARM platform |
| Phytium Pi | ARM64 | Development board based on Phytium E2000Q processor, domestic ARM platform |
| ROC-RK3568-PC | ARM64 | Development board based on Rockchip RK3568, suitable for industrial applications |
| EVM3588 | ARM64 | Evaluation board based on Rockchip RK3588, enterprise-level applications |

## Guest Systems

AxVisor supports multiple operating systems as guests, with good compatibility from lightweight microkernels to mature macrokernel systems. To simplify the user deployment process, we provide one-click build scripts for different guest systems in the [axvisor-guest](https://github.com/arceos-hypervisor/axvisor-guest) repository, which can quickly generate adapted guest images.

| Guest System | System Type | Architecture Support | Feature Description |
|--------------|-------------|---------------------|-------------------|
| [ArceOS](https://github.com/arceos-org/arceos) | Unikernel | ARM64, x86_64, RISC-V | Rust-based componentized operating system, lightweight and high-performance |
| [Starry-OS](https://github.com/Starry-OS) | Macrokernel OS | ARM64, x86_64 | Real-time operating system for embedded scenarios |
| Linux | Macrokernel OS | ARM64, x86_64, RISC-V | Mature and stable general-purpose operating system, rich software ecosystem |

# Build

AxVisor is built based on the Rust ecosystem, providing complete project build, configuration management, and debugging support through the extended xtask toolchain, offering developers a unified and efficient development experience.

## Build Environment

> **Quick Start**: Run `cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/general/shell-and-block` from the workspace root.

First, in a Linux environment, you need to install basic development tool packages such as `libssl-dev gcc libudev-dev pkg-config`.

Second, AxVisor is written in the Rust programming language, so you need to install the Rust development environment according to the official Rust website instructions, and use the `cargo install cargo-binutils` command to install [cargo-binutils](https://github.com/rust-embedded/cargo-binutils) to use tools like `rust-objcopy` and `rust-objdump`.

> If necessary, you may also need to install [musl-gcc](http://musl.cc/x86_64-linux-musl-cross.tgz) to build guest applications.

## Configuration Files

AxVisor uses a layered configuration system, including hardware platform configuration and guest configuration, both in TOML format.

### Hardware Platform Configuration

Hardware platform configuration files are located in the `configs/board/` directory, with each configuration file corresponding to a development board (or QEMU platform architecture) that we have verified. They specify the target architecture, feature sets, driver support, log levels, and build options.

> The guest configuration item `vm_configs` is not specified by default and needs to be specified in actual use.

### Guest Configuration

Guest configuration files are located in the `configs/vms/` directory, defining the runtime parameters of guests, including basic information, kernel configuration, memory regions, and device configuration details.

Guest configs are organized by platform first. QEMU configs live under `configs/vms/qemu/<arch>/`, while board configs live under `configs/vms/<board>/`. File names keep only the guest system and variant, such as `configs/vms/qemu/aarch64/arceos-smp1.toml` or `configs/vms/roc-rk3568-pc/linux-smp1.toml`.

On x86_64, `boot_protocol` selects the guest firmware flow. `multiboot` keeps the legacy `axvm-bios` path and patches the generated multiboot info into the BIOS image, while `uefi` loads the external firmware from `uefi_firmware_path` without multiboot patching. Legacy UEFI configs that still use `bios_path` are accepted as a compatibility fallback.

## Management Shell Syntax

The AxVisor management shell tokenizes command lines with `shlex` POSIX-style rules. Single and double quotes group words, backslashes follow `shlex` escaping rules, and `""` or `''` produces an empty argument. Unclosed quotes and a trailing standalone backslash are syntax errors. Only ASCII shell whitespace separates arguments.

Tokenization does not provide variable expansion, globbing, pipelines, general redirection, or job control. Command lookup, option validation, and handler behavior remain AxVisor-specific.

## Compilation

AxVisor uses the xtask tool for build management, supporting multiple hardware platforms and configuration options. For a quick build and run of AxVisor, please refer to the [Quick Start](https://arceos-hypervisor.github.io/axvisorbook/docs/quickstart) chapter in the configuration documentation.

The `axvisor` package provides the kernel library. The `axplat-dyn-axvisor` package assembles the official dynamic platform and produces the `axvisor` binary. The `net` feature enables host networking, and `web` enables the web management API. Set `no_default_features = true` in the build configuration to turn off default host networking while keeping local filesystem guest loading and serial management.

An external platform can enable `runtime` and call `axvisor::start` to initialize the host. Its application constructs an `axvisor::backend::GuestBackend` and calls `boot_guests` to prepare the boot root, load the guest catalog and validate `axvisor.vm_start` and `axvisor.vm_prepare`. The backend owns guest execution, lifecycle transitions and status observations. Platforms with a Rust standard library entry can enable `std-compat` and bind `axvisor::start_std`. Multiprocessor platforms can enable `smp` and bind `axvisor::start_secondary`. The official dynamic platform selects `axvm` for its built-in backend and its serial and web management interfaces.

1. **List Built-in Presets**: Use `cargo xtask axvisor config ls` to view the static Rust recipes and `config show --preset <name>` to inspect the resolved input.

2. **Export When Needed**: `cargo xtask axvisor defconfig <name>` atomically exports expanded TOML to `tmp/axbuild/config/axvisor/build-<target>.toml` and updates the selection only after success. Exporting is not a build prerequisite.

3. **Execute Build**: Use `cargo xtask axvisor build --preset <name>` directly, add `--config local.toml` for sparse overrides, or use `--config full.toml` for a custom configuration. Builds do not generate implicit input files.

4. **Run on QEMU**: From the workspace root, use `cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/general/shell-and-block` to run the maintained smoke case.

# Contributing

Welcome to fork this repository and submit pull requests. The existence and development of this project is thanks to the support of all contributors.

<a href="https://github.com/arceos-hypervisor/axvisor/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=arceos-hypervisor/axvisor" />
</a>

You are also welcome to scan the QR code below to join the discussion group (please send a note with: AxVisor). We look forward to consulting on issues, exchanging experiences, and receiving feedback suggestions.

![group](https://arceos-hypervisor.github.io/axvisorbook/assets/images/group-c0e9fb6c8a7720a1f7eb55d3f4f40b4c.png)

# License

AxVisor is licensed under the Apache License, Version 2.0. See the [LICENSE](./LICENSE) file for details.
