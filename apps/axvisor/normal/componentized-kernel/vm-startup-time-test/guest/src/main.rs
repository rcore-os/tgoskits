//! Interactive ArceOS guest for measuring creation through shell readiness.
use std::io::{self, Read, Write};

#[cfg(feature = "arceos")]
use ax_std as _;

fn main() -> io::Result<()> {
    // Let the serial worker service queued boot logs before the prompt.
    std::thread::yield_now();
    let mut stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut line = Vec::with_capacity(64);
    writeln!(stdout, "ArceOS startup shell")?;
    loop {
        // The first flushed prompt marks readiness for the host-side timer.
        stdout.write_all(b"arceos:/$ ")?;
        stdout.flush()?;
        line.clear();
        loop {
            let mut byte = [0];
            stdin.read_exact(&mut byte)?;
            match byte[0] {
                b'\r' | b'\n' => break,
                8 | 127 if !line.is_empty() => {
                    line.pop();
                    stdout.write_all(b"\x08 \x08")?;
                }
                32..=126 if line.len() < 64 => {
                    line.push(byte[0]);
                    stdout.write_all(&byte)?;
                }
                _ => continue,
            }
            stdout.flush()?;
        }
        writeln!(stdout)?;
        match line.as_slice() {
            b"uname" => writeln!(
                stdout,
                "ArceOS {} {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::ARCH
            )?,
            b"" => {}
            _ => writeln!(stdout, "Available command: uname")?,
        }
    }
}

#[cfg(feature = "arceos")]
axplat_dyn::default_platform!(Machine);

#[cfg(feature = "arceos")]
#[axplat_dyn::primary_cpu]
fn start_primary(boot: arceos::platform::boot::PrimaryBoot) -> ! {
    arceos::Kernel::<Machine>::new(boot).run_rust_main()
}

#[cfg(feature = "arceos")]
#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: arceos::platform::boot::SecondaryBoot) -> ! {
    arceos::Kernel::<Machine>::start_secondary(boot)
}
