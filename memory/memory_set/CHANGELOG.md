# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.8.0...ax-memory-set-v0.8.1) - 2026-12-26

### Other

- *(verification)* migrate component proofs to Verus ([#3534](https://github.com/rcore-os/tgoskits/pull/3534))
- *(repo)* explore formal verification of kernel components with Kani and Verus ([#3496](https://github.com/rcore-os/tgoskits/pull/3496))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(memory-set)* index free gaps for VMA placement ([#2520](https://github.com/rcore-os/tgoskits/pull/2520))

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.7.0...ax-memory-set-v0.8.0) - 2026-09-09

### Added

- *(starry-mm)* redesign VMA lifecycle and transactional updates ([#2261](https://github.com/rcore-os/tgoskits/pull/2261))

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.6.14...ax-memory-set-v0.7.0) - 2026-08-20

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))

## [0.6.14](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.6.13...ax-memory-set-v0.6.14) - 2026-08-09

### Other

- updated the following local packages: axtest, ax-errno, ax-memory-addr

## [0.6.13](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.6.12...ax-memory-set-v0.6.13) - 2026-08-03

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.6.12](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.6.11...ax-memory-set-v0.6.12) - 2026-07-07

### Fixed

- *(starry)* tighten LTP-derived syscall compatibility guards ([#1488](https://github.com/rcore-os/tgoskits/pull/1488))

## [0.6.11](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.6.10...ax-memory-set-v0.6.11) - 2026-07-02

### Other

- updated the following local packages: ax-errno

## [0.6.10](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.6.9...ax-memory-set-v0.6.10) - 2026-06-03

### Other

- *(ci)* bump Rust toolchain to nightly-2026-05-28 and fix clippy ([#1027](https://github.com/rcore-os/tgoskits/pull/1027))
- Refactor code structure for improved readability and maintainability ([#982](https://github.com/rcore-os/tgoskits/pull/982))

## [0.6.9](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.6.8...ax-memory-set-v0.6.9) - 2026-05-22

### Other

- updated the following local packages: ax-errno

## [0.6.8](https://github.com/rcore-os/tgoskits/compare/ax-memory-set-v0.6.7...ax-memory-set-v0.6.8) - 2026-05-19

### Other

- updated the following local packages: ax-errno
