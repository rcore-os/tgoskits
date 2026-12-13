use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[path = "build_support/linker.rs"]
mod linker;

use linker::{LinkerArch, LinkerConfig, render_linker_script, source_paths};

fn main() {
    let kernel_tls = std::env::var_os("CARGO_FEATURE_TLS").is_some()
        && std::env::var_os("CARGO_FEATURE_USPACE").is_none();
    println!("cargo::rustc-check-cfg=cfg(kernel_tls)");
    if kernel_tls {
        println!("cargo::rustc-cfg=kernel_tls");
    }

    println!("cargo::rustc-check-cfg=cfg(efi)");
    println!("cargo::rustc-check-cfg=cfg(page_size_4k)");
    println!("cargo::rustc-check-cfg=cfg(page_size_16k)");
    println!("cargo::rustc-check-cfg=cfg(uspace)");
    println!("cargo::rustc-check-cfg=cfg(hv)");

    // Native UEFI applications consume library capabilities only. Target mode,
    // unlike additive Cargo features, cannot enable a second kernel entry.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("uefi") {
        if std::env::var_os("CARGO_FEATURE_EFI").is_some() {
            println!("cargo::rustc-cfg=efi");
        }
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    println!("cargo:rustc-link-search={}", out_dir.display());

    if std::env::var("CARGO_FEATURE_EFI").is_ok() {
        println!("cargo:rustc-cfg=efi");
    }

    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let uspace = std::env::var("CARGO_FEATURE_USPACE").is_ok();
    let hv = std::env::var("CARGO_FEATURE_HV").is_ok();

    let mut build = Build {
        arch: Arch::from(arch.as_str()),
        out_dir,
        kernel_vaddr: 0x200000,
        kernel_paddr: 0x200000,
        page_offset: 0,
        efi_image_base: 0,
        uspace,
        kernel_tls,
        hv,
        page_size: 4096,
        builtin_dtb: None,
        builtin_initramfs: None,
    };

    build.prepare();

    if build.hv {
        println!("cargo:rustc-cfg=hv");
    } else if build.uspace {
        println!("cargo:rustc-cfg=uspace");
    }
    if build.page_size == 4096 {
        println!("cargo:rustc-cfg=page_size_4k");
    } else if build.page_size == 16384 {
        println!("cargo:rustc-cfg=page_size_16k");
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Arch {
    #[default]
    Loongarch64,
    Arch64,
    X86_64,
    Riscv64,
    Riscv32,
}

impl From<&str> for Arch {
    fn from(s: &str) -> Self {
        match s {
            "loongarch64" => Arch::Loongarch64,
            "aarch64" => Arch::Arch64,
            "x86_64" => Arch::X86_64,
            "riscv64" => Arch::Riscv64,
            "riscv32" => Arch::Riscv32,
            _ => panic!("unsupported target arch: {s}"),
        }
    }
}

#[derive(Default)]
struct Build {
    arch: Arch,
    out_dir: PathBuf,
    kernel_vaddr: u64,
    kernel_paddr: u64,
    page_offset: u64,
    efi_image_base: u64,
    uspace: bool,
    kernel_tls: bool,
    hv: bool,
    page_size: usize,
    builtin_dtb: Option<PathBuf>,
    builtin_initramfs: Option<PathBuf>,
}

impl Build {
    const LD_NAME: &'static str = "someboot.x";

    fn prepare(&mut self) {
        self.builtin_dtb = env_path("SOMEBOOT_BUILTIN_DTB");
        self.builtin_initramfs = env_path("SOMEBOOT_BUILTIN_INITRAMFS");
        if let Some(path) = &self.builtin_initramfs {
            validate_initramfs(path);
        }

        for path in source_paths() {
            println!("cargo:rerun-if-changed={path}");
        }

        match self.arch {
            Arch::Loongarch64 => self.prepare_loongarch64(),
            Arch::Arch64 => self.prepare_aarch64(),
            Arch::X86_64 => self.prepare_x86_64(),
            Arch::Riscv64 => self.prepare_riscv64(),
            Arch::Riscv32 => self.prepare_riscv32(),
        }

        self.gen_defines();
    }

    fn prepare_aarch64(&mut self) {
        println!("cargo::rustc-check-cfg=cfg(hard_float)");

        if self.hv {
            self.uspace = false;
            self.kernel_vaddr = 0xffff_8000_0000;
        } else {
            self.uspace = true;
            self.kernel_vaddr = 0xffff_ffff_8000_0000;
        }

        if std::env::var("CARGO_FEATURE_EFI").is_ok() {
            println!("cargo:rustc-cfg=efi");
        }
        self.write_linker_script(LinkerArch::Aarch64);
    }

    fn prepare_loongarch64(&mut self) {
        if self.hv {
            self.kernel_paddr = 0x8000_0000;
            self.efi_image_base = self.kernel_paddr;
        }
        self.kernel_vaddr = 0xffff_ffff_8000_0000;

        println!("cargo:rustc-cfg=efi");

        self.write_linker_script(LinkerArch::Loongarch64);
    }

    fn prepare_x86_64(&mut self) {
        self.kernel_vaddr = 0xffff_ffff_8000_0000;

        println!("cargo:rustc-cfg=efi");

        self.write_linker_script(LinkerArch::X86_64);
    }

    fn prepare_riscv64(&mut self) {
        self.kernel_paddr = env_u64("SOMEBOOT_RISCV64_KERNEL_LOAD_PADDR").unwrap_or(0x8020_0000);
        if self.uspace || self.hv {
            self.kernel_vaddr = 0xffff_ffff_8000_0000;
        } else {
            self.kernel_vaddr = self.kernel_paddr;
        }

        self.write_linker_script(LinkerArch::Riscv64);
    }

    fn prepare_riscv32(&mut self) {
        self.kernel_paddr = env_u64("SOMEBOOT_RISCV32_KERNEL_LOAD_PADDR").unwrap_or(0x8040_0000);
        if self.uspace || self.hv {
            self.kernel_vaddr =
                env_u64("SOMEBOOT_RISCV32_KERNEL_LOAD_VADDR").unwrap_or(0xC000_0000);
            self.page_offset = env_u64("SOMEBOOT_RISCV32_PAGE_OFFSET").unwrap_or(0xC000_0000);
        } else {
            self.kernel_vaddr = self.kernel_paddr;
            self.page_offset = 0;
        }

        self.write_linker_script(LinkerArch::Riscv32);
    }

    fn write_linker_script(&self, arch: LinkerArch) {
        let ld = render_linker_script(
            arch,
            LinkerConfig {
                kernel_load_vaddr: self.kernel_vaddr,
                kernel_load_paddr: self.kernel_paddr,
                kernel_tls: self.kernel_tls,
            },
        );
        let ld_dst = self.out_dir.join(Self::LD_NAME);
        fs::write(ld_dst, ld).unwrap();
    }

    fn gen_defines(&self) {
        let kernel_load_vaddr = self.kernel_vaddr as usize;
        let kernel_load_paddr = self.kernel_paddr as usize;
        let kernel_page_offset = self.page_offset as usize;
        let efi_image_base = self.efi_image_base as usize;
        let defines = quote::quote! {
            #[allow(dead_code)]
            pub const VM_LOAD_ADDRESS: usize = #kernel_load_vaddr;
            #[allow(dead_code)]
            pub const KERNEL_LOAD_ADDRESS: usize = #kernel_load_paddr;
            #[allow(dead_code)]
            pub const KERNEL_PAGE_OFFSET: usize = #kernel_page_offset;
            #[allow(dead_code)]
            pub const EFI_IMAGE_BASE: usize = #efi_image_base;
        };
        let syntax_tree = syn::parse2(defines).unwrap();
        let formatted = prettyplease::unparse(&syntax_tree);
        let mut out_file = fs::File::create(self.out_dir.join("defines.rs")).unwrap();
        out_file.write_all(formatted.as_bytes()).unwrap();

        let builtin = match &self.builtin_dtb {
            Some(path) => {
                let path = path.to_string_lossy();
                quote::quote! {
                    pub(crate) static BUILTIN_DTB: &[u8] = include_bytes!(#path);
                }
            }
            None => quote::quote! {
                pub(crate) static BUILTIN_DTB: &[u8] = &[];
            },
        };
        let syntax_tree = syn::parse2(builtin).unwrap();
        let formatted = prettyplease::unparse(&syntax_tree);
        let mut out_file = fs::File::create(self.out_dir.join("builtin_dtb.rs")).unwrap();
        out_file.write_all(formatted.as_bytes()).unwrap();

        let builtin = match &self.builtin_initramfs {
            Some(path) => {
                let path = path.to_string_lossy();
                quote::quote! {
                    pub(crate) static BUILTIN_INITRAMFS: &[u8] = include_bytes!(#path);
                }
            }
            None => quote::quote! {
                pub(crate) static BUILTIN_INITRAMFS: &[u8] = &[];
            },
        };
        let syntax_tree = syn::parse2(builtin).unwrap();
        let formatted = prettyplease::unparse(&syntax_tree);
        let mut out_file = fs::File::create(self.out_dir.join("builtin_initramfs.rs")).unwrap();
        out_file.write_all(formatted.as_bytes()).unwrap();
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    println!("cargo:rerun-if-env-changed={name}");
    let configured = PathBuf::from(std::env::var_os(name)?);
    let path = if configured.is_absolute() {
        configured
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(configured)
    };
    let path =
        fs::canonicalize(&path).unwrap_or_else(|err| panic!("{name} {}: {err}", path.display()));
    println!("cargo:rerun-if-changed={}", path.display());
    Some(path)
}

/// Rejects malformed newc archives before they are embedded into the image.
fn validate_initramfs(path: &Path) {
    let data = fs::read(path)
        .unwrap_or_else(|err| panic!("SOMEBOOT_BUILTIN_INITRAMFS {}: {err}", path.display()));
    let mut off = 0usize;
    loop {
        assert!(
            data.len() >= off + 110 && &data[off..off + 6] == b"070701",
            "SOMEBOOT_BUILTIN_INITRAMFS {}: bad newc header at {off:#x}",
            path.display()
        );
        let field = |index: usize| -> usize {
            let start = off + 6 + 8 * index;
            let text = std::str::from_utf8(&data[start..start + 8])
                .unwrap_or_else(|_| panic!("{}: non-ASCII header field", path.display()));
            usize::from_str_radix(text, 16)
                .unwrap_or_else(|_| panic!("{}: bad header field `{text}`", path.display()))
        };
        let size = field(6);
        let namesize = field(11);
        assert!(
            namesize > 0 && data.len() >= off + 110 + namesize,
            "{}: truncated name",
            path.display()
        );
        off += 110;
        let name = &data[off..off + namesize - 1];
        off += namesize;
        let pad = (4 - off % 4) % 4;
        assert!(
            data.len() >= off + pad && data[off..off + pad].iter().all(|byte| *byte == 0),
            "{}: nonzero name padding for {:?}",
            path.display(),
            String::from_utf8_lossy(name)
        );
        off += pad;
        if name == b"TRAILER!!!" {
            assert_eq!(off, data.len(), "{}: data after TRAILER", path.display());
            return;
        }
        assert!(
            data.len() >= off + size,
            "{}: truncated file data",
            path.display()
        );
        off += size;
        let pad = (4 - off % 4) % 4;
        assert!(
            data.len() >= off + pad && data[off..off + pad].iter().all(|byte| *byte == 0),
            "{}: nonzero data padding",
            path.display()
        );
        off += pad;
    }
}

fn env_u64(name: &str) -> Option<u64> {
    println!("cargo:rerun-if-env-changed={name}");
    let value = std::env::var(name).ok()?;
    let value = value.replace('_', "");
    let value = value.trim();
    if let Some(hex) = value.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).ok()
    } else {
        value.parse().ok()
    }
}
