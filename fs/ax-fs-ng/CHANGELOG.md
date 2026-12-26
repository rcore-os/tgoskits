# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.12.0](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.11.2...ax-fs-ng-v0.12.0) - 2026-12-26

### Added

- *(vfs)* introduce FileTime, MetadataUpdate preservation, TimeUpdate, and InodeLock ([#3602](https://github.com/rcore-os/tgoskits/pull/3602))
- *(starry-kernel)* align filesystem, network and input semantics with Linux ([#3166](https://github.com/rcore-os/tgoskits/pull/3166))
- *(ax-fs-ng)* bind regular file I/O to each open description ([#3431](https://github.com/rcore-os/tgoskits/pull/3431))
- *(cgroup)* enhance cgroup management with namespace delegation and mount options
- *(axvisor)* add ivshmem PCI shared-memory communication ([#2239](https://github.com/rcore-os/tgoskits/pull/2239))
- *(ax-fs-ng)* support boot-time root growth with exclusive block access ([#2706](https://github.com/rcore-os/tgoskits/pull/2706))
- *(axloader)* add LoongArch EFI with shared someboot capabilities ([#2620](https://github.com/rcore-os/tgoskits/pull/2620))
- *(axvisor)* add OrangePi application runners and fair console service ([#2646](https://github.com/rcore-os/tgoskits/pull/2646))
- *(starry)* enable the venus 3D face on card0 ([#2630](https://github.com/rcore-os/tgoskits/pull/2630))
- *(backtrace)* move symbolization into target runtime ([#2589](https://github.com/rcore-os/tgoskits/pull/2589))
- *(initramfs)* unify host image boot flow ([#2528](https://github.com/rcore-os/tgoskits/pull/2528))
- *(arm-smmu-v3)* support PCI DMA translation on ArceOS ([#2505](https://github.com/rcore-os/tgoskits/pull/2505))
- *(net)* implement TUN/TAP virtual network devices ([#1566](https://github.com/rcore-os/tgoskits/pull/1566))

### Fixed

- *(ax-fs-ng)* fall back to guarded namespace locks on concurrent epoch churn ([#3459](https://github.com/rcore-os/tgoskits/pull/3459))
- *(axfs-backends)* synchronize rsext4 write admission and shutdown drain ([#3369](https://github.com/rcore-os/tgoskits/pull/3369))
- *(sync)* correct private page ownership, PI lock classes and PTE locking ([#3549](https://github.com/rcore-os/tgoskits/pull/3549))
- *(axfs-ramfs)* update parent directory timestamps on namespace mutations ([#3441](https://github.com/rcore-os/tgoskits/pull/3441))
- *(starry-kernel)* preserve sendfile input offset on backpressure ([#3340](https://github.com/rcore-os/tgoskits/pull/3340))
- *(starry-kernel)* support file-backed MADV_WILLNEED prefetch ([#3173](https://github.com/rcore-os/tgoskits/pull/3173))
- *(ax-fs-ng,rsext4)* discard closed unlinked dirty cache and reap immediately ([#3264](https://github.com/rcore-os/tgoskits/pull/3264))
- *(ax-fs-ng)* preserve whole records when appending packet files ([#3139](https://github.com/rcore-os/tgoskits/pull/3139))
- *(ax-fs-ng)* release FAT backing storage after the final root reference ([#2903](https://github.com/rcore-os/tgoskits/pull/2903))
- *(rsext4)* [**breaking**] report whole inode times in InodeInfo ([#2840](https://github.com/rcore-os/tgoskits/pull/2840))
- *(ax-fs-ng)* preserve file extent for empty writes ([#2852](https://github.com/rcore-os/tgoskits/pull/2852))
- *(ax-fs-ng)* isolate cache reclaim tests from the global inode index ([#2667](https://github.com/rcore-os/tgoskits/pull/2667))
- *(axvisor)* stabilize Orange Pi IVC and AKA guests ([#2632](https://github.com/rcore-os/tgoskits/pull/2632))

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- *(starry-fatfs)* share the in-tree FAT implementation across the workspace ([#3502](https://github.com/rcore-os/tgoskits/pull/3502))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(vfs)* unify path lookup and preserve open file identity across renames ([#3287](https://github.com/rcore-os/tgoskits/pull/3287))
- *(axfs-ng-vfs)* isolate mount state and filesystem capabilities ([#2914](https://github.com/rcore-os/tgoskits/pull/2914))
- *(toolchain)* bump Rust nightly to nightly-2026-11-13 ([#2807](https://github.com/rcore-os/tgoskits/pull/2807))
- *(ax-fs-ng)* overlap file readahead and account device IO lifetimes ([#2635](https://github.com/rcore-os/tgoskits/pull/2635))
- *(ax-fs-ng)* connect owned ext4 IO and writeback lifecycles ([#2526](https://github.com/rcore-os/tgoskits/pull/2526))
- *(ax-fs-ng)* move cache IO outside locks and share private file pages ([#2524](https://github.com/rcore-os/tgoskits/pull/2524))
- *(ci)* unify board builds and initramfs staging ([#2590](https://github.com/rcore-os/tgoskits/pull/2590))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))
- *(axvisor)* install guest assets from initramfs ([#2567](https://github.com/rcore-os/tgoskits/pull/2567))
- *(starry)* extend async block runtime performance coverage ([#2515](https://github.com/rcore-os/tgoskits/pull/2515))
- *(ax-fs-ng)* batch contiguous dirty folio writeback ([#2492](https://github.com/rcore-os/tgoskits/pull/2492))

## [0.11.2](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.11.1...ax-fs-ng-v0.11.2) - 2026-09-22

### Added

- *(vfs)* enhance file opening with mutation credentials and status … ([#2468](https://github.com/rcore-os/tgoskits/pull/2468))

### Fixed

- *(ax-fs-ng)* isolate shutdown-order test from global writeback ([#2476](https://github.com/rcore-os/tgoskits/pull/2476))

## [0.11.1](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.11.0...ax-fs-ng-v0.11.1) - 2026-09-21

### Fixed

- *(ax-fs-ng)* consume block IRQ events atomically ([#2463](https://github.com/rcore-os/tgoskits/pull/2463))

### Other

- *(starry)* add block runtime async benchmark ([#2451](https://github.com/rcore-os/tgoskits/pull/2451))

## [0.11.0](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.10.2...ax-fs-ng-v0.11.0) - 2026-09-18

### Added

- *(vfs)* implement mutation credentials for directory operations an… ([#2287](https://github.com/rcore-os/tgoskits/pull/2287))

### Fixed

- *(ax-fs-ng)* serialize page-cache eviction with mapping publication ([#2449](https://github.com/rcore-os/tgoskits/pull/2449))
- *(ax-fs-ng)* bound page-cache writeback ([#2427](https://github.com/rcore-os/tgoskits/pull/2427))
- *(starry-kernel)* enforce executable inode write exclusion ([#2375](https://github.com/rcore-os/tgoskits/pull/2375))

## [0.10.2](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.10.1...ax-fs-ng-v0.10.2) - 2026-09-11

### Added

- *(ax-fs-ng)* add async block request runtime ([#2349](https://github.com/rcore-os/tgoskits/pull/2349))

## [0.10.1](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.10.0...ax-fs-ng-v0.10.1) - 2026-09-09

### Other

- *(starry)* migrate syscall regressions to LTP ([#2322](https://github.com/rcore-os/tgoskits/pull/2322))

## [0.10.0](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.9.3...ax-fs-ng-v0.10.0) - 2026-09-09

### Added

- *(starry-mm)* redesign VMA lifecycle and transactional updates ([#2261](https://github.com/rcore-os/tgoskits/pull/2261))
- *(virtio)* implement split-ring event index ([#2255](https://github.com/rcore-os/tgoskits/pull/2255))

### Fixed

- *(ax-fs-ng)* linearize block runtime lifecycle ([#2256](https://github.com/rcore-os/tgoskits/pull/2256))

### Other

- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(rsext4)* [**breaking**] align ext4 semantics with Linux 7.1 ([#1957](https://github.com/rcore-os/tgoskits/pull/1957))

### Added

- Route typed ext4 preallocation, range mutation, extent inspection, and xattr
  operations through the page-cache and inode adapters.
- Propagate native block geometry, read-only, flush, and FUA capabilities
  through the shared filesystem block cache.

### Fixed

- Serialize collapse/insert range mapping shifts with cached I/O and invalidate
  pages from the shift point after stable-length revalidation.
- Send FUA writes directly through the block runtime after overlapping dirty
  cache writeback, then refresh or invalidate shared cache state from the
  completion result.
- Keep unlinked inode page-cache lifetime out of the global reclaim registry.

## [0.9.3](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.9.2...ax-fs-ng-v0.9.3) - 2026-08-27

### Added

- *(ax-fs-ng)* add shared block cache between block and filesystem layers ([#2171](https://github.com/rcore-os/tgoskits/pull/2171))

## [0.9.2](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.9.1...ax-fs-ng-v0.9.2) - 2026-08-25

### Other

- *(test)* consolidate Starry and ArceOS test suites ([#2173](https://github.com/rcore-os/tgoskits/pull/2173))

## [0.9.1](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.9.0...ax-fs-ng-v0.9.1) - 2026-08-25

### Fixed

- *(ax-fs-ng)* release reclaim registry lock before file locks ([#2170](https://github.com/rcore-os/tgoskits/pull/2170))
- *(starry)* keep parent traversal inside chroot ([#2037](https://github.com/rcore-os/tgoskits/pull/2037))
- *(ax-fs-ng)* stabilize block runtime lifecycle publication ([#2135](https://github.com/rcore-os/tgoskits/pull/2135))

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.8.7...ax-fs-ng-v0.9.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))
- *(starry-nixos)* add Stage-2 NixOS userspace baseline ([#1923](https://github.com/rcore-os/tgoskits/pull/1923))

### Fixed

- *(sdmmc)* align Rockchip reset failure lifecycle ([#1987](https://github.com/rcore-os/tgoskits/pull/1987))
- *(rsext4)* propagate journal I/O failures without panicking ([#1967](https://github.com/rcore-os/tgoskits/pull/1967))
- *(ax-std)* implement futimens for regular files ([#1950](https://github.com/rcore-os/tgoskits/pull/1950))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.8.7](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.8.6...ax-fs-ng-v0.8.7) - 2026-08-09

### Fixed

- *(axvisor)* correct shell filesystem command handling ([#1616](https://github.com/rcore-os/tgoskits/pull/1616))
- *(starry-fs)* complete mount contexts and notifications ([#1902](https://github.com/rcore-os/tgoskits/pull/1902))
- *(ax-fs-ng)* arm shared IRQ before device sources ([#1879](https://github.com/rcore-os/tgoskits/pull/1879))

### Other

- *(repo)* move filesystem crates to fs/ directory ([#1867](https://github.com/rcore-os/tgoskits/pull/1867))

## [0.8.6](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.8.5...ax-fs-ng-v0.8.6) - 2026-08-03

### Added

- *(ahci-driver)* add portable multi-disk AHCI support ([#1795](https://github.com/rcore-os/tgoskits/pull/1795))

### Fixed

- *(dma-api)* retire legacy axdma release paths ([#1796](https://github.com/rcore-os/tgoskits/pull/1796))
- *(ax-fs-ng)* preserve zero-fill across cached resize ([#1790](https://github.com/rcore-os/tgoskits/pull/1790))

### Other

- *(block)* adopt IRQ-driven multi-queue runtime ([#1768](https://github.com/rcore-os/tgoskits/pull/1768))
- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

### Added

- Add bounded sequential page-cache readahead and runtime batch/commit/completion diagnostics.

### Changed

- Submit every planner-generated filesystem I/O window before blocking for its completion group.
- Defer regular ext4 data, append, and size-change durability to the explicit sync/fsync boundary.
- Split block lifecycle I/O and page-cache readahead, writeback, reclaim, and tests into focused modules.
- Replace the compatibility block runtime with per-CPU bounded submission
  channels and one pinned maintenance task per hardware queue.
- Make filesystem reads, writes, and flushes blocking wrappers over one-shot
  completion subscriptions.
- Expand hardware queues only after scheduler, IPI, and local IRQ startup
  completes on every CPU.
- Aggregate single and grouped channel submissions into bounded hardware
  batches while preserving partial acceptance and flush ordering.

### Fixed

- Quiesce hctx workers before controller shutdown and retain partially installed queues until hardware can no longer DMA into them.
- Alternate retry suffixes with fresh per-CPU submissions and share one scheduler notification across each completion group.

### Removed

- Remove synchronous polling, timer repoll fallback, task-ID wakeups, and the duplicate `block_runtime` module.

## [0.8.5](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.8.4...ax-fs-ng-v0.8.5) - 2026-07-23

### Added

- *(starry)* complete mount tree semantics ([#1644](https://github.com/rcore-os/tgoskits/pull/1644))
- *(starry)* run x86_64 self-build through the Starry app ([#1076](https://github.com/rcore-os/tgoskits/pull/1076))

### Fixed

- *(starry)* support Nix openat2 resolve flags ([#1637](https://github.com/rcore-os/tgoskits/pull/1637))

### Other

- *(cpu-local)* extract per-CPU register ownership ([#1662](https://github.com/rcore-os/tgoskits/pull/1662))
- *(ci)* update Rust nightly to 2026-07-15 ([#1626](https://github.com/rcore-os/tgoskits/pull/1626))

## [0.8.4](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.8.3...ax-fs-ng-v0.8.4) - 2026-07-10

### Other

- updated the following local packages: ax-sync

## [0.8.3](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.8.2...ax-fs-ng-v0.8.3) - 2026-07-08

### Other

- updated the following local packages: ax-sync

## [0.8.2](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.8.1...ax-fs-ng-v0.8.2) - 2026-07-08

### Other

- updated the following local packages: ax-sync

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.8.0...ax-fs-ng-v0.8.1) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, dma-api, axfs-ng-vfs, rsext4, rdif-block, ax-sync

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.7.0...ax-fs-ng-v0.8.0) - 2026-07-07

### Added

- *(starry)* add nix test (no sandbox currently) and kernel regression suite ([#1125](https://github.com/rcore-os/tgoskits/pull/1125))
- *(msi)* add aarch64 MSI-X registration ([#1522](https://github.com/rcore-os/tgoskits/pull/1522))
- *(starry)* back /proc/diskstats, /proc/net/dev and /proc/mounts with real data ([#1504](https://github.com/rcore-os/tgoskits/pull/1504))

### Fixed

- *(block)* drive virtio-blk completions by IRQ ([#1512](https://github.com/rcore-os/tgoskits/pull/1512))
- *(starry-mm)* bound per-file page-cache pre-allocation to avoid OOM ([#1499](https://github.com/rcore-os/tgoskits/pull/1499))

### Other

- Remove `ax-feat` crate and redistribute features across runtime, API, and user library layers ([#1513](https://github.com/rcore-os/tgoskits/pull/1513))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.6.0...ax-fs-ng-v0.7.0) - 2026-07-02

### Added

- *(kspin)* add lockdep-aware spin rwlock ([#1397](https://github.com/rcore-os/tgoskits/pull/1397))

### Fixed

- *(ci)* prevent Starry qemu hangs in IRQ paths ([#1431](https://github.com/rcore-os/tgoskits/pull/1431))
- *(ax-fs-ng)* keep early IRQ block events ([#1429](https://github.com/rcore-os/tgoskits/pull/1429))
- *(irq)* separate IRQ domains from trap vectors ([#1346](https://github.com/rcore-os/tgoskits/pull/1346))

### Other

- *(rdif-block)* enable boxed sdmmc irq flow ([#1446](https://github.com/rcore-os/tgoskits/pull/1446))
- *(ax-runtime)* resolve device IRQ bindings to IrqId
- Revert "fix(irq): separate IRQ domains from trap vectors ([#1346](https://github.com/rcore-os/tgoskits/pull/1346))" ([#1424](https://github.com/rcore-os/tgoskits/pull/1424))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.21...ax-fs-ng-v0.6.0) - 2026-06-27

### Fixed

- *(locking)* remove spin mutex usage from kernel paths ([#1380](https://github.com/rcore-os/tgoskits/pull/1380))
- *(lockdep)* resolve Starry lock order regressions ([#1375](https://github.com/rcore-os/tgoskits/pull/1375))

### Other

- Merge pull request #1336 from sdio-host2-physical-model

## [0.5.21](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.20...ax-fs-ng-v0.5.21) - 2026-06-23

### Other

- updated the following local packages: ax-kspin, dma-api, rsext4, rdif-block, ax-sync

## [0.5.20](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.19...ax-fs-ng-v0.5.20) - 2026-06-22

### Other

- *(ax-runtime)* adapt submit-poll fs block irq registration ([#1228](https://github.com/rcore-os/tgoskits/pull/1228))

## [0.5.19](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.18...ax-fs-ng-v0.5.19) - 2026-06-12

### Other

- updated the following local packages: ax-hal, ax-alloc, ax-sync

## [0.5.18](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.17...ax-fs-ng-v0.5.18) - 2026-06-11

### Fixed

- *(starry-mm)* bound file-backed mmap populate at EOF ([#1164](https://github.com/rcore-os/tgoskits/pull/1164))
- fix typos in code and comments across the codebase ([#1206](https://github.com/rcore-os/tgoskits/pull/1206))

## [0.5.17](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.16...ax-fs-ng-v0.5.17) - 2026-06-09

### Added

- *(rsext4)* fine-grained locking for SMP scalability ([#1057](https://github.com/rcore-os/tgoskits/pull/1057))
- *(vfs)* pass uid/gid through creation path to filesystem nodes ([#1097](https://github.com/rcore-os/tgoskits/pull/1097))

### Fixed

- *(axfs-ng)* zero the partial last page when truncating a file shorter ([#1124](https://github.com/rcore-os/tgoskits/pull/1124))
- *(locking)* narrow spinlock scope in VFS and Starry paths ([#1146](https://github.com/rcore-os/tgoskits/pull/1146))

## [0.5.16](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.15...ax-fs-ng-v0.5.16) - 2026-06-03

### Added

- *(mm)* add page reclaim for file-backed memory pressure (rebased) ([#1007](https://github.com/rcore-os/tgoskits/pull/1007))
- *(Starry)* support MariaDB ([#906](https://github.com/rcore-os/tgoskits/pull/906))

### Fixed

- *(rsext4)* use physical byte offset in readdir to fix rm -rf skipping entries ([#1001](https://github.com/rcore-os/tgoskits/pull/1001))
- *(ci)* stabilize Starry LoongArch apk-curl test ([#959](https://github.com/rcore-os/tgoskits/pull/959))
- *(starry)* align mount and umount2 semantics with Linux ([#876](https://github.com/rcore-os/tgoskits/pull/876))
- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))
- *(ax-fs-ng)* complete direct device transfers ([#800](https://github.com/rcore-os/tgoskits/pull/800))
- *(rsext4)* rmdir returns ENOTEMPTY on non-empty dirs, rename rejects cross-type overwrites ([#854](https://github.com/rcore-os/tgoskits/pull/854))

### Other

- *(rdif-block)* switch block drivers to submit poll ([#976](https://github.com/rcore-os/tgoskits/pull/976))
- *(ax-alloc)* remove ax-allocator dependency, simplify to TLSF/buddy-slab backends ([#987](https://github.com/rcore-os/tgoskits/pull/987))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))
- Refactor workspace structure and update dependencies ([#864](https://github.com/rcore-os/tgoskits/pull/864))

## [0.5.15](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.14...ax-fs-ng-v0.5.15) - 2026-05-22

### Added

- *(starryos)* add Lua/LuaRocks runtime coverage and fix rmdir ENOTEMPTY ([#777](https://github.com/rcore-os/tgoskits/pull/777))

### Fixed

- *(starry-kernel)* open/openat deep — 6 类跨子系统改造 (stacked on #719) ([#720](https://github.com/rcore-os/tgoskits/pull/720))
- *(starry-kernel)* open/openat 15 类局部修复 ([#719](https://github.com/rcore-os/tgoskits/pull/719))

## [0.5.14](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.13...ax-fs-ng-v0.5.14) - 2026-05-19

### Other

- updated the following local packages: ax-errno, ax-alloc, ax-driver, axfs-ng-vfs, ax-io, ax-hal, ax-sync

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.12...ax-fs-ng-v0.5.13) - 2026-05-15

### Added

- *(starry-kernel)* add runtime dynamic debug control ([#446](https://github.com/rcore-os/tgoskits/pull/446))
- *(mm)* track backend split metadata and generate real /proc maps output ([#306](https://github.com/rcore-os/tgoskits/pull/306))

### Fixed

- *(axdriver_block)* when the partition type is MBR, select ext4 and active partition as rootfs
- *(rsext4)* bound data block cache growth ([#408](https://github.com/rcore-os/tgoskits/pull/408))
- *(fs)* mkdir("/") returns EINVAL instead of EEXIST ([#375](https://github.com/rcore-os/tgoskits/pull/375))
- implement close_all_fds function and enhance pipe and syscall handling ([#305](https://github.com/rcore-os/tgoskits/pull/305))

### Other

- Merge pull request #554 from rcore-os/feat/sg2002-pr383
- *(sys_fallocate)* validate negative offset/len, use EOPNOTSUPP for unsupported modes,   reject huge offsets ([#441](https://github.com/rcore-os/tgoskits/pull/441))

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/ax-fs-ng-v0.5.11...ax-fs-ng-v0.5.12) - 2026-04-27

### Fixed

- *(fcntl)* return correct access mode flags in F_GETFL ([#260](https://github.com/rcore-os/tgoskits/pull/260))
- *(file)* reject O_WRONLY/O_RDWR on directories with EISDIR ([#253](https://github.com/rcore-os/tgoskits/pull/253))

### Other

- sync ext4/rsext4 crash-consistency fixes from x-kernel ([#284](https://github.com/rcore-os/tgoskits/pull/284))
