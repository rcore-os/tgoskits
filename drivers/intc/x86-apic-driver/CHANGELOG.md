# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.1](https://github.com/rcore-os/tgoskits/compare/x86-apic-driver-v0.2.0...x86-apic-driver-v0.2.1) - 2026-12-26

### Fixed

- *(x86-apic-driver)* serialize xAPIC ICR sends ([#2607](https://github.com/rcore-os/tgoskits/pull/2607))
- *(x86-apic-driver)* wait for idle before xAPIC IPI writes ([#2606](https://github.com/rcore-os/tgoskits/pull/2606))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(x86-apic-driver)* send IPIs without rebuilding the APIC handle. ([#2432](https://github.com/rcore-os/tgoskits/pull/2432))

## [0.2.0](https://github.com/rcore-os/tgoskits/compare/x86-apic-driver-v0.1.0...x86-apic-driver-v0.2.0) - 2026-09-09

### Other

- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
