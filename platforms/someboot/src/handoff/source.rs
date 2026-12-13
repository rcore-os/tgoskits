use uefi::{guid, table::cfg::ConfigTableEntry};

use crate::handoff::{
    HandoffError,
    protocol::{HANDOFF_GUID, HandoffRecord},
};

const RETIRED_HANDOFF_GUID: uefi::Guid = guid!("5d34b5d2-9a5b-4d0f-8e3c-6bb3dfc6a1fe");

pub(crate) enum BootSource<'a> {
    Firmware(Option<&'a HandoffRecord>),
    Inherited(&'a HandoffRecord),
}

/// # Safety
/// A matching configuration table, after address translation, must obey the
/// retained allocation and lifetime requirements of `HandoffRecord::from_ptr`.
pub(crate) unsafe fn read<'a>(
    tables: &'a [ConfigTableEntry],
    firmware_services_present: bool,
    inherited_entry_paddr: Option<u64>,
    translate: impl Fn(*const HandoffRecord) -> Option<*const HandoffRecord>,
) -> Result<BootSource<'a>, HandoffError> {
    let mut record = None;
    for entry in tables {
        if entry.guid == RETIRED_HANDOFF_GUID {
            return Err(HandoffError::UnsupportedVersion);
        }
        if entry.guid == HANDOFF_GUID {
            if record.is_some() {
                return Err(HandoffError::InvalidProtocol);
            }
            let pointer = translate(entry.address.cast()).ok_or(HandoffError::InvalidProtocol)?;
            // SAFETY: the caller guarantees the firmware allocation, while
            // from_ptr checks the header, alignment, and record contents.
            record = Some(unsafe { HandoffRecord::from_ptr(pointer)? });
        }
    }
    if let Some(record) = record
        && record.boot_services_exited()
    {
        let entry = inherited_entry_paddr.ok_or(HandoffError::InvalidProtocol)?;
        if !record
            .image
            .contains(crate::boot_resources::PhysicalRange::new(entry, 1))
        {
            return Err(HandoffError::InvalidTarget);
        }
        return Ok(BootSource::Inherited(record));
    }
    if !firmware_services_present {
        return Err(HandoffError::Unavailable);
    }
    Ok(BootSource::Firmware(record))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        boot_resources::{AllocationSnapshot, PhysicalRange},
        handoff::{ApplicationMetadata, HandoffSpec, protocol::MemoryRegion},
    };

    fn classify<'a>(
        tables: &'a [ConfigTableEntry],
        services: bool,
        inherited_entry: Option<u64>,
    ) -> Result<BootSource<'a>, HandoffError> {
        // SAFETY: each entry points to a live aligned test allocation or is
        // null, which from_ptr rejects without reading.
        unsafe { read(tables, services, inherited_entry, Some) }
    }

    #[test]
    fn selects_firmware_or_inherited_context_from_the_validated_record() {
        assert!(matches!(
            classify(&[], true, None),
            Ok(BootSource::Firmware(None))
        ));
        assert!(matches!(
            classify(&[], false, None),
            Err(HandoffError::Unavailable)
        ));

        let image = PhysicalRange::new(0x200000, 4096);
        let metadata = ApplicationMetadata {
            id: [1; 16],
            version: 4,
            bytes: b"native metadata",
        };
        let native = HandoffRecord::for_firmware(HandoffSpec {
            preserve: &[],
            image,
            cmdline: None,
            initramfs: None,
            metadata: Some(metadata),
        })
        .unwrap();
        let tables = [ConfigTableEntry {
            guid: HANDOFF_GUID,
            address: (&raw const native).cast(),
        }];
        assert!(matches!(
            classify(&tables, true, Some(image.start)),
            Ok(BootSource::Firmware(Some(record))) if record.metadata().unwrap().bytes == metadata.bytes
        ));

        let mut inherited = HandoffRecord::empty();
        inherited.image = image;
        inherited.caller_image = PhysicalRange::new(0x300000, 4096);
        inherited.allocation_count = 1;
        inherited.allocations[0] = AllocationSnapshot {
            resource_id: 1,
            range: image,
        };
        inherited.memory_map_len = 2;
        inherited.memory_map[0] = MemoryRegion {
            range: image,
            kind: 6,
            reserved: 0,
        };
        inherited.memory_map[1] = MemoryRegion {
            range: inherited.caller_image,
            kind: 7,
            reserved: 0,
        };
        let tables = [ConfigTableEntry {
            guid: HANDOFF_GUID,
            address: (&raw const inherited).cast(),
        }];
        assert!(matches!(
            classify(&tables, true, Some(image.start)),
            Ok(BootSource::Inherited(record)) if record.image == image
        ));
        assert!(matches!(
            classify(&tables, true, None),
            Err(HandoffError::InvalidProtocol)
        ));
        assert!(matches!(
            classify(&tables, true, Some(inherited.caller_image.start)),
            Err(HandoffError::InvalidTarget)
        ));
    }

    #[test]
    fn rejects_malformed_and_retired_records_without_falling_back_to_firmware() {
        let entry = ConfigTableEntry {
            guid: HANDOFF_GUID,
            address: core::ptr::null(),
        };
        assert!(matches!(
            classify(&[entry], true, None),
            Err(HandoffError::InvalidProtocol)
        ));
        let entry = ConfigTableEntry {
            guid: RETIRED_HANDOFF_GUID,
            address: core::ptr::null(),
        };
        assert!(matches!(
            classify(&[entry], true, None),
            Err(HandoffError::UnsupportedVersion)
        ));
    }
}
