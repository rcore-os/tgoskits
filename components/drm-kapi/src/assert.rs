// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//
// Linux assertion semantics for the source-order DRM translations. In
// particular, GEM_BUG_ON is not erased: a violated source invariant panics.

/// Linux lockdep assertions compile to no-ops in the recorded reference kernel
/// configuration (`CONFIG_LOCKDEP=n`). If this compatibility layer is ever
/// built against a configuration with lockdep enabled, failing loudly is safer
/// than silently claiming that lock ownership was checked.
#[inline]
pub fn lockdep_assert_held<T: ?Sized>(_lock: &T) {
    if crate::config::CONFIG_LOCKDEP {
        panic!("CONFIG_LOCKDEP enabled but LinuxKPI lock ownership tracking is not implemented");
    }
}

#[inline]
/// Asserts that `lock` is not held when lockdep tracking is enabled.
///
/// Lockdep tracking is not implemented in this compatibility layer, so this
/// function panics rather than reporting an unchecked lock state when
/// `CONFIG_LOCKDEP` is enabled. With lockdep disabled it is a no-op.
pub fn lockdep_assert_not_held<T: ?Sized>(_lock: &T) {
    if crate::config::CONFIG_LOCKDEP {
        panic!("CONFIG_LOCKDEP enabled but LinuxKPI lock ownership tracking is not implemented");
    }
}

#[inline]
/// Asserts that `lock` is held exactly once when lockdep is enabled.
///
/// This delegates to [`lockdep_assert_held`] because ownership tracking is not
/// implemented; it panics if lockdep is configured on.
pub fn lockdep_assert_held_once<T: ?Sized>(lock: &T) {
    lockdep_assert_held(lock);
}

#[inline]
/// Asserts that `lock` is held for writing when lockdep is enabled.
///
/// This delegates to [`lockdep_assert_held`] because read/write ownership
/// tracking is not implemented; it panics if lockdep is configured on.
pub fn lockdep_assert_held_write<T: ?Sized>(lock: &T) {
    lockdep_assert_held(lock);
}

/// Runtime equivalent of Linux `WARN_ON`: evaluate once, report the source
/// location when true, and return the condition to preserve the C macro's
/// expression semantics.
#[track_caller]
pub fn warn_on(condition: bool) -> bool {
    if condition {
        let location = core::panic::Location::caller();
        log::warn!("drm WARN_ON at {}:{}", location.file(), location.line());
    }
    condition
}

/// `missing_case()` reports unsupported switch values without changing
/// control flow, as the Linux helper does.
pub fn missing_case<T: core::fmt::Display>(value: T) {
    let location = core::panic::Location::caller();
    log::warn!(
        "drm missing_case({}) at {}:{}",
        value,
        location.file(),
        location.line()
    );
}

#[macro_export]
/// Panics when `$condition` evaluates to true.
///
/// The condition is evaluated exactly once and the panic message includes the
/// condition text and source location.
macro_rules! BUG_ON {
    ($condition:expr $(,)?) => {{
        let __condition = $condition;
        if __condition {
            panic!(
                "Linux BUG_ON({}) at {}:{}",
                stringify!($condition),
                file!(),
                line!()
            );
        }
    }};
}

#[macro_export]
/// Unconditionally panics with the caller's source location.
macro_rules! BUG {
    () => {{ panic!("Linux BUG at {}:{}", file!(), line!()) }};
}

#[macro_export]
/// Logs a warning with the condition and source location when it is true.
///
/// The condition is evaluated once and its boolean value is returned, matching
/// Linux `WARN_ON` expression semantics.
macro_rules! WARN_ON {
    ($condition:expr $(,)?) => {{
        let __condition = $condition;
        if __condition {
            log::warn!(
                "drm WARN_ON({}) at {}:{}",
                stringify!($condition),
                file!(),
                line!()
            );
        }
        __condition
    }};
}

#[macro_export]
/// Logs a condition warning at most once for the expansion site.
///
/// The condition is evaluated on every call and returned, while the warning is
/// emitted only on the first true evaluation recorded by this macro site.
macro_rules! WARN_ON_ONCE {
    ($condition:expr $(,)?) => {{
        static __WARNED: core::sync::atomic::AtomicBool =
            core::sync::atomic::AtomicBool::new(false);
        let __condition = $condition;
        if __condition && !__WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            log::warn!(
                "drm WARN_ON_ONCE({}) at {}:{}",
                stringify!($condition),
                file!(),
                line!()
            );
        }
        __condition
    }};
}

#[macro_export]
/// Logs a formatted message once when `$condition` first evaluates to true.
///
/// The condition is always evaluated and returned. The format arguments are
/// evaluated only when the condition is true and the warning has not yet been
/// emitted for this expansion site.
macro_rules! WARN_ONCE {
    ($condition:expr, $format:expr $(, $argument:expr)* $(,)?) => {{
        static __WARNED: core::sync::atomic::AtomicBool =
            core::sync::atomic::AtomicBool::new(false);
        let __condition = $condition;
        if __condition && !__WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
            let __message = alloc::format!($format $(, $argument)*);
            $crate::print::drm_log_at(
                $crate::print::DrmLogLevel::Warn,
                "drm WARN_ONCE",
                file!(),
                line!(),
                &__message,
            );
        }
        __condition
    }};
}

#[macro_export]
/// Logs a warning for `$device` and returns the condition value.
///
/// Both expressions are evaluated exactly once. The device expression is kept
/// for source compatibility and may be used for side effects, but the warning
/// currently contains only the source location.
macro_rules! drm_WARN_ON {
    ($device:expr, $condition:expr $(,)?) => {{
        let __device = $device;
        let _ = __device;
        let __condition = $condition;
        if __condition {
            log::warn!("drm_WARN_ON at {}:{}", file!(), line!());
        }
        __condition
    }};
}

#[macro_export]
/// Reports an unsupported switch value through [`missing_case`].
macro_rules! missing_case {
    ($value:expr $(,)?) => {{ $crate::assert::missing_case($value) }};
}

#[macro_export]
/// Checks that a lock is held when lockdep is enabled.
///
/// Forwards a reference to the expression to [`lockdep_assert_held`].
macro_rules! lockdep_assert_held {
    ($lock:expr $(,)?) => {{ $crate::assert::lockdep_assert_held(&$lock) }};
}

#[macro_export]
/// Checks that a lock is not held when lockdep is enabled.
///
/// Forwards a reference to the expression to [`lockdep_assert_not_held`].
macro_rules! lockdep_assert_not_held {
    ($lock:expr $(,)?) => {{ $crate::assert::lockdep_assert_not_held(&$lock) }};
}
