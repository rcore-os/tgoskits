# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.7.6...axvm-types-v0.8.0) - 2026-12-26

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(axvisor)* isolate real-time vCPU and interrupt execution ([#3285](https://github.com/rcore-os/tgoskits/pull/3285))

## [0.7.6](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.7.5...axvm-types-v0.7.6) - 2026-09-18

### Fixed

- *(axvm)* preserve host interrupt ownership across guest execution ([#2438](https://github.com/rcore-os/tgoskits/pull/2438))

## [0.7.5](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.7.4...axvm-types-v0.7.5) - 2026-09-09

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))

## [0.7.4](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.7.3...axvm-types-v0.7.4) - 2026-08-20

### Other

- updated the following local packages: ax-memory-addr, ax-cpumask

## [0.7.3](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.7.2...axvm-types-v0.7.3) - 2026-08-09

### Added

- *(axvisor)* build VMs from a resolved device graph ([#1718](https://github.com/rcore-os/tgoskits/pull/1718))

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.7.2](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.7.1...axvm-types-v0.7.2) - 2026-08-03

### Added

- *(axvm)* add VmInterruptSender and integrate dispatcher into VmRuntimeHandle ([#1679](https://github.com/rcore-os/tgoskits/pull/1679))

### Fixed

- *(axhvc)* handle PSCI_VERSION hypercall ([#1692](https://github.com/rcore-os/tgoskits/pull/1692))

### Other

- *(axvisor)* implement unified emulated device framework ([#1722](https://github.com/rcore-os/tgoskits/pull/1722))

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.7.0...axvm-types-v0.7.1) - 2026-07-23

### Other

- *(axvm-types)* introduce backend errors ([#1591](https://github.com/rcore-os/tgoskits/pull/1591))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.6.0...axvm-types-v0.7.0) - 2026-07-07

### Other

- *(axvm)* handle vCPU exits in arch adapters ([#1528](https://github.com/rcore-os/tgoskits/pull/1528))
- *(axvm)* use generic nested page tables ([#1477](https://github.com/rcore-os/tgoskits/pull/1477))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.5.13...axvm-types-v0.6.0) - 2026-07-02

### Added

- *(axvisor)* support LoongArch Linux guest on QEMU ([#1207](https://github.com/rcore-os/tgoskits/pull/1207))

### Other

- *(axvm)* decouple axvisor arch logic ([#1471](https://github.com/rcore-os/tgoskits/pull/1471))
- *(axvm)* decouple vcpu backends ([#1467](https://github.com/rcore-os/tgoskits/pull/1467))
- *(axvm)* redesign guest address layout planning ([#1454](https://github.com/rcore-os/tgoskits/pull/1454))
- *(axvm)* route host IRQs with domain metadata

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.5.12...axvm-types-v0.5.13) - 2026-06-22

### Other

- Issue 595 device foundation ([#1258](https://github.com/rcore-os/tgoskits/pull/1258))

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/axvm-types-v0.5.11...axvm-types-v0.5.12) - 2026-06-09

### Other

- update dependencies and changelogs for axdevice_base, axvm, x8… ([#1099](https://github.com/rcore-os/tgoskits/pull/1099))
