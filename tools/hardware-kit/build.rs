fn main() {
    let dist = std::path::Path::new("web/dist");
    if dist.join("index.html").is_file() {
        println!("cargo:rerun-if-changed=web/dist");
    } else {
        // A headless checkout needs neither npm nor a generated asset directory.
        println!("cargo:rerun-if-changed=web");
    }
}
