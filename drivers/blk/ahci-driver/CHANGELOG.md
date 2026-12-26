# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.3](https://github.com/rcore-os/tgoskits/compare/ahci-driver-v0.2.2...ahci-driver-v0.2.3) - 2026-12-26

### Added

- *(ax-fs-ng)* support boot-time root growth with exclusive block access ([#2706](https://github.com/rcore-os/tgoskits/pull/2706))

### Fixed

- *(ahci-driver)* stop unpublished initialization before DMA release ([#3252](https://github.com/rcore-os/tgoskits/pull/3252))

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))

## [0.2.2](https://github.com/rcore-os/tgoskits/compare/ahci-driver-v0.2.1...ahci-driver-v0.2.2) - 2026-09-09

### Other

- *(ci)* update Rust nightly to 2026-09-04 ([#2273](https://github.com/rcore-os/tgoskits/pull/2273))

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/ahci-driver-v0.2.0...ahci-driver-v0.2.1) - 2026-08-25

### Fixed

- *(ax-fs-ng)* stabilize block runtime lifecycle publication ([#2135](https://github.com/rcore-os/tgoskits/pull/2135))

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/ahci-driver-v0.1.2...ahci-driver-v0.2.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))

## [0.1.2](https://github.com/rcore-os/tgoskits/compare/ahci-driver-v0.1.1...ahci-driver-v0.1.2) - 2026-08-09

### Other

- updated the following local packages: axtest, dma-api, mmio-api, rdif-block

## [0.1.1](https://github.com/rcore-os/tgoskits/compare/ahci-driver-v0.1.0...ahci-driver-v0.1.1) - 2026-08-03

### Other

- updated the following local packages: axtest, dma-api, mmio-api, rdif-block
