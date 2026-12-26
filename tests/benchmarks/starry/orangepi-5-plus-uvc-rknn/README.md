# Orange Pi 5 Plus UVC + RKNN Streaming Example

This case verifies the UVC-to-NPU pipeline on Starry:

1. open the UVC camera and continuously capture MJPEG frames;
2. keep only the latest captured frame so capture is not blocked by inference;
3. periodically decode the latest frame and run YOLOv8 with RKNN;
4. print each detection as `YOLO_RESULT`;
5. publish annotated frames directly from Starry as an HTTP MJPEG stream.

It intentionally does not modify `starry-contest/demo/yolov8`. The image runner
under `rknn-yolov8-image/` is a copied and trimmed version of the RKNN YOLOv8
demo with a streaming runner added for direct UVC capture.

The benchmark board config runs the image runner from the persistent Linux
rootfs directory `/guest/npu_demo/ci-v2`, so that directory must contain the
complete install tree:

- `/usr/bin/uvc-fps`
- `/guest/npu_demo/ci-v2/rknn_yolov8_image`
- `/guest/npu_demo/ci-v2/rknn_yolov8_stream`
- `/guest/npu_demo/ci-v2/rknn_yolov8_bench`
- `/guest/npu_demo/ci-v2/lib/librknnrt.so`
- `/guest/npu_demo/ci-v2/lib/librga.so`
- `/guest/npu_demo/ci-v2/model/yolov8.rknn`
- `/guest/npu_demo/ci-v2/model/coco_80_labels_list.txt`

The fixed-image benchmark board config also expects a validation asset set under
`/guest/npu_demo/ci-v2/validation/`:

- `images.txt`: list of the three validation image paths, relative to
  `/guest/npu_demo/ci-v2`;
- `expected.txt`: committed source asset with the expected detections for those
  images;
- `tennis-ball-close.jpg`;
- `tennis-ball-black-box.jpg`;
- `tennis-ball-plant.jpg`.

`expected.txt` is consumed as a source asset during routine Starry board tests.
Regenerating it on Linux is only a maintenance step for intentional changes to
the model, image set, threshold, RKNN runtime, or postprocess behavior; routine
Starry tests should not regenerate it.

When updating `expected.txt`, use the committed validation images instead of
capturing or synthesizing replacements. The benchmark board config expects the
three image files and the matching committed `expected.txt` to be installed
together.

Build the image runner:

```bash
tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/build-image-runner.sh
```

The native hardware smoke uses the maintained image runner in batch mode:

```sh
cd /guest/npu_demo/ci-v2
LD_LIBRARY_PATH="$PWD/lib:${LD_LIBRARY_PATH:-}" ./rknn_yolov8_image --batch \
  model/yolov8.rknn model/coco_80_labels_list.txt \
  model/picture1.jpg model/picture2.jpg model/picture3.jpg
```

Deploy the rebuilt `rknn_yolov8_image` and its matching libraries into
`/guest/npu_demo/ci-v2/` before enabling the updated native smoke configuration.
Copy the model, labels and three input images from this board's existing
`/guest/npu_demo/rknn_yolov8/model/` into `ci-v2/model/`. Keep the previous
executables, wrapper and runtime libraries unchanged so pre-merge jobs continue
to work. Do not switch a shared symlink. Update all four `OrangePi-5-Plus`
boards on the CI server before merging the new path. The historical
`rknn_yolov8_demo`/`yolov8.sh` pair is not used by this configuration.
The benchmark board config reads that tree in place from
`/guest/npu_demo/ci-v2`, so the complete matching install tree must be
predeployed there: `rknn_yolov8_image`, `rknn_yolov8_stream` and
`rknn_yolov8_bench`, the runtime libraries under `lib/`, the model and labels
under `model/`, and the validation images, `images.txt`, `expected.txt` and the
expected assets under `validation/`. Provision all four `OrangePi-5-Plus` CI
boards with the same directory before enabling this benchmark so any board can
run it. `init.sh` selects the image tree in a fixed order: an explicit
`UVC_RKNN_IMAGE_DIR` is used as given, otherwise the case's session-file deploy
archive URL is downloaded, and only when that download fails does it fall back
to the persistent Linux rootfs above. The board network is not guaranteed while
the download retries run, so the predeployed tree must still be complete and
rootfs provisioning cannot be skipped.
The batch runner requires at least one image, stops on an image/inference error,
and prints detection summaries and `UVC_RKNN_IMAGE_PASS images=3` only after all
three inferences and model cleanup succeed. A successful inference with no
detected objects is valid. The board test requires both a zero exit status and
exactly one final marker for the expected image count; it does not interpret
error wording or a diagnostic summary title as a verdict. Older executables
without this batch protocol fail the new check instead of silently passing.
The board wrapper writes its final verdict on a new line, so an interactive
shell prompt cannot prevent the runner from recognizing a failure immediately.

The deployment supports the Orange Pi board image's GLIBC 2.34 ABI. On x86_64
Linux, `build-image-runner.sh` defaults to a checksum-verified Arm GNU
11.3.Rel1 toolchain. Local builds can select another compatible toolchain with
`CROSS_COMPILE` or `CC` and `CXX`. The archive builder checks the ABI of the
programs and shared libraries before uploading them to a board session.

Install it into the board Linux rootfs:

```bash
export BOARD_IP=10.3.10.24
rsync -az --delete \
  tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/rknn-yolov8-image/install/rk3588_linux_aarch64/rknn_yolov8_image/ \
  orangepi@${BOARD_IP}:/tmp/rknn_yolov8_image/
ssh orangepi@${BOARD_IP} '
  printf "%s\n" orangepi | sudo -S rm -rf /rknn_yolov8_image &&
  printf "%s\n" orangepi | sudo -S mv /tmp/rknn_yolov8_image /rknn_yolov8_image &&
  printf "%s\n" orangepi | sudo -S chown -R root:root /rknn_yolov8_image &&
  sync
'
```

The rsync/ssh flow above and the Linux-side commands below are the manual
deployment into the legacy `/rknn_yolov8_image` tree. The Starry benchmark
board config does not use that path; it reads `/guest/npu_demo/ci-v2` as
described above.

Linux-side finite smoke test on the board:

```bash
ssh orangepi@${BOARD_IP} '
  cd /rknn_yolov8_image &&
  export LD_LIBRARY_PATH=/rknn_yolov8_image/lib:/usr/local/lib:/usr/lib/aarch64-linux-gnu:$LD_LIBRARY_PATH &&
  printf "%s\n" orangepi | sudo -E -S \
    ./rknn_yolov8_stream --model model/yolov8.rknn --label model/coco_80_labels_list.txt \
      --device 0 --width 320 --height 240 --fps 30 --duration-sec 8 --infer-every 2 --max-inferences 3 \
      --http-port 8080 --http-fps 15 --jpeg-quality 80
'
```

Linux-side fixed-image validation should pass before the realtime UVC benchmark
when the validation assets are present:

```bash
ssh orangepi@${BOARD_IP} '
  cd /rknn_yolov8_image &&
  export LD_LIBRARY_PATH=/rknn_yolov8_image/lib:/usr/local/lib:/usr/lib/aarch64-linux-gnu:$LD_LIBRARY_PATH &&
  printf "%s\n" orangepi | sudo -E -S \
    ./rknn_yolov8_bench --validate-list validation/images.txt --expected validation/expected.txt \
      --min-confidence 25 --core-mask all --profile
'
```

The validation command must print:

```text
UVC_RKNN_VALIDATE_PASS images=3
```

Linux-side 60-second benchmark smoke can be shortened during setup:

```bash
ssh orangepi@${BOARD_IP} '
  cd /rknn_yolov8_image &&
  export LD_LIBRARY_PATH=/rknn_yolov8_image/lib:/usr/local/lib:/usr/lib/aarch64-linux-gnu:$LD_LIBRARY_PATH &&
  printf "%s\n" orangepi | sudo -E -S \
    ./rknn_yolov8_bench --model model/yolov8.rknn --label model/coco_80_labels_list.txt \
      --device 0 --width 320 --height 240 --fps 30 --duration-sec 8 --infer-every 1 \
      --report-interval-sec 2 --min-confidence 25
'
```

For continuous manual testing with browser preview, use `--duration-sec 0
--max-inferences 0` and stop the program with `Ctrl+C`:

```bash
ssh orangepi@${BOARD_IP} '
  cd /rknn_yolov8_image &&
  export LD_LIBRARY_PATH=/rknn_yolov8_image/lib:/usr/local/lib:/usr/lib/aarch64-linux-gnu:$LD_LIBRARY_PATH &&
  printf "%s\n" orangepi | sudo -E -S \
    ./rknn_yolov8_stream --model model/yolov8.rknn --label model/coco_80_labels_list.txt \
      --device 0 --width 320 --height 240 --fps 30 --duration-sec 0 --infer-every 2 --max-inferences 0 \
      --http-port 8080 --http-fps 15 --jpeg-quality 80
'
```

Open the live annotated stream from another machine:

```text
http://<board-ip>:8080/stream.mjpg
```

Or fetch the latest annotated frame:

```text
http://<board-ip>:8080/snapshot.jpg
```

If the board is only reachable through SSH, forward the port first:

```bash
ssh -L 8080:127.0.0.1:8080 orangepi@${BOARD_IP}
```

Then open `http://127.0.0.1:8080/stream.mjpg` locally.

Run the Starry board example:

```bash
cargo xtask starry app board -t benchmark/orangepi-5-plus-uvc-rknn
```

The default example command uses `board-orangepi-5-plus.toml`, which runs a
bounded smoke test and exits after the success marker is printed. For continuous
manual testing with browser preview, pass the long-run board config explicitly:

```bash
cargo xtask starry app board -t benchmark/orangepi-5-plus-uvc-rknn \
  --board-config configs/board-orangepi-5-plus-long-run.toml
```

For the local board service, pass the concrete board type:

```bash
cargo xtask starry app board -t benchmark/orangepi-5-plus-uvc-rknn \
  -b OrangePi-5-Plus
```

Run the paired StarryOS/Linux benchmark through the unified entry:

```bash
cargo xtask bench --os starry --test uvc-rknn \
  --board-config configs/board-orangepi-5-plus-bench.toml \
  --board-type OrangePi-5-Plus
```

`--os starry` runs the benchmark board workload on the board's default Linux
first, then boots StarryOS and runs the same UVC capture plus RKNN inference.
The Linux side uses an auto-login ordinary user shell and verifies `uname` and
`/proc/version`; it never elevates privileges. Both sides require the same
Orange Pi 5 Plus, UVC camera and NPU with device access, a writable working
directory, network access to download current-session assets, `sha256sum`,
`mktemp`, and the predeployed runtime tree. Reading `/dev/video0` is not enough:
libuvc needs USB interface access, and missing permission makes `uvc_open` fail.
Do not replace the UVC measurement with a V4L2 smoke. Any upload must come from
the current session, never an old program. `--os linux` runs only Linux for
preflight and is not a formal pair. Only `configs/board-orangepi-5-plus-bench.toml`
is the performance config for unified bench. The default smoke config
`board-orangepi-5-plus.toml` and `configs/board-orangepi-5-plus-long-run.toml`
remain original single-side diagnostics and are not valid `bench --board-config`
values.

For single-side protocol diagnostics, the underlying app command remains:

```bash
cargo xtask starry app board -t benchmark/orangepi-5-plus-uvc-rknn \
  --board-config configs/board-orangepi-5-plus-bench.toml \
  -b OrangePi-5-Plus
```

If the underlying app is leased through a non-default shared service, add the
matching `--server` and `--port` values to that diagnostic command.

The benchmark board config first runs fixed-image validation, then starts the
realtime UVC benchmark. The UVC benchmark does not start the HTTP stream. It
runs camera capture and RKNN inference for 60 seconds, then prints one
machine-readable summary line:

```text
UVC_RKNN_VALIDATE_PASS images=3
UVC_RKNN_BENCH_RESULT duration_sec=... captured=... capture_fps=... inferences=... infer_fps=... bytes=... throughput_mib_s=... dropped_latest=... decode_errors=... inference_errors=... decode_ms_avg=... decode_ms_p50=... decode_ms_p95=... infer_ms_avg=... infer_ms_p50=... infer_ms_p95=... detections=... vm_size_kb=... vm_rss_kb=... vm_hwm_kb=... mem_total_kb=... mem_free_kb=... mem_available_kb=...
UVC_RKNN_BENCH_DONE
```

`init.sh` is the only place that starts a workload, and every board config
selects one workload through `UVC_RKNN_MODE`:

- `bench` runs the fixed-image validation followed by the 60-second benchmark
  and then prints the terminal `UVC_RKNN_BENCH_PASSED` verdict;
- `smoke` runs the bounded stream smoke test and lets the program print
  `UVC_RKNN_STREAM_DONE`;
- `stream` prints `UVC_RKNN_STREAM_BEGIN` and hands the session to the
  unbounded stream.

The benchmark verdict is strict: `UVC_RKNN_BENCH_PASSED` appears only after
`UVC_RKNN_VALIDATE_PASS images=3` was observed for the fixed three-image set
and after `rknn_yolov8_bench` finished the 60-second run with a zero exit
status, which the program itself only returns with at least one inference and
zero inference errors. Any failing step prints `UVC_RKNN_BENCH_FAILED` and no
pass marker. `UVC_RKNN_BENCH_RESULT` and `UVC_RKNN_BENCH_DONE` stay in the log
as benchmark evidence, but they are not board-config success conditions:
`success_regex` is a disjunction that ends the board session on the first
match, so an earlier marker would stop the run before the benchmark finished.
Because `init.sh` owns the workload, a board config must not start the same
binary again in `shell_cmd`.

To split the RKNN path into preprocessing, runtime, output, and postprocess
costs, enable profile mode:

```bash
RKNN_BENCH_PROFILE=1 ./rknn_yolov8_bench --duration-sec 8 --report-interval-sec 2
```

Profile mode adds one final summary line without changing the existing result
line:

```text
UVC_RKNN_BENCH_PROFILE_RESULT profile_samples=... perf_run_query_errors=... total_ms_avg=... letterbox_ms_avg=... inputs_set_ms_avg=... run_ms_avg=... outputs_get_ms_avg=... rknn_perf_run_ms_avg=... postprocess_ms_avg=...
```

Use `RKNN_BENCH_PROFILE_FRAMES=1` or `--profile-frames` for one
`RKNN_PROFILE` line per inference.

The same bounded smoke test is also selected by `board-orangepi-5-plus.toml`
through `UVC_RKNN_MODE=smoke`, so this direct board command runs the default
example as well:

```bash
cargo starry board \
  -c tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/build-aarch64-unknown-none-softfloat.toml \
  --target aarch64-unknown-none-softfloat \
  --board-config tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/board-orangepi-5-plus.toml \
  -b OrangePi-5-Plus \
  --server 10.30.12.60 \
  --port 2999
```

For the direct long-run command, switch `--board-config` to
`tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/configs/board-orangepi-5-plus-long-run.toml`.
Keep the long-run command running while viewing the stream, and stop it with
`Ctrl+C` when done. Starry uses DHCP by default; use the `eth0: DHCP acquired
address ...` boot log as `<starry-board-ip>`, then open
`http://<starry-board-ip>:8080/stream.mjpg`.
