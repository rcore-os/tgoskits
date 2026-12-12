# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.5.1...axhvc-v0.6.0) - 2026-12-12

### Added

- *(axvisor)* add ivshmem PCI shared-memory communication ([#2239](https://github.com/rcore-os/tgoskits/pull/2239))

### Other

- *(virtualization)* remove obsolete axci integration ([#2542](https://github.com/rcore-os/tgoskits/pull/2542))

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.5.0...axhvc-v0.5.1) - 2026-09-09

### Added

- feat(StarryOS)：Enhance axivc IVC char devices and improve ioctl handling ([#2214](https://github.com/rcore-os/tgoskits/pull/2214))

### Fixed

- *(repo)* remove redundant Cargo manifest declarations ([#2297](https://github.com/rcore-os/tgoskits/pull/2297))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.13...axhvc-v0.5.0) - 2026-08-20

### Added

- *(axvisor)* Implement inter-VM communication (IVC) demo and protocol enhancements ([#1834](https://github.com/rcore-os/tgoskits/pull/1834))

## [0.4.13](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.12...axhvc-v0.4.13) - 2026-08-09

### Other

- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.4.12](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.11...axhvc-v0.4.12) - 2026-08-03

### Fixed

- *(axhvc)* handle PSCI_VERSION hypercall ([#1692](https://github.com/rcore-os/tgoskits/pull/1692))

## [0.4.11](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.10...axhvc-v0.4.11) - 2026-07-23

### Other

- *(axhvc)* introduce hypercall errors ([#1599](https://github.com/rcore-os/tgoskits/pull/1599))

## [0.4.10](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.9...axhvc-v0.4.10) - 2026-07-02

### Other

- updated the following local packages: ax-errno

## [0.4.9](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.8...axhvc-v0.4.9) - 2026-06-03

### Other

- Refactor code structure for improved readability and maintainability ([#982](https://github.com/rcore-os/tgoskits/pull/982))

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.7...axhvc-v0.4.8) - 2026-05-22

### Other

- updated the following local packages: ax-errno

## [0.4.7](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.6...axhvc-v0.4.7) - 2026-05-19

### Other

- updated the following local packages: ax-errno

## [0.4.6](https://github.com/rcore-os/tgoskits/compare/axhvc-v0.4.5...axhvc-v0.4.6) - 2026-05-15

### Other

- *(axhvc)* inherit workspace metadata

## [0.1.0] - 2026-01-24

### Added

- Initial release of axhvc crate
- Define `HyperCallCode` enum with all supported hypercall operations:
  - `HypervisorDisable` - Disable the hypervisor
  - `HyperVisorPrepareDisable` - Prepare to disable the hypervisor
  - `HyperVisorDebug` - Debug hypercall for development
  - `HIVCPublishChannel` - Publish an IVC shared memory channel
  - `HIVCSubscribChannel` - Subscribe to an IVC shared memory channel
  - `HIVCUnPublishChannel` - Unpublish an IVC shared memory channel
  - `HIVCUnSubscribChannel` - Unsubscribe from an IVC shared memory channel
- Define `HyperCallResult` type alias for hypercall return values
- Implement `Debug` trait for `HyperCallCode`
- Full documentation for all public APIs

[Unreleased]: https://github.com/arceos-hypervisor/axhvc/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/arceos-hypervisor/axhvc/releases/tag/v0.1.0
