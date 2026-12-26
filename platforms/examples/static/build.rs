fn main() {
    println!("cargo:rerun-if-changed=link.ld");
    let directory = std::env::var("CARGO_MANIFEST_DIR").expect("manifest directory");
    println!("cargo:rustc-link-arg=-T{directory}/link.ld");
}
