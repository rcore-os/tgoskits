# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.14.0](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.13.2...rdif-block-v0.14.0) - 2026-12-26

### Added

- *(ax-fs-ng)* support boot-time root growth with exclusive block access ([#2706](https://github.com/rcore-os/tgoskits/pull/2706))

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(starry)* extend async block runtime performance coverage ([#2515](https://github.com/rcore-os/tgoskits/pull/2515))

## [0.13.2](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.13.1...rdif-block-v0.13.2) - 2026-09-18

### Other

- *(repo)* remove nonfunctional and redundant test assertions ([#2440](https://github.com/rcore-os/tgoskits/pull/2440))

## [0.13.1](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.13.0...rdif-block-v0.13.1) - 2026-09-11

### Other

- *(ax-task)* unify thread lifecycle and PREEMPT_RT lock semantics ([#2357](https://github.com/rcore-os/tgoskits/pull/2357))

## [0.13.0](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.12.1...rdif-block-v0.13.0) - 2026-09-09

### Fixed

- *(ax-fs-ng)* linearize block runtime lifecycle ([#2256](https://github.com/rcore-os/tgoskits/pull/2256))

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(rsext4)* [**breaking**] align ext4 semantics with Linux 7.1 ([#1957](https://github.com/rcore-os/tgoskits/pull/1957))

## [0.12.1](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.12.0...rdif-block-v0.12.1) - 2026-08-25

### Fixed

- *(ax-fs-ng)* stabilize block runtime lifecycle publication ([#2135](https://github.com/rcore-os/tgoskits/pull/2135))

## [0.12.0](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.11.4...rdif-block-v0.12.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.11.4](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.11.3...rdif-block-v0.11.4) - 2026-08-09

### Other

- updated the following local packages: axtest, ax-kspin, dma-api, rdif-base

## [0.11.3](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.11.2...rdif-block-v0.11.3) - 2026-08-03

### Added

- *(ahci-driver)* add portable multi-disk AHCI support ([#1795](https://github.com/rcore-os/tgoskits/pull/1795))

### Fixed

- *(dma-api)* retire legacy axdma release paths ([#1796](https://github.com/rcore-os/tgoskits/pull/1796))

### Other

- *(block)* adopt IRQ-driven multi-queue runtime ([#1768](https://github.com/rcore-os/tgoskits/pull/1768))
- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

### Changed

- Add runtime-owned register retry delays for controller and queue state
  machines without permitting completion polling.
- Allow runtimes to restore an unaccepted request suffix from an owned batch
  without reallocating its submission container.
- Clarify that controller shutdown must complete before queue-owned DMA memory
  can be released.
- Add ordered DMA-owning request batches with explicit partial acceptance and accepted-ID publication.
- Require a separate queue commit after every non-empty batch so native drivers can publish multiple descriptors with one hardware doorbell.
- Add `max_submit_batch` to the mandatory hardware queue limits.
- Replace submit/poll queues with DMA-owning `BlockController`, `HardwareQueue`, and boxed hard-IRQ acknowledgement contracts.
- Make DMA masks, alignments, segment limits, boundaries, and queue depth explicit and mandatory at both planning and submission boundaries.

### Removed

- Remove legacy queue handles, completion polling, cancellation/status APIs, and software-only request flags.

## [0.11.2](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.11.1...rdif-block-v0.11.2) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, dma-api

## [0.11.1](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.11.0...rdif-block-v0.11.1) - 2026-07-07

### Other

- updated the following local packages: ax-kspin, dma-api

## [0.11.0](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.10.0...rdif-block-v0.11.0) - 2026-07-02

### Fixed

- *(ci)* prevent Starry qemu hangs in IRQ paths ([#1431](https://github.com/rcore-os/tgoskits/pull/1431))

### Other

- *(rdif-block)* enable boxed sdmmc irq flow ([#1446](https://github.com/rcore-os/tgoskits/pull/1446))

## [0.10.0](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.9.1...rdif-block-v0.10.0) - 2026-06-27

### Added

- *(rdif-block)* add owned DMA queue primitives

### Fixed

- *(locking)* remove spin mutex usage from kernel paths ([#1380](https://github.com/rcore-os/tgoskits/pull/1380))

## [0.9.1](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.9.0...rdif-block-v0.9.1) - 2026-06-23

### Other

- updated the following local packages: dma-api

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.8.2...rdif-block-v0.9.0) - 2026-06-22

### Other

- *(ax-runtime)* adapt submit-poll fs block irq registration ([#1228](https://github.com/rcore-os/tgoskits/pull/1228))

## [0.8.2](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.8.1...rdif-block-v0.8.2) - 2026-06-12

### Other

- updated the following local packages: rdif-base

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.8.0...rdif-block-v0.8.1) - 2026-06-09

### Other

- updated the following local packages: rdif-base, dma-api

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/rdif-block-v0.7.1...rdif-block-v0.8.0) - 2026-06-03

### Other

- *(rdif-block)* switch block drivers to submit poll ([#976](https://github.com/rcore-os/tgoskits/pull/976))

## [0.6.1](https://github.com/drivercraft/rdrive/compare/rdif-block-v0.6.0...rdif-block-v0.6.1) - 2025-09-23

### Other

- rdrive rm deps
