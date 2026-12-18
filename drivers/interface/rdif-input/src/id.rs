/// Evdev-compatible bus, vendor, product, and version identifier.
#[repr(C)]
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct InputDeviceId {
    /// Bus type ID on which the device is attached (`BUS_*`).
    pub bus_type: u16,
    /// Vendor identifier, commonly a 16-bit bus vendor ID.
    pub vendor: u16,
    /// Product identifier assigned by the vendor.
    pub product: u16,
    /// Device version or revision identifier.
    pub version: u16,
}
