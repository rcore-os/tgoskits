#![no_std]
#![no_main]

use aya_ebpf::{
    helpers::bpf_probe_read_user_str_bytes,
    macros::{map, tracepoint},
    maps::PerCpuArray,
    programs::TracePointContext,
};
use aya_log_ebpf::info;

const MAX_PATH: usize = 4096;

// The loader obtains this offset from the running kernel before loading the eBPF program.
#[unsafe(no_mangle)]
static FILENAME_OFFSET: u32 = 0;

#[repr(C)]
pub struct Buf {
    pub buf: [u8; MAX_PATH],
}

#[map]
pub static mut BUF: PerCpuArray<Buf> = PerCpuArray::with_max_entries(1, 0); //

#[tracepoint]
pub fn mytrace(ctx: TracePointContext) -> u32 {
    match try_mytrace(ctx) {
        Ok(ret) => ret,
        Err(ret) => ret,
    }
}

fn try_mytrace(ctx: TracePointContext) -> Result<u32, u32> {
    // info!(&ctx, "tracepoint sys_enter_openat called");
    match try_aya_tracepoint_echo_open(&ctx) {
        Ok(_) => Ok(0),
        Err(e) => {
            info!(&ctx, "tracepoint sys_enter_openat called, error: {}", e);
            Err(e as u32)
        }
    }
}

#[allow(static_mut_refs)]
fn try_aya_tracepoint_echo_open(ctx: &TracePointContext) -> Result<u32, i64> {
    // A volatile read keeps LLVM from folding the loader-supplied value to zero.
    let offset = unsafe { core::ptr::read_volatile(&raw const FILENAME_OFFSET) };
    if let Ok(filename_addr) = unsafe { ctx.read_at::<u64>(offset as usize) } {
        // get the map-backed buffer that we're going to use as storage for the filename
        let buf = unsafe {
            let ptr = BUF.get_ptr_mut(0).ok_or(0)?; //

            &mut *ptr
        };

        // read the filename
        let filename = unsafe {
            core::str::from_utf8_unchecked(bpf_probe_read_user_str_bytes(
                filename_addr as *const u8,
                &mut buf.buf,
            )?)
        };

        if filename.len() < MAX_PATH {
            // log the filename
            info!(
                ctx,
                "Kernel tracepoint sys_enter_openat called, filename :{}", filename
            );
        }
    }
    Ok(0)
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
