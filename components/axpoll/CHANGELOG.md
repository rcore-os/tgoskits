# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.7.0...axpoll-v0.7.1) - 2026-12-26

### Other

- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(starry-kernel)* keep an epoll interest registered while its lease is armed. ([#2433](https://github.com/rcore-os/tgoskits/pull/2433))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.6.0...axpoll-v0.7.0) - 2026-09-09

### Fixed

- *(release)* restore release-plz dependency updates ([#2329](https://github.com/rcore-os/tgoskits/pull/2329))

### Other

- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

### Changed

- Split the pure readiness contracts from the common queue implementation in
  `axpoll-set`, with owned registration leases and typed shared/exclusive modes.
- Restrict registration and waiter selection to task or deferred context; hard
  IRQ delivery remains an OS/runtime capability.

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.5.4...axpoll-v0.6.0) - 2026-08-20

### Fixed

- *(starry-kernel)* align event notification semantics with Linux ([#1925](https://github.com/rcore-os/tgoskits/pull/1925))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.5.4](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.5.3...axpoll-v0.5.4) - 2026-08-09

### Other

- updated the following local packages: axtest, ax-kspin, ax-kspin

## [0.5.3](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.5.2...axpoll-v0.5.3) - 2026-08-03

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.5.2](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.5.1...axpoll-v0.5.2) - 2026-07-23

### Other

- update Cargo.toml dependencies

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.5.0...axpoll-v0.5.1) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, ax-kspin

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.4.3...axpoll-v0.5.0) - 2026-07-07

### Other

- Remove `ax-feat` crate and redistribute features across runtime, API, and user library layers ([#1513](https://github.com/rcore-os/tgoskits/pull/1513))
- *(repo)* remove vendored spin crate ([#1421](https://github.com/rcore-os/tgoskits/pull/1421))

## [0.4.3](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.4.2...axpoll-v0.4.3) - 2026-07-02

### Other

- updated the following local packages: ax-kspin, ax-kspin

## [0.4.2](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.4.1...axpoll-v0.4.2) - 2026-06-27

### Fixed

- *(locking)* remove spin mutex usage from kernel paths ([#1380](https://github.com/rcore-os/tgoskits/pull/1380))

## [0.4.1](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.4.0...axpoll-v0.4.1) - 2026-06-23

### Other

- updated the following local packages: ax-kspin, ax-kspin

## [0.4.0](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.3.11...axpoll-v0.4.0) - 2026-06-22

### Added

- *(starry)* add Wayland app case ([#1160](https://github.com/rcore-os/tgoskits/pull/1160))
- *(poll)* add irq-safe deferred notifications ([#1278](https://github.com/rcore-os/tgoskits/pull/1278))

## [0.3.11](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.3.10...axpoll-v0.3.11) - 2026-06-09

### Added

- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))

## [0.3.10](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.3.9...axpoll-v0.3.10) - 2026-06-03

### Other

- *(deps)* update spin 0.10→0.12, ostool 0.19→0.21 ([#978](https://github.com/rcore-os/tgoskits/pull/978))

## [0.3.9](https://github.com/rcore-os/tgoskits/compare/axpoll-v0.3.8...axpoll-v0.3.9) - 2026-05-15

### Added

- *(runtime)* extend IRQ, RTC, and tty event support ([#287](https://github.com/rcore-os/tgoskits/pull/287))

### Other

- *(axpoll)* inherit workspace metadata
