# yolo-ros2 —— 图像话题 → YOLO11n 推理 → 检测结果的跨进程链路

> 适配记录（兼容问题清单 39 条、张量契约）在同一 PR 的 [`../ros2-yolo-notes/`](../ros2-yolo-notes/)（文中 `清单 N` 指其中 `compat-issues.md` 第 N 条）；项目总结、端到端演示与实验日志在交付文档仓，链接见 PR 说明与进度 Issue。

方向一（ROS2）与方向二（AI 推理）的汇合点：`ros2-crossproc` 证明了「多个 rclcpp 进程能在
StarryOS 上互相发现并交换话题」，`yolo-detect` 证明了「ncnn 能在 StarryOS 上跑完一张图的
检测」；这个 app 把两者接成一条链 —— 一张图、三个进程、两次 DDS 跳转，输出与直接跑
`yolo-detect` 的检测行**逐字节相同**。

## 链路与进程划分

```text
source (role=source)                detector (role=detector)          monitor (role=monitor)
  读 P6 PPM 一次                     订阅 "camera"                    订阅 "detections"
  → ImageFrame (2 624 400 B)  ──►   letterbox → NCHW → ncnn          → 打印 RESULT 行
    发布 "camera"                     → NMS → 去 letterbox
                                     打印 DET 行（与 yolo-detect 相同）
                                     发布 DetectionArray ──►
```

三处都是**独立进程**：同一份 5.5 MB 静态二进制（`readelf -d` 无 `NEEDED`）起三次，
靠 `ros2-unicast.sh` 的四行单播配置（`LOCALHOST` + `Interfaces=lo` + 固定
`ParticipantIndex` + `SPDPInterval=5s`）互相发现。进程内 `use_intra_process_comms` 保留，
但角色分离保证每次投递都走真实 DDS。

## 消息接口（自定义包 `yolo_interface`）

| msg | 字段 | 说明 |
|---|---|---|
| `ImageFrame` | `uint32 width, height, frame_id` + `uint8[] data` | 原始交错 RGB，行主序，一帧 2.6 MB |
| `Detection` | `int32 cls` + `float32 score, x1, y1, x2, y2` | 已经是原图像素坐标（去 letterbox 之后） |
| `DetectionArray` | `builtin_interfaces/Time stamp` + `uint32 frame_id, width, height` + `Detection[] detections` | 每帧一条，空集也发（`count=0`），下游能据此算逐帧时延 |

**为什么不用 `sensor_msgs/Image`**：ZigROS 目前只生成自定义包（`rosidl` 生成器吃
`.msg`），把 `sensor_msgs` 的 745 KB 消息体与全套依赖引进来，对「单文件静态」形态是净负担；
`ImageFrame` 的字段语义与 `sensor_msgs/Image` 的 `height/width/data` 一一对应，换成标准包只是
改 `#include` 与两个字段名。这条属于应用侧适配，没有触及内核。

**为什么传原图而不是预处理后的 320 画布**：判据要求「话题路径没有改变答案」，把 letterbox
留在 detector 里，推理段才与 `yolo-detect` 的代码路径完全一致（同一份 `resize_bilinear`、
同一组 `pad_x/pad_y/scale`）。代价是单条消息 2.6 MB —— 见清单 29 的分片实测。

## 构建与重建

源码与二进制同源：`src/main.cpp` + `msg/` + `build.zig` + `build.zig.zon`。有两个不在 tgoskits
仓库内的依赖，路径一律由参数或环境变量给出（源码里没有绝对路径）：

| 依赖 | 获取方式 | 变量 |
|---|---|---|
| ZigROS（rclcpp + CycloneDDS） | `git clone https://github.com/zig-robotics/zigros`，`37a16f2`（release 0.3.0） | `ZIGROS_ROOT`（默认 `~/zigros`） |
| ncnn 静态库（riscv64） | 按 `../yolo-detect/README.md` 的 ncnn 静态库一节构建（zig cc + cmake + ninja） | `NCNN_SRC`（`ncnn-master/src`）、`NCNN_BUILD`（`build-riscv64/src`，含 `libncnn.a` 与 `layer_registry.h`） |

`build.zig` 以普通系统库接入 ncnn（`linkSystemLibrary("ncnn")` + 两条 include path），
并把 `-Dncnn-src` / `-Dncnn-build`（或对应环境变量）读作路径；`build.zig.zon` 用 path 依赖
引用 ZigROS。`build-node.sh` 把本目录暂存到 `$ZIGROS_ROOT/examples/` 下的临时目录（这样
`../../` 才能解析到 ZigROS 根）再编译并 strip：

```bash
cd apps/starry/yolo-ros2
ZIG=/path/to/zig-0.15.1 ./build-node.sh        # → ./node，5.5 MB，readelf -d 无 NEEDED
```

等价的手工命令（在暂存目录内）：
`zig build -Dtarget=riscv64-linux-musl -Doptimize=ReleaseFast -Dncnn-src=$NCNN_SRC -Dncnn-build=$NCNN_BUILD`。
`-Doptimize=ReleaseFast` 与 ROS2 侧同因（关掉 CycloneDDS 的 `q_thread.c` 断言，清单 10）。
`prebuild.sh` 会再以 `readelf -d | grep NEEDED` 拒绝动态链接产物。

> 2026-12-25：P6 PPM 头解析修正（`compat-issues.md` 第 39 条）后重新构建了 `node` 与 `yolo`，
> 并重新生成 `data/expected_det.txt`；`expected_det.txt` 现在是修正后的 5 行（最高 0.8451）。

## 一个只在「多角色单进程」之外才暴露的坑

`EventsExecutor` 只保存 node 的 **interface**，不持有 `shared_ptr`。第一版把
`node` / `publisher` / `timer` 都声明在 `if (role == source) { ... }` 块内，块一结束它们就被析构，
`spin()` 起来后定时器一次也不触发 —— 日志里连一行 `SOURCE_PUB` 都没有，而模型加载、节点构造都
正常打印，看起来像「发现失败」。修法是把三个句柄 `push_back` 到 main 作用域的一个
`std::vector<std::shared_ptr<void>>`（清单 30）。这类问题的判据是「构造函数日志有、回调日志没有」，
不是「连不上」。

## 宿主先跑一遍（比 QEMU 快一个量级）

```bash
bash host-dryrun.sh          # 三进程 qemu-riscv64 全链路，约 90 s
bash host-dryrun.sh 3        # 直接给源帧数
```

脚本默认从 `~/zigros/examples/yolo_node/zig-out/bin/yolo_node` 取二进制、`~/yolo-build/data` 取模型，
单播配置复用 `../ros2-crossproc/ros2-unicast.sh`；可用 `YOLO_NODE_BIN` / `YOLO_DATA_SRC` / `ROS2_UC_LIB` 覆盖。
九成的代码级问题（含下文那个 `EventsExecutor` 生命周期坑）在这里就能暴露，不必等一轮容器构建 + QEMU 启动。

## 判据

`validate-yolo-ros2.sh`（POSIX sh + grep + cmp，rootfs 是 busybox）：

| 检查 | 期望 |
|---|---|
| `SOURCE_PUB` | ≥ 1（图像真的发出去了） |
| `DETECTOR_RX` | ≥ 1（跨进程收到 2.6 MB 消息） |
| `DET` 行数 / `DET cls=5` | 5 / 1 |
| `DET` 行 vs `expected_det.txt` | `cmp` 完全一致 |
| `RESULT_FRAME` / `RESULT` | ≥ 1 / 5（检测结果确实到了下游） |

`expected_det.txt` 是 `yolo-detect` 的宿主基线，x86_64、宿主 `qemu-riscv64`、StarryOS QEMU
三处产出同样五行，所以这条 `cmp` 同时覆盖「推理没变」与「序列化没损」。

进程起法与容错：detector 先起、monitor 次起、source 最后起，等待**全部按日志事件**
（`DETECTOR_READY` / `MONITOR_READY` / `SOURCE_READY`，脚本用 `wait_log` 轮询）而不是固定 sleep ——
同一份二进制有一次模型加载花了 108.8 s（正常 3.4 s），固定错峰会让 source 在订阅建立前就发帧，
现象是全零而不是报错（清单 31）。source 默认发 3 帧，前两帧吸收发现窗口；detector / monitor 各处理
1 帧即退出，判据仍只看那 5 行 `DET`。

## 实测

| 阶段 | 平台 | 结果 |
|---|---|---|
| 三进程全链路（宿主对照） | 宿主 `qemu-riscv64` | `pub=1 rx=1 det=5 result_frames=1 result_dets=5`，`det_matches_baseline=yes` |
| 第 1 轮 | StarryOS QEMU（`-cpu rv64`，1024 MB） | `detector_rx=1 det=5 result=5`，`det_matches_baseline=yes`，`done (59.87s)`、`EXIT=0` |
| 第 2 轮（同一二进制、同一镜像） | 同上，整机慢约 36 倍 | **失败**：`detector_rx=0`，模型加载 108.8 s。根因是脚本的固定 sleep 假设，不是链路缺陷（清单 31） |
| 第 3 轮（改成事件驱动等待 + 3 帧容错） | 同上 | `source_pub=3 rx=1 det=5 result=5`，`det_matches_baseline=yes`，`done (79.32s)`、`EXIT=0` |

StarryOS 一轮的三段时延（`YOLO_TIMING` 来自 detector 进程）：

| 项 | 值 |
|---|---:|
| source 侧发布 2 624 400 B（CDR 序列化 + 分片） | **255.6 ms** |
| detector 侧模型加载（含 ruapu 探测与权重读取） | 3 409 ms |
| 预处理（letterbox + resize + NCHW） | 36.6 ms |
| 推理（单线程标量，无 RVV） | **5 743 ms** |
| 后处理（解码 + NMS + 去 letterbox 打印） | 13.5 ms |

推理 5.74 s 与 `yolo-detect` 直接跑同图的 5.66 s 同量级（清单 25 已说明 QEMU 时延只能当量级看），
**说明话题与序列化没有把推理段拖慢**；第 3 轮同链路 `infer=17.07 s`、`pre=233.9 ms`，整机慢约 3 倍，
进一步印证时延只作量级参考。日志里启动阶段会刷几十条 `user exception ... kind=IllegalInstruction`，
是 ncnn 的 ruapu CPU 探测（清单 24），不是缺陷，也不影响判据。

日志：交付文档仓 `适配记录/日志/yolo-ros2-riscv64-20261202-run1.log` / `…-run2-slow-failed.log` / `…-run3.log`（链接见 PR 说明）。
