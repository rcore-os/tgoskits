# Changelog

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/ax-arm-pl031-v0.4.7...ax-arm-pl031-v0.4.8) - 2026-12-30

### Other

- *(repo)* let platforms assemble kernel and application libraries ([#3633](https://github.com/rcore-os/tgoskits/pull/3633))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))

## [0.4.7](https://github.com/rcore-os/tgoskits/compare/ax-arm-pl031-v0.4.6...ax-arm-pl031-v0.4.7) - 2026-05-19

### Other

- Update ARM PL031 RTC and PL011 UART drivers with documentation updates ([#739](https://github.com/rcore-os/tgoskits/pull/739))

## 0.2.1

### New features

- Added methods for match register and interrupts.
- Added optional dependency on `chrono`.

## 0.2.0

### Breaking changes

- Changed `get_unix_timestamp` and `set_unix_timestamp` to use u32 rather than u64, to match the
  size of the device registers.
- Made `Rtc::new` unsafe, as it must be passed a valid pointer.
- Made `set_unix_timestamp` take `&mut self` rather than `&self` because it writes to device memory.

### Other changes

- Implemented `Send` and `Sync` for `Rtc`.

## 0.1.0

Initial release.
