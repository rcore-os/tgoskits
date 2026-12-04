macro_rules! include_asm_macros {
    () => {
        r#"
        .ifndef XLENB
        .equ XLENB, 4
        .macro STR rs2, rs1, off
            sw \rs2, \off*XLENB(\rs1)
        .endm
        .macro LDR rd, rs1, off
            lw \rd, \off*XLENB(\rs1)
        .endm
        .endif"#
    };
}
