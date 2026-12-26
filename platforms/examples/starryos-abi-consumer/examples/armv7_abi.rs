#![no_std]
#![no_main]

use core::{arch::asm, hint::black_box};

use starryos_abi_consumer::{ExampleContext, READ_ONE_BYTE, dispatch_example};

fn exit(status: u32) -> ! {
    // SAFETY: the ARM Linux EABI exit syscall terminates the current process.
    unsafe { asm!("svc 0", in("r0") status, in("r7") 1u32, options(noreturn)) }
}

#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    let mut context = black_box(ExampleContext {
        number: READ_ONE_BYTE,
        argument: 1,
        instruction_pointer: 0x1000,
        stack_pointer: 0x2000,
        result: 0,
        memory: [1, 42, 2, 3],
    });
    let valid = dispatch_example(&mut context).is_some() && context.result == 42;
    context.argument = usize::MAX;
    let bad_address = (-14isize) as usize;
    let invalid = dispatch_example(&mut context).is_some() && context.result == bad_address;
    context.number = 0;
    let delegated = dispatch_example(&mut context).is_none() && context.result == bad_address;
    if !(valid && invalid && delegated) {
        exit(1);
    }

    let message = b"STARRY_ARMV7_ABI_PASSED\n";
    // SAFETY: the write syscall reads the live static buffer and uses fd 1.
    unsafe {
        asm!(
            "svc 0",
            inlateout("r0") 1u32 => _,
            in("r1") message.as_ptr(),
            in("r2") message.len(),
            in("r7") 4u32,
        )
    };
    exit(0)
}
