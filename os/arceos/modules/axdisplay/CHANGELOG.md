# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.7.0...ax-display-v0.8.0) - 2026-12-26

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(gpu)* move all control-queue waits out of the device lock ([#2557](https://github.com/rcore-os/tgoskits/pull/2557))
- *(gpu)* add portable GPU and display driver stack ([#2506](https://github.com/rcore-os/tgoskits/pull/2506))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.11...ax-display-v0.7.0) - 2026-09-22

### Added

- *(virtio-gpu)* integrate virgl DRM on current dev ([#2483](https://github.com/rcore-os/tgoskits/pull/2483))

## [0.6.11](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.10...ax-display-v0.6.11) - 2026-09-11

### Other

- *(ax-task)* unify thread lifecycle and PREEMPT_RT lock semantics ([#2357](https://github.com/rcore-os/tgoskits/pull/2357))

## [0.6.10](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.9...ax-display-v0.6.10) - 2026-09-09

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))

## [0.6.9](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.8...ax-display-v0.6.9) - 2026-08-20

### Other

- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.6.8](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.7...ax-display-v0.6.8) - 2026-08-09

### Other

- updated the following local packages: irq-framework, ax-lazyinit, rdif-display, ax-sync

## [0.6.7](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.6...ax-display-v0.6.7) - 2026-08-03

### Other

- updated the following local packages: ax-lazyinit, irq-framework, rdif-display, ax-sync

## [0.6.6](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.5...ax-display-v0.6.6) - 2026-07-23

### Other

- updated the following local packages: ax-sync

## [0.6.5](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.4...ax-display-v0.6.5) - 2026-07-10

### Other

- updated the following local packages: ax-sync

## [0.6.4](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.3...ax-display-v0.6.4) - 2026-07-08

### Other

- updated the following local packages: ax-sync

## [0.6.3](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.2...ax-display-v0.6.3) - 2026-07-08

### Other

- updated the following local packages: ax-sync

## [0.6.2](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.1...ax-display-v0.6.2) - 2026-07-08

### Other

- updated the following local packages: ax-sync

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.6.0...ax-display-v0.6.1) - 2026-07-07

### Other

- updated the following local packages: ax-sync

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.21...ax-display-v0.6.0) - 2026-07-02

### Other

- *(ax-runtime)* resolve device IRQ bindings to IrqId

## [0.5.21](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.20...ax-display-v0.5.21) - 2026-06-27

### Other

- updated the following local packages: ax-sync

## [0.5.20](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.19...ax-display-v0.5.20) - 2026-06-23

### Other

- updated the following local packages: ax-sync

## [0.5.19](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.18...ax-display-v0.5.19) - 2026-06-22

### Added

- *(starry)* add Wayland app case ([#1160](https://github.com/rcore-os/tgoskits/pull/1160))

## [0.5.18](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.17...ax-display-v0.5.18) - 2026-06-12

### Other

- updated the following local packages: rdif-display, ax-sync

## [0.5.17](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.16...ax-display-v0.5.17) - 2026-06-11

### Other

- updated the following local packages: ax-sync

## [0.5.16](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.15...ax-display-v0.5.16) - 2026-06-09

### Other

- updated the following local packages: ax-sync, rdif-display

## [0.5.15](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.14...ax-display-v0.5.15) - 2026-06-03

### Other

- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.5.14](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.13...ax-display-v0.5.14) - 2026-05-22

### Other

- updated the following local packages: ax-driver, ax-sync

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.12...ax-display-v0.5.13) - 2026-05-19

### Other

- updated the following local packages: ax-driver, ax-sync

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/ax-display-v0.5.11...ax-display-v0.5.12) - 2026-05-15

### Other

- updated the following local packages: ax-sync, ax-driver
