# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.8.4...ax-mm-v0.9.0) - 2026-12-26

### Added

- *(someboot)* support RISC-V UEFI handoff from axloader ([#3083](https://github.com/rcore-os/tgoskits/pull/3083))
- *(axloader)* add LoongArch EFI with shared someboot capabilities ([#2620](https://github.com/rcore-os/tgoskits/pull/2620))

### Fixed

- *(starry-kernel)* patch kernel text through a temporary alias ([#2779](https://github.com/rcore-os/tgoskits/pull/2779))

### Other

- *(ax-runtime)* separate terminal handoff from filesystem policy ([#3374](https://github.com/rcore-os/tgoskits/pull/3374))
- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- *(ax-task)* reduce AxVisor guest task-switch latency ([#3128](https://github.com/rcore-os/tgoskits/pull/3128))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))

## [0.8.4](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.8.3...ax-mm-v0.8.4) - 2026-09-22

### Other

- updated the following local packages: ax-cpu, ax-hal

## [0.8.3](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.8.2...ax-mm-v0.8.3) - 2026-09-21

### Other

- updated the following local packages: ax-hal

## [0.8.2](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.8.1...ax-mm-v0.8.2) - 2026-09-18

### Other

- updated the following local packages: ax-cpu, ax-hal

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.8.0...ax-mm-v0.8.1) - 2026-09-13

### Other

- updated the following local packages: ax-cpu, ax-hal

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.7.0...ax-mm-v0.8.0) - 2026-09-11

### Other

- *(ax-cpu)* [**breaking**] centralize CPU mechanisms and architecture backends ([#2363](https://github.com/rcore-os/tgoskits/pull/2363))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.6.0...ax-mm-v0.7.0) - 2026-09-09

### Added

- *(starry-mm)* redesign VMA lifecycle and transactional updates ([#2261](https://github.com/rcore-os/tgoskits/pull/2261))
- feat(StarryOS)：Enhance axivc IVC char devices and improve ioctl handling ([#2214](https://github.com/rcore-os/tgoskits/pull/2214))

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.31...ax-mm-v0.6.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))

### Fixed

- *(ax-mm)* free frame after lazy remap failure ([#2094](https://github.com/rcore-os/tgoskits/pull/2094))
- *(ax-mm)* roll back failed populated mappings ([#2079](https://github.com/rcore-os/tgoskits/pull/2079))
- *(ax-cpu)* harden user access and architecture state transitions ([#2075](https://github.com/rcore-os/tgoskits/pull/2075))

### Other

- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.5.31](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.30...ax-mm-v0.5.31) - 2026-08-09

### Other

- *(memory)* unify page-table execution on page-table-generic ([#1911](https://github.com/rcore-os/tgoskits/pull/1911))

## [0.5.30](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.29...ax-mm-v0.5.30) - 2026-08-03

### Other

- updated the following local packages: ax-kspin, ax-lazyinit, ax-memory-addr, ax-errno, ax-memory-set, ax-hal, ax-page-table-multiarch, ax-alloc

## [0.5.29](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.28...ax-mm-v0.5.29) - 2026-07-23

### Other

- updated the following local packages: ax-alloc, ax-hal

## [0.5.28](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.27...ax-mm-v0.5.28) - 2026-07-10

### Other

- updated the following local packages: ax-hal, ax-alloc

## [0.5.27](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.26...ax-mm-v0.5.27) - 2026-07-08

### Other

- updated the following local packages: ax-hal, ax-alloc

## [0.5.26](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.25...ax-mm-v0.5.26) - 2026-07-08

### Other

- updated the following local packages: ax-alloc, ax-hal

## [0.5.25](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.24...ax-mm-v0.5.25) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, ax-alloc, ax-hal

## [0.5.24](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.23...ax-mm-v0.5.24) - 2026-07-07

### Other

- updated the following local packages: ax-kspin, ax-memory-set, ax-hal, ax-alloc

## [0.5.23](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.22...ax-mm-v0.5.23) - 2026-07-02

### Other

- updated the following local packages: ax-kspin, ax-errno, ax-hal, ax-page-table-multiarch, ax-alloc, ax-memory-set

## [0.5.22](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.21...ax-mm-v0.5.22) - 2026-06-27

### Other

- updated the following local packages: ax-hal, ax-alloc

## [0.5.21](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.20...ax-mm-v0.5.21) - 2026-06-23

### Other

- updated the following local packages: ax-hal, ax-kspin, ax-alloc

## [0.5.20](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.19...ax-mm-v0.5.20) - 2026-06-22

### Other

- updated the following local packages: ax-hal, ax-alloc

## [0.5.19](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.18...ax-mm-v0.5.19) - 2026-06-12

### Other

- updated the following local packages: ax-hal, ax-alloc

## [0.5.18](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.17...ax-mm-v0.5.18) - 2026-06-11

### Fixed

- *(starry)* support eBPF ringbuf mmap on LoongArch DMW ([#1208](https://github.com/rcore-os/tgoskits/pull/1208))

## [0.5.17](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.16...ax-mm-v0.5.17) - 2026-06-09

### Other

- updated the following local packages: ax-page-table-multiarch, ax-kspin, ax-alloc, ax-hal

## [0.5.16](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.15...ax-mm-v0.5.16) - 2026-06-03

### Other

- *(ax-alloc)* remove ax-allocator dependency, simplify to TLSF/buddy-slab backends ([#987](https://github.com/rcore-os/tgoskits/pull/987))
- Refactor workspace structure and update dependencies ([#864](https://github.com/rcore-os/tgoskits/pull/864))

## [0.5.15](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.14...ax-mm-v0.5.15) - 2026-05-22

### Other

- updated the following local packages: ax-errno, ax-hal, ax-memory-set, ax-page-table-multiarch, ax-alloc

## [0.5.14](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.13...ax-mm-v0.5.14) - 2026-05-19

### Other

- updated the following local packages: ax-errno, ax-alloc, ax-memory-set, ax-page-table-multiarch, ax-hal

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.12...ax-mm-v0.5.13) - 2026-05-15

### Added

- *(mm)* track backend split metadata and generate real /proc maps output ([#306](https://github.com/rcore-os/tgoskits/pull/306))

### Fixed

- *(rockchip-soc)* enable RK3588 USB PHY clocks ([#528](https://github.com/rcore-os/tgoskits/pull/528))

### Other

- *(arceos-modules)* inherit workspace metadata

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/ax-mm-v0.5.11...ax-mm-v0.5.12) - 2026-04-27

### Other

- updated the following local packages: ax-alloc
