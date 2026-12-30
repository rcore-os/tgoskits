# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.4.1...sg2002-tpu-v0.5.0) - 2026-12-30

### Other

- *(ax-sync)* bind portable lock families independently of the runtime ([#3609](https://github.com/rcore-os/tgoskits/pull/3609))
- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))

## [0.4.1](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.4.0...sg2002-tpu-v0.4.1) - 2026-09-09

### Other

- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.4.0](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.10...sg2002-tpu-v0.4.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))

### Other

- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.3.10](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.9...sg2002-tpu-v0.3.10) - 2026-08-09

### Other

- updated the following local packages: ax-errno, ax-kspin, dma-api, ax-memory-addr, axklib

## [0.3.9](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.8...sg2002-tpu-v0.3.9) - 2026-08-03

### Fixed

- *(dma-api)* retire legacy axdma release paths ([#1796](https://github.com/rcore-os/tgoskits/pull/1796))

## [0.3.8](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.7...sg2002-tpu-v0.3.8) - 2026-07-23

### Other

- updated the following local packages: ax-dma

## [0.3.7](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.6...sg2002-tpu-v0.3.7) - 2026-07-10

### Other

- updated the following local packages: ax-dma

## [0.3.6](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.5...sg2002-tpu-v0.3.6) - 2026-07-08

### Other

- updated the following local packages: ax-dma

## [0.3.5](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.4...sg2002-tpu-v0.3.5) - 2026-07-08

### Other

- updated the following local packages: ax-dma

## [0.3.4](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.3...sg2002-tpu-v0.3.4) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, ax-dma

## [0.3.3](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.2...sg2002-tpu-v0.3.3) - 2026-07-07

### Other

- updated the following local packages: ax-kspin, ax-dma

## [0.3.2](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.1...sg2002-tpu-v0.3.2) - 2026-07-02

### Other

- updated the following local packages: ax-kspin, ax-errno, ax-dma

## [0.3.1](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.3.0...sg2002-tpu-v0.3.1) - 2026-06-27

### Other

- updated the following local packages: ax-dma

## [0.3.0](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.2.0...sg2002-tpu-v0.3.0) - 2026-06-23

### Other

- Tpu kworker clean ([#1352](https://github.com/rcore-os/tgoskits/pull/1352))

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.1.6...sg2002-tpu-v0.2.0) - 2026-06-22

### Added

- tpu add tdma irq. ([#1269](https://github.com/rcore-os/tgoskits/pull/1269))

## [0.1.6](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.1.5...sg2002-tpu-v0.1.6) - 2026-06-12

### Other

- updated the following local packages: ax-dma

## [0.1.5](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.1.4...sg2002-tpu-v0.1.5) - 2026-06-11

### Other

- updated the following local packages: ax-dma

## [0.1.4](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.1.3...sg2002-tpu-v0.1.4) - 2026-06-09

### Other

- updated the following local packages: ax-kspin, ax-dma

## [0.1.3](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.1.2...sg2002-tpu-v0.1.3) - 2026-06-03

### Fixed

- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))

## [0.1.2](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.1.1...sg2002-tpu-v0.1.2) - 2026-05-22

### Other

- updated the following local packages: ax-errno, ax-dma

## [0.1.1](https://github.com/rcore-os/tgoskits/compare/sg2002-tpu-v0.1.0...sg2002-tpu-v0.1.1) - 2026-05-19

### Other

- updated the following local packages: ax-errno, ax-dma

## [0.1.0](https://github.com/rcore-os/tgoskits/releases/tag/sg2002-tpu-v0.1.0) - 2026-05-15

### Added

- *(starry)* add sg2002 TPU/Ion driver and pass length to device mmap

### Other

- Ion buffer 生命周期由 Arc<IonBuffer> 管理
