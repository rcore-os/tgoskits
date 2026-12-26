# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.6.0...ax-sync-v0.7.0) - 2026-12-26

### Fixed

- *(sync)* preserve lock classes through default constructors ([#3523](https://github.com/rcore-os/tgoskits/pull/3523))

### Other

- *(sync)* unify native kernel locks and isolate lock_api adapters ([#3572](https://github.com/rcore-os/tgoskits/pull/3572))
- *(axfs-ng-vfs)* isolate mount state and filesystem capabilities ([#2914](https://github.com/rcore-os/tgoskits/pull/2914))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.32...ax-sync-v0.6.0) - 2026-09-09

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.5.32](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.31...ax-sync-v0.5.32) - 2026-08-20

### Fixed

- *(axtask)* preserve scheduler-frame ownership across switches ([#2101](https://github.com/rcore-os/tgoskits/pull/2101))
- *(ax-net)* avoid sleeping mutex under datagram spin lock ([#1963](https://github.com/rcore-os/tgoskits/pull/1963))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.5.31](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.30...ax-sync-v0.5.31) - 2026-08-09

### Other

- updated the following local packages: ax-task, ax-task, ax-lockdep, ax-kspin

## [0.5.30](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.29...ax-sync-v0.5.30) - 2026-08-03

### Other

- updated the following local packages: ax-kspin, ax-task, ax-task, ax-lockdep

## [0.5.29](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.28...ax-sync-v0.5.29) - 2026-07-23

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.28](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.27...ax-sync-v0.5.28) - 2026-07-10

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.27](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.26...ax-sync-v0.5.27) - 2026-07-08

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.26](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.25...ax-sync-v0.5.26) - 2026-07-08

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.25](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.24...ax-sync-v0.5.25) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, ax-task, ax-task

## [0.5.24](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.23...ax-sync-v0.5.24) - 2026-07-07

### Other

- Dev might sleep enhance ([#1480](https://github.com/rcore-os/tgoskits/pull/1480))

## [0.5.23](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.22...ax-sync-v0.5.23) - 2026-07-02

### Other

- updated the following local packages: ax-kspin, ax-task, ax-task

## [0.5.22](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.21...ax-sync-v0.5.22) - 2026-06-27

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.21](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.20...ax-sync-v0.5.21) - 2026-06-23

### Other

- updated the following local packages: ax-lockdep, ax-kspin, ax-task, ax-task

## [0.5.20](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.19...ax-sync-v0.5.20) - 2026-06-22

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.19](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.18...ax-sync-v0.5.19) - 2026-06-12

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.18](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.17...ax-sync-v0.5.18) - 2026-06-11

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.17](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.16...ax-sync-v0.5.17) - 2026-06-09

### Added

- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))

## [0.5.16](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.15...ax-sync-v0.5.16) - 2026-06-03

### Added

- *(mm)* add page reclaim for file-backed memory pressure (rebased) ([#1007](https://github.com/rcore-os/tgoskits/pull/1007))

### Fixed

- *(axsync)* release raw mutex before waking waiter ([#879](https://github.com/rcore-os/tgoskits/pull/879))

## [0.5.15](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.14...ax-sync-v0.5.15) - 2026-05-22

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.14](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.13...ax-sync-v0.5.14) - 2026-05-19

### Other

- updated the following local packages: ax-task, ax-task

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.12...ax-sync-v0.5.13) - 2026-05-15

### Added

- *(lockdep)* extend lockdep with task-held tracking and qemu regression coverage ([#415](https://github.com/rcore-os/tgoskits/pull/415))

### Fixed

- *(arceos)* adjust dynamic platform and network integration

### Other

- *(arceos-modules)* inherit workspace metadata

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/ax-sync-v0.5.11...ax-sync-v0.5.12) - 2026-04-27

### Added

- *(ax-sync)* add mutex lockdep and fix Starry atomic-context violations ([#271](https://github.com/rcore-os/tgoskits/pull/271))
