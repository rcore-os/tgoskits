# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.11](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.10...rockchip-pm-v0.4.11) - 2026-12-30

### Other

- *(repo)* let platforms assemble kernel and application libraries ([#3633](https://github.com/rcore-os/tgoskits/pull/3633))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.4.10](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.9...rockchip-pm-v0.4.10) - 2026-09-09

### Fixed

- *(repo)* remove redundant Cargo manifest declarations ([#2297](https://github.com/rcore-os/tgoskits/pull/2297))

## [0.4.9](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.8...rockchip-pm-v0.4.9) - 2026-08-20

### Other

- updated the following local packages: rdif-base

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.7...rockchip-pm-v0.4.8) - 2026-08-09

### Other

- updated the following local packages: rdif-base

## [0.4.7](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.6...rockchip-pm-v0.4.7) - 2026-08-03

### Added

- *(rockchip)* add RK3576 ROCK 4D support ([#1704](https://github.com/rcore-os/tgoskits/pull/1704))

## [0.4.6](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.5...rockchip-pm-v0.4.6) - 2026-07-07

### Added

- *(rdrive)* add FDT power-domain probing ([#1515](https://github.com/rcore-os/tgoskits/pull/1515))

## [0.4.5](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.4...rockchip-pm-v0.4.5) - 2026-06-12

### Other

- updated the following local packages: rdif-base

## [0.4.4](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.3...rockchip-pm-v0.4.4) - 2026-06-09

### Other

- updated the following local packages: rdif-base

## [0.4.3](https://github.com/rcore-os/tgoskits/compare/rockchip-pm-v0.4.2...rockchip-pm-v0.4.3) - 2026-05-15

### Added

- *(drivers)* migrate Sparreal driver crates ([#540](https://github.com/rcore-os/tgoskits/pull/540))

### Other

- 添加 sparreal-os 组件的 GitHub 仓库链接
- *(rockchip-soc)* inherit workspace metadata

## [0.4.0] - 2025-01-28

### Added
- Initial public release
- Support for RK3588 power domain management
- Power domain control API (`power_domain_on`, `power_domain_off`)
- Device tree compatible string based initialization
- Power domain name lookup functionality (`get_power_dowain_by_name`)
- Comprehensive documentation and examples
- Integration tests for NPU power domains
- CI/CD workflows for testing, documentation deployment, and releases

### Supported Hardware
- **RK3588**: Full support with 31 power domains
  - GPU, NPU, VCODEC, Video I/O, Image processing, Bus controllers, etc.
- **RK3568**: Placeholder (not implemented)

### Power Domains (RK3588)
- Compute: GPU, NPU, NPUTOP, NPU1, NPU2
- Video: VCODEC, VENC0, VENC1, RKVDEC0, RKVDEC1, AV1, VDPU
- Image: VI, ISP1, RGA30, RGA31
- Display: VOP, VO0, VO1
- Bus: PHP, GMAC, PCIE, SDIO, USB, SDMMC
- Audio: AUDIO
- Storage: NVM, NVM0, FEC

### Dependencies
- rdif-base (0.7): Driver framework
- tock-registers (0.10): Register access
- mbarrier (0.1): Memory barriers
- dma-api (0.5): DMA support
- log (0.4): Logging

### Development
- bare-test (0.7): Testing framework
- bare-test-macros (0.2): Test macros

[Unreleased]: https://github.com/drivercraft/rockchip-pm/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/drivercraft/rockchip-pm/releases/tag/v0.4.0
