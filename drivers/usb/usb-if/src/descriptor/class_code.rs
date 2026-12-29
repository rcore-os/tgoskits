/// USB Device Class Codes as defined by USB-IF
/// https://www.usb.org/defined-class-codes
#[derive(Debug, Clone, Copy)]
pub enum Class {
    /// Use class information in the Interface Descriptors
    ClassInInterface,
    /// Audio device
    Audio,
    /// Communications and CDC Control
    Communication,
    /// HID (Human Interface Device)
    Hid,
    /// Physical device
    Physical,
    /// Still Imaging device
    StillImaging,
    /// Printer device
    Printer,
    /// Mass Storage device
    MassStorage,
    /// Hub device
    Hub(HubSpeed),
    /// CDC-Data
    CdcData,
    /// Smart Card device
    SmartCard,
    /// Content Security device
    ContentSecurity,
    /// Video device
    Video,
    /// Personal Healthcare device
    PersonalHealthcare,
    /// Audio/Video Devices
    AudioVideo(AudioVideoType),
    /// Billboard Device
    Billboard,
    /// USB Type-C Bridge Device
    TypeCBridge,
    /// USB Bulk Display Protocol Device
    BulkDisplayProtocol,
    /// MCTP over USB Protocol Endpoint Device
    MctpOverUsb(MctpType),
    /// I3C Device
    I3c,
    /// Diagnostic Device
    Diagnostic(DiagnosticType),
    /// Wireless Controller
    Wireless(WirelessType),
    /// Miscellaneous
    Miscellaneous(MiscellaneousType),
    /// Application Specific
    Application(ApplicationType),
    /// Vendor Specific
    Vendor,
    /// Unknown/Other class codes
    Unknown {
        /// Raw base class code (`bDeviceClass` or `bInterfaceClass`).
        class: u8,
        /// Raw subclass code (`bDeviceSubClass` or `bInterfaceSubClass`).
        subclass: u8,
        /// Raw protocol code (`bDeviceProtocol` or `bInterfaceProtocol`).
        protocol: u8,
    },
}

/// Transaction Translator configuration reported by a USB hub class code.
#[derive(Debug, Clone, Copy)]
pub enum HubSpeed {
    /// Full-speed hub with protocol value `0x00`.
    Full,
    /// High-speed hub with a single Transaction Translator (protocol `0x01`).
    HiSpeedSignalTT,
    /// High-speed hub with multiple Transaction Translators (protocol `0x02`).
    HiSpeedMultipleTTs,
    /// Hub class protocol value not recognized by this crate.
    Unknown,
}

/// Audio/Video Class subtype selected by the interface subclass code.
#[derive(Debug, Clone, Copy)]
pub enum AudioVideoType {
    /// Audio/Video Control interface.
    AvControl,
    /// Audio/Video Data interface carrying video streams.
    AvDataVideoStreaming,
    /// Audio/Video Data interface carrying audio streams.
    AvDataAudioStreaming,
}

/// MCTP over USB endpoint role selected by the class subclass code.
#[derive(Debug, Clone, Copy)]
pub enum MctpType {
    /// Management Controller endpoint.
    ManagementControllerEndpoint(MctpVersion),
    /// Host Interface endpoint.
    HostInterfaceEndpoint(MctpVersion),
}

/// MCTP protocol version carried by a Management Controller or Host Interface descriptor.
#[derive(Debug, Clone, Copy)]
pub enum MctpVersion {
    /// MCTP version 1.x.
    V1x,
    /// MCTP version 2.x.
    V2x,
}

/// Diagnostic Device subclass and protocol combination.
#[derive(Debug, Clone, Copy)]
pub enum DiagnosticType {
    /// USB 2.0 compliance test mode device.
    Usb2Compliance,
    /// Debug target capable of exchanging debug protocol traffic.
    DebugTarget(DebugProtocol),
    /// Trace source capable of exporting trace data.
    Trace(TraceProtocol),
    /// Design-for-X (DFx) diagnostic device.
    Dfx(DfxProtocol),
    /// Unrecognized diagnostic subclass and protocol pair.
    Unknown(u8, u8), // (subclass, protocol)
}

/// Protocol used by a USB debug target.
#[derive(Debug, Clone, Copy)]
pub enum DebugProtocol {
    /// Vendor-defined debug protocol.
    VendorDefined,
    /// GNU remote debug protocol.
    GnuRemoteDebug,
}

/// Protocol used by a USB trace source.
#[derive(Debug, Clone, Copy)]
pub enum TraceProtocol {
    /// Vendor-defined trace protocol.
    VendorDefined,
}

/// Protocol used by a USB DFx diagnostic device.
#[derive(Debug, Clone, Copy)]
pub enum DfxProtocol {
    /// Vendor-defined DFx protocol.
    VendorDefined,
}

/// Wireless Controller class subtype selected by subclass and protocol codes.
#[derive(Debug, Clone, Copy)]
pub enum WirelessType {
    /// Bluetooth programming interface.
    BluetoothProgramming,
    /// Ultra-Wideband (UWB) radio control interface.
    UwbRadioControl,
    /// Remote Network Driver Interface Specification (RNDIS) interface.
    RemoteNdis,
    /// Bluetooth AMP controller interface.
    BluetoothAmp,
    /// Host-side wireless adapter interface.
    HostWireAdapter(WireAdapterInterface),
    /// Device-side wireless adapter interface.
    DeviceWireAdapter(WireAdapterInterface),
}

/// Transport layout implemented by a wireless wire adapter.
#[derive(Debug, Clone, Copy)]
pub enum WireAdapterInterface {
    /// Separate control and data channels.
    ControlData,
    /// Isochronous data transport.
    Isochronous,
}

/// Miscellaneous class subtype selected by subclass and protocol codes.
#[derive(Debug, Clone, Copy)]
pub enum MiscellaneousType {
    /// Microsoft ActiveSync device.
    ActiveSync,
    /// Palm synchronization device.
    PalmSync,
    /// Interface Association Descriptor grouping multiple interfaces.
    InterfaceAssociation,
    /// Multifunction wire adapter.
    WireAdapterMultifunction,
    /// Cable-based association model.
    CableBasedAssociation,
    /// Remote NDIS networking interface.
    Rndis(RndisType),
    /// USB3 Vision camera interface.
    Usb3Vision(VisionInterface),
    /// Serial Test and Evaluation Protocol interface.
    Step(StepType),
    /// DVB Common Interface (CI) transport.
    DvbCi(DvbInterface),
}

/// Network framing used by a Remote NDIS (RNDIS) interface.
#[derive(Debug, Clone, Copy)]
pub enum RndisType {
    /// Ethernet framing.
    Ethernet,
    /// Wi-Fi framing.
    Wifi,
    /// WiMAX framing.
    Wimax,
    /// Wireless WAN framing.
    Wwan,
    /// Raw IPv4 packets.
    RawIpv4,
    /// Raw IPv6 packets.
    RawIpv6,
    /// GPRS cellular packet framing.
    Gprs,
}

/// USB3 Vision interface role.
#[derive(Debug, Clone, Copy)]
pub enum VisionInterface {
    /// Camera control channel.
    Control,
    /// Asynchronous event channel.
    Event,
    /// Image streaming channel.
    Streaming,
}

/// STEP class protocol variant.
#[derive(Debug, Clone, Copy)]
pub enum StepType {
    /// Standard STEP class protocol.
    Step,
    /// Raw STEP class protocol.
    StepRaw,
}

/// DVB Common Interface role selected by protocol code.
#[derive(Debug, Clone, Copy)]
pub enum DvbInterface {
    /// Command interface within an Interface Association Descriptor.
    CommandInIad,
    /// Command interface within a standalone interface.
    CommandInInterface,
    /// Media stream interface.
    MediaInInterface,
}

/// Application Specific class subtype.
#[derive(Debug, Clone, Copy)]
pub enum ApplicationType {
    /// Device Firmware Upgrade (DFU) interface.
    DeviceFirmwareUpgrade,
    /// IrDA bridge interface.
    IrdaBridge,
    /// Test and measurement interface.
    TestMeasurement(TestMeasurementType),
}

/// Test and Measurement class protocol variant.
#[derive(Debug, Clone, Copy)]
pub enum TestMeasurementType {
    /// Standard USBTMC protocol.
    Standard,
    /// USBTMC protocol with USB488 subclass extensions.
    Usb488Subclass,
}

impl Class {
    /// Maps raw USB class, subclass, and protocol codes to a [`Class`].
    ///
    /// Combinations not defined by the USB-IF class code table are preserved
    /// in [`Class::Unknown`].
    pub fn from_class_and_subclass(class: u8, subclass: u8, protocol: u8) -> Self {
        match (class, subclass, protocol) {
            // Base Class 00h - Use class information in Interface Descriptors
            (0x00, 0x00, 0x00) => Self::ClassInInterface,

            // Base Class 01h - Audio
            (0x01, ..) => Self::Audio,

            // Base Class 02h - Communications and CDC Control
            (0x02, ..) => Self::Communication,

            // Base Class 03h - HID
            (0x03, ..) => Self::Hid,

            // Base Class 05h - Physical
            (0x05, ..) => Self::Physical,

            // Base Class 06h - Still Imaging
            (0x06, 0x01, 0x01) => Self::StillImaging,

            // Base Class 07h - Printer
            (0x07, ..) => Self::Printer,

            // Base Class 08h - Mass Storage
            (0x08, ..) => Self::MassStorage,

            // Base Class 09h - Hub
            (0x09, _, 0x00) => Self::Hub(HubSpeed::Full),
            (0x09, _, 0x01) => Self::Hub(HubSpeed::HiSpeedSignalTT),
            (0x09, _, 0x02) => Self::Hub(HubSpeed::HiSpeedMultipleTTs),
            (0x09, ..) => Self::Hub(HubSpeed::Unknown),

            // Base Class 0Ah - CDC-Data
            (0x0A, ..) => Self::CdcData,

            // Base Class 0Bh - Smart Card
            (0x0B, ..) => Self::SmartCard,

            // Base Class 0Dh - Content Security
            (0x0D, ..) => Self::ContentSecurity,

            // Base Class 0Eh - Video
            (0x0E, ..) => Self::Video,

            // Base Class 0Fh - Personal Healthcare
            (0x0F, ..) => Self::PersonalHealthcare,

            // Base Class 10h - Audio/Video Devices
            (0x10, 0x01, _) => Self::AudioVideo(AudioVideoType::AvControl),
            (0x10, 0x02, _) => Self::AudioVideo(AudioVideoType::AvDataVideoStreaming),
            (0x10, 0x03, _) => Self::AudioVideo(AudioVideoType::AvDataAudioStreaming),

            // Base Class 11h - Billboard Device
            (0x11, ..) => Self::Billboard,

            // Base Class 12h - USB Type-C Bridge
            (0x12, ..) => Self::TypeCBridge,

            // Base Class 13h - USB Bulk Display Protocol
            (0x13, ..) => Self::BulkDisplayProtocol,

            // Base Class 14h - MCTP over USB
            (0x14, 0x00, 0x01) => {
                Self::MctpOverUsb(MctpType::ManagementControllerEndpoint(MctpVersion::V1x))
            }
            (0x14, 0x00, 0x02) => {
                Self::MctpOverUsb(MctpType::ManagementControllerEndpoint(MctpVersion::V2x))
            }
            (0x14, 0x01, 0x01) => {
                Self::MctpOverUsb(MctpType::HostInterfaceEndpoint(MctpVersion::V1x))
            }
            (0x14, 0x01, 0x02) => {
                Self::MctpOverUsb(MctpType::HostInterfaceEndpoint(MctpVersion::V2x))
            }

            // Base Class 3Ch - I3C Device
            (0x3C, ..) => Self::I3c,

            // Base Class DCh - Diagnostic Device
            (0xDC, 0x01, 0x01) => Self::Diagnostic(DiagnosticType::Usb2Compliance),
            (0xDC, 0x02, 0x00) => {
                Self::Diagnostic(DiagnosticType::DebugTarget(DebugProtocol::VendorDefined))
            }
            (0xDC, 0x02, 0x01) => {
                Self::Diagnostic(DiagnosticType::DebugTarget(DebugProtocol::GnuRemoteDebug))
            }
            (0xDC, 0x03, 0x01) => {
                Self::Diagnostic(DiagnosticType::Trace(TraceProtocol::VendorDefined))
            }
            (0xDC, 0x04, 0x01) => Self::Diagnostic(DiagnosticType::Dfx(DfxProtocol::VendorDefined)),
            (0xDC, subclass, protocol) => {
                Self::Diagnostic(DiagnosticType::Unknown(subclass, protocol))
            }

            // Base Class E0h - Wireless Controller
            (0xE0, 0x01, 0x01) => Self::Wireless(WirelessType::BluetoothProgramming),
            (0xE0, 0x01, 0x02) => Self::Wireless(WirelessType::UwbRadioControl),
            (0xE0, 0x01, 0x03) => Self::Wireless(WirelessType::RemoteNdis),
            (0xE0, 0x01, 0x04) => Self::Wireless(WirelessType::BluetoothAmp),
            (0xE0, 0x02, 0x01) => Self::Wireless(WirelessType::HostWireAdapter(
                WireAdapterInterface::ControlData,
            )),
            (0xE0, 0x02, 0x02) => Self::Wireless(WirelessType::DeviceWireAdapter(
                WireAdapterInterface::ControlData,
            )),
            (0xE0, 0x02, 0x03) => Self::Wireless(WirelessType::DeviceWireAdapter(
                WireAdapterInterface::Isochronous,
            )),

            // Base Class EFh - Miscellaneous
            (0xEF, 0x01, 0x01) => Self::Miscellaneous(MiscellaneousType::ActiveSync),
            (0xEF, 0x01, 0x02) => Self::Miscellaneous(MiscellaneousType::PalmSync),
            (0xEF, 0x02, 0x01) => Self::Miscellaneous(MiscellaneousType::InterfaceAssociation),
            (0xEF, 0x02, 0x02) => Self::Miscellaneous(MiscellaneousType::WireAdapterMultifunction),
            (0xEF, 0x03, 0x01) => Self::Miscellaneous(MiscellaneousType::CableBasedAssociation),
            (0xEF, 0x04, 0x01) => {
                Self::Miscellaneous(MiscellaneousType::Rndis(RndisType::Ethernet))
            }
            (0xEF, 0x04, 0x02) => Self::Miscellaneous(MiscellaneousType::Rndis(RndisType::Wifi)),
            (0xEF, 0x04, 0x03) => Self::Miscellaneous(MiscellaneousType::Rndis(RndisType::Wimax)),
            (0xEF, 0x04, 0x04) => Self::Miscellaneous(MiscellaneousType::Rndis(RndisType::Wwan)),
            (0xEF, 0x04, 0x05) => Self::Miscellaneous(MiscellaneousType::Rndis(RndisType::RawIpv4)),
            (0xEF, 0x04, 0x06) => Self::Miscellaneous(MiscellaneousType::Rndis(RndisType::RawIpv6)),
            (0xEF, 0x04, 0x07) => Self::Miscellaneous(MiscellaneousType::Rndis(RndisType::Gprs)),
            (0xEF, 0x05, 0x00) => {
                Self::Miscellaneous(MiscellaneousType::Usb3Vision(VisionInterface::Control))
            }
            (0xEF, 0x05, 0x01) => {
                Self::Miscellaneous(MiscellaneousType::Usb3Vision(VisionInterface::Event))
            }
            (0xEF, 0x05, 0x02) => {
                Self::Miscellaneous(MiscellaneousType::Usb3Vision(VisionInterface::Streaming))
            }
            (0xEF, 0x06, 0x01) => Self::Miscellaneous(MiscellaneousType::Step(StepType::Step)),
            (0xEF, 0x06, 0x02) => Self::Miscellaneous(MiscellaneousType::Step(StepType::StepRaw)),
            (0xEF, 0x07, 0x01) => {
                Self::Miscellaneous(MiscellaneousType::DvbCi(DvbInterface::CommandInIad))
            }
            (0xEF, 0x07, 0x02) => {
                Self::Miscellaneous(MiscellaneousType::DvbCi(DvbInterface::CommandInInterface))
            }
            (0xEF, 0x07, 0x03) => {
                Self::Miscellaneous(MiscellaneousType::DvbCi(DvbInterface::MediaInInterface))
            }

            // Base Class FEh - Application Specific
            (0xFE, 0x01, 0x01) => Self::Application(ApplicationType::DeviceFirmwareUpgrade),
            (0xFE, 0x02, 0x00) => Self::Application(ApplicationType::IrdaBridge),
            (0xFE, 0x03, 0x00) => Self::Application(ApplicationType::TestMeasurement(
                TestMeasurementType::Standard,
            )),
            (0xFE, 0x03, 0x01) => Self::Application(ApplicationType::TestMeasurement(
                TestMeasurementType::Usb488Subclass,
            )),

            // Base Class FFh - Vendor Specific
            (0xFF, ..) => Self::Vendor,

            _ => Self::Unknown {
                class,
                subclass,
                protocol,
            },
        }
    }
}
