//! `try_update` 兼容层。
//!
//! 本工具链把 `core::sync::atomic::Atomic::fetch_update` 改名为 `try_update`；
//! `portable-atomic` 仍只有 `fetch_update`。RV32 上 64 位原子来自 `portable-atomic`，
//! 这里补一个同名方法，使调用点无需区分底层类型。

use core::sync::atomic::Ordering;

use portable_atomic::AtomicU64;

pub(crate) trait AtomicTryUpdate {
    /// 与 `core` 新版 `try_update` 参数一致：成功顺序、失败顺序。
    fn try_update<F>(&self, set_order: Ordering, fetch_order: Ordering, f: F) -> Result<u64, u64>
    where
        F: FnMut(u64) -> Option<u64>;
}

impl AtomicTryUpdate for AtomicU64 {
    fn try_update<F>(&self, set_order: Ordering, fetch_order: Ordering, mut f: F) -> Result<u64, u64>
    where
        F: FnMut(u64) -> Option<u64>,
    {
        // 与 fetch_update 相同的 CAS 算法，避免依赖具体实现的方法解析。
        let mut prev = self.load(fetch_order);
        loop {
            match f(prev) {
                Some(next) => match self.compare_exchange_weak(prev, next, set_order, fetch_order) {
                    Ok(_) => return Ok(prev),
                    Err(next_prev) => prev = next_prev,
                },
                None => return Err(prev),
            }
        }
    }
}
