/// Defines a driver type that wraps a boxed trait object.
///
/// $name: driver name
///
/// $tr: driver trait path
#[macro_export]
macro_rules! def_driver {
    ($name:ident, $tr:path) => {
        $crate::paste! {
            #[doc = concat!(
                "Module containing the type-erased `",
                stringify!($name),
                "` driver wrapper."
            )]
            pub mod [<$name:lower>]{
                use super::*;
                #[doc = concat!(
                    "Type-erased wrapper around a boxed implementation of `",
                    stringify!($tr),
                    "`."
                )]
                pub struct $name(alloc::boxed::Box<dyn $tr>);

                impl $name {
                    #[doc = concat!(
                        "Wraps `driver` in a type-erased `",
                        stringify!($name),
                        "`."
                    )]
                    pub fn new<T: $tr>(driver: T) -> Self {
                        Self(alloc::boxed::Box::new(driver))
                    }

                    /// Returns a shared reference to the wrapped driver when its
                    /// concrete type is `T`, or `None` otherwise.
                    pub fn typed_ref<T: $tr>(&self) -> Option<&T> {
                        self.raw_any()?.downcast_ref()
                    }

                    /// Returns a mutable reference to the wrapped driver when its
                    /// concrete type is `T`, or `None` otherwise.
                    pub fn typed_mut<T: $tr>(&mut self) -> Option<&mut T> {
                        self.raw_any_mut()?.downcast_mut()
                    }
                }

                impl $crate::DriverGeneric for $name {
                    fn name(&self) -> &str {
                        self.0.name()
                    }

                    fn raw_any(&self) -> Option<&dyn core::any::Any> {
                        Some( self.0.as_ref() as &dyn core::any::Any )
                    }

                    fn raw_any_mut(&mut self) -> Option<&mut dyn core::any::Any> {
                        Some( self.0.as_mut() as &mut dyn core::any::Any )
                    }
                }

                impl core::ops::Deref for $name {
                    type Target = dyn $tr;

                    fn deref(&self) -> &Self::Target {
                        self.0.as_ref()
                    }
                }

                impl core::ops::DerefMut for $name {
                    fn deref_mut(&mut self) -> &mut Self::Target {
                        self.0.as_mut()
                    }
                }
            }
            pub use [<$name:lower>]::$name;
        }
    };
}
