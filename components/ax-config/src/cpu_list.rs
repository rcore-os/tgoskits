use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

/// A list of logical CPU IDs in a build configuration.
///
/// The configuration accepts decimal CPU IDs and inclusive ranges such as
/// `"0,4-7"`. An empty string selects no CPUs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(transparent))]
pub struct LogicalCpuList(#[cfg_attr(feature = "schema", schemars(with = "String"))] u128);

impl LogicalCpuList {
    /// Returns the bitmap of selected logical CPUs.
    pub const fn mask(self) -> u128 {
        self.0
    }

    pub(crate) fn fits(self, cpu_capacity: usize) -> bool {
        cpu_capacity >= u128::BITS as usize || self.0 >> cpu_capacity == 0
    }
}

impl FromStr for LogicalCpuList {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const EXPECTED: &str = "a comma-separated list of CPU IDs or ranges within 0-127";
        let mut mask = 0;
        if !value.is_empty() {
            for item in value.split(',') {
                let (first, last) = item.split_once('-').unwrap_or((item, item));
                let first = first.parse::<u32>().map_err(|_| EXPECTED)?;
                let last = last.parse::<u32>().map_err(|_| EXPECTED)?;
                if first > last || last >= u128::BITS {
                    return Err(EXPECTED);
                }
                for cpu in first..=last {
                    mask |= 1_u128 << cpu;
                }
            }
        }
        Ok(Self(mask))
    }
}

impl fmt::Display for LogicalCpuList {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut bits = self.0;
        while bits != 0 {
            write!(output, "{}", bits.trailing_zeros())?;
            bits &= bits - 1;
            if bits != 0 {
                output.write_str(",")?;
            }
        }
        Ok(())
    }
}

impl Serialize for LogicalCpuList {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LogicalCpuList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}
