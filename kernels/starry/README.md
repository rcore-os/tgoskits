# Starry

English | [中文](README_CN.md)

Starry is the Linux-compatible kernel integrated under `kernels/starry` in the TGOSKits Cargo workspace. The repository root owns the workspace and the `cargo xtask` entry point, so build, run, and test commands in this guide are executed from the root of a TGOSKits checkout.

## 1. Workspace Role

Starry combines the shared runtime with Linux-oriented process, memory, signal, filesystem, and syscall layers. The kernel participates in the root Cargo workspace.

### 1.1 Packages

The `starry` library provides the Linux-compatible kernel. The official dynamic platform exports its `Machine` through `starry::platform`, passes the primary boot token to `starry::Kernel::<Machine>::new(boot).run()`, and uses `starry::Kernel::<Machine>::start_secondary(boot)` for released CPUs. An external platform can use `.run_with_syscall_handler(handler)` to install its handler before starting the first process.

| Package | Directory | Role |
| --- | --- | --- |
| `starry` | `kernels/starry/` at the repository root | Linux-compatible kernel library |
| `axplat-dyn-starry` | `platforms/axplat-dyn/bin/starry/` at the repository root | Bootable Starry target |

The dynamic platform package always enables `starry/linux`, which selects the built-in syscall and native signal handling. External consumers can disable the library's default features and use the generic execution, memory, and signal interfaces in `starry::user_abi`. The optional `native-abi` feature provides the native signal-frame backend on supported architectures. See [the independent consumer](../../tests/contracts/starry-abi-consumer/) for an example.

### 1.2 Source Layout

The `src/boot/` directory contains the kernel entry points and first-process initialization. Signal management lives in `src/signal/`, and user-memory access lives in `src/user_abi/memory/`. The platform owns the final image link and selects the kernel's `linker.x` through its linker flags. The `lkm/` directory contains loadable kernel modules and `docs/` stores subsystem notes.

The repository-level `apps/starry/` tree contains applications and scenarios that run on top of the kernel. The kernel selects shared services from `components/` and device drivers from `drivers/` through Cargo features.

## 2. Quick Start

The integrated workflow starts from a TGOSKits checkout. The root container image already provides the Rust toolchain, QEMU, and common cross-compilation dependencies used by CI.

### 2.1 Environment

Clone the integrated repository and enter its root:

```bash
git clone https://github.com/rcore-os/tgoskits.git
cd tgoskits
```

To use the project container, mount the checkout at `/workspace` and keep the repository root as the working directory:

```bash
docker pull ghcr.io/rcore-os/tgoskits-container:latest
docker run -it --rm \
  -v "$(pwd)":/workspace \
  -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest
```

For a manual environment, follow the repository-level prerequisites in the root `README.md`. A QEMU run also requires the `qemu-system-<arch>` binary for the selected target.

### 2.2 Prepare and Run

Select a board configuration when the default target is not the one you need, prepare the managed rootfs, and start QEMU. The following example uses x86_64:

```bash
cargo xtask starry defconfig qemu-x86_64
cargo xtask starry rootfs --arch x86_64
cargo xtask starry qemu --arch x86_64
```

The same workflow applies to the other QEMU configurations:

```bash
cargo xtask starry defconfig qemu-aarch64
cargo xtask starry rootfs --arch aarch64
cargo xtask starry qemu --arch aarch64
```

`cargo xtask starry qemu` rebuilds when required. Use `--rootfs <IMAGE>` to select an explicit managed-image alias or path, and `--rootfs-write-policy persist` when changes to the guest disk need to survive a run.

### 2.3 Validation

Use the root task tool for validation rather than a native workspace-wide `cargo test` or `cargo clippy` invocation:

```bash
cargo xtask clippy --package starry
cargo xtask test
cargo xtask starry test qemu --arch x86_64
```

`cargo xtask test` runs the packages currently registered in the standard-library test whitelist. For committed changes, `cargo xtask test --since <REF>` narrows that selection to affected packages. QEMU tests exercise the selected runtime path, while package tests and static checks cover their own established boundaries.

## 3. Documentation

The integrated quick start and build references are maintained in the documentation site. Subsystem-specific notes, including OpenRC startup behavior, live under `docs/`.

- [Starry quick start](../../docs/docs/quickstart/starry.md)
- [Starry build overview](../../docs/docs/build/starry/overview.md)
- [OpenRC startup notes](./docs/openrc.md)
- [Upstream project](https://github.com/Starry-OS/StarryOS)

## 4. License

Starry is released under the Apache License 2.0. See [LICENSE](./LICENSE) and [NOTICE](./NOTICE).
