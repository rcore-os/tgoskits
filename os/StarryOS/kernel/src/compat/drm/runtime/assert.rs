// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
#[track_caller]
pub fn warn_on(condition: bool) -> bool {
    if condition {
        let location = core::panic::Location::caller();
        log::warn!("drm WARN_ON at {}:{}", location.file(), location.line());
    }
    condition
}
