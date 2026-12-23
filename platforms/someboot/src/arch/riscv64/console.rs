pub struct Console;

impl crate::console::ArchConsoleOps for Console {
    fn init() -> bool {
        crate::console::set_sbi_output();
        true
    }

    fn write_bytes(bytes: &[u8]) -> usize {
        for &byte in bytes {
            #[allow(deprecated)]
            {
                sbi_rt::legacy::console_putchar(byte as usize);
            }
        }
        bytes.len()
    }

    fn read_byte() -> Option<u8> {
        #[allow(deprecated)]
        let ch = sbi_rt::legacy::console_getchar();
        if ch == usize::MAX {
            None
        } else {
            Some(ch as u8)
        }
    }
}
