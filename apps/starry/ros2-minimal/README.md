# ros2-minimal — ROS2 (rclcpp + CycloneDDS) 节点在 StarryOS 上的最小运行链路

> 适配记录（兼容问题清单 39 条、张量契约）在同一 PR 的 [`../ros2-yolo-notes/`](../ros2-yolo-notes/)（文中 `清单 N` 指其中 `compat-issues.md` 第 N 条）；项目总结、端到端演示与实验日志在交付文档仓，链接见 PR 说明与进度 Issue。

项目三 1A 的落地 app。目标不是演示某个话题内容，而是证明 **ROS2 的 C++ 运行时链路能在 StarryOS 用户态跑起来**：
`rclcpp` 初始化 → DDS 参与者/节点建立 → 发布订阅投递 → 服务请求/响应 → 信号处理与退出。

## 组成

| 文件 | 作用 |
|---|---|
| `node` | 4.2 MB **纯静态** riscv64-linux-musl ELF（`readelf -d` 无动态段），由 ZigROS 用 zig 编译 rcl + rclcpp + rmw_cyclonedds_cpp + CycloneDDS 0.10.5 + spdlog |
| `qemu-riscv64.toml` | QEMU 参数与验收断言；`timeout = 420` |
| `build-riscv64gc-unknown-none-elf.toml` | 内核 feature 组合（rtc / serial / nvme / virtio-net） |
| `prebuild.sh` | 把二进制与两个脚本装进 `$STARRY_OVERLAY_DIR/usr/bin/`，并在装机前校验无 `NEEDED` 段 |
| `ros2-node.sh` | 直接启动节点（交互调试用），回显退出码 |
| `validate.sh` | **稳定性判据**：跑 20 s，要求话题投递 ≥ 10 条、服务往返 ≥ 8 次，打印 `ROS2_MINIMAL_TEST_PASSED` |

## 运行

```bash
# 容器内、单条 docker run 完成（WSL 会在命令结束后回收整个 VM）
docker run --rm --cpus=10 -v "$HOME/tgoskits:/workspace" -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest \
  bash -c 'git config --global --add safe.directory /workspace;
           cargo xtask starry app qemu -t ros2-minimal --arch riscv64'
```

## 实测结果（2026-11-30，riscv64 QEMU）

```text
root@starry:~# /usr/bin/validate.sh
ROS2_MINIMAL_COUNTS time=15 service=14
[INFO] [1796045081.943406500] [subscription]: Time: 1796045081
[INFO] [1796045082.637382300] [subscription]: Time: 1796045082
[INFO] [1796045082.727111500] [subscription]: Service responce: 0.728992
[INFO] [1796045094.633468900] [subscription]: Service responce: 0.999479
[INFO] [1796045095.628177400] [subscription]: Time: 1796045095
[INFO] [1796045095.629659900] [subscription]: Service responce: 1.00043
[INFO] [1796045096.316323800] [rclcpp]: signal_handler(signum=15)
ROS2_MINIMAL_TEST_PASSED
EXIT=0（44.41 s）
```

三个节点（publisher / subscription / service）同进程、`use_intra_process_comms(true)`、
每秒投递一条消息，订阅端在收到第二条起按 1 Hz 发起服务请求，响应值 ≈ 1.000 s 与发布周期一致。

## 两个前提条件（不是可选优化）

1. `ROS_AUTOMATIC_DISCOVERY_RANGE=OFF`：StarryOS 的 Linux syscall 层没有 `IP_MULTICAST_*` 系列
   socket 选项（`os/StarryOS/kernel/src/syscall/net/opt.rs` 的 `sys_setsockopt` 只覆盖
   SOL_SOCKET / IP_TOS / IP_PKTINFO / TCP_* 等），CycloneDDS 建传输连接时 `set IP_MULTICAST_IF`
   直接 `ENOPROTOOPT`，`rmw_create_node` 随即失败。设 OFF 后 rmw 会生成
   `<AllowMulticast>false</AllowMulticast>` 并给 domain 打 tag，只走单播。
2. 二进制必须用 **ReleaseFast**（或任何定义 `NDEBUG` 的优化档）编译：ReleaseSafe 下
   CycloneDDS `q_thread.c:257` 的 `assert(thrst->state == THREAD_STATE_INIT)` 会在新线程里
   偶发失败，被 zig 编成 `unimp` → `Illegal instruction`。详见
   `../ros2-yolo-notes/compat-issues.md` 第 10 条。

## 已知限制（留给 M2 / 1C）

- 单进程内三个节点，未做跨进程 / 跨机通信：多节点发现需要真正的 UDP 单播对端与
  `Peers` 配置，届时还要验证 StarryOS 侧的源地址选择与 `SO_BINDTODEVICE`。
- CycloneDDS 只启用单 typesupport（ZigROS 静态链接限制），`rosidl` 动态加载型特性不可用。
- 二进制来自 `~/zigros/examples/example_node`（zigros `37a16f2`，release 0.3.0）；
  源码不在本仓库内（上游 zigros），重建方法见交付文档仓 `适配记录/日志/` 的对应记录（链接见 PR 说明）。
