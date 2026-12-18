/// Fails the current test unless `cond` is true.
///
/// An optional format string and arguments are printed when the assertion fails.
/// The macro expands to an early return of [`crate::AxTestResult::Failed`], so
/// callers must use it inside a function returning [`crate::AxTestResult`].
#[macro_export]
macro_rules! ax_assert {
    ($cond:expr $(,)?) => {
        if !$cond {
            return $crate::AxTestResult::Failed;
        }
    };
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            $crate::axtest_println!(
                "assertion failed: {}",
                core::format_args!($($arg)+)
            );
            return $crate::AxTestResult::Failed;
        }
    };
}

/// Fails the current test unless `left == right`, printing both debug values.
///
/// Each operand is evaluated once. An optional format string adds context to
/// the failure message. The macro returns [`crate::AxTestResult::Failed`].
#[macro_export]
macro_rules! ax_assert_eq {
    ($left:expr, $right:expr $(,)?) => {
        match (&$left, &$right) {
            (left_val, right_val) => {
                if !(*left_val == *right_val) {
                    $crate::axtest_println!(
                        "assertion `left == right` failed\n  left: {left_val:?}\n right: {right_val:?}"
                    );
                    return $crate::AxTestResult::Failed;
                }
            }
        }
    };
    ($left:expr, $right:expr, $($arg:tt)+) => {
        match (&$left, &$right) {
            (left_val, right_val) => {
                if !(*left_val == *right_val) {
                    $crate::axtest_println!(
                        "assertion `left == right` failed: {}\n  left: {left_val:?}\n right: {right_val:?}",
                        core::format_args!($($arg)+)
                    );
                    return $crate::AxTestResult::Failed;
                }
            }
        }
    };
}

/// Fails the current test if `left == right`, printing both debug values.
///
/// Each operand is evaluated once. An optional format string adds context to
/// the failure message. The macro returns [`crate::AxTestResult::Failed`].
#[macro_export]
macro_rules! ax_assert_ne {
    ($left:expr, $right:expr $(,)?) => {
        match (&$left, &$right) {
            (left_val, right_val) => {
                if *left_val == *right_val {
                    $crate::axtest_println!(
                        "assertion `left != right` failed\n  left: {left_val:?}\n right: {right_val:?}"
                    );
                    return $crate::AxTestResult::Failed;
                }
            }
        }
    };
    ($left:expr, $right:expr, $($arg:tt)+) => {
        match (&$left, &$right) {
            (left_val, right_val) => {
                if *left_val == *right_val {
                    $crate::axtest_println!(
                        "assertion `left != right` failed: {}\n  left: {left_val:?}\n right: {right_val:?}",
                        core::format_args!($($arg)+)
                    );
                    return $crate::AxTestResult::Failed;
                }
            }
        }
    };
}
