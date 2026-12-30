# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.6.0...rdif-eth-v0.7.0) - 2026-12-30

### Added

- *(axvisor)* generalize physical uplink and reuse QEMU builds ([#2588](https://github.com/rcore-os/tgoskits/pull/2588))
- *(axvisor)* bridge virtual NICs to the host uplink ([#2544](https://github.com/rcore-os/tgoskits/pull/2544))

### Other

- *(repo)* let platforms assemble kernel and application libraries ([#3633](https://github.com/rcore-os/tgoskits/pull/3633))
- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.5.0...rdif-eth-v0.6.0) - 2026-09-09

### Fixed

- *(ax-net)* skip absent devices after owner startup ([#2288](https://github.com/rcore-os/tgoskits/pull/2288))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.4.1...rdif-eth-v0.5.0) - 2026-09-09

### Added

- *(aic8800)* integrate AKA WPA2 Wi-Fi and iperf validation ([#2222](https://github.com/rcore-os/tgoskits/pull/2222))

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(net)* optimize RTL8125 data path and polling ([#2227](https://github.com/rcore-os/tgoskits/pull/2227))

## [0.4.1](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.4.0...rdif-eth-v0.4.1) - 2026-08-27

### Other

- *(sdmmc)* unify SDIO protocol and AIC8800 driver ([#2201](https://github.com/rcore-os/tgoskits/pull/2201))
- *(ax-net)* add queue-level NAPI runtime ([#2178](https://github.com/rcore-os/tgoskits/pull/2178))

## [0.4.0](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.10...rdif-eth-v0.4.0) - 2026-08-20

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))

## [0.3.10](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.9...rdif-eth-v0.3.10) - 2026-08-09

### Other

- updated the following local packages: axtest, dma-api, rdif-base

## [0.3.9](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.8...rdif-eth-v0.3.9) - 2026-08-03

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.3.8](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.7...rdif-eth-v0.3.8) - 2026-07-08

### Other

- updated the following local packages: dma-api

## [0.3.7](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.6...rdif-eth-v0.3.7) - 2026-07-07

### Other

- updated the following local packages: dma-api

## [0.3.6](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.5...rdif-eth-v0.3.6) - 2026-07-02

### Other

- *(irq-framework)* require boxed IRQ callbacks ([#1452](https://github.com/rcore-os/tgoskits/pull/1452))
- *(net)* split IRQ handlers from NIC queues ([#1435](https://github.com/rcore-os/tgoskits/pull/1435))

## [0.3.5](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.4...rdif-eth-v0.3.5) - 2026-06-27

### Other

- updated the following local packages: dma-api

## [0.3.4](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.3...rdif-eth-v0.3.4) - 2026-06-23

### Other

- release ([#1342](https://github.com/rcore-os/tgoskits/pull/1342))

## [0.3.3](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.2...rdif-eth-v0.3.3) - 2026-06-22

### Added

- AIC8800 Wi-Fi SoftAP for SG2002 (LicheeRV Nano) ([#1185](https://github.com/rcore-os/tgoskits/pull/1185))

### Other

- release ([#1263](https://github.com/rcore-os/tgoskits/pull/1263))

## [0.3.3](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.2...rdif-eth-v0.3.3) - 2026-06-22

### Added

- AIC8800 Wi-Fi SoftAP for SG2002 (LicheeRV Nano) ([#1185](https://github.com/rcore-os/tgoskits/pull/1185))

## [0.3.2](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.1...rdif-eth-v0.3.2) - 2026-06-12

### Other

- updated the following local packages: rdif-base

## [0.3.1](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.3.0...rdif-eth-v0.3.1) - 2026-06-09

### Other

- updated the following local packages: rdif-base, dma-api

## [0.3.0](https://github.com/rcore-os/tgoskits/compare/rdif-eth-v0.2.1...rdif-eth-v0.3.0) - 2026-06-03

### Other

- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.2.0](https://github.com/drivercraft/sparreal-os/compare/rdif-eth-v0.1.1...rdif-eth-v0.2.0) - 2026-04-10

### Other

- ✨ feat(rd-net): 添加网络传输包装层，简化 DMA 缓冲区管理 ([#72](https://github.com/drivercraft/sparreal-os/pull/72))

## [0.1.1](https://github.com/drivercraft/sparreal-os/compare/rdif-eth-v0.1.0...rdif-eth-v0.1.1) - 2026-03-11

### Other

- release ([#53](https://github.com/drivercraft/sparreal-os/pull/53))

## [0.1.0](https://github.com/drivercraft/sparreal-os/releases/tag/rdif-eth-v0.1.0) - 2026-03-11

### Other

- ✨ feat: 添加 rdif-net 驱动接口和 e1000 驱动 ([#52](https://github.com/drivercraft/sparreal-os/pull/52))

## [0.1.1](https://github.com/drivercraft/rdrive/releases/tag/rdif-net-v0.1.1) - 2025-06-25

### Added

- add rdif-net package and implement Interface trait
