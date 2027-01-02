use alloc::string::String;

use ax_virtio_transport::{Device, Error, Result};
use rdif_input::{AbsInfo, InputDeviceId};

const SELECT: usize = 0;
const SUBSELECT: usize = 1;
const SIZE: usize = 2;
const DATA: usize = 8;
const MAX_DATA: usize = 128;

const ID_NAME: u8 = 0x01;
const ID_DEVIDS: u8 = 0x03;
const PROP_BITS: u8 = 0x10;
const EV_BITS: u8 = 0x11;
const ABS_INFO: u8 = 0x12;

pub(super) fn name(device: &mut Device) -> Result<String> {
    let mut bytes = [0; MAX_DATA];
    let len = query(device, ID_NAME, 0, &mut bytes)?;
    let name = core::str::from_utf8(&bytes[..len]).map_err(|_| Error::IoError)?;
    Ok(String::from(name))
}

pub(super) fn ids(device: &mut Device) -> Result<InputDeviceId> {
    let [b0, b1, v0, v1, p0, p1, r0, r1] = fixed(device, ID_DEVIDS, 0)?;
    Ok(InputDeviceId {
        bus_type: u16::from_le_bytes([b0, b1]),
        vendor: u16::from_le_bytes([v0, v1]),
        product: u16::from_le_bytes([p0, p1]),
        version: u16::from_le_bytes([r0, r1]),
    })
}

pub(super) fn event_bits(device: &mut Device, event_type: u8, out: &mut [u8]) -> Result<bool> {
    query(device, EV_BITS, event_type, out).map(|len| len != 0)
}

pub(super) fn prop_bits(device: &mut Device, out: &mut [u8]) -> Result<usize> {
    query(device, PROP_BITS, 0, out).map(|len| len.min(out.len()))
}

pub(super) fn abs_info(device: &mut Device, axis: u8) -> Result<AbsInfo> {
    let [
        m0,
        m1,
        m2,
        m3,
        x0,
        x1,
        x2,
        x3,
        f0,
        f1,
        f2,
        f3,
        d0,
        d1,
        d2,
        d3,
        r0,
        r1,
        r2,
        r3,
    ] = fixed(device, ABS_INFO, axis)?;
    Ok(AbsInfo {
        min: i32::from_le_bytes([m0, m1, m2, m3]),
        max: i32::from_le_bytes([x0, x1, x2, x3]),
        fuzz: i32::from_le_bytes([f0, f1, f2, f3]),
        flat: i32::from_le_bytes([d0, d1, d2, d3]),
        res: i32::from_le_bytes([r0, r1, r2, r3]),
    })
}

fn fixed<const N: usize>(device: &mut Device, select: u8, subselect: u8) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    match query(device, select, subselect, &mut bytes)? {
        n if n == N => Ok(bytes),
        _ => Err(Error::IoError),
    }
}

fn query(device: &mut Device, select: u8, subselect: u8, out: &mut [u8]) -> Result<usize> {
    // The exclusive control borrow serializes the selector writes and reads.
    device.write_u8(SELECT, select)?;
    device.write_u8(SUBSELECT, subselect)?;
    let mut snapshot = [0; MAX_DATA];
    let len = device.read_consistent(|device| {
        let len = usize::from(device.read_u8(SIZE)?);
        if len > MAX_DATA {
            // Report malformed lengths only after the generation check.
            return Ok(len);
        }
        for (offset, byte) in snapshot.iter_mut().take(len.min(out.len())).enumerate() {
            *byte = device.read_u8(DATA + offset)?;
        }
        Ok(len)
    })?;
    if len > MAX_DATA {
        return Err(Error::IoError);
    }
    let copied = len.min(out.len());
    out[..copied].copy_from_slice(&snapshot[..copied]);
    Ok(len)
}
