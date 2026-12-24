fn main() {
    println!("cargo:rustc-check-cfg=cfg(buddy_slab)");

    if std::env::var("CARGO_FEATURE_BUDDY_SLAB").is_ok() {
        println!("cargo:rustc-cfg=buddy_slab");
    }
}
