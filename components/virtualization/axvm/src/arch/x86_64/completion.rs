//! Service a device once in task context, then commit its owned result on the
//! bound vCPU. No device reference crosses the binding boundary.

use axvm_types::{AccessWidth, VmArchVcpuOps};

use super::{
    AxvmX86Vcpu, BackendResult, RegisterCompletion, X86AccessWidth, X86ByteRegister,
    X86PortIoStringExit, x86_result,
};
use crate::{AxVmResult, vcpu::map_vcpu_backend_error};

/// Register destinations requiring x86-specific partial or stack writes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ReadTarget {
    Byte(X86ByteRegister),
    Word(usize),
    Rsp(X86AccessWidth),
}

impl ReadTarget {
    pub(super) fn read(
        self,
        width: AccessWidth,
        next_rip: u64,
        device: impl FnOnce() -> AxVmResult<usize>,
    ) -> AxVmResult<X86Completion> {
        let value = device()? & crate::vm::width_mask(width);
        let effect = match self {
            Self::Byte(register) => X86Completion::ByteGpr {
                register,
                value: value as u8,
            },
            Self::Word(register) => X86Completion::WordGpr {
                register,
                value: value as u16,
            },
            Self::Rsp(width) => X86Completion::Rsp {
                width,
                value: value as u64,
            },
        };
        Ok(effect.retire(next_rip))
    }
}

/// Owned register/port effect committed on the next bound guest entry.
pub(crate) enum X86Completion {
    Register(RegisterCompletion),
    /// A device-serviced access whose guest `RIP` must be retired only after the
    /// device service succeeded. `inner` carries the register/port effect that
    /// is committed first, then the decoded retirement `RIP` is installed.
    Retire {
        next_rip: u64,
        inner: Box<X86Completion>,
    },
    ByteGpr {
        register: X86ByteRegister,
        value: u8,
    },
    WordGpr {
        register: usize,
        value: u16,
    },
    Rsp {
        width: X86AccessWidth,
        value: u64,
    },
    /// A device-serviced MSR read committed on the next bound guest entry.
    ///
    /// `RDMSR` returns the 64-bit value in `EDX:EAX`, so the low half is
    /// zero-extended into `EAX` and the high half into `EDX`. Neither register
    /// may keep stale upper bits, which a single 64-bit `RAX` write cannot
    /// express.
    MsrRead {
        value: u64,
    },
    PortIoString(X86PortIoStringExit),
}

impl Default for X86Completion {
    fn default() -> Self {
        Self::Register(RegisterCompletion::None)
    }
}

impl From<RegisterCompletion> for X86Completion {
    fn from(completion: RegisterCompletion) -> Self {
        Self::Register(completion)
    }
}

impl X86Completion {
    /// Wraps `self` so its retirement `RIP` is installed after it commits.
    pub(super) fn retire(self, next_rip: u64) -> Self {
        Self::Retire {
            next_rip,
            inner: Box::new(self),
        }
    }

    /// Consume the completion even on failure. A partial write or failed
    /// retirement must fault this run, never replay the device access.
    pub(super) fn commit(self, vcpu: &mut impl CompletionTarget) -> AxVmResult {
        match self {
            Self::Register(effect) => {
                vcpu.apply_register(effect);
                Ok(())
            }
            Self::Retire { next_rip, inner } => {
                inner.commit(vcpu)?;
                vcpu.set_rip(next_rip)
                    .map_err(|error| map_vcpu_backend_error("retire x86 guest RIP", error))
            }
            Self::ByteGpr { register, value } => vcpu
                .set_gpr_byte(register, value)
                .map_err(|error| map_vcpu_backend_error("write x86 guest byte register", error)),
            Self::WordGpr { register, value } => vcpu
                .set_gpr_word(register, value)
                .map_err(|error| map_vcpu_backend_error("write x86 guest word register", error)),
            Self::Rsp { width, value } => vcpu
                .set_gpr_rsp(width, value)
                .map_err(|error| map_vcpu_backend_error("write x86 guest RSP", error)),
            Self::MsrRead { value } => {
                vcpu.apply_register(RegisterCompletion::Gpr {
                    register: 0,
                    value: (value & 0xffff_ffff) as usize,
                });
                vcpu.apply_register(RegisterCompletion::Gpr {
                    register: 2,
                    value: (value >> 32) as usize,
                });
                Ok(())
            }
            Self::PortIoString(exit) => vcpu
                .complete_port_io_string(exit)
                .map_err(|error| map_vcpu_backend_error("complete x86 string I/O", error)),
        }
    }
}

/// Only the currently bound backend can commit guest state.
pub(super) trait CompletionTarget {
    fn apply_register(&mut self, effect: RegisterCompletion);
    fn set_gpr_byte(&mut self, register: X86ByteRegister, value: u8) -> BackendResult;
    fn set_gpr_word(&mut self, register: usize, value: u16) -> BackendResult;
    fn set_gpr_rsp(&mut self, width: X86AccessWidth, value: u64) -> BackendResult;
    fn complete_port_io_string(&mut self, exit: X86PortIoStringExit) -> BackendResult;
    fn set_rip(&mut self, rip: u64) -> BackendResult;
}

impl CompletionTarget for AxvmX86Vcpu {
    fn apply_register(&mut self, effect: RegisterCompletion) {
        match effect {
            RegisterCompletion::None => {}
            RegisterCompletion::Gpr { register, value } => self.set_gpr(register, value),
            RegisterCompletion::Return(value) => self.set_return_value(value),
        }
    }

    fn set_gpr_byte(&mut self, register: X86ByteRegister, value: u8) -> BackendResult {
        x86_result(self.0.set_gpr_byte(register, value))
    }

    fn set_gpr_word(&mut self, register: usize, value: u16) -> BackendResult {
        x86_result(self.0.set_gpr_word(register, value))
    }

    fn set_gpr_rsp(&mut self, width: X86AccessWidth, value: u64) -> BackendResult {
        x86_result(self.0.set_gpr_rsp(width, value))
    }

    fn complete_port_io_string(&mut self, exit: X86PortIoStringExit) -> BackendResult {
        x86_result(self.0.complete_port_io_string(exit))
    }

    fn set_rip(&mut self, rip: u64) -> BackendResult {
        x86_result(self.0.set_rip(rip))
    }
}

#[cfg(test)]
mod tests {
    use axvm_types::VmBackendError;

    use super::*;
    use crate::AxVmError;

    #[derive(Default)]
    struct Registers {
        destination_error: bool,
        rip_error: bool,
        writes: usize,
        retirements: usize,
    }

    impl Registers {
        fn write(&mut self) -> BackendResult {
            self.writes += 1;
            if self.destination_error {
                return Err(VmBackendError::InvalidState);
            }
            Ok(())
        }
    }

    impl CompletionTarget for Registers {
        fn apply_register(&mut self, _: RegisterCompletion) {
            panic!("partial writes must go through the x86 backend");
        }

        fn set_gpr_byte(&mut self, register: X86ByteRegister, value: u8) -> BackendResult {
            assert_eq!((register.gpr, register.high, value), (4, false, 0x5a));
            self.write()
        }

        fn set_gpr_word(&mut self, register: usize, value: u16) -> BackendResult {
            assert_eq!((register, value), (1, 0x765a));
            self.write()
        }

        fn set_gpr_rsp(&mut self, width: X86AccessWidth, value: u64) -> BackendResult {
            assert_eq!((width, value), (X86AccessWidth::Qword, 0x1234_765a));
            self.write()
        }

        fn complete_port_io_string(&mut self, _: X86PortIoStringExit) -> BackendResult {
            unreachable!()
        }

        fn set_rip(&mut self, rip: u64) -> BackendResult {
            assert_eq!((rip, self.writes), (0x123, 1));
            self.retirements += 1;
            if self.rip_error {
                return Err(VmBackendError::InvalidState);
            }
            Ok(())
        }
    }

    #[test]
    fn mmio_writeback_retires_only_after_success_and_never_replays_the_read() {
        let spl = X86ByteRegister {
            gpr: 4,
            high: false,
        };
        for (target, width) in [
            (ReadTarget::Byte(spl), AccessWidth::Byte),
            (ReadTarget::Word(1), AccessWidth::Word),
            (ReadTarget::Rsp(X86AccessWidth::Qword), AccessWidth::Qword),
        ] {
            for (destination_error, rip_error) in [(true, false), (false, false), (false, true)] {
                let mut registers = Registers {
                    destination_error,
                    rip_error,
                    ..Default::default()
                };
                let mut reads = 0;
                let effect = target
                    .read(width, 0x123, || {
                        reads += 1;
                        Ok(0x1234_765a)
                    })
                    .unwrap();
                let result = effect.commit(&mut registers);
                assert_eq!((reads, registers.writes), (1, 1));
                assert_eq!(
                    registers.retirements,
                    usize::from(!destination_error),
                    "{target:?}"
                );
                if destination_error || rip_error {
                    assert!(matches!(
                        result,
                        Err(AxVmError::Backend {
                            source: VmBackendError::InvalidState,
                            ..
                        })
                    ));
                } else {
                    result.unwrap();
                }
            }
        }
    }
}
