# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.9...axvmconfig-v0.9.0) - 2026-12-26

### Added

- *(axvm)* manage guest CPU state and retain host resources across shutdown ([#3427](https://github.com/rcore-os/tgoskits/pull/3427))
- *(axvisor)* add ivshmem PCI shared-memory communication ([#2239](https://github.com/rcore-os/tgoskits/pull/2239))
- *(axvisor)* add manual Linux guest NPU and base function checks ([#2647](https://github.com/rcore-os/tgoskits/pull/2647))

### Fixed

- *(axvm)* follow host console by default and fix OrangePi Nightly ([#2490](https://github.com/rcore-os/tgoskits/pull/2490))

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(axvisor)* isolate real-time vCPU and interrupt execution ([#3285](https://github.com/rcore-os/tgoskits/pull/3285))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(axdevice-base)* adopt stable Rust and prune dependencies ([#2608](https://github.com/rcore-os/tgoskits/pull/2608))
- *(axvisor)* run 24 virtio-net peers across OrangePi cores ([#2498](https://github.com/rcore-os/tgoskits/pull/2498))
- *(axvmconfig)* remove standalone tool binary ([#2581](https://github.com/rcore-os/tgoskits/pull/2581))
- *(axvisor)* install guest assets from initramfs ([#2567](https://github.com/rcore-os/tgoskits/pull/2567))

## [0.8.9](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.8...axvmconfig-v0.8.9) - 2026-09-18

### Other

- update Cargo.lock dependencies

## [0.8.8](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.7...axvmconfig-v0.8.8) - 2026-09-12

### Other

- update Cargo.lock dependencies

## [0.8.7](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.6...axvmconfig-v0.8.7) - 2026-09-09

### Other

- update Cargo.lock dependencies

## [0.8.6](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.5...axvmconfig-v0.8.6) - 2026-08-25

### Other

- update Cargo.lock dependencies

## [0.8.5](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.4...axvmconfig-v0.8.5) - 2026-08-20

### Added

- *(axvisor)* Implement inter-VM communication (IVC) demo and protocol enhancements ([#1834](https://github.com/rcore-os/tgoskits/pull/1834))

## [0.8.4](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.3...axvmconfig-v0.8.4) - 2026-08-09

### Added

- *(axvisor)* build VMs from a resolved device graph ([#1718](https://github.com/rcore-os/tgoskits/pull/1718))

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.8.3](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.2...axvmconfig-v0.8.3) - 2026-08-03

### Other

- virtualize AArch64 physical timer state ([#1770](https://github.com/rcore-os/tgoskits/pull/1770))

## [0.8.2](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.1...axvmconfig-v0.8.2) - 2026-07-23

### Other

- *(axvmconfig)* introduce configuration errors ([#1597](https://github.com/rcore-os/tgoskits/pull/1597))

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.8.0...axvmconfig-v0.8.1) - 2026-07-07

### Other

- updated the following local packages: axvm-types

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.7.2...axvmconfig-v0.8.0) - 2026-07-02

### Added

- *(axvisor)* support LoongArch Linux guest on QEMU ([#1207](https://github.com/rcore-os/tgoskits/pull/1207))

### Other

- *(axvm)* decouple axvisor arch logic ([#1471](https://github.com/rcore-os/tgoskits/pull/1471))
- *(axvm)* redesign guest address layout planning ([#1454](https://github.com/rcore-os/tgoskits/pull/1454))
- *(axvm)* route host IRQs with domain metadata

## [0.7.2](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.7.1...axvmconfig-v0.7.2) - 2026-06-22

### Other

- update Cargo.lock dependencies

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.7.0...axvmconfig-v0.7.1) - 2026-06-12

### Other

- update Cargo.lock dependencies

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.6.0...axvmconfig-v0.7.0) - 2026-06-09

### Other

- Refactor Axvisor to unify ArceOS API and improve modularity ([#1019](https://github.com/rcore-os/tgoskits/pull/1019))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.5.2...axvmconfig-v0.6.0) - 2026-06-03

### Added

- *(axvisor)* support x86_64 Linux guest boot (vmx) ([#930](https://github.com/rcore-os/tgoskits/pull/930))

### Other

- [AxVisor] add x86_64 UEFI guest support ([#760](https://github.com/rcore-os/tgoskits/pull/760))
- Refactor code structure for improved readability and maintainability ([#982](https://github.com/rcore-os/tgoskits/pull/982))

## [0.5.2](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.5.1...axvmconfig-v0.5.2) - 2026-05-22

### Other

- updated the following local packages: ax-errno

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.5.0...axvmconfig-v0.5.1) - 2026-05-19

### Other

- updated the following local packages: ax-errno

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.4.8...axvmconfig-v0.5.0) - 2026-05-15

### Added

- *(axvisor)* support x86_64(VMX) QEMU guest boot ([#526](https://github.com/rcore-os/tgoskits/pull/526))

### Other

- *(axvmconfig)* inherit workspace metadata

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/axvmconfig-v0.4.7...axvmconfig-v0.4.8) - 2026-04-27

### Other

- *(axvmconfig)* gate host std support
