# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/rdif-pwm-v0.2.0...rdif-pwm-v0.2.1) - 2026-12-26

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.2.0] - 2026-09-18

### Breaking

- Extended `Interface` with `get_state` for reading the quantized hardware state.
- Added explicit mapping and clock errors to `PwmError`.
- `disable` now submits a disabled complete state with zeroed waveform values.

## [0.1.3](https://github.com/rcore-os/tgoskits/compare/rdif-pwm-v0.1.2...rdif-pwm-v0.1.3) - 2026-08-20

### Other

- updated the following local packages: rdif-base

## [0.1.2](https://github.com/rcore-os/tgoskits/compare/rdif-pwm-v0.1.1...rdif-pwm-v0.1.2) - 2026-08-09

### Other

- updated the following local packages: rdif-base

## [0.1.1](https://github.com/rcore-os/tgoskits/compare/rdif-pwm-v0.1.0...rdif-pwm-v0.1.1) - 2026-08-03

### Other

- updated the following local packages: rdif-base
