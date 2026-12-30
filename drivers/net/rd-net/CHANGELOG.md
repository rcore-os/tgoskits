# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.4](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.3.3...rd-net-v0.3.4) - 2026-12-30

### Other

- *(repo)* let platforms assemble kernel and application libraries ([#3633](https://github.com/rcore-os/tgoskits/pull/3633))
- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))

## [0.3.3](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.3.2...rd-net-v0.3.3) - 2026-09-09

### Other

- updated the following local packages: rdif-eth

## [0.3.2](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.3.1...rd-net-v0.3.2) - 2026-09-09

### Other

- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(net)* optimize RTL8125 data path and polling ([#2227](https://github.com/rcore-os/tgoskits/pull/2227))

## [0.3.1](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.3.0...rd-net-v0.3.1) - 2026-08-27

### Other

- *(sdmmc)* unify SDIO protocol and AIC8800 driver ([#2201](https://github.com/rcore-os/tgoskits/pull/2201))
- *(ax-net)* add queue-level NAPI runtime ([#2178](https://github.com/rcore-os/tgoskits/pull/2178))

## [0.3.0](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.2.4...rd-net-v0.3.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))

## [0.2.4](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.2.3...rd-net-v0.2.4) - 2026-08-09

### Other

- updated the following local packages: dma-api, rdif-eth

## [0.2.3](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.2.2...rd-net-v0.2.3) - 2026-08-03

### Fixed

- *(dma-api)* retire legacy axdma release paths ([#1796](https://github.com/rcore-os/tgoskits/pull/1796))

## [0.2.2](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.2.1...rd-net-v0.2.2) - 2026-07-08

### Other

- updated the following local packages: dma-api, rdif-eth

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.2.0...rd-net-v0.2.1) - 2026-07-07

### Other

- updated the following local packages: dma-api, rdif-eth

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.1.7...rd-net-v0.2.0) - 2026-07-02

### Other

- *(irq-framework)* require boxed IRQ callbacks ([#1452](https://github.com/rcore-os/tgoskits/pull/1452))
- *(net)* split IRQ handlers from NIC queues ([#1435](https://github.com/rcore-os/tgoskits/pull/1435))

## [0.1.7](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.1.6...rd-net-v0.1.7) - 2026-06-27

### Added

- *(rdif-block)* add owned DMA queue primitives

## [0.1.6](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.1.5...rd-net-v0.1.6) - 2026-06-23

### Other

- *(ax-net)* add locking and concurrency documentation and remove deprecated interfaces ([#1340](https://github.com/rcore-os/tgoskits/pull/1340))

## [0.1.5](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.1.4...rd-net-v0.1.5) - 2026-06-22

### Added

- *(starry)* add Wayland app case ([#1160](https://github.com/rcore-os/tgoskits/pull/1160))
- *(poll)* add irq-safe deferred notifications ([#1278](https://github.com/rcore-os/tgoskits/pull/1278))
- runtime Wi-Fi AP/STA mode switch for AIC8800 on SG2002 (LicheeRV Nano) ([#1266](https://github.com/rcore-os/tgoskits/pull/1266))
- AIC8800 Wi-Fi SoftAP for SG2002 (LicheeRV Nano) ([#1185](https://github.com/rcore-os/tgoskits/pull/1185))

## [0.1.4](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.1.3...rd-net-v0.1.4) - 2026-06-12

### Added

- *(axruntime)* add runtime IRQ registration adapters

## [0.1.3](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.1.2...rd-net-v0.1.3) - 2026-06-09

### Other

- updated the following local packages: dma-api, rdif-eth

## [0.1.2](https://github.com/rcore-os/tgoskits/compare/rd-net-v0.1.1...rd-net-v0.1.2) - 2026-06-03

### Added

- *(dma-api)* add high-level dma sync helpers ([#1028](https://github.com/rcore-os/tgoskits/pull/1028))

### Other

- *(dma-api)* split coherent and streaming DMA APIs ([#932](https://github.com/rcore-os/tgoskits/pull/932))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.1.0](https://github.com/drivercraft/sparreal-os/releases/tag/rd-net-v0.1.0) - 2026-04-10

### Other

- ✨ feat(rd-net): 添加网络传输包装层，简化 DMA 缓冲区管理 ([#72](https://github.com/drivercraft/sparreal-os/pull/72))
