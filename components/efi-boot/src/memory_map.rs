//! Validated descriptors from a firmware memory-map buffer.

use core::mem::size_of;

use uefi::{Status, boot::MemoryDescriptor};

/// Caller-owned scratch storage for GetMemoryMap.
#[repr(align(8))]
pub struct MemoryMapBuffer<const N: usize>([u8; N]);

impl<const N: usize> MemoryMapBuffer<N> {
    /// Creates a zero-initialized, 8-byte-aligned scratch buffer.
    pub const fn new() -> Self {
        Self([0; N])
    }

    /// Provides access to the storage after the final memory-map view is released.
    pub fn as_mut_bytes(&mut self) -> &mut [u8] {
        &mut self.0
    }

    /// Reads the active EFI application's memory map into this buffer.
    /// The snapshot does not track later allocations and must not be used
    /// as the final map for ExitBootServices.
    #[cfg(target_os = "uefi")]
    pub fn snapshot(&mut self) -> core::result::Result<RawBootMemoryMap<'_>, Status> {
        let system = uefi::table::system_table_raw().ok_or(Status::NOT_READY)?;
        // SAFETY: the EFI application has initialized the system table. Its
        // live Boot Services supply GetMemoryMap for this synchronous call,
        // and the exclusive borrow keeps the output private until it returns.
        unsafe {
            let services = system
                .as_ref()
                .boot_services
                .as_ref()
                .ok_or(Status::NOT_READY)?;
            read_memory_map(services.get_memory_map, self)
        }
    }

    pub(crate) fn view(&self, layout: MapLayout) -> RawBootMemoryMap<'_> {
        RawBootMemoryMap {
            bytes: &self.0[..layout.len],
            layout,
        }
    }
}

impl<const N: usize> Default for MemoryMapBuffer<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct MapLayout {
    len: usize,
    pub(crate) key: usize,
    desc_size: usize,
    desc_version: u32,
}

/// The validated prefix and stride of a UEFI memory map.
pub struct RawBootMemoryMap<'a> {
    bytes: &'a [u8],
    pub(crate) layout: MapLayout,
}

impl RawBootMemoryMap<'_> {
    /// Returns the firmware-reported descriptor stride in bytes.
    pub fn descriptor_size(&self) -> usize {
        self.layout.desc_size
    }

    /// Returns the firmware-reported memory-map descriptor version.
    pub fn descriptor_version(&self) -> u32 {
        self.layout.desc_version
    }

    /// Iterates over descriptor prefixes while honoring the firmware's stride.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = MemoryDescriptor> + Clone + '_ {
        self.bytes.chunks_exact(self.layout.desc_size).map(|entry| {
            // SAFETY: the reader validated the stride and readable prefix.
            unsafe { entry.as_ptr().cast::<MemoryDescriptor>().read_unaligned() }
        })
    }
}

type GetMemoryMap = unsafe extern "efiapi" fn(
    *mut usize,
    *mut MemoryDescriptor,
    *mut usize,
    *mut usize,
    *mut u32,
) -> Status;

/// # Safety
/// The firmware callback must follow the GetMemoryMap buffer contract.
pub(crate) unsafe fn read_memory_map<const N: usize>(
    get_memory_map: GetMemoryMap,
    buffer: &mut MemoryMapBuffer<N>,
) -> core::result::Result<RawBootMemoryMap<'_>, Status> {
    let mut map_size = buffer.0.len();
    let mut key = 0;
    let mut desc_size = 0;
    let mut desc_version = 0;
    // SAFETY: the aligned buffer uniquely owns map_size writable bytes.
    // Firmware receives valid outputs and does not retain any pointer.
    let status = unsafe {
        get_memory_map(
            &mut map_size,
            buffer.0.as_mut_ptr().cast(),
            &mut key,
            &mut desc_size,
            &mut desc_version,
        )
    };
    match status {
        Status::BUFFER_TOO_SMALL => return Err(Status::OUT_OF_RESOURCES),
        Status::SUCCESS => {}
        error => return Err(error),
    }
    let bytes = buffer.0.get(..map_size).ok_or(Status::OUT_OF_RESOURCES)?;
    if bytes.is_empty()
        || desc_size < size_of::<MemoryDescriptor>()
        || !map_size.is_multiple_of(desc_size)
    {
        return Err(Status::COMPROMISED_DATA);
    }
    let map = RawBootMemoryMap {
        bytes,
        layout: MapLayout {
            len: map_size,
            key,
            desc_size,
            desc_version,
        },
    };
    let page = uefi_raw::table::boot::PAGE_SIZE as u64;
    for entry in map.entries() {
        if entry.page_count == 0 || !entry.phys_start.is_multiple_of(page) {
            return Err(Status::COMPROMISED_DATA);
        }
        entry
            .page_count
            .checked_mul(page)
            .and_then(|bytes| entry.phys_start.checked_add(bytes))
            .ok_or(Status::COMPROMISED_DATA)?;
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use uefi::boot::MemoryType;

    use super::*;

    #[test]
    fn raw_boot_map_uses_the_exit_buffer_limit() {
        const STRIDE: usize = 64;
        const CAPACITY: usize = 2048;

        unsafe extern "efiapi" fn get_map<
            const COUNT: usize,
            const START: u64,
            const PAGES: u64,
        >(
            size: *mut usize,
            map: *mut MemoryDescriptor,
            key: *mut usize,
            desc_size: *mut usize,
            desc_version: *mut u32,
        ) -> Status {
            let needed = COUNT * STRIDE;
            // SAFETY: the test calls this through the EFI reader, which passes
            // valid output pointers and an aligned map buffer of the given size.
            unsafe {
                let available = size.replace(needed);
                if available < needed {
                    return Status::BUFFER_TOO_SMALL;
                }
                for index in 0..COUNT {
                    map.cast::<u8>()
                        .add(index * STRIDE)
                        .cast::<MemoryDescriptor>()
                        .write(MemoryDescriptor {
                            ty: MemoryType::LOADER_DATA,
                            phys_start: START,
                            page_count: PAGES,
                            ..MemoryDescriptor::default()
                        });
                }
                key.write(17);
                desc_size.write(STRIDE);
                desc_version.write(1);
            }
            Status::SUCCESS
        }

        let mut buffer = MemoryMapBuffer::<{ CAPACITY * STRIDE }>::new();
        // SAFETY: get_map implements the GetMemoryMap contract for this buffer.
        let map = unsafe { read_memory_map(get_map::<CAPACITY, 0x1000, 1>, &mut buffer) }.unwrap();
        assert_eq!(map.layout.key, 17);
        assert_eq!(map.descriptor_version(), 1);
        assert_eq!(map.entries().len(), CAPACITY);
        assert_eq!(map.entries().next().unwrap().phys_start, 0x1000);

        // SAFETY: the oversized mock reports the required size without writing.
        let oversized =
            unsafe { read_memory_map(get_map::<{ CAPACITY + 1 }, 0x1000, 1>, &mut buffer) };
        assert!(matches!(oversized, Err(Status::OUT_OF_RESOURCES)));
        for reader in [
            get_map::<1, 0, { u64::MAX }> as GetMemoryMap,
            get_map::<1, { u64::MAX - 4095 }, 1>,
        ] {
            // SAFETY: these mocks write one complete descriptor into the supplied buffer.
            let result = unsafe { read_memory_map(reader, &mut buffer) };
            assert!(matches!(result, Err(Status::COMPROMISED_DATA)));
        }
    }
}
