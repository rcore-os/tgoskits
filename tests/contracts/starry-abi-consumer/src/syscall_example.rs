use core::ops::Range;

use starry::user_abi::{
    SyscallHandler, SyscallRestart, UserMemoryAccess, UserSyscallContext, VmError, VmResult,
};

pub const READ_ONE_BYTE: usize = 0x7000;
const EFAULT: isize = 14;
const EINVAL: isize = 22;

#[cfg(feature = "starry-app")]
pub fn start<P>(boot: <P as starry::platform::Platform>::Boot) -> !
where
    P: starry::platform::ExportedPlatform,
{
    starry::Kernel::<P>::new(boot).run_with_syscall_handler(HANDLER)
}

pub const HANDLER: SyscallHandler = read_one_byte;

fn read_one_byte(context: &mut dyn UserSyscallContext) -> Option<SyscallRestart> {
    if context.syscall_number() != READ_ONE_BYTE {
        return None;
    }
    context.set_syscall_result(read_argument_byte(context) as usize);
    Some(SyscallRestart::Suppressed)
}

fn read_argument_byte(context: &dyn UserSyscallContext) -> isize {
    let Some(address) = context.syscall_argument(0) else {
        return -EINVAL;
    };
    let mut value = [0u8];
    match context.read_user_memory(address, &mut value) {
        Ok(()) => isize::from(value[0]),
        Err(_) => -EFAULT,
    }
}

pub struct ExampleContext {
    pub number: usize,
    pub argument: usize,
    pub instruction_pointer: usize,
    pub stack_pointer: usize,
    pub result: usize,
    pub memory: [u8; 4],
}

impl ExampleContext {
    fn memory_range(&self, address: usize, len: usize) -> Option<Range<usize>> {
        let end = address.checked_add(len)?;
        (end <= self.memory.len()).then_some(address..end)
    }
}

impl UserSyscallContext for ExampleContext {
    fn syscall_number(&self) -> usize {
        self.number
    }

    fn syscall_argument(&self, index: usize) -> Option<usize> {
        (index == 0).then_some(self.argument)
    }

    fn instruction_pointer(&self) -> usize {
        self.instruction_pointer
    }

    fn stack_pointer(&self) -> usize {
        self.stack_pointer
    }

    fn set_syscall_result(&mut self, value: usize) {
        self.result = value;
    }

    fn user_memory_permits(&self, address: usize, len: usize, access: UserMemoryAccess) -> bool {
        access != UserMemoryAccess::Execute && self.memory_range(address, len).is_some()
    }

    fn read_user_memory(&self, address: usize, destination: &mut [u8]) -> VmResult {
        let range = self
            .memory_range(address, destination.len())
            .ok_or(VmError::BadAddress)?;
        destination.copy_from_slice(&self.memory[range]);
        Ok(())
    }

    fn write_user_memory(&mut self, address: usize, source: &[u8]) -> VmResult {
        let range = self
            .memory_range(address, source.len())
            .ok_or(VmError::BadAddress)?;
        self.memory[range].copy_from_slice(source);
        Ok(())
    }
}

pub fn dispatch_example(context: &mut ExampleContext) -> Option<SyscallRestart> {
    HANDLER(context)
}
