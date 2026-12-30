# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.18.2](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.18.1...arm-gic-driver-v0.18.2) - 2026-12-30

### Added

- *(axloader)* serve boot resources and chainload Arm64 kernels on Rockchip ([#3701](https://github.com/rcore-os/tgoskits/pull/3701))

### Fixed

- *(gic)* stabilize assigned SPI routing for Orange Pi Linux guest ([#2631](https://github.com/rcore-os/tgoskits/pull/2631))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.18.1](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.18.0...arm-gic-driver-v0.18.1) - 2026-09-09

### Fixed

- *(release)* make package baselines and CI inputs reproducible ([#2331](https://github.com/rcore-os/tgoskits/pull/2331))

## [0.18.0](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.13...arm-gic-driver-v0.18.0) - 2026-09-09

### Fixed

- *(release)* restore release-plz dependency updates ([#2329](https://github.com/rcore-os/tgoskits/pull/2329))

### Other

- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(ci)* update Rust nightly to 2026-09-04 ([#2273](https://github.com/rcore-os/tgoskits/pull/2273))

## [0.17.13](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.12...arm-gic-driver-v0.17.13) - 2026-08-25

### Added

- *(arm-gic-driver)* add GICv3 NMI attributes ([#2167](https://github.com/rcore-os/tgoskits/pull/2167))

### Added

- Add typed GICv3 NMI attribute programming for quiescent standard SGIs, PPIs,
  and SPIs, rejecting enabled or active interrupts.

## [0.17.12](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.11...arm-gic-driver-v0.17.12) - 2026-08-20

### Fixed

- *(arm-gic-driver)* handle implicit GICv2 uniprocessor targets ([#2007](https://github.com/rcore-os/tgoskits/pull/2007))

## [0.17.11](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.10...arm-gic-driver-v0.17.11) - 2026-08-09

### Added

- *(axvisor)* support ROCK 4D guest boot ([#1880](https://github.com/rcore-os/tgoskits/pull/1880))

### Fixed

- *(arm-gic-driver)* use hardware CPU targets for GICv2 routing ([#1803](https://github.com/rcore-os/tgoskits/pull/1803))

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.17.10](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.9...arm-gic-driver-v0.17.10) - 2026-08-03

### Other

- *(block)* adopt IRQ-driven multi-queue runtime ([#1768](https://github.com/rcore-os/tgoskits/pull/1768))

## [0.17.9](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.8...arm-gic-driver-v0.17.9) - 2026-07-10

### Added

- *(msi)* add hierarchical MSI-X irq domains ([#1526](https://github.com/rcore-os/tgoskits/pull/1526))

## [0.17.8](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.7...arm-gic-driver-v0.17.8) - 2026-07-07

### Added

- *(msi)* add aarch64 MSI-X registration ([#1522](https://github.com/rcore-os/tgoskits/pull/1522))

## [0.17.7](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.6...arm-gic-driver-v0.17.7) - 2026-07-02

### Fixed

- *(somehal)* validate GIC runtime INTIDs
- *(irq)* close domain runtime review gaps

### Other

- *(rdif-block)* enable boxed sdmmc irq flow ([#1446](https://github.com/rcore-os/tgoskits/pull/1446))
- *(rdif-intc)* accept controller irq domains from callers

## [0.17.6](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.5...arm-gic-driver-v0.17.6) - 2026-06-23

### Fixed

- *(platform)* support AArch64 HVF timer boot ([#1334](https://github.com/rcore-os/tgoskits/pull/1334))

## [0.17.5](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.4...arm-gic-driver-v0.17.5) - 2026-06-22

### Other

- *(ax-runtime)* adapt submit-poll fs block irq registration ([#1228](https://github.com/rcore-os/tgoskits/pull/1228))

## [0.17.4](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.3...arm-gic-driver-v0.17.4) - 2026-06-12

### Other

- updated the following local packages: rdif-intc

## [0.17.3](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.2...arm-gic-driver-v0.17.3) - 2026-06-09

### Other

- updated the following local packages: rdif-intc

## [0.17.2](https://github.com/rcore-os/tgoskits/compare/arm-gic-driver-v0.17.1...arm-gic-driver-v0.17.2) - 2026-06-03

### Other

- *(starry)* route HAL access through ax-runtime ([#963](https://github.com/rcore-os/tgoskits/pull/963))

## [0.17.0](https://github.com/drivercraft/sparreal-os/compare/arm-gic-driver-v0.16.4...arm-gic-driver-v0.17.0) - 2026-03-05

### Other

- Dev/drv ([#32](https://github.com/drivercraft/sparreal-os/pull/32))
- ✨ feat: 重构设备驱动接口，移除 open/close 方法，添加 name 方法 ([#25](https://github.com/drivercraft/sparreal-os/pull/25))
