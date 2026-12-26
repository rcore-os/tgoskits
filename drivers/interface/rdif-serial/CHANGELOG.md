# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.10.2](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.10.1...rdif-serial-v0.10.2) - 2026-12-26

### Added

- *(starry)* support interrupt-driven serial on Banana Pi K3 ([#3316](https://github.com/rcore-os/tgoskits/pull/3316))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.10.1](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.10.0...rdif-serial-v0.10.1) - 2026-09-09

### Other

- *(repo)* remove nonfunctional test scaffolding ([#2303](https://github.com/rcore-os/tgoskits/pull/2303))

## [0.10.0](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.9.3...rdif-serial-v0.10.0) - 2026-08-20

### Fixed

- *(console)* unify sleepable runtime console arbitration ([#2113](https://github.com/rcore-os/tgoskits/pull/2113))
- *(tty)* handle input flush and wakeups ([#1922](https://github.com/rcore-os/tgoskits/pull/1922))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(serial)* establish bounded owner-affine UART runtime ([#2076](https://github.com/rcore-os/tgoskits/pull/2076))

## [0.9.3](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.9.2...rdif-serial-v0.9.3) - 2026-08-09

### Other

- updated the following local packages: axtest

## [0.9.2](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.9.1...rdif-serial-v0.9.2) - 2026-08-03

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.9.1](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.9.0...rdif-serial-v0.9.1) - 2026-07-23

### Other

- *(ax-runtime)* centralize UART scheduling ([#1675](https://github.com/rcore-os/tgoskits/pull/1675))

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.8.2...rdif-serial-v0.9.0) - 2026-06-27

### Other

- *(serial)* align IRQ model with dev ([#1265](https://github.com/rcore-os/tgoskits/pull/1265))

## [0.8.2](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.8.1...rdif-serial-v0.8.2) - 2026-06-23

### Other

- *(repo)* add focused unit tests for panic and serial helpers ([#1304](https://github.com/rcore-os/tgoskits/pull/1304))

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.8.0...rdif-serial-v0.8.1) - 2026-06-12

### Other

- updated the following local packages: rdif-base

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.7.3...rdif-serial-v0.8.0) - 2026-06-11

### Fixed

- fix typos in code and comments across the codebase ([#1206](https://github.com/rcore-os/tgoskits/pull/1206))

## [0.7.3](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.7.2...rdif-serial-v0.7.3) - 2026-06-09

### Other

- updated the following local packages: rdif-base

## [0.7.2](https://github.com/rcore-os/tgoskits/compare/rdif-serial-v0.7.1...rdif-serial-v0.7.2) - 2026-06-03

### Added

- *(some-serial)* add Rockchip FIQ debugger UART ([#980](https://github.com/rcore-os/tgoskits/pull/980))

### Fixed

- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))

### Other

- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.5.3](https://github.com/drivercraft/rdrive/compare/rdif-serial-v0.5.2...rdif-serial-v0.5.3) - 2025-10-16

### Fixed

- 修改 Register trait 中 read_byte 方法的可变性，优化 Serial 结构体的内存管理

### Other

- 更新 TransferError 枚举，移除 RegisterTransferError，简化错误处理逻辑

## [0.5.2](https://github.com/drivercraft/rdrive/compare/rdif-serial-v0.5.1...rdif-serial-v0.5.2) - 2025-10-16

### Other

- Merge branch 'main' of github.com:drivercraft/rdrive
- 优化代码格式和结构，调整导入顺序，简化内存管理逻辑

## [0.5.1](https://github.com/drivercraft/rdrive/compare/rdif-serial-v0.5.0...rdif-serial-v0.5.1) - 2025-10-16

### Other

- *(rdrive)* release v0.18.11 ([#26](https://github.com/drivercraft/rdrive/pull/26))

## [0.4.2](https://github.com/drivercraft/rdrive/compare/rdif-serial-v0.4.1...rdif-serial-v0.4.2) - 2025-09-25

### Other

- enum

## [0.4.1](https://github.com/drivercraft/rdrive/compare/rdif-serial-v0.4.0...rdif-serial-v0.4.1) - 2025-09-23

### Fixed

- fix test
