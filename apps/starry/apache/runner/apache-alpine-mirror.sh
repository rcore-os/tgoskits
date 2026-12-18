#!/bin/sh

set -eu

APACHE_APK_MIRROR_TIMEOUT_SEC="${APACHE_APK_MIRROR_TIMEOUT_SEC:-120}"
APACHE_APK_REPO_FILE="/tmp/apache-apk-repositories"

# Resolve the Alpine release branch that matches the running rootfs, e.g. "v3.23".
# Pulling packages from a fixed branch keeps the musl/ABI in sync with the
# rootfs base; the moving "latest-stable" alias can drift to a newer Alpine
# release whose packages need a newer musl and then fail to relocate or segfault.
apache_apk_branch() {
    if [ -n "${APACHE_APK_BRANCH:-}" ]; then
        printf '%s\n' "$APACHE_APK_BRANCH"
        return 0
    fi
    release=""
    if [ -r /etc/alpine-release ]; then
        release=$(cat /etc/alpine-release 2>/dev/null)
    fi
    major=$(printf '%s' "$release" | cut -d. -f1)
    minor=$(printf '%s' "$release" | cut -d. -f2)
    if [ -n "$major" ] && [ -n "$minor" ]; then
        printf 'v%s.%s\n' "$major" "$minor"
    else
        printf 'latest-stable\n'
    fi
}

apache_write_repo_file() {
    mirror="$1"
    branch="$2"
    cat >"$APACHE_APK_REPO_FILE" <<EOF
$mirror/$branch/main
$mirror/$branch/community
EOF
}

apache_run_apk() {
    timeout "$APACHE_APK_MIRROR_TIMEOUT_SEC" apk --no-progress \
        --repositories-file "$APACHE_APK_REPO_FILE" "$@"
}

apache_apk_add_with_fallback() {
    mirror_cn="https://mirrors.tuna.tsinghua.edu.cn/alpine"
    mirror_global="https://dl-cdn.alpinelinux.org/alpine"
    branch=$(apache_apk_branch) || return 1

    # Only switch mirrors before the transaction. A failed package script can
    # leave a broken installed package, which another apk add will not repair.
    for mirror in "$mirror_cn" "$mirror_global"; do
        echo "APACHE_APK_MIRROR_TRY: $mirror/$branch"
        apache_write_repo_file "$mirror" "$branch" || return 1
        if apache_run_apk update; then
            echo "APACHE_APK_MIRROR_OK: $mirror/$branch"
            apache_run_apk add "$@" || return $?
            return 0
        else
            echo "APACHE_APK_MIRROR_FAIL: $mirror/$branch (apk update rc=$?)"
        fi
    done

    echo "APACHE_APK_ALL_MIRRORS_FAILED"
    return 1
}
