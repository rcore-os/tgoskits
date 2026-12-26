//! LoongArch CPU-anchor ownership contract.

const REGISTER: &str = include_str!("../../../arch/ax-cpu/src/arch/loongarch64/registers.rs");
const BACKEND: &str =
    include_str!("../../../../platforms/common/axplat-arch/src/local/loongarch64.rs");

#[test]
fn current_anchor_verifies_the_live_r21_against_ks3() {
    assert!(
        REGISTER.contains("move {base}, $r21")
            && REGISTER.contains("csrrd {shadow}, {scratch}")
            && REGISTER.contains("scratch = const 0x30 + KSAVE_PERCPU")
            && REGISTER.contains("KSAVE_PERCPU: usize = 3"),
        "the CPU instruction wrapper must read the live r21 and its KS3 area-base mirror"
    );
    let semantic = BACKEND.split_whitespace().collect::<String>();
    assert!(
        semantic.contains("let(area_base,shadow)=registers::read_cpu_anchor();")
            && semantic.contains("assert_eq!(area_base,shadow,")
            && semantic.contains("Ok(area_base)"),
        "the runtime provider must reject inconsistent anchors before returning the area base"
    );
}
