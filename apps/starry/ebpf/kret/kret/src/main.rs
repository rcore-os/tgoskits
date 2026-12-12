use aya::programs::KProbe;
#[rustfmt::skip]
use log::{debug, warn};
use std::{
    fs,
    io::{BufRead, BufReader},
};

use tokio::signal;

fn resolve_sysno() -> anyhow::Result<String> {
    let buf = BufReader::new(fs::File::open("/proc/kallsyms")?);
    for line in buf.lines() {
        // Format: "<addr> <type> <name>". Linux may list a prefix symbol
        // before the function entry, and that prefix is not probeable.
        if let Some(name) = line?.split_whitespace().nth(2)
            && name.contains("sys_getpid")
            && !name.starts_with("__pfx_")
        {
            return Ok(name.to_string());
        }
    }
    anyhow::bail!("sys_getpid not found in /proc/kallsyms")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::builder()
        .filter_level(log::LevelFilter::Info)
        .format_timestamp(None)
        .init();

    let target_syscall_entry = resolve_sysno()?;
    println!("kret: kprobe target symbol = {target_syscall_entry}");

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
        "/kret"
    )))?;
    match aya_log::EbpfLogger::init(&mut ebpf) {
        Err(e) => {
            // This can happen if you remove all log statements from your eBPF program.
            warn!("failed to initialize eBPF logger: {e}");
        }
        Ok(logger) => {
            let mut logger =
                tokio::io::unix::AsyncFd::with_interest(logger, tokio::io::Interest::READABLE)?;
            tokio::task::spawn(async move {
                loop {
                    let mut guard = logger.readable_mut().await.unwrap();
                    guard.get_inner_mut().flush();
                    guard.clear_ready();
                }
            });
        }
    }
    let program: &mut KProbe = ebpf.program_mut("kret").unwrap().try_into()?;
    program.load()?;
    // TODO: support mangled symbol name
    program.attach(target_syscall_entry, 0)?;

    let ctrl_c = signal::ctrl_c();
    println!("Waiting for Ctrl-C...");
    ctrl_c.await?;
    println!("Exiting...");

    Ok(())
}
