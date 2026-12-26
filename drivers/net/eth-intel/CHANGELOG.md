# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.5](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.2.4...eth-intel-v0.2.5) - 2026-12-26

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.2.4](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.2.3...eth-intel-v0.2.4) - 2026-09-11

### Other

- *(axbuild)* migrate test execution to shell check steps ([#2361](https://github.com/rcore-os/tgoskits/pull/2361))

## [0.2.3](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.2.2...eth-intel-v0.2.3) - 2026-09-09

### Other

- updated the following local packages: rdif-eth

## [0.2.2](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.2.1...eth-intel-v0.2.2) - 2026-09-09

### Other

- updated the following local packages: rdif-eth

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.2.0...eth-intel-v0.2.1) - 2026-08-27

### Other

- *(sdmmc)* unify SDIO protocol and AIC8800 driver ([#2201](https://github.com/rcore-os/tgoskits/pull/2201))
- *(ax-net)* add queue-level NAPI runtime ([#2178](https://github.com/rcore-os/tgoskits/pull/2178))

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.13...eth-intel-v0.2.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))

## [0.1.13](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.12...eth-intel-v0.1.13) - 2026-08-09

### Other

- updated the following local packages: dma-api, rdif-eth, mmio-api

## [0.1.12](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.11...eth-intel-v0.1.12) - 2026-08-03

### Other

- updated the following local packages: dma-api, rdif-eth, mmio-api

## [0.1.11](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.10...eth-intel-v0.1.11) - 2026-07-08

### Other

- updated the following local packages: dma-api, rdif-eth

## [0.1.10](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.9...eth-intel-v0.1.10) - 2026-07-07

### Other

- updated the following local packages: dma-api, rdif-eth

## [0.1.9](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.8...eth-intel-v0.1.9) - 2026-07-02

### Other

- *(net)* split IRQ handlers from NIC queues ([#1435](https://github.com/rcore-os/tgoskits/pull/1435))

## [0.1.8](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.7...eth-intel-v0.1.8) - 2026-06-27

### Added

- *(rdif-block)* add owned DMA queue primitives

## [0.1.7](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.6...eth-intel-v0.1.7) - 2026-06-23

### Other

- updated the following local packages: rdif-eth, dma-api

## [0.1.6](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.5...eth-intel-v0.1.6) - 2026-06-22

### Other

- updated the following local packages: rdif-eth

## [0.1.5](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.4...eth-intel-v0.1.5) - 2026-06-12

### Other

- updated the following local packages: rdif-eth

## [0.1.4](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.3...eth-intel-v0.1.4) - 2026-06-09

### Other

- updated the following local packages: pcie, dma-api, rdif-eth

## [0.1.3](https://github.com/rcore-os/tgoskits/compare/eth-intel-v0.1.2...eth-intel-v0.1.3) - 2026-06-03

### Added

- *(dma-api)* add high-level dma sync helpers ([#1028](https://github.com/rcore-os/tgoskits/pull/1028))

### Other

- *(dma-api)* split coherent and streaming DMA APIs ([#932](https://github.com/rcore-os/tgoskits/pull/932))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.1.1](https://github.com/drivercraft/sparreal-os/compare/eth-intel-v0.1.0...eth-intel-v0.1.1) - 2026-04-10

### Other

- ✨ feat(rd-net): 添加网络传输包装层，简化 DMA 缓冲区管理 ([#72](https://github.com/drivercraft/sparreal-os/pull/72))

## [0.1.0](https://github.com/drivercraft/sparreal-os/releases/tag/eth-intel-v0.1.0) - 2026-03-11

### Other

- ✨ feat: 添加 rdif-net 驱动接口和 e1000 驱动 ([#52](https://github.com/drivercraft/sparreal-os/pull/52))
