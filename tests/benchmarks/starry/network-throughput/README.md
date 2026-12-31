# Starry 网络吞吐基准

统一入口 `cargo xtask benchmark --os starry --test network-throughput` 在 Orange Pi 5 Plus 或 AKA-00-SG2002 上测量到 ostool-server 的 HTTP 流式吞吐。它使用专用 TCP 3000 端口，不依赖 iperf 客户端或服务端；管理 API 继续使用 2999。每日性能任务通过 `.github/ci/checks/benchmarks.toml` 选择 OrangePi 配置，并在同一个 check 内先运行该板默认 Linux，再运行 StarryOS。

## 1. 传输模型

`network-bench.sh` 为每条流调用 `POST /v1/tests` 创建独立测试。双向场景在同一个 ID 上并行运行上传和下载；多流场景为各流创建不同 ID，因而能同时检查板端和服务器的并发路径。

### 1.1 流量生成

T01–T07 依次覆盖单流 TX、单流 RX、单流双向、2/4/8 流 TX 和 4 流 RX。TX 表示板端上传到 `PUT /v1/tests/{id}/upload`，RX 表示板端从 `GET /v1/tests/{id}/download?duration_secs=N` 下载。`c/CMakeLists.txt` 交叉编译共享的 `upload-source.c`：它按单调时钟连续写出 128 KiB 固定块，不缓存完整传输；下载响应由 curl 直接丢弃。

### 1.2 结果判定

传输结束后，`network-bench.sh` 查询 `GET /v1/tests/{id}` 核对终态。每条流必须为 `completed` 且有实际字节数。上传的服务端字节数必须等于 `upload-source` 报告的有效载荷字节数，下载的服务端字节数必须等于 curl 的 `size_download`。每流平均速率按服务端最终字节数和单调时钟耗时计算；并行流速率相加。多流上传时状态查询可能被数据流延后，因此不在传输中查询预热快照。

## 2. 板卡运行

`init.sh` 只从本次会话下载并执行 `bootstrap.sh`，避免把完整下载逻辑塞进串口命令。后者下载 `network-bench.sh` 与静态链接的 `upload-source`；若板端没有 curl，则先用 wget 下载本次会话打包的 curl 和 musl 依赖。板卡配置通过 `${boardServerIp}` 提供当前服务端地址，因此不需要固定板卡 IP。同一应用存在两个板卡配置，统一 `benchmark` 默认按清单选择 OrangePi，其他板卡或显式复验时传入 `--board-config`。

OrangePi 配置通过 `cmdline` 设置 `init=/bin/sh` 并建立 `root@starry:` 提示符，使基准直接进入应用 shell，不依赖板卡默认 systemd 的启动结果。

### 2.1 启动命令

OrangePi 可以直接运行；AKA 构建还需要 Wi-Fi 凭据，以便启动后取得地址。两条命令各自构建、上传会话文件，运行指定系统的负载并检查失败标记。Linux 端通过默认系统自动登录普通用户 shell，并核对 `uname` 与 `/proc/version`；不会自动提权，运行前必须具备网卡访问和工作目录写权限。两端使用同一块板卡、同一网卡和本次重新上传的资产，不复用旧程序。会话脚本需要网络下载本轮资产并使用 `sha256sum`、`mktemp`；离线板不得以旧持久化程序进入统一配对。

```bash
(
  set -e
  TG_BENCH_BOARD_ID_FILE="$(mktemp)"
  export TG_BENCH_BOARD_ID_FILE
  trap 'rm -f -- "$TG_BENCH_BOARD_ID_FILE"' EXIT
  cargo xtask benchmark --os linux --test network-throughput \
    --board-config board-orangepi-5-plus.toml \
    --board-type OrangePi-5-Plus
  cargo xtask benchmark --os starry --test network-throughput \
    --board-config board-orangepi-5-plus.toml \
    --board-type OrangePi-5-Plus
)

(
  set -e
  TG_BENCH_BOARD_ID_FILE="$(mktemp)"
  export TG_BENCH_BOARD_ID_FILE
  trap 'rm -f -- "$TG_BENCH_BOARD_ID_FILE"' EXIT
  STARRY_WIFI_SSID='<ssid>' STARRY_WIFI_PASSWORD='<password>' \
    cargo xtask benchmark --os linux --test network-throughput \
    --board-config board-aka-00-sg2002.toml \
    --board-type AKA-00-SG2002
  STARRY_WIFI_SSID='<ssid>' STARRY_WIFI_PASSWORD='<password>' \
    cargo xtask benchmark --os starry --test network-throughput \
    --board-config board-aka-00-sg2002.toml \
    --board-type AKA-00-SG2002
)
```

对比时两端应使用相同配置。需要绕过配对流程查看单端协议时，底层 `cargo xtask starry app board -t benchmark/network-throughput` 仍保留。

### 2.2 测量档位

默认每场景运行三轮，每轮 10 秒，每轮后冷却 15 秒；打印三个样本及中位数，不设与机器绑定的吞吐门槛。终态快照、逐流速率和汇总保存在 `${TMPDIR:-/tmp}/starry-network-bench/`。可通过 `STARRY_NETWORK_BENCH_DURATION` 和 `STARRY_NETWORK_BENCH_COOLDOWN` 临时缩短诊断运行；正式结果使用默认值。

`network-bench.sh` 在两端输出 `STARRY_NETWORK_BENCH_RESULT`；Starry 端保持 `network-throughput/<case>/<direction>` 原指标名，Linux 端同名指标增加 `linux/` 前缀并在同一 check 中并列展示，单位为 Mbps。报告不设置吞吐比例阈值。HTTP 的测量协议和计时范围与旧 iperf3 不同，因此报告仍与旧 iperf3 指标分开，不把两者拼成同一条性能曲线。

本应用测量真实网络链路的 HTTP 流式吞吐。[LTP netstress 手动应用](../../../../apps/starry/qemu/ltp-netstress/README.md)测量请求响应和短连接性能，两个指标不能互换。
