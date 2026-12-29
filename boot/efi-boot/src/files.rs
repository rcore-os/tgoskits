//! UEFI file access with caller-provided storage.

use uefi::{
    CStr16, Result, Status,
    proto::{
        device_path::media::FilePath,
        loaded_image::LoadedImage,
        media::file::{File, FileHandle, FileInfo, FileType, RegularFile},
    },
};

/// A loaded image's device path could not be represented as an EFI file name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImagePathError {
    /// The loaded image has no file path or no non-empty file-path nodes.
    Missing,
    /// Caller storage cannot hold the full path or a path node is empty.
    BufferTooSmall,
    /// A path node lacks a NUL terminator or cannot form a valid UTF-16 string.
    Invalid,
}

/// Joins the file-path nodes of a loaded image into a path in caller storage.
pub fn loaded_image_path<'a>(
    image: &LoadedImage,
    words: &'a mut [u16],
) -> core::result::Result<&'a CStr16, ImagePathError> {
    let path = image.file_path().ok_or(ImagePathError::Missing)?;
    let mut len = 0;
    for node in path.node_iter() {
        let Ok(node) = <&FilePath>::try_from(node) else {
            continue;
        };
        let name = node.path_name();
        if name.is_empty() || name.len() > words.len() - len {
            return Err(ImagePathError::BufferTooSmall);
        }
        name.copy_to(&mut words[len..len + name.len()]);
        // Each FilePath node has its own terminator.
        len += name.len();
        if words[len - 1] != 0 {
            return Err(ImagePathError::Invalid);
        }
        len -= 1;
    }
    if len == 0 {
        return Err(ImagePathError::Missing);
    }
    CStr16::from_u16_with_nul(&words[..=len]).map_err(|_| ImagePathError::Invalid)
}

/// Opens a handle as a regular file.
pub fn regular_file(file: FileHandle) -> Result<RegularFile> {
    match file.into_type()? {
        FileType::Regular(file) => Ok(file),
        FileType::Dir(_) => Err(Status::INVALID_PARAMETER.into()),
    }
}

/// Reads the size reported by EFI_FILE_INFO.
pub fn file_size(file: &mut RegularFile) -> Result<usize> {
    #[repr(align(8))]
    struct InfoBuffer([u8; 512]);
    let mut buffer = InfoBuffer([0; 512]);
    let size = file
        .get_info::<FileInfo>(&mut buffer.0)
        .map_err(|e| e.to_err_without_payload())?
        .file_size();
    usize::try_from(size).map_err(|_| Status::BAD_BUFFER_SIZE.into())
}

/// Fills the caller's buffer or reports an early end of file.
pub fn read_exact_file(file: &mut RegularFile, bytes: &mut [u8]) -> Result {
    let mut done = 0;
    while done < bytes.len() {
        let read = file.read(&mut bytes[done..])?;
        if read == 0 {
            return Err(Status::END_OF_FILE.into());
        }
        done += read;
    }
    Ok(())
}
