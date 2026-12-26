# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.5.4...x86_vlapic-v0.6.0) - 2026-12-26

### Fixed

- *(x86_vlapic)* stop the APIC timer without yielding in the vCPU entry window ([#2819](https://github.com/rcore-os/tgoskits/pull/2819))
- *(vlapic)* adjust ISR handling and improve error interrupt delivery logic ([#2804](https://github.com/rcore-os/tgoskits/pull/2804))
- *(axvm)* preserve legacy PIC interrupt delivery ([#2518](https://github.com/rcore-os/tgoskits/pull/2518))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(toolchain)* bump Rust nightly to nightly-2026-11-13 ([#2807](https://github.com/rcore-os/tgoskits/pull/2807))
- *(axvm)* connect local and shared interrupt ownership ([#2594](https://github.com/rcore-os/tgoskits/pull/2594))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))

## [0.5.4](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.5.3...x86_vlapic-v0.5.4) - 2026-09-09

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.5.3](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.5.2...x86_vlapic-v0.5.3) - 2026-08-27

### Fixed

- *(virtualization)* port isolated interrupt controller fixes ([#2199](https://github.com/rcore-os/tgoskits/pull/2199))

### Other

- *(axvm)* unify host timer ownership ([#2190](https://github.com/rcore-os/tgoskits/pull/2190))

## [0.5.2](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.5.1...x86_vlapic-v0.5.2) - 2026-08-25

### Fixed

- *(x86)* preserve VMX MSRs and cancel dropped APIC timers ([#2133](https://github.com/rcore-os/tgoskits/pull/2133))

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.5.0...x86_vlapic-v0.5.1) - 2026-08-09

### Added

- *(axvisor)* build VMs from a resolved device graph ([#1718](https://github.com/rcore-os/tgoskits/pull/1718))

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.19...x86_vlapic-v0.5.0) - 2026-07-10

### Other

- *(x86_vcpu)* make x86 virtualization OS-neutral ([#1550](https://github.com/rcore-os/tgoskits/pull/1550))

## [0.4.19](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.18...x86_vlapic-v0.4.19) - 2026-07-08

### Other

- updated the following local packages: ax-kspin

## [0.4.18](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.17...x86_vlapic-v0.4.18) - 2026-07-07

### Other

- updated the following local packages: ax-kspin, axvm-types, axdevice_base

## [0.4.17](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.16...x86_vlapic-v0.4.17) - 2026-07-02

### Other

- *(axvm)* route host IRQs with domain metadata

## [0.4.16](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.15...x86_vlapic-v0.4.16) - 2026-06-27

### Other

- updated the following local packages: axdevice_base

## [0.4.15](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.14...x86_vlapic-v0.4.15) - 2026-06-23

### Other

- updated the following local packages: ax-kspin

## [0.4.14](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.13...x86_vlapic-v0.4.14) - 2026-06-22

### Other

- updated the following local packages: axvm-types, axdevice_base

## [0.4.13](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.12...x86_vlapic-v0.4.13) - 2026-06-09

### Added

- *(axvisor)* support dynamic x86_64 QEMU guest boot ([#1166](https://github.com/rcore-os/tgoskits/pull/1166))

### Fixed

- *(axvisor)* cache x86 emulated devices directly and harden vCPU interrupt queuing ([#1137](https://github.com/rcore-os/tgoskits/pull/1137))

### Fixed

- publish the host interface module used by `axvm`

## [0.4.11](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.10...x86_vlapic-v0.4.11) - 2026-06-03

### Added

- Enhance SVM support and improve PIT handling for Linux guests ([#1005](https://github.com/rcore-os/tgoskits/pull/1005))
- *(axvisor)* support x86_64 Linux guest boot (vmx) ([#930](https://github.com/rcore-os/tgoskits/pull/930))

### Other

- Refactor code structure for improved readability and maintainability ([#982](https://github.com/rcore-os/tgoskits/pull/982))

## [0.4.10](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.9...x86_vlapic-v0.4.10) - 2026-05-22

### Other

- updated the following local packages: ax-errno, axaddrspace, axdevice_base

## [0.4.9](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.8...x86_vlapic-v0.4.9) - 2026-05-19

### Other

- updated the following local packages: ax-errno, axaddrspace, axdevice_base

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/x86_vlapic-v0.4.7...x86_vlapic-v0.4.8) - 2026-05-15

### Other

- *(x86-vlapic)* inherit workspace metadata
