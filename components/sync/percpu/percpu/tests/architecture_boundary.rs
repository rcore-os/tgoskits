use std::{fs, path::Path};

#[test]
fn architecture_register_code_is_owned_by_cpu_local() {
    let percpu_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_dir = workspace_dir(percpu_dir);
    let cpu_local_dir = workspace_dir.join("components/sync/cpu-local");

    assert!(cpu_local_dir.join("src/register/mod.rs").is_file());
    assert!(percpu_dir.join("src/template.rs").is_file());
    for removed in [
        "src/imp.rs",
        "src/linked_layout.rs",
        "src/custom/mod.rs",
        "src/naive.rs",
    ] {
        assert!(
            !percpu_dir.join(removed).exists(),
            "ax-percpu retains unsupported backend {removed}"
        );
    }

    let manifest = read(&percpu_dir.join("Cargo.toml"));
    assert!(manifest.contains("cpu-local"));
    for forbidden_dependency in ["ax-task", "ax-runtime", "axplat-dyn", "ax-cpu"] {
        assert!(
            !manifest.contains(forbidden_dependency),
            "ax-percpu must not depend on {forbidden_dependency}"
        );
    }

    let forbidden_registers = [
        "asm!",
        "global_asm!",
        "ia32_gs_base",
        "tpidr_el",
        "sscratch",
        "$r21",
        "gs:[",
        "mrc p15",
        "mcr p15",
    ];
    for source_dir in [
        percpu_dir.join("src"),
        percpu_dir.parent().unwrap().join("percpu_macros/src"),
    ] {
        for source in rust_sources(&source_dir) {
            let contents = read(&source).to_ascii_lowercase();
            for token in forbidden_registers {
                assert!(
                    !contents.contains(token),
                    "{} leaks architecture register token {token:?}",
                    source.display()
                );
            }
        }
    }
}

#[test]
fn linker_contract_uses_one_neutral_template() {
    let percpu_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_dir = workspace_dir(percpu_dir);
    let macro_api = read(
        &percpu_dir
            .parent()
            .unwrap()
            .join("percpu_macros/src/lib.rs"),
    );
    let header = read(&workspace_dir.join("components/sync/cpu-local/src/area.rs"));
    let symbol = read(&workspace_dir.join("components/sync/cpu-local/src/symbol.rs"));

    for section in [".percpu.template.storage", ".percpu.init", ".percpu.align"] {
        assert!(
            macro_api.contains(section),
            "def_percpu must emit canonical section {section}"
        );
    }
    assert!(header.contains(".percpu.template.header"));
    assert!(header.contains(".percpu.template.end"));
    assert!(header.contains("__CPU_LOCAL_AREA_PREFIX"));
    assert!(header.contains("__CPU_LOCAL_TEMPLATE_END"));
    assert!(symbol.contains("checked_sub") && symbol.contains("checked_add"));

    for script in [
        percpu_dir.join("host-test.ld"),
        workspace_dir.join("components/sync/scope-local/host-test.ld"),
        workspace_dir.join("boot/someboot/src/ld/data.ld"),
    ] {
        let linker = read(&script);
        let prefix = linker
            .find("KEEP(*(.percpu.template.header))")
            .unwrap_or_else(|| panic!("{} must retain the fixed prefix", script.display()));
        let storage = linker
            .find("SORT_BY_NAME(.percpu.template.storage*)")
            .unwrap_or_else(|| panic!("{} must retain generated storage", script.display()));
        let end = linker
            .find("KEEP(*(.percpu.template.end))")
            .unwrap_or_else(|| panic!("{} must retain the end sentinel", script.display()));
        assert!(prefix < storage && storage < end);
        for contract in [
            "__PERCPU_INIT_START",
            "__PERCPU_INIT_END",
            "__PERCPU_ALIGN_START",
            "__PERCPU_ALIGN_END",
            "__PERCPU_TEMPLATE_ALIGN_START",
            "__PERCPU_TEMPLATE_ALIGN_END",
            "MAX(64, ALIGNOF(.percpu.template))",
        ] {
            assert!(
                linker.contains(contract),
                "{} is missing linker contract {contract}",
                script.display()
            );
        }
    }
}

#[test]
fn cpu_pin_does_not_create_safe_mutable_aliases() {
    let percpu_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let area_api = read(&percpu_dir.join("src/area.rs"));
    let value_api = read(&percpu_dir.join("src/value.rs"));
    let macro_api = read(
        &percpu_dir
            .parent()
            .unwrap()
            .join("percpu_macros/src/lib.rs"),
    );

    assert!(macro_api.contains("align_of::<#storage_type>()"));
    for atomic in [
        "AtomicBool",
        "AtomicU8",
        "AtomicU16",
        "AtomicU32",
        "AtomicU64",
        "AtomicUsize",
    ] {
        assert!(macro_api.contains(atomic));
    }
    assert!(value_api.contains("pub fn with_current_mut"));
    assert!(value_api.contains("&ExclusiveCpu<'_>"));
    assert!(value_api.contains("T: Sync") && value_api.contains("pub fn with_current"));
    assert!(value_api.contains("T::load(S::current_ptr(pin))"));
    assert!(value_api.contains("T::store(S::current_ptr(pin), value)"));
    assert!(!area_api.contains("CpuPin::new_unchecked"));
}

#[test]
fn safe_current_access_requires_a_verified_scoped_cpu_pin() {
    let percpu_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let area_api = read(&percpu_dir.join("src/area.rs"));
    let value_api = read(&percpu_dir.join("src/value.rs"));
    let library = read(&percpu_dir.join("src/lib.rs"));

    assert!(!area_api.contains("pub struct BoundCpuPin"));
    assert!(area_api.contains("pub fn current_area(pin: &CpuPin<'_>)"));
    assert!(value_api.contains("pin: &CpuPin<'_>"));
    assert!(
        area_api.contains(
            "pub(crate) fn checked_symbol_ptr<T>(base: usize, offset: usize) -> NonNull<T>"
        )
    );
    assert!(area_api.contains("checked_add(offset)"));
    assert!(library.contains("checked_symbol_ptr::<T>(pin.area().base(), offset)"));
    assert!(!library.contains("platform::current_cpu_binding()"));
    assert!(!library.contains("current_area_base_raw"));
}

#[test]
fn typed_values_are_constructed_only_in_final_runtime_areas() {
    let percpu_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_dir = workspace_dir(percpu_dir);
    let macro_api = read(
        &percpu_dir
            .parent()
            .unwrap()
            .join("percpu_macros/src/lib.rs"),
    );
    let initialization = read(&percpu_dir.join("src/initialization.rs"));
    let descriptor = read(&percpu_dir.join("src/descriptor.rs"));
    let someboot = read(&workspace_dir.join("boot/someboot/src/smp/mod.rs"));
    let platform = read(&workspace_dir.join("platforms/common/somehal/src/lib.rs"));
    let layout = read(&workspace_dir.join("boot/someboot/src/smp/layout.rs"));

    assert!(macro_api.contains("MaybeUninit<#storage_type>"));
    assert!(macro_api.contains("PerCpuInitRegistration"));
    // Offset validation belongs to initialization before layout publication;
    // current access can reuse the immutable, already validated geometry.
    assert!(descriptor.contains("self.storage_address.checked_sub(template_base)"));
    assert!(initialization.contains("validate_init_records"));
    assert!(initialization.contains("validate_prefixes"));
    assert!(initialization.contains("initialize_area"));
    assert!(platform.contains("ax_percpu::initialize_layout"));
    assert!(!someboot.contains("__percpu_initialize_layout"));
    assert!(someboot.contains("publish_percpu_layout"));

    let allocation = function_body(&layout, "pub(crate) fn initialize_cpu_areas(");
    assert!(allocation.contains("write_bytes"));
    assert!(!allocation.contains("copy_nonoverlapping"));
    assert!(!allocation.contains("PerCpuMeta {"));
    assert!(!allocation.contains("publish_percpu_layout"));
}

#[test]
fn typed_initializer_registration_is_an_explicit_unsafe_boundary() {
    let percpu_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let descriptor = read(&percpu_dir.join("src/descriptor.rs"));
    let macro_api = read(
        &percpu_dir
            .parent()
            .unwrap()
            .join("percpu_macros/src/lib.rs"),
    );

    assert!(descriptor.contains("pub const unsafe fn new(\n        storage_address:"));
    assert!(descriptor.contains("pub const unsafe fn new(describe:"));
    assert!(descriptor.contains("The thunk must remain deterministic"));
    assert!(macro_api.contains("PerCpuInitDescriptor::new("));
    assert!(macro_api.contains("PerCpuInitRegistration::new(#descriptor_name)"));
}

fn workspace_dir(crate_dir: &Path) -> &Path {
    crate_dir
        .ancestors()
        .find(|root| root.join("tools/axbuild/Cargo.toml").is_file())
        .expect("the test requires a TGOSKits checkout")
}

fn read(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

fn rust_sources(directory: &Path) -> Vec<std::path::PathBuf> {
    let mut pending = vec![directory.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", directory.display()))
        {
            let path = entry.expect("source entry must be readable").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                sources.push(path);
            }
        }
    }
    sources
}

fn function_body<'source>(source: &'source str, signature: &str) -> &'source str {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("missing function {signature}"));
    let body = &source[start..];
    let open = body.find('{').expect("function must have a body");
    let mut depth = 0usize;
    for (index, byte) in body.as_bytes()[open..].iter().copied().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &body[open + 1..open + index];
                }
            }
            _ => {}
        }
    }
    panic!("unterminated function body for {signature}")
}
