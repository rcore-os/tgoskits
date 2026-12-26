# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.25](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.24...ax-percpu-v0.4.25) - 2026-12-26

### Added

- *(someboot)* support RISC-V UEFI handoff from axloader ([#3083](https://github.com/rcore-os/tgoskits/pull/3083))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(someboot)* transfer runtime state to its owners ([#3278](https://github.com/rcore-os/tgoskits/pull/3278))

## [0.4.24](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.23...ax-percpu-v0.4.24) - 2026-09-22

### Other

- updated the following local packages: cpu-local

## [0.4.23](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.22...ax-percpu-v0.4.23) - 2026-09-18

### Other

- *(sched)* reduce scheduler and futex hot-path overhead ([#2399](https://github.com/rcore-os/tgoskits/pull/2399))

## [0.4.22](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.21...ax-percpu-v0.4.22) - 2026-09-13

### Other

- updated the following local packages: cpu-local

## [0.4.21](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.20...ax-percpu-v0.4.21) - 2026-09-11

### Other

- updated the following local packages: cpu-local

## [0.4.20](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.19...ax-percpu-v0.4.20) - 2026-09-10

### Fixed

- Publish the workspace `cpu-local 0.3` dependency so registry consumers use the
  same CPU-local types as the current workspace.

## [0.4.19](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.18...ax-percpu-v0.4.19) - 2026-09-09

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.4.18](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.17...ax-percpu-v0.4.18) - 2026-08-20

### Added

- *(percpu)* add scheduler-owned CPU access ([#2081](https://github.com/rcore-os/tgoskits/pull/2081))

### Other

- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

### Added

- Add non-escaping current-CPU-area callbacks for future CPU-owned access before
  a `CpuPin` exists; there is no runtime caller yet.

## [0.4.17](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.16...ax-percpu-v0.4.17) - 2026-08-09

### Other

- updated the following local packages: ax-percpu-macros, ax-lazyinit

## [0.4.16](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.15...ax-percpu-v0.4.16) - 2026-08-03

### Other

- updated the following local packages: cpu-local, ax-lazyinit

## [0.4.15](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.14...ax-percpu-v0.4.15) - 2026-07-23

### Other

- *(cpu-local)* extract per-CPU register ownership ([#1662](https://github.com/rcore-os/tgoskits/pull/1662))

### Changed

- Use dynamically allocated CPU areas exclusively; the ELF now retains one typed template and
  platforms initialize every runtime area before binding a CPU.

### Removed

- Remove the linked/static storage modes and all compatibility features except `host-test`.
- Remove the former prefixed/legacy linker sections, symbols, C ABI exports, and linked-layout
  Rust entry points. The supported contract is `.percpu.template`, `.percpu.init`,
  `.percpu.align`, `__PERCPU_*`, `__CPU_LOCAL_*`, and the neutral `__percpu_*` initialization ABI.

## [0.4.14](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.13...ax-percpu-v0.4.14) - 2026-07-07

### Other

- update Cargo.toml dependencies

## [0.4.13](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.12...ax-percpu-v0.4.13) - 2026-06-09

### Added

- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))

## [0.4.12](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.11...ax-percpu-v0.4.12) - 2026-06-03

### Other

- *(deps)* update spin 0.10→0.12, ostool 0.19→0.21 ([#978](https://github.com/rcore-os/tgoskits/pull/978))

## [0.4.11](https://github.com/rcore-os/tgoskits/compare/ax-percpu-v0.4.10...ax-percpu-v0.4.11) - 2026-05-15

### Other

- updated the following local packages: ax-kernel-guard
