# Orange Pi 5 Plus 原生 Starry/Zephyr ivshmem benchmark

该板卡用例通过原生 `ivshmem-pci` 端点运行真实的 Zephyr producer 和
StarryOS consumer。两台客户机都从 AxVisor host initramfs 启动，不会写入
板卡持久 Linux 根文件系统。

运行时只保留一个性能场景：Zephyr producer 通过当前共享 payload descriptor
API 向 StarryOS consumer 发送数据，StarryOS 在 descriptor 回调内完成逐字节
全量比较，随后返回应用层 DATA ACK。该场景固定测量 256 KiB、512 KiB、
1 MiB 和 10 MiB 四档，每档 100 次；不会同时运行另一套生成式发送路径。

producer 必须先输出 `AXIVC Zephyr benchmark producer pass`。最终成功门槛是
StarryOS 输出：

```text
AXVISOR_IVC_BENCH_RESULT=PASS cases=4 testTime=100 bytes=1232076800 chunks=400
```

## 缓存模式

[`prepare-assets.sh`](./prepare-assets.sh) 用 `AXIVC_BENCH_BAR2_CACHE`
选择 ivshmem BAR2 的缓存策略。变量未设置时使用 `write-back`；正式
性能用例只接受 `write-back`，`non-cacheable` 或其他值都会在读取 artifact
或开始构建前直接失败。脚本从同一个已校验变量生成两份 guest 配置，因此
Starry 和 Zephyr peer 的 `bar2_cache` 不会出现不一致。

现有 artifact 启动路径不设置额外变量时即运行 write-back pair：

```sh
AXIVC_BENCH_ARTIFACT_DIR=/path/to/ivc-stage \
  cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

也可以由本地 tgosimages checkout 同源构建 guest 并在一次板卡命令中完成
write-back prepared 验证：

```sh
AXIVC_BENCH_PREPARED=1 \
TGOSIMAGES_DIR=/path/to/tgosimages \
  cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

`prepare-assets.sh` 只接受 `AXIVC_BENCH_PREPARED=1` 和
`AXIVC_BENCH_ITERATIONS=100`，并在调用 builder 时让 Starry 与 Zephyr 继承
这两个应用构建变量。Starry 侧由
[`Makefile`](../../../../apps/starry/ivshmem/Makefile#L15)
把 `AXIVC_BENCH_PREPARED` 和 `AXIVC_BENCH_ITERATIONS` 传给编译，Zephyr 侧由
[`CMakeLists.txt`](../../../../apps/zephyr/ivshmem/samples/benchmark/CMakeLists.txt#L5)
执行相同约束。使用预构建 artifact 时，两端必须由同一个
`AXIVC_BENCH_PREPARED=1` 构建。显式设置为 `0` 只保留历史生成式构建，不能
与正式成功规则或共享 descriptor fixture 混用。

AxVisor 从
[`IvshmemPciOptions`](../../../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L130)
解析该字段。同一 link 的两个 reservation 必须携带相同策略。write-back 下
BAR2 经 host RAM、stage-2、Starry 内核及用户映射和 Zephyr 映射使用
Normal Inner Shareable Write-Back，BAR0/BAR1 仍为 Device 语义。相关客户机
映射分别由 [`axivc_ivshmem.rs`](../../../../os/StarryOS/kernel/src/pseudofs/dev/axivc_ivshmem.rs#L186)
和 [`tgos_ivc_zephyr.c`](../../../../apps/zephyr/ivshmem/src/tgos_ivc_zephyr.c#L106)
维护。

write-back 正式严格匹配 PCI revision 2 和 transport protocol `0x4001`。
原有 non-cacheable 路径继续严格匹配 revision 1 和 `0x4000`。身份映射由
[`bar2_transport()`](../../../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L73)
生成，并由 [`policy_for_profile()`](../../../../drivers/ax-driver/src/pci/ivshmem.rs#L318)
双向校验。Message V1 的帧格式和应用接口不变。策略不通过 guest bootarg、
init 脚本或应用开关传递，因此 Starry 的现有 cmdline 和 Zephyr 启动方式都
无需增加参数。

## 镜像配对

write-back 要求 Starry、Zephyr 及其设备后端来自同一源码状态并打包为配套
artifact，且两者都实现 revision 2 与 `0x4001` 的严格组合。
`AXIVC_BENCH_ARTIFACT_DIR`
中的 `SHA256SUMS` 必须覆盖下面列出的整套输入。不能把一个模式的新 guest
镜像与另一个模式或旧源码构建的镜像混用。使用 `TGOSIMAGES_DIR` 时，
tgosimages checkout 也必须从同一工作区构建这组配套产物。

当前信任边界只覆盖管理员明确配置为 CPU 一致的 AArch64 managed 环境。
所有 peer 的 BAR2 必须位于同一 Inner Shareable coherent domain，host RAM
和 stage-2 映射、guest 内核映射及用户映射都必须使用兼容的 Normal
Inner Shareable Write-Back 属性。共享 RAM 不得经 DMA 引擎或 non-coherent
DMA alias 访问。仓库不会从任意板卡自动发现这些硬件前提，启动校验只能
拒绝非 AArch64 host、错误 profile 和错误 PCI 身份，不能证明管理员选择的
设备、guest 与映射真的保持缓存一致。

该原生 board fixture 使用 `max_peers = 3`、2 个 active peer 和
`common_size = 0`，开启 `message_lanes` 与 payload descriptor。每个 owner
有 2 条 remote lane；为容纳精确 10 MiB payload 和每条 lane 的 12 KiB
控制区，一个 owner output 为 `2 * (10 MiB + 12 KiB) = 0x01406000`。状态页
加 3 个 output 向上取整后，BAR2 为 64 MiB，而不是临时 fixture 验证时的
128 MiB。host PCI aperture 必须完整覆盖这个 64 MiB BAR2；BAR0/BAR1 也占用
同一 aperture，最终窗口可能因对齐而大于 64 MiB。所有映射仍须保持与
write-back 兼容。

`VID:DID = 1af4:1110` 只是兼容 QEMU ivshmem 的 PCI alias，单独匹配它不足以
绑定设备。驱动还必须验证 vendor-specific class、revision 2、AXIV
capability 和 protocol `0x4001`。旧 Linux UIO 路径通过 `resource2_wc`
映射 BAR2，只服务显式 non-cacheable 或旧 revision 1 fixture，不能连接
write-back endpoint。Linux write-back 路径位于
`apps/linux/ivshmem/bar2-wb`，以 out-of-tree module `ivshmem.ko`
提供按 BDF 命名的 `/dev/tgos-ivshmem-<BDF>`；它只支持 arm64 managed
CPU-coherent guest，不执行 DMA。

板卡绿色记录验证的是 Orange Pi 5 Plus RK3588、StarryOS + Zephyr、两个
active peer、`common_size = 0`、共享 RAM 无 DMA alias，以及足以容纳
128 MiB 临时 BAR2 的扩大 aperture。该配置完成 4 个尺寸、每个 100 次、
共 400 次传输和 1232076800 字节的判定；正式 64 MiB BAR2 仍需在目标
板卡重新验收。每次传输先由 `ivc_write_shared()` 发布本地 owner output，再由
`ivc_read_shared()` 读取 peer owner output；接收回调对长度、checksum 和全部
字节做校验，并通过普通应用 DATA ACK 完成端到端闭环。成功仍以上面的
`AXVISOR_IVC_BENCH_RESULT=PASS` 行为准，吞吐由运行日志中的
`AXIVC_IVC_PREPARED_TIMING` 分段记录计算。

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

用例使用 tgosimages `ivc-rk3588.sh` 的产物。可以直接传入已经 staging 的目录：

```sh
AXIVC_BENCH_ARTIFACT_DIR=/path/to/ivc-stage \
  cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

也可以传入包含 builder 的本地 tgosimages checkout：

```sh
TGOSIMAGES_DIR=/path/to/tgosimages \
  cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

artifact 目录必须包含 `SHA256SUMS` 和以下 benchmark 产物：

```text
guest/starry/orangepi-5-plus
guest/zephyr/zephyr-ivc-benchmark.bin
guest/zephyr/zephyr-ivc-benchmark.elf
guest/zephyr/zephyr-ivc-benchmark.dtb
usr/bin/ivc-starry-bench
```

`prepare-assets.sh` 会校验 checksum，从同一份 Zephyr ELF 读取入口点和首个
LOAD 地址，并要求物理地址与虚拟地址一致。它还会从 Zephyr runtime template
删除编译期 `/pci@b000000` 节点，因为 AxVisor 会依据解析后的 runtime device
graph 安装 PCI bridge。修改本用例后必须重新构建以下 fixture 输入：
`guest/zephyr/zephyr-ivc-benchmark.{bin,elf,dtb,map}`、
`usr/bin/ivc-starry-bench`，并重新生成 `artifact-manifest.toml`、
`SHA256SUMS` 和 Starry benchmark initramfs。若现有
`guest/starry/orangepi-5-plus` 不是来自支持 revision 2、`0x4001` 和当前共享
descriptor API 的同一源码状态，也必须同时重建。

宿主构建环境还需要 `clang`、`rust-lld`、`readelf`，以及
device-tree-compiler 提供的 `fdtget` 和 `fdtput`。

VM 配置路径继续使用日常的 workspace 内 `target/axbuild/...` 逻辑路径。
axbuild 在解析 VM 配置时会把该前缀重映射到实际 Cargo target 目录。当前配置
变量只提供 `workspace`、`package` 和 `tmpDir`，没有原生 target 变量，因此
这里不新增等价占位符。

该用例由 `cargo xtask axvisor test board` 发现并使用上述命令运行。
复测 write-back 时必须重新生成或选择同一源码状态的配套 artifact，不能沿用
不支持 revision 2 与 `0x4001` 的旧镜像。接收完整校验、BAR2 搬运和端到端吞吐分别
以 `ivc_read_shared()` 回调内的全量比较、共享 descriptor 写入段和端到端
应用 ACK 累计时间为准。prepared 模式的发送和接收计时分别由
[`main.c`](../../../../apps/zephyr/ivshmem/samples/benchmark/src/main.c#L60)
与
[`ivc_starry_bench.c`](../../../../apps/starry/ivshmem/src/ivc_starry_bench.c#L195)
输出。其批量写不包含 payload 生成，不能当作严格生成路径的含生成吞吐。
