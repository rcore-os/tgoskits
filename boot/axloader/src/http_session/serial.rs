//! Shared `AXLOADER-SERIAL/1` beacon frame builder and active/bound policy.

use httpboot_protocol::{
    LoaderSerialStatus, SERIAL_BEACON_PREFIX, SERIAL_ID_BYTES, SerialBindingMode,
    SerialProtocolError, valid_serial_id,
};

/// Exact byte length of a standalone LF-delimited `AXLOADER-SERIAL/1` frame.
pub const SERIAL_BEACON_FRAME_LEN: usize = 1 + SERIAL_BEACON_PREFIX.len() + SERIAL_ID_BYTES + 1;

/// Returns whether a host holds an active `Bound` serial binding grant.
pub fn is_serial_bound(status: &LoaderSerialStatus) -> bool {
    matches!(
        status.binding.as_ref().map(|binding| binding.mode),
        Some(SerialBindingMode::Bound)
    )
}

/// Returns the serial ID when a beacon may be emitted for `status`.
///
/// Beacons are suppressed once any host binding is present, when active serial
/// parameters are missing or invalid, or when `serial_id` is not 32 lowercase
/// hexadecimal characters. Callers that retry after transient write errors
/// (such as UEFI `SerialBeacon`) pass `allow_unready = true` so clearing
/// `ready` on a write failure does not suppress retries.
pub fn beacon_serial_id(status: &LoaderSerialStatus, allow_unready: bool) -> Option<&str> {
    if status.binding.is_some()
        || status
            .parameters
            .is_none_or(|parameters| parameters.validate().is_err())
    {
        return None;
    }
    if !allow_unready && !status.ready {
        return None;
    }
    valid_serial_id(&status.serial_id).then_some(status.serial_id.as_str())
}

/// Builds a standalone LF-delimited `AXLOADER-SERIAL/1 <id>` wire frame.
///
/// Returns [`SerialProtocolError::InvalidId`] if `serial_id` is not 32
/// lowercase hexadecimal characters.
pub fn format_serial_beacon_frame(
    serial_id: &str,
) -> Result<[u8; SERIAL_BEACON_FRAME_LEN], SerialProtocolError> {
    if !valid_serial_id(serial_id) {
        return Err(SerialProtocolError::InvalidId);
    }
    let mut frame = [0_u8; SERIAL_BEACON_FRAME_LEN];
    let prefix_end = 1 + SERIAL_BEACON_PREFIX.len();
    let id_end = prefix_end + SERIAL_ID_BYTES;
    // Some firmware UARTs expand LF to CRLF. An explicit CR would be duplicated.
    frame[0] = b'\n';
    frame[1..prefix_end].copy_from_slice(SERIAL_BEACON_PREFIX);
    frame[prefix_end..id_end].copy_from_slice(serial_id.as_bytes());
    frame[id_end] = b'\n';
    Ok(frame)
}
