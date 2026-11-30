# AArch64 AxVisor 四客户机 IVC 成对消息用例

本用例在一次 AxVisor 宿主启动中运行四个异构客户机，验证每个客户机都能通过同一
ivshmem link 向另外三个 peer 发布 DATA、接收 DATA、返回 ACK 并收到 ACK。用例不在
客户机之间建立中心转发节点，也不把 ArceOS、StarryOS、Zephyr 或 Linux 互相当作启动
依赖；四端必须在同一轮 QEMU 运行内完成消息交换。

## 1. 用例组成

客户机分别覆盖 Rust unikernel、Zephyr、StarryOS 和 Linux 用户态。ArceOS 使用仓库内
已有的四 peer mesh 实现，其余三个客户机编译 `client/pairwise.c`，只使用公共
`ivc.h` 的 peer 列举、打开、发送、接收和关闭接口。

### 1.1 客户机拓扑

四个客户机共享同一个 `link_id = 9`，并通过固定 `peer_id` 确定测试角色。每个客户机
都有三个远端 lane，因此各端预期接收三条 DATA 和三条 ACK。

| VM | Peer | 客户机 | 源码与适配 |
| --- | ---: | --- | --- |
| 1 | 0 | ArceOS | `arceos-ivc-publisher`，启动参数 `axvisor.ivc_case=arceos-ivshmem-mix` |
| 2 | 1 | Zephyr | `client/pairwise.c` 与 `apps/zephyr/ivshmem` 模块 |
| 3 | 2 | StarryOS | `client/pairwise.c` 与 `starry_axivc.c` |
| 4 | 3 | Linux | `client/pairwise.c`、`liblinux_ivc.a` 与 `ivshmem.ko` |

四个 `ivshmem-pci` 设备都设置 `max_peers = 4`、`common_size = 0`、
`message_lanes = true` 和 `bar2_cache = "write-back"`。每个 owner output 为
`0x18000`，按三个远端 lane 划分后，每个 lane 为 `0x8000` 字节。

### 1.2 成功判定

测试不依赖启动日志级别。主机逐个接入客户机 console，并要求各端输出包含完整 peer
编号和交换计数的 PASS 行。

```text
IVSHMEM_PAIRWISE_PASS peer=N peers=4 rx=3 ack=3
IVSHMEM_PAIRWISE_READY peer=N
```

README 中的 `N` 在实际检查里分别展开为 0、1、2 和 3。PASS 之后的一次性 READY 行只
用于让主机安全退出 VM 1 至 VM 3 的 console，不参与协议判定，也不会在空闲循环中重复
输出。任一客户机输出 `IVSHMEM_PAIRWISE_FAIL` 时，QEMU 全局失败规则立即终止用例。

## 2. 资产准备

`guest-builds.toml` 的 `host_prepare` 在 AxVisor 宿主构建前调用
`prepare-assets.sh`。脚本从当前 checkout 构建 StarryOS、Zephyr、Linux 用户态、
`liblinux_ivc.a` 和匹配 KDIR 的 `ivshmem.ko`，然后生成两个客户机 initramfs 和
三个动态客户机配置。ArceOS 客户机继续由 `arceos_build_configs` 单独构建。

### 2.1 操作输入

所有外部资产都由宿主显式提供。脚本不下载内核或工具链，也不在提交文件中保存开发机
绝对路径。输入缺失、格式不符或 Linux release 不匹配时，脚本在 QEMU 启动前失败并
输出具体路径。

| 变量 | 用途 |
| --- | --- |
| `AXBUILD_TARGET_DIR` | 任务工具提供的构建产物根目录 |
| `AXVISOR_IVC_LINUX_KDIR` | 已配置的 arm64 Linux 构建树，需包含 `.config`、`Module.symvers` 和 `include/config/kernel.release` |
| `AXVISOR_IVC_LINUX_IMAGE` | 与 KDIR 对应的 arm64 `Image` |
| `AXVISOR_IVC_LINUX_RELEASE` | 预期 kernel release；必须与 KDIR 中的 release 完全一致 |
| `AXVISOR_IVC_LINUX_CROSS_COMPILE` | Linux 外部模块编译器前缀 |
| `AXVISOR_IVC_BUSYBOX` | Linux initramfs 使用的 AArch64 BusyBox |
| `AXVISOR_IVC_MUSL_LOADER` | 可选 musl loader；仅 BusyBox 动态链接时必需 |
| `AXVISOR_IVC_MUSL_CC` | AArch64 musl C 编译器 |
| `AXVISOR_IVC_MUSL_AR` | AArch64 musl 归档工具 |
| `ZEPHYR_BASE` | 已准备的 Zephyr 源码树 |
| `AXVISOR_IVC_ZEPHYR_CROSS_COMPILE` | 已校验的 Zephyr 交叉编译器前缀 |

Linux KDIR 必须启用 `CONFIG_ARM64`、`CONFIG_MODULES`、`CONFIG_PCI`、
`CONFIG_PCI_HOST_GENERIC`、`CONFIG_PCI_MSI` 和 `CONFIG_DEVTMPFS`。脚本还要求
`cmake`、`ninja`、`west`、`dtc`、`fdtget`、`fdtput`、`readelf` 和 `make`；当
`west` launcher 是 Python 脚本时，还要求 `python3`。

Zephyr 构建不消费 `ZEPHYR_SDK_INSTALL_DIR`。即使调用环境已设置该变量，脚本也会在
Zephyr 子 shell 中显式 `unset`，避免 `FindZephyr-sdk` 在缺少 SDK CMake package
metadata 的工具链目录上执行 package lookup。

### 2.2 Rust 与 StarryOS 客户机

ArceOS 复用保留的 `../ivshmem-mesh/guest-build.toml`，仍构建独立的
`arceos-ivc-publisher` flat binary。peer 0 的行为由
`axvisor.ivc_case=arceos-ivshmem-mix` 选择，四 peer 超时和交换检查位于 ArceOS mesh
实现中。

StarryOS 使用本目录的 `guest-build.toml` 从当前源码构建，启用
`starry-kernel/axivc-ivshmem` 和 `ax-driver/serial`。脚本再用同一份
`client/pairwise.c` 与 `starry_axivc.c` 生成静态 `/init`，并打包为独立 gzip
initramfs。

### 2.3 Zephyr 构建与设备树

Zephyr 客户机从 `client/CMakeLists.txt` 构建。源码覆盖 qemu_cortex_a53 的 PCI
窗口和 GICv3 ITS 配置，同时删除 stock e1000 function child，避免无 INTx 映射的
设备继续要求 `interrupt-map` entry。

```mermaid
flowchart TD
    A[west 构建 Zephyr 应用] --> B[生成 zephyr.dts]
    B --> C[dtc 转换为 runtime DTB]
    C --> D[删除保留地址名的 stock PCI host]
    D --> E[fdtget -p 枚举 chosen 属性]
    E --> F[删除全部 zephyr,* 选择器]
    F --> G[设置 stdout-path 为 PL011 节点]
```

overlay 修改 `&pcie` 的 `reg` 不会重命名 Devicetree 节点，因此脚本优先删除 stock
路径 `/soc/pcie@4010000000`，同时保留对地址派生路径的兼容检查。物理 UART 节点名
是 `/soc/uart@9000000`，不是 `serial@9000000`。

Zephyr 的 `/chosen/zephyr,*` 属性描述编译期软件选择，不是 AxVisor 运行期固件引用。
脚本使用 `fdtget -p` 枚举实际属性，删除全部 `zephyr,*` 项，同时保留 GICv3、ITS、
UART、memory、flash 等物理节点。随后脚本把标准 `/chosen/stdout-path` 设置为
`/soc/uart@9000000`，使 AxVisor 从已验证的 PL011 节点建立 guest console。

### 2.4 Linux 客户机

Linux 路径把内核、模块和用户态绑定在同一组输入上。脚本先检查
`include/config/kernel.release` 与 `AXVISOR_IVC_LINUX_RELEASE`，再使用 KDIR
构建 `apps/linux/ivshmem/bar2-wb`。生成的设备节点名为
`/dev/tgos-ivshmem-<BDF>`，并使用 Normal Inner Shareable Write-Back BAR2 映射。

Linux initramfs 包含 BusyBox、可选 musl loader、`ivshmem.ko` 和静态
`ivshmem-pairwise-linux`。`linux-init.sh` 在加载模块前比较启动内核的 `uname -r`
与 KDIR release，避免把不匹配的 module 加载进 guest。

## 3. 本地运行

本地执行前准备宿主资产，并通过环境变量传入。以下路径均为调用方提供的占位路径，不能
替换为提交文件中的固定开发机目录。

```sh
prepared=/path/to/prepared-inputs
export AXVISOR_IVC_LINUX_KDIR="$prepared/linux-kdir"
export AXVISOR_IVC_LINUX_IMAGE="$prepared/linux/Image"
export AXVISOR_IVC_LINUX_RELEASE=your-kdir-release
export AXVISOR_IVC_LINUX_CROSS_COMPILE=/path/to/aarch64-linux-gnu-
export AXVISOR_IVC_BUSYBOX="$prepared/busybox"
# 仅动态链接 BusyBox 时设置。
# export AXVISOR_IVC_MUSL_LOADER="$prepared/ld-musl-aarch64.so.1"
export AXVISOR_IVC_MUSL_CC=/path/to/aarch64-linux-musl-gcc
export AXVISOR_IVC_MUSL_AR=/path/to/aarch64-linux-musl-ar
export ZEPHYR_BASE=/path/to/zephyrproject/zephyr
export AXVISOR_IVC_ZEPHYR_CROSS_COMPILE=/path/to/zephyr-sdk/bin/aarch64-zephyr-elf-
export PATH="/path/to/host-tools:/path/to/musl-bin:$PATH"

cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mix
```

当前 `host-initramfs.toml` 通过工作区相对路径引用生成的 Zephyr 和 Linux 客户机
配置，因此任务运行器应使用常规工作区 `target` 目录。若改为外部
`CARGO_TARGET_DIR`，需要同步修改该配置或增加对应的生成配置入口。

## 4. 产物与检查

准备脚本在 `target/axbuild/axvisor/qemu/aarch64/ivshmem-mix/` 下生成 QEMU 运行所需
的全部客户机资产。生成过程中先写入脚本私有临时目录，成功后再安装到最终位置。

### 4.1 生成产物

产物同时包含客户机镜像、配置和诊断信息，便于主机从失败日志追溯到具体源码输入。

- `configs/peer-1-zephyr.toml` 和 `configs/peer-3-linux.toml`；
- Zephyr ELF、binary、`zephyr-runtime.dtb`；
- StarryOS 与 Linux gzip initramfs；
- 匹配 KDIR 的 `ivshmem.ko`；
- `prepare-manifest.txt`，记录 Linux release、Image 和 BusyBox 摘要。

`zephyr-runtime.dtb` 是实际提交给 AxVisor 的模板。脚本在其上完成 stock PCI host
删除、`zephyr,*` chosen 属性清理和 `stdout-path` 设置，不会修改 Zephyr ELF 或
Zephyr 编译期设备树。

### 4.2 运行期检查

测试启动后逐个接入四个客户机 console。VM 1 至 VM 3 在完整 PASS 行出现后等待一次
READY，再发送 `Ctrl-X h` 返回 AxVisor prompt；VM 4 作为最后一台检查对象，只需要
完整的 PASS 行。

| VM | 精确成功条件 | 后续动作 |
| ---: | --- | --- |
| 1 | `IVSHMEM_PAIRWISE_PASS peer=0 peers=4 rx=3 ack=3` | READY 后 detach |
| 2 | `IVSHMEM_PAIRWISE_PASS peer=1 peers=4 rx=3 ack=3` | READY 后 detach |
| 3 | `IVSHMEM_PAIRWISE_PASS peer=2 peers=4 rx=3 ack=3` | READY 后 detach |
| 4 | `IVSHMEM_PAIRWISE_PASS peer=3 peers=4 rx=3 ack=3` | 用例结束 |

上述模式与保留的 `ivshmem-mesh` console 检查方式一致，不依赖宿主日志级别，也不使用
passive shell step。全局失败规则仍包含 `IVSHMEM_PAIRWISE_FAIL`。

## 5. 维护约束

本用例维护的是四类客户机同时使用公共 IVC ABI 和同一 message-lane profile 的真实
装配。修改客户机构建方式、BAR2 几何或 console 检查步骤时，必须保持四端 peer 身份、
KDIR/module 配对和 DTB 转换顺序一致。

### 5.1 配置同步

四个 guest 配置必须保持相同的 `link_id`、`max_peers`、`common_size`、
`output_size`、`message_lanes` 和 `bar2_cache`。Zephyr 编译期 PCI 地址、AxVisor
运行时 ECAM/memory aperture 与 guest 配置之间不能各自维护不同数字；相关地址变更时
应同时更新 overlay、运行时 DTB 检查和本文档。

### 5.2 已知边界

本用例假设四台客户机在同一 link 生命周期内启动并完成交换。Linux KDIR 与 Image
虽然经过 release 比对，仍不能替代真实 module load 和运行日志检查。Zephyr 的
runtime DTB 清理只适用于 qemu_cortex_a53 的 AxVisor 虚拟设备布局；其他板卡必须从
对应最终 guest FDT 重新确认 UART、PCI 和 ITS 节点。
