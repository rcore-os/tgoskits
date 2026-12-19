# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/rcore-os/tgoskits/releases/tag/drm-kapi-v0.1.0) - 2026-12-19

### Added

- *(drm)* integrate shared DRM core with RDIF and StarryOS ([#2649](https://github.com/rcore-os/tgoskits/pull/2649))

### Fixed

- *(drm-kapi)* protect task wait state from interrupt reentry ([#2726](https://github.com/rcore-os/tgoskits/pull/2726))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(drm-kapi)* remove racy global RCU counter snapshot ([#3250](https://github.com/rcore-os/tgoskits/pull/3250))
