# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.42](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.41...ax-libc-v0.5.42) - 2026-12-30

### Other

- *(repo)* let platforms assemble kernel and application libraries ([#3633](https://github.com/rcore-os/tgoskits/pull/3633))

## [0.5.41](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.40...ax-libc-v0.5.41) - 2026-09-22

### Other

- updated the following local packages: ax-runtime, ax-hal, ax-posix-api

## [0.5.40](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.39...ax-libc-v0.5.40) - 2026-09-21

### Other

- updated the following local packages: ax-driver, ax-hal, ax-runtime, ax-posix-api

## [0.5.39](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.38...ax-libc-v0.5.39) - 2026-09-18

### Other

- updated the following local packages: ax-driver, ax-runtime, ax-posix-api, ax-hal

## [0.5.38](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.37...ax-libc-v0.5.38) - 2026-09-13

### Other

- updated the following local packages: ax-driver, ax-hal, ax-runtime, ax-posix-api

## [0.5.37](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.36...ax-libc-v0.5.37) - 2026-09-12

### Other

- updated the following local packages: ax-runtime, ax-posix-api

## [0.5.36](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.35...ax-libc-v0.5.36) - 2026-09-11

### Other

- updated the following local packages: ax-driver, ax-hal, ax-runtime, ax-posix-api

## [0.5.35](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.34...ax-libc-v0.5.35) - 2026-09-09

### Fixed

- *(arceos)* exercise real std and repair queued task affinity ([#2332](https://github.com/rcore-os/tgoskits/pull/2332))

## [0.5.34](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.33...ax-libc-v0.5.34) - 2026-09-09

### Other

- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.5.33](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.32...ax-libc-v0.5.33) - 2026-08-27

### Other

- *(runtime)* make IRQ and multitasking mandatory ([#2188](https://github.com/rcore-os/tgoskits/pull/2188))

## [0.5.32](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.31...ax-libc-v0.5.32) - 2026-08-20

### Other

- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.5.31](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.30...ax-libc-v0.5.31) - 2026-08-09

### Added

- *(posix)* implement eventfd and bridge epoll for std async ([#1887](https://github.com/rcore-os/tgoskits/pull/1887))

### Fixed

- *(axvisor)* correct shell filesystem command handling ([#1616](https://github.com/rcore-os/tgoskits/pull/1616))

## [0.5.30](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.29...ax-libc-v0.5.30) - 2026-08-03

### Other

- update Cargo.toml dependencies

## [0.5.29](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.28...ax-libc-v0.5.29) - 2026-07-23

### Other

- *(axbuild)* 将构建与启动能力收敛到显式配置 ([#1620](https://github.com/rcore-os/tgoskits/pull/1620))

## [0.5.28](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.27...ax-libc-v0.5.28) - 2026-07-10

### Other

- updated the following local packages: ax-driver, ax-hal, ax-runtime, ax-posix-api

## [0.5.27](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.26...ax-libc-v0.5.27) - 2026-07-08

### Other

- updated the following local packages: ax-hal, ax-runtime, ax-driver, ax-posix-api

## [0.5.26](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.25...ax-libc-v0.5.26) - 2026-07-08

### Other

- updated the following local packages: ax-driver, ax-hal, ax-runtime, ax-posix-api

## [0.5.25](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.24...ax-libc-v0.5.25) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, ax-driver, ax-hal, ax-runtime, ax-posix-api

## [0.5.24](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.23...ax-libc-v0.5.24) - 2026-07-07

### Other

- Remove `ax-feat` crate and redistribute features across runtime, API, and user library layers ([#1513](https://github.com/rcore-os/tgoskits/pull/1513))
- *(platforms)* move someboot and somehal-macros and add documents ([#1485](https://github.com/rcore-os/tgoskits/pull/1485))
- remove static platform and axconfig generation, make dynamic platform the only path ([#1478](https://github.com/rcore-os/tgoskits/pull/1478))

## [0.5.23](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.22...ax-libc-v0.5.23) - 2026-07-02

### Other

- updated the following local packages: ax-errno, ax-driver, ax-hal, ax-feat, ax-posix-api, ax-io

## [0.5.22](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.21...ax-libc-v0.5.22) - 2026-06-27

### Other

- updated the following local packages: ax-driver, ax-hal, ax-feat, ax-posix-api

## [0.5.21](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.20...ax-libc-v0.5.21) - 2026-06-23

### Other

- updated the following local packages: ax-hal, ax-posix-api, ax-driver, ax-feat

## [0.5.20](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.19...ax-libc-v0.5.20) - 2026-06-22

### Added

- *(axruntime)* add compiler-backed stack protector support ([#1239](https://github.com/rcore-os/tgoskits/pull/1239))

## [0.5.19](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.18...ax-libc-v0.5.19) - 2026-06-12

### Other

- updated the following local packages: ax-driver, ax-hal, ax-feat, ax-posix-api

## [0.5.18](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.17...ax-libc-v0.5.18) - 2026-06-11

### Other

- updated the following local packages: ax-driver, ax-hal, ax-posix-api, ax-feat

## [0.5.17](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.16...ax-libc-v0.5.17) - 2026-06-09

### Added

- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))
- *(ax-posix-api)* improve ArceOS epoll semantics ([#1034](https://github.com/rcore-os/tgoskits/pull/1034))

## [0.5.16](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.15...ax-libc-v0.5.16) - 2026-06-03

### Other

- *(platform)* remove static aarch64 platforms ([#1074](https://github.com/rcore-os/tgoskits/pull/1074))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.5.15](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.14...ax-libc-v0.5.15) - 2026-05-22

### Other

- updated the following local packages: ax-errno, ax-feat, ax-io, ax-posix-api

## [0.5.14](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.13...ax-libc-v0.5.14) - 2026-05-19

### Other

- updated the following local packages: ax-errno, ax-io, ax-feat, ax-posix-api

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/ax-libc-v0.5.12...ax-libc-v0.5.13) - 2026-05-15

### Other

- updated the following local packages: ax-io, ax-feat, ax-posix-api
