#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

app_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
workspace="${STARRY_WORKSPACE:-$(cd -- "$app_dir/../../.." && pwd)}"
arch="${STARRY_ARCH:-x86_64}"
target="${STARRY_TARGET:-x86_64-unknown-none}"
output_img="${STARRY_ROOTFS:-$workspace/target/axbuild/rootfs/rootfs-x86_64-kvm.img}"
rootfs_size_mib="${STARRY_KVM_ROOTFS_MIB:-32768}"
inner_agents_size_mib="${STARRY_INNER_AGENTS_ROOTFS_MIB:-4096}"

fail() {
    echo "kvm build-rootfs error: $*" >&2
    exit 1
}

[[ "$arch" = "x86_64" ]] || fail "apps/starry/kvm only supports x86_64 (got $arch)"
[[ "$target" = "x86_64-unknown-none" ]] || fail "expected target x86_64-unknown-none (got $target)"

for tool in curl tar sha256sum debugfs mkfs.ext4 e2fsck fakeroot gcc python3 cargo; do
    command -v "$tool" >/dev/null 2>&1 || fail "missing required host tool: $tool"
done
command -v qemu-system-x86_64 >/dev/null 2>&1 || fail "missing host qemu-system-x86_64"

cache_root="$workspace/target/kvm-selfhost"
apk_repo_root="$workspace/target/cmux-tui/apk-repo"
base_rootfs="$workspace/target/axbuild/rootfs/rootfs-x86_64-alpine.img"
mkdir -p "$cache_root/downloads" "$(dirname "$output_img")"

# Compute base stamp from external crates.io/git checksums + Alpine SDK prebuild
# so adding local workspace crates does not invalidate the 32 GiB vendor rootfs.
base_stamp="$(
    {
        printf 'kvm-rootfs-v3-external-vendor-size-%s\n' "$rootfs_size_mib"
        grep -E '^(source|checksum) = ' "$workspace/Cargo.lock" | sha256sum
        sha256sum "$workspace/apps/starry/cmux-tui/prebuild.sh"
    } | sha256sum | awk '{print $1}'
)"
legacy_v2_base_stamp="65665589ad455f715c27749559fe12ce53e57865252acab3fc3bdd9fc5c50cfd"
helper_stamp="$(
    {
        printf 'kvm-helper-v8-sysbench-spec\n'
        sha256sum \
            "$app_dir/inner_init.c" \
            "$app_dir/net_io_bench.c" \
            "$app_dir/spec_compute_bench.c" \
            "$app_dir/kvm_self_test.c" \
            "$app_dir/guest/build-inner-starry.sh" \
            "$app_dir/guest/run-inner-starry.sh" \
            "$app_dir/guest/bench-inner-net.sh" \
            "$app_dir/guest/bench-inner-spec.sh" \
            "$app_dir/guest/kvm-env-smoke.sh"
    } | sha256sum | awk '{print $1}'
)"
inner_agents_stamp="$(
    {
        printf 'inner-agents-rootfs-v3-sysbench-spec-size-%s\n' "$inner_agents_size_mib"
        sha256sum \
            "$app_dir/net_io_bench.c" \
            "$app_dir/spec_compute_bench.c" \
            "$app_dir/guest/bench-inner-spec.sh" \
            "$workspace/apps/starry/cmux-tui/prebuild.sh" \
            "$workspace/apps/starry/cmux-tui/tests/cmux-tui-smoke.sh"
    } | sha256sum | awk '{print $1}'
)"

tmp_dir="$(mktemp -d "${TMPDIR:-/tmp}/starry-kvm-rootfs.XXXXXX")"
cleanup() {
    chmod -R u+rwX "$tmp_dir" 2>/dev/null || true
    rm -rf "$tmp_dir"
}
trap cleanup EXIT INT TERM

compile_inner_initramfs() {
    local dest_cpio="$1"
    local initrd_dir="$tmp_dir/inner-initrd"
    rm -rf "$initrd_dir"
    mkdir -p "$initrd_dir/tmp"
    local cc_bin="gcc"
    if command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
        cc_bin="x86_64-linux-musl-gcc"
    elif command -v musl-gcc >/dev/null 2>&1; then
        cc_bin="musl-gcc"
    fi
    "$cc_bin" -static -O2 -Wall -Wextra -Werror "$app_dir/inner_init.c" -o "$initrd_dir/init"
    chmod 0755 "$initrd_dir/init"
    mkdir -p "$(dirname "$dest_cpio")"
    cargo xtask image pack-initramfs "$initrd_dir" "$dest_cpio" >/dev/null
}

compile_net_io_bench() {
    local dest_bin="$1"
    local cc_bin="gcc"
    if command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
        cc_bin="x86_64-linux-musl-gcc"
    elif command -v musl-gcc >/dev/null 2>&1; then
        cc_bin="musl-gcc"
    fi
    mkdir -p "$(dirname "$dest_bin")"
    "$cc_bin" -static -O2 -Wall -Wextra -Werror "$app_dir/net_io_bench.c" -o "$dest_bin"
    chmod 0755 "$dest_bin"
}

compile_kvm_self_test() {
    local dest_bin="$1"
    local cc_bin="gcc"
    if command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
        cc_bin="x86_64-linux-musl-gcc"
    elif command -v musl-gcc >/dev/null 2>&1; then
        cc_bin="musl-gcc"
    fi
    mkdir -p "$(dirname "$dest_bin")"
    "$cc_bin" -static -O2 -Wall -Wextra -Werror "$app_dir/kvm_self_test.c" -o "$dest_bin"
    chmod 0755 "$dest_bin"
}

compile_spec_compute_bench() {
    local dest_bin="$1"
    local cc_bin="gcc"
    if command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
        cc_bin="x86_64-linux-musl-gcc"
    elif command -v musl-gcc >/dev/null 2>&1; then
        cc_bin="musl-gcc"
    fi
    mkdir -p "$(dirname "$dest_bin")"
    "$cc_bin" -static -O3 -mavx2 -mfma -Wall -Wextra -Werror -pthread \
        "$app_dir/spec_compute_bench.c" -lm -o "$dest_bin"
    chmod 0755 "$dest_bin"
}

host_https_fetch() {
    local url="$1"
    local out="$2"
    curl -fL --proto '=https' --tlsv1.2 --retry 3 --retry-delay 2 --connect-timeout 20 --max-time 600 -sS "$url" -o "$out"
}

alpine_https_mirrors() {
    if [[ "${STARRY_APK_REGION:-}" = "china" ]]; then
        printf '%s\n' "https://mirrors.tuna.tsinghua.edu.cn/alpine" "https://dl-cdn.alpinelinux.org/alpine"
    else
        printf '%s\n' "https://dl-cdn.alpinelinux.org/alpine" "https://mirrors.tuna.tsinghua.edu.cn/alpine"
    fi
}

detect_alpine_branch_for_root() {
    local root_dir="$1"
    if [[ -f "$root_dir/etc/alpine-release" ]]; then
        local rel_ver
        rel_ver="$(cut -d. -f1,2 "$root_dir/etc/alpine-release" | tr -d '[:space:]')"
        if [[ -n "$rel_ver" ]]; then
            printf 'v%s\n' "$rel_ver"
            return 0
        fi
    fi
    printf 'v3.23\n'
}

fetch_alpine_index_https() {
    local alpine_branch="$1" repo="$2" local_repo_root="$3" force_refresh="$4"
    local dest="$local_repo_root/$repo/$arch/APKINDEX.tar.gz"
    local extracted="$tmp_dir/APKINDEX.$repo"
    mkdir -p "$local_repo_root/$repo/$arch"
    if [[ "$force_refresh" -eq 1 || ! -s "$dest" ]]; then
        local mirror ok=0 tmp_dest="$dest.tmp.$$"
        while IFS= read -r mirror; do
            rm -f "$tmp_dest"
            if host_https_fetch "$mirror/$alpine_branch/$repo/$arch/APKINDEX.tar.gz" "$tmp_dest" 2>/dev/null \
                && tar -tzf "$tmp_dest" APKINDEX >/dev/null 2>&1; then
                mv -f "$tmp_dest" "$dest"
                ok=1
                break
            fi
        done < <(alpine_https_mirrors)
        rm -f "$tmp_dest"
        [[ "$ok" -eq 1 ]] || return 1
    fi
    tar -xzf "$dest" -O APKINDEX > "$extracted" 2>/dev/null
    [[ -s "$extracted" ]]
}

find_apk_repo_for_pkg_ver() {
    local pkg="$1" ver="$2" repo
    for repo in main community; do
        if awk -v pkg="$pkg" -v ver="$ver" '
            BEGIN { RS=""; FS="\n"; found = 0 }
            {
                p = ""; v = ""
                for (i = 1; i <= NF; i++) {
                    if ($i == "P:" pkg) p = pkg
                    else if ($i == "V:" ver) v = ver
                }
                if (p != "" && v != "") { found = 1; exit 0 }
            }
            END { exit(found ? 0 : 1) }
        ' "$tmp_dir/APKINDEX.$repo"; then
            printf '%s\n' "$repo"
            return 0
        fi
    done
    return 1
}

fetch_alpine_pkg_https() {
    local alpine_branch="$1" repo="$2" pkg="$3" ver="$4" local_repo_root="$5"
    local dest="$local_repo_root/$repo/$arch/${pkg}-${ver}.apk"
    [[ -s "$dest" ]] && return 0
    mkdir -p "$local_repo_root/$repo/$arch"
    local mirror tmp_dest="$dest.tmp.$$"
    while IFS= read -r mirror; do
        rm -f "$tmp_dest"
        if host_https_fetch "$mirror/$alpine_branch/$repo/$arch/${pkg}-${ver}.apk" "$tmp_dest" 2>/dev/null \
            && [[ -s "$tmp_dest" ]]; then
            mv -f "$tmp_dest" "$dest"
            return 0
        fi
    done < <(alpine_https_mirrors)
    rm -f "$tmp_dest"
    return 1
}

install_alpine_packages_into_root() {
    local target_root="$1"
    shift
    local alpine_branch
    alpine_branch="$(detect_alpine_branch_for_root "$target_root")"
    local local_repo_root="$apk_repo_root/$alpine_branch"
    mkdir -p "$local_repo_root"
    local -a pkgs=("$@")
    local repos_file="$tmp_dir/local-apk-repositories"
    printf '%s/main\n%s/community\n' "$local_repo_root" "$local_repo_root" > "$repos_file"

    local refresh
    for refresh in 0 1; do
        if ! fetch_alpine_index_https "$alpine_branch" main "$local_repo_root" "$refresh" \
            || ! fetch_alpine_index_https "$alpine_branch" community "$local_repo_root" "$refresh"; then
            [[ "$refresh" -eq 0 ]] && continue
            return 1
        fi
        local sim_out=""
        if ! sim_out="$(env -u LD_PRELOAD \
            SSL_CERT_FILE="$target_root/etc/ssl/certs/ca-certificates.crt" \
            "$target_root/lib/ld-musl-x86_64.so.1" \
            --library-path "$target_root/lib:$target_root/usr/lib:$target_root/usr/local/lib" \
            "$target_root/sbin/apk" \
            add --simulate --no-network \
            --root "$target_root" \
            --repositories-file "$repos_file" \
            --keys-dir "$target_root/etc/apk/keys" \
            --no-scripts \
            "${pkgs[@]}")"; then
            [[ "$refresh" -eq 0 ]] && continue
            return 1
        fi
        local -a resolved_pairs=()
        mapfile -t resolved_pairs < <(printf '%s\n' "$sim_out" | awk '
            {
                for (i = 1; i <= NF; i++) {
                    if ($i ~ /^(Installing|Upgrading|Downgrading|Reinstalling)$/) {
                        pkg = $(i + 1)
                        ver = $NF
                        gsub(/^[()]+|[()]+$/, "", ver)
                        if (pkg != "" && ver != "") print pkg " " ver
                        break
                    }
                }
            }
        ')
        local pair pkg ver repo fetch_failed=0
        for pair in "${resolved_pairs[@]}"; do
            pkg="${pair%% *}"
            ver="${pair##* }"
            if ! repo="$(find_apk_repo_for_pkg_ver "$pkg" "$ver")" \
                || ! fetch_alpine_pkg_https "$alpine_branch" "$repo" "$pkg" "$ver" "$local_repo_root"; then
                fetch_failed=1
                break
            fi
        done
        if [[ "$fetch_failed" -ne 0 ]]; then
            [[ "$refresh" -eq 0 ]] && continue
            return 1
        fi
        if env -u LD_PRELOAD \
            SSL_CERT_FILE="$target_root/etc/ssl/certs/ca-certificates.crt" \
            "$target_root/lib/ld-musl-x86_64.so.1" \
            --library-path "$target_root/lib:$target_root/usr/lib:$target_root/usr/local/lib" \
            "$target_root/sbin/apk" \
            add --no-network \
            --root "$target_root" \
            --repositories-file "$repos_file" \
            --keys-dir "$target_root/etc/apk/keys" \
            --no-scripts \
            "${pkgs[@]}" >/dev/null; then
            return 0
        fi
        [[ "$refresh" -eq 0 ]] || return 1
    done
    return 1
}

sysbench_bundle_tar="$cache_root/sysbench-bundle-v1.tar.gz"

ensure_sysbench_bundle() {
    if [[ -s "$sysbench_bundle_tar" ]]; then
        return 0
    fi
    if [[ ! -s "$base_rootfs" ]]; then
        echo "[kvm-rootfs] Pulling base x86_64 Alpine rootfs..."
        cargo xtask image pull --arch x86_64
    fi
    [[ -s "$base_rootfs" ]] || fail "base Alpine rootfs missing at $base_rootfs"

    echo "[kvm-rootfs] Staging self-contained Alpine sysbench bundle..."
    local sb_root="$tmp_dir/sysbench-apk-root"
    local sb_out="$tmp_dir/sysbench-bundle"
    rm -rf "$sb_root" "$sb_out"
    mkdir -p "$sb_root" "$sb_out/opt/sysbench/bin" "$sb_out/opt/sysbench/lib" "$sb_out/opt/sysbench/share" "$sb_out/usr/local/bin"

    debugfs -R "rdump / $sb_root" "$base_rootfs" >/dev/null 2>&1
    chmod -R u+rwX "$sb_root" 2>/dev/null || true
    install_alpine_packages_into_root "$sb_root" sysbench || fail "failed to install sysbench into bundle root"
    [[ -x "$sb_root/usr/bin/sysbench" ]] || fail "sysbench binary missing after apk add"

    install -m 0755 "$sb_root/usr/bin/sysbench" "$sb_out/opt/sysbench/bin/sysbench"
    if [[ -d "$sb_root/usr/share/sysbench" ]]; then
        cp -rL "$sb_root/usr/share/sysbench/." "$sb_out/opt/sysbench/share/"
    fi

    # Resolve every shared library required by sysbench inside the Alpine musl root (excluding ld-musl/libc).
    local ldd_out lib_path
    ldd_out="$(env -u LD_PRELOAD "$sb_root/lib/ld-musl-x86_64.so.1" \
        --library-path "$sb_root/lib:$sb_root/usr/lib" \
        --list "$sb_root/usr/bin/sysbench")"
    while IFS= read -r lib_path; do
        [[ -n "$lib_path" && -f "$lib_path" ]] || continue
        case "$(basename "$lib_path")" in
            ld-musl-*.so*|libc.musl-*.so*) continue ;;
        esac
        cp -L "$lib_path" "$sb_out/opt/sysbench/lib/$(basename "$lib_path")"
        chmod 0755 "$sb_out/opt/sysbench/lib/$(basename "$lib_path")"
    done < <(awk '$2=="=>" && $3 ~ /^\// {print $3}' <<<"$ldd_out")

    cat > "$sb_out/usr/local/bin/sysbench" <<'EOF'
#!/bin/sh
export LD_LIBRARY_PATH="/opt/sysbench/lib:/usr/lib:/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec /opt/sysbench/bin/sysbench "$@"
EOF
    chmod 0755 "$sb_out/usr/local/bin/sysbench"

    tar -C "$sb_out" -czf "$sysbench_bundle_tar.tmp.$$" .
    mv -f "$sysbench_bundle_tar.tmp.$$" "$sysbench_bundle_tar"
    chmod -R u+rwX "$sb_root" "$sb_out" 2>/dev/null || true
    rm -rf "$sb_root" "$sb_out"
}

inner_agents_cache_img="$cache_root/inner-agents-rootfs.img"
inner_agents_cache_stamp="$cache_root/inner-agents-rootfs.stamp"

ensure_inner_agents_rootfs() {
    if [[ -s "$inner_agents_cache_img" && -f "$inner_agents_cache_stamp" \
        && "$(cat "$inner_agents_cache_stamp" 2>/dev/null || true)" = "$inner_agents_stamp" ]]; then
        return 0
    fi
    if [[ ! -s "$base_rootfs" ]]; then
        echo "[kvm-rootfs] Pulling base x86_64 Alpine rootfs..."
        cargo xtask image pull --arch x86_64
    fi
    [[ -s "$base_rootfs" ]] || fail "base Alpine rootfs missing at $base_rootfs"

    echo "[kvm-rootfs] Building ${inner_agents_size_mib} MiB inner L2 agent rootfs (OpenRC + Node.js + Claude + Codex + cmux-tui)..."
    local inner_stage="$tmp_dir/inner-agents-stage"
    local inner_overlay="$tmp_dir/inner-agents-overlay"
    rm -rf "$inner_stage" "$inner_overlay"
    mkdir -p "$inner_stage" "$inner_overlay"

    debugfs -R "rdump / $inner_stage" "$base_rootfs" >/dev/null 2>&1
    chmod -R u+rwX "$inner_stage" 2>/dev/null || true

    if [[ -d "$workspace/os/StarryOS/starryos/rootfs" ]]; then
        cp -a "$workspace/os/StarryOS/starryos/rootfs/." "$inner_stage/"
    fi
    mkdir -p "$inner_stage/run" "$inner_stage/etc/runlevels/boot" "$inner_stage/etc/runlevels/shutdown" "$inner_stage/sbin"
    for applet in init reboot poweroff halt; do
        ln -sf /bin/busybox "$inner_stage/sbin/$applet"
    done
    printf 'nameserver 10.0.2.3\n' > "$inner_stage/etc/resolv.conf"

    STARRY_WORKSPACE="$workspace" \
    STARRY_APP_DIR="$workspace/apps/starry/cmux-tui" \
    STARRY_ARCH="x86_64" \
    STARRY_ROOTFS="$base_rootfs" \
    STARRY_OVERLAY_DIR="$inner_overlay" \
        bash "$workspace/apps/starry/cmux-tui/prebuild.sh"
    cp -a "$inner_overlay/." "$inner_stage/"
    ensure_sysbench_bundle
    tar -C "$inner_stage" -xzf "$sysbench_bundle_tar"
    compile_net_io_bench "$inner_stage/usr/local/bin/net-io-bench"
    compile_spec_compute_bench "$inner_stage/usr/local/bin/spec-compute-bench"
    install -m 0755 "$app_dir/guest/bench-inner-spec.sh" "$inner_stage/usr/local/bin/bench-inner-spec"

    chmod 0755 "$inner_stage"
    chmod 0700 "$inner_stage/root"

    local tmp_inner="${inner_agents_cache_img}.tmp.$$"
    rm -f "$tmp_inner"
    truncate -s "${inner_agents_size_mib}M" "$tmp_inner"
    fakeroot -- mkfs.ext4 \
        -q -F \
        -O ^metadata_csum,^metadata_csum_seed,^orphan_file \
        -b 4096 \
        -i 16384 \
        -E root_owner=0:0 \
        -d "$inner_stage" \
        "$tmp_inner"
    e2fsck -fy "$tmp_inner" >/dev/null 2>&1 || true
    mv -f "$tmp_inner" "$inner_agents_cache_img"
    printf '%s\n' "$inner_agents_stamp" > "$inner_agents_cache_stamp"
    chmod -R u+rwX "$inner_stage" "$inner_overlay" 2>/dev/null || true
    rm -rf "$inner_stage" "$inner_overlay"
}

# Fast reuse path when the heavy 32 GiB rootfs image is already built.
if [[ "${STARRY_KVM_REBUILD_ROOTFS:-0}" != "1" && -s "$output_img" ]]; then
    # Always replay any unclean ext4 journal from prior persistent VM runs
    # before inspecting stamps or writing files via debugfs.
    e2fsck -fy "$output_img" >/dev/null 2>&1 || true
    existing_base="$(debugfs -R "cat /opt/.starry-kvm-base-stamp" "$output_img" 2>/dev/null | tr -d '[:space:]' || true)"
    if [[ "$existing_base" = "$base_stamp" || "$existing_base" = "$legacy_v2_base_stamp" ]]; then
        if [[ "$existing_base" = "$legacy_v2_base_stamp" ]]; then
            printf '%s\n' "$base_stamp" > "$tmp_dir/base.stamp"
            debugfs -w -R "rm /opt/.starry-kvm-base-stamp" "$output_img" >/dev/null 2>&1 || true
            debugfs -w -R "write $tmp_dir/base.stamp /opt/.starry-kvm-base-stamp" "$output_img" >/dev/null
        fi
        existing_helper="$(debugfs -R "cat /opt/.starry-kvm-helper-stamp" "$output_img" 2>/dev/null | tr -d '[:space:]' || true)"
        if [[ "$existing_helper" != "$helper_stamp" ]]; then
            echo "[kvm-rootfs] Refreshing guest helper scripts & inner initramfs in existing $output_img ..."
            new_cpio="$tmp_dir/init.cpio"
            compile_inner_initramfs "$new_cpio"
            net_bench_bin="$tmp_dir/net-io-bench"
            compile_net_io_bench "$net_bench_bin"
            spec_bench_bin="$tmp_dir/spec-compute-bench"
            compile_spec_compute_bench "$spec_bench_bin"
            kvm_test_bin="$tmp_dir/kvm-self-test"
            compile_kvm_self_test "$kvm_test_bin"
            ensure_sysbench_bundle
            sb_extract="$tmp_dir/sb-inject"
            mkdir -p "$sb_extract"
            tar -C "$sb_extract" -xzf "$sysbench_bundle_tar"
            cargo_cfg_file="$tmp_dir/cargo-config.toml"
            cat > "$cargo_cfg_file" <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "/opt/cargo-vendor"

[unstable]
target-applies-to-host = true
host-config = true

[build]
target-applies-to-host = false

[host]
rustflags = ["-Ctarget-feature=-crt-static"]
EOF
            sdk_env_file="$tmp_dir/starry-kvm-sdk.sh"
            cat > "$sdk_env_file" <<'EOF'
case ":${PATH:-}:" in
    *":/opt/rust-toolchain/bin:"*) ;;
    *) export PATH="/usr/local/bin:/opt/rust-toolchain/bin:${PATH:-/usr/sbin:/usr/bin:/bin:/sbin}" ;;
esac
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/opt/starry-target}"
export LIBCLANG_PATH="${LIBCLANG_PATH:-/usr/lib/llvm21/lib}"
export TGOSKITS_PREBUILT_CONTAINER=1
EOF
            printf '%s\n' "$helper_stamp" > "$tmp_dir/helper.stamp"
            cmd_file="$tmp_dir/debugfs.cmds"
            cat > "$cmd_file" <<EOF
rm /opt/nested-kvm/init.cpio
write $new_cpio /opt/nested-kvm/init.cpio
rm /root/.cargo/config.toml
write $cargo_cfg_file /root/.cargo/config.toml
set_inode_field /root/.cargo/config.toml mode 0100644
rm /etc/profile.d/starry-kvm-sdk.sh
write $sdk_env_file /etc/profile.d/starry-kvm-sdk.sh
set_inode_field /etc/profile.d/starry-kvm-sdk.sh mode 0100644
rm /usr/local/bin/build-inner-starry
write $app_dir/guest/build-inner-starry.sh /usr/local/bin/build-inner-starry
set_inode_field /usr/local/bin/build-inner-starry mode 0100755
rm /usr/local/bin/run-inner-starry
write $app_dir/guest/run-inner-starry.sh /usr/local/bin/run-inner-starry
set_inode_field /usr/local/bin/run-inner-starry mode 0100755
rm /usr/local/bin/net-io-bench
write $net_bench_bin /usr/local/bin/net-io-bench
set_inode_field /usr/local/bin/net-io-bench mode 0100755
rm /usr/local/bin/spec-compute-bench
write $spec_bench_bin /usr/local/bin/spec-compute-bench
set_inode_field /usr/local/bin/spec-compute-bench mode 0100755
rm /usr/local/bin/kvm-self-test
write $kvm_test_bin /usr/local/bin/kvm-self-test
set_inode_field /usr/local/bin/kvm-self-test mode 0100755
rm /usr/local/bin/bench-inner-net
write $app_dir/guest/bench-inner-net.sh /usr/local/bin/bench-inner-net
set_inode_field /usr/local/bin/bench-inner-net mode 0100755
rm /usr/local/bin/bench-inner-spec
write $app_dir/guest/bench-inner-spec.sh /usr/local/bin/bench-inner-spec
set_inode_field /usr/local/bin/bench-inner-spec mode 0100755
rm /usr/bin/kvm-env-smoke.sh
write $app_dir/guest/kvm-env-smoke.sh /usr/bin/kvm-env-smoke.sh
set_inode_field /usr/bin/kvm-env-smoke.sh mode 0100755
mkdir /opt/sysbench
mkdir /opt/sysbench/bin
mkdir /opt/sysbench/lib
mkdir /opt/sysbench/share
rm /opt/sysbench/bin/sysbench
write $sb_extract/opt/sysbench/bin/sysbench /opt/sysbench/bin/sysbench
set_inode_field /opt/sysbench/bin/sysbench mode 0100755
rm /usr/local/bin/sysbench
write $sb_extract/usr/local/bin/sysbench /usr/local/bin/sysbench
set_inode_field /usr/local/bin/sysbench mode 0100755
EOF
            for sb_file in "$sb_extract/opt/sysbench/lib/"*; do
                [[ -f "$sb_file" ]] || continue
                sb_name="$(basename "$sb_file")"
                cat >> "$cmd_file" <<EOF
rm /opt/sysbench/lib/$sb_name
write $sb_file /opt/sysbench/lib/$sb_name
set_inode_field /opt/sysbench/lib/$sb_name mode 0100755
EOF
            done
            for sb_lua in "$sb_extract/opt/sysbench/share/"*; do
                [[ -f "$sb_lua" ]] || continue
                sb_name="$(basename "$sb_lua")"
                cat >> "$cmd_file" <<EOF
rm /opt/sysbench/share/$sb_name
write $sb_lua /opt/sysbench/share/$sb_name
set_inode_field /opt/sysbench/share/$sb_name mode 0100644
EOF
            done
            cat >> "$cmd_file" <<EOF
rm /opt/.starry-kvm-helper-stamp
write $tmp_dir/helper.stamp /opt/.starry-kvm-helper-stamp
EOF
            debugfs -w -f "$cmd_file" "$output_img" >/dev/null
            e2fsck -fy "$output_img" >/dev/null 2>&1 || true
            refreshed_any=1
        fi
        existing_inner_agents="$(debugfs -R "cat /opt/nested-kvm/.inner-agents-stamp" "$output_img" 2>/dev/null | tr -d '[:space:]' || true)"
        if [[ "$existing_inner_agents" != "$inner_agents_stamp" ]]; then
            ensure_inner_agents_rootfs
            echo "[kvm-rootfs] Injecting inner L2 agent rootfs into existing $output_img ..."
            printf '%s\n' "$inner_agents_stamp" > "$tmp_dir/inner-agents.stamp"
            inner_cmd_file="$tmp_dir/debugfs-inner.cmds"
            cat > "$inner_cmd_file" <<EOF
rm /opt/nested-kvm/inner-agents-rootfs.img
write $inner_agents_cache_img /opt/nested-kvm/inner-agents-rootfs.img
set_inode_field /opt/nested-kvm/inner-agents-rootfs.img mode 0100644
rm /opt/nested-kvm/.inner-agents-stamp
write $tmp_dir/inner-agents.stamp /opt/nested-kvm/.inner-agents-stamp
set_inode_field /opt/nested-kvm/.inner-agents-stamp mode 0100644
EOF
            debugfs -w -f "$inner_cmd_file" "$output_img" >/dev/null
            e2fsck -fy "$output_img" >/dev/null 2>&1 || true
            refreshed_any=1
        fi
        if [[ "${refreshed_any:-0}" -eq 0 ]]; then
            echo "[kvm-rootfs] Reusing up-to-date persistent rootfs: $output_img"
        fi
        exit 0
    fi
fi

if [[ ! -s "$base_rootfs" ]]; then
    echo "[kvm-rootfs] Pulling base x86_64 Alpine rootfs..."
    cargo xtask image pull --arch x86_64
fi
[[ -s "$base_rootfs" ]] || fail "base Alpine rootfs missing at $base_rootfs"

staging_root="$tmp_dir/rootfs"
mkdir -p "$staging_root"

echo "[kvm-rootfs] 1/6 Extracting base Alpine rootfs..."
debugfs -R "rdump / $staging_root" "$base_rootfs" >/dev/null 2>&1
chmod -R u+rwX "$staging_root" 2>/dev/null || true
[[ -x "$staging_root/sbin/apk" ]] || fail "base rootfs missing /sbin/apk"
[[ -x "$staging_root/lib/ld-musl-x86_64.so.1" ]] || fail "base rootfs missing /lib/ld-musl-x86_64.so.1"

# Ensure OpenRC and guest DNS are configured in staging rootfs.
printf 'nameserver 10.0.2.3\n' > "$staging_root/etc/resolv.conf"

install_alpine_packages_offline() {
    install_alpine_packages_into_root "$staging_root" "$@"
}

echo "[kvm-rootfs] 2/6 Installing offline Alpine C/CMake build toolchain & cmux-tui multi-agent overlay..."
install_alpine_packages_offline \
    bash build-base ca-certificates clang clang-dev cmake cpio curl \
    dropbear dropbear-dbclient dropbear-ssh git icu-data-full \
    libudev-zero-dev linux-headers musl-dev nodejs openssl-dev \
    perl pkgconf python3 ripgrep tar xz \
    || fail "failed to stage offline Alpine build packages"

libclang_file="$(find "$staging_root/usr/lib" -name 'libclang.so*' ! -name 'libclang-cpp*' -print -quit)"
[[ -n "$libclang_file" ]] || fail "libclang.so missing after installing clang-dev"
libclang_dir="$(dirname "$libclang_file")"
libclang_guest_dir="${libclang_dir#"$staging_root"}"

cmux_overlay="$tmp_dir/cmux-overlay"
mkdir -p "$cmux_overlay"
STARRY_WORKSPACE="$workspace" \
STARRY_APP_DIR="$workspace/apps/starry/cmux-tui" \
STARRY_ARCH="x86_64" \
STARRY_ROOTFS="$base_rootfs" \
STARRY_OVERLAY_DIR="$cmux_overlay" \
    bash "$workspace/apps/starry/cmux-tui/prebuild.sh"
cp -a "$cmux_overlay/." "$staging_root/"

mkdir -p "$staging_root/usr/local/bin"
ln -sf /usr/bin/gcc "$staging_root/usr/local/bin/x86_64-linux-musl-gcc"
ln -sf /usr/bin/gcc "$staging_root/usr/local/bin/x86_64-linux-musl-cc"
ln -sf /usr/bin/ar "$staging_root/usr/local/bin/x86_64-linux-musl-ar"

echo "[kvm-rootfs] 3/6 Staging Rust nightly-2026-11-13 (musl + x86_64-unknown-none + rust-src + llvm-tools)..."
rust_date="2026-11-13"
rust_dl="https://static.rust-lang.org/dist/${rust_date}"
toolchain_cache="$cache_root/rust-nightly-${rust_date}-x86_64-musl"
if [[ ! -x "$toolchain_cache/bin/rustc" || ! -d "$toolchain_cache/lib/rustlib/x86_64-unknown-none/lib" ]]; then
    rm -rf "$toolchain_cache"
    mkdir -p "$toolchain_cache"
    pairs=(
        "rustc:daf1ac0df3763f626b9a4e2e6aeccfeb791261e93461fc601a3bc7ff323f7d5c"
        "cargo:3803576eb2001afde6347d88748d072e9b72171efef75b18b72926aefb90b50f"
        "rust-std:a12324483243e1fae12dbe4ab65596837b2775fd91e8df2b13c6c086d277a857"
        "rust-src:76f91b25ef13a7ced62f195cc25b257a10b1201afddcf07d33d740530814b1d8"
        "llvm-tools:52269af2c427444f4c985a4bead30e0244809f55c1456e3702fa3a25c1b6061d"
        "rust-std-none:2dd7454d7d2831140355a60f950bb7b2e3ff665be347cbb4da903c22674d405f"
    )
    comp_stage="$tmp_dir/rust-comp"
    for pair in "${pairs[@]}"; do
        comp="${pair%%:*}"
        hash="${pair##*:}"
        case "$comp" in
            rust-src)      tarball="rust-src-nightly.tar.xz" ;;
            llvm-tools)    tarball="llvm-tools-nightly-x86_64-unknown-linux-musl.tar.xz" ;;
            rust-std-none) tarball="rust-std-nightly-x86_64-unknown-none.tar.xz" ;;
            *)             tarball="${comp}-nightly-x86_64-unknown-linux-musl.tar.xz" ;;
        esac
        dest="$cache_root/downloads/$hash-$tarball"
        if [[ ! -f "$dest" ]] || ! printf '%s  %s\n' "$hash" "$dest" | sha256sum --check --status; then
            echo "[kvm-rootfs]   downloading $tarball ..."
            rm -f "$dest"
            host_https_fetch "$rust_dl/$tarball" "$dest.tmp" || fail "failed to download $tarball"
            printf '%s  %s\n' "$hash" "$dest.tmp" | sha256sum --check --status || fail "SHA-256 mismatch for $tarball"
            mv -f "$dest.tmp" "$dest"
        fi
        rm -rf "$comp_stage"
        mkdir -p "$comp_stage"
        tar -xf "$dest" -C "$comp_stage"
        installer="$(find "$comp_stage" -mindepth 2 -maxdepth 2 -type f -name install.sh -print -quit)"
        [[ -n "$installer" ]] || fail "install.sh missing in $tarball"
        bash "$installer" --prefix="$toolchain_cache" --disable-ldconfig >/dev/null
    done
    rm -rf "$comp_stage"
fi

mkdir -p "$staging_root/opt/rust-toolchain" "$staging_root/opt/starry-target"
cp -a "$toolchain_cache/." "$staging_root/opt/rust-toolchain/"

for bin_name in rustc cargo rustdoc; do
    ln -sf "/opt/rust-toolchain/bin/$bin_name" "$staging_root/usr/local/bin/$bin_name"
done
llvm_bin_dir="/opt/rust-toolchain/lib/rustlib/x86_64-unknown-linux-musl/bin"
for llvm_tool in llvm-objcopy llvm-objdump llvm-nm llvm-ar llvm-strip rust-lld; do
    if [[ -x "$staging_root$llvm_bin_dir/$llvm_tool" ]]; then
        ln -sf "$llvm_bin_dir/$llvm_tool" "$staging_root/usr/local/bin/$llvm_tool"
    fi
done
ln -sf "$llvm_bin_dir/llvm-objcopy" "$staging_root/usr/local/bin/rust-objcopy"

cat > "$staging_root/usr/local/bin/rustup" <<'EOF'
#!/bin/sh
set -eu
if [ "${1:-}" = "target" ] && [ "${2:-}" = "list" ]; then
    for d in /opt/rust-toolchain/lib/rustlib/*; do
        [ -d "$d/lib" ] && basename "$d"
    done
    exit 0
fi
if [ "${1:-}" = "target" ] && [ "${2:-}" = "add" ]; then
    t="${3:-}"
    if [ -n "$t" ] && [ -d "/opt/rust-toolchain/lib/rustlib/$t/lib" ]; then
        exit 0
    fi
    echo "offline rustup shim: target '$t' is not pre-installed under /opt/rust-toolchain" >&2
    exit 1
fi
if [ "${1:-}" = "run" ] && [ $# -ge 3 ]; then
    shift 2
    exec "$@"
fi
if [ "${1:-}" = "which" ] && [ -n "${2:-}" ]; then
    command -v "$2"
    exit $?
fi
echo "rustup 1.28.0 (starry-kvm-offline-shim)"
EOF
chmod 0755 "$staging_root/usr/local/bin/rustup"

echo "[kvm-rootfs] 4/6 Vendoring workspace & build-std Cargo dependencies for offline compilation..."
rust_src_toml="$toolchain_cache/lib/rustlib/src/rust/library/Cargo.toml"
[[ -f "$rust_src_toml" ]] || fail "missing rust-src library Cargo.toml at $rust_src_toml"
vendor_cache="$cache_root/cargo-vendor"
vendor_lock_hash="$(sha256sum "$workspace/Cargo.lock" "$rust_src_toml" | sha256sum | awk '{print $1}')"
if [[ ! -f "$vendor_cache/.vendor-stamp" || "$(cat "$vendor_cache/.vendor-stamp" 2>/dev/null)" != "$vendor_lock_hash" ]]; then
    rm -rf "$vendor_cache"
    mkdir -p "$vendor_cache"
    (
        cd "$workspace"
        cargo vendor --locked --versioned-dirs --sync "$rust_src_toml" "$vendor_cache" >/dev/null
    )
    printf '%s\n' "$vendor_lock_hash" > "$vendor_cache/.vendor-stamp"
fi
mkdir -p "$staging_root/opt/cargo-vendor" "$staging_root/root/.cargo"
cp -a "$vendor_cache/." "$staging_root/opt/cargo-vendor/"
cat > "$staging_root/root/.cargo/config.toml" <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "/opt/cargo-vendor"

[unstable]
target-applies-to-host = true
host-config = true

[build]
target-applies-to-host = false

[host]
rustflags = ["-Ctarget-feature=-crt-static"]
EOF

echo "[kvm-rootfs] 5/6 Staging inner qemu-system-x86_64, OVMF UEFI firmware, and verification initramfs..."
qemu_host_bin="$(realpath "$(command -v qemu-system-x86_64)")"
qemu_dst="$staging_root/opt/nested-kvm/qemu"
mkdir -p "$qemu_dst/bin" "$qemu_dst/lib" "$qemu_dst/share" "$staging_root/opt/nested-kvm/ovmf"
install -m 0755 "$qemu_host_bin" "$qemu_dst/bin/qemu-system-x86_64"

deps="$(ldd "$qemu_host_bin")"
if grep -q '=> not found' <<<"$deps"; then
    printf '%s\n' "$deps" >&2
    fail "host qemu-system-x86_64 has unresolved shared libraries"
fi
loader_name=""
while IFS= read -r lib; do
    [[ -n "$lib" && -f "$lib" ]] || continue
    install -m 0755 "$lib" "$qemu_dst/lib/"
    case "$(basename "$lib")" in
        ld-linux*.so*) loader_name="$(basename "$lib")" ;;
    esac
done < <(awk '$2=="=>" && $3 ~ /^\// {print $3} $1 ~ /^\// {print $1}' <<<"$deps")
[[ -n "$loader_name" ]] || fail "failed to locate dynamic loader for qemu-system-x86_64"

for rom_dir in /usr/share/qemu /usr/share/seabios /usr/lib/ipxe/qemu; do
    if [[ -d "$rom_dir" ]]; then
        cp -rL "$rom_dir/." "$qemu_dst/share/" 2>/dev/null || true
    fi
done

cat > "$staging_root/usr/local/bin/qemu-system-x86_64" <<EOF
#!/bin/sh
exec /opt/nested-kvm/qemu/lib/${loader_name} \\
    --library-path /opt/nested-kvm/qemu/lib \\
    /opt/nested-kvm/qemu/bin/qemu-system-x86_64 \\
    -L /opt/nested-kvm/qemu/share "\$@"
EOF
chmod 0755 "$staging_root/usr/local/bin/qemu-system-x86_64"

ovmf_json="$(cd "$workspace" && cargo xtask ovmf --arch x86_64)"
ovmf_code="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["code"])' <<<"$ovmf_json")"
ovmf_vars="$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["vars"])' <<<"$ovmf_json")"
[[ -f "$ovmf_code" && -f "$ovmf_vars" ]] || fail "failed to resolve OVMF code/vars paths"
install -m 0644 "$ovmf_code" "$staging_root/opt/nested-kvm/ovmf/code.fd"
install -m 0644 "$ovmf_vars" "$staging_root/opt/nested-kvm/ovmf/vars.fd"

compile_inner_initramfs "$staging_root/opt/nested-kvm/init.cpio"
ensure_inner_agents_rootfs
cp -a "$inner_agents_cache_img" "$staging_root/opt/nested-kvm/inner-agents-rootfs.img"
printf '%s\n' "$inner_agents_stamp" > "$staging_root/opt/nested-kvm/.inner-agents-stamp"

install -m 0755 "$app_dir/guest/build-inner-starry.sh" "$staging_root/usr/local/bin/build-inner-starry"
install -m 0755 "$app_dir/guest/run-inner-starry.sh" "$staging_root/usr/local/bin/run-inner-starry"
install -m 0755 "$app_dir/guest/bench-inner-net.sh" "$staging_root/usr/local/bin/bench-inner-net"
install -m 0755 "$app_dir/guest/bench-inner-spec.sh" "$staging_root/usr/local/bin/bench-inner-spec"
ensure_sysbench_bundle
tar -C "$staging_root" -xzf "$sysbench_bundle_tar"
compile_net_io_bench "$staging_root/usr/local/bin/net-io-bench"
compile_spec_compute_bench "$staging_root/usr/local/bin/spec-compute-bench"
compile_kvm_self_test "$staging_root/usr/local/bin/kvm-self-test"
install -m 0755 "$app_dir/guest/kvm-env-smoke.sh" "$staging_root/usr/bin/kvm-env-smoke.sh"

mkdir -p "$staging_root/etc/profile.d"
cat > "$staging_root/etc/profile.d/starry-kvm-sdk.sh" <<EOF
case ":\${PATH:-}:" in
    *":/opt/rust-toolchain/bin:"*) ;;
    *) export PATH="/usr/local/bin:/opt/rust-toolchain/bin:\${PATH:-/usr/sbin:/usr/bin:/bin:/sbin}" ;;
esac
export CARGO_TARGET_DIR="\${CARGO_TARGET_DIR:-/opt/starry-target}"
export LIBCLANG_PATH="\${LIBCLANG_PATH:-${libclang_guest_dir}}"
export TGOSKITS_PREBUILT_CONTAINER=1
EOF
chmod 0644 "$staging_root/etc/profile.d/starry-kvm-sdk.sh"

printf '%s\n' "$base_stamp" > "$staging_root/opt/.starry-kvm-base-stamp"
printf '%s\n' "$helper_stamp" > "$staging_root/opt/.starry-kvm-helper-stamp"

chmod 0755 "$staging_root"
chmod 0700 "$staging_root/root"
[[ -d "$staging_root/root/.cargo" ]] && chmod 0700 "$staging_root/root/.cargo"

echo "[kvm-rootfs] 6/6 Packing ${rootfs_size_mib} MiB sparse ext4 image at $output_img ..."
tmp_img="${output_img}.tmp.$$"
rm -f "$tmp_img"
truncate -s "${rootfs_size_mib}M" "$tmp_img"
fakeroot -- mkfs.ext4 \
    -q -F \
    -O ^metadata_csum,^metadata_csum_seed,^orphan_file \
    -b 4096 \
    -i 16384 \
    -E root_owner=0:0 \
    -d "$staging_root" \
    "$tmp_img"
e2fsck -fy "$tmp_img" >/dev/null 2>&1 || true
mv -f "$tmp_img" "$output_img"

echo "[kvm-rootfs] Ready: $output_img"
