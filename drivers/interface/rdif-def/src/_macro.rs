/// Defines a transparent newtype around `$target`.
///
/// The generated type implements conversions in both directions and exposes a
/// `raw` accessor. An optional documentation attribute in `$(#[$doc:meta])*`
/// documents the generated type, while `$debug` is the format string used by
/// its `Debug` implementation with the inner value as the argument.
#[macro_export]
macro_rules! custom_type {
    ($(#[$doc:meta])*, $name:ident, $target:ty, $debug: expr) => {
        #[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        #[repr(transparent)]
        $(#[$doc])*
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
                write!(f, $debug, self.0)
            }
        }

        impl $name {
            #[doc = concat!("Returns the underlying `", stringify!($target), "` value.")]
            pub fn raw(&self) -> $target {
                self.0
            }
        }
    };

    ($name:ident, $target:ty, $debug: expr) => {
        $crate::custom_type!(#[doc=""], $name, $target, "{:?}");
    };

    ($name:ident, $target:ty) => {
        $crate::custom_type!($name, $target, "{:?}")
    };


}
