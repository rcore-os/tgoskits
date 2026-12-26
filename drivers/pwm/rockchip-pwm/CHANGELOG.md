# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/rockchip-pwm-v0.2.0...rockchip-pwm-v0.2.1) - 2026-12-26

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))

## [0.2.0] - 2026-09-18

### Breaking

- Reworked construction and configuration around the complete `rdif-pwm` state interface.
- Removed the fixed-clock `RK_PWM_CLOCK_HZ` and standalone `init` API; callers now provide the
  mapped register window and actual clock rate through the driver adapter.

## [0.1.3](https://github.com/rcore-os/tgoskits/compare/rockchip-pwm-v0.1.2...rockchip-pwm-v0.1.3) - 2026-08-20

### Other

- updated the following local packages: rdif-base

## [0.1.2](https://github.com/rcore-os/tgoskits/compare/rockchip-pwm-v0.1.1...rockchip-pwm-v0.1.2) - 2026-08-09

### Other

- updated the following local packages: rdif-base, rdif-pwm

## [0.1.1](https://github.com/rcore-os/tgoskits/compare/rockchip-pwm-v0.1.0...rockchip-pwm-v0.1.1) - 2026-08-03

### Other

- updated the following local packages: rdif-base, rdif-pwm
