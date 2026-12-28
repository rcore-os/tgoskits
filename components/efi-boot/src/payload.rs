//! Standard EFI readers for LoadOptions, initramfs and ESP files.

use core::{
    mem::{MaybeUninit, align_of, size_of},
    ptr::NonNull,
};

use uefi::{
    Guid, Result, Status,
    boot::{AllocateType, MemoryType},
    guid,
    proto::{
        device_path::build,
        loaded_image::{LoadOptionsError, LoadedImage},
        media::{file::RegularFile, load_file::LoadFile2},
        rng::Rng,
    },
};
use uefi_raw::table::boot::PAGE_SIZE;

use crate::{FirmwareBootContext, files::read_exact_file};

/// The Linux initramfs media vendor identifier, shared by loader and receiver.
pub const LINUX_EFI_INITRD_MEDIA_GUID: Guid = guid!("5568e427-68fc-4f3d-ac74-ca555231cc68");
const LINUX_INITRD_DEVICE_PATH_SIZE: usize = 24;
const _: () =
    assert!(size_of::<LoadFile2>() == size_of::<uefi_raw::protocol::media::LoadFile2Protocol>());
const _: () =
    assert!(align_of::<LoadFile2>() == align_of::<uefi_raw::protocol::media::LoadFile2Protocol>());

/// The address and byte length of pages allocated as EFI LoaderData.
/// The caller owns the allocation and either publishes it or frees it.
#[must_use]
pub struct LoadedPages {
    /// Non-null CPU pointer to the first byte of the allocated pages.
    pub address: NonNull<u8>,
    /// Requested payload length in bytes within the allocated pages.
    pub size: usize,
}

/// Provides the LoadOptions words while the LoadedImage protocol is open.
pub fn with_load_options<R>(
    boot: &FirmwareBootContext,
    read: impl FnOnce(&[u16]) -> R,
) -> Result<Option<R>> {
    let image = boot.open_protocol_exclusive::<LoadedImage>(boot.image_handle())?;
    match image.load_options_as_cstr16() {
        Ok(options) => Ok(Some(read(options.to_u16_slice()))),
        Err(LoadOptionsError::NotSet) => Ok(None),
        Err(_) => Err(Status::COMPROMISED_DATA.into()),
    }
}

/// Reads a Linux initramfs through the standard LoadFile2 device path.
pub fn load_linux_initrd(
    boot: &FirmwareBootContext,
    max_size: usize,
) -> Result<Option<LoadedPages>> {
    let mut storage = [MaybeUninit::uninit(); LINUX_INITRD_DEVICE_PATH_SIZE];
    let mut device_path = build::DevicePathBuilder::with_buf(&mut storage)
        .push(&build::media::Vendor {
            vendor_guid: LINUX_EFI_INITRD_MEDIA_GUID,
            vendor_defined_data: &[],
        })
        .expect("failed to build Linux initrd device path")
        .finalize()
        .expect("failed to finalize Linux initrd device path");
    let handle = match boot.locate_device_path::<LoadFile2>(&mut device_path) {
        Ok(handle) => handle,
        Err(error) if error.status() == Status::NOT_FOUND => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut provider = boot.open_protocol_exclusive::<LoadFile2>(handle)?;
    // SAFETY: `open_protocol_exclusive` keeps this firmware protocol instance
    // valid and uniquely borrowed for the lifetime of `provider`. `LoadFile2`
    // is a `#[repr(transparent)]` wrapper around the raw UEFI protocol, and
    // the size and alignment assertions above pin that representation at
    // compile time.
    let raw_provider = unsafe {
        &mut *((&mut *provider) as *mut LoadFile2
            as *mut uefi_raw::protocol::media::LoadFile2Protocol)
    };
    let mut size = 0usize;
    // SAFETY: the firmware-installed callback belongs to `raw_provider`; the
    // finalized device path and `size` pointer are valid for this call, and a
    // null buffer with `BootPolicy = FALSE` is the UEFI LoadFile2 size-query
    // contract. The firmware does not retain any of these pointers.
    let status = unsafe {
        (raw_provider.load_file)(
            raw_provider,
            device_path.as_ffi_ptr().cast(),
            uefi_raw::Boolean::FALSE,
            &mut size,
            core::ptr::null_mut(),
        )
    };
    if status != Status::BUFFER_TOO_SMALL {
        return Err(if status.is_error() {
            status
        } else {
            Status::COMPROMISED_DATA
        }
        .into());
    }
    if size == 0 || size > max_size {
        return Err(Status::BAD_BUFFER_SIZE.into());
    }
    let pages = size.div_ceil(PAGE_SIZE);
    let address = boot.allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)?;
    let mut loaded = size;
    // SAFETY: this is the same exclusively opened provider and finalized
    // device path as the size query. `address` owns `pages` writable
    // `LOADER_DATA` pages, and the exact size reported by the query is passed
    // as the buffer capacity, so the firmware callback may write only within
    // that allocation through `address` and `loaded`.
    let status = unsafe {
        (raw_provider.load_file)(
            raw_provider,
            device_path.as_ffi_ptr().cast(),
            uefi_raw::Boolean::FALSE,
            &mut loaded,
            address.as_ptr().cast(),
        )
    };
    if status != Status::SUCCESS || loaded != size {
        // SAFETY: the allocation has not been handed to the kernel.
        unsafe { boot.free_pages(address, pages) }?;
        return Err(if status.is_error() {
            status
        } else {
            Status::COMPROMISED_DATA
        }
        .into());
    }
    Ok(Some(LoadedPages { address, size }))
}

/// Reads a seed from the firmware RNG protocol.
pub fn boot_entropy(boot: &FirmwareBootContext) -> Option<[u8; 32]> {
    let handle = boot.get_handle_for_protocol::<Rng>().ok()?;
    let mut rng = boot.open_protocol_exclusive::<Rng>(handle).ok()?;
    let mut seed = [0; 32];
    rng.get_rng(None, &mut seed).ok()?;
    Some(seed)
}

/// Copies an ESP file into LoaderData pages below the currently loaded image.
/// The caller provides the checked file length and owns the returned pages.
pub fn read_file_below_image(
    boot: &FirmwareBootContext,
    file: &mut RegularFile,
    size: usize,
) -> Result<LoadedPages> {
    read_prefixed_file_below_image(boot, file, size, &[])
}

/// Read a file after an already validated in-memory prefix in a single allocation.
/// The caller must either publish or release the returned pages.
pub fn read_prefixed_file_below_image(
    boot: &FirmwareBootContext,
    file: &mut RegularFile,
    size: usize,
    prefix: &[u8],
) -> Result<LoadedPages> {
    let size = size
        .checked_add(prefix.len())
        .ok_or(Status::BAD_BUFFER_SIZE)?;
    if size == 0 || size > isize::MAX as usize {
        return Err(Status::BAD_BUFFER_SIZE.into());
    }
    let image = boot.open_protocol_exclusive::<LoadedImage>(boot.image_handle())?;
    let (image_base, _) = image.info();
    let max_address = (image_base as usize)
        .checked_sub(1)
        .ok_or(Status::OUT_OF_RESOURCES)?;
    let pages = size.div_ceil(PAGE_SIZE);
    let address = boot.allocate_pages(
        AllocateType::MaxAddress(max_address as u64),
        MemoryType::LOADER_DATA,
        pages,
    )?;
    // SAFETY: AllocatePages grants at least size exclusively owned bytes, but
    // does not initialize them. Initialize the slice before lending it to Read.
    let contents = unsafe {
        address.as_ptr().write_bytes(0, size);
        core::slice::from_raw_parts_mut(address.as_ptr(), size)
    };
    contents[..prefix.len()].copy_from_slice(prefix);
    if let Err(error) = read_exact_file(file, &mut contents[prefix.len()..]) {
        // SAFETY: the allocation has not been published.
        unsafe { boot.free_pages(address, pages) }?;
        return Err(error);
    }
    Ok(LoadedPages { address, size })
}
