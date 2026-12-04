use std::{fs, path::PathBuf};

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ld = include_str!("link.ld");
    #[cfg(feature = "esp-idf")]
    let ld = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("riscv32") {
        println!("cargo:rustc-check-cfg=cfg(boot_lcd)");
        let Some(board) = ax_config::boards::load_static_board().expect("load static board") else {
            return;
        };
        println!("cargo:rustc-env=AX_BOARD_MODEL={}", board.model);
        if let Some(panel) = &board.panel {
            write_panel_config(&out_dir, panel);
        }
        board.linker_script
    } else {
        ld
    };
    println!("cargo:rustc-link-search={}", out_dir.display());

    fs::write(out_dir.join("link.x"), ld).unwrap();
}

#[cfg(feature = "esp-idf")]
fn write_panel_config(out: &std::path::Path, panel: &ax_config::boards::RgbPanel) {
    let h = &panel.horizontal;
    let v = &panel.vertical;
    let panel = format!(
        "type Display = BootDisplay<{width}, {height}>;
         const PANEL: PanelTiming = PanelTiming {{
             pins: {pins:?}, pixel_clock_hz: {clock},
             hsync_len: {hsync}, hback_porch: {hback}, hfront_porch: {hfront},
             vsync_len: {vsync}, vback_porch: {vback}, vfront_porch: {vfront},
             hsync_high: {hhigh}, vsync_high: {vhigh},
             de_high: {de}, falling_pixel_clock: {falling},
         }};",
        width = h.active,
        height = v.active,
        pins = panel.pins,
        clock = panel.pixel_clock_hz,
        hsync = h.sync,
        hback = h.back_porch,
        hfront = h.front_porch,
        vsync = v.sync,
        vback = v.back_porch,
        vfront = v.front_porch,
        hhigh = h.sync_high,
        vhigh = v.sync_high,
        de = panel.de_high,
        falling = panel.falling_pixel_clock,
    );
    fs::write(out.join("panel.rs"), panel).unwrap();
    println!("cargo:rustc-cfg=boot_lcd");
}
