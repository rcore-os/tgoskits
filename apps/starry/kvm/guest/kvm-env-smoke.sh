#!/bin/sh
set -eu

export PATH="/usr/local/bin:/opt/rust-toolchain/bin:/usr/sbin:/usr/bin:/bin:/sbin"
if [ -f /etc/profile.d/starry-kvm-sdk.sh ]; then
    . /etc/profile.d/starry-kvm-sdk.sh
fi
if [ -f /etc/profile.d/cmux-node.sh ]; then
    . /etc/profile.d/cmux-node.sh
fi

echo "=== [1/3] Verify outer StarryOS hardware virtualization & memory ==="
uname -a
cpu_virt="$(grep -m1 -o -E '\b(svm|vmx)\b' /proc/cpuinfo || echo none)"
echo "cpu_virtualization_extension=$cpu_virt"
df -m /

echo "=== [2/3] Verify pre-staged Rust bare-metal SDK, C toolchain & offline vendor ==="
rustc --version
cargo --version
llvm-objcopy --version | head -n 2
gcc --version | head -n 1
x86_64-linux-musl-gcc --version | head -n 1
cmake --version | head -n 1
pkg-config --version
rustup target list --installed
echo "LIBCLANG_PATH=${LIBCLANG_PATH:-}"
[ -d "${LIBCLANG_PATH:-}" ] && ls "${LIBCLANG_PATH}"/libclang.so* >/dev/null
cat > /tmp/dlopen_libclang_probe.rs <<'EOF'
unsafe extern "C" {
    fn dlopen(filename: *const u8, flags: i32) -> *mut core::ffi::c_void;
    fn dlsym(handle: *mut core::ffi::c_void, symbol: *const u8) -> *mut core::ffi::c_void;
    fn dlerror() -> *const i8;
}
fn main() {
    let dir = std::env::var("LIBCLANG_PATH").expect("LIBCLANG_PATH");
    let so = format!("{}/libclang.so\0", dir);
    unsafe {
        let h = dlopen(so.as_ptr(), 2);
        if h.is_null() {
            let e = std::ffi::CStr::from_ptr(dlerror());
            panic!("dlopen failed: {}", e.to_string_lossy());
        }
        let sym = dlsym(h, b"clang_createIndex\0".as_ptr());
        assert!(!sym.is_null(), "missing clang_createIndex");
    }
    println!("LIBCLANG_DLOPEN_OK");
}
EOF
rustc -C target-feature=-crt-static /tmp/dlopen_libclang_probe.rs -o /tmp/dlopen_libclang_probe
/tmp/dlopen_libclang_probe
rm -f /tmp/dlopen_libclang_probe.rs /tmp/dlopen_libclang_probe
[ -d /opt/cargo-vendor ] && [ -f /root/.cargo/config.toml ]

echo "=== [3/3] Verify cmux-tui multi-agent tools & inner qemu-system-x86_64 ==="
cmux-tui --version
claude --version
codex --version
node --jitless --single-threaded -e 'console.log("node=" + process.version)'
qemu-system-x86_64 --version | head -n 1
[ -f /opt/nested-kvm/ovmf/code.fd ]
[ -f /opt/nested-kvm/ovmf/vars.fd ]
[ -f /opt/nested-kvm/init.cpio ]
[ -s /opt/nested-kvm/inner-agents-rootfs.img ]
[ -x /usr/local/bin/build-inner-starry ]
[ -x /usr/local/bin/run-inner-starry ]
[ -x /usr/local/bin/net-io-bench ]
[ -x /usr/local/bin/bench-inner-net ]
[ -x /usr/local/bin/spec-compute-bench ]
[ -x /usr/local/bin/bench-inner-spec ]
[ -x /usr/local/bin/kvm-self-test ]
sysbench --version
/usr/local/bin/spec-compute-bench --quick --threads 2 --label l1-smoke

if [ -c /dev/kvm ]; then
    echo "=== [4/4] Verify pure-Rust /dev/kvm direct syscall & VMRUN self-test ==="
    /usr/local/bin/kvm-self-test
else
    echo "=== [4/4] /dev/kvm not exposed (cpu_virt=$cpu_virt); inner QEMU will auto-fallback to TCG ==="
fi

echo "STARRY_KVM_ENV_READY"
