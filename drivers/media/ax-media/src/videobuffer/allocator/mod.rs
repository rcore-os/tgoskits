//! 内存分配策略——[`VbMemOps`]（对应 Linux 的 `struct vb2_mem_ops`）及其后端。

use alloc::{sync::Arc, vec::Vec};
use core::any::Any;

use crate::{V4l2Error, videobuffer::buf::MemPlane};

/// 内存分配策略：VbPool 通过它分配/释放缓冲平面，不依赖具体后端。
pub trait VbMemOps: Send + Sync {
    /// Allocates one buffer plane for each byte size in `sizes`.
    ///
    /// The returned plane handles correspond one-to-one with `sizes` in order
    /// and remain owned by the caller until passed to [`Self::release`].
    /// Returns an allocation or argument error without leaking partial work.
    fn alloc(&self, sizes: &[u32]) -> Result<Vec<MemPlane>, V4l2Error>;
    /// Releases all planes previously returned by [`Self::alloc`].
    ///
    /// Callers must ensure that no live frame access or mapping retains the
    /// planes when this method is called.
    fn release(&self, planes: &[MemPlane]);
    /// Returns the physical page addresses backing `plane` together with an
    /// ownership guard that keeps those pages allocated while mapped.
    ///
    /// Returns `None` when the plane cannot be represented as mappable pages.
    fn mmap(&self, plane: &MemPlane) -> Option<(Vec<usize>, Arc<dyn Any + Send + Sync>)>;
}
