use aya::{maps::HashMap, programs::TracePoint};
use log::debug;
use tokio::time;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::builder()
        .filter_level(log::LevelFilter::Warn)
        .format_timestamp(None)
        .init();

    // Bump the memlock rlimit. This is needed for older kernels that don't use the
    // new memcg based accounting, see https://lwn.net/Articles/837122/
    let rlim = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    let ret = unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };
    if ret != 0 {
        debug!("remove limit on locked memory failed, ret is: {ret}");
    }

    // This will include your eBPF object file as raw bytes at compile-time and load it at
    // runtime. This approach is recommended for most real-world use cases. If you would
    // like to specify the eBPF program at runtime rather than at compile-time, you can
    // reach for `Bpf::load_file` instead.
    let mut ebpf = aya::Ebpf::load(aya::include_bytes_aligned!(concat!(
        env!("OUT_DIR"),
        "/syscall_count"
    )))?;

    let program: &mut TracePoint = ebpf.program_mut("syscall_ebpf").unwrap().try_into()?;
    program.load()?;
    program.attach("raw_syscalls", "sys_enter")?;
    log::info!("attached raw_syscalls:sys_enter tracepoint");

    // Issue exactly one raw write(2) inside the counting window and require it
    // to succeed. The probe must record this syscall under libc::SYS_write (1
    // on x86_64, 64 on aarch64/riscv64/loongarch64); a probe filter that drops
    // this id turns the check below into a hard failure.
    let payload = b"syscall_count\n";
    let null_fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY) };
    if null_fd < 0 {
        anyhow::bail!(
            "failed to open /dev/null for the write probe: {}",
            std::io::Error::last_os_error()
        );
    }
    let written =
        unsafe { libc::syscall(libc::SYS_write, null_fd, payload.as_ptr(), payload.len()) };
    unsafe { libc::close(null_fd) };
    if written != payload.len() as libc::c_long {
        anyhow::bail!(
            "raw write(2) to /dev/null failed: wrote {written} of {} bytes",
            payload.len()
        );
    }

    for _ in 0..64 {
        unsafe {
            libc::getpid();
        }
        time::sleep(time::Duration::from_millis(10)).await;
    }

    let write_id = libc::SYS_write as u32;
    let getpid_id = libc::SYS_getpid as u32;
    let syscall_list: HashMap<_, u32, u32> = HashMap::try_from(ebpf.map("SYSCALL_LIST").unwrap())?;
    let mut total = 0u32;
    let mut distinct = 0u32;
    let mut write_count = 0u32;
    let mut getpid_count = 0u32;
    for item in syscall_list.iter() {
        let (key, value) = item?;
        println!("syscall: {key}, count: {value}");
        if key == getpid_id {
            getpid_count = value;
        }
        if key == write_id {
            write_count = value;
        }
        total = total.saturating_add(value);
        distinct += 1;
    }

    if total == 0 {
        anyhow::bail!("SYSCALL_COUNT_FAIL: no syscall records were captured");
    }

    // Sanity: the capture pipeline itself must have recorded the getpid(2)
    // control calls made above.
    if getpid_count == 0 {
        anyhow::bail!(
            "SYSCALL_COUNT_FAIL: getpid(2) (id {getpid_id}) control was not recorded; syscall capture is broken"
        );
    }

    // Regression: the successful raw write(2) above must appear in the map.
    if write_count == 0 {
        anyhow::bail!(
            "SYSCALL_COUNT_FAIL: successful write(2) (id {write_id}) inside the counting window was not recorded; the probe filter drops it"
        );
    }

    println!(
        "SYSCALL_COUNT_PASS: {total} records across {distinct} syscall ids (getpid id {getpid_id}: {getpid_count}, write id {write_id}: {write_count})"
    );

    Ok(())
}
