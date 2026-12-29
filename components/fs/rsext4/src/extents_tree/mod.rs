//! Extent tree node parsing and update helpers.

use alloc::{vec, vec::*};

use crate::{blockdev::*, bmalloc::AbsoluteBN, disknode::*, endian::*, error::*, ext4::*};

#[cfg(verus_only)]
mod collect_verification;
mod convert;
#[cfg(verus_only)]
mod coverage;
mod credits;
mod insert;
#[cfg(verus_only)]
mod merge_verification;
mod node;
mod parse;
#[cfg(test)]
mod reader_tests;
#[cfg(verus_only)]
mod reader_witnesses;
mod remove;
mod root;
mod split;
#[cfg(feature = "verus")]
mod verification;
#[cfg(verus_only)]
mod verification_witnesses;

#[cfg(verus_only)]
pub(crate) use convert::SplitMode;
pub(crate) use credits::extent_split_transaction_credits;
pub use node::ExtentNode;
pub use parse::{ExtentBlockMapping, ExtentRun};
pub use root::ExtentTree;
