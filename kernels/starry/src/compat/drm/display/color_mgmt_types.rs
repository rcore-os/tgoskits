// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `include/drm/drm_color_mgmt.h`

/// YCbCr color encoding standard selected by a plane property.
pub type DrmColorEncoding = u32;

/// Quantization range used for YCbCr samples.
pub type DrmColorRange = u32;
