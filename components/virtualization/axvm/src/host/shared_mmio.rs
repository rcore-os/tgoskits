//! Portable mediation for physical MMIO providers shared with a guest.
//!
//! A shared provider publishes its own register window through
//! `rdif_clk::ClockMmioGrant`. The grant is the only party that bounds guest
//! accesses and applies the provider write restrictions; this module only turns
//! a guest aperture into the grant frame and reports provider errors.

use std::{boxed::Box, string::String, sync::Arc, vec};

use axdevice_base::{
    AccessWidth, BusKind, Device, DeviceAccess, DeviceContext, DeviceError, Resource,
};
use rdif_clk::{ClockMmioGrant, RegisterWidth};

/// Register access that stays inside one clock provider's narrowed window.
pub(crate) struct OwnerClockWindow {
    grant: ClockMmioGrant,
}

impl OwnerClockWindow {
    pub(crate) fn new(grant: ClockMmioGrant) -> Self {
        Self { grant }
    }

    fn checked_offset(&self, offset: usize, width: AccessWidth) -> Result<(), DeviceError> {
        let size = width.size();
        offset
            .checked_add(size)
            .filter(|end| *end <= self.grant.length())
            .ok_or_else(|| self.out_of_range(offset))?;
        Ok(())
    }

    fn out_of_range(&self, offset: usize) -> DeviceError {
        DeviceError::OutOfRange {
            addr: self
                .grant
                .base()
                .checked_add(offset)
                .and_then(|address| u64::try_from(address).ok())
                .unwrap_or(u64::MAX),
        }
    }
}

impl MmioRegisterAccess for OwnerClockWindow {
    fn read(&self, offset: usize, width: AccessWidth) -> Result<u64, DeviceError> {
        self.checked_offset(offset, width)?;
        self.grant
            .read(offset, register_width(width))
            .map_err(|error| DeviceError::InvalidInput {
                operation: "read shared clock window",
                detail: std::format!("provider rejected offset {offset:#x}: {error}"),
            })
    }

    fn write(&self, offset: usize, width: AccessWidth, value: u64) -> Result<(), DeviceError> {
        self.checked_offset(offset, width)?;
        self.grant
            .write(offset, register_width(width), value)
            .map_err(|error| DeviceError::InvalidInput {
                operation: "write shared clock window",
                detail: std::format!("provider rejected offset {offset:#x}: {error}"),
            })
    }
}

const fn register_width(width: AccessWidth) -> RegisterWidth {
    match width {
        AccessWidth::Byte => RegisterWidth::Byte,
        AccessWidth::Word => RegisterWidth::Word,
        AccessWidth::Dword => RegisterWidth::Dword,
        AccessWidth::Qword => RegisterWidth::Qword,
    }
}

/// Register-level backend of one shared provider window.
pub(crate) trait MmioRegisterAccess: Send + Sync {
    fn read(&self, offset: usize, width: AccessWidth) -> Result<u64, DeviceError>;

    fn write(&self, offset: usize, width: AccessWidth, value: u64) -> Result<(), DeviceError>;
}

/// Guest-facing trap that serves the provider window a normalizer located.
///
/// The trap declares exactly the firmware-described aperture; every access is
/// bounds-checked against it and forwarded to the backend, which is the
/// provider's own narrowed window grant.
pub(crate) struct SharedMmioDevice {
    name: String,
    base: u64,
    length: usize,
    backend: Arc<dyn MmioRegisterAccess>,
    resources: Box<[Resource]>,
}

impl SharedMmioDevice {
    pub(crate) fn new(
        name: String,
        base: usize,
        length: usize,
        backend: Arc<dyn MmioRegisterAccess>,
    ) -> Self {
        Self {
            name,
            base: base as u64,
            length,
            backend,
            resources: vec![Resource::MmioRange {
                base: base as u64,
                size: length as u64,
            }]
            .into_boxed_slice(),
        }
    }

    fn read_access(&self, access: &DeviceAccess) -> Result<u64, DeviceError> {
        let offset = self.checked_offset(access)?;
        self.backend.read(offset, access.width())
    }

    fn write_access(&self, access: &DeviceAccess, value: u64) -> Result<(), DeviceError> {
        let offset = self.checked_offset(access)?;
        self.backend.write(offset, access.width(), value)
    }

    fn checked_offset(&self, access: &DeviceAccess) -> Result<usize, DeviceError> {
        if access.bus() != BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        let offset = access
            .address()
            .checked_sub(self.base)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or(DeviceError::OutOfRange {
                addr: access.address(),
            })?;
        let width = access.width().size();
        let end = offset.checked_add(width).ok_or(DeviceError::OutOfRange {
            addr: access.address(),
        })?;
        if end > self.length {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        if !offset.is_multiple_of(width) {
            return Err(DeviceError::InvalidInput {
                operation: "access shared MMIO provider",
                detail: std::format!(
                    "unaligned {:?} access at provider offset {offset:#x}",
                    access.width()
                ),
            });
        }
        Ok(offset)
    }
}

impl Device for SharedMmioDevice {
    fn name(&self) -> &str {
        &self.name
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(
        &self,
        access: &DeviceAccess,
        _context: &mut dyn DeviceContext,
    ) -> Result<u64, DeviceError> {
        self.read_access(access)
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        _context: &mut dyn DeviceContext,
    ) -> Result<(), DeviceError> {
        self.write_access(access, value)
    }
}

#[cfg(test)]
mod tests {
    use std::{ops::Range, sync::Mutex, vec::Vec};

    use rdif_clk::ClockMmioWriteProtection;

    use super::*;

    struct MockWindow {
        base: usize,
        length: usize,
        reads: Mutex<Vec<(usize, RegisterWidth)>>,
        writes: Mutex<Vec<(usize, RegisterWidth, u64)>>,
    }

    impl MockWindow {
        fn new(base: usize, length: usize) -> Self {
            Self {
                base,
                length,
                reads: Mutex::new(Vec::new()),
                writes: Mutex::new(Vec::new()),
            }
        }
    }

    impl rdif_clk::OwnedMmioWindow for MockWindow {
        fn base(&self) -> usize {
            self.base
        }

        fn length(&self) -> usize {
            self.length
        }

        fn read(&self, offset: usize, width: RegisterWidth) -> Result<u64, rdif_clk::KError> {
            self.reads.lock().unwrap().push((offset, width));
            Ok(0x1122_3344)
        }

        fn write(
            &self,
            offset: usize,
            width: RegisterWidth,
            value: u64,
        ) -> Result<(), rdif_clk::KError> {
            self.writes.lock().unwrap().push((offset, width, value));
            Ok(())
        }
    }

    fn narrowed_grant(
        base: usize,
        length: usize,
        requested: Range<usize>,
        protections: Vec<ClockMmioWriteProtection>,
    ) -> Option<(ClockMmioGrant, Arc<MockWindow>)> {
        let window = Arc::new(MockWindow::new(base, length));
        let grant = ClockMmioGrant::narrowed(window.clone(), requested, protections)?;
        Some((grant, window))
    }

    fn uart_protections() -> Vec<ClockMmioWriteProtection> {
        vec![
            ClockMmioWriteProtection::MaskedWrite32 {
                offset: 0x370,
                value_mask: 0x9,
                write_enable_mask: 0x9 << 16,
            },
            ClockMmioWriteProtection::Deny {
                offset: 0x1dc,
                length: 4,
            },
        ]
    }

    #[test]
    fn grant_rejects_illegal_windows_and_restrictions() {
        let protections = uart_protections();
        assert!(
            narrowed_grant(0x2000, 0x1000, 0x1f00..0x2100, protections.clone()).is_none(),
            "a request below the provider window cannot be narrowed"
        );
        assert!(
            narrowed_grant(0x2000, 0x1000, 0x2000..0x3001, protections.clone()).is_none(),
            "a request above the provider window cannot be narrowed"
        );
        assert!(
            narrowed_grant(0x2000, 0x1000, 0x2000..0x2000, protections.clone()).is_none(),
            "an empty request has no window"
        );
        assert!(
            narrowed_grant(
                0x2000,
                0x1000,
                0x2100..0x2200,
                vec![ClockMmioWriteProtection::Deny {
                    offset: 0xf0,
                    length: 0x20,
                }],
            )
            .is_none(),
            "a restriction that only partly covers the request cannot be expressed"
        );
        for malformed in [
            ClockMmioWriteProtection::MaskedWrite32 {
                offset: 0x370,
                value_mask: 0,
                write_enable_mask: 0x9 << 16,
            },
            ClockMmioWriteProtection::MaskedWrite32 {
                offset: 0x370,
                value_mask: 0x9,
                write_enable_mask: 0,
            },
            ClockMmioWriteProtection::MaskedWrite32 {
                offset: 0x370,
                value_mask: 0x9,
                write_enable_mask: 0x9,
            },
            ClockMmioWriteProtection::Deny {
                offset: 0x1dc,
                length: 0,
            },
        ] {
            assert!(
                narrowed_grant(0x2000, 0x1000, 0x2000..0x3000, vec![malformed]).is_none(),
                "malformed restriction {malformed:?} cannot be granted"
            );
        }

        let (grant, _) = narrowed_grant(0x2000, 0x1000, 0x2000..0x3000, protections)
            .expect("legal restrictions are granted");
        assert_eq!(grant.base(), 0x2000);
        assert_eq!(grant.length(), 0x1000);
    }

    #[test]
    fn grant_rebases_restrictions_into_the_narrowed_window_once() {
        let (grant, _) = narrowed_grant(
            0x2000,
            0x1000,
            0x2040..0x3000,
            vec![ClockMmioWriteProtection::Deny {
                offset: 0x370,
                length: 4,
            }],
        )
        .expect("request inside the provider window is granted");

        assert_eq!(grant.base(), 0x2040);
        assert_eq!(grant.length(), 0xfc0);
        assert_eq!(
            grant.protections(),
            [ClockMmioWriteProtection::Deny {
                offset: 0x330,
                length: 4,
            }]
        );
    }

    #[test]
    fn grant_write_applies_provider_restrictions_before_the_owner() {
        let (grant, window) = narrowed_grant(0x2000, 0x1000, 0x2000..0x3000, uart_protections())
            .expect("request inside the provider window is granted");

        grant
            .write(0x370, RegisterWidth::Dword, 0x0019_0019)
            .unwrap();
        assert_eq!(
            window.writes.lock().unwrap().as_slice(),
            &[(0x370, RegisterWidth::Dword, 0x0010_0010)],
            "protected value and write-enable bits never reach the owner"
        );

        window.writes.lock().unwrap().clear();
        grant
            .write(0x1dc, RegisterWidth::Dword, u64::from(u32::MAX))
            .unwrap();
        grant.write(0x371, RegisterWidth::Byte, 0xff).unwrap();
        assert!(
            window.writes.lock().unwrap().is_empty(),
            "denied and partially covered writes are suppressed before the owner"
        );

        grant.write(0x200, RegisterWidth::Dword, 0x1234).unwrap();
        assert_eq!(
            window.writes.lock().unwrap().as_slice(),
            &[(0x200, RegisterWidth::Dword, 0x1234)]
        );

        assert!(grant.write(0x1002, RegisterWidth::Dword, 0).is_err());
        assert!(grant.write(0x202, RegisterWidth::Dword, 0).is_err());
        assert!(grant.read(0x1002, RegisterWidth::Dword).is_err());
        assert_eq!(window.writes.lock().unwrap().len(), 1);
    }

    #[test]
    fn owner_window_never_reaches_past_the_narrowed_extent() {
        let (grant, window) = narrowed_grant(0x2000, 0x1000, 0x2000..0x3000, Vec::new())
            .expect("request inside the provider window is granted");
        let device = Arc::new(SharedMmioDevice::new(
            "shared-clock-provider".into(),
            0x2000,
            0x2000,
            Arc::new(OwnerClockWindow::new(grant)),
        ));

        let outside = DeviceAccess::new(
            axdevice_base::DeviceVcpuId::new(0),
            BusKind::Mmio,
            0x3000,
            AccessWidth::Dword,
        );
        assert!(device.read_access(&outside).is_err());
        assert!(device.write_access(&outside, 0).is_err());
        assert!(window.reads.lock().unwrap().is_empty());
        assert!(window.writes.lock().unwrap().is_empty());

        let inside = DeviceAccess::new(
            axdevice_base::DeviceVcpuId::new(0),
            BusKind::Mmio,
            0x2ff0,
            AccessWidth::Dword,
        );
        assert_eq!(device.read_access(&inside).unwrap(), 0x1122_3344);
        assert_eq!(
            window.reads.lock().unwrap().as_slice(),
            &[(0xff0, RegisterWidth::Dword)]
        );
    }

    #[test]
    fn owner_window_forwards_guest_offsets_straight_to_the_provider() {
        let (grant, window) = narrowed_grant(
            0x2000,
            0x1000,
            0x2040..0x3000,
            vec![ClockMmioWriteProtection::Deny {
                offset: 0x370,
                length: 4,
            }],
        )
        .expect("request inside the provider window is granted");
        let device = SharedMmioDevice::new(
            "shared-clock-provider".into(),
            0x2040,
            0xfc0,
            Arc::new(OwnerClockWindow::new(grant)),
        );

        let denied = DeviceAccess::new(
            axdevice_base::DeviceVcpuId::new(0),
            BusKind::Mmio,
            0x2370,
            AccessWidth::Dword,
        );
        device.write_access(&denied, 0xffff_ffff).unwrap();
        assert!(window.writes.lock().unwrap().is_empty());

        let forwarded = DeviceAccess::new(
            axdevice_base::DeviceVcpuId::new(0),
            BusKind::Mmio,
            0x2380,
            AccessWidth::Dword,
        );
        device.write_access(&forwarded, 0x1234).unwrap();
        assert_eq!(
            window.writes.lock().unwrap().as_slice(),
            &[(0x380, RegisterWidth::Dword, 0x1234)]
        );
    }

    #[test]
    fn grant_suppresses_a_fully_masked_rockchip_gate_write() {
        let (grant, window) = narrowed_grant(
            0x2000,
            0x1000,
            0x2000..0x3000,
            vec![ClockMmioWriteProtection::MaskedWrite32 {
                offset: 0x370,
                value_mask: 0xf,
                write_enable_mask: 0xf << 16,
            }],
        )
        .expect("request inside the provider window is granted");

        grant
            .write(0x370, RegisterWidth::Dword, 0x0009_0009)
            .unwrap();
        assert!(
            window.writes.lock().unwrap().is_empty(),
            "a write that only touches protected bits never reaches the owner"
        );
    }

    #[test]
    fn grant_forwards_unprotected_bits_of_a_rockchip_masked_write() {
        let (grant, window) = narrowed_grant(
            0x2000,
            0x1000,
            0x2000..0x3000,
            vec![ClockMmioWriteProtection::MaskedWrite32 {
                offset: 0x370,
                value_mask: 0x9,
                write_enable_mask: 0x9 << 16,
            }],
        )
        .expect("request inside the provider window is granted");

        grant
            .write(0x370, RegisterWidth::Dword, 0x0019_0019)
            .unwrap();
        assert_eq!(
            window.writes.lock().unwrap().as_slice(),
            &[(0x370, RegisterWidth::Dword, 0x0010_0010)],
            "unprotected value bits survive, protected bits and write enables do not"
        );
    }

    #[test]
    fn grant_suppresses_partial_and_denied_protected_writes() {
        let (grant, window) = narrowed_grant(
            0x2000,
            0x1000,
            0x2000..0x3000,
            vec![
                ClockMmioWriteProtection::MaskedWrite32 {
                    offset: 0x370,
                    value_mask: 0xf,
                    write_enable_mask: 0xf << 16,
                },
                ClockMmioWriteProtection::Deny {
                    offset: 0x1dc,
                    length: 4,
                },
            ],
        )
        .expect("request inside the provider window is granted");

        grant.write(0x371, RegisterWidth::Byte, 0xff).unwrap();
        grant
            .write(0x1dc, RegisterWidth::Dword, u64::from(u32::MAX))
            .unwrap();
        assert!(
            window.writes.lock().unwrap().is_empty(),
            "partial and denied writes are suppressed before the owner"
        );
    }
}
