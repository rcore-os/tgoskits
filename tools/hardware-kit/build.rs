fn main() {
    println!("cargo:rerun-if-env-changed=TG_STUDIO_WEB");
    let dist = std::env::var_os("TG_STUDIO_WEB")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("web/dist"));
    let watch = if dist.join("index.html").is_file() {
        &dist
    } else {
        std::path::Path::new("web")
    };
    println!("cargo:rerun-if-changed={}", watch.display());
    println!("cargo:rustc-env=TG_STUDIO_WEB={}", dist.display());
}
