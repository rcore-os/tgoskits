//! Per-core capability snapshot (seeds the spec §11.2 matrix). PR-1: copy/fill only.
use crate::{RgaHardwareVersion, RgaVersion};

/// Per-core hardware capabilities detected during core construction.
///
/// The snapshot records the configured generation, probed hardware version, maximum image
/// dimension, and the operation classes that the driver advertises for the core.
#[derive(Debug, Clone, Copy)]
pub struct CoreCapabilities {
    /// Hardware generation used to select this core's backend.
    pub generation: RgaVersion,
    /// Raw and decoded hardware version read when the core was constructed.
    pub version: RgaHardwareVersion,
    /// Maximum supported image width or height in pixels.
    pub max_dimension: u32,
    /// Whether same-size, same-format copy is advertised for this generation.
    pub copy: bool,
    /// Whether solid-color fill is advertised for this generation.
    pub fill: bool,
    /// Resize (crop + scale) via hardware scaler. RGA2 only; RGA3 skeleton does not expose it.
    pub resize: bool,
    /// Colour-space conversion (YUV↔RGB). RGA2 only; RGA3 skeleton does not expose it.
    pub csc: bool,
}

impl CoreCapabilities {
    /// Builds a capability snapshot for the selected generation and probed version.
    ///
    /// Both generations report copy support and an 8192-pixel dimension limit. The RGA3
    /// skeleton reports fill, resize, and CSC as unavailable until its backend is implemented.
    pub fn detect(generation: RgaVersion, version: RgaHardwareVersion) -> Self {
        Self {
            generation,
            version,
            max_dimension: 8192,
            copy: true,
            fill: matches!(generation, RgaVersion::Rga2),
            resize: matches!(generation, RgaVersion::Rga2),
            csc: matches!(generation, RgaVersion::Rga2),
        }
    }
}
