# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.7.0...rockchip-npu-v0.8.0) - 2026-12-30

### Other

- *(repo)* let platforms assemble kernel and application libraries ([#3633](https://github.com/rcore-os/tgoskits/pull/3633))
- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(test)* organize Starry and AxVisor suites and reduce test boots ([#2813](https://github.com/rcore-os/tgoskits/pull/2813))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.6.0...rockchip-npu-v0.7.0) - 2026-09-18

### Fixed

- *(ci)* restore RK3588 NPU inference and require complete workload success ([#2441](https://github.com/rcore-os/tgoskits/pull/2441))
- *(rknpu)* enforce per-owner and per-device GEM allocation quotas ([#2424](https://github.com/rcore-os/tgoskits/pull/2424))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.5.0...rockchip-npu-v0.6.0) - 2026-09-13

### Fixed

- *(rknpu)* copy and validate user task arrays before NPU submit ([#2327](https://github.com/rcore-os/tgoskits/pull/2327))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.4.0...rockchip-npu-v0.5.0) - 2026-09-11

### Fixed

- *(rknpu)* add timeout error handling and update ioctl error mapping ([#2324](https://github.com/rcore-os/tgoskits/pull/2324))

### Other

- *(ax-task)* unify thread lifecycle and PREEMPT_RT lock semantics ([#2357](https://github.com/rcore-os/tgoskits/pull/2357))

## [0.4.0](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.3.0...rockchip-npu-v0.4.0) - 2026-09-09

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.3.0](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.13...rockchip-npu-v0.3.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))

### Other

- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.2.13](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.12...rockchip-npu-v0.2.13) - 2026-08-09

### Other

- updated the following local packages: dma-api, rdif-base

## [0.2.12](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.11...rockchip-npu-v0.2.12) - 2026-08-03

### Fixed

- *(dma-api)* retire legacy axdma release paths ([#1796](https://github.com/rcore-os/tgoskits/pull/1796))

### Other

- *(block)* adopt IRQ-driven multi-queue runtime ([#1768](https://github.com/rcore-os/tgoskits/pull/1768))

## [0.2.11](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.10...rockchip-npu-v0.2.11) - 2026-07-23

### Other

- update Cargo.toml dependencies

## [0.2.10](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.9...rockchip-npu-v0.2.10) - 2026-07-08

### Other

- updated the following local packages: dma-api

## [0.2.9](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.8...rockchip-npu-v0.2.9) - 2026-07-07

### Other

- update Cargo.toml dependencies

## [0.2.8](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.7...rockchip-npu-v0.2.8) - 2026-07-02

### Added

- *(rockchip-jpeg)* add RK3588 hardware JPEG decoder (VDPU720) with MPP /dev/mpp_service ([#1456](https://github.com/rcore-os/tgoskits/pull/1456))

## [0.2.7](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.6...rockchip-npu-v0.2.7) - 2026-06-27

### Added

- *(rdif-block)* add owned DMA queue primitives

### Fixed

- *(rknpu)* honor GEM cache flags for mmap ([#1364](https://github.com/rcore-os/tgoskits/pull/1364))

## [0.2.6](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.5...rockchip-npu-v0.2.6) - 2026-06-23

### Other

- updated the following local packages: dma-api

## [0.2.5](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.4...rockchip-npu-v0.2.5) - 2026-06-12

### Other

- updated the following local packages: rdif-base

## [0.2.4](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.3...rockchip-npu-v0.2.4) - 2026-06-11

### Added

- *(orangepi-5-plus-uvc-rknn)* add RKNN bench validation ([#1189](https://github.com/rcore-os/tgoskits/pull/1189))

## [0.2.3](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.2...rockchip-npu-v0.2.3) - 2026-06-09

### Other

- updated the following local packages: rdif-base, dma-api

## [0.2.2](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.1...rockchip-npu-v0.2.2) - 2026-06-03

### Added

- *(dma-api)* add high-level dma sync helpers ([#1028](https://github.com/rcore-os/tgoskits/pull/1028))

### Other

- *(deps)* update spin 0.10→0.12, ostool 0.19→0.21 ([#978](https://github.com/rcore-os/tgoskits/pull/978))
- *(dma-api)* split coherent and streaming DMA APIs ([#932](https://github.com/rcore-os/tgoskits/pull/932))

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.2.0...rockchip-npu-v0.2.1) - 2026-05-22

### Other

- updated the following local packages: rockchip-soc

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.1.1...rockchip-npu-v0.2.0) - 2026-05-15

### Added

- *(drivers)* migrate Sparreal driver crates ([#540](https://github.com/rcore-os/tgoskits/pull/540))
- *(rockchip-soc)* migrate RK3588 clocks ([#384](https://github.com/rcore-os/tgoskits/pull/384))

### Other

- Adds a StarryOS YOLOv8 UVC camera demo for OrangePi 5 Plus with RKNN/NPU inference and HTTP MJPEG streaming. ([#574](https://github.com/rcore-os/tgoskits/pull/574))
- remove unused dependencies and clean up test code ([#392](https://github.com/rcore-os/tgoskits/pull/392))
- *(rockchip-npu)* inherit workspace metadata

## [0.1.1](https://github.com/rcore-os/tgoskits/compare/rockchip-npu-v0.1.0...rockchip-npu-v0.1.1) - 2026-04-27

### Other

- update Cargo.toml dependencies
