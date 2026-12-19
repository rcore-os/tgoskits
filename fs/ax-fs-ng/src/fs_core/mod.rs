mod context;
mod mutation;
pub(crate) mod walk;

pub use context::*;
#[cfg(feature = "vfs")]
pub use mutation::RenameObservation;
#[cfg(feature = "vfs")]
pub use walk::FollowTarget;
pub use walk::{DefaultLinkResolver, LinkResolver, ResolveFlags};
pub(crate) use walk::{PreparedPath, WalkIntent, WalkTarget};

pub use crate::file::*;
