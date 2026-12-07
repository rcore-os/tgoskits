#!/usr/bin/env bash
set -euo pipefail

if [[ "${STARRY_ARCH:-}" != "aarch64" ]]; then
    echo "linux-perf host prebuild only supports aarch64" >&2
    exit 1
fi

case_dir="${STARRY_CASE_DIR:?STARRY_CASE_DIR is required}"
work_dir="${STARRY_CASE_WORK_DIR:?STARRY_CASE_WORK_DIR is required}"
overlay_dir="${STARRY_CASE_OVERLAY_DIR:?STARRY_CASE_OVERLAY_DIR is required}"
runtime_root="$work_dir/linux-perf-runtime"
archive="$overlay_dir/usr/share/linux-perf/runtime.tar.gz"

for command in split tar; do
    command -v "$command" >/dev/null 2>&1 || {
        echo "missing host command: $command" >&2
        exit 1
    }
done

mkdir -p "$overlay_dir/usr/share/linux-perf" "$overlay_dir/usr/bin"

# prebuild.sh has already used the guest apk wrapper to resolve, verify and
# install the complete closure into this fresh app-local root.
for path in usr/bin/perf lib/ld-musl-aarch64.so.1; do
    [[ -x "$runtime_root/$path" ]] || {
        echo "guest prebuild did not install /$path in $runtime_root" >&2
        exit 1
    }
done

tar -czf "$archive" -C "$runtime_root" .
# Board session uploads cap each file at 64 MiB. Keep the gzip stream byte-for-
# byte identical, but expose it as two deterministic transient chunks which the
# guest concatenates before extraction. This also avoids special-casing the
# package closure between QEMU and the physical board.
split -n 2 -d -a 1 "$archive" "$archive.part-"
rm -f "$archive"
cp "$case_dir/linux-perf.sh" "$overlay_dir/usr/bin/linux-perf-run"
chmod 0755 "$overlay_dir/usr/bin/linux-perf-run"
