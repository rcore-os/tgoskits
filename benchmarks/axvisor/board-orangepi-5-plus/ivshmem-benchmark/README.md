# Orange Pi 5 Plus 原生 Starry/Zephyr ivshmem benchmark

该板卡用例通过原生 `ivshmem-pci` 端点运行真实的 Zephyr producer 和
StarryOS consumer。板卡宿主从 `/dev/mmcblk0p2` 的 ext4 根文件系统启动，
两台客户机从 `/guest/ivshmem/benchmark` 读取配套内核、initramfs 和 Zephyr DTB。

运行时只保留一个性能场景：Zephyr producer 通过当前共享 payload descriptor
API 向 StarryOS consumer 发送数据，StarryOS 在 descriptor 回调内完成逐字节
全量比较，随后返回应用层 DATA ACK。该场景固定测量 256 KiB、512 KiB、
1 MiB 和 10 MiB 四档，每档 100 次；不会同时运行另一套生成式发送路径。

板卡运行器先进入 VM 1 核对 StarryOS 的完整传输计数和 `/init` 报告的正常退出状态，
再进入 VM 2 等待 `IVSHMEM Zephyr benchmark producer pass`。VM 1 的计数行如下。

```text
AXVISOR_IVSHMEM_BENCH_RESULT=PASS cases=4 testTime=100 bytes=1232076800 chunks=400
```

## 缓存模式

checked-in 的 [`guest-starry.toml`](./guest-starry.toml) 和
[`guest-zephyr.toml`](./guest-zephyr.toml) 省略 `message_lanes` 与
`bar2_cache`，使用默认的 message-lane Write-Back profile。canonical 板卡
用例不再通过环境变量或本地 shell 准备脚本选择缓存策略，也不在 TGOSKits
执行机上运行 tgosimages 构建流程。

Starry 与 Zephyr 必须由同一次 tgosimages 构建产生。Starry 侧由
[`Makefile`](../../../../apps/starry/ivshmem/Makefile#L15)
把 `IVSHMEM_BENCH_PREPARED` 和 `IVSHMEM_BENCH_ITERATIONS` 传给编译，Zephyr 侧由
[`CMakeLists.txt`](../../../../apps/zephyr/ivshmem/samples/benchmark/CMakeLists.txt#L5)
执行相同约束。正式镜像使用 `IVSHMEM_BENCH_PREPARED=1` 和
100 次迭代构建；显式设置为 `0` 只保留历史生成式构建，不能与正式成功规则
或共享 descriptor fixture 混用。

AxVisor 从
[`IvshmemPciOptions`](../../../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L138)
解析可选字段；省略时启用 message lanes 并选择 Write-Back。同一 link 的两个
reservation 必须解析出相同策略。write-back 下 BAR2 经 host RAM、stage-2、
Starry 内核及用户映射和 Zephyr 映射使用 Normal Inner Shareable Write-Back，
BAR0/BAR1 仍为 Device 语义。相关客户机映射分别由
[`ivshmem_session.rs`](../../../../os/StarryOS/kernel/src/pseudofs/dev/ivshmem_session.rs)
和 [`tgos_ivshmem_zephyr.c`](../../../../apps/zephyr/ivshmem/src/tgos_ivshmem_zephyr.c#L106)
维护。

设备统一暴露 PCI revision 3 与 `AXIV` capability version 2，缓存策略仅由
capability 内的 transport protocol 选择：write-back 严格匹配 `0x4001`，
non-cacheable 严格匹配 `0x4000`（宿主 Stage-2 同步下发 `UNCACHED`）。身份映射由
[`transport_protocol()`](../../../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L66)
生成，并由 [`admit_profile()`](../../../../drivers/ax-driver/src/pci/ivshmem.rs#L414)
双向校验。通道使用零空洞双页布局（版本 2：31 个槽位共 8,192 字节，载荷偏移 8 KiB），
上层应用接口不变。策略不通过 guest bootarg、
init 脚本或应用开关传递，因此 Starry 的现有 cmdline 和 Zephyr 启动方式都
无需增加参数。

## 镜像配对

write-back 要求 Starry、Zephyr 及其设备后端来自同一源码状态并打包为配套
artifact，且两者都实现 PCI revision 3、`AXIV` capability version 2 与 `0x4001` 的严格组合。
tgosimages 镜像归档必须覆盖下面列出的整套输入，并保留其构建清单与校验和。
不能把一个模式的新 guest 镜像与另一个模式或旧源码构建的镜像混用。

当前信任边界只覆盖管理员明确配置为 CPU 一致的 AArch64 managed 环境。
所有 peer 的 BAR2 必须位于同一 Inner Shareable coherent domain，host RAM
和 stage-2 映射、guest 内核映射及用户映射都必须使用兼容的 Normal
Inner Shareable Write-Back 属性。共享 RAM 不得经 DMA 引擎或 non-coherent
DMA alias 访问。仓库不会从任意板卡自动发现这些硬件前提，启动校验只能
拒绝非 AArch64 host、错误 profile 和错误 PCI 身份，不能证明管理员选择的
设备、guest 与映射真的保持缓存一致。

该原生 board fixture 使用 `max_peers = 3`、2 个 active peer，并省略
`common_size`（默认 0），默认启用 `message_lanes` 与 payload descriptor。每个
owner 有 2 条 remote lane；配置保持一个 owner output 为 `2 * (10 MiB + 12 KiB) = 0x01406000`，
在当前 8 KiB 零空洞控制区之后每条 lane 可提供 `10 MiB + 4 KiB` 共享载荷窗口，足以容纳精确 10 MiB payload。状态页
加 3 个 output 向上取整后，BAR2 为 64 MiB。BAR0 和 BAR1 也占用同一 PCI 窗口，
因此 AxVisor 为该配置分配从 `0x1000_0000` 起的 128 MiB 窗口。Zephyr 的
benchmark overlay 使用同一基址和大小。所有映射仍须保持与 write-back 兼容。

`VID:DID = 1af4:1110` 只是兼容 QEMU ivshmem 的 PCI alias，单独匹配它不足以
绑定设备。驱动还必须验证 vendor-specific class、revision 3、AXIV
capability version 2 和 protocol `0x4001`。Linux UIO/polling 路径通过 `resource2_wc`
映射 BAR2，只服务显式 non-cacheable（protocol `0x4000`），不能连接
write-back endpoint。Linux write-back 路径位于
`apps/linux/ivshmem/bar2-wb`，以 out-of-tree module `ivshmem.ko`
提供按 BDF 命名的 `/dev/tgos-ivshmem-<BDF>`；它只支持 arm64 managed
CPU-coherent guest，不执行 DMA。

板卡绿色记录验证的是 Orange Pi 5 Plus RK3588、StarryOS + Zephyr、两个
active peer、`common_size = 0`、共享 RAM 无 DMA alias，以及足以容纳
128 MiB 临时 BAR2 的扩大 aperture。该配置完成 4 个尺寸、每个 100 次、
共 400 次传输和 1232076800 字节的判定；正式 64 MiB BAR2 仍需在目标
板卡重新验收。每次传输先由 `ivshmem_write_shared()` 发布本地 owner output，再由
`ivshmem_read_shared()` 读取 peer owner output；接收回调对长度、checksum 和全部
字节做校验，并通过普通应用 DATA ACK 完成端到端闭环。成功仍以上面的
`AXVISOR_IVSHMEM_BENCH_RESULT=PASS` 行为准，吞吐由运行日志中的
`IVSHMEM_PREPARED_TIMING` 分段记录计算。

迁移或回退按整个 link 执行：所有 peer 必须一起切换缓存策略、重新生成或
选择同批 guest artifact，并从同一次 link teardown/startup 生效。不得让
同一 link 的部分 peer 继续使用旧映射，也不得在运行中的同一 backing 上把
write-back 降级为 non-cacheable。write-back 失败必须停止启动并保留错误；
正式用例不会自动降级到 NC。

## 缓存实测

`board-wb.log` 和 `prepared-current-aperture.log` 记录同一块
`OrangePi-5-Plus-1` 上的 prepared 临时 fixture 对比。两次运行均配置 3 个
slot、2 个 active peer，并使用足以容纳当时 128 MiB BAR2 的扩大测试
aperture；四个尺寸各运行 100 轮，共 400 次完整校验通过。正式用例现已
把同一场景收紧到 64 MiB BAR2。下表只取 10 MiB 档，单位为 MiB/s。

| 缓存策略 | 记录 | 批量写 | 读+完整校验 | 写至应用 ACK |
| --- | --- | ---: | ---: | ---: |
| WB，第二次完整板卡运行 | `board-wb.log` | 3754.31 | 2241.68 | 1262.29 |
| NC，此前同路径 | `prepared-current-aperture.log` | 3635.24 | 112.72 | 108.22 |

这两组记录属于 128 MiB 临时 aperture 上的历史证据，不是对正式
64 MiB fixture 的验证，也不能据此宣称 100 个 active peer 或已发布镜像。
两组结果来自不同运行，只作为当前缓存迁移的性能证据。

## 输入

镜像由 tgosimages 从指定的 TGOSKits Git ref 构建，随 `orangepi.tar.xz` 交付。
归档的 `ivshmem-rk3588/` 子树保存 StarryOS 和 Zephyr 的同批产物、构建清单和
`SHA256SUMS`。构建器从该 ref 读取 Starry benchmark 用户态、Zephyr module/sample
和 `guest-init.c` 源码。[镜像构建脚本](https://github.com/rcore-os/tgosimages/blob/main/scripts/apps/ivshmem-board-artifacts.sh)

解包平台归档后，在 `ivshmem-rk3588/` 下运行 `sha256sum -c SHA256SUMS`。将其中的
`guest/ivshmem/benchmark` 复制到板卡原生 Linux 的根文件系统：

```sh
mkdir -p /guest/ivshmem
cp -a <archive-root>/ivshmem-rk3588/guest/ivshmem/benchmark /guest/ivshmem/
```

复制后必须存在：

```text
/guest/ivshmem/benchmark/
├── starry/
│   ├── orangepi-5-plus
│   └── initramfs.cpio.gz
└── zephyr/
    ├── zephyr.bin
    └── zephyr.dtb
```

Starry 配置使用已验证的 `0x4008_0000` entry/load，并将 initramfs 装载到
`0x5000_0000`。Zephyr `.bin` 是 bootable ARM64 Image header：首条指令为
32-bit branch，`0x38` 处为 `ARMd` magic；在 `CONFIG_ARM_MMU` 默认配置下，
entry 和 kernel load 都是 `0x4000_0000`，runtime DTB GPA 固定为
`0x4700_0000`。

StarryOS initramfs 将 benchmark 可执行文件安装为
`/usr/bin/ivshmem-starry-bench`。`guest-init.c` 启动该路径，并在 bench
成功退出后输出 `IVSHMEM_STARRY_INIT BENCHMARK_EXIT=0 stable=idle`，供板卡
fixture 判断控制台可以安全切回 AxVisor。

归档中的 `zephyr.dtb` 必须已经是 runtime template：不得包含 AxVisor 自行
安装的 `/pci@b000000` bridge，也不得保留指向该节点的 `zephyr,pcie-controller`
chosen 属性。修改本用例后必须在 tgosimages 构建机重新生成整套 benchmark
归档；TGOSKits 机器只负责运行板卡入口，不安装 `clang`、`rust-lld`、
`fdtget`、`fdtput` 或 tgosimages 工具链。

板卡宿主构建直接使用
[`guest-starry.toml`](./guest-starry.toml) 和
[`guest-zephyr.toml`](./guest-zephyr.toml)。两份配置只引用固定
`/guest/ivshmem/benchmark` 路径，因此板卡 commandline 必须挂载
`/dev/mmcblk0p2` 的 ext4 根文件系统后，才允许启动客户机。

完成复制后，从 TGOSKits 仓库根目录运行：

```sh
cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

该用例由 `cargo xtask axvisor test board` 发现并使用上述命令运行；TGOSKits
执行机不运行 tgosimages builder，也不执行 shell host preparation。
复测 write-back 时必须重新生成同一源码状态的配套归档，不能沿用
旧版 revision 1/2 镜像。接收完整校验、BAR2 搬运和端到端吞吐分别
以 `ivshmem_read_shared()` 回调内的全量比较、共享 descriptor 写入段和端到端
应用 ACK 累计时间为准。prepared 模式的发送和接收计时分别由
[`main.c`](../../../../apps/zephyr/ivshmem/samples/benchmark/src/main.c#L60)
与
[`ivshmem_starry_bench.c`](../../../../apps/starry/ivshmem/src/ivshmem_starry_bench.c#L195)
输出。其批量写不包含 payload 生成，不能当作严格生成路径的含生成吞吐。
