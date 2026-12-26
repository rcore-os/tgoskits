# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.10.6](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.10.5...starry-signal-v0.10.6) - 2026-12-26

### Added

- Refactor cgroup migration authorization and enhance signal handling
- *(signal)* add AArch64 signal PSTATE round-trip test and validation
- *(cgroup)* enhance cgroup management with namespace delegation and mount options
- Implement AArch64 FPSIMD state handling and add tests
- *(starry)* enable OpenRC as the default Alpine init ([#2446](https://github.com/rcore-os/tgoskits/pull/2446))

### Fixed

- *(sync)* preserve lock classes through default constructors ([#3523](https://github.com/rcore-os/tgoskits/pull/3523))
- *(starry-kernel)* grow file descriptor tables dynamically up to nr_open ([#3309](https://github.com/rcore-os/tgoskits/pull/3309))
- *(starry-kernel)* deliver POSIX timer signals to the requested thread ([#3432](https://github.com/rcore-os/tgoskits/pull/3432))
- *(starry)* preserve RV64 user return state across clone and signal return ([#3380](https://github.com/rcore-os/tgoskits/pull/3380))
- *(starry-kernel)* validate signal numbers and align error precedence ([#3125](https://github.com/rcore-os/tgoskits/pull/3125))
- *(starryos)* deliver seccomp TRAP through synchronous SIGSYS ([#3148](https://github.com/rcore-os/tgoskits/pull/3148))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(toolchain)* bump Rust nightly to nightly-2026-11-13 ([#2807](https://github.com/rcore-os/tgoskits/pull/2807))

## [0.10.5](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.10.4...starry-signal-v0.10.5) - 2026-09-22

### Other

- updated the following local packages: ax-cpu, ax-runtime

## [0.10.4](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.10.3...starry-signal-v0.10.4) - 2026-09-21

### Other

- updated the following local packages: ax-runtime

## [0.10.3](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.10.2...starry-signal-v0.10.3) - 2026-09-18

### Other

- *(repo)* remove nonfunctional and redundant test assertions ([#2440](https://github.com/rcore-os/tgoskits/pull/2440))

## [0.10.2](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.10.1...starry-signal-v0.10.2) - 2026-09-13

### Other

- updated the following local packages: ax-cpu, ax-runtime

## [0.10.1](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.10.0...starry-signal-v0.10.1) - 2026-09-12

### Other

- updated the following local packages: ax-runtime

## [0.10.0](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.9.0...starry-signal-v0.10.0) - 2026-09-11

### Other

- *(ax-task)* unify thread lifecycle and PREEMPT_RT lock semantics ([#2357](https://github.com/rcore-os/tgoskits/pull/2357))
- *(ax-cpu)* [**breaking**] centralize CPU mechanisms and architecture backends ([#2363](https://github.com/rcore-os/tgoskits/pull/2363))

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.15...starry-signal-v0.9.0) - 2026-09-09

### Fixed

- *(starry-kernel)* support setting the realtime clock ([#2237](https://github.com/rcore-os/tgoskits/pull/2237))

### Other

- *(ax-task)* [**breaking**] organize scheduler namespaces and unify runtime APIs ([#2313](https://github.com/rcore-os/tgoskits/pull/2313))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))

## [0.8.15](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.14...starry-signal-v0.8.15) - 2026-08-27

### Other

- *(runtime)* make IRQ and multitasking mandatory ([#2188](https://github.com/rcore-os/tgoskits/pull/2188))

## [0.8.14](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.13...starry-signal-v0.8.14) - 2026-08-20

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(repo)* move starry-process, starry-signal, and starry-vm to os/StarryOS ([#1974](https://github.com/rcore-os/tgoskits/pull/1974))

## [0.8.13](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.12...starry-signal-v0.8.13) - 2026-08-09

### Other

- *(repo)* unify workspace dependencies ([#1860](https://github.com/rcore-os/tgoskits/pull/1860))

## [0.8.12](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.11...starry-signal-v0.8.12) - 2026-08-03

### Added

- *(signal)* deliver synchronous fault signals before other pending signals ([#1700](https://github.com/rcore-os/tgoskits/pull/1700))

## [0.8.11](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.10...starry-signal-v0.8.11) - 2026-07-23

### Added

- *(starry-kernel)* implement POSIX message queues (mq_*) ([#1564](https://github.com/rcore-os/tgoskits/pull/1564))

## [0.8.10](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.9...starry-signal-v0.8.10) - 2026-07-08

### Other

- updated the following local packages: ax-cpu

## [0.8.9](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.8...starry-signal-v0.8.9) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, ax-kspin

## [0.8.8](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.7...starry-signal-v0.8.8) - 2026-07-07

### Other

- updated the following local packages: ax-kspin, ax-kspin, ax-cpu

## [0.8.7](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.6...starry-signal-v0.8.7) - 2026-07-02

### Other

- updated the following local packages: ax-kspin, ax-kspin, ax-errno, ax-cpu, starry-vm

## [0.8.6](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.5...starry-signal-v0.8.6) - 2026-06-27

### Fixed

- *(axcpu)* deliver x86_64 #DE (divide error) as SIGFPE/FPE_INTDIV ([#1367](https://github.com/rcore-os/tgoskits/pull/1367))

## [0.8.5](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.4...starry-signal-v0.8.5) - 2026-06-23

### Other

- updated the following local packages: ax-kspin, ax-kspin, ax-cpu

## [0.8.4](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.3...starry-signal-v0.8.4) - 2026-06-22

### Fixed

- *(starry-signal)* populate siginfo.si_addr for synchronous SIGSEGV ([#1331](https://github.com/rcore-os/tgoskits/pull/1331))

## [0.8.3](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.2...starry-signal-v0.8.3) - 2026-06-12

### Other

- updated the following local packages: ax-cpu

## [0.8.2](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.1...starry-signal-v0.8.2) - 2026-06-11

### Other

- updated the following local packages: ax-cpu

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.8.0...starry-signal-v0.8.1) - 2026-06-09

### Added

- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.7.0...starry-signal-v0.8.0) - 2026-06-03

### Fixed

- *(loongarch64)* make userspace LSX usable (preserve FP/LSX state + fix uc_mcontext offset + advertise AT_HWCAP) ([#917](https://github.com/rcore-os/tgoskits/pull/917))
- *(starry-signal)* keep x86-64 uc_mcontext at Linux ABI offset 40 ([#916](https://github.com/rcore-os/tgoskits/pull/916))

### Other

- *(syscall)* add regression tests for StarryOS signal extension syscalls and fixup ([#806](https://github.com/rcore-os/tgoskits/pull/806))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.6.2...starry-signal-v0.7.0) - 2026-05-22

### Added

- *(starry)* support multi-threaded execve ([#273](https://github.com/rcore-os/tgoskits/pull/273))

### Other

- *(starry)* add signalfd4 test case, fix ssi_pid/ssi_uid ([#683](https://github.com/rcore-os/tgoskits/pull/683))

## [0.6.2](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.6.1...starry-signal-v0.6.2) - 2026-05-19

### Other

- updated the following local packages: ax-errno, ax-cpu, starry-vm

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.6.0...starry-signal-v0.6.1) - 2026-05-15

### Added

- *(timer)* implement POSIX timer syscalls (timer_create/settime/gettime/delete ([#341](https://github.com/rcore-os/tgoskits/pull/341))

### Fixed

- *(starryos)* restore login shell startup ([#427](https://github.com/rcore-os/tgoskits/pull/427))

### Other

- *(starry-signal)* fix cross-arch restore assumptions and document prior stack-isolation fix ([#468](https://github.com/rcore-os/tgoskits/pull/468))
- *(starry-signal)* inherit workspace metadata
- update ax-cpu and starry-signal dependencies to version 0.6

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/starry-signal-v0.5.7...starry-signal-v0.6.0) - 2026-04-27

### Added

- *(ax-sync)* add mutex lockdep and fix Starry atomic-context violations ([#271](https://github.com/rcore-os/tgoskits/pull/271))
