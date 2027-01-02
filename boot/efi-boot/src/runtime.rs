//! EFI runtime table access and virtual-map descriptor preparation.

use core::{
    mem::{offset_of, size_of},
    ptr::NonNull,
};

use uefi::{
    Status,
    boot::{MemoryAttribute, MemoryDescriptor},
    table::cfg::ConfigTableEntry,
};
use uefi_raw::table::{
    configuration::ConfigurationTable,
    rt_properties::{RtPropertiesTable, RtSupported},
    runtime::{ResetType, RuntimeServices},
    system::SystemTable,
};

use crate::tables::FirmwareTables;

/// Firmware access after Boot Services have been retired.
pub struct FirmwareRuntimeContext {
    system: NonNull<SystemTable>,
}

impl FirmwareRuntimeContext {
    /// Adopts a system table after an EFI exit attempt.
    ///
    /// # Safety
    /// The caller must have relinquished Boot Services access. The table and
    /// its initialized configuration array must remain readable in the current
    /// mapping until conversion or transfer to the kernel.
    pub(crate) unsafe fn from_raw(system: NonNull<SystemTable>) -> Self {
        Self { system }
    }

    /// Borrows retained metadata through the current firmware mapping.
    pub fn tables(&self) -> FirmwareTables<'_> {
        // SAFETY: retained configuration entries remain valid until conversion.
        unsafe { FirmwareTables::from_raw(self.system) }
    }

    /// Returns the current system table address for the architecture's mapping policy.
    pub fn system_table_address(&self) -> usize {
        self.system.as_ptr() as usize
    }

    /// Installs the virtual addresses chosen by the caller.
    ///
    /// # Safety
    /// This call is allowed once after successful ExitBootServices and before
    /// retiring the original firmware mapping. The buffer must be an aligned valid map of the runtime
    /// descriptors of the specified stride and version. The selected virtual
    /// addresses must be mapped whenever the converted table is used.
    pub unsafe fn set_virtual_address_map(
        self,
        buffer: &mut [u8],
        stride: usize,
        version: u32,
    ) -> Result<(), (Self, Status)> {
        // SAFETY: this context has retained the pre-conversion mapping.
        let Some(runtime) = (unsafe { self.system.as_ref().runtime_services.as_ref() }) else {
            return Err((self, Status::INVALID_PARAMETER));
        };
        // SAFETY: the caller owns the aligned descriptor buffer and prepared
        // the complete virtual map from the final EFI descriptors.
        let status = unsafe {
            (runtime.set_virtual_address_map)(
                buffer.len(),
                stride,
                version,
                buffer.as_mut_ptr().cast(),
            )
        };
        if status == Status::SUCCESS {
            Ok(())
        } else {
            Err((self, status))
        }
    }

    /// Resets firmware after an unsuccessful exit attempt or conversion.
    pub fn reset(self, status: Status) -> ! {
        // SAFETY: firmware retains its original addresses on failure.
        unsafe { reset_using_system_table(self.system, status) }
    }
}

/// # Safety
/// The system table and any runtime reset entry must use the current mapping.
pub(crate) unsafe fn reset_using_system_table(system: NonNull<SystemTable>, status: Status) -> ! {
    // SAFETY: the caller holds the mapped firmware table and runtime service.
    if let Some(runtime) = unsafe { system.as_ref().runtime_services.as_ref() } {
        // SAFETY: the mapped reset entry takes no optional reset data here.
        unsafe { reset(runtime, ResetType::COLD, status, None) }
    }
    loop {
        core::hint::spin_loop();
    }
}

/// # Safety
/// Each matching EFI table must point to a readable header and the bytes
/// described by its length field for the duration of this call.
pub unsafe fn supports_virtual_address_map(
    tables: &[ConfigTableEntry],
) -> core::result::Result<bool, Status> {
    let Some(table) = tables
        .iter()
        .find(|table| table.guid == ConfigurationTable::RT_PROPERTIES_GUID)
    else {
        return Ok(true);
    };
    let ptr = table.address.cast::<RtPropertiesTable>();
    if ptr.is_null() || !ptr.is_aligned() {
        return Err(Status::COMPROMISED_DATA);
    }
    // SAFETY: the caller provides the header. Read the mask only after verifying its length.
    let (version, length) = unsafe { ((*ptr).version, (*ptr).length) };
    if version != RtPropertiesTable::VERSION
        || usize::from(length) != size_of::<RtPropertiesTable>()
    {
        return Err(Status::COMPROMISED_DATA);
    }
    Ok(unsafe { (*ptr).runtime_services_supported }.contains(RtSupported::SET_VIRTUAL_ADDRESS_MAP))
}

/// Compacts descriptors marked EFI_MEMORY_RUNTIME in place, retaining each
/// firmware extension byte and applying the caller's virtual-address mapping.
pub fn compact_virtual_map(
    buffer: &mut [u8],
    stride: usize,
    mut virtual_base: impl FnMut(&MemoryDescriptor) -> u64,
) -> Result<usize, Status> {
    if stride < size_of::<MemoryDescriptor>() || !buffer.len().is_multiple_of(stride) {
        return Err(Status::COMPROMISED_DATA);
    }
    let mut count = 0;
    for start in (0..buffer.len()).step_by(stride) {
        // SAFETY: the checked stride contains an entire descriptor prefix.
        // Compaction writes only the current or earlier slots.
        let entry = unsafe {
            buffer
                .as_ptr()
                .add(start)
                .cast::<MemoryDescriptor>()
                .read_unaligned()
        };
        if !entry.att.contains(MemoryAttribute::RUNTIME) {
            continue;
        }
        let address = virtual_base(&entry);
        let output = count * stride;
        buffer.copy_within(start..start + stride, output);
        let field = output + offset_of!(MemoryDescriptor, virt_start);
        buffer[field..field + size_of::<u64>()].copy_from_slice(&address.to_ne_bytes());
        count += 1;
    }
    Ok(count * stride)
}

/// Invokes the firmware's reset entry through a caller-resolved runtime table.
///
/// # Safety
/// The runtime table must contain a live reset function valid in the current
/// address space. Any reset data must have the format required by firmware.
pub unsafe fn reset(
    table: &RuntimeServices,
    kind: ResetType,
    status: Status,
    data: Option<&[u8]>,
) -> ! {
    let (size, pointer) = data.map_or((0, core::ptr::null()), |bytes| {
        (bytes.len(), bytes.as_ptr())
    });
    // SAFETY: the input slice is live and the caller owns the firmware context.
    unsafe { (table.reset_system)(kind, status, size, pointer) };
    // Unsupported runtime resets may return after ExitBootServices. Never
    // resume a failed handoff or release resources still owned by firmware.
    loop {
        core::hint::spin_loop();
    }
}
