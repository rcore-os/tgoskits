//! CoreBoard-1 fixed-format PCM device. DMA never sees a user pointer.
use core::{mem::MaybeUninit, time::Duration};

use ax_driver::s31_audio::{self, FRAMES, Mode, Pcm};
use axfs_ng_vfs::{NodeFlags, VfsError, VfsResult};

use crate::{
    device::DeviceDriver,
    mm::{VmMutPtr, VmPtr, vm_read_slice, vm_write_slice},
    task::UserTaskRef,
};

pub(super) struct Audio;
struct Client<'a> {
    task: &'a UserTaskRef,
    address: usize,
}

impl Pcm for Client<'_> {
    fn copy(&mut self, playback: bool, block: usize, data: &mut [i16; FRAMES]) -> bool {
        let address = self.address + block * FRAMES * 2;
        if playback {
            let mut tmp = [MaybeUninit::<i16>::uninit(); FRAMES];
            if vm_read_slice(self.task, address as *const i16, &mut tmp).is_err() {
                return false;
            }
            for (sample, word) in data.iter_mut().zip(tmp) {
                // SAFETY: vm_read_slice succeeded for the complete period,
                // and every 16-bit pattern is a valid signed PCM sample.
                *sample = unsafe { word.assume_init() };
            }
            true
        } else {
            vm_write_slice(self.task, address as *mut i16, data).is_ok()
        }
    }
    fn sleep(&self, duration: Duration) {
        ax_std::thread::sleep(duration);
    }
}

impl DeviceDriver for Audio {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::OperationNotSupported)
    }
    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::OperationNotSupported)
    }
    fn ioctl(&self, task: &UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        // _IOWR('S', 0x31, __u32[16]). 32-bit pointers on RV32.
        if cmd != 0xc0405331 {
            return Err(VfsError::NotATty);
        }
        let mut req = (arg as *const [u32; 16])
            .vm_read(task)
            .map_err(|_| VfsError::BadAddress)?;
        let mode = match req[0] {
            0 => Mode::Probe,
            1 => Mode::Capture,
            2 => Mode::Playback,
            3 => Mode::Wire,
            _ => return Err(VfsError::InvalidInput),
        };
        let count = req[2] as usize;
        let address = req[1] as usize;
        if !(1..=400).contains(&count)
            || !address.is_multiple_of(2)
            || address.checked_add(count * FRAMES * 2).is_none()
            || (mode != Mode::Probe && address == 0)
        {
            return Err(VfsError::InvalidInput);
        }
        if !s31_audio::transfer(&mut Client { task, address }, mode, count, &mut req) {
            return Err(VfsError::WouldBlock);
        }
        (arg as *mut [u32; 16])
            .vm_write(task, req)
            .map_err(|_| VfsError::BadAddress)?;
        if req[3] == 8 {
            return Err(VfsError::BadAddress);
        }
        if req[3] != 0 {
            return Err(VfsError::Io);
        }
        Ok(0)
    }
    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}
