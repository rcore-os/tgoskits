// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Field-for-field mirror of the Linux v7.2.3 x86_64 definitions below,
// generated from the configured reference build's DWARF layout (pahole). Every
// size and field offset is pinned by a compile-time assertion.
//! Linux DRM type definitions. Source headers:
//! `drivers/gpu/drm/drm_displayid_internal.h`

use core::{ffi::c_void, mem::size_of};

/// Four-byte DisplayID section header stored in an EDID 0x70 extension.
#[repr(C)]
pub struct DisplayidHeader {
    /// DisplayID version and revision byte.
    pub rev: u8,
    /// Number of DisplayID payload bytes after the header and before the checksum.
    pub bytes: u8,
    /// Primary use case (DisplayID 2.0+) or product type identifier (1.0-1.3).
    pub prod_id: u8,
    /// Number of additional DisplayID extension sections associated with the header.
    pub ext_count: u8,
}

/// Three-byte common header for a DisplayID data block.
#[repr(C)]
pub struct DisplayidBlock {
    /// DisplayID data block tag identifying the payload type.
    pub tag: u8,
    /// Block revision; upper bits may qualify payload encoding, such as formula timing record size.
    pub rev: u8,
    /// Number of payload bytes following this block header.
    pub num_bytes: u8,
}

/// DisplayID tiled-display topology data block.
#[repr(C)]
pub struct DisplayidTiledBlock {
    /// Common DisplayID block header; `num_bytes` covers the topology payload.
    pub base: DisplayidBlock,
    /// Tile capability byte; bit 7 marks a single-monitor tile housing.
    pub tile_cap: u8,
    /// Three encoded bytes describing tile grid size and this tile's position.
    pub topo: [u8; 3],
    /// Four bytes encoding tile width and height in pixels minus one.
    pub tile_size: [u8; 4],
    /// Five bytes of pixel and bezel geometry metadata for this tile.
    pub tile_pixel_bezel: [u8; 5],
    /// Nine-byte identifier shared by tiles belonging to one display.
    pub topology_id: [u8; 9],
}

/// One packed DisplayID type I or type VII detailed timing record.
#[repr(C)]
pub struct DisplayidDetailedTimings1 {
    /// Three little-endian bytes encoding pixel clock minus one.
    /// Units are 10 kHz for type I and 1 kHz for type VII.
    pub pixel_clock: [u8; 3],
    /// Timing attributes; bit 7 marks this timing as preferred.
    pub flags: u8,
    /// Horizontal active pixels minus one, little-endian.
    pub hactive: u16,
    /// Horizontal blanking pixels minus one, little-endian.
    pub hblank: u16,
    /// Horizontal sync offset minus one in bits 14:0, with bit 15 selecting positive sync polarity.
    pub hsync: u16,
    /// Horizontal sync pulse width minus one, little-endian.
    pub hsw: u16,
    /// Vertical active lines minus one, little-endian.
    pub vactive: u16,
    /// Vertical blanking lines minus one, little-endian.
    pub vblank: u16,
    /// Vertical sync offset minus one in bits 14:0, with bit 15 selecting positive sync polarity.
    pub vsync: u16,
    /// Vertical sync pulse width minus one, little-endian.
    pub vsw: u16,
}

/// DisplayID block containing packed type I or type VII detailed timing records.
#[repr(C, packed)]
pub struct DisplayidDetailedTimingBlock {
    /// Common DisplayID header; `num_bytes` is a multiple of 20 for this block.
    pub base: DisplayidBlock,
    /// Zero-length marker at the first packed timing record; trailing bytes hold 20-byte records.
    pub timings: [DisplayidDetailedTimings1; 0],
}

/// One packed DisplayID type 9 or type 10 formula timing record.
#[repr(C, packed)]
pub struct DisplayidFormulaTimings9 {
    /// Timing flags: bits 2:0 select the formula, bit 4 requests video-optimized refresh,
    /// and upper bits carry additional display flags.
    pub flags: u8,
    /// Horizontal active pixels minus one, little-endian.
    pub hactive: u16,
    /// Vertical active lines minus one, little-endian.
    pub vactive: u16,
    /// Vertical refresh rate minus one, in Hz.
    pub vrefresh: u8,
}

/// DisplayID block containing packed type 9 or type 10 formula timing records.
#[repr(C, packed)]
pub struct DisplayidFormulaTimingBlock {
    /// Common DisplayID header; bits 6:4 of `rev` give the per-record size offset from six bytes.
    pub base: DisplayidBlock,
    /// Zero-length marker at the first packed formula timing record.
    pub timings: [DisplayidFormulaTimings9; 0],
}

/// DisplayID VESA vendor-specific block used for Multi-Stream Output data.
#[repr(C)]
pub struct DisplayidVesaVendorSpecificBlock {
    /// Common DisplayID header; the expected payload length is five bytes.
    pub base: DisplayidBlock,
    /// Three-byte IEEE Organizationally Unique Identifier for the vendor block.
    pub oui: [u8; 3],
    /// Vendor-specific data structure type for the VESA MSO payload.
    pub data_structure_type: u8,
    /// MSO capability byte: bits 6:5 select stream count and bits 3:0 encode pixel overlap.
    pub mso: u8,
}

/// Iterator state for traversing DisplayID sections and blocks in an EDID.
#[repr(C)]
pub struct DisplayidIter {
    /// Opaque DRM EDID object being traversed; cleared when iteration finishes.
    pub drm_edid: *mut c_void,
    /// Pointer to the current DisplayID extension section, or null before traversal.
    pub section: *mut u8,
    /// Length of the current DisplayID section, in bytes.
    pub length: i32,
    /// Byte offset of the current block within `section`.
    pub idx: i32,
    /// Zero-based index of the current DisplayID extension within the EDID.
    pub ext_index: i32,
    /// DisplayID version from the section header revision byte.
    pub version: u8,
    /// Primary product-use code from the section header.
    pub primary_use: u8,
    /// Bitmask of DisplayID parsing quirks for the matched panel.
    pub quirks: u8,
}

const _: () = assert!(size_of::<DisplayidHeader>() == 4);
const _: () = assert!(core::mem::offset_of!(DisplayidHeader, rev) == 0);
const _: () = assert!(core::mem::offset_of!(DisplayidHeader, bytes) == 1);
const _: () = assert!(core::mem::offset_of!(DisplayidHeader, prod_id) == 2);
const _: () = assert!(core::mem::offset_of!(DisplayidHeader, ext_count) == 3);
const _: () = assert!(size_of::<DisplayidBlock>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidBlock, tag) == 0);
const _: () = assert!(core::mem::offset_of!(DisplayidBlock, rev) == 1);
const _: () = assert!(core::mem::offset_of!(DisplayidBlock, num_bytes) == 2);
const _: () = assert!(size_of::<DisplayidTiledBlock>() == 25);
const _: () = assert!(core::mem::offset_of!(DisplayidTiledBlock, base) == 0);
const _: () = assert!(size_of::<DisplayidBlock>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidTiledBlock, tile_cap) == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidTiledBlock, topo) == 4);
const _: () = assert!(size_of::<[u8; 3]>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidTiledBlock, tile_size) == 7);
const _: () = assert!(size_of::<[u8; 4]>() == 4);
const _: () = assert!(core::mem::offset_of!(DisplayidTiledBlock, tile_pixel_bezel) == 11);
const _: () = assert!(size_of::<[u8; 5]>() == 5);
const _: () = assert!(core::mem::offset_of!(DisplayidTiledBlock, topology_id) == 16);
const _: () = assert!(size_of::<[u8; 9]>() == 9);
const _: () = assert!(size_of::<DisplayidDetailedTimings1>() == 20);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, pixel_clock) == 0);
const _: () = assert!(size_of::<[u8; 3]>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, flags) == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, hactive) == 4);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, hblank) == 6);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, hsync) == 8);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, hsw) == 10);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, vactive) == 12);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, vblank) == 14);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, vsync) == 16);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimings1, vsw) == 18);
const _: () = assert!(size_of::<DisplayidDetailedTimingBlock>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimingBlock, base) == 0);
const _: () = assert!(size_of::<DisplayidBlock>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidDetailedTimingBlock, timings) == 3);
const _: () = assert!(size_of::<[DisplayidDetailedTimings1; 0]>() == 0);
const _: () = assert!(size_of::<DisplayidFormulaTimings9>() == 6);
const _: () = assert!(core::mem::offset_of!(DisplayidFormulaTimings9, flags) == 0);
const _: () = assert!(core::mem::offset_of!(DisplayidFormulaTimings9, hactive) == 1);
const _: () = assert!(core::mem::offset_of!(DisplayidFormulaTimings9, vactive) == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidFormulaTimings9, vrefresh) == 5);
const _: () = assert!(size_of::<DisplayidFormulaTimingBlock>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidFormulaTimingBlock, base) == 0);
const _: () = assert!(size_of::<DisplayidBlock>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidFormulaTimingBlock, timings) == 3);
const _: () = assert!(size_of::<[DisplayidFormulaTimings9; 0]>() == 0);
const _: () = assert!(size_of::<DisplayidVesaVendorSpecificBlock>() == 8);
const _: () = assert!(core::mem::offset_of!(DisplayidVesaVendorSpecificBlock, base) == 0);
const _: () = assert!(size_of::<DisplayidBlock>() == 3);
const _: () = assert!(core::mem::offset_of!(DisplayidVesaVendorSpecificBlock, oui) == 3);
const _: () = assert!(size_of::<[u8; 3]>() == 3);
const _: () =
    assert!(core::mem::offset_of!(DisplayidVesaVendorSpecificBlock, data_structure_type) == 6);
const _: () = assert!(core::mem::offset_of!(DisplayidVesaVendorSpecificBlock, mso) == 7);
const _: () = assert!(size_of::<DisplayidIter>() == 32);
const _: () = assert!(core::mem::offset_of!(DisplayidIter, drm_edid) == 0);
const _: () = assert!(core::mem::offset_of!(DisplayidIter, section) == 8);
const _: () = assert!(core::mem::offset_of!(DisplayidIter, length) == 16);
const _: () = assert!(core::mem::offset_of!(DisplayidIter, idx) == 20);
const _: () = assert!(core::mem::offset_of!(DisplayidIter, ext_index) == 24);
const _: () = assert!(core::mem::offset_of!(DisplayidIter, version) == 28);
const _: () = assert!(core::mem::offset_of!(DisplayidIter, primary_use) == 29);
const _: () = assert!(core::mem::offset_of!(DisplayidIter, quirks) == 30);
