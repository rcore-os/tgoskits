# Orange Pi 5 Plus UVC Example

This case boots Starry on Orange Pi 5 Plus and runs a Rust `std` helper that
uses libuvc through manual FFI. The helper opens the first UVC camera, streams
MJPEG frames, and prints frame-rate and throughput statistics once per reporting
interval.

The helper is cross-compiled as a static AArch64 musl binary and uploaded with
the board session. `init.sh` downloads that session asset before starting the
test, so the case does not depend on `/usr/bin/uvc-fps` or any other persistent
board-rootfs preparation.

Run the paired board benchmark:

```bash
(
  set -e
  TG_BENCH_BOARD_ID_FILE="$(mktemp)"
  export TG_BENCH_BOARD_ID_FILE
  trap 'rm -f -- "$TG_BENCH_BOARD_ID_FILE"' EXIT
  cargo xtask benchmark --os linux --test uvc --board-type OrangePi-5-Plus
  cargo xtask benchmark --os starry --test uvc --board-type OrangePi-5-Plus
)
```

Linux 端通过内核 `uvcvideo` 驱动采集，自动登录用户需要对 `/dev/video0` 有读写权限（通常由 `video` 组提供）。程序检查驱动名和实际协商的 MJPEG 160×120、10 fps 模式，使用 V4L2 流式缓冲区接收真实帧。Starry 继续通过 libuvc 访问 USB 接口。对比结果包含两种系统采集栈的开销。Linux 无需写入原始 USB 节点，脚本不会修改设备权限或请求管理员密码。

配对运行需要同一块板和摄像头、可写的临时目录、网络、`sha256sum` 和 `mktemp`。两端下载当前会话的程序。Starry 保留最低数据量模式选择，报告核对格式、分辨率、帧率、帧间隔和轮次。

两端保持一个设备句柄打开，执行三轮各 3 秒的启停，检查每轮收到的帧和字节，最后保存一张 JPEG。Linux 检查 STREAMON 和 STREAMOFF，Starry 检查 libuvc 的异步传输取消。任一端失败或相机模式不匹配都会拒绝配对。Linux 日志包含 `backend=uvcvideo`。Starry 的输出如下。

```text
uvc-fps: lifecycle PASS rounds=3 active_alt=streaming->0->streaming pause_resume=ok async_iso_cancel_completion=ok
uvc-fps: done duration_sec=... frames=... avg_fps=... bytes=... saved=1 save_errors=0 avg_throughput_mib_s=...
-rw-r--r-- ... frame-000001.jpg
UVC_ENDPOINT_LIFECYCLE_OK
```

The source under `rust/` is built by the common Starry app asset pipeline.
`norm-uvc-sys` vendors libuvc and its native dependencies into the static
helper; the build and the board run therefore do not mutate the physical board
rootfs.
