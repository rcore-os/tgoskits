//! Resolve a local U-Boot console before ostool acquires it. Remote sessions
//! resolve their own key on the machine physically connected to the board.

use std::path::Path;

use anyhow::{Context, bail, ensure};
use ostool_service::{
    config::{SerialPortKey, SerialPortKeyKind},
    serial::discovery::{list_serial_ports, resolve_serial_key},
};

pub(super) fn resolve_uboot_serial(serial: &mut Option<String>) -> anyhow::Result<()> {
    let Some(raw) = serial.as_deref() else {
        return Ok(());
    };
    let path = if raw.trim() == "auto" {
        let ports = list_serial_ports().context("failed to enumerate host serial ports")?;
        unique_usb(
            ports
                .into_iter()
                .map(|port| (port.port_type, port.current_device_path)),
        )?
    } else if let Some(key) = parse_selector(raw)? {
        let port = resolve_serial_key(&key)?;
        ensure!(
            port.port_type == "usb",
            "expected a USB serial port for {raw}"
        );
        port.current_device_path
    } else {
        // Leave literal paths and variable substitution to ostool.
        return Ok(());
    };
    ensure!(!path.trim().is_empty(), "empty device path for {raw}");
    log::info!("Resolved U-Boot serial {raw} to {path}");
    *serial = Some(path);
    Ok(())
}

fn unique_usb(ports: impl Iterator<Item = (String, String)>) -> anyhow::Result<String> {
    let mut usb = ports
        .filter(|(kind, _)| kind == "usb")
        .map(|(_, path)| path);
    let path = usb.next().context("no USB serial port found for U-Boot")?;
    if let Some(other) = usb.next() {
        bail!(
            "ambiguous USB serial ports ({path}, {other}); specify serial_number:, usb_id: or \
             usb_path:"
        );
    }
    Ok(path)
}

fn parse_selector(raw: &str) -> anyhow::Result<Option<SerialPortKey>> {
    let Some((name, value)) = raw.trim().split_once(':') else {
        return Ok(None);
    };
    let (kind, directory) = match name {
        "serial_number" => (SerialPortKeyKind::SerialNumber, None),
        "usb_id" => (SerialPortKeyKind::UsbId, Some("/dev/serial/by-id")),
        "usb_path" => (SerialPortKeyKind::UsbPath, Some("/dev/serial/by-path")),
        _ => return Ok(None),
    };
    let value = value.trim();
    ensure!(!value.is_empty(), "empty U-Boot serial selector {name}");
    // The ostool path fallback accepts existing paths. Limit stable links
    // to direct entries so a raw device cannot masquerade as a USB key.
    if let Some(dir) = directory {
        let path = Path::new(value);
        ensure!(
            path.parent() == Some(Path::new(dir)) && path.file_name().is_some(),
            "expected a USB serial entry under {dir}"
        );
    }
    Ok(Some(SerialPortKey {
        kind,
        value: value.to_owned(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_requires_one_usb_interface() {
        let pci = ("pci".into(), "/dev/ttyS0".into());
        let usb = ("usb".into(), "/dev/ttyUSB1".into());
        assert!(unique_usb([pci.clone()].into_iter()).is_err());
        assert_eq!(
            unique_usb([pci, usb.clone()].into_iter()).unwrap(),
            "/dev/ttyUSB1"
        );
        assert!(unique_usb([usb, ("usb".into(), "/dev/ttyUSB0".into())].into_iter()).is_err());
    }

    #[test]
    fn only_explicit_selectors_override_ostool_paths() {
        for raw in ["/dev/ttyUSB0", "COM4", "${workspace}/tty", "qemu:local"] {
            assert!(parse_selector(raw).unwrap().is_none());
        }
        for bad in [
            "serial_number:",
            "usb_id:/dev/ttyUSB0",
            "usb_path:/dev/serial/by-path/../tty",
        ] {
            assert!(parse_selector(bad).is_err());
        }
        for (key, kind) in [
            ("serial_number:S", SerialPortKeyKind::SerialNumber),
            ("usb_id:/dev/serial/by-id/port0", SerialPortKeyKind::UsbId),
            (
                "usb_path:/dev/serial/by-path/pci-0000:01",
                SerialPortKeyKind::UsbPath,
            ),
        ] {
            let parsed = parse_selector(key).unwrap().unwrap();
            assert_eq!(parsed.kind, kind);
            assert_eq!(parsed.value, key.split_once(':').unwrap().1);
        }
    }
}
