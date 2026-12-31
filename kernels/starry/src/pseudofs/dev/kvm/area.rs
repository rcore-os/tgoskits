//! The live mapping is a byte transport. No Rust reference to a KvmRun
//! or its payload may alias userspace. Decode only bounded private copies.

use core::{
    mem::offset_of,
    sync::atomic::{AtomicU8, Ordering},
};

use ax_memory_addr::{PAGE_SIZE_4K as PAGE, PhysAddr};
use bytemuck::{Pod, bytes_of, bytes_of_mut};
use kvm_uapi::{self as abi, KvmRun, KvmSyncRegs};

use crate::{
    Errno, StarryResult,
    virt::x86::{Pages, State},
};

// Bound a single copy and the work before interrupt delivery is checked again.
pub(super) const PIO_BATCH: usize = 16;
const PIO: usize = abi::KVM_PIO_PAGE_OFFSET * PAGE;
const PAYLOAD: usize = offset_of!(KvmRun, exit_payload);
const SYNC: usize = offset_of!(KvmRun, sync_regs) + offset_of!(KvmSyncRegs, regs);
// Reserve the standard x86 coalesced page but do not advertise that feature.
pub(super) const RUN_SIZE: usize = (abi::KVM_COALESCED_MMIO_PAGE_OFFSET + 1) * PAGE;
const _: () = assert!(size_of::<u64>() <= PIO_BATCH);
const _: () = assert!(size_of::<KvmRun>() <= PAGE && PIO_BATCH <= PAGE && PIO + PIO_BATCH <= RUN_SIZE);

pub(super) struct RunArea(Pages);
pub(super) struct Request {
    pub immediate: bool,
    pub window: bool,
    valid: u64,
    dirty: u64,
    cr8: u64,
}

impl RunArea {
    pub(super) fn new() -> StarryResult<Self> {
        Ok(Self(Pages::new(RUN_SIZE / PAGE)?))
    }
    pub(super) fn base(&self) -> PhysAddr {
        self.0.base()
    }

    fn byte(&self, offset: usize) -> &AtomicU8 {
        assert!(offset < RUN_SIZE);
        // SAFETY: the Arc-backed contiguous allocation is zeroed, byte
        // aligned, writable and retained by self. Only atomic byte accesses
        // occur here. No typed view or borrowed slice escapes into userspace.
        unsafe { AtomicU8::from_ptr(self.0.as_ptr().cast_mut().add(offset)) }
    }

    fn read<T: Pod>(&self, offset: usize) -> T {
        let mut result = T::zeroed();
        for (i, b) in bytes_of_mut(&mut result).iter_mut().enumerate() {
            // The caller validates a private copy; no coherent snapshot or
            // publication of unrelated memory is assumed for user input.
            *b = self.byte(offset + i).load(Ordering::Relaxed);
        }
        result
    }

    fn put(&self, offset: usize, bytes: &[u8]) {
        for (i, b) in bytes.iter().enumerate() {
            // Output is consumed after ioctl returns. These stores don't
            // publish any guest state to another in-kernel execution owner.
            self.byte(offset + i).store(*b, Ordering::Relaxed);
        }
    }

    pub(super) fn sample(&self) -> Request {
        Request {
            immediate: self.read::<u8>(offset_of!(KvmRun, immediate_exit)) != 0,
            window: self.read::<u8>(offset_of!(KvmRun, request_interrupt_window)) != 0,
            valid: self.read(offset_of!(KvmRun, kvm_valid_regs)),
            dirty: self.read(offset_of!(KvmRun, kvm_dirty_regs)),
            cr8: self.read(offset_of!(KvmRun, cr8)),
        }
    }

    pub(super) fn apply(&self, request: &Request, state: &mut State) -> StarryResult {
        if (request.valid | request.dirty) & !abi::KVM_SYNC_X86_REGS != 0 {
            return Err(Errno::EINVAL.into());
        }
        if request.dirty != 0 {
            state.regs = self.read(SYNC);
            // Consume only the negotiated group. A concurrent writer cannot
            // cause a store to adjacent bytes or clear another group's bit.
            self.byte(offset_of!(KvmRun, kvm_dirty_regs))
                .fetch_and(!(request.dirty as u8), Ordering::Relaxed);
        }
        // Linux applies valid dirty groups before checking userspace CR8.
        if request.cr8 > 15 {
            return Err(Errno::EINVAL.into());
        }
        state.sregs.cr8 = request.cr8;
        Ok(())
    }

    pub(super) fn finish(&self, request: &Request, state: &State, ready: bool) {
        self.put(
            offset_of!(KvmRun, ready_for_interrupt_injection),
            &[u8::from(ready)],
        );
        self.put(
            offset_of!(KvmRun, if_flag),
            &[u8::from(state.interrupts_enabled())],
        );
        self.put(offset_of!(KvmRun, flags), &0u16.to_ne_bytes());
        self.put(offset_of!(KvmRun, cr8), bytes_of(&state.sregs.cr8));
        self.put(
            offset_of!(KvmRun, apic_base),
            bytes_of(&state.sregs.apic_base),
        );
        if request.valid & abi::KVM_SYNC_X86_REGS != 0 {
            self.put(SYNC, bytes_of(&state.regs));
        }
    }

    pub(super) fn reason(&self, reason: u32) {
        self.put(offset_of!(KvmRun, exit_reason), bytes_of(&reason));
    }
    pub(super) fn payload<T: Pod>(&self, reason: u32, value: &T) {
        const { assert!(size_of::<T>() <= offset_of!(KvmRun, kvm_valid_regs) - PAYLOAD) };
        self.put(PAYLOAD, bytes_of(value));
        self.reason(reason);
    }

    pub(super) fn port(&self, port: u16, width: usize, output: Option<&[u8]>) {
        let count = if let Some(bytes) = output {
            self.put(PIO, bytes);
            bytes.len() / width
        } else {
            1
        };
        self.payload(
            abi::KVM_EXIT_IO,
            &abi::KvmExitIo {
                direction: if output.is_some() {
                    abi::KVM_EXIT_IO_OUT
                } else {
                    abi::KVM_EXIT_IO_IN
                },
                size: width as u8,
                port,
                count: count as u32,
                data_offset: PIO as u64,
            },
        );
    }

    pub(super) fn reply(&self, mmio: bool, bytes: &mut [u8]) {
        let start = if mmio {
            PAYLOAD + offset_of!(abi::KvmExitMmio, data)
        } else {
            PIO
        };
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = self.read(start + i);
        }
    }
}
