fn main() {
    println!("cargo:rerun-if-changed=../linux_uvc.c");
    println!("cargo:rerun-if-changed=../linux_uvc.h");
    cc::Build::new().file("../linux_uvc.c").compile("linux_uvc");
}
