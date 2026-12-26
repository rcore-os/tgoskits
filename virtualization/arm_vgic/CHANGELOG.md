# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.6.2...arm_vgic-v0.7.0) - 2026-12-26

### Added

- *(axvisor)* add ivshmem PCI shared-memory communication ([#2239](https://github.com/rcore-os/tgoskits/pull/2239))

### Other

- *(axvisor)* isolate real-time vCPU and interrupt execution ([#3285](https://github.com/rcore-os/tgoskits/pull/3285))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(toolchain)* bump Rust nightly to nightly-2026-11-13 ([#2807](https://github.com/rcore-os/tgoskits/pull/2807))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))
- *(axvm)* reduce GICv3 virtual CPU interface switch overhead ([#2503](https://github.com/rcore-os/tgoskits/pull/2503))

## [0.6.2](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.6.1...arm_vgic-v0.6.2) - 2026-09-09

### Other

- updated the following local packages: ax-sync

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.6.0...arm_vgic-v0.6.1) - 2026-08-27

### Fixed

- *(virtualization)* port isolated interrupt controller fixes ([#2199](https://github.com/rcore-os/tgoskits/pull/2199))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.5.6...arm_vgic-v0.6.0) - 2026-08-20

### Added

- *(starry-nixos)* add Stage-2 NixOS userspace baseline ([#1923](https://github.com/rcore-os/tgoskits/pull/1923))

### Fixed

- *(axdevice)* [**breaking**] bind device access to the issuing vCPU ([#2092](https://github.com/rcore-os/tgoskits/pull/2092))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.5.6](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.5.5...arm_vgic-v0.5.6) - 2026-08-09

### Added

- *(axvisor)* support ROCK 4D guest boot ([#1880](https://github.com/rcore-os/tgoskits/pull/1880))

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.5.5](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.5.4...arm_vgic-v0.5.5) - 2026-08-03

### Added

- *(axvisor)* support StarryOS guest on Orange Pi 5 Plus ([#1684](https://github.com/rcore-os/tgoskits/pull/1684))

### Fixed

- *(virtualization)* avoid privileged IRQ ops in host tests ([#1776](https://github.com/rcore-os/tgoskits/pull/1776))

### Other

- virtualize AArch64 physical timer state ([#1770](https://github.com/rcore-os/tgoskits/pull/1770))
- *(axvisor)* implement unified emulated device framework ([#1722](https://github.com/rcore-os/tgoskits/pull/1722))

## [0.5.4](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.5.3...arm_vgic-v0.5.4) - 2026-07-23

### Other

- *(axdevice)* replace errno contracts ([#1595](https://github.com/rcore-os/tgoskits/pull/1595))

## [0.5.3](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.5.2...arm_vgic-v0.5.3) - 2026-07-08

### Other

- updated the following local packages: ax-kspin

## [0.5.2](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.5.1...arm_vgic-v0.5.2) - 2026-07-07

### Other

- update Cargo.toml dependencies

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.5.0...arm_vgic-v0.5.1) - 2026-07-02

### Other

- updated the following local packages: ax-kspin, ax-errno, axvm-types, axdevice_base

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.14...arm_vgic-v0.5.0) - 2026-06-27

### Fixed

- *(locking)* remove spin mutex usage from kernel paths ([#1380](https://github.com/rcore-os/tgoskits/pull/1380))

### Other

- *(axdevice)* unify Device model with indexed dispatch and conflict detect ([#1335](https://github.com/rcore-os/tgoskits/pull/1335))

## [0.4.14](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.13...arm_vgic-v0.4.14) - 2026-06-23

### Other

- updated the following local packages: ax-kspin

## [0.4.13](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.12...arm_vgic-v0.4.13) - 2026-06-22

### Other

- updated the following local packages: axvm-types, axdevice_base

## [0.4.12](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.11...arm_vgic-v0.4.12) - 2026-06-09

### Other

- Refactor Axvisor to unify ArceOS API and improve modularity ([#1019](https://github.com/rcore-os/tgoskits/pull/1019))

## [0.4.11](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.10...arm_vgic-v0.4.11) - 2026-06-03

### Other

- *(deps)* update spin 0.10→0.12, ostool 0.19→0.21 ([#978](https://github.com/rcore-os/tgoskits/pull/978))
- Refactor code structure for improved readability and maintainability ([#982](https://github.com/rcore-os/tgoskits/pull/982))

## [0.4.10](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.9...arm_vgic-v0.4.10) - 2026-05-22

### Other

- updated the following local packages: ax-errno, axaddrspace, axdevice_base

## [0.4.9](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.8...arm_vgic-v0.4.9) - 2026-05-19

### Other

- updated the following local packages: ax-errno, axaddrspace, axdevice_base

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.7...arm_vgic-v0.4.8) - 2026-05-18

### Other

- updated the following local packages: axaddrspace, axdevice_base

## [0.4.7](https://github.com/rcore-os/tgoskits/compare/arm_vgic-v0.4.6...arm_vgic-v0.4.7) - 2026-05-15

### Other

- *(arm-vgic)* inherit workspace metadata
