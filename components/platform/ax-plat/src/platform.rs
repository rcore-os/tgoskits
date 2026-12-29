//! Platform identity information.

/// Platform identity interface.
#[trait_ffi::def_extern_trait(mod_path = "platform", gen_caller)]
pub trait PlatformInfoIf {
    /// Returns the platform name.
    fn platform_name() -> &'static str;
}
