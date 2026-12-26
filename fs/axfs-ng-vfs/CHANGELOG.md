# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.8.1...axfs-ng-vfs-v0.9.0) - 2026-12-26

### Added

- *(vfs)* introduce FileTime, MetadataUpdate preservation, TimeUpdate, and InodeLock ([#3602](https://github.com/rcore-os/tgoskits/pull/3602))
- *(starry-kernel)* align filesystem, network and input semantics with Linux ([#3166](https://github.com/rcore-os/tgoskits/pull/3166))
- *(ax-fs-ng)* bind regular file I/O to each open description ([#3431](https://github.com/rcore-os/tgoskits/pull/3431))
- *(ax-fs-ng)* support boot-time root growth with exclusive block access ([#2706](https://github.com/rcore-os/tgoskits/pull/2706))
- *(starry)* enable the venus 3D face on card0 ([#2630](https://github.com/rcore-os/tgoskits/pull/2630))
- *(net)* implement TUN/TAP virtual network devices ([#1566](https://github.com/rcore-os/tgoskits/pull/1566))
- *(media)* support UVC through V4L2 and usbfs ([#2219](https://github.com/rcore-os/tgoskits/pull/2219))

### Fixed

- *(ax-fs-ng)* fall back to guarded namespace locks on concurrent epoch churn ([#3459](https://github.com/rcore-os/tgoskits/pull/3459))
- *(axfs-backends)* synchronize rsext4 write admission and shutdown drain ([#3369](https://github.com/rcore-os/tgoskits/pull/3369))
- *(ax-fs-ng,rsext4)* discard closed unlinked dirty cache and reap immediately ([#3264](https://github.com/rcore-os/tgoskits/pull/3264))
- *(starry-kernel)* report statfs for anonymous file descriptors ([#3200](https://github.com/rcore-os/tgoskits/pull/3200))

### Other

- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(vfs)* unify path lookup and preserve open file identity across renames ([#3287](https://github.com/rcore-os/tgoskits/pull/3287))
- *(axfs-ng-vfs)* isolate mount state and filesystem capabilities ([#2914](https://github.com/rcore-os/tgoskits/pull/2914))
- *(toolchain)* bump Rust nightly to nightly-2026-11-13 ([#2807](https://github.com/rcore-os/tgoskits/pull/2807))
- *(ax-fs-ng)* overlap file readahead and account device IO lifetimes ([#2635](https://github.com/rcore-os/tgoskits/pull/2635))
- *(ax-fs-ng)* connect owned ext4 IO and writeback lifecycles ([#2526](https://github.com/rcore-os/tgoskits/pull/2526))
- *(ax-fs-ng)* move cache IO outside locks and share private file pages ([#2524](https://github.com/rcore-os/tgoskits/pull/2524))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))
- *(axvisor)* install guest assets from initramfs ([#2567](https://github.com/rcore-os/tgoskits/pull/2567))

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.8.0...axfs-ng-vfs-v0.8.1) - 2026-09-22

### Added

- *(vfs)* enhance file opening with mutation credentials and status … ([#2468](https://github.com/rcore-os/tgoskits/pull/2468))

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.7.1...axfs-ng-vfs-v0.8.0) - 2026-09-18

### Added

- *(vfs)* implement mutation credentials for directory operations an… ([#2287](https://github.com/rcore-os/tgoskits/pull/2287))

### Fixed

- *(starry-kernel)* enforce executable inode write exclusion ([#2375](https://github.com/rcore-os/tgoskits/pull/2375))
- *(starry-kernel)* make FIFO opens interruptible ([#2368](https://github.com/rcore-os/tgoskits/pull/2368))

### Other

- *(repo)* remove nonfunctional and redundant test assertions ([#2440](https://github.com/rcore-os/tgoskits/pull/2440))

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.7.0...axfs-ng-vfs-v0.7.1) - 2026-09-09

### Other

- *(starry)* migrate syscall regressions to LTP ([#2322](https://github.com/rcore-os/tgoskits/pull/2322))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.6.1...axfs-ng-vfs-v0.7.0) - 2026-09-09

### Fixed

- *(axfs-ng-vfs)* validate admitted unmounts by affected topology ([#2321](https://github.com/rcore-os/tgoskits/pull/2321))

### Other

- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(repo)* remove nonfunctional test scaffolding ([#2303](https://github.com/rcore-os/tgoskits/pull/2303))
- *(rsext4)* [**breaking**] align ext4 semantics with Linux 7.1 ([#1957](https://github.com/rcore-os/tgoskits/pull/1957))

### Added

- Add typed atomic symlink creation, preallocation and range mutation,
  filesystem extent inspection, inode xattrs, and directory cursors/rename
  options without exposing ext4 disk structures through the VFS boundary.

### Removed

- Remove the file-level symlink target setter; symlink target publication is
  part of the directory create transaction.

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.6.0...axfs-ng-vfs-v0.6.1) - 2026-08-25

### Fixed

- *(axfs-ng-vfs)* replan unmount after topology changes ([#2150](https://github.com/rcore-os/tgoskits/pull/2150))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.8...axfs-ng-vfs-v0.6.0) - 2026-08-20

### Added

- *(starry-nixos)* add Stage-2 NixOS userspace baseline ([#1923](https://github.com/rcore-os/tgoskits/pull/1923))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.5.8](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.7...axfs-ng-vfs-v0.5.8) - 2026-08-09

### Fixed

- *(axvisor)* correct shell filesystem command handling ([#1616](https://github.com/rcore-os/tgoskits/pull/1616))
- *(starry-fs)* complete mount contexts and notifications ([#1902](https://github.com/rcore-os/tgoskits/pull/1902))

### Other

- *(repo)* move filesystem crates to fs/ directory ([#1867](https://github.com/rcore-os/tgoskits/pull/1867))

## [0.5.7](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.6...axfs-ng-vfs-v0.5.7) - 2026-08-03

### Added

- *(starry-nix)* activate nixpkgs on StarryOS (with sandboxed nix) ([#1520](https://github.com/rcore-os/tgoskits/pull/1520))
- *(starry)* implement cgroup namespace ([#1642](https://github.com/rcore-os/tgoskits/pull/1642))

### Fixed

- *(starry)* make shutdown filesystem teardown best-effort ([#1711](https://github.com/rcore-os/tgoskits/pull/1711))
- *(axfs-ng-vfs)* move mount callbacks outside atomic context ([#1683](https://github.com/rcore-os/tgoskits/pull/1683))

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.5.6](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.5...axfs-ng-vfs-v0.5.6) - 2026-07-23

### Added

- *(starry)* complete mount tree semantics ([#1644](https://github.com/rcore-os/tgoskits/pull/1644))

## [0.5.5](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.4...axfs-ng-vfs-v0.5.5) - 2026-07-08

### Other

- updated the following local packages: ax-kspin

## [0.5.4](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.3...axfs-ng-vfs-v0.5.4) - 2026-07-07

### Added

- *(starry)* add nix test (no sandbox currently) and kernel regression suite ([#1125](https://github.com/rcore-os/tgoskits/pull/1125))

### Fixed

- *(starry)* harden path, random, and icmp behavior ([#1517](https://github.com/rcore-os/tgoskits/pull/1517))

## [0.5.3](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.2...axfs-ng-vfs-v0.5.3) - 2026-07-02

### Other

- updated the following local packages: ax-kspin, ax-errno

## [0.5.2](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.1...axfs-ng-vfs-v0.5.2) - 2026-06-27

### Fixed

- *(locking)* remove spin mutex usage from kernel paths ([#1380](https://github.com/rcore-os/tgoskits/pull/1380))

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.5.0...axfs-ng-vfs-v0.5.1) - 2026-06-22

### Other

- *(ax-runtime)* adapt submit-poll fs block irq registration ([#1228](https://github.com/rcore-os/tgoskits/pull/1228))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.4.3...axfs-ng-vfs-v0.5.0) - 2026-06-09

### Added

- *(vfs)* pass uid/gid through creation path to filesystem nodes ([#1097](https://github.com/rcore-os/tgoskits/pull/1097))

### Fixed

- *(locking)* narrow spinlock scope in VFS and Starry paths ([#1146](https://github.com/rcore-os/tgoskits/pull/1146))
- *(lockdep)* resolve Starry lock ordering and log print issues ([#1103](https://github.com/rcore-os/tgoskits/pull/1103))

## [0.4.3](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.4.2...axfs-ng-vfs-v0.4.3) - 2026-06-03

### Added

- *(starry-kernel)* support cgroup2 hierarchy mkdir and rmdir ([#1015](https://github.com/rcore-os/tgoskits/pull/1015))

### Fixed

- *(axfs-ng-vfs)* skip children cache transfer on rename to avoid stale parent references ([#938](https://github.com/rcore-os/tgoskits/pull/938))
- *(ci)* stabilize Starry LoongArch apk-curl test ([#959](https://github.com/rcore-os/tgoskits/pull/959))
- *(starry)* align mount and umount2 semantics with Linux ([#876](https://github.com/rcore-os/tgoskits/pull/876))
- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))

## [0.4.2](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.4.1...axfs-ng-vfs-v0.4.2) - 2026-05-22

### Fixed

- *(starry-kernel)* open/openat deep — 6 类跨子系统改造 (stacked on #719) ([#720](https://github.com/rcore-os/tgoskits/pull/720))
- *(axfs-ng-vfs)* allow file rename into child dirs and fix ext4 dentry delete ([#807](https://github.com/rcore-os/tgoskits/pull/807))

## [0.4.1](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.4.0...axfs-ng-vfs-v0.4.1) - 2026-05-19

### Other

- updated the following local packages: ax-errno

## [0.4.0](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.3.8...axfs-ng-vfs-v0.4.0) - 2026-05-15

### Added

- *(starry-kernel)* add runtime dynamic debug control ([#446](https://github.com/rcore-os/tgoskits/pull/446))
- *(mm)* track backend split metadata and generate real /proc maps output ([#306](https://github.com/rcore-os/tgoskits/pull/306))

### Fixed

- *(ext4)* use Linux-compatible old/new_encode_dev for device rdev ([#518](https://github.com/rcore-os/tgoskits/pull/518))
- *(loop)* replace map_or with is_none_or to silence clippy unnecessary_map_or ([#501](https://github.com/rcore-os/tgoskits/pull/501))
- *(vfs)* hard links on tmpfs return empty data — propagate page cache on link ([#378](https://github.com/rcore-os/tgoskits/pull/378))

### Other

- Merge pull request #366 from rcore-os/fix-deps

## [0.3.8](https://github.com/rcore-os/tgoskits/compare/axfs-ng-vfs-v0.3.7...axfs-ng-vfs-v0.3.8) - 2026-04-27

### Fixed

- *(vfs)* preserve source DirEntry across rename ([#312](https://github.com/rcore-os/tgoskits/pull/312))
