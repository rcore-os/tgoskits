//! Shared serial identification beacon decoding and validation helpers.

use anyhow::{Context, ensure};
use httpboot_protocol::{
    LoaderDeviceStatus, LoaderSerialStatus, SERIAL_BEACON_PREFIX, SerialFrameDecoder,
    valid_serial_id,
};

/// Return the protocol beacon prefix string (`"AXLOADER-SERIAL/1 "`).
pub(crate) fn beacon_prefix() -> &'static str {
    std::str::from_utf8(SERIAL_BEACON_PREFIX).expect("SERIAL_BEACON_PREFIX is valid ASCII")
}

/// Validate `serial_id` and return the regex matching one complete standalone beacon line.
///
/// The pattern requires a preceding newline and optional `\r` before `\n`, matching
/// `SerialFrameDecoder` framing rules even when `ostool`'s boundary buffer truncates a long
/// preceding line without a newline.
pub(crate) fn exact_beacon_line_regex(serial_id: &str) -> anyhow::Result<String> {
    ensure_valid_serial_id(serial_id, "expected serial ID")?;
    Ok(format!(
        r"\n{}{}\r?\n",
        regex::escape(beacon_prefix()),
        regex::escape(serial_id)
    ))
}

/// Validate that `status.serial` is present, ready, and carries a valid 32-lowercase-hex ID.
pub(crate) fn require_ready_serial(
    status: &LoaderDeviceStatus,
) -> anyhow::Result<&LoaderSerialStatus> {
    let serial = status
        .serial
        .as_ref()
        .context("loader HTTP v7 status is missing `serial` capability")?;
    ensure_valid_serial_id(&serial.serial_id, "loader serial_id")?;
    ensure!(
        serial.ready,
        "loader serial console is not ready for bound verification (error={:?})",
        serial.error
    );
    Ok(serial)
}

/// Return a valid 32-lowercase-hex ID guaranteed to differ from `serial_id`.
pub(crate) fn mismatched_serial_id(serial_id: &str) -> String {
    if serial_id.starts_with('0') {
        "1".repeat(32)
    } else {
        "0".repeat(32)
    }
}

/// A capture belongs to one boot. Reject competing IDs even if the expected
/// beacon also appears, and never treat an incomplete line as evidence.
pub(crate) fn poll_matching_beacon(
    bytes: &[u8],
    expected_id: &str,
) -> anyhow::Result<Option<usize>> {
    ensure_valid_serial_id(expected_id, "expected serial ID")?;
    let mut decoder = SerialFrameDecoder::default();
    let mut count = 0;
    for byte in bytes {
        if let Some(id) = decoder.push(*byte) {
            ensure!(
                id.as_slice() == expected_id.as_bytes(),
                "ambiguous or mismatched serial beacon, expected {expected_id}"
            );
            count += 1;
        }
    }
    Ok((count > 0).then_some(count))
}

pub(crate) fn verify_matching_beacon(bytes: &[u8], expected_id: &str) -> anyhow::Result<usize> {
    poll_matching_beacon(bytes, expected_id)?.context("missing complete serial beacon")
}

pub(crate) fn verify_matching_beacon_before(
    bytes: &[u8],
    expected_id: &str,
    before_offset: usize,
) -> anyhow::Result<usize> {
    let count = verify_matching_beacon(&bytes[..before_offset], expected_id)
        .context("serial beacon did not complete before axloader_fetch_ready")?;
    // The second part must not belong to a different boot either.
    Ok(count + poll_matching_beacon(&bytes[before_offset..], expected_id)?.unwrap_or(0))
}

/// Return the starting byte offset of the first standalone line matching `expected_line`.
pub(crate) fn find_standalone_line_offset(bytes: &[u8], expected_line: &[u8]) -> Option<usize> {
    let mut offset = 0;
    for chunk in bytes.split(|&b| b == b'\n') {
        let line = chunk.strip_suffix(b"\r").unwrap_or(chunk);
        if line == expected_line {
            return Some(offset);
        }
        offset = offset.saturating_add(chunk.len() + 1);
    }
    None
}

fn ensure_valid_serial_id(id: &str, label: &str) -> anyhow::Result<()> {
    ensure!(
        valid_serial_id(id),
        "{label} must be 32 lowercase hexadecimal characters, got `{id}`"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID_A: &str = "0123456789abcdef0123456789abcdef";
    const ID_B: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn decode_and_verify_ignore_noise_but_reject_wrong_and_ambiguous_ids() {
        let stream = format!(
            "{}\nnoiseAXLOADER-SERIAL/1 {ID_A}\r\nAXLOADER-SERIAL/1  {ID_A}\nAXLOADER-SERIAL/1 \
             {ID_A} \r\nAXLOADER-SERIAL/1 {ID_A}extra\nAXLOADER-SERIAL/1 \
             {}\n\r\nAXLOADER-SERIAL/1 {ID_A}\r\nAXLOADER-SERIAL/1 {ID_A}\nAXLOADER-SERIAL/1 \
             {ID_A}",
            "x".repeat(120),
            ID_A.to_ascii_uppercase()
        );
        assert_eq!(verify_matching_beacon(stream.as_bytes(), ID_A).unwrap(), 2);
        assert!(verify_matching_beacon(stream.as_bytes(), ID_B).is_err());

        let ambiguous = format!("AXLOADER-SERIAL/1 {ID_B}\r\nAXLOADER-SERIAL/1 {ID_A}\r\n");
        let err = poll_matching_beacon(ambiguous.as_bytes(), ID_A)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ambiguous or mismatched"));

        assert_eq!(poll_matching_beacon(b"booting...\r\n", ID_A).unwrap(), None);
        let partial = format!("AXLOADER-SERIAL/1 {ID_A}");
        assert_eq!(
            poll_matching_beacon(partial.as_bytes(), ID_A).unwrap(),
            None
        );
        assert!(verify_matching_beacon(partial.as_bytes(), ID_A).is_err());
        assert!(verify_matching_beacon(b"booting...\n", &ID_A.to_ascii_uppercase()).is_err());
    }

    #[test]
    fn verify_beacon_before_fetch_ready_enforces_order_and_line_boundary() {
        let ordered = format!("ok\r\nAXLOADER-SERIAL/1 {ID_A}\r\naxloader_fetch_ready\r\n");
        let offset =
            find_standalone_line_offset(ordered.as_bytes(), b"axloader_fetch_ready").unwrap();
        assert_eq!(
            verify_matching_beacon_before(ordered.as_bytes(), ID_A, offset).unwrap(),
            1
        );

        let reversed = format!("axloader_fetch_ready\r\nAXLOADER-SERIAL/1 {ID_A}\r\n");
        let offset =
            find_standalone_line_offset(reversed.as_bytes(), b"axloader_fetch_ready").unwrap();
        assert!(verify_matching_beacon_before(reversed.as_bytes(), ID_A, offset).is_err());

        let non_standalone = format!("noise axloader_fetch_ready\r\nAXLOADER-SERIAL/1 {ID_A}\r\n");
        assert_eq!(
            find_standalone_line_offset(non_standalone.as_bytes(), b"axloader_fetch_ready"),
            None
        );
    }

    #[test]
    fn mismatched_serial_id_differs_and_stays_valid_lowercase_hex() {
        let alt = mismatched_serial_id(ID_A);
        assert_ne!(alt, ID_A);
        assert!(valid_serial_id(&alt));
        let alt2 = mismatched_serial_id("fedcba9876543210fedcba9876543210");
        assert_ne!(alt2, "fedcba9876543210fedcba9876543210");
        assert!(valid_serial_id(&alt2));
    }
}
