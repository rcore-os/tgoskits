//! Extent tree node parsing and update helpers.

use alloc::{vec, vec::*};

use crate::{blockdev::*, bmalloc::AbsoluteBN, disknode::*, endian::*, error::*, ext4::*};

mod convert;
mod credits;
mod insert;
mod node;
mod parse;
mod remove;
mod root;
mod split;
#[cfg(kani)]
mod verification;

pub(crate) use credits::extent_split_transaction_credits;
pub use node::ExtentNode;
pub(crate) use parse::ExtentTreeItem;
pub use parse::{ExtentBlockMapping, ExtentRun};
pub use root::ExtentTree;
