//! Operations implemented by each hardware generation.
use crate::{RgaHardwareVersion, RgaVersion};

#[derive(Debug, Clone, Copy)]
pub struct CoreCapabilities {
    pub generation: RgaVersion,
    pub version: RgaHardwareVersion,
    pub max_dimension: u32,
    pub copy: bool,
    pub fill: bool,
    /// Resize (crop + scale) via hardware scaler. RGA2 only; RGA3 skeleton does not expose it.
    pub resize: bool,
    /// Colour-space conversion (YUV↔RGB). RGA2 only; RGA3 skeleton does not expose it.
    pub csc: bool,
}

impl CoreCapabilities {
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
