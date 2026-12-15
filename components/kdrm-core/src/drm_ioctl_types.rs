// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Access flags for DRM ioctl permission checks.

pub type DrmIoctlFlags = u32;
pub const DRM_AUTH: DrmIoctlFlags = 1;
pub const DRM_MASTER: DrmIoctlFlags = 2;
pub const DRM_ROOT_ONLY: DrmIoctlFlags = 4;
pub const DRM_RENDER_ALLOW: DrmIoctlFlags = 32;
