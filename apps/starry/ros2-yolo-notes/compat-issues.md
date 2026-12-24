# 兼容问题清单

> 项目三交付物之「适配记录」的正式载体（详解文档：这份材料的重要性不亚于代码）。
> 规则：每遇一个问题就记一条，**随做随记**，不事后补写。每条必须给出「定位在哪一层」，因为本项目的训练目标之一就是分清「应用侧适配」与「内核能力缺失」的边界。
> 层级口径（自上而下）：应用 / 数据 → 运行时（libc、pthread、动态链接、syscall）→ 内核 → 工具链与宿主环境。

## 索引

| # | 日期 | 一句话 | 层级 | 是否上升为内核需求 | 状态 |
|---:|---|---|---|---|---|
| 1 | 2026-11-30 | 老项目 `best.pt` 是作废权重，10 帧全部 0 检测 | 数据 / 模型 | 否 | 已定性，已换模型 |
| 2 | 2026-11-30 | ultralytics 在中文路径下把路径打成乱码 | 工具链（宿主） | 否 | 已规避 |
| 3 | 2026-11-30 | 宿主 venv 缺 `onnx` 包，导出直接失败 | 工具链（宿主） | 否 | 已解决 |
| 4 | 2026-11-30 | ONNX 是静态 320×320，尺寸不符即报 InvalidArgument | 应用 / 推理引擎 | 否（但是 StarryOS 侧实现的硬约束） | 已记录 |
| 5 | 2026-11-30 | 容器内没有 ROS2 工具链，也没有系统级交叉 gcc | 工具链与宿主（容器） | 否（是 1A 工作量的决定因素） | 已勘察 |
| 6 | 2026-11-30 | `build-runtime.sh` pin 的 zlib deb 已从 Debian pool 移除（404） | 工具链（上游包漂移） | 否 | 已绕过 |
| 7 | 2026-11-30 | 容器缺 `patchelf` / `llvm-objdump-18` | 工具链（容器） | 否 | 已装 |
| 8 | 2026-11-30 | `build-bundle.sh` 的 `git rev-parse` 报 dubious ownership | 工具链（容器与挂载目录 uid 不一致） | 否 | 已绕过 |
| 9 | 2026-11-30 | StarryOS 的 Linux syscall 层没有 `IP_MULTICAST_*` 选项，CycloneDDS 建域即失败 | 内核（socket 选项）+ 中间件 | 否（应用侧可规避） | 已规避 |
| 10 | 2026-11-30 | CycloneDDS `q_thread.c:257` 的 `assert` 在 ReleaseSafe 静态构建下偶发 SIGILL | 中间件 / 运行时 | 否 | 已规避（ReleaseFast） |
| 11 | 2026-11-30 | StarryOS 无 ROS2 运行时与 DDS 库，1A 只能走静态单文件路线 | 运行时 / 工具链 | 否 | 已落地（ZigROS） |
| 12 | 2026-11-30 | 容器 `--rm` 不持久，每轮跑 app 都要重下 crates（约 4 分钟） | 工具链（容器） | 否 | 未处理（时间成本） |
| 13 | 2026-12-01 | `ROS_AUTOMATIC_DISCOVERY_RANGE=OFF` 把 PID 写进 domain tag，跨进程永不发现 | 中间件（rmw 实现） | 否 | 已换 `LOCALHOST` |
| 14 | 2026-12-01 | `LOCALHOST` 档自动选的接口是 eth0，发往 127.0.0.1 的报文收不到 | 中间件（配置） | 否 | 已 pin `lo` |
| 15 | 2026-12-01 | StarryOS 的 `lo` 回环可用，但 eth0 不能自环（QEMU user 网络） | 内核 / 宿主环境 | 否 | 已定性，跨进程走 `lo` |
| 16 | 2026-12-01 | `ParticipantGain=2` 配 auto index，两个进程的端口可能相撞 | 中间件（配置） | 否 | 已按进程固定 index |
| 17 | 2026-12-01 | 透明大页下的写缺页失败：aspace 报 `kernel object is in an invalid state` | 内核（THP 与 COW 交互） | 待评估（M2 观察） | 未修，未影响本轮判据 |
| 18 | 2026-12-01 | 进程退出时线程栈回收报 `quarantine: bad memory address` | 内核（运行时回收路径） | 否 | 已记录，未复现故障 |
| 19 | 2026-12-01 | 容器内 `CARGO_HOME=/opt/cargo`，写 `/root/.cargo/config.toml` 不生效，卡在 crates 索引 | 工具链（容器环境） | 否 | 已解决（写对路径 + USTC 稀疏镜像） |
| 20 | 2026-12-01 | rootfs 镜像默认下载到容器 `$TMPDIR`，`--rm` 后每轮重下 287 MB，GitHub Releases 直连不通 | 工具链（容器环境 + 网络） | 否 | 已解决（持久目录 + ghfast 镜像预置） |
| 21 | 2026-12-01 | `success_regex` 里把空白锚点写成四个反斜杠，正则永不命中，xtask 等满 600 s 超时并返回 1 | 工具链（xtask shell check 配置） | 否 | 已修（四个反斜杠 → 两个） |
| 22 | 2026-12-01 | Debian 的 `libonnxruntime1.27` riscv64 包要求 GLIBC_2.38，并牵出 protobuf/absl/re2 一整套 SO 闭包 | 工具链 / 运行时（动态链接闭包） | 否 | 已改路线（换 ncnn） |
| 23 | 2026-12-01 | ncnn 用 zig c++ 静态编成 1.42 MB riscv64-musl 单文件，无 SO 闭包 | 工具链（交叉编译） | 否 | 已落地 |
| 24 | 2026-12-01 | ncnn 的 ruapu 探测故意执行不支持的扩展指令，StarryOS 因此刷出 30+ 条 `IllegalInstruction` 内核日志 | 内核（异常投递日志）+ 应用（ncnn） | 否 | 已定性，不影响功能 |
| 25 | 2026-12-01 | 换推理引擎后的数值容差：ORT 与 ncnn 同图 IoU 0.835–0.97、score 差 ≤1.3%，消融证明 resize 只占 ≤0.003 | 应用 / 推理引擎 | 否 | 已定量，作为验收口径 |
| 26 | 2026-12-01 | QoS 的 deadline 是双向约束：发布端未设 deadline 时，订阅端设 300 ms 会被判策略不兼容 | 中间件（DDS QoS 语义） | 否 | 已定性，两端同设 |
| 27 | 2026-12-01 | `requested_deadline_missed` / `requested_incompatible_qos` 事件回调在 StarryOS 上可用，可作策略生效的判据 | 中间件 / 运行时 | 否 | 已验证 |
| 28 | 2026-12-01 | 四进程固定 index 可行，但同时上线的节点越多 SPDP 发现越慢（同时启动 19 s，错峰 2 s 后 2 s 内） | 中间件（发现时序） | 否 | 已定量，用例按陆续上线设计 |
| 29 | 2026-12-02 | 2.6 MB 图像消息经 CDR 序列化 + UDP 分片可完整跨进程送达，不需要共享内存 | 中间件（序列化与分片） | 否 | 已验证 |
| 30 | 2026-12-02 | `EventsExecutor` 只持有 node interface，角色对象在 `if` 块内析构会让定时器静默不触发 | 应用（rclcpp 用法） | 否 | 已修 |
| 31 | 2026-12-02 | 固定 `sleep` 的用例在整机慢 36 倍时给出「全零而不报错」的假失败；容器退出码不能当判据 | 应用（用例设计） | 否 | 已改为事件驱动等待 |
| 32 | 2026-12-02 | 端点匹配完成前发布 2.6 MB 消息触发 reliable 分片重传，单帧发布耗时 0.2 s → 3.5 s | 应用（发布节奏） | 否 | 已加 `--start-delay-ms` |
| 33 | 2026-12-02 | 2.6 MB 消息以 500 ms 间隔连发导致整条链路停滞 >10 min（depth 1 与 8 同样） | 应用侧暂定，可能涉及内核/驱动 | 暂不登记（待评估） | 降级为默认关闭探针 |
| 34 | 2026-12-02 | ustc crates 稀疏索引返回 429，重建耗时从 2 分钟变半小时 | 工具链（镜像源） | 否 | 已切 TUNA 并挂载 registry |
| 35 | 2026-12-02 | qemu-riscv64 预设未启用 USB，且 QEMU 无虚拟 UVC 模型，相机在 QEMU 上无设备可枚举 | 平台配置 / 宿主环境 | 否 | 已勘察，登记为硬件受限 |
| 36 | 2026-12-02 | virt 机器仅生成一路 uart 且被 console 占用；usb-serial 仅支持 CP210x，QEMU 无对应模拟 | 平台 / 驱动覆盖 | 否 | 已勘察，串口路径不可用 |
| 37 | 2026-12-02 | 上游已有 `uvc-v4l2` 真机测例（OrangePi 5 Plus），相机接入属「能力具备、硬件缺失」 | 上游能力 | 否 | 登记为事实基线 |
| 38 | 2026-12-02 | 1D 按边界处置：不开发虚拟摄像头驱动，登记环境受限并以网络数据面为最小替代 | 流程（边界处置） | 否 | 已定，见 `1D传感器驱动可行性勘察.md` |
| 39 | 2026-12-25 | P6 PPM 头解析少消费一个空白字节，像素错位一字节；修正后基线重生成并重跑四条链路 | 应用（输入解析） | 否 | 已修（PR 评审阻塞项） |

---

## 1. 老项目 `best.pt` 是作废权重，10 帧全部 0 检测

**现象**：用 `best.pt` 导出的 ONNX 跑 `data/e14_synthetic_test` 的 10 帧，全部 0 检测，输出最大分数仅 0.0136。先用官方 ultralytics 直接加载 `best.pt`（imgsz 320 与 640 都试）复核，同样 0 检测 —— 排除自制预处理、后处理的实现错误。

**根因**（老项目自带归档说明，`experiments/results/yolo_e14/Readme.txt`）：

> 合成数据 `data/synthetic_e14`（1500 帧）**由指向地板的错误相机生成**，目标物块从未入画；mAP50 ≈ 0.025、cls_loss 平台 ~3.0，不收敛。该目录产物已作废，与 `data/synthetic_e14`、`data/yolo_e14` 一同标记为废弃批次。根因定位时间 2026-08-25。

**层级判断**：数据 / 模型问题，与操作系统无关。这正是「应用侧适配」的典型案例 —— 遇到 0 检测，第一反应不该是怀疑系统，而应先用官方实现交叉验证。

**处理**：链路验证与演示改用 `资产/yolo/yolo11n.pt`（COCO 80 类，5.4 MB，未训练但检测有效）。`best_320.onnx` 保留在 `工作/模型/`，作为「同一链路、换模型」的对照证据 —— 它证明了链路本身能跑（输出形状、解码、NMS 都正确），只是模型没能力。

**影响面**：`资产来源.md` 的「使用限制」第 1 条原写「模型域差」，应更正为「权重作废」；项目进程 §2.3 的「可复用」表需要同步订正。

**是否上升为内核需求**：否。

---

## 2. ultralytics 在中文路径下把路径打成乱码

**现象**：导出日志里模型路径显示为 `G:\\\\\\OS\\-StarryOS\\\\\\yolo11n.pt`（中文目录名整段丢失），但导出与保存实际成功。

**层级判断**：工具链（宿主）的日志编码问题，不影响产物。

**处理**：导出脚本 `工作/scripts/export_onnx.py` 先把权重复制到 `工作/模型/` 再导出，产物路径全部由脚本自己掌控；同时导出后清理资产目录里的残留 `.onnx`，保证 `资产来源.md` 记录的 md5 不被污染（已用 `md5sum` 复核，7 个资产文件 md5 与记录完全一致）。

**是否上升为内核需求**：否。

---

## 3. 宿主 venv 缺 `onnx` 包，导出直接失败

**现象**：`ultralytics` 的 `export(format="onnx")` 需要 `onnx` 包，venv 里没有（`onnxruntime` 有，容易误以为够了）。

**层级判断**：工具链（宿主）。

**处理**：`pip install onnx`（装上 1.23.2）。此依赖只存在于宿主侧导出环节，StarryOS 侧只消费 `.onnx` 文件。

**是否上升为内核需求**：否。

---

## 4. ONNX 是静态 320×320，尺寸不符即报 InvalidArgument

**现象**：用 ultralytics 对同一 `.onnx` 传 `imgsz=640` 时，onnxruntime 直接报
`Got invalid dimensions for input: images — index: 2 Got: 640 Expected: 320`。

**层级判断**：应用 / 推理引擎边界。导出时 `dynamic=False`，形状写死在图里。

**处理**：固定 320×320；预处理必须把任意输入缩放并 pad 到该尺寸（见 `适配记录/张量契约.md` §二）。

**对 StarryOS 侧的约束**：C 侧推理引擎只需支持一组静态形状，反而简化了实现（不需要动态 shape 推断）；但相机话题分辨率变化时不能靠引擎自适应，必须在预处理里处理。

**是否上升为内核需求**：否。

---

## 5. 容器内没有 ROS2 工具链，也没有系统级交叉 gcc

**现象**（在 `ghcr.io/rcore-os/tgoskits-container:latest` 内逐项探测）：

```text
colcon / ros2 / ament / rosdep : 全部 MISSING
/opt/ros                       : 不存在
apt 里 ROS 源                   : 无（grep packages.ros.org 无命中），apt-cache policy ros-jazzy-ros-base 无输出
DDS 库                          : /usr/lib/x86_64-linux-gnu 下无 fastrtps / fastdds / ddsc
riscv64-linux-gnu-gcc           : MISSING
aarch64-linux-gnu-gcc           : MISSING
riscv64gc-unknown-linux-musl-gcc: MISSING
可用                            : clang / ld.lld / cmake / ninja，Rust target riscv64gc-unknown-linux-musl
```

**层级判断**：工具链与宿主（容器），不是 StarryOS 缺能力。

**结论**：1A 的 ROS2 节点不可能「apt 装好再编」，只有两条路 —— ① 从源码交叉编译 rclcpp + rcl + rmw + DDS 整条链（工作量远大于「跑通 talker/listener」的字面含义）；② 沿用 `apps/starry/sg2002-voice-commands` 的做法，用 musl target + 随包运行库编出 C/C++ 可执行文件，先打通话题语义的最小收发（此时「通信后端」可以不是 DDS，见 1C 的降级路径）。

**影响**：这是本项目最大的不确定性来源，也是 D30「先把方向二做实」的直接依据。若导师要求 1A 作为 M1 门槛，需要提前确认可用工时。

**是否上升为内核需求**：否。

> 2026-11-30 后记：该结论已被 ZigROS 实测部分推翻 —— 1A 的 ROS2 侧不必从零交叉编译整链，见 `适配记录/GitHub可用材料调研.md` §1.1。

---

## 6. `build-runtime.sh` pin 的 zlib deb 已从 Debian pool 移除（404）

**现象**：`sg2002-voice-commands/build-runtime.sh` 第 7 个 ORT 依赖包 `pool/main/z/zlib/zlib1g_1.3.dfsg+really1.3.1-1+b1_riscv64.deb` 下载返回 404，脚本 `set -e` 直接退出（EXIT=1）。原因：`deb.debian.org` 的 pool 只保留当前版本，旧版本被清理，而脚本把文件名与 sha256 都写死了。

**层级判断**：上游包漂移，非系统问题。

**处理**：换成现存版本 `zlib1g_1.3.dfsg+really1.3.2-4_riscv64.deb` 并重算 sha256（`c4c5ff0d…6b54`），在容器内对该文件打补丁后运行。**给后来者的建议**：所有 pin 死 Debian pool 包的脚本都有这个失效模式，遇到 404 先去 `https://deb.debian.org/debian/pool/main/<首字母>/<包名>/` 看现存版本。

**是否上升为内核需求**：否。

---

## 7. 容器缺 `patchelf` / `llvm-objdump-18`

**现象**：`build-runtime.sh` 开头逐个检查工具，缺 `patchelf` 直接 `missing required tool: patchelf`；补上后又报 `FileNotFoundError: 'llvm-objdump-18'`（用于 C906 `FENCE.TSO` 指令的改写检查）。

**层级判断**：容器环境缺件（`check-env.sh` 不检查这两个工具）。

**处理**：容器内 `apt-get update -qq && apt-get install -y patchelf llvm-18`。**注意**：`check-env.sh` 全绿 ≠ 所有 app 的构建依赖齐备，两者检查项不同。

**是否上升为内核需求**：否。

---

## 8. `build-bundle.sh` 的 `git rev-parse` 报 dubious ownership

**现象**：容器内以 root 访问挂载的 `/workspace`（宿主用户所有）时，`git -C "$app_dir" rev-parse --show-toplevel` 报
`fatal: detected dubious ownership in repository at '/workspace'`，脚本 EXIT=128。

**层级判断**：容器与宿主挂载目录的 uid 不一致（Git 的安全检查）。

**处理**：容器内先执行 `git config --global --add safe.directory /workspace`。

**是否上升为内核需求**：否。

---

## 9. StarryOS 的 Linux syscall 层没有 `IP_MULTICAST_*` 选项，CycloneDDS 建域即失败

**现象**：`/usr/bin/node`（ZigROS 编出的 rclcpp 静态节点）在 StarryOS 里启动，0.01 s 内报

```text
ddsi_udp_create_conn: set IP_MULTICAST_IF failed: Unsupported
[ERROR] [rmw_cyclonedds_cpp]: rmw_create_node: failed to create domain, error Error
libc++abi: terminating due to uncaught exception of type rclcpp::exceptions::RCLError:
  failed to initialize rcl node: error not set
Aborted (core dumped)
```

**定位**：读 `os/StarryOS/kernel/src/syscall/net/opt.rs` 的 `sys_setsockopt`，已实现的选项只有
`SOL_SOCKET` 的 REUSEADDR/BROADCAST/BINDTODEVICE/BUF 系列、`IP_TOS`、`IP_PKTINFO`、
`IPV6_V6ONLY/TCLASS/RECVTCLASS`、`TCP_INFO/CONGESTION`；**`IP_MULTICAST_IF` / `IP_MULTICAST_TTL` /
`IP_MULTICAST_LOOP` / `IP_ADD_MEMBERSHIP` 一个都没有**，落到 `call_dispatch!` 的兜底分支返回
`ENOPROTOOPT`。CycloneDDS 0.10.5 的 `ddsi_udp.c` 在建立 `DDSI_TRAN_QOS_XMIT_MC`（多播发送）连接时
无条件调 `set_mc_options_transmit_ipv4`，第一个 setsockopt 就失败并让整个 domain 创建返回错误。

**边界判断**：这是**内核能力缺失**（多播本身不在 smoltcp 适配层的实现范围内），但按项目详解文档第 3 条
边界，**不就地展开内核开发**，先给最小可行的应用侧规避。

**规避**：`export ROS_AUTOMATIC_DISCOVERY_RANGE=OFF`。该变量由 rcl 解析，rmw_cyclonedds_cpp 在
`rmw_node.cpp:1167-1185` 据此生成 `<General><AllowMulticast>false</AllowMulticast></General>`、
给 domain 加 tag 关闭自动发现，于是不再创建任何多播连接，只保留单播 socket。同进程内的
publisher/subscription/service 靠 `use_intra_process_comms(true)` 直接交付，不需要对端。

**影响面**：M1 阶段只影响「跨进程 / 跨机节点发现」，不影响话题与服务语义的验证。到 M2（1C 多节点通信）
必须解决：要么在 StarryOS 侧补多播 socket 选项（升格为内核需求），要么用 CycloneDDS 的 `Peers`
显式单播对端 + 验证 `SO_BINDTODEVICE`/源地址选择，要么换 MQTT/自定义 UDP 作为通信后端（§2.6 的降级路径）。

**是否上升为内核需求**：**本轮否**（已规避）；M2 若要求开箱即用的多节点发现，则需重新评估并作为内核需求上报。

---

## 10. CycloneDDS `q_thread.c:257` 的 `assert` 在 ReleaseSafe 静态构建下偶发 SIGILL

**现象**：把第 9 条的规避加进去后，节点仍然崩，但换成了另一种形态：**无任何输出直接
`Illegal instruction (core dumped)`**，StarryOS 侧日志给出

```text
user exception: ip=0x11d24f8, kind=IllegalInstruction, ec=0x2
#00 pc=0x11d24f8 ra=0x11d2496 ...
```

**定位过程**（三段交叉验证，缺任一环节都会误判成内核问题）：

1. **宿主复现**：`qemu-riscv64 ./node` 在 WSL 里同样崩 —— 说明与 StarryOS 无关，是**二进制自身**的问题。
2. **反汇编**：`riscv64-linux-gnu-objdump -d` 看 `0x11d24f8` 是 `0000`（`unimp`），即 zig 把
   `unreachable`/失败断言编成的 trap 桩；`-d in_asm` 抓到最后执行的翻译块是
   `IN: create_thread_wrapper … 0x11d88a8: 0000 illegal`。
3. **符号化**：重编一版 `strip = false` 的二进制，`addr2line` 定位到
   `src/core/ddsi/src/q_thread.c:257` = `assert (thrst->state == THREAD_STATE_INIT);`。

**根因**：`create_thread_int` 在 `thread_states.lock` 保护下把 `thrst->state` 写成 `THREAD_STATE_INIT`，
随即 `ddsrt_thread_create` 起新线程；新线程的第一件事就是 `assert(thrst->state == THREAD_STATE_INIT)`。
`state` 是普通（非原子）字段，在 riscv64 弱内存模型 + 模拟环境下，新线程读到的仍是旧值
`THREAD_STATE_ZERO` → 断言失败。带 gdb 跑时程序反而能连续工作十余秒（时序被拉长），进一步印证是竞态。

**处理**：改用 `-Doptimize=ReleaseFast` 重编（zig 在该档给 C 源码定义 `NDEBUG`，`assert` 编译为
no-op）。同一份源码、同一套库，重启后连续 15 次话题投递 + 14 次服务往返无异常。

**代价与残留风险**：断言被关掉后，若竞态真的发生，线程状态可能短暂不一致（`tsd_thread_state`
指向错误 slot），这类问题在长跑场景（M2/M4 的多节点、长时间巡检）可能以「偶发消息丢失」的形态浮现。
登记为待观察项：**若 M2 出现无法解释的丢包，先怀疑这里**。

**层级判断**：中间件（CycloneDDS 0.10.5）在 riscv64 静态构建下的线程状态竞态，非内核、非 libc。

**是否上升为内核需求**：否。

---

## 11. StarryOS 无 ROS2 运行时与 DDS 库，1A 只能走静态单文件路线

**现象**：StarryOS 的 alpine rootfs 里没有 `rclcpp` / `rmw` / `ddsc`，也没有 colcon/ament；
容器内同样没有 ROS2 工具链与系统级交叉 gcc（见第 5 条）。

**处理**：用 **ZigROS**（zig build，`-Dtarget=riscv64-linux-musl`）把 rcl + rclcpp +
rmw_cyclonedds_cpp + CycloneDDS + rosidl + spdlog 整栈编成 **4.2 MB 纯静态 ELF**
（`readelf -d` → `There is no dynamic section in this file`），直接丢进 rootfs overlay 的
`/usr/bin/node`，不依赖任何 loader 或共享库。

**取舍**（写清以便后来人评估）：ZigROS 只支持 CycloneDDS 与单 typesupport；静态链接下依赖
`dlopen` 的多 typesupport 不可用；构建期需要 python（empy 生成接口代码），运行期不需要。
换来的是「零运行时依赖 + 一条 `docker run` 就能重建」，对本项目 4 周窗口是决定性优势。

**是否上升为内核需求**：否。

---

## 12. 容器 `--rm` 不持久，每轮跑 app 都要重下 crates

**现象**：每轮 `docker run --rm` 都是全新容器，cargo registry 与 `target/` 缓存都在容器层，
一轮 `xtask starry app qemu` 前 4 分钟左右全部花在 `Downloading crates` 上（约 400 个包）。

**层级判断**：工具链（容器生命周期）。WSL 在命令结束后回收整个 VM，常驻容器跟着死
（`ExitCode=255`），所以不能靠「起一个容器反复 exec」省这一步。

**处理**：暂未优化。可选做法是把 `~/.cargo/registry` 与 `~/.cargo/git` 也挂到宿主
（`-v "$HOME/.cargo-docker:/root/.cargo"`），代价是镜像内预置的工具链与缓存混合。
本期按「一轮 5–8 分钟可接受」处理，不额外承担这个复杂度。

**是否上升为内核需求**：否。

---

## 13. `ROS_AUTOMATIC_DISCOVERY_RANGE=OFF` 把 PID 写进 domain tag，跨进程永不发现

**现象**：把 1A 的同一份二进制起成两个进程（`--role talker` / `--role listener`），沿用 `ros2-minimal` 里那套 `ROS_AUTOMATIC_DISCOVERY_RANGE=OFF`，20 秒窗口内 listener 收到 **0 条**消息。三个进程都正常启动、正常收到 SIGTERM，日志里没有任何 ERROR 或 WARN —— 表现与「网络不通」完全一样，但根因在配置语义。

**定位**：读 `rmw_cyclonedds_cpp` 的 `check_create_domain()`（`src/rmw_node.cpp`）。`OFF` 分支生成

```text
<Discovery><ParticipantIndex>none</ParticipantIndex><Tag>ros_discovery_off_<pid></Tag></Discovery>
```

并把 `add_static_peers` 置为 `false`（`ROS_STATIC_PEERS` 因此被丢弃，源码里还会打一条 warn）。tag 里带的是 **PID**，两个进程的 tag 必然不同，CycloneDDS 于是把对方当成另一个 domain。

**结论**：`OFF` 只在「本进程内部通信」这一种场景成立 —— `ros2-minimal` 用它是安全的（三节点同进程、靠 intra-process 直接交付，DDS 发现根本没被使用），但它不能作为跨进程的配置。

**处理**：改用 `LOCALHOST`。源码对它的处理是 `AllowMulticast=false` + `ParticipantIndex=auto` + `<Peer address="localhost"/>`，是唯一同时满足「关多播」与「保留一条可用 peer」的内置档。

**层级判断**：中间件（rmw_cyclonedds 的 discovery 策略实现）。StarryOS 侧没有参与。

**是否上升为内核需求**：否。

---

## 14. `LOCALHOST` 档自动选的网卡是 eth0，发往 127.0.0.1 的报文收不到

**现象**：切到 `LOCALHOST` 后仍是 0 条。用 `<Tracing><Verbosity>config</Verbosity>` 导出 CycloneDDS 最终配置，确认 `AllowMulticast=false`、`Peers=localhost`、`ParticipantIndex=auto`、`MaxAutoParticipantIndex=32`、`ParticipantGain=2` 全部按预期生效 —— 配置没问题，链路不通。

**定位**：`<Interfaces>` 未指定时 CycloneDDS 自动选择，实际选中的是 `eth0`（`NetworkInterface[@name]: lo` 只有在显式写 `lo` 时才会出现）。而 `<Peer address="localhost"/>` 解析为 127.0.0.1，报文从未到达绑定在 10.0.2.15 上的 socket。

**处理**：在 `CYCLONEDDS_URI` 里追加

```text
<General><Interfaces><NetworkInterface name="lo" multicast="false"/></Interfaces></General>
```

rmw 生成的片段在前、本片段在后（CycloneDDS 按顺序合并，后者覆盖前者）。追加后 listener 从 0 条变为 1 条；再去掉 participant index 的冲突（见第 16 条的实验记录）后达到 34 条。

**层级判断**：中间件（配置层，网卡选择）。

**是否上升为内核需求**：否。

---

## 15. StarryOS 的 `lo` 回环可用，但 eth0 不能自环

**现象**：自写 53 KB 静态 musl 探针 `netprobe` 在 StarryOS 内输出

```text
PROBE resolve localhost #0 AF_INET 127.0.0.1
PROBE resolve localhost #1 AF_INET6 ::1
PROBE lo_bind_lo ECHO_OK from=127.0.0.1 port=49154 bytes=4
PROBE any_bind_lo ECHO_OK from=127.0.0.1 port=49155 bytes=4
PROBE eth_self NO_REPLY poll=0 errno=22
```

即三件事：① `lo` 存在且真正回环 —— 绑定 127.0.0.1 与绑定 wildcard 两种方式都能把报文发给自己并收到；② `getaddrinfo("localhost")` 正常，IPv4 排在 IPv6 前面；③ 发往自身 eth0 地址 10.0.2.15 的报文收不到。

**结论**：eth0 自环失败不是 StarryOS 的缺陷 —— QEMU user 网络（slirp）不会把 guest 发往自身地址的包回环给 guest。这一条必须写明，否则后来人看到「绑定 eth0 不通」会先去翻内核网络栈。

**影响面**：QEMU 上的跨进程通信必须走 `lo`。上真板子（或把 QEMU 网络改成 tap）时才需要用 eth0 的地址，届时这段配置要跟着换。

**层级判断**：`lo` 回环由内核网络栈正常实现；「eth0 不通」来自宿主环境的网络模型。

**是否上升为内核需求**：否。

---

## 16. 默认 `ParticipantGain=2` 配 `auto` index，两个进程的端口可能相撞

**现象**：在 `Interfaces=lo` 已生效的前提下，两个进程 20 秒内只收到 **1 条**消息；同一份配置在宿主 `qemu-riscv64` 上能收满 20 条。差一条不是「偶尔通」，而是发现阶段勉强成立、数据面几乎没建起来。

**定位**：`<Tracing><Verbosity>config</Verbosity>` 导出的最终配置里写着 `Domain/Discovery/Ports/ParticipantGain=2`、`MaxAutoParticipantIndex=32`、`ParticipantIndex=auto`。端口按 7400 + 2·index 分配，`auto` 依赖「bind 失败就换下一个 index」的探测；两个进程各自探测时可能落到同一个 index，端口就被一个进程吃住。

**处理**：给每个进程写死 `ParticipantIndex`（talker=0、listener=1、service=2），并把 `SPDPInterval` 从默认 30 s 降到 5 s。40 秒窗口后两进程收到 **34 条**话题。

**未完全定性**：本轮把「固定 index」与「缩短间隔」一起改，没有单独量化各自贡献。若 M2 出现多节点偶发收不到，先分别回退这两项复现。

**层级判断**：中间件（端口分配策略），但它依赖内核的 UDP bind 冲突检测是否可靠。

**是否上升为内核需求**：否（若将来 `auto` 探测出现异常，需回头查内核 socket 的 `EADDRINUSE` 语义）。

---

## 17. 透明大页下的写缺页失败（内核，待评估）

**现象**：跨进程测试运行到第 28 秒时内核打印

```text
starry_kernel::mm::aspace:6416 failed to prepare page fault for VA:0xa4a0fd
(MappingFlags(READ | WRITE | USER)): kernel object is in an invalid state;
access=MappingFlags(WRITE | USER), request=PopulateRequest {
  range: VA:0xa4a000..VA:0xa4b000, preferred_leaf_size: 4096,
  fault_address: Some(VA:0xa4a0fd), fallback: BasePage },
preimage=Mapped { paddr: PA:0x80942000, flags: MappingFlags(READ | USER), page_size: 4096 },
descriptor=VmaDescriptor { ..., page_policy: Transparent { order: PageOrder(9) }, ... }
```

**读法**：VMA 的页策略是透明大页（`order: PageOrder(9)`，2 MB 阶），而命中缺页的既有映射是一张 4 KB 的 `READ | USER` 页；写访问要在这层上完成 COW 或权限升级，`populate` 落到 `fallback: BasePage` 时 aspace 判定「内核对象状态非法」，于是放弃处理。

**影响**：本轮判据未受影响 —— 报错之后 listener 仍继续收到消息直到窗口结束，最终 `ROS2_CROSSPROC_TEST_PASSED`。但这类缺页失败没有向用户态返回错误，等于静默丢弃一次缺页；长时间运行（M4 的园区巡检场景）可能表现为数据损坏或进程异常。

**层级判断**：**内核**（aspace 的 THP 与 COW 交互）。这是本轮唯一一条真正落在内核侧的问题，也是「不改内核」这条边界第一次遇到需要认真评估的样本。

**是否上升为内核需求**：待评估。按项目口径先「记录问题、评估影响、给出最小可行的规避方案」，本轮不改内核；若 M2/M4 出现无法解释的内存错误，再升级为内核需求并补最小复现。

---

## 18. 进程退出时线程栈回收报 `quarantine: bad memory address`

**现象**：测试收尾 `kill -TERM` 之后内核打印

```text
ax_runtime::thread::resources:309 task stack retained in kernel virtual quarantine: bad memory address
```

**读法**：线程栈退出时进入内核的虚拟地址隔离队列，`bad memory address` 说明隔离逻辑收到的地址不合法。

**影响**：进程已按预期退出，判据不受影响。连续两组用例都出现该行，属可重复但不致命的告警。

**层级判断**：内核（`ax_runtime` 的线程栈回收路径）。

**是否上升为内核需求**：否（目前只是告警）。记录在案；若 M4 反复起停进程时出现栈泄漏或地址空间耗尽，再回头查。

---

## 19. 容器内 `CARGO_HOME=/opt/cargo`，写 `/root/.cargo/config.toml` 不生效

**现象**：`cargo xtask starry app qemu` 反复卡在 `Updating crates.io index` —— 十分钟以上无任何新输出、无报错、无超时，只能手动 kill。连续三次重跑（含一次把宿主 cargo 目录挂到 `/root/.cargo`）表现完全一致。

**定位**：在容器里 `echo $CARGO_HOME` 得到 **`/opt/cargo`**，不是默认的 `/root/.cargo`。也就是说此前为加速而写的 `/root/.cargo/config.toml`（指向 USTC 稀疏镜像）**从未被读取**；同一份诊断还显示 `/opt/cargo/registry` 为空，说明镜像不预置 registry，每次 `docker run --rm` 都要从零拉全部依赖。`index.crates.io` 本身是通的（`curl` 返回 200，1.7 秒），因此卡住的是 cargo 的索引更新路径，不是网线。

**处理**：把 source replacement 写到 `$CARGO_HOME/config.toml`（本机实际路径 `/opt/cargo/config.toml`）：

```toml
[source.crates-io]
replace-with = "ustc"

[source.ustc]
registry = "sparse+https://mirrors.ustc.edu.cn/crates.io-index/"
```

写入后 90 秒内即进入 `Downloading` / `Compiling`（694 行输出），此前同一动作十分钟没有任何进展。入口脚本固化在 `~/run-crossproc.sh`，挂载进容器执行。

**教训**：容器里的路径假设要先 `echo` 一次再写配置。这类「配置文件写了但没人读」的故障与网络故障的外部表现完全相同，只能靠读环境变量分辨。

**层级判断**：工具链（容器环境 + crates 镜像）。

**是否上升为内核需求**：否。

---

## 20. rootfs 镜像默认下载到容器 `$TMPDIR`，`--rm` 后每轮重下 287 MB

**现象**：xtask 在 `syncing image registry` 之后开始下载
`rootfs-riscv64-alpine.img.tar.xz`，三次重试全部超时（`error sending request ... connection error`），
一轮 15 分钟仍无进展。

**定位**：两件事叠在一起。① `scripts/axbuild/src/image/config.rs` 的默认值是
`download_dir: std::env::temp_dir().join("tgosimages")` —— 落在容器 `/tmp`，`docker run --rm` 退出即丢，
所以每轮都要重新拉 287 MB；② 该文件只放在 GitHub Releases（`objects.githubusercontent.com`），
本机直连返回 000，而 `raw.githubusercontent.com` 正常，于是 registry 同步得过、镜像下载过不去。

**处理**：

1. `TGOS_IMAGE_DOWNLOAD_DIR` 指到挂载进来的持久目录，一轮下载长期复用。
   实测第二轮日志变成 `image archive verified at /tgosimages/...` +
   `image archive is unchanged; keeping rootfs at /workspace/target/axbuild/rootfs/rootfs-riscv64-alpine.img`，
   不再发起下载。
2. 首次下载走 GitHub 镜像补上：`ghfast.top` 实测 **6.3 MB/s**（`ghproxy.net` 仅 12 KB/s，
   274 MB 要 6.5 小时；`gh-proxy.com` 1.4 MB/s，另外两个测试源不通）。287 MB 用 2 分 15 秒拉完，
   sha256 `8f74733b…84bd1` 由 xtask 自己校验通过。

**固化形式**：入口脚本 `~/run-crossproc.sh`（挂载进容器执行）里同时做三件事 ——
写 `$CARGO_HOME/config.toml` 指向 USTC 稀疏镜像（清单 19）、`export TGOS_IMAGE_DOWNLOAD_DIR=/tgosimages`、
再 `cargo xtask starry app qemu -t ros2-crossproc --arch riscv64`。

**层级判断**：工具链（容器环境的缓存布局 + 网络可达性）。

**是否上升为内核需求**：否。

---

## 21. `success_regex` 里把空白锚点写成四个反斜杠，xtask 等满 600 s 超时并返回 1

**现象**：guest 侧两组用例都打印了 `ROS2_CROSSPROC_TEST_PASSED`，日志末尾却是
`root@starry:~# Error: QEMU timed out after 600s`，`docker run` 退出码 **1**。
也就是说「功能成立」与「命令成功」两个判据给出了相反结论。

**定位**：`qemu-riscv64.toml` 的 shell check 里写成了

```toml
success_regex = ["(?m)^ROS2_CROSSPROC_TEST_PASSED(_VIA_SUBNET_PEERS)?\\\\s*$"]
```

TOML 基本字符串会把 `\\` 折叠成一个 `\`，四个反斜杠因此变成正则里的 `\\s` ——
匹配「字面反斜杠 + s」，而不是空白字符。`\s` 永不命中，`success_regex` 永不成立，
xtask 于是一直等到整体超时（600 s）才放弃。

对照：`ros2-minimal` 同一行是两个反斜杠（`\\s`），所以它能在 44 秒正常收尾。

**处理**：`\\\\s` → `\\s`（`fail_regex` 同理；写错时失败路径同样只能靠超时暴露）。
修完的判据是日志末尾出现

```text
[axbuild] qemu run package=starryos target=... done (NN.NNs)
EXIT=0
```

而不是 `Error: QEMU timed out`。

**教训**：判断 app 是否真的通过，不能只看 guest 里的 `*_TEST_PASSED` ——
**xtask 的退出码与 `done (NN s)` 收尾行才是「别人一条命令能复现」的判据**；
guest 判据只证明功能成立。两者必须同时成立才算交付。

**层级判断**：工具链（xtask 的 shell check 配置）。

**是否上升为内核需求**：否。

---

## 22. Debian 的 ORT riscv64 包要求 GLIBC_2.38，并牵出一整套 SO 闭包

**现象与勘察**：`deb.debian.org` 直连只有 12 KB/s（5.2 MB 的包装了 5 分钟只到 3.5 MB），改用阿里云镜像后 3.4 MB/s 秒下。两个包拿到手先看依赖：

```text
$ readelf -d libonnxruntime.so.1.27.0 | grep NEEDED
  libonnx.so.1 / libprotobuf.so.32 / libre2.so.11
  libabsl_raw_hash_set.so.20260107 / libabsl_hash.so.20260107 / libabsl_throw_delegate.so.20260107
  libabsl_raw_logging_internal.so.20260107
  libstdc++.so.6 / libm.so.6 / libgcc_s.so.1 / libc.so.6 / ld-linux-riscv64-lp64d.so.1
$ objdump -T libonnxruntime.so.1.27.0 | grep -oE 'GLIBC_[0-9.]+' | sort -uV | tail -1
GLIBC_2.38
$ objdump -T libonnxruntime.so.1.27.0 | grep -oE 'GLIBCXX_[0-9.]+' | sort -uV | tail -1
GLIBCXX_3.4.34
```

**判断**：宿主交叉 sysroot 是 Ubuntu 22.04（glibc 2.35、libstdc++ 12），链接层就过不去；即便把 Debian trixie 的 libc6 整个闭包搬进 bundle，也要在 StarryOS 上跑 glibc 2.38 的 loader 加十几个 SO —— 这正是 `sg2002-voice-commands` 走过的路，但那个包只带一个私有 glibc，ORT 这里要带 30 多个文件，`ld.so.cache`、`/proc/self`、`ifunc` 解析都会成为新的不确定项，与 §2.8 已验证的「单文件静态」形态背道而驰。

**决策**：不采用。1.27.0 的 deb 与解析结果留在 `~/ort-riscv/` 备查（将来若要正面移植 ORT，这是起点而不是终点）。改走 ncnn，见第 23 条。

**层级判断**：工具链 / 运行时（动态链接闭包与 glibc 版本下限）。

**是否上升为内核需求**：否（连内核都没走到）。

---

## 23. ncnn 用 zig c++ 静态编成 1.42 MB riscv64-musl 单文件

**做法**：源码用 `ghfast.top` 镜像拉 ncnn master（2.4 MB/s，15 MB tarball；2026-12-01 快照），CMake 3.22 + ninja，编译器用 zig 0.15.1 的 `cc` / `c++ -target riscv64-linux-musl`（包里没有交叉 g++，`sudo` 又要密码，zig 是唯一现成可用的 C++ 交叉编译器）。

```bash
cmake -G Ninja ../ncnn-master -DCMAKE_TOOLCHAIN_FILE=../tools/riscv64-zig.toolchain.cmake \
  -DCMAKE_BUILD_TYPE=Release -DNCNN_VULKAN=OFF -DNCNN_OPENMP=OFF -DNCNN_BUILD_TOOLS=OFF \
  -DNCNN_BUILD_EXAMPLES=OFF -DNCNN_BUILD_BENCHMARK=OFF -DNCNN_BUILD_TESTS=OFF \
  -DNCNN_PIXEL=OFF -DNCNN_STRING=ON -DNCNN_RVV=OFF
```

`NCNN_PIXEL=OFF` 是因为节点不需要图像解码（输入是 PPM，见 `工作/scripts/gen_ppm.py`）；`NCNN_OPENMP=OFF` 去掉 libgomp；`NCNN_RVV=OFF` 因为 QEMU 的 `-cpu rv64` 没有 V 扩展，标量路径才可执行。

**结果**：`libncnn.a` 51 MB → 静态链接 26 MB → `riscv64-linux-gnu-strip` 后 **1.42 MB**，`readelf -d` 无 `NEEDED`。overlay 直接 `install` 到 `/usr/bin/yolo`，不需要自带 loader，形态与 `ros2-minimal` 的 4.2 MB 静态节点一致。

**模型转换**：`pip install pnnx`（20261020 版，wheel 自带 66 MB 的 `pnnx.exe`）→

```bash
pnnx yolo11n_320.onnx "inputshape=[1,3,320,320]"
```

输出 297 层 param（24 KB）+ 5.3 MB bin，算子只剩 `Convolution / ConvolutionDepthWise / Swish / Split / BinaryOp / Concat / Sigmoid / Slice / Reshape / Pooling / Permute / Softmax / MemoryData / MatMul / Interp`，全部是 ncnn 标准层，没有 fallback 到自定义算子。输出 blob 形状 `w=2100 h=84`，与 ORT 的 `[1,84,2100]` 语义一致（差一个转置，程序里两种轴序都处理）。

**层级判断**：工具链（交叉编译与模型转换）。

**是否上升为内核需求**：否。

---

## 24. ncnn 的 ruapu 探测故意执行不支持的扩展，StarryOS 刷出 30+ 条 `IllegalInstruction`

**现象**：`validate-yolo.sh` 判据全过、结果与宿主逐位一致，但日志里在两次推理之间冒出 35 条同 pid 的内核告警：

```text
[ 22.455150 0:296352743448 starry_kernel::task::user:399] user exception: ip=0x1058260,
  fault_addr=0xf02573, kind=IllegalInstruction, ... ExceptionInfo { e: IllegalInstruction, stval: 15738227 }
```

**定位**：用带符号二进制做 `addr2line`，35 个 `ip` 全部落在 ncnn 的 `src/ruapu.h`：

```text
0x1058260  ruapu_some_v()            ruapu.h:397
0x10582d8  ruapu_some_zbkb()         ruapu.h:330
0x105833c  ruapu_some_zfbfmin()      ruapu.h:335
0x10586e6  ruapu_some_spacemitvfmadot() ruapu.h:358
```

ruapu 是 ncnn 自带的 CPU 特性探测库，探测方式是**故意执行目标扩展的指令，用 `sigaction(SIGILL)` + `sigsetjmp` 捕获后跳过** —— 在标准 Linux 上这些陷入只在内核里被静默转成信号，用户看不到；StarryOS 的异常投递路径会打印一行 `user exception`。

**结论**：这不是缺陷。反过来，它证明 StarryOS 的用户态信号机制（`sigaction` + `sigsetjmp/siglongjmp`）工作正常，ruapu 能在探测失败后正确恢复并继续跑出正确结果。代价只有两样：30 多行日志噪声，以及每次探测一次异常陷入（QEMU 上累计约 30 ms，相对 5.7 s 推理可忽略）。

**不修的理由**：ncnn 没有关闭 ruapu 的编译开关，patch vendored 源码要每次 rebuild 重打（与 D33 同理）；探测只在首次 `cpu_support_*` 调用时发生一次。

**层级判断**：内核（异常投递时的日志策略）+ 应用（ncnn 的探测实现）。

**是否上升为内核需求**：否。若 M4 长跑时日志量成为问题，应用侧的处理办法是编译时用 `-Druapu` 之外的替代（或在程序启动前先调 `ncnn::get_cpu_count()` 一次性完成探测，把噪声集中在启动阶段），不必动内核。

---

## 25. 换推理引擎的数值容差：ORT vs ncnn

**背景**：§3.3 原计划是在 StarryOS 上跑 onnxruntime，验收口径写的是「同版本 ORT + 同一 `.onnx` 下 IoU 与置信度应完全一致」。改走 ncnn 后，这条口径必须重新定义为「跨引擎容差」。

**同图对照**（`bus.jpg`，810×1080，conf 0.25 / IoU 0.45）：

| 目标 | ORT conf | ncnn conf | 逐框 IoU |
|---|---:|---:|---:|
| bus (cls 5) | 0.8461 | 0.8451 | 0.9998 |
| person | 0.8111 | 0.8107 | 0.9696 |
| person | 0.8027 | 0.8030 | 0.9993 |
| person | 0.7308 | 0.7319 | 0.9991 |
| person | 0.3172 | 0.3139 | 0.9978 |

检测集合完全同构（5 个、类别一致、无多检漏检），score 差最大 0.0033（约 1%），框位置差最大约 4.2 px（`person` 那个 IoU 0.9696 的框）。此表为 2026-12-25 按第 39 条修正 P6 头解析后的重测值：修正前 cpp 侧读到的是错位一字节的像素，故旧值（ncnn 0.8352 / IoU 0.9587 … 0.8350）偏低。

**消融**：先用 `工作/scripts/ablate_resize.py` 把「预处理差异」单独隔离 —— 把 C 里手写的双线性 letterbox 喂给 ORT，与 cv2 的 letterbox 结果对比（两个 canvas 有 18 634 个像素差 1）：

| 指标 | 只换 resize 时的 ORT 自身输出 |
|---|---|
| IoU | 0.9696 – 0.9999 |
| score 差 | ≤ 0.003 |

**结论**：resize 不是主因，差异来自引擎内部的浮点累加顺序（ncnn 标量卷积 vs ORT 向量化多线程）。因此跨引擎的验收口径定为：

1. 检测集合同构（数量、类别、无多余/丢失）；
2. 同一目标的 IoU ≥ 0.83；
3. score 不作逐位要求，量级一致即可。

同引擎重跑仍要求逐位一致 —— `validate-yolo.sh` 的 `repeatable` 一项检查的正是这个。

**层级判断**：应用 / 推理引擎（数值实现差异，不是系统能力问题）。

**是否上升为内核需求**：否。

---

## 26. QoS 的 deadline 是双向约束，发布端未设时订阅端单独设置会被判不兼容

**现象**：`qos_deadline` 用例第一版只给 listener 设 `deadline 300 ms`，talker 保持默认（无 deadline）。
预期是「1 Hz 发布下订阅端应不断报 deadline 错过」，实测却是一条消息都收不到，listener 日志里只有：

```text
[INFO] [subscription]: INCOMPATIBLE_QOS total_count=1 last_policy=4
```

**定位**：`rmw_qos_policy_kind.h` 里 `RMW_QOS_POLICY_DEADLINE = 1 << 2`，即 4 —— 不兼容点被准确定位到
DEADLINE 上。DDS 的兼容规则要求 offered deadline **不大于** requested deadline，而发布端未设时
offered 是无界值，于是订阅端的 300 ms 要求得不到满足，两侧根本不匹配。

**结论**：deadline 必须两端同设（本例都设 300 ms）。改后 `deadline_events=53`（20 s 窗口，1 Hz 发布
对 300 ms deadline，约每 333 ms 一次），消息照常收到 18 条。

**层级判断**：中间件 / DDS 语义，不是 StarryOS 的问题；同一份二进制在宿主 `qemu-riscv64` 上行为完全一致。

**是否上升为内核需求**：否。这条留作 1C 的配置口径：**凡是要用 deadline 做健康检查的节点，
发布端必须与订阅端对齐**，否则表现为「静默不匹配」而不是报错。

---

## 27. QoS 事件回调在 StarryOS 上可用，且是判定策略真正生效的唯一手段

**背景**：`--qos-events` 让 listener 注册 `requested_deadline_missed` 与 `requested_incompatible_qos`
两个事件回调。之所以要单独记一条，是因为**策略不生效时的表现与策略生效时一样安静** ——
消息回调什么都不打印，只有事件回调会报。

**实测**（2026-12-01，StarryOS QEMU）：

| 场景 | 消息侧 | 事件侧 | 结论 |
|---|---|---|---|
| 两端 `best_effort` | rx=19 | 无事件 | 匹配成功，策略一致 |
| 发布 `best_effort` / 订阅 `reliable` | rx=0 | `INCOMPATIBLE_QOS last_policy=16`（RELIABILITY） | 不兼容被中间件拒绝 |
| 两端 `deadline 300 ms` | rx=18 | `DEADLINE_MISSED total_count=53` | 事件按发布间隔稳定触发 |

三行的 `last_policy` 与 `total_count` 与 DDS 语义逐条对得上，说明 rclcpp 的 QoS 事件链路
（`rclcpp` → `rcl` → `rmw_cyclonedds_cpp` → CycloneDDS listener）在 StarryOS 上完整可用。

**层级判断**：中间件 / 运行时（用户态事件机制），不涉及内核。

**是否上升为内核需求**：否。反过来它是 StarryOS 用户态能力完备的一个正面证据（与清单 24 的
`sigaction` 探测同理，但这条是异步事件投递而非同步信号）。

**用法**：M2 / M4 的联调用例判定「发布者是否真的连上」时，应同时看事件与计数，不能只看有没有收到消息。

---

## 28. 并发节点数：四进程可行，但发现延迟随同时上线节点数增加

**背景**：`.ros2` 社区常把 `ParticipantIndex` 说成「数量上限」的问题，`ros2-crossproc` 原先按 0/1/2
硬编码三个索引，因此第四、第五个节点能否上线一直没有结论。

**第一轮**（三个 listener 同时启动，20 s 窗口）：`rx=11/12/2`。第三个 listener 的首条投递时刻是
窗口的最后一秒（1796128859，窗口从 840 起），另两个在 849/850 就已投递。日志里没有任何绑定失败
或端口冲突，说明**不是端口不够，而是发现慢**。

**第二轮**（启动错峰 2 s，40 s 窗口）：`rx=45/39/36`，三个 listener 的首条投递时刻在各自启动后
2 秒内（204/210/213，进程分别在 ~200/~208/~211 启动）。

**结论**：

1. 四节点（1 发布 + 3 订阅）在固定 index 下完全可行，`ParticipantIndex=0..3` 无冲突；
2. `ParticipantIndex=auto` 在两进程下也可用（`auto_index` 用例 rx=18/19），但多进程时端口分配不确定，
   模板仍建议按进程固定索引；
3. **同一时刻上线的节点越多，SPDP 握手越慢** —— 三个节点同时上线时，第三个要等约 19 s 才匹配；
   错开 2 s 后各自 2 s 内完成。原因尚未定位到具体报文，怀疑与 CycloneDDS 的 SPDP 发送节流
   在慢速模拟环境下的相互作用有关，本轮按「可观测现象」记录。

**对后续的影响**：M2 / M4 的多节点用例应按「陆续上线」的场景设计与计时（真实机器人上节点本来就是
陆续启动的）；若必须同时上线，发现窗口应给到 30 s 以上。

**层级判断**：中间件（发现时序）。不是内核能力缺失。

**是否上升为内核需求**：否。

---

## 29. 2.6 MB 的图像消息能跨进程完整送达（CDR 序列化 + UDP 分片，不需要共享内存）

**背景**：把 YOLO 推理接进话题链路时，最保守的设想是「大图像必须走共享内存/零拷贝，
否则 CycloneDDS 的 UDP 分片在模拟环境里必然丢包」，因此一度打算先把 letterbox 后的
320×320 画布（307 KB）作为传输格式。最终按「detector 端做完整预处理」实现（判据要求
推理路径与 `yolo-detect` 完全一致），传输的是一帧原始 RGB 2 624 400 B。

**实测**（`yolo-ros2`，三进程，reliable + keep_last(1)）：

| 平台 | source 发布耗时 | detector 收到 | 结论 |
|---|---:|---|---|
| 宿主 `qemu-riscv64` | 6.6 ms | `bytes=2624400` 完整 | 分片重组成立 |
| StarryOS QEMU | 255.6 ms | `bytes=2624400` 完整 | 同上，单帧 2.6 MB 可用 |

StarryOS 一轮（含模型加载 3.4 s、推理 5.7 s）整体 59.87 s 收尾、`EXIT=0`，
说明大消息没有引入可观测的重传风暴或内存压力（QEMU 给 1024 MB）。

**结论**：图像话题可以直接传原图，不必为「单文件静态 + 单播」的形态引入共享内存 IPC；
真实机器人上仍有优化空间（同机可换 intra-process 或共享内存传输），但**这不是链路成立的前置条件**。

**层级判断**：中间件（CDR 序列化 + DDS 分片），内核只负责 UDP 收发。

**是否上升为内核需求**：否。反过来这是 StarryOS 大包网络路径可用的一条证据。

**对后续的影响**：1D（相机驱动）接入时可以直接发原始帧；若帧率提高导致带宽成为瓶颈，
再考虑 `NCNN_PIXEL` 之外的格式压缩或共享内存，而不是提前改链路形态。

---

## 30. `EventsExecutor` 只持有 node interface：块内 `shared_ptr` 一析构，定时器就静默不触发

**现象**：`yolo-ros2` 第一版把 `node` / `publisher` / `timer` 都声明在
`if (role == source) { ... }` 块内，`executor.add_node(node->get_node_base_interface())`
之后块结束。运行日志里 `YOLO_NODE_CONFIG`、`SOURCE_FRAME`（读图成功）都打印了，
但**没有任何 `SOURCE_PUB`**，订阅端也一条消息都没收到 —— 看起来像发现失败或网络不通。

**定位**：第一轮在宿主 `qemu-riscv64` 上跑三进程，三个进程都正常启动、source 的
`SOURCE_FRAME`（读图成功）也打印了，但 source 一行 `SOURCE_PUB` 都没有，detector / monitor
的计数全为 0。此时先读代码而不是先怀疑网络：`executor.add_node()` 接收的是
`node->get_node_base_interface()`，而 `node` / `publisher` / `timer` 都是 `if` 块内的局部
`shared_ptr`，块一结束即析构，`spin()` 起来时节点已不存在，定时器自然一次都不触发。

**修法**：main 作用域放一个 `std::vector<std::shared_ptr<void>> keep`，三个角色各自把
`node` / `publisher` / `subscription` / `timer` push 进去（`ros2-crossproc` 用的是
`std::vector<std::unique_ptr<Publisher>>`，同一道理，只是当时只有发布者一类对象）。

**判据**：这类问题的特征是「构造函数与文件读取日志齐全、回调日志为零」。
排查顺序应是「事件循环里到底有没有活着的节点」，而不是先怀疑中间件或内核 ——
宿主 `qemu-riscv64` 上同样表现，与 StarryOS 无关，这也是「先在宿主跑一遍」的价值。

**层级判断**：应用侧（rclcpp 使用方式）。

**是否上升为内核需求**：否。

---

## 31. 固定 sleep 的用例会在慢环境里假失败（同一二进制，模型加载 3.4 s 与 108.8 s 各见过一次）

**现象**：`yolo-ros2` 第二轮（与第一轮**同一份二进制、同一镜像、同一 QEMU 参数**）
`detector_rx=0`、`det_count=0`、monitor 全零，判定 `YOLO_ROS2_TEST_FAILED`。
日志里 `DETECTOR_MODEL_LOADED load_ms=108849.8`，第一轮同一步是 **3409.1 ms**；
source 一次 2.6 MB 发布的 `pub_ms` 也从 255.6 变成 9529.1 —— 整台 guest 慢了约 36 倍。

**定位**：脚本原来的时序是「起 detector → `sleep 10` → 起 monitor → `sleep 8` → 起 source」。
慢的那一轮 detector 还在加载模型（没有 `DETECTOR_READY`），source 的帧已经发出；
此刻订阅者根本不存在，reliable 也留不住。**失败不是链路坏了，是用例对时序的假设坏了。**

**修法**：

1. 节点在实体创建完成后各打印一行 `SOURCE_READY` / `DETECTOR_READY` / `MONITOR_READY`；
   脚本改用 `wait_log <logfile> <pattern> <秒>` 轮询（rootfs 只有 busybox 的 grep/sleep，够用），
   detector 的预算 600 s、monitor 300 s、source 120 s。
2. source 默认发 **3 帧**（间隔 4 s），前两帧用来吸收发现窗口；detector / monitor 处理 1 帧即退出，
   判据仍只看那 5 行 `DET`（逐字节 `cmp`）。
3. `qemu-riscv64.toml` 的 `timeout` 1500 → **2400**，给最慢一次留出余量。

**改后**（第三轮）：`WAIT DETECTOR_READY after 6s` / `WAIT MONITOR_READY after 2s` /
`WAIT SOURCE_READY after 4s`，`source_pub=3`、`detector_rx=1`、`det_count=5`、
`det_matches_baseline=yes`、`YOLO_ROS2_TEST_PASSED`、`done (79.32s)`、`EXIT=0`。
同一轮 `infer=17074 ms`（第一轮 5 743 ms）再次说明整机时延只能当量级参考，判据必须只看功能与事件。

**经验**：这类用例的脆弱点通常不在中间件，而在「用墙钟代替事件」。凡是要「等某个进程就绪」，
就让该进程打一行就绪日志，让脚本按日志等待 —— 固定 sleep 在正常环境里永远通过，
只在慢的那一次给出误导性的全零。

**层级判断**：应用侧（用例设计），与内核、中间件无关。

**是否上升为内核需求**：否。

**附带一条判据纪律**：第二轮虽然判定失败，`docker run` 的退出码仍是 **0** —— xtask 只是打印
`=== FAIL PATTERN MATCHED: YOLO_ROS2_TEST_FAILED`。与清单 21 同一个坑：**容器退出码不能当判据**，
必须看 `*_TEST_PASSED` 行与 `done (NN s)`。

---

## 32. 端点匹配完成前发布大消息 → reliable 重传把一帧拖到秒级

**现象**：`yolo-ros2` 的 `backlog` 用例里 source 启动 500 ms 后就发第一帧，`SOURCE_PUB` 的 `pub_ms`
是 **3568.6 / 3842.5 / 3387.6 ms**；同一份二进制、同一 guest 上 period 20 s 的用例只要
**194.9–232.1 ms**，且 `detector_rx` 为 **0** —— 三帧一条都没送到。更早一轮（depth 8、无延迟）
source 连一行 `SOURCE_PUB` 都没有（publish 不返回），QEMU 仍有 20–30% CPU，等到用例超时才结束。

**定位**：差别不在队列深度（depth 1 与 depth 8 表现同样差），而在**发布时刻**。`--period-ms 500`
让 source 在启动 0.5 s 内开始发，此时它自己的 participant 刚广播过 SPDP，SEDP（端点信息交换）尚未
完成，writer 没有匹配的 reader。reliable writer 对 2.6 MB 样本做分片重传，把 200 ms 的发布拖成
3.5 s；三帧都在匹配完成前发完，就一条也留不住。宿主 `qemu-riscv64` 同配置 3 帧全收（3.5 s/帧），
说明这是「guest 上发现与分片发送都更慢」叠加出来的时间窗，不是 CycloneDDS 逻辑错。

**修法**：节点加 `--start-delay-ms`，定时器在窗口内直接 `return`；用例给两个 SPDP 周期（12 s）。
改后同一场景 `pub_ms` 回到 194.9–232.1 ms。

**判据**：`SOURCE_PUB` 出现即证明发布返回，所以脚本加了一条 `SOURCE_PUB` 看门狗（180 s）——
没有它，「发布阻塞」与「推理很慢」在日志里长得一模一样。

**层级判断**：应用侧（发布节奏）。**是否上升为内核需求**：否（正常节奏下不触发）。

---

## 33. 2.6 MB 消息以 500 ms 间隔连发会让整条链路停滞（>10 min）

**现象**：`backlog` 用例（3 帧、500 ms 间隔、先等 12 s 发现窗口）在 StarryOS 上跑了两轮，
depth 1 与 depth 8 各一次，都是 source 发出首帧后 **>10 分钟没有任何进展**
（detector 无 `DETECTOR_RX`、monitor 无 `RESULT_FRAME`），最后靠 600 s 窗口超时收场。
宿主 `qemu-riscv64` 同配置 3 帧全收（depth 1 时 `rx=2` —— 中间帧被 `KeepLast(1)` 覆盖；
depth 8 时 `rx=3`，时延 3.57→9.73 s 逐帧累积）。

**定位**：三个假设已排除 —— ① 发现未完成（本轮先等 12 s，首帧 `pub_ms` 正常）；
② depth 太小（depth 8 与 depth 1 一样停滞）；③ 内存不足（同窗口
`allocator_available_bytes` 仍近 948 MB）。剩下的方向是 guest 侧 2.6 MB 分片发送/接收缓冲，
同一窗口内还出现过 THP 写缺页失败（清单 17，`page_policy: Transparent { order: PageOrder(9) }`）。

**处置**：不 block 验收。`backlog` 用例改成默认关闭的探针（`YOLO_ROS2_BACKLOG=1` 才跑），
判据只用 `multi` 用例。理由：真实相机帧率本就不会高于推理速度（QEMU 上一帧 8.3–8.8 s），
「能连发多快」属性能优化，不是 M4 的功能验收项。

**后续**：1D 相机驱动接入后若出现持续高帧率，必须回到这里 —— 先试「发送端限流到 1/推理时延」，
再查 socket 发送缓冲与其它 socket 选项。

**层级判断**：应用侧（发布节奏）暂定，**也可能是内核/驱动侧**。**是否上升为内核需求**：
暂不登记，标「待评估」，与清单 17 一起观察。

---

## 34. ustc crates 镜像返回 429，重建从 2 分钟变半小时（环境）

**现象**：`container-run.sh`（写 ustc 稀疏索引）在 12-02 下午开始收到 `429 Rate limited` 页面，
`Downloaded` 以每 5 分钟约 60 个的速度爬（全量 597 个），一轮下来要半小时；同一命令前几轮只要
2–3 分钟。

**定位**：`curl` 三个镜像 —— ustc **429**（5.02 s）、tuna **200**（0.14 s）、rsproxy **200**（0.22 s）。

**修法**：新增 `container-run-tuna.sh`（同一入口，只把源换成 tuna），并把跟随主机的
`~/.cargo/registry` 挂进容器 `/opt/cargo/registry` 复用已下载的 crate。改后一轮
`cargo build ... done (12.61s)`（改前首轮 342.63 s）。

**注意**：镜像的 `/opt/cargo/bin` 里有 `cargo` / `rustc`，所以**只能挂 `registry` 子目录**；
整目录覆盖会让容器找不到编译器。另一条纪律：**一轮只跑一个容器** —— xtask 判定结束后 guest
不自动退出，残留 QEMU 与新 QEMU 抢 CPU 会让下一轮出现 `drops=1` 这类假失败。

---

## 35. qemu-riscv64 预设未启用 USB，且 QEMU 无虚拟 UVC 模型：相机在 QEMU 上无设备可枚举

**背景**：开工 1D 前先做设备通路勘察，避免把「内核缺驱动」与「环境缺硬件」混为一谈。

**现象**：`scripts/axbuild/src/starry/config/presets/qemu_riscv64.rs` 的 feature 集只含
`ax-runtime/display`、`ax-runtime/rtc`、`ax-driver/serial`、`ax-driver/nvme`、
`ax-driver/virtio-net`、`ax-driver/virtio-gpu`、`ax-driver/virtio-input`、`ax-driver/virtio-socket`，
**不含任何 usb 系 feature**。`drivers/ax-driver/Cargo.toml` 中 `xhci-pci = ["usb", "pci"]` 存在，
即驱动本身可编入，缺的是平台配置。

**定位**：即便开启 `xhci-pci` 并在 `apps/starry/<app>/qemu-riscv64.toml` 的 `args` 里追加
`-device qemu-xhci`，QEMU 也没有 UVC 摄像头模型（其 USB 设备集中在存储、HID、音频、网络、串口等类别）。
枚举真实摄像头的唯一途径是 `usb-host` 直通宿主设备，而本项目执行链为
**Windows 宿主 → WSL2 → Docker 容器 → QEMU**，该链路上 USB 直通不可用。

**处置**：不改平台预设、不开 USB feature。按选题说明第 3 条边界登记为硬件受限制约。

**层级判断**：平台配置 / 宿主环境限制，与 StarryOS 内核能力无关（见第 37 条）。

**是否上升为内核需求**：否。

---

## 36. virt 机器仅生成一路 uart 且被 console 占用；usb-serial 仅支持 CP210x

**现象**：串口类传感器（雷达、IMU 的常见接口）需要第二路串口。实际核查结果：

1. `drivers/ax-driver/src/serial/ns16550.rs` 的探测种类为 FDT、ACPI、legacy COM1；
   riscv64 QEMU 走 FDT，而 `-machine virt` 的设备树只生成 `uart0`；
2. `uart0` 已被 xtask 以 `-serial stdio` 绑定为控制台与 shell 通道
   （`scripts/axbuild/src/execution/build/system_prebuild.rs:176`），不能作为传感器通道；
3. `drivers/usb/usb-serial/` 仅实现 `cp210x.rs` 一种芯片，QEMU 无 CP210x 模拟设备；
4. `virtio-console` / `virtio-serial` 在全仓无支持（检索 `hvc0`、`virtio-serial`、`virtio_console` 零命中），
   `-device virtio-serial-pci` 因此无效。

**定位**：串口通路在 guest 侧唯一，且被控制台占用；USB 转串口需要上游未支持的芯片型号与 QEMU 侧的对应模型。

**处置**：不推进串口路径。若将来接入真板子，`ns16550` 的 FDT 探测可直接使用板载多路 UART，本项不构成内核缺口。

**层级判断**：平台设备模型 / 驱动覆盖范围。

**是否上升为内核需求**：否。

---

## 37. 上游已有 `uvc-v4l2` 真机测例：相机接入属「能力具备、硬件缺失」

**事实基线**：`test-suit/starryos/board/orangepi-5-plus/uvc-v4l2/` 已提供完整测例：

| 文件 | 作用 |
|---|---|
| `c/main.c`（170 行） | 标准 V4L2 采集序列：`QUERYCAP → ENUM_FMT → TRY_FMT → S_FMT → S_PARM → REQBUFS → QUERYBUF → QBUF → STREAMON → DQBUF → STREAMOFF`，并对非法参数逐项断言 `EINVAL` |
| `board-orangepi-5-plus-robot.toml` | 判据 `STARRY_UVC_V4L2_OK frames=5 bytes=[1-9][0-9]*`；失败判据含 `panic`、`segmentation fault`、`STARRY_UVC_V4L2_FAILED` |
| `build-aarch64-unknown-none-softfloat.toml` | 目标板为 aarch64 真机 |

内核侧配套实现见 `drivers/media/uvc/`（`v4l2_impl.rs`、`stream.rs`、`frame.rs`）、
`drivers/usb/uvc-if/`、`os/StarryOS/kernel/src/pseudofs/dev/uvc_camera.rs` 与 `video.rs`（478 行 ioctl 桥接）。

**结论**：相机接入在 StarryOS 上不是待开发项，而是已验收的上游能力；本项目缺少的是
OrangePi 5 Plus 板卡与 UVC 摄像头，以及板级上传链路（`ArgsAppBoard` 已提供 `--board-config`、
`--server`、`--port`、`linux_stage`）。

**层级判断**：上游能力基线。

**是否上升为内核需求**：否。该条同时说明：1D 的相机部分若被要求补验，答案在硬件采购而非代码。

---

## 38. 1D 的处置：按边界登记环境受限，不开发虚拟摄像头驱动

**决定**：不在内核中新增测试用虚拟摄像头驱动，也不改平台预设强行开启 USB 通路；
1D 以「可行性勘察 + 硬件受限登记」形式交付，勘察全文见 `适配记录/1D传感器驱动可行性勘察.md`。

**理由**：

1. 选题说明第 3 条边界明确要求「遇内核能力缺失只记录问题、评估影响、给出最小可行的规避方案，
   不就地展开内核开发」。此处缺失的不在内核能力，而在宿主环境与硬件，处置口径相同。
2. 虚拟摄像头驱动会引入一个只服务于测试的内核组件，其正确性无法用上游测例交叉验证，
   一旦与真实 UVC 路径行为不一致，反而会削弱结论的可信度。
3. 1D 的缺口不影响 M4 的功能结论：`yolo-ros2` 的图像来源与真实相机共享同一个 `ImageFrame`
   消息契约（`uint8[]` 原始 RGB + 宽高），替换取帧处即可对接，detector / monitor 与判据均不变。

**代价**：交付的三件套不包含「真实传感器」维度；未覆盖帧率抖动、丢帧与曝光变化对链路的影响。

**后续**：获得板卡后的四步动作（板级上传 → 替换取帧 → 同口径验收 → 帧率压测）已写入勘察报告第 7 节；
其中「帧率压测」须优先复核第 33 条的连发停滞，而不是先扩大队列深度。

---

## 39. P6 PPM 头解析少消费一个空白字节：像素整体错位一字节

**发现**：2026-12-21 `mai-team-app[bot]` 对 PR #3485 的评审（阻塞项）。`yolo-detect/main.cpp` 与 `yolo-ros2/src/main.cpp` 的 `load_ppm()` 用 `fscanf(f, "%d", &maxv)` 读完 maxval 后，没有按 P6 规范消费其后的单个空白字节，`fread` 从 `\n` 开始读像素 —— 像素缓冲整体左移 1 字节、通道顺序被旋转、末尾 1 字节被截断。

**证据**：`bus.ppm` 头为 `P6\n810 1080\n255\n`，首个像素在偏移 16；错位读法把偏移 15 的 `\n` 当作 R 通道首字节。同一二进制喂「maxval 后不留空白的同一图像」时输出不同：
- 错位输入（旧提交）：`YOLO_STATS raw_det=42 best=0.8352`，`DET cls=5 x1=17.87`
- 正确输入（修复后）：`YOLO_STATS raw_det=45 best=0.8451`，`DET cls=5 x1=27.10 y1=229.62 x2=802.19 y2=739.04`
- 修正后 ncnn 与 ORT 的框基本重合：逐框 IoU 0.9998 / 0.9696 / 0.9993 / 0.9991 / 0.9978，score 差 ≤0.0033（对照表见第 25 条）。

**后果**：提交的 `yolo-ros2/data/expected_det.txt` 与 README 所述「与宿主基线逐字节一致」建立在错位输入上；评审据此判阻塞。

**修复**：两份 `load_ppm()` 在 `fscanf` 后 `fgetc` 消费一个空白字节并检查 `EOF`；重编 `yolo-detect/yolo`（1427368 B）与 `yolo-ros2/node`（5498008 B）；用修正后的二进制重生成 `expected_det.txt`（5 行）；宿主 x86 与 `qemu-riscv64` 逐字节一致；四条链路在 `dev e7d8bd0cf` + 本修复上重跑通过（日志见 `适配记录/日志/dev-e7d8bd0cf-fix-*`）。

**层级判断**：应用层（输入解析，不是内核或工具链问题）。

**是否上升为内核需求**：否。
