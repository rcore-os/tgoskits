# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.2](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.6.1...ax-log-v0.6.2) - 2026-12-26

### Other

- update Cargo.toml dependencies

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.6.0...ax-log-v0.6.1) - 2026-09-09

### Fixed

- *(axvisor)* preserve structured console output ([#2204](https://github.com/rcore-os/tgoskits/pull/2204))

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.20...ax-log-v0.6.0) - 2026-08-20

### Fixed

- *(axbuild)* lint host-test targets with clippy ([#2022](https://github.com/rcore-os/tgoskits/pull/2022))

### Other

- *(serial)* establish bounded owner-affine UART runtime ([#2076](https://github.com/rcore-os/tgoskits/pull/2076))
- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.5.20](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.19...ax-log-v0.5.20) - 2026-08-09

### Other

- updated the following local packages: ax-crate-interface, ax-kspin

## [0.5.19](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.18...ax-log-v0.5.19) - 2026-08-03

### Other

- updated the following local packages: ax-kspin

## [0.5.18](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.17...ax-log-v0.5.18) - 2026-07-08

### Other

- updated the following local packages: ax-kspin

## [0.5.17](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.16...ax-log-v0.5.17) - 2026-07-07

### Other

- updated the following local packages: ax-kspin

## [0.5.16](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.15...ax-log-v0.5.16) - 2026-07-02

### Other

- updated the following local packages: ax-kspin

## [0.5.15](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.14...ax-log-v0.5.15) - 2026-06-23

### Other

- updated the following local packages: axpanic, ax-kspin

## [0.5.14](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.13...ax-log-v0.5.14) - 2026-06-09

### Fixed

- *(lockdep)* resolve Starry lock ordering and log print issues ([#1103](https://github.com/rcore-os/tgoskits/pull/1103))

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.12...ax-log-v0.5.13) - 2026-06-03

### Other

- updated the following local packages: ax-kspin

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/ax-log-v0.5.11...ax-log-v0.5.12) - 2026-05-15

### Added

- *(ax-runtime)* add panic recursion guards ([#420](https://github.com/rcore-os/tgoskits/pull/420))

### Other

- *(arceos-modules)* inherit workspace metadata
