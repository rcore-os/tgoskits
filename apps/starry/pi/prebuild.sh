#!/usr/bin/env bash
# prebuild.sh — provision Node.js 24, CLI tools (bash, ripgrep, curl, ca-certificates),
# and @mariozechner/pi-coding-agent into the StarryOS Alpine app overlay.
#
# Env from the app runner: STARRY_ARCH, STARRY_ROOTFS (base alpine working copy),
# STARRY_STAGING_ROOT (scratch extraction tree), STARRY_OVERLAY_DIR, STARRY_APP_DIR.
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
arch="${STARRY_ARCH:?prebuild: STARRY_ARCH required}"
base_rootfs="${STARRY_ROOTFS:?prebuild: STARRY_ROOTFS required}"
staging_root="${STARRY_STAGING_ROOT:?prebuild: STARRY_STAGING_ROOT required}"
overlay_dir="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"
ASSETS="$app_dir/assets"
PROG="$app_dir/programs"

alpine_branch="v3.23"
node_major="24"

qemu_runner_candidates() {
    case "$arch" in
        aarch64)     printf '%s\n' qemu-aarch64-static qemu-aarch64 ;;
        riscv64)     printf '%s\n' qemu-riscv64-static qemu-riscv64 ;;
        x86_64)      printf '%s\n' qemu-x86_64-static qemu-x86_64 ;;
        loongarch64) printf '%s\n' qemu-loongarch64-static qemu-loongarch64 ;;
        *) echo "prebuild: unsupported arch: $arch" >&2; exit 1 ;;
    esac
}

find_qemu_runner() {
    local candidate
    while IFS= read -r candidate; do
        if command -v "$candidate" >/dev/null 2>&1; then
            command -v "$candidate"
            return 0
        fi
    done < <(qemu_runner_candidates)
    echo "prebuild: missing qemu-user runner for arch $arch; tried: $(qemu_runner_candidates | paste -sd ', ' -)" >&2
    exit 1
}

qemu_runner="$(find_qemu_runner)"

ensure_host_tools() {
    local missing=()
    command -v debugfs >/dev/null 2>&1 || missing+=(e2fsprogs)
    command -v readelf >/dev/null 2>&1 || missing+=(binutils)
    if [[ ${#missing[@]} -gt 0 ]]; then
        if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
            echo "error: missing host dependencies in prepared container: ${missing[*]}" >&2
            exit 1
        fi
        if command -v apt-get >/dev/null 2>&1; then
            apt-get update && apt-get install -y --no-install-recommends "${missing[@]}"
        else
            echo "prebuild: missing host tools and no apt-get: ${missing[*]}" >&2
            exit 1
        fi
    fi
}

extract_base_rootfs() {
    rm -rf "$staging_root"
    mkdir -p "$staging_root"
    debugfs -R "rdump / $staging_root" "$base_rootfs" >/dev/null 2>&1
    [[ -x "$staging_root/sbin/apk" ]] || { echo "prebuild: base rootfs has no apk" >&2; exit 2; }
}

normalize_symlinks() {
    local link tgt rel
    while IFS= read -r link; do
        tgt="$(readlink "$link")"
        [[ "$tgt" == /* ]] || continue
        rel="$(realpath -m --relative-to="$(dirname "$link")" "$staging_root$tgt")"
        ln -sf "$rel" "$link"
    done < <(find "$staging_root/lib" "$staging_root/usr/lib" -type l 2>/dev/null)
}

install_alpine_packages() {
    [[ -f /etc/resolv.conf ]] && cp -f /etc/resolv.conf "$staging_root/etc/resolv.conf" || true
    local repo="https://dl-cdn.alpinelinux.org/alpine"
    printf '%s/%s/main\n%s/%s/community\n' "$repo" "$alpine_branch" "$repo" "$alpine_branch" \
        > "$staging_root/etc/apk/repositories"

    echo "prebuild: apk add nodejs npm icu-data-full bash ripgrep curl ca-certificates from Alpine $alpine_branch via $qemu_runner..."
    QEMU_LD_PREFIX="$staging_root" LD_LIBRARY_PATH="$staging_root/lib:$staging_root/usr/lib" \
        "$qemu_runner" -L "$staging_root" "$staging_root/sbin/apk" \
            --root "$staging_root" \
            --repositories-file "$staging_root/etc/apk/repositories" \
            --keys-dir "$staging_root/etc/apk/keys" \
            --update-cache --no-progress --no-scripts \
            add nodejs npm icu-data-full bash ripgrep curl ca-certificates
}

verify_node() {
    [[ -x "$staging_root/usr/bin/node" ]] || { echo "prebuild: no /usr/bin/node after install" >&2; exit 4; }
    local nodever loader="$staging_root/lib/ld-musl-${arch}.so.1"
    if [[ "$(uname -m)" = "$arch" && -x "$loader" ]]; then
        if ! nodever="$("$loader" --library-path "$staging_root/lib:$staging_root/usr/lib" \
            "$staging_root/usr/bin/node" -p 'process.versions.node')"; then
            echo "prebuild: Node version probe failed" >&2
            exit 5
        fi
    else
        if ! nodever="$(QEMU_LD_PREFIX="$staging_root" "$qemu_runner" -L "$staging_root" \
            "$staging_root/usr/bin/node" --jitless -p 'process.versions.node')"; then
            echo "prebuild: Node version probe failed" >&2
            exit 5
        fi
    fi
    case "$nodever" in
        "$node_major".*) echo "prebuild: provisioned node v$nodever" ;;
        *) echo "prebuild: need Node $node_major but got '$nodever'" >&2; exit 5 ;;
    esac
}

copy_to_overlay() {
    local src="$staging_root$1" dst="$overlay_dir$1"
    [[ -e "$src" ]] || { echo "prebuild: missing $1 after install" >&2; exit 6; }
    [[ -L "$src" ]] && src="$(readlink -f "$src")"
    install -Dm"$2" "$src" "$dst"
}

copy_so_closure() {
    local pending=("$@") seen=" " gp lib d
    while [[ ${#pending[@]} -gt 0 ]]; do
        gp="${pending[0]}"
        pending=("${pending[@]:1}")
        [[ "$seen" == *" $gp "* ]] && continue
        seen+="$gp "
        while IFS= read -r lib; do
            for d in lib usr/lib usr/local/lib; do
                if [[ -e "$staging_root/$d/$lib" ]]; then
                    copy_to_overlay "/$d/$lib" 0644
                    pending+=("/$d/$lib")
                    break
                fi
            done
        done < <(readelf -d "$staging_root$gp" 2>/dev/null | sed -n 's/.*Shared library: \[\(.*\)\].*/\1/p')
    done
}

run_npm_install() {
    local dir="$1"; shift
    if command -v npm >/dev/null 2>&1; then
        echo "prebuild: npm install via host npm $(npm --version)"
        if ( cd "$dir" && npm install --ignore-scripts --omit=optional --no-audit --no-fund --loglevel=warn "$@" ); then
            return 0
        fi
        echo "prebuild: host npm install failed; trying apk-provisioned npm under qemu-user" >&2
    fi

    local npm_cli="$staging_root/usr/lib/node_modules/npm/bin/npm-cli.js"
    [[ -f "$npm_cli" ]] || { echo "prebuild: no host npm and no apk npm at $npm_cli" >&2; return 1; }

    echo "prebuild: npm install via apk npm under $qemu_runner (musl node, arch $arch)"
    ( cd "$dir" && QEMU_LD_PREFIX="$staging_root" HOME="$dir" \
        "$qemu_runner" -L "$staging_root" "$staging_root/usr/bin/node" --jitless "$npm_cli" \
            install --ignore-scripts --omit=optional --no-audit --no-fund --loglevel=warn "$@" )
}

provision_pi() {
    local pi_dir="$overlay_dir/usr/local/lib/pi"
    local stage
    [[ -f "$ASSETS/package.json" ]] || { echo "prebuild: missing assets/package.json" >&2; exit 7; }

    stage="$(mktemp -d "${TMPDIR:-/tmp}/pi-npm.XXXXXX")"
    cp "$ASSETS/package.json" "$stage/"

    local extra=() npm_cache="${PI_NPM_CACHE:-${NODE_DL_ROOT:+$NODE_DL_ROOT/npm-cache}}"
    if [[ -n "$npm_cache" && -d "$npm_cache" ]]; then
        echo "prebuild: using local npm cache $npm_cache (--prefer-offline; network on miss)"
        extra=(--cache "$npm_cache" --prefer-offline)
    fi

    if ! run_npm_install "$stage" "${extra[@]}"; then
        echo "prebuild: npm install failed (need network to npm registry or populated cache)" >&2
        rm -rf "$stage"
        exit 7
    fi

    local cli_js="$stage/node_modules/@mariozechner/pi-coding-agent/dist/cli.js"
    [[ -f "$cli_js" ]] || {
        echo "prebuild: missing $cli_js after npm install" >&2
        rm -rf "$stage"
        exit 7
    }

    rm -rf "$pi_dir"
    mkdir -p "$pi_dir"
    cp "$stage/package.json" "$pi_dir/package.json"
    cp -a "$stage/node_modules" "$pi_dir/node_modules"
    rm -rf "$stage"

    mkdir -p "$overlay_dir/usr/local/bin"
    cat > "$overlay_dir/usr/local/bin/pi" <<'EOF'
#!/bin/sh
exec /usr/bin/node /usr/local/lib/pi/node_modules/@mariozechner/pi-coding-agent/dist/cli.js "$@"
EOF
    chmod 0755 "$overlay_dir/usr/local/bin/pi"
}

populate_overlay() {
    local bins=(/usr/bin/node /usr/bin/rg /usr/bin/curl)
    if [[ -e "$staging_root/bin/bash" ]]; then
        bins+=(/bin/bash)
    elif [[ -e "$staging_root/usr/bin/bash" ]]; then
        bins+=(/usr/bin/bash)
    else
        echo "prebuild: missing bash after apk add" >&2
        exit 6
    fi

    local bin
    for bin in "${bins[@]}"; do
        copy_to_overlay "$bin" 0755
    done
    copy_so_closure "${bins[@]}"

    if [[ -e "$overlay_dir/bin/bash" && ! -e "$overlay_dir/usr/bin/bash" ]]; then
        mkdir -p "$overlay_dir/usr/bin"
        ln -sf /bin/bash "$overlay_dir/usr/bin/bash"
    fi
    ln -sf node "$overlay_dir/usr/bin/nodejs" 2>/dev/null || true

    # ELF program interpreter (musl dynamic loader) under its real name.
    local interp real
    interp="$(readelf -l "$staging_root/usr/bin/node" 2>/dev/null \
        | sed -n 's/.*program interpreter: \(.*\)\]/\1/p' | tr -d ' ')"
    if [[ -n "$interp" && -e "$staging_root$interp" ]]; then
        real="$interp"
        [[ -L "$staging_root$interp" ]] && real="$(readlink -f "$staging_root$interp")" \
            && real="${real#"$staging_root"}"
        install -Dm0755 "$staging_root$real" "$overlay_dir$interp"
    fi

    # ICU data table (icu-data-full).
    if [[ -d "$staging_root/usr/share/icu" ]]; then
        mkdir -p "$overlay_dir/usr/share/icu"
        cp -a "$staging_root/usr/share/icu/." "$overlay_dir/usr/share/icu/"
    fi

    # CA certificates for curl and Node TLS.
    if [[ -d "$staging_root/etc/ssl/certs" ]]; then
        mkdir -p "$overlay_dir/etc/ssl/certs"
        cp -a "$staging_root/etc/ssl/certs/." "$overlay_dir/etc/ssl/certs/"
    fi
    if [[ -e "$staging_root/etc/ssl/cert.pem" ]]; then
        copy_to_overlay /etc/ssl/cert.pem 0644
    fi
    if [[ -d "$staging_root/usr/share/ca-certificates" ]]; then
        mkdir -p "$overlay_dir/usr/share/ca-certificates"
        cp -a "$staging_root/usr/share/ca-certificates/." "$overlay_dir/usr/share/ca-certificates/"
    fi

    # musl loader search path.
    if [[ -f "$staging_root/etc/ld-musl-${arch}.path" ]]; then
        install -Dm0644 "$staging_root/etc/ld-musl-${arch}.path" \
            "$overlay_dir/etc/ld-musl-${arch}.path"
    else
        mkdir -p "$overlay_dir/etc"
        printf '/lib\n/usr/lib\n/usr/local/lib\n' > "$overlay_dir/etc/ld-musl-${arch}.path"
    fi

    provision_pi
    provision_runner
    install -Dm0755 "$PROG/pi-offline-smoke.sh" "$overlay_dir/usr/bin/pi-offline-smoke.sh"

    echo "prebuild: staged node + tools + .so closure + ICU + certs + pi + runner; overlay ready for $arch"
}

provision_runner() {
    local manifest="$app_dir/runner/Cargo.toml"
    local target="${arch}-unknown-linux-musl"
    local target_dir="${CARGO_TARGET_DIR:-$app_dir/runner/target}"
    [[ -f "$manifest" ]] || { echo "prebuild: missing $manifest" >&2; exit 8; }
    echo "prebuild: building pi-runner ($target)"
    cargo build --release --manifest-path "$manifest" --target "$target" --target-dir "$target_dir"
    local bin="$target_dir/$target/release/pi-runner"
    [[ -x "$bin" ]] || { echo "prebuild: missing built binary $bin" >&2; exit 8; }
    install -Dm0755 "$bin" "$overlay_dir/usr/local/bin/pi-runner"
}

ensure_host_tools
extract_base_rootfs
normalize_symlinks
install_alpine_packages
verify_node
populate_overlay
