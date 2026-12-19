# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/rcore-os/tgoskits/releases/tag/ax-drm-v0.1.0) - 2026-12-19

### Added

- *(someboot)* support RISC-V UEFI handoff from axloader ([#3083](https://github.com/rcore-os/tgoskits/pull/3083))
- *(drm)* integrate shared DRM core with RDIF and StarryOS ([#2649](https://github.com/rcore-os/tgoskits/pull/2649))

### Fixed

- *(ax-drm)* compare effective scanout after power-off ([#3149](https://github.com/rcore-os/tgoskits/pull/3149))
- *(ax-drm)* preserve primary intent across atomic checks ([#3147](https://github.com/rcore-os/tgoskits/pull/3147))
- *(ax-drm)* preserve framebuffer scanout format views ([#2938](https://github.com/rcore-os/tgoskits/pull/2938))
- *(axdrm)* pump RDIF completion fences from a background thread ([#2769](https://github.com/rcore-os/tgoskits/pull/2769))
- *(axdrm)* round venus blob wire size up to BAR slot granularity ([#2767](https://github.com/rcore-os/tgoskits/pull/2767))
