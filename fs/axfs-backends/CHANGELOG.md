# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/rcore-os/tgoskits/releases/tag/axfs-backends-v0.1.0) - 2026-12-26

### Added

- *(vfs)* introduce FileTime, MetadataUpdate preservation, TimeUpdate, and InodeLock ([#3602](https://github.com/rcore-os/tgoskits/pull/3602))
- *(starry-kernel)* align filesystem, network and input semantics with Linux ([#3166](https://github.com/rcore-os/tgoskits/pull/3166))

### Fixed

- *(axfs-backends)* synchronize rsext4 write admission and shutdown drain ([#3369](https://github.com/rcore-os/tgoskits/pull/3369))
- *(axfs-ramfs)* initialize inode timestamps and update ctime on metadata and link changes ([#3401](https://github.com/rcore-os/tgoskits/pull/3401))
- *(axfs-ramfs)* update parent directory timestamps on namespace mutations ([#3441](https://github.com/rcore-os/tgoskits/pull/3441))
- *(ax-fs-ng,rsext4)* discard closed unlinked dirty cache and reap immediately ([#3264](https://github.com/rcore-os/tgoskits/pull/3264))
- *(rsext4)* return ENAMETOOLONG for oversized symlink targets ([#2963](https://github.com/rcore-os/tgoskits/pull/2963))

### Other

- *(starry-fatfs)* share the in-tree FAT implementation across the workspace ([#3502](https://github.com/rcore-os/tgoskits/pull/3502))
- *(fs)* remove sfdisk from partition growth tests ([#3489](https://github.com/rcore-os/tgoskits/pull/3489))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(vfs)* unify path lookup and preserve open file identity across renames ([#3287](https://github.com/rcore-os/tgoskits/pull/3287))
- *(axfs-ng-vfs)* isolate mount state and filesystem capabilities ([#2914](https://github.com/rcore-os/tgoskits/pull/2914))
