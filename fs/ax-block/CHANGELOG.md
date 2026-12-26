# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/rcore-os/tgoskits/releases/tag/ax-block-v0.1.0) - 2026-12-26

### Added

- *(starry-kernel)* align filesystem, network and input semantics with Linux ([#3166](https://github.com/rcore-os/tgoskits/pull/3166))
- *(ax-fs-ng)* support boot-time root growth with exclusive block access ([#2706](https://github.com/rcore-os/tgoskits/pull/2706))

### Fixed

- *(ax-block)* reserve a single I/O range for contiguous writeback ([#3522](https://github.com/rcore-os/tgoskits/pull/3522))
- *(ax-block)* retain DMA owners until NVMe and queues stop ([#3370](https://github.com/rcore-os/tgoskits/pull/3370))

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- *(fs)* remove sfdisk from partition growth tests ([#3489](https://github.com/rcore-os/tgoskits/pull/3489))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(axvisor)* isolate real-time vCPU and interrupt execution ([#3285](https://github.com/rcore-os/tgoskits/pull/3285))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(ax-block)* assert stop progress independently of join ownership ([#2856](https://github.com/rcore-os/tgoskits/pull/2856))
- *(toolchain)* bump Rust nightly to nightly-2026-11-13 ([#2807](https://github.com/rcore-os/tgoskits/pull/2807))
