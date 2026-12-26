# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.6.0...starry-vm-v0.6.1) - 2026-12-26

### Other

- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.14...starry-vm-v0.6.0) - 2026-09-09

### Added

- *(starry-mm)* redesign VMA lifecycle and transactional updates ([#2261](https://github.com/rcore-os/tgoskits/pull/2261))

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.5.14](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.13...starry-vm-v0.5.14) - 2026-08-20

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(repo)* move starry-process, starry-signal, and starry-vm to os/StarryOS ([#1974](https://github.com/rcore-os/tgoskits/pull/1974))

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.12...starry-vm-v0.5.13) - 2026-08-09

### Other

- *(repo)* unify workspace dependencies ([#1860](https://github.com/rcore-os/tgoskits/pull/1860))

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.11...starry-vm-v0.5.12) - 2026-08-03

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.5.11](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.10...starry-vm-v0.5.11) - 2026-07-02

### Other

- updated the following local packages: ax-errno

## [0.5.10](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.9...starry-vm-v0.5.10) - 2026-06-09

### Fixed

- *(starry-net)* epoll_pwait user-buffer alignment + netlink MSG_PEEK/TRUNC/DONTWAIT (Go network servers) ([#921](https://github.com/rcore-os/tgoskits/pull/921))

## [0.5.9](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.8...starry-vm-v0.5.9) - 2026-05-22

### Other

- updated the following local packages: ax-errno

## [0.5.8](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.7...starry-vm-v0.5.8) - 2026-05-19

### Other

- updated the following local packages: ax-errno

## [0.5.7](https://github.com/rcore-os/tgoskits/compare/starry-vm-v0.5.6...starry-vm-v0.5.7) - 2026-05-15

### Other

- *(starry-vm)* inherit workspace metadata
