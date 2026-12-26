# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0](https://github.com/rcore-os/tgoskits/compare/ax-cgroup-v0.3.0...ax-cgroup-v0.4.0) - 2026-12-26

### Added

- *(starry-kernel)* align filesystem, network and input semantics with Linux ([#3166](https://github.com/rcore-os/tgoskits/pull/3166))
- Refactor cgroup migration authorization and enhance signal handling
- *(cgroup)* enhance process migration with authorization and permissions handling
- *(cgroup)* enhance process migration with delegation root support

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))

## [0.3.0](https://github.com/rcore-os/tgoskits/compare/ax-cgroup-v0.2.1...ax-cgroup-v0.3.0) - 2026-09-09

### Other

- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/ax-cgroup-v0.2.0...ax-cgroup-v0.2.1) - 2026-08-25

### Added

- *(ax-cgroup)* expose pids.peak ([#2091](https://github.com/rcore-os/tgoskits/pull/2091))

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/ax-cgroup-v0.1.2...ax-cgroup-v0.2.0) - 2026-08-20

### Added

- *(ax-cgroup)* enforce cgroup v2 pids limits ([#2014](https://github.com/rcore-os/tgoskits/pull/2014))

### Fixed

- *(starry-kernel)* unify PID namespace identity ownership ([#2023](https://github.com/rcore-os/tgoskits/pull/2023))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.1.2](https://github.com/rcore-os/tgoskits/compare/ax-cgroup-v0.1.1...ax-cgroup-v0.1.2) - 2026-08-09

### Other

- updated the following local packages: ax-kspin, ax-kspin, ax-lazyinit

## [0.1.1](https://github.com/rcore-os/tgoskits/compare/ax-cgroup-v0.1.0...ax-cgroup-v0.1.1) - 2026-08-03

### Other

- updated the following local packages: ax-kspin, ax-kspin, ax-lazyinit
