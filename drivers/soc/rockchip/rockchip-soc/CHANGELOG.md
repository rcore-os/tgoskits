# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.9](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.8...rockchip-soc-v0.4.9) - 2026-12-30

### Added

- *(axloader)* serve boot resources and chainload Arm64 kernels on Rockchip ([#3701](https://github.com/rcore-os/tgoskits/pull/3701))
- *(cpufreq)* share RK3588 DVFS across three systems ([#2508](https://github.com/rcore-os/tgoskits/pull/2508))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(repo)* scope pre-PR validation to affected targets ([#2534](https://github.com/rcore-os/tgoskits/pull/2534))

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.7...rockchip-soc-v0.4.8) - 2026-09-21

### Added

- *(pwm)* unify BSP-backed drivers and Starry integration ([#2437](https://github.com/rcore-os/tgoskits/pull/2437))

## [0.4.7](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.6...rockchip-soc-v0.4.7) - 2026-09-18

### Other

- *(repo)* remove nonfunctional and redundant test assertions ([#2440](https://github.com/rcore-os/tgoskits/pull/2440))

## [0.4.6](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.5...rockchip-soc-v0.4.6) - 2026-09-09

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))

## [0.4.5](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.4...rockchip-soc-v0.4.5) - 2026-08-20

### Other

- updated the following local packages: dma-api

## [0.4.4](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.3...rockchip-soc-v0.4.4) - 2026-08-09

### Added

- *(axvisor)* support ROCK 4D guest boot ([#1880](https://github.com/rcore-os/tgoskits/pull/1880))

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.4.3](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.2...rockchip-soc-v0.4.3) - 2026-08-03

### Added

- *(rockchip)* add RK3576 ROCK 4D support ([#1704](https://github.com/rcore-os/tgoskits/pull/1704))

### Other

- *(block)* adopt IRQ-driven multi-queue runtime ([#1768](https://github.com/rcore-os/tgoskits/pull/1768))

## [0.4.2](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.1...rockchip-soc-v0.4.2) - 2026-07-23

### Added

- *(rockchip-rga)* add the RK3588 RGA2 2D accelerator driver with /dev/rga and dma-heap ([#1388](https://github.com/rcore-os/tgoskits/pull/1388))

## [0.4.1](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.4.0...rockchip-soc-v0.4.1) - 2026-07-08

### Other

- updated the following local packages: dma-api

## [0.4.0](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.3.5...rockchip-soc-v0.4.0) - 2026-07-07

### Added

- *(rdrive)* apply assigned clocks before FDT probe ([#1527](https://github.com/rcore-os/tgoskits/pull/1527))
- *(starry-kernel)* add RK3588 PWM sysfs support ([#1468](https://github.com/rcore-os/tgoskits/pull/1468))

### Other

- *(drivers)* split Rockchip reset capability ([#1509](https://github.com/rcore-os/tgoskits/pull/1509))

## [0.3.5](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.3.4...rockchip-soc-v0.3.5) - 2026-07-02

### Added

- *(rockchip-jpeg)* add RK3588 hardware JPEG decoder (VDPU720) with MPP /dev/mpp_service ([#1456](https://github.com/rcore-os/tgoskits/pull/1456))

### Other

- *(rdrive)* apply default FDT pinctrl before probe ([#1458](https://github.com/rcore-os/tgoskits/pull/1458))
- *(rdif-block)* enable boxed sdmmc irq flow ([#1446](https://github.com/rcore-os/tgoskits/pull/1446))

## [0.3.4](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.3.3...rockchip-soc-v0.3.4) - 2026-06-27

### Other

- updated the following local packages: dma-api

## [0.3.3](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.3.2...rockchip-soc-v0.3.3) - 2026-06-23

### Other

- updated the following local packages: dma-api

## [0.3.2](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.3.1...rockchip-soc-v0.3.2) - 2026-06-09

### Other

- updated the following local packages: ax-kspin, dma-api

## [0.3.1](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.3.0...rockchip-soc-v0.3.1) - 2026-06-03

### Fixed

- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))

### Other

- *(deps)* update spin 0.10→0.12, ostool 0.19→0.21 ([#978](https://github.com/rcore-os/tgoskits/pull/978))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.3.0](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.2.0...rockchip-soc-v0.3.0) - 2026-05-22

### Added

- *(drivers)* add SD/MMC platform driver support ([#826](https://github.com/rcore-os/tgoskits/pull/826))

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/rockchip-soc-v0.1.2...rockchip-soc-v0.2.0) - 2026-05-15

### Added

- *(drivers)* migrate Sparreal driver crates ([#540](https://github.com/rcore-os/tgoskits/pull/540))

### Fixed

- *(rockchip-soc)* enable RK3588 USB PHY clocks ([#528](https://github.com/rcore-os/tgoskits/pull/528))
- *(rockchip-soc)* add rk3588 PCIe clock gates ([#474](https://github.com/rcore-os/tgoskits/pull/474))

### Other

- 添加 sparreal-os 组件的 GitHub 仓库链接
