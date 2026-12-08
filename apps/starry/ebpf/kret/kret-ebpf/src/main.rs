#![no_std]
#![no_main]
#![allow(unexpected_cfgs)]
use aya_ebpf::{EbpfContext, macros::kretprobe, programs::RetProbeContext};
use aya_log_ebpf::info;

#[kretprobe]
pub fn kret(ctx: RetProbeContext) -> u32 {
    info!(
        &ctx,
        "sys_getpid caller={} returned_pid={}",
        ctx.tgid(),
        ctx.ret::<u64>()
    );
    0
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
