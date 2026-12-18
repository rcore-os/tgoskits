use alloc::{string::String, vec::Vec};
use core::num::NonZero;

use crate::transfer::Direction;

mod class_code;
mod lang_id;
mod parser;

pub use class_code::*;
pub use lang_id::*;
pub use parser::decode_string_descriptor;

/// USB descriptor type code carried in the second byte of a descriptor.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorType(#[doc = "Raw USB descriptor type code (`bDescriptorType`)."] pub u8);

impl DescriptorType {
    /// Device descriptor (`0x01`).
    pub const DEVICE: Self = Self(0x01);
    /// Configuration descriptor (`0x02`).
    pub const CONFIGURATION: Self = Self(0x02);
    /// String descriptor (`0x03`).
    pub const STRING: Self = Self(0x03);
    /// Interface descriptor (`0x04`).
    pub const INTERFACE: Self = Self(0x04);
    /// Endpoint descriptor (`0x05`).
    pub const ENDPOINT: Self = Self(0x05);
    /// Class-specific interface descriptor (`0x24`).
    pub const CLASS_SPECIFIC_INTERFACE: Self = Self(0x24);
    /// Class-specific endpoint descriptor (`0x25`).
    pub const CLASS_SPECIFIC_ENDPOINT: Self = Self(0x25);
    // Reserved 6
    // Reserved 7
    /// Interface power descriptor (`0x08`).
    pub const INTERFACE_POWER: Self = Self(0x08);
    /// On-The-Go descriptor (`0x09`).
    pub const OTG: Self = Self(0x09);
    /// Debug descriptor (`0x0A`).
    pub const DEBUG: Self = Self(0x0A);
    /// Interface Association Descriptor (`0x0B`).
    pub const INTERFACE_ASSOCIATION: Self = Self(0x0B);
    /// Binary Device Object Store descriptor (`0x0F`).
    pub const BOS: Self = Self(0x0F);
    /// Device capability descriptor nested in a BOS (`0x10`).
    pub const DEVICE_CAPABILITY: Self = Self(0x10);
    /// SuperSpeed USB endpoint companion descriptor (`0x30`).
    pub const SUPERSPEED_USB_ENDPOINT_COMPANION: Self = Self(0x30);
    /// SuperSpeedPlus isochronous endpoint companion descriptor (`0x31`).
    pub const SUPERSPEEDPLUS_ISOCHRONOUS_ENDPOINT_COMPANION: Self = Self(0x31);
    /// Hub class descriptor (`0x29`).
    pub const HUB: Self = Self(0x29);
}

impl From<u8> for DescriptorType {
    fn from(value: u8) -> Self {
        Self(value)
    }
}

impl From<DescriptorType> for u8 {
    fn from(desc_type: DescriptorType) -> Self {
        desc_type.0
    }
}

/// Common device descriptor prefix read before the full 18-byte descriptor.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct DeviceDescriptorBase {
    /// Size of the device descriptor in bytes (`bLength`).
    pub length: u8,
    /// Descriptor type code, normally [`DescriptorType::DEVICE`] (`0x01`).
    pub descriptor_type: u8,
    /// USB specification release in binary-coded decimal, such as `0x0200` for USB 2.0.
    pub usb_version: u16,
    /// Device class code (`bDeviceClass`), or `0x00` when defined by interfaces.
    pub class: u8,
    /// Device subclass code (`bDeviceSubClass`).
    pub subclass: u8,
    /// Device protocol code (`bDeviceProtocol`).
    pub protocol: u8,
    /// Maximum packet size for endpoint zero in bytes (`bMaxPacketSize0`).
    pub max_packet_size_0: u8,
}

impl DeviceDescriptorBase {
    /// Decodes the raw class, subclass, and protocol fields into a [`Class`].
    pub fn class(&self) -> Class {
        Class::from_class_and_subclass(self.class, self.subclass, self.protocol)
    }
}

/// Parsed USB device descriptor.
#[derive(Debug, Clone)]
pub struct DeviceDescriptor {
    /// USB specification release in binary-coded decimal (`bcdUSB`).
    pub usb_version: u16,
    /// Device class code (`bDeviceClass`).
    pub class: u8,
    /// Device subclass code (`bDeviceSubClass`).
    pub subclass: u8,
    /// Device protocol code (`bDeviceProtocol`).
    pub protocol: u8,
    /// Maximum packet size for endpoint zero in bytes (`bMaxPacketSize0`).
    pub max_packet_size_0: u8,
    /// USB-IF assigned vendor identifier (`idVendor`).
    pub vendor_id: u16,
    /// Manufacturer-assigned product identifier (`idProduct`).
    pub product_id: u16,
    /// Device release number in binary-coded decimal (`bcdDevice`).
    pub device_version: u16,
    /// String descriptor index for the manufacturer, or `None` if absent.
    pub manufacturer_string_index: Option<NonZero<u8>>,
    /// String descriptor index for the product, or `None` if absent.
    pub product_string_index: Option<NonZero<u8>>,
    /// String descriptor index for the serial number, or `None` if absent.
    pub serial_number_string_index: Option<NonZero<u8>>,
    /// Number of configurations supported by the device (`bNumConfigurations`).
    pub num_configurations: u8,
}

impl DeviceDescriptor {
    /// Parses a device descriptor from `data`.
    ///
    /// Returns `None` when the buffer is shorter than [`Self::LEN`], has an
    /// invalid `bLength`, or does not contain a device descriptor.
    pub fn parse(data: &[u8]) -> Option<Self> {
        parser::DeviceDescriptor::new(data).map(Into::into)
    }

    /// Fixed size in bytes of a USB device descriptor.
    pub const LEN: usize = 18;

    /// Decodes the device class, subclass, and protocol fields into a [`Class`].
    pub fn class(&self) -> Class {
        Class::from_class_and_subclass(self.class, self.subclass, self.protocol)
    }
}

/// Parsed descriptor for one alternate setting of a USB interface.
#[derive(Debug, Clone)]
pub struct InterfaceDescriptor {
    /// Interface identifier (`bInterfaceNumber`).
    pub interface_number: u8,
    /// Alternate setting selector (`bAlternateSetting`) within the interface.
    pub alternate_setting: u8,
    /// Interface class code (`bInterfaceClass`).
    pub class: u8,
    /// Interface subclass code (`bInterfaceSubClass`).
    pub subclass: u8,
    /// Interface protocol code (`bInterfaceProtocol`).
    pub protocol: u8,
    /// String descriptor index for this interface, or `None` if absent.
    pub string_index: Option<NonZero<u8>>,
    /// Resolved interface string, when supplied by a higher-level descriptor loader.
    pub string: Option<String>,
    /// Number of endpoints in this alternate setting (`bNumEndpoints`).
    pub num_endpoints: u8,
    /// Endpoint descriptors belonging to this alternate setting.
    pub endpoints: Vec<EndpointDescriptor>,
}

impl InterfaceDescriptor {
    /// Decodes the interface class, subclass, and protocol fields into a [`Class`].
    pub fn class(&self) -> Class {
        Class::from_class_and_subclass(self.class, self.subclass, self.protocol)
    }
}

/// Endpoint type.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum EndpointType {
    /// Control endpoint.
    Control     = 0,

    /// Isochronous endpoint.
    Isochronous = 1,

    /// Bulk endpoint.
    Bulk        = 2,

    /// Interrupt endpoint.
    Interrupt   = 3,
}

/// Parsed USB endpoint descriptor.
#[derive(Debug, Clone)]
pub struct EndpointDescriptor {
    /// Raw endpoint address (`bEndpointAddress`): endpoint number in bits 3:0
    /// and transfer direction in bit 7.
    pub address: u8,
    /// Maximum packet payload size in bytes from the low 11 bits of `wMaxPacketSize`.
    pub max_packet_size: u16,
    /// Transfer scheduling type encoded in `bmAttributes` bits 1:0.
    pub transfer_type: EndpointType,
    /// Direction derived from bit 7 of `address`.
    pub direction: Direction,
    /// Number of transactions per microframe (`1`, `2`, or `3`) on high-speed
    /// isochronous or interrupt endpoints.
    pub packets_per_microframe: usize,
    /// Polling interval from `bInterval`; its units depend on endpoint speed and type.
    pub interval: u8,
}

impl EndpointDescriptor {
    /// Computes the xHCI Device Context Index (`DCI`) for this endpoint.
    ///
    /// The index is `endpoint_number * 2` plus the IN direction bit; control
    /// endpoints always resolve to DCI 1.
    pub fn dci(&self) -> u8 {
        // DCI = (endpoint_number * 2) + direction
        // Control endpoint always has DCI 1
        let endpoint_number = self.address & 0x0F; // Extract endpoint number (low 4 bits)
        (endpoint_number * 2)
            + match self.transfer_type {
                EndpointType::Control => 1, // Control endpoint always has DCI 1
                _ => {
                    if self.direction == Direction::In {
                        1
                    } else {
                        0
                    }
                }
            }
    }
}

/// All alternate-setting descriptors grouped under one interface number.
#[derive(Debug, Clone)]
pub struct InterfaceDescriptors {
    /// Interface identifier shared by every descriptor in `alt_settings`.
    pub interface_number: u8,
    /// Alternate-setting descriptors for the interface, in descriptor order.
    pub alt_settings: Vec<InterfaceDescriptor>,
}

impl InterfaceDescriptors {
    /// Returns a clone of the first alternate setting.
    ///
    /// # Panics
    ///
    /// Panics if `alt_settings` is empty.
    pub fn first_alt_setting(&self) -> InterfaceDescriptor {
        self.alt_settings.first().cloned().unwrap()
    }
}

/// Parsed USB configuration descriptor and its interface hierarchy.
#[derive(Debug, Clone)]
pub struct ConfigurationDescriptor {
    /// Number of interfaces in this configuration (`bNumInterfaces`).
    pub num_interfaces: u8,
    /// Configuration selector passed to `SET_CONFIGURATION` (`bConfigurationValue`).
    pub configuration_value: u8,
    /// Raw configuration attributes (`bmAttributes`), including self-powered and
    /// remote-wakeup flags.
    pub attributes: u8,
    /// Raw maximum bus-power field (`bMaxPower`): 2 mA units for USB 2.0 and
    /// 8 mA units for USB 3.x.
    pub max_power: u8,
    /// String descriptor index for this configuration, or `None` if absent.
    pub string_index: Option<NonZero<u8>>,
    /// Resolved configuration string, when supplied by a higher-level loader.
    pub string: Option<String>,
    /// Interfaces in this configuration, grouped by interface number.
    pub interfaces: Vec<InterfaceDescriptors>,
    /// Complete raw configuration descriptor bytes, including trailing descriptors.
    pub raw: Vec<u8>,
}

impl ConfigurationDescriptor {
    /// Parses a configuration descriptor and its trailing descriptors from `data`.
    ///
    /// Returns `None` when the buffer is too short, the type is not
    /// [`DescriptorType::CONFIGURATION`], or `wTotalLength` is invalid.
    pub fn parse(data: &[u8]) -> Option<Self> {
        parser::ConfigurationDescriptor::new(data).map(Into::into)
    }

    /// Fixed size in bytes of the configuration descriptor header.
    pub const LEN: usize = 9;
}

impl From<parser::DeviceDescriptor> for DeviceDescriptor {
    fn from(desc: parser::DeviceDescriptor) -> Self {
        DeviceDescriptor {
            usb_version: desc.usb_version(),
            class: desc.class(),
            subclass: desc.subclass(),
            protocol: desc.protocol(),
            max_packet_size_0: desc.max_packet_size_0(),
            vendor_id: desc.vendor_id(),
            product_id: desc.product_id(),
            device_version: desc.device_version(),
            manufacturer_string_index: desc.manufacturer_string_index(),
            product_string_index: desc.product_string_index(),
            serial_number_string_index: desc.serial_number_string_index(),
            num_configurations: desc.num_configurations(),
        }
    }
}

impl From<parser::EndpointDescriptor<'_>> for EndpointDescriptor {
    fn from(desc: parser::EndpointDescriptor) -> Self {
        EndpointDescriptor {
            address: desc.address(),
            max_packet_size: desc.max_packet_size() as _,
            direction: desc.direction(),
            transfer_type: desc.transfer_type(),
            packets_per_microframe: desc.packets_per_microframe() as usize,
            interval: desc.interval(),
        }
    }
}

impl From<parser::ConfigurationDescriptor<'_>> for ConfigurationDescriptor {
    fn from(desc: parser::ConfigurationDescriptor) -> Self {
        ConfigurationDescriptor {
            num_interfaces: desc.num_interfaces(),
            configuration_value: desc.configuration_value(),
            attributes: desc.attributes(),
            max_power: desc.max_power(),
            string_index: desc.string_index(),
            interfaces: desc.interfaces().map(InterfaceDescriptors::from).collect(),
            string: None,
            raw: desc.as_bytes().to_vec(),
        }
    }
}

impl From<parser::InterfaceDescriptor<'_>> for InterfaceDescriptor {
    fn from(desc: parser::InterfaceDescriptor) -> Self {
        InterfaceDescriptor {
            interface_number: desc.interface_number(),
            alternate_setting: desc.alternate_setting(),
            class: desc.class(),
            subclass: desc.subclass(),
            protocol: desc.protocol(),
            string_index: desc.string_index(),
            num_endpoints: desc.num_endpoints(),
            endpoints: desc.endpoints().map(EndpointDescriptor::from).collect(),
            string: None,
        }
    }
}

impl From<parser::InterfaceDescriptors<'_>> for InterfaceDescriptors {
    fn from(desc: parser::InterfaceDescriptors) -> Self {
        InterfaceDescriptors {
            interface_number: desc.interface_number(),
            alt_settings: desc.alt_settings().map(InterfaceDescriptor::from).collect(),
        }
    }
}
