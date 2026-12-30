# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/rcore-os/tgoskits/releases/tag/rdif-cpufreq-v0.1.0) - 2026-12-30

### Added

- *(axvisor)* enforce explicit native CPU DVFS ownership and root mount mode ([#3428](https://github.com/rcore-os/tgoskits/pull/3428))
- *(axvisor)* add RK3588 guest cpufreq perf30 profile ([#2619](https://github.com/rcore-os/tgoskits/pull/2619))
- *(cpufreq)* share RK3588 DVFS across three systems ([#2508](https://github.com/rcore-os/tgoskits/pull/2508))

### Other

- *(ax-sync)* bind portable lock families independently of the runtime ([#3609](https://github.com/rcore-os/tgoskits/pull/3609))
- *(starryos)* migrate remaining syscall cases to LTP ([#3537](https://github.com/rcore-os/tgoskits/pull/3537))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
