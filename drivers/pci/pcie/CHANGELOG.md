# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/pcie-v0.7.1...pcie-v0.8.0) - 2026-12-26

### Added

- *(rdif-audio)* [**breaking**] unify PCM drivers and StarryOS audio ([#2980](https://github.com/rcore-os/tgoskits/pull/2980))
- *(axvisor)* boot Linux with Web management on Loongson 3A6000 ([#2799](https://github.com/rcore-os/tgoskits/pull/2799))

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/pcie-v0.7.0...pcie-v0.7.1) - 2026-09-09

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(repo)* remove nonfunctional test scaffolding ([#2303](https://github.com/rcore-os/tgoskits/pull/2303))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.9...pcie-v0.7.0) - 2026-08-20

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))

## [0.6.9](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.8...pcie-v0.6.9) - 2026-08-09

### Other

- updated the following local packages: axtest, mmio-api, rdif-msi, rdif-pcie

## [0.6.8](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.7...pcie-v0.6.8) - 2026-08-03

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.6.7](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.6...pcie-v0.6.7) - 2026-07-10

### Other

- updated the following local packages: rdif-msi

## [0.6.6](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.5...pcie-v0.6.6) - 2026-07-07

### Added

- *(msi)* add aarch64 MSI-X registration ([#1522](https://github.com/rcore-os/tgoskits/pull/1522))

## [0.6.5](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.4...pcie-v0.6.5) - 2026-06-22

### Other

- updated the following local packages: rdif-pcie

## [0.6.4](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.3...pcie-v0.6.4) - 2026-06-12

### Other

- *(rdrive)* carry probe context and PCI INTx routes

## [0.6.3](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.2...pcie-v0.6.3) - 2026-06-09

### Other

- updated the following local packages: rdif-pcie

## [0.6.2](https://github.com/rcore-os/tgoskits/compare/pcie-v0.6.1...pcie-v0.6.2) - 2026-06-03

### Fixed

- *(arceos)* address lockdep test issues ([#1009](https://github.com/rcore-os/tgoskits/pull/1009))

## [0.6.0](https://github.com/drivercraft/sparreal-os/compare/pcie-v0.5.0...pcie-v0.6.0) - 2026-03-10

### Other

- ✨ feat: 更新 fdt-edit 和 fdt-raw 版本，优化 FDT 相关功能 ([#47](https://github.com/drivercraft/sparreal-os/pull/47))
- ♻️ refactor(PCIe): PCIe driver use mmio_api for memory-mapped I/O operations

## [0.5.0](https://github.com/drivercraft/sparreal-os/compare/pcie-v0.4.5...pcie-v0.5.0) - 2026-03-05

### Other

- Dev/drv ([#32](https://github.com/drivercraft/sparreal-os/pull/32))
- ✨ feat: 重构设备驱动接口，移除 open/close 方法，添加 name 方法 ([#25](https://github.com/drivercraft/sparreal-os/pull/25))
- ✨ feat: 增加 rdrive ([#24](https://github.com/drivercraft/sparreal-os/pull/24))

## [0.4.4](https://github.com/drivercraft/rdrive/compare/pcie-v0.4.3...pcie-v0.4.4) - 2025-09-25

### Other

- add pcie
