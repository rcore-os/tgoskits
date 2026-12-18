use crate::{boot_cell::BootCell, console::EarlyUartInitError};

static CMDLINE: BootCell<[u8; 0x1000]> = BootCell::new([0; 0x1000]);
/// Whether the boot protocol supplied an authoritative command line, including
/// an explicitly empty one. A built-in fallback must not replace it.
static HANDOFF_SET: BootCell<bool> = BootCell::new(false);

const BUILDIN_CMDLINE: Option<&str> = option_env!("KERNEL_BUILTIN_CMDLINE");

pub(crate) fn set_cmdline(cmdline: &str) {
    let bytes = cmdline.as_bytes();
    let len = bytes.len().min(CMDLINE.len() - 1);

    // SAFETY: EFI and FDT startup install arguments on the boot CPU before
    // retaining any argument borrow or starting secondary CPUs.
    unsafe {
        CMDLINE.update(|cmd| {
            cmd[..len].copy_from_slice(&bytes[..len]);
            cmd[len] = 0;
        });
        HANDOFF_SET.update(|set| *set = true);
    }
}

/// Returns the kernel command line from firmware handoff or the image default.
pub fn cmdline() -> Option<&'static str> {
    if !*HANDOFF_SET {
        return BUILDIN_CMDLINE;
    }

    let len = CMDLINE
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(CMDLINE.len());
    Some(unsafe { core::str::from_utf8_unchecked(&CMDLINE[..len]) })
}

pub(crate) fn has_handoff_cmdline() -> bool {
    *HANDOFF_SET
}

pub fn var(key: &str) -> Option<&'static str> {
    let cmdline = cmdline()?;

    for pair in cmdline.split_whitespace() {
        if let Some(pos) = pair.find('=') {
            let (k, v) = pair.split_at(pos);
            if k == key {
                return Some(&v[1..]);
            }
        }
    }
    None
}

/// Explicit register access mode from the kernel command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EarlyconIo {
    Io,
    Mmio,
    Mmio16,
    Mmio32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct EarlyconConfig {
    pub uart_type: &'static str,
    /// The UART binding resolves an omitted access mode.
    pub io_type: Option<EarlyconIo>,
    pub base_addr: Option<usize>,
    pub options: Option<&'static str>,
}

fn parse_earlycon_argument(
    val: &'static str,
) -> Option<Result<EarlyconConfig, EarlyUartInitError>> {
    // Accept <drv>, <drv>,<addr>[,<opts>] and <drv>,<io>,<addr>[,<opts>].
    // Preserve an omitted I/O mode for the UART binding to resolve.

    // Parsed fields borrow from the static kernel command line.
    let s: &'static str = val.trim();
    if s.is_empty() {
        return None;
    }

    let mut parts = s.split(',');
    let first_raw = parts.next()?;
    let first = first_raw.trim();

    // Normalize 8250 aliases. Keep `xscale` for the MMIO variant that sets IER.UUE.
    let uart_type: &'static str = match first {
        "uart" | "uart8250" | "8250" | "ns16550" | "ns16550a" => "ns16550",
        _ => first,
    };

    let mut io_type = None;

    let mut base_addr: Option<usize> = None;
    let mut options: Option<&'static str> = None;

    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if part.contains("io") {
            io_type = Some(match part {
                "io" => EarlyconIo::Io,
                "mmio" => EarlyconIo::Mmio,
                "mmio16" => EarlyconIo::Mmio16,
                "mmio32" => EarlyconIo::Mmio32,
                _ => return Some(Err(EarlyUartInitError::UnsupportedIoMode)),
            });
            continue;
        }
        if part.starts_with("0x") {
            base_addr = parse_usize(part);
            continue;
        }
        options = Some(part);
    }

    Some(Ok(EarlyconConfig {
        uart_type,
        io_type,
        base_addr,
        options,
    }))
}

pub(crate) fn earlycon() -> Option<Result<EarlyconConfig, EarlyUartInitError>> {
    parse_earlycon_argument(var("earlycon")?)
}

/// 解析十进制或 0x 开头的十六进制 usize
fn parse_usize(s: &str) -> Option<usize> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        usize::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<usize>().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::{EarlyUartInitError, EarlyconIo, parse_earlycon_argument};

    #[test]
    fn earlycon_arguments_preserve_omitted_access_mode() {
        let omitted = parse_earlycon_argument("ns16550,0x10000000,115200n8")
            .unwrap()
            .unwrap();
        assert_eq!(omitted.io_type, None);
        assert_eq!(omitted.base_addr, Some(0x1000_0000));
        assert_eq!(omitted.options, Some("115200n8"));
        for (argument, mode) in [
            ("uart8250,io,0x10000000,115200n8", EarlyconIo::Io),
            ("uart8250,mmio,0x10000000,115200n8", EarlyconIo::Mmio),
            ("uart8250,mmio16,0x10000000,115200n8", EarlyconIo::Mmio16),
            ("uart8250,mmio32,0x10000000,115200n8", EarlyconIo::Mmio32),
        ] {
            let explicit = parse_earlycon_argument(argument).unwrap().unwrap();
            assert_eq!(explicit.uart_type, omitted.uart_type);
            assert_eq!(explicit.base_addr, omitted.base_addr);
            assert_eq!(explicit.options, omitted.options);
            assert_eq!(explicit.io_type, Some(mode));
            assert_ne!(explicit.io_type, omitted.io_type, "{argument}");
        }
        assert!(parse_earlycon_argument("").is_none());
        assert!(matches!(
            parse_earlycon_argument("ns16550,mmio64,0x10000000"),
            Some(Err(EarlyUartInitError::UnsupportedIoMode))
        ));
    }
}
