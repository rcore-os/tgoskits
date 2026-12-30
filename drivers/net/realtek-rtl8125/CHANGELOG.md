# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.4](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.3.3...realtek-rtl8125-v0.3.4) - 2026-12-30

### Added

- *(axvisor)* generalize physical uplink and reuse QEMU builds ([#2588](https://github.com/rcore-os/tgoskits/pull/2588))
- *(axvisor)* bridge virtual NICs to the host uplink ([#2544](https://github.com/rcore-os/tgoskits/pull/2544))

### Other

- *(ax-sync)* bind portable lock families independently of the runtime ([#3609](https://github.com/rcore-os/tgoskits/pull/3609))
- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))

## [0.3.3](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.3.2...realtek-rtl8125-v0.3.3) - 2026-09-09

### Other

- updated the following local packages: rdif-eth

## [0.3.2](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.3.1...realtek-rtl8125-v0.3.2) - 2026-09-09

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(net)* optimize RTL8125 data path and polling ([#2227](https://github.com/rcore-os/tgoskits/pull/2227))

## [0.3.1](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.3.0...realtek-rtl8125-v0.3.1) - 2026-08-27

### Other

- *(sdmmc)* unify SDIO protocol and AIC8800 driver ([#2201](https://github.com/rcore-os/tgoskits/pull/2201))
- *(ax-net)* add queue-level NAPI runtime ([#2178](https://github.com/rcore-os/tgoskits/pull/2178))

## [0.3.0](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.12...realtek-rtl8125-v0.3.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))
- *(starry)* add reproducible iperf3 board benchmark ([#1948](https://github.com/rcore-os/tgoskits/pull/1948))

### Other

- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.2.12](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.11...realtek-rtl8125-v0.2.12) - 2026-08-09

### Other

- updated the following local packages: ax-kspin, dma-api, rdif-eth, mmio-api

## [0.2.11](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.10...realtek-rtl8125-v0.2.11) - 2026-08-03

### Other

- updated the following local packages: ax-kspin, dma-api, rdif-eth, mmio-api

## [0.2.10](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.9...realtek-rtl8125-v0.2.10) - 2026-07-23

### Fixed

- *(realtek-rtl8125)* advertise gigabit autonegotiation ([#1583](https://github.com/rcore-os/tgoskits/pull/1583))

## [0.2.9](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.8...realtek-rtl8125-v0.2.9) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, dma-api, rdif-eth

## [0.2.8](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.7...realtek-rtl8125-v0.2.8) - 2026-07-07

### Other

- updated the following local packages: ax-kspin, dma-api, rdif-eth

## [0.2.7](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.6...realtek-rtl8125-v0.2.7) - 2026-07-02

### Other

- *(net)* split IRQ handlers from NIC queues ([#1435](https://github.com/rcore-os/tgoskits/pull/1435))

## [0.2.6](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.5...realtek-rtl8125-v0.2.6) - 2026-06-27

### Added

- *(rdif-block)* add owned DMA queue primitives

### Fixed

- *(locking)* remove spin mutex usage from kernel paths ([#1380](https://github.com/rcore-os/tgoskits/pull/1380))

## [0.2.5](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.4...realtek-rtl8125-v0.2.5) - 2026-06-23

### Other

- updated the following local packages: rdif-eth, dma-api

## [0.2.4](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.3...realtek-rtl8125-v0.2.4) - 2026-06-22

### Other

- updated the following local packages: rdif-eth

## [0.2.3](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.2...realtek-rtl8125-v0.2.3) - 2026-06-12

### Other

- updated the following local packages: rdif-eth

## [0.2.2](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.1...realtek-rtl8125-v0.2.2) - 2026-06-09

### Other

- updated the following local packages: dma-api, rdif-eth

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.2.0...realtek-rtl8125-v0.2.1) - 2026-06-03

### Added

- *(dma-api)* add high-level dma sync helpers ([#1028](https://github.com/rcore-os/tgoskits/pull/1028))

### Fixed

- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))

### Other

- *(dma-api)* split coherent and streaming DMA APIs ([#932](https://github.com/rcore-os/tgoskits/pull/932))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/realtek-rtl8125-v0.1.0...realtek-rtl8125-v0.2.0) - 2026-05-15

### Added

- *(drivers)* migrate Sparreal driver crates ([#540](https://github.com/rcore-os/tgoskits/pull/540))

### Other

- Adds a StarryOS YOLOv8 UVC camera demo for OrangePi 5 Plus with RKNN/NPU inference and HTTP MJPEG streaming. ([#574](https://github.com/rcore-os/tgoskits/pull/574))
