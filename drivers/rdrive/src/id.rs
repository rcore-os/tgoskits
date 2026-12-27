/// Defines a transparent typed identifier with conversion and debug support.
///
/// The generated `$name` type wraps `$target`, implements `Default`, `Clone`,
/// `Copy`, ordering and equality traits, and provides `From` conversions in
/// both directions as well as a `Debug` implementation delegated to `$target`.
#[macro_export]
macro_rules! custom_id {
    ($name:ident, $target:ty) => {
        #[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        #[repr(transparent)]
        /// Transparent typed identifier wrapping an integer value.
        ///
        /// Use `From` to wrap or unwrap the underlying value; equality and
        /// ordering compare the wrapped value.
        pub struct $name($target);

        impl From<$target> for $name {
            fn from(value: $target) -> Self {
                Self(value)
            }
        }

        impl From<$name> for $target {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                write!(f, "{:?}", self.0)
            }
        }
    };
}
