#!/bin/sh
set -eu

apk_add_with_retry() {
    attempt=1
    max_attempts=3
    retry_delay_seconds="${STARRY_APK_RETRY_DELAY_SECONDS:-5}"

    while ! apk add "$@"; do
        if [ "$attempt" -ge "$max_attempts" ]; then
            echo "apk add failed after $attempt attempts" >&2
            return 1
        fi

        echo "apk add failed on attempt $attempt; retrying" >&2
        if [ "$retry_delay_seconds" -gt 0 ]; then
            sleep "$((retry_delay_seconds * attempt))"
        fi
        attempt="$((attempt + 1))"
    done
}

case ",${STARRY_GROUPED_C_SUBCASES:-}," in
    *,apk-curl-equivalence,*)
        apk_add_with_retry curl
        test -x "$STARRY_STAGING_ROOT/usr/bin/curl"
        ;;
esac

case ",${STARRY_GROUPED_C_SUBCASES:-}," in
    *,ltp-syscalls,*|*,test-vfat-mount,*)
        apk_add_with_retry e2fsprogs
        test -x "$STARRY_STAGING_ROOT/sbin/mkfs.ext4"
        ;;
esac

require_linux_header() {
    if [ ! -f "$STARRY_STAGING_ROOT/usr/include/$1" ]; then
        apk_add_with_retry linux-headers
    fi
    test -f "$STARRY_STAGING_ROOT/usr/include/$1"
}

case ",${STARRY_GROUPED_C_SUBCASES:-}," in
    *,link-control,*) require_linux_header linux/capability.h ;;
    *,host-network,*) require_linux_header linux/errqueue.h ;;
    *,linux-bind-timewait,*|*,linux-bind-wildcard,*) require_linux_header linux/unistd.h ;;
esac

case ",${STARRY_GROUPED_C_SUBCASES:-}," in
    *,alsa-pcm,*)
        IFS= read -r staging_arch < "$STARRY_STAGING_ROOT/etc/apk/arch"
        if [ "$staging_arch" = x86_64 ]; then
            require_linux_header sound/asound.h
        fi
        ;;
esac
