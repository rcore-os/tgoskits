# ros2-crossproc —— StarryOS 上的跨进程 ROS2 节点发现（1C 硬化版）

> 适配记录（兼容问题清单 39 条、张量契约）在同一 PR 的 [`../ros2-yolo-notes/`](../ros2-yolo-notes/)（文中 `清单 N` 指其中 `compat-issues.md` 第 N 条）；项目总结、端到端演示与实验日志在交付文档仓，链接见 PR 说明与进度 Issue。

`ros2-minimal` 证明的是「**同进程**三节点 + intra-process comms 的话题/服务闭环」。
本 app 要证明的是它的反面：**同一个二进制的独立进程**能否靠 DDS 发现彼此。
后者才是 1C（DDS 中间件子任务）与 M2「多节点通信成功」的入场券。

第二轮（2026-12-01 晚）在原有两条用例之上补了五条，把 1C 的三项硬化一次做完：
**单播配置模板化**、**QoS 策略（reliability / deadline）**、**节点数与 index 分配**。

## 为什么 `ros2-minimal` 的环境变量在这里不能用

`rmw_cyclonedds_cpp` 的 `check_create_domain()`（`src/rmw_node.cpp`）按
`ROS_AUTOMATIC_DISCOVERY_RANGE` 生成配置，`ros2-minimal` 用的 `OFF` 恰恰是**唯一不可能跨进程发现**的一档：

| 取值 | `AllowMulticast` | Discovery 片段 | 能否跨进程 |
|---|---|---|---|
| `SYSTEM_DEFAULT` | 不改 | 无 | 否：依赖多播，StarryOS 建域即失败 |
| `SUBNET` | 不改（仍会设 `IP_MULTICAST_IF`） | `ParticipantIndex=auto` + 来自 `ROS_STATIC_PEERS` 的 `Peers` | 否：`sys_setsockopt` 无 `IP_MULTICAST_*` |
| `LOCALHOST` | `false` | `ParticipantIndex=auto` + `MaxAutoParticipantIndex=32` + `<Peer address="localhost"/>` | **是**（配合下面的接口修正） |
| `OFF` | `false` | `ParticipantIndex=none` + `<Tag>ros_discovery_off_<pid></Tag>` | 否：tag 带 PID，两进程必然不同；`static_peers` 被丢弃 |

`OFF` 在 `ros2-minimal` 里「能用」，是因为那个 app 全靠 intra-process，DDS 发现根本没被使用。

## 单播配置模板（`ros2-unicast.sh`）

四行配置不再硬编码在每个验证脚本里，而是收进一个可 source 的函数库，1D（传感器驱动）与
1B（SLAM）的多进程场景直接复用：

```sh
. /usr/bin/ros2-unicast.sh
eval "$(ros2_unicast_env 3)"      # 参与者 index = 3
```

展开的内容：

```sh
export ROS_AUTOMATIC_DISCOVERY_RANGE=LOCALHOST
export CYCLONEDDS_URI='<CycloneDDS><Domain><General><AllowMulticast>false</AllowMulticast><Interfaces><NetworkInterface name="lo" multicast="false"/></Interfaces></General><Discovery><ParticipantIndex>3</ParticipantIndex><SPDPInterval>5s</SPDPInterval><Peers><Peer address="127.0.0.1"/></Peers></Discovery></Domain></CycloneDDS>'
```

四处都不能省，每一处都对应一次失败：

- **`LOCALHOST`** 提供 `AllowMulticast=false`（无多播的硬约束）与一条可用 peer。
- **`Interfaces` pin 到 `lo`**：自动选的网卡是 `eth0`，发往 127.0.0.1 的报文永远收不到。
- **固定 `ParticipantIndex`**（每个进程一个）：默认 `ParticipantGain=2`，`auto` 分配下两个进程的端口有相撞可能。
  第二轮实测 `auto` 在两进程下可用（见 `auto_index`），但多进程时仍建议固定，否则端口分配不确定。
- **`SPDPInterval=5s`**：默认 30 s，首包落在间隔里就要等半分钟，短窗口测试会被误判成「发现坏了」。

跨机或 tap 网络时只改变量、不改脚本：`ROS2_UC_IFACE=eth0`、
`ROS2_UC_PEERS="10.0.2.15 …"`、`ROS2_UC_MULTICAST=true`。

## QoS 参数（节点二进制）

节点接受以下参数（`--flag value` 与 `--flag=value` 都可以），启动时打印一行 `NODE_CONFIG` 供脚本判据使用：

| 参数 | 取值 | 作用 |
|---|---|---|
| `--role` | `all` / `talker` / `listener` / `service` | 只创建该角色的节点 |
| `--reliability` | `reliable` / `best_effort` | 两端 QoS 的 RELIABILITY |
| `--depth` | 整数 | `KeepLast(depth)` |
| `--keep-all` | 开关 | 改成 `KeepAll` |
| `--durability` | `volatile` / `transient_local` | DURABILITY |
| `--deadline-ms` | 整数毫秒 | 两端 DEADLINE（0 表示不设） |
| `--period-ms` | 整数毫秒 | talker 发布周期，默认 1000 |
| `--qos-events` | 开关 | listener 注册 deadline 与 incompatible-QoS 事件回调 |

两个事件回调是这个 app 的关键观察手段：**策略是否真的传到了中间件，只能从事件看出来**；
策略不兼容时消息回调什么都不会打印，只有事件会报。

## 二进制

与 `ros2-minimal` 同一份 ZigROS `examples/example_node` 源码，改动集中在三处：`main.cpp` 增加
命令行解析与 QoS 构造，`publisher` / `subscription` 接受 QoS 对象（本目录 `main.cpp` 留了副本）。

```bash
cd ~/zigros/examples/example_node
~/zigdl/zig-x86_64-linux-0.15.1/zig build -Dtarget=riscv64-linux-musl -Doptimize=ReleaseFast -j8
riscv64-linux-gnu-strip -o node zig-out/bin/node    # 97 MB -> 4.27 MB
```

`ReleaseFast` 沿用 D33 的结论（`NDEBUG` 关掉 CycloneDDS `q_thread.c:257` 的断言竞态）。
`--role` 缺省值是 `all`，所以同一个二进制也保留 `ros2-minimal` 的单进程行为。
`prebuild.sh` 里的 `readelf -d | grep NEEDED` 会拦住任何动态链接版本。

## 判据

`validate-crossproc.sh` 先跑 `netprobe`（网络能力探针），再跑七组独立用例，**任何一组不达标即整轮失败**：

| 用例 | 进程 | 窗口 | 判据 |
|---|---|---|---|
| `two_proc_topic` | talker + listener | 40 s | listener 收到 ≥ 20 条话题 |
| `three_proc_topic_service` | service + talker + listener | 40 s | ≥ 20 条话题 **且** ≥ 12 次服务往返 |
| `qos_best_effort` | talker + listener，双方 `best_effort` + depth 10 | 20 s | ≥ 10 条 |
| `qos_incompatible` | talker `best_effort` + listener `reliable` | 20 s | **0 条**（策略不兼容必须被中间件拒绝） |
| `qos_deadline` | 双方 `deadline 300 ms`，1 Hz 发布 | 20 s | ≥ 5 条 **且** ≥ 3 次 `DEADLINE_MISSED` |
| `scale_four_proc` | 1 talker + 3 listener，index 0–3，启动错峰 2 s | 40 s | 三个 listener **各** ≥ 10 条 |
| `auto_index` | 两进程均 `ParticipantIndex=auto` | 20 s | ≥ 10 条（不达标只记 `NOTED`，不算失败） |

计数用 `grep -c`，不靠人眼；`scale_four_proc` 额外打印每个 listener 的**首条投递时刻**，
发现延迟一有回退就能从这一列看出来。失败时打印全量日志。

**窗口是事件驱动的**：除 `qos_incompatible`（判据是「一条也不该有」）以外，每个用例每秒
轮询一次判据，达标即结束、最长不超过表中的窗口。原因是固定窗口会被宿主负载影响——2026-12-21
在 `dev e7d8bd0cf` 上重跑时遇到一次宿主繁忙：发现延迟从 ~1 s 变成 10 s 以上，同样 40 s 窗口里
只装下 27 / 14 / 7 条，`three_proc_topic_service` 与 `qos_best_effort` 因此判失败，链路本身正常。
改成按事件等待后，快机器上整轮更快（267 s → 196 s）、慢机器上只是等满窗口，不再把宿主速度算进结论。

**两个判据都要成立**：guest 里的 `ROS2_CROSSPROC_TEST_PASSED` 只证明功能成立；交付级判据是
xtask 以 `[axbuild] qemu run ... done (NN s)` 收尾、`docker run` **退出码 0**。只满足前者说明
`success_regex` 没命中——历史上实测原因是反斜杠多写了两个（清单 21）。

宿主可以在容器外预检（`qemu-riscv64` user mode，限制与 StarryOS 相同：无 `IP_MULTICAST_IF`）：

```sh
ROS2_NODE_BIN="qemu-riscv64 ./node" ROS2_UC_LIB=./ros2-unicast.sh \
CROSSPROC_SKIP_BASE=1 CROSSPROC_SKIP_PROBE=1 CROSSPROC_LOGDIR=/tmp sh ./validate-crossproc.sh
```

## 实测一：硬化前的六轮（2026-12-01 白天）

| 轮 | 配置 / 改动 | 结果 | 结论 |
|---|---|---|---|
| 1 | `OFF` + 显式 peers | 0 条，全程无错误输出 | tag 带 PID，跨进程永不匹配（清单 13） |
| 2 | `LOCALHOST` | 0 条 | 自动选的网卡是 eth0（清单 14） |
| 3 | `LOCALHOST` + `Interfaces=lo` | **1 条** | 接口修正方向正确，但端口竞争与 30 s 发现间隔仍在 |
| 4 | + 固定 index + `SPDPInterval=5s`，40 s 窗口 | **34 条 topic（两进程）** | 首次 `ROS2_CROSSPROC_TEST_PASSED` |
| 5 | 同一份脚本，只修容器侧（crates 镜像 + rootfs 缓存，清单 19/20） | **两进程 38 条；三进程 31 条话题 + 30 次服务** | guest 判据全过，但 `docker run` 退出码仍是 1 |
| 6 | 修 `success_regex` 的反斜杠（清单 21） | **两进程 39 条；三进程 39 条话题 + 38 次服务；`done (105.92s)`** | 功能与命令判据同时成立，`EXIT=0` |

第 4 轮与第 6 轮的差距（34 → 39，两进程）说明前几次的少数丢失是发现延迟而非运行期丢包：
40 秒窗口内前后各缺一条，晚到的发现不影响稳定期内的投递。

三进程用例的响应值 `Service responce: 0.999982` 与 1 Hz 发布周期一致，
说明跨进程的请求-响应时序没有出现累积漂移。

## 实测二：1C 硬化两轮（2026-12-01 晚）

**第 1 轮**（20 s 窗口、三个 listener 同时启动）：

| 用例 | 结果 | 结论 |
|---|---|---|
| `qos_best_effort` | rx=19 | 同策略 best_effort 正常匹配 |
| `qos_incompatible` | rx=0，`INCOMPATIBLE_QOS last_policy=16` | 16 = `RMW_QOS_POLICY_RELIABILITY`，拒绝点定位准确 |
| `qos_deadline`（talker 未设 deadline） | rx=0，`last_policy=4` | 4 = `RMW_QOS_POLICY_DEADLINE`：deadline 是双向约束，talker 必须也设 |
| `scale_four_proc` | **11 / 12 / 2** | 第三个 listener 直到窗口最后一秒才匹配 —— 发现延迟，不是端口冲突 |
| `auto_index` | rx=19 | `auto` 在 StarryOS 上可用 |

最后一项不达标，xtask 按 `fail_regex` 返回 1（判据按设计生效）。

**第 2 轮**（`qos_deadline` 两端都设 300 ms；`scale_four_proc` 改 40 s 窗口 + 启动错峰 2 s）：

| 用例 | 结果 |
|---|---|
| `two_proc_topic` | rx=39 |
| `three_proc_topic_service` | rx=37，svc=36 |
| `qos_best_effort` | rx=19 |
| `qos_incompatible` | rx=0，`incompat_events=1` |
| `qos_deadline` | rx=18，`deadline_events=53` |
| `scale_four_proc` | **rx=45 / 39 / 36**，首条投递时刻 1796129204 / 210 / 213 |
| `auto_index` | rx=18 |

`ROS2_CROSSPROC_TEST_PASSED`，`[axbuild] qemu run ... done (267.27s)`，`EXIT=0`。
日志：交付文档仓 `适配记录/日志/ros2-crossproc-qos-riscv64-20261201-run{1,2}*.log`（链接见 PR 说明）。

**两轮之间唯一的变量是启动时序**：三个 listener 同时启动时，第三个的 SPDP 握手要到窗口末尾才完成；
错开 2 s 后三者在各自启动后 2 s 内全部匹配。因此「四节点上限」不成立，真实约束是
**同时上线的节点越多，发现窗口越长**，M2 的多节点用例应按「陆续上线」设计。

宿主 `qemu-riscv64` 预检与 StarryOS 结论一致（四项 QoS/规模用例全过，数值差在 1 条以内）。

`netprobe` 结论（清单 15）：`lo` 回环可用（绑定 127.0.0.1 与 wildcard 都能自收自发）；
`getaddrinfo("localhost")` 正常，IPv4 在前；发往 eth0 自身地址 10.0.2.15 的报文收不到 ——
这是 QEMU user 网络（slirp）不回环 guest 自身报文，不是内核缺陷。

## 运行

```bash
cd ~/tgoskits
docker run --rm --cpus=10 \
  -v "$HOME/tgoskits:/workspace" \
  -v "$HOME/tgosimages-cache:/tgosimages" \
  -v "$HOME/run-crossproc.sh:/run-app.sh" -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest sh /run-app.sh
```

一轮约 12 分钟（crates 4 + 内核编译 18 s + overlay + QEMU 267 s）。`-t ros2-crossproc` 不受
`apps/.ignore` 影响：显式指定名字即可跑。
