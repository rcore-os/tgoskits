//! Operations implemented by each hardware generation.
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
        let supported = matches!(generation, RgaVersion::Rga2);
        Self {
            generation,
            version,
            max_dimension: if supported { 8192 } else { 0 },
            copy: supported,
            fill: supported,
            resize: supported,
            csc: supported,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unimplemented_generation_advertises_no_operations() {
        let caps = CoreCapabilities::detect(
            RgaVersion::Rga3,
            RgaHardwareVersion {
                raw: 0,
                major: 0,
                minor: 0,
            },
        );
        assert!(!(caps.copy || caps.fill || caps.resize || caps.csc));
        assert_eq!(caps.max_dimension, 0);
    }
}
