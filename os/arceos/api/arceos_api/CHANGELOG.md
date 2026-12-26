# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.8.6...ax-api-v0.9.0) - 2026-12-26

### Added

- *(starry-kernel)* align filesystem, network and input semantics with Linux ([#3166](https://github.com/rcore-os/tgoskits/pull/3166))
- *(ax-std)* configure scheduling policy and CPU affinity at thread creation ([#3461](https://github.com/rcore-os/tgoskits/pull/3461))
- *(starry)* enable the venus 3D face on card0 ([#2630](https://github.com/rcore-os/tgoskits/pull/2630))

### Other

- *(sync)* unify native kernel locks and isolate lock_api adapters ([#3572](https://github.com/rcore-os/tgoskits/pull/3572))
- *(arceos)* expose current-thread scheduling policy changes ([#3352](https://github.com/rcore-os/tgoskits/pull/3352))
- *(ax-task)* unify ordered waits and generation-safe handoff ([#3399](https://github.com/rcore-os/tgoskits/pull/3399))
- *(axfs-ng-vfs)* isolate mount state and filesystem capabilities ([#2914](https://github.com/rcore-os/tgoskits/pull/2914))
- *(ax-config)* unify build inputs and runtime configuration ([#2780](https://github.com/rcore-os/tgoskits/pull/2780))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))
- *(gpu)* add portable GPU and display driver stack ([#2506](https://github.com/rcore-os/tgoskits/pull/2506))

## [0.8.6](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.8.5...ax-api-v0.8.6) - 2026-09-22

### Other

- updated the following local packages: ax-display, ax-runtime, ax-hal

## [0.8.5](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.8.4...ax-api-v0.8.5) - 2026-09-21

### Fixed

- *(axvisor)* validate guest kernels and complete shell editing ([#2462](https://github.com/rcore-os/tgoskits/pull/2462))

## [0.8.4](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.8.3...ax-api-v0.8.4) - 2026-09-18

### Fixed

- *(starry-kernel)* enforce executable inode write exclusion ([#2375](https://github.com/rcore-os/tgoskits/pull/2375))

## [0.8.3](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.8.2...ax-api-v0.8.3) - 2026-09-13

### Other

- updated the following local packages: ax-hal, ax-runtime

## [0.8.2](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.8.1...ax-api-v0.8.2) - 2026-09-12

### Other

- updated the following local packages: ax-runtime

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.8.0...ax-api-v0.8.1) - 2026-09-11

### Other

- *(ax-task)* unify thread lifecycle and PREEMPT_RT lock semantics ([#2357](https://github.com/rcore-os/tgoskits/pull/2357))

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.9...ax-api-v0.8.0) - 2026-09-09

### Fixed

- *(ax-posix-api)* deliver EPOLLIN/EPOLLOUT edges via direction-split readiness versions ([#2235](https://github.com/rcore-os/tgoskits/pull/2235))

### Other

- *(ax-task)* [**breaking**] organize scheduler namespaces and unify runtime APIs ([#2313](https://github.com/rcore-os/tgoskits/pull/2313))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(rsext4)* [**breaking**] align ext4 semantics with Linux 7.1 ([#1957](https://github.com/rcore-os/tgoskits/pull/1957))

## [0.7.9](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.8...ax-api-v0.7.9) - 2026-08-27

### Other

- *(runtime)* make IRQ and multitasking mandatory ([#2188](https://github.com/rcore-os/tgoskits/pull/2188))
- *(axvm)* unify host timer ownership ([#2190](https://github.com/rcore-os/tgoskits/pull/2190))

## [0.7.8](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.7...ax-api-v0.7.8) - 2026-08-20

### Fixed

- *(console)* unify sleepable runtime console arbitration ([#2113](https://github.com/rcore-os/tgoskits/pull/2113))

### Other

- *(serial)* establish bounded owner-affine UART runtime ([#2076](https://github.com/rcore-os/tgoskits/pull/2076))
- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.7.7](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.6...ax-api-v0.7.7) - 2026-08-09

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.7.6](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.5...ax-api-v0.7.6) - 2026-08-03

### Fixed

- *(dma-api)* retire legacy axdma release paths ([#1796](https://github.com/rcore-os/tgoskits/pull/1796))

### Other

- *(block)* adopt IRQ-driven multi-queue runtime ([#1768](https://github.com/rcore-os/tgoskits/pull/1768))

## [0.7.5](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.4...ax-api-v0.7.5) - 2026-07-23

### Other

- updated the following local packages: ax-io, ax-alloc, axpoll, ax-hal, ax-ipi, ax-task, ax-fs-ng, ax-net, ax-runtime, ax-mm, ax-sync, ax-display, ax-dma

## [0.7.4](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.3...ax-api-v0.7.4) - 2026-07-10

### Other

- updated the following local packages: ax-hal, ax-runtime, ax-alloc, ax-ipi, ax-mm, ax-task, ax-sync, ax-display, ax-dma, ax-fs-ng, ax-net

## [0.7.3](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.2...ax-api-v0.7.3) - 2026-07-08

### Other

- updated the following local packages: ax-hal, ax-runtime, ax-alloc, ax-ipi, ax-mm, ax-task, ax-sync, ax-display, ax-dma, ax-fs-ng, ax-net

## [0.7.2](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.1...ax-api-v0.7.2) - 2026-07-08

### Other

- updated the following local packages: ax-alloc, ax-hal, ax-ipi, ax-mm, ax-task, ax-sync, ax-display, ax-dma, ax-fs-ng, ax-net, ax-runtime

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.7.0...ax-api-v0.7.1) - 2026-07-08

### Other

- updated the following local packages: ax-task, ax-alloc, axpoll, ax-hal, ax-ipi, ax-mm, ax-sync, ax-display, ax-dma, ax-fs-ng, ax-log, ax-net, ax-runtime

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.6.4...ax-api-v0.7.0) - 2026-07-07

### Other

- Remove `ax-feat` crate and redistribute features across runtime, API, and user library layers ([#1513](https://github.com/rcore-os/tgoskits/pull/1513))
- remove static platform and axconfig generation, make dynamic platform the only path ([#1478](https://github.com/rcore-os/tgoskits/pull/1478))

## [0.6.4](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.6.3...ax-api-v0.6.4) - 2026-07-02

### Other

- updated the following local packages: ax-errno, ax-hal, ax-ipi, ax-task, ax-display, ax-dma, ax-fs-ng, ax-net, ax-runtime, ax-feat, ax-io, ax-alloc, axpoll, ax-config, ax-mm, ax-sync, ax-log

## [0.6.3](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.6.2...ax-api-v0.6.3) - 2026-06-27

### Other

- updated the following local packages: axpoll, ax-hal, ax-ipi, ax-task, ax-fs-ng, ax-net, ax-runtime, ax-feat, ax-alloc, ax-mm, ax-sync, ax-display, ax-dma

## [0.6.2](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.6.1...ax-api-v0.6.2) - 2026-06-23

### Other

- *(ax-net)* add locking and concurrency documentation and remove deprecated interfaces ([#1340](https://github.com/rcore-os/tgoskits/pull/1340))

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.6.0...ax-api-v0.6.1) - 2026-06-22

### Other

- *(ax-runtime)* adapt submit-poll fs block irq registration ([#1228](https://github.com/rcore-os/tgoskits/pull/1228))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.5.19...ax-api-v0.6.0) - 2026-06-12

### Fixed

- *(axtask)* improve might_sleep diagnostics and coverage ([#1235](https://github.com/rcore-os/tgoskits/pull/1235))
- *(axtask)* use monotonic deadlines for sleeps ([#1240](https://github.com/rcore-os/tgoskits/pull/1240))

### Other

- *(ax-net)* unify network stack into single net/ax-net crate, r… ([#1203](https://github.com/rcore-os/tgoskits/pull/1203))

## [0.5.19](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.5.18...ax-api-v0.5.19) - 2026-06-11

### Other

- updated the following local packages: ax-alloc, ax-config, ax-hal, ax-mm, ax-task, ax-ipi, ax-sync, ax-display, ax-dma, ax-fs, ax-net, ax-runtime, ax-feat

## [0.5.18](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.5.17...ax-api-v0.5.18) - 2026-06-09

### Added

- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))

## [0.5.17](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.5.16...ax-api-v0.5.17) - 2026-06-03

### Added

- *(axtask)* add task stack guard page support ([#811](https://github.com/rcore-os/tgoskits/pull/811))

### Other

- *(ax-alloc)* remove ax-allocator dependency, simplify to TLSF/buddy-slab backends ([#987](https://github.com/rcore-os/tgoskits/pull/987))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))
- Refactor workspace structure and update dependencies ([#864](https://github.com/rcore-os/tgoskits/pull/864))

## [0.5.16](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.5.15...ax-api-v0.5.16) - 2026-05-22

### Other

- updated the following local packages: ax-errno, ax-hal, ax-task, ax-runtime, ax-feat, ax-io, ax-alloc, ax-mm, ax-dma, ax-driver, ax-sync, ax-display, ax-fs, ax-ipi, ax-net

## [0.5.15](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.5.14...ax-api-v0.5.15) - 2026-05-19

### Other

- updated the following local packages: ax-errno, ax-alloc, ax-driver, ax-task, ax-io, ax-hal, ax-mm, ax-dma, ax-sync, ax-display, ax-fs, ax-ipi, ax-net, ax-runtime, ax-feat

## [0.5.14](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.5.13...ax-api-v0.5.14) - 2026-05-15

### Other

- updated the following local packages: ax-io, ax-alloc, ax-config, ax-hal, ax-mm, ax-sync, ax-fs, ax-log, ax-net, ax-dma, ax-driver, ax-task, ax-display, ax-ipi, ax-runtime, ax-feat

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/ax-api-v0.5.11...ax-api-v0.5.12) - 2026-04-27

### Other

- updated the following local packages: ax-alloc
