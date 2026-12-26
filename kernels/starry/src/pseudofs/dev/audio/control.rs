//! ALSA control node discovery and element enumeration (Linux v6.6).

use alsa_pcm_uapi::{Info, control as ctl};
use bytemuck::Zeroable;

use super::{Card, copy_name};
use crate::{StarryError, StarryResult, mm::UserPtr, task::UserTaskRef};

pub(super) fn ioctl(
    card: &Card,
    current: &UserTaskRef,
    cmd: u32,
    arg: usize,
) -> StarryResult<usize> {
    match cmd {
        ctl::PVERSION => UserPtr::<i32>::from(arg).write(current, 0x02_00_09)?,
        ctl::CARD_INFO => {
            let mut info = ctl::CardInfo {
                card: i32::from(card.index),
                ..ctl::CardInfo::zeroed()
            };
            copy_name(&mut info.id, card.name.as_bytes());
            copy_name(&mut info.driver, b"rdif-audio");
            copy_name(&mut info.name, card.name.as_bytes());
            copy_name(&mut info.longname, card.name.as_bytes());
            UserPtr::from(arg).write(current, info)?;
        }
        ctl::PCM_NEXT_DEVICE => {
            let user = UserPtr::<i32>::from(arg);
            let device = user.read(current)?;
            let next = card
                .streams
                .iter()
                .map(|stream| i32::from(stream.number))
                .filter(|number| *number > device)
                .min()
                .unwrap_or(-1);
            user.write(current, next)?;
        }
        ctl::PCM_INFO => {
            let user = UserPtr::<Info>::from(arg);
            let request = user.read(current)?;
            if !(0..=1).contains(&request.stream) {
                return Err(StarryError::InvalidInput);
            }
            if request.subdevice != 0
                || !card
                    .streams
                    .iter()
                    .any(|stream| u32::from(stream.number) == request.device)
            {
                return Err(StarryError::NoSuchDeviceOrAddress);
            }
            let stream = card
                .streams
                .iter()
                .find(|stream| {
                    let info = stream.info(card);
                    info.device == request.device && info.stream == request.stream
                })
                .ok_or(StarryError::NotFound)?;
            user.write(current, stream.info(card))?;
        }
        ctl::PCM_PREFER_SUBDEVICE => {
            if !matches!(UserPtr::<i32>::from(arg).read(current)?, -1 | 0) {
                return Err(StarryError::NoSuchDevice);
            }
        }
        ctl::SUBSCRIBE_EVENTS => {
            let user = UserPtr::<i32>::from(arg);
            match user.read(current)? {
                -1 => user.write(current, 0)?,
                0 => {}
                1 => return Err(StarryError::OperationNotSupported),
                _ => return Err(StarryError::InvalidInput),
            }
        }
        ctl::ELEM_LIST => {
            let user = UserPtr::<ctl::ElemList>::from(arg);
            let request = user.read(current)?;
            // The current hardware trait advertises PCM streams only.
            user.write(
                current,
                ctl::ElemList {
                    offset: request.offset,
                    space: request.space,
                    ids: request.ids,
                    ..ctl::ElemList::zeroed()
                },
            )?;
        }
        ctl::ELEM_INFO | ctl::ELEM_READ | ctl::ELEM_WRITE => return Err(StarryError::NotFound),
        _ => return Err(StarryError::NotATty),
    }
    Ok(0)
}
