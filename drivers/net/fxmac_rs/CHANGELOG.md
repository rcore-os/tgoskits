# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/fxmac_rs-v0.7.0...fxmac_rs-v0.7.1) - 2026-12-30

### Other

- *(repo)* let platforms assemble kernel and application libraries ([#3633](https://github.com/rcore-os/tgoskits/pull/3633))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/fxmac_rs-v0.6.2...fxmac_rs-v0.7.0) - 2026-09-09

### Fixed

- *(repo)* remove redundant Cargo manifest declarations ([#2297](https://github.com/rcore-os/tgoskits/pull/2297))

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(ci)* update Rust nightly to 2026-09-04 ([#2273](https://github.com/rcore-os/tgoskits/pull/2273))

## [0.6.2](https://github.com/rcore-os/tgoskits/compare/fxmac_rs-v0.6.1...fxmac_rs-v0.6.2) - 2026-08-20

### Fixed

- *(fxmac)* reject oversized receive descriptors ([#2038](https://github.com/rcore-os/tgoskits/pull/2038))

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/fxmac_rs-v0.6.0...fxmac_rs-v0.6.1) - 2026-08-09

### Other

- updated the following local packages: ax-crate-interface

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/fxmac_rs-v0.5.1...fxmac_rs-v0.6.0) - 2026-07-02

### Fixed

- *(irq)* close domain runtime review gaps

### Other

- *(net)* split IRQ handlers from NIC queues ([#1435](https://github.com/rcore-os/tgoskits/pull/1435))

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/fxmac_rs-v0.5.0...fxmac_rs-v0.5.1) - 2026-05-19

### Other

- Update ARM PL031 RTC and PL011 UART drivers with documentation updates ([#739](https://github.com/rcore-os/tgoskits/pull/739))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/fxmac_rs-v0.4.8...fxmac_rs-v0.5.0) - 2026-05-15

### Other

- *(repo)* remove tgmath example and refresh docs/deps
- *(fxmac-rs)* inherit workspace metadata and unsafe statics
- *(repo)* split non-USB clippy cleanups ([#372](https://github.com/rcore-os/tgoskits/pull/372))
