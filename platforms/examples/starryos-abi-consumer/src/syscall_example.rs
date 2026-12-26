use core::ops::Range;

use starryos::{
    PrimaryBoot, StarryError, StarryResult,
    user_abi::{
        SyscallHandler, SyscallRestart, UserMemoryAccess, UserSyscallContext, VmError, VmResult,
    },
};

const READ_ONE_BYTE: usize = 0x7000;

pub fn start(boot: PrimaryBoot) -> ! {
    starryos::start_with_syscall_handler(boot, HANDLER)
}

pub const HANDLER: SyscallHandler = read_one_byte;

fn read_one_byte(context: &mut dyn UserSyscallContext) -> Option<SyscallRestart> {
    if context.syscall_number() != READ_ONE_BYTE {
        return None;
    }
    let result = read_argument_byte(context);
    context.set_syscall_result(match result {
        Ok(byte) => usize::from(byte),
        Err(error) => (-(error.linux_errno().into_raw() as isize)) as usize,
    });
    Some(SyscallRestart::Suppressed)
}

fn read_argument_byte(context: &dyn UserSyscallContext) -> StarryResult<u8> {
    let address = context
        .syscall_argument(0)
        .ok_or(StarryError::InvalidInput)?;
    let mut value = [0u8];
    context.read_user_memory(address, &mut value)?;
    Ok(value[0])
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
