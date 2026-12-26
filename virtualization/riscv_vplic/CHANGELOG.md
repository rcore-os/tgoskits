# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.5.2...riscv_vplic-v0.6.0) - 2026-12-26

### Other

- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(axvm)* connect local and shared interrupt ownership ([#2594](https://github.com/rcore-os/tgoskits/pull/2594))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))
- *(virtualization)* remove obsolete axci integration ([#2542](https://github.com/rcore-os/tgoskits/pull/2542))

## [0.5.2](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.5.1...riscv_vplic-v0.5.2) - 2026-09-09

### Fixed

- *(repo)* remove redundant Cargo manifest declarations ([#2297](https://github.com/rcore-os/tgoskits/pull/2297))

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.5.0...riscv_vplic-v0.5.1) - 2026-08-27

### Fixed

- *(virtualization)* port isolated interrupt controller fixes ([#2199](https://github.com/rcore-os/tgoskits/pull/2199))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.23...riscv_vplic-v0.5.0) - 2026-08-20

### Fixed

- *(axdevice)* [**breaking**] bind device access to the issuing vCPU ([#2092](https://github.com/rcore-os/tgoskits/pull/2092))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.4.23](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.22...riscv_vplic-v0.4.23) - 2026-08-09

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.4.22](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.21...riscv_vplic-v0.4.22) - 2026-08-03

### Other

- *(axvisor)* implement unified emulated device framework ([#1722](https://github.com/rcore-os/tgoskits/pull/1722))

## [0.4.21](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.20...riscv_vplic-v0.4.21) - 2026-07-23

### Other

- *(axdevice)* replace errno contracts ([#1595](https://github.com/rcore-os/tgoskits/pull/1595))

## [0.4.20](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.19...riscv_vplic-v0.4.20) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, ax-kspin

## [0.4.19](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.18...riscv_vplic-v0.4.19) - 2026-07-07

### Other

- updated the following local packages: ax-kspin, ax-kspin, axvm-types, axdevice_base

## [0.4.18](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.17...riscv_vplic-v0.4.18) - 2026-07-02

### Other

- updated the following local packages: ax-kspin, ax-kspin, ax-errno, axvm-types, axdevice_base

## [0.4.17](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.16...riscv_vplic-v0.4.17) - 2026-06-27

### Other

- updated the following local packages: axdevice_base

## [0.4.16](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.15...riscv_vplic-v0.4.16) - 2026-06-23

### Other

- updated the following local packages: ax-kspin, ax-kspin

## [0.4.15](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.14...riscv_vplic-v0.4.15) - 2026-06-22

### Other

- *(axvm)* route RISC-V IRQs through vPLIC backend ([#1317](https://github.com/rcore-os/tgoskits/pull/1317))

## [0.4.14](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.13...riscv_vplic-v0.4.14) - 2026-06-09

### Added

- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))

### Other

- Refactor Axvisor to unify ArceOS API and improve modularity ([#1019](https://github.com/rcore-os/tgoskits/pull/1019))

## [0.4.13](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.12...riscv_vplic-v0.4.13) - 2026-06-03

### Other

- Refactor code structure for improved readability and maintainability ([#982](https://github.com/rcore-os/tgoskits/pull/982))

## [0.4.12](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.11...riscv_vplic-v0.4.12) - 2026-05-22

### Other

- updated the following local packages: ax-errno, axaddrspace, axdevice_base

## [0.4.11](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.10...riscv_vplic-v0.4.11) - 2026-05-19

### Other

- Refactor Clippy integration and enhance package handling ([#738](https://github.com/rcore-os/tgoskits/pull/738))

## [0.4.10](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.9...riscv_vplic-v0.4.10) - 2026-05-15

### Other

- updated the following local packages: axaddrspace, axdevice_base, riscv-h

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/riscv_vplic-v0.4.7...riscv_vplic-v0.4.8) - 2026-04-27

### Other

- *(axvisor)* add Linux guest support to the AxVisor riscv64 QEMU test ([#351](https://github.com/rcore-os/tgoskits/pull/351))
