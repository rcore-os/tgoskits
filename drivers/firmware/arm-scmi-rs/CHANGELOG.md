# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.12](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.11...arm-scmi-rs-v0.1.12) - 2026-12-30

### Added

- *(axvisor)* enforce explicit native CPU DVFS ownership and root mount mode ([#3428](https://github.com/rcore-os/tgoskits/pull/3428))

### Other

- *(repo)* let platforms assemble kernel and application libraries ([#3633](https://github.com/rcore-os/tgoskits/pull/3633))
- *(ax-sync)* bind portable lock families independently of the runtime ([#3609](https://github.com/rcore-os/tgoskits/pull/3609))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))

## [0.1.11](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.10...arm-scmi-rs-v0.1.11) - 2026-09-09

### Fixed

- *(repo)* remove redundant Cargo manifest declarations ([#2297](https://github.com/rcore-os/tgoskits/pull/2297))

## [0.1.10](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.9...arm-scmi-rs-v0.1.10) - 2026-08-20

### Other

- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.1.9](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.8...arm-scmi-rs-v0.1.9) - 2026-08-09

### Other

- updated the following local packages: ax-kspin

## [0.1.8](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.7...arm-scmi-rs-v0.1.8) - 2026-08-03

### Other

- updated the following local packages: ax-kspin

## [0.1.7](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.6...arm-scmi-rs-v0.1.7) - 2026-07-08

### Other

- updated the following local packages: ax-kspin

## [0.1.6](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.5...arm-scmi-rs-v0.1.6) - 2026-07-07

### Other

- updated the following local packages: ax-kspin

## [0.1.5](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.4...arm-scmi-rs-v0.1.5) - 2026-07-02

### Other

- updated the following local packages: ax-kspin

## [0.1.4](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.3...arm-scmi-rs-v0.1.4) - 2026-06-27

### Fixed

- *(locking)* remove spin mutex usage from kernel paths ([#1380](https://github.com/rcore-os/tgoskits/pull/1380))

## [0.1.3](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.2...arm-scmi-rs-v0.1.3) - 2026-06-03

### Fixed

- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))

### Other

- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.1.2](https://github.com/rcore-os/tgoskits/compare/arm-scmi-rs-v0.1.1...arm-scmi-rs-v0.1.2) - 2026-05-18

### Added

- *(dma-api)* vendor dma and mmio api crates ([#742](https://github.com/rcore-os/tgoskits/pull/742))

## [0.1.1](https://github.com/rcore-os/tgoskits/releases/tag/arm-scmi-rs-v0.1.1) - 2026-05-16

### Added

- *(sdmmc)* add reusable SD/MMC protocol and host drivers ([#538](https://github.com/rcore-os/tgoskits/pull/538))
