#!/bin/sh
set -eu

script_dir="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
. "$script_dir/host-build-env.sh"
host="$(rustc -vV | sed -n 's/^host: //p')"
[ "$host" = "x86_64-unknown-linux-musl" ] ||
    { echo "unsupported host: ${host:-unknown}" >&2; exit 2; }

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/selfhost-dlopen.XXXXXX")"
trap 'rm -rf "$tmp_dir"' EXIT HUP INT TERM
mkdir -p "$tmp_dir/src" "$tmp_dir/cargo-home"
printf '#![no_std]\npub fn probe() {}\n' >"$tmp_dir/src/lib.rs"
cat >"$tmp_dir/Cargo.toml" <<'EOF'
[package]
name = "host-dlopen-probe"
version = "0.0.0"
edition = "2021"
[workspace]
EOF
cat >"$tmp_dir/build.rs" <<'EOF'
use std::ffi::{c_char, c_int, c_void};

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

const RTLD_NOW: c_int = 2;

fn main() {
    unsafe {
        let handle = dlopen(c"libclang.so".as_ptr(), RTLD_NOW);
        assert!(!handle.is_null());
        assert!(!dlsym(handle, c"clang_getClangVersion".as_ptr()).is_null());
        assert_eq!(dlclose(handle), 0);
    }
}
EOF
export CARGO_HOME="$tmp_dir/cargo-home" CARGO_NET_OFFLINE=true
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS CARGO_BUILD_TARGET CARGO_TARGET_DIR
configure_host_build
(cd "$tmp_dir" && cargo build --offline --target x86_64-unknown-none)
echo "SELFHOST_HOST_DLOPEN_PASS"
