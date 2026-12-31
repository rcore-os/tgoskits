//! Adapts the Linux task and native register image to the public ABI.

use ax_lazyinit::OnceLock;
use ax_memory_addr::VirtAddr;
use ax_mm::paging::MappingFlags;

use crate::{
    mm::{vm_read_slice, vm_write_slice},
    task::UserTaskRef,
    user_abi::{SyscallHandler, SyscallRestart, UserMemoryAccess, UserSyscallContext, VmResult},
};

static SYSCALL_HANDLER: OnceLock<SyscallHandler> = OnceLock::new();

pub(crate) fn install(handler: SyscallHandler) {
    SYSCALL_HANDLER.call_once(|| handler);
}

pub(crate) fn dispatch(
    current: &UserTaskRef,
    registers: &mut ax_cpu::user::UserContext,
) -> Option<SyscallRestart> {
    let handler = SYSCALL_HANDLER.get()?;
    handler(&mut CurrentSyscall { current, registers })
}

struct CurrentSyscall<'a> {
    current: &'a UserTaskRef,
    registers: &'a mut ax_cpu::user::UserContext,
}

impl UserSyscallContext for CurrentSyscall<'_> {
    fn syscall_number(&self) -> usize {
        self.registers.sysno()
    }

    fn syscall_argument(&self, index: usize) -> Option<usize> {
        Some(match index {
            0 => self.registers.arg0(),
            1 => self.registers.arg1(),
            2 => self.registers.arg2(),
            3 => self.registers.arg3(),
            4 => self.registers.arg4(),
            5 => self.registers.arg5(),
            _ => return None,
        })
    }

    fn instruction_pointer(&self) -> usize {
        self.registers.ip()
    }

    fn stack_pointer(&self) -> usize {
        self.registers.sp()
    }

    fn set_syscall_result(&mut self, value: usize) {
        self.registers.set_retval(value);
    }

    fn user_memory_permits(&self, address: usize, len: usize, access: UserMemoryAccess) -> bool {
        let rights = MappingFlags::USER
            | match access {
                UserMemoryAccess::Read => MappingFlags::READ,
                UserMemoryAccess::Write => MappingFlags::WRITE,
                UserMemoryAccess::Execute => MappingFlags::EXECUTE,
            };
        self.current
            .as_thread()
            .proc_data
            .pin_aspace()
            .is_ok_and(|space| {
                space
                    .lock()
                    .can_access_range(VirtAddr::from(address), len, rights)
            })
    }

    fn read_user_memory(&self, address: usize, destination: &mut [u8]) -> VmResult {
        // SAFETY: a byte and MaybeUninit<u8> have the same layout. The
        // checked user copy only writes initialized bytes, including on a
        // partial fault, so the caller retains a valid u8 slice on return.
        let destination = unsafe {
            core::slice::from_raw_parts_mut(
                destination
                    .as_mut_ptr()
                    .cast::<core::mem::MaybeUninit<u8>>(),
                destination.len(),
            )
        };
        vm_read_slice(self.current, address as *const u8, destination)
    }

    fn write_user_memory(&mut self, address: usize, source: &[u8]) -> VmResult {
        vm_write_slice(self.current, address as *mut u8, source)
    }
}
