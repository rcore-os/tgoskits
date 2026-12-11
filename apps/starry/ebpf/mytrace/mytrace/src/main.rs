use std::{fs, io::ErrorKind, mem::size_of, path::Path};

use anyhow::{Context, bail};
use aya::{EbpfLoader, programs::TracePoint};
#[rustfmt::skip]
use log::{debug, warn};
use tokio::signal;

const OPENAT_FORMAT: &str = "events/syscalls/sys_enter_openat/format";

fn openat_filename_offset() -> anyhow::Result<u32> {
    for tracefs in ["/sys/kernel/tracing", "/sys/kernel/debug/tracing"] {
        let path = Path::new(tracefs).join(OPENAT_FORMAT);
        let format = match fs::read_to_string(&path) {
            Ok(format) => format,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };

        for line in format.lines() {
            let Some((field, layout)) = line
                .trim()
                .strip_prefix("field:")
                .and_then(|line| line.split_once("offset:"))
            else {
                continue;
            };
            let name = field.trim().trim_end_matches(';').split_whitespace().last();
            if !matches!(name, Some("filename" | "path")) {
                continue;
            }
            let Some((offset, size)) = layout.split_once(';').and_then(|(offset, rest)| {
                let size = rest.trim_start().strip_prefix("size:")?.split(';').next()?;
                Some((
                    offset.trim().parse::<u32>().ok()?,
                    size.trim().parse::<usize>().ok()?,
                ))
            }) else {
                bail!("invalid openat path field layout in {}", path.display());
            };
            if size != size_of::<u64>() {
                bail!(
                    "unsupported openat path field size {size} in {}",
                    path.display()
                );
            }
            return Ok(offset);
        }
        bail!("missing openat path field in {}", path.display());
    }
    bail!("cannot find {OPENAT_FORMAT} in tracefs");
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::builder()
        .filter_level(log::LevelFilter::Info)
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
    let filename_offset = openat_filename_offset()?;
    let mut ebpf = EbpfLoader::new()
        .override_global("FILENAME_OFFSET", &filename_offset, true)
        .load(aya::include_bytes_aligned!(concat!(
            env!("OUT_DIR"),
            "/mytrace"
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
    let program: &mut TracePoint = ebpf.program_mut("mytrace").unwrap().try_into()?;
    program.load()?;
    program.attach("syscalls", "sys_enter_openat")?;
    log::info!("sys_enter_openat path field offset: {filename_offset}");

    let ctrl_c = signal::ctrl_c();
    println!("Waiting for Ctrl-C...");
    ctrl_c.await?;
    println!("Exiting...");

    Ok(())
}
