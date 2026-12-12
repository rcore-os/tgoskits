# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/rcore-os/tgoskits/releases/tag/axfs-backends-v0.1.0) - 2026-12-12

### Fixed

- *(ax-fs-ng,rsext4)* discard closed unlinked dirty cache and reap immediately ([#3264](https://github.com/rcore-os/tgoskits/pull/3264))
- *(rsext4)* return ENAMETOOLONG for oversized symlink targets ([#2963](https://github.com/rcore-os/tgoskits/pull/2963))

### Other

- *(axfs-ng-vfs)* isolate mount state and filesystem capabilities ([#2914](https://github.com/rcore-os/tgoskits/pull/2914))
