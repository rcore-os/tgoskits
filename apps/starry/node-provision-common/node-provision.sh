#!/usr/bin/env bash
# Shared Node.js provisioning helpers sourced by StarryOS Node app prebuild scripts
# (apps/starry/node-lang and apps/starry/node-lib). Each app retains its own default
# Node major, Alpine package closure, and workload/carpet setup.

node_resolve_alpine_branch() {
    local major="${1:?}" env_name="${2:-NODE_MAJOR}"
    case "$major" in
        22) printf '%s\n' "v3.22" ;;
        24) printf '%s\n' "v3.23" ;;
        *)
            echo "prebuild: $env_name must be 22 or 24 (got '$major')" >&2
            return 2
            ;;
    esac
}

# Resolve the offline apk cache directory for a Node major.
# Versioned layout: <cache>/<arch>-node<major>. Node 22 keeps the legacy
# unversioned <cache>/<arch> fallback for pre-fetched v3.22 closures.
node_resolve_offline_apk_dir() {
    local cache_dir="${1:?}" arch="${2:?}" major="${3:?}"
    local versioned="$cache_dir/$arch-node$major"
    if [[ -d "$versioned" ]]; then
        printf '%s\n' "$versioned"
        return 0
    fi
    if [[ "$major" = "22" && -d "$cache_dir/$arch" ]]; then
        printf '%s\n' "$cache_dir/$arch"
        return 0
    fi
    return 1
}

node_verify_staged_binary() {
    local staging_root="${1:?}" arch="${2:?}" qemu_runner="${3:?}" node_major="${4:?}"
    [[ -x "$staging_root/usr/bin/node" ]] || { echo "prebuild: no /usr/bin/node after install" >&2; exit 4; }
    # Hard version gate: the staged Node binary must actually run and report
    # the requested major (instead of silently coming from a stale cache).
    # Fails fast on both probe failure and major mismatch.
    #
    # On a same-arch host, run the staged binary through its own musl loader
    # instead of qemu-user: no emulation is needed, and QEMU 8.2.2's x86_64
    # TCG internally SIGSEGVs on Node 24's V8 JIT.
    #
    # On cross-arch hosts the probe runs under qemu-user. It must be --jitless:
    # the version query needs no JIT, and disabling it avoids a QEMU user-mode
    # crash during V8 startup without changing how Node runs in the guest.
    local nodever="" loader="$staging_root/lib/ld-musl-${arch}.so.1"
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
