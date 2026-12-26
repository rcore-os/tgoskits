# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.10.0](https://github.com/rcore-os/tgoskits/compare/page-table-generic-v0.9.1...page-table-generic-v0.10.0) - 2026-12-26

### Added

- *(someboot)* support RISC-V UEFI handoff from axloader ([#3083](https://github.com/rcore-os/tgoskits/pull/3083))
- *(axloader)* add LoongArch EFI with shared someboot capabilities ([#2620](https://github.com/rcore-os/tgoskits/pull/2620))

### Fixed

- *(starry)* make fcntl14 pass without extending its timeout ([#2472](https://github.com/rcore-os/tgoskits/pull/2472))

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(page-table-generic)* batch range unmaps with deferred retirement ([#2522](https://github.com/rcore-os/tgoskits/pull/2522))

## [0.9.1](https://github.com/rcore-os/tgoskits/compare/page-table-generic-v0.9.0...page-table-generic-v0.9.1) - 2026-09-21

### Fixed

- *(starry-kernel)* defer page-table reclaim until TLB acknowledgement ([#2455](https://github.com/rcore-os/tgoskits/pull/2455))

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/page-table-generic-v0.8.0...page-table-generic-v0.9.0) - 2026-09-09

### Added

- *(starry-mm)* redesign VMA lifecycle and transactional updates ([#2261](https://github.com/rcore-os/tgoskits/pull/2261))

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/page-table-generic-v0.7.5...page-table-generic-v0.8.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))

## [0.7.5](https://github.com/rcore-os/tgoskits/compare/page-table-generic-v0.7.4...page-table-generic-v0.7.5) - 2026-08-09

### Other

- *(memory)* unify page-table execution on page-table-generic ([#1911](https://github.com/rcore-os/tgoskits/pull/1911))

## [0.7.4](https://github.com/rcore-os/tgoskits/compare/page-table-generic-v0.7.3...page-table-generic-v0.7.4) - 2026-07-07

### Other

- *(axvm)* use generic nested page tables ([#1477](https://github.com/rcore-os/tgoskits/pull/1477))

## [0.7.3](https://github.com/rcore-os/tgoskits/compare/page-table-generic-v0.7.2...page-table-generic-v0.7.3) - 2026-06-03

### Other

- Refactor code structure for improved readability and maintainability ([#982](https://github.com/rcore-os/tgoskits/pull/982))

## [0.7.1](https://github.com/drivercraft/sparreal-os/compare/page-table-generic-v0.7.0...page-table-generic-v0.7.1) - 2026-03-04

### Other

- ✨ feat: smp and precpu support ([#20](https://github.com/drivercraft/sparreal-os/pull/20))
