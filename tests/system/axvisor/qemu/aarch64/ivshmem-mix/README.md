# AArch64 AxVisor 四客户机 IVSHMEM 成对消息用例

本用例在一次 AxVisor 宿主启动中运行四个异构客户机，验证每个客户机都能通过同一
ivshmem link 向另外三个 peer 发布 DATA、接收 DATA、返回 ACK 并收到 ACK。用例不在
客户机之间建立中心转发节点，四端在同一轮 QEMU 运行内完成消息交换。

## 1. 用例组成

客户机分别覆盖 Rust unikernel、Zephyr、Starry 和 Linux 用户态。ArceOS 使用仓库内
已有的四 peer mesh 实现，其余三个客户机编译 `client/pairwise.c`，只使用公共
`ivshmem.h` 的 peer 列举、打开、发送、接收和关闭接口。

### 1.1 客户机拓扑

四个客户机共享同一个 `group_id = 9`，并通过固定 `peer_id` 确定测试角色。每个客户机
都有三个远端 lane，因此各端预期接收三条 DATA 和三条 ACK。

| VM | Peer | 客户机 | 源码与适配 |
| --- | ---: | --- | --- |
| 1 | 0 | ArceOS | `arceos-ivshmem-publisher`，启动参数 `axvisor.ivshmem_case=arceos-ivshmem-mix` |
| 2 | 1 | Zephyr | `client/pairwise.c` 与 `apps/zephyr/ivshmem` 模块 |
| 3 | 2 | Starry | `client/pairwise.c` 与 `starry_ivshmem.c` |
| 4 | 3 | Linux | `client/pairwise.c`、`liblinux_ivshmem.a` 与 `ivshmem.ko` |

四个 `ivshmem-pci` 设备都设置 `max_peers = 4`，并省略 `common_size`、
`message_lanes` 与 `bar2_cache`；默认 profile 将 common 区设为 0、启用 message
lanes 并选择 Write-Back。每个 owner output 为 `0x18000`，按三个远端 lane
划分后，每个 lane 为 `0x8000` 字节。

ArceOS peer 0 在交换数据前丢弃一个尚未握手的会话，再在同一设备上重新打开该通道。
VM 2 在 `IVSHMEM_PAIRWISE_START peer=0 peers=4 handles=3` 标记出现后才启动，避免
Zephyr 订阅被 peer 0 丢弃的临时通道。随后的 DATA 和 ACK 交换也验证了该通道可重新使用。

### 1.2 成功判定

测试不依赖启动日志级别。主机逐个接入客户机 console，并要求各端输出包含完整 peer
编号和交换计数的 PASS 行。VM 3 还必须先输出 Starry 权限检查标记，且该标记必须与
完整 pairwise PASS 紧邻：

```text
IVSHMEM_STARRY_PERMISSIONS_PASS peer=2
IVSHMEM_PAIRWISE_PASS peer=N peers=4 rx=3 ack=3
IVSHMEM_PAIRWISE_READY peer=N
```

README 中的 `N` 在实际检查里分别展开为 0、1、2 和 3，权限标记只适用于 VM 3。
VM 1 至 VM 3 的 PASS 之后会输出一次 READY；VM 3 的 READY 仍由独立的被动检查步骤确认，
随后才发送 detach 命令。READY 不会在空闲循环中重复输出。任一客户机输出
`IVSHMEM_PAIRWISE_FAIL` 时，QEMU 全局失败规则立即终止用例；VM 3 缺少权限标记或该标记
没有紧邻完整 pairwise PASS 时，console 成功条件不会完成，用例会超时失败。

## 2. 资产准备

ArceOS peer 继续由 `guest-builds.toml` 的 `arceos_build_configs` 从当前 checkout
构建。Linux、Starry 和 Zephyr 客户机从 tgosimages 发布、名为 `qemu-aarch64`
的既有 managed image bundle 根下的 `ivshmem-mix/` 子树启动。axbuild 读取
checked-in VM 配置中的
`${workspace}/target/axbuild/images/qemu-aarch64/ivshmem-mix/` 路径后自动拉取并
校验 bundle，不再执行仓库内 `host_prepare`。

平台归档也在 `arceos/` 中提供 `arceos-ivshmem-publisher.bin` 和
`arceos-ivshmem-subscriber.bin`。验收本地归档时，将其中的 publisher 和
`guest-builds.toml` 实际为四端用例构建的 publisher 比较校验值。

### 2.1 操作输入

使用包含 `ivshmem-mix/` 子树的 `qemu-aarch64` release 时，普通 CI 和本地运行都
直接执行：

```sh
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mix
```

`scripts/jenkins/checks/test-suit/axvisor/qemu.toml` 的合并 qcs 作业
`test-axvisor-aarch64-qemu-http-ivshmem` 使用一条 `cargo xtask` 调用依次选择
HTTP control-plane、`ivshmem-smoke`、`ivshmem-mesh` 和 `ivshmem-mix`，不设置
`pull_request_command` 或专用准备环境。修复后的权限回归仍使用 tgosimages v0.0.17
中同名 `qemu-aarch64` 条目，不新增 image 名称。该资产的精确 TGOSKits 源码提交、
clean/dirty worktree 状态、`ivshmem_mix_starry_permissions=true` 和 Zephyr 入口记录在
归档内 `ivshmem-mix/metadata.toml`；发布级构建来源记录在对应 Release 的 `sources.txt`。
测试仓库不硬编码源码提交，以便后续修复重建同一 image 条目；归档的 SHA-256 由 registry
条目校验。v0.0.17 的其他资产不变，测试侧仍只通过 registry 拉取这一既有条目。

归档内的 `starryos.bin` 是 TGOSImages 发布的文件名。工作区构建的 `starry.bin` 不参与这个用例。

更新 bundle 时在 tgosimages 中生成下列六个 payload，放入归档根的
`ivshmem-mix/{linux,starry,zephyr}/`，连同 `metadata.toml` 替换 v0.0.17 的
`qemu-aarch64.tar.xz`。发布前可在 ignored 的 `tmp/axbuild/.image.toml` 中把 `registry`
指向本地预发布 registry，再运行上面的单项 QEMU 命令验证。

`qemu-aarch64` 归档根目录必须包含以下六个文件，路径已写入 checked-in VM 配置：

| 路径 | 消费者 |
| --- | --- |
| `ivshmem-mix/linux/Image`、`ivshmem-mix/linux/initramfs.cpio.gz` | Linux peer |
| `ivshmem-mix/starry/starryos.bin`、`ivshmem-mix/starry/initramfs.cpio.gz` | Starry peer |
| `ivshmem-mix/zephyr/zephyr.bin`、`ivshmem-mix/zephyr/zephyr-runtime.dtb` | Zephyr peer |

Zephyr 的加载和入口地址由 `configs/peer-1-zephyr.toml` 声明。镜像构建时用 ELF
入口和首个 `LOAD` 段核对这两项配置。

### 2.2 Rust 与 Starry 客户机

ArceOS 复用保留的 `../ivshmem-mesh/guest-build.toml`，仍构建独立的
`arceos-ivshmem-publisher` flat binary。peer 0 的行为由
`axvisor.ivshmem_case=arceos-ivshmem-mix` 选择，四 peer 超时和交换检查位于 ArceOS mesh
实现中。

Starry 内核和 initramfs 来自 `qemu-aarch64` 的 `ivshmem-mix/` 子树。生产方使用
归档 provenance 记录的源码提交启用
`starry/ivshmem`（归档提交中为 `starry-kernel/ivshmem`）和 `ax-driver/serial`，再用同一份
`client/pairwise.c` 与 `starry_ivshmem.c` 生成静态 `/init`。修改这些源码后必须在
tgosimages 重新生成 bundle；TGOSKits 当前运行仍使用已发布资产。

现有 `ivshmem-mix` CI 始终检查四个 peer 的 DATA 和 ACK，并强制检查 Starry 权限
回归。tgosimages 必须以 `-DIVSHMEM_MIX_STARRY_PERMISSIONS=1` 同时编译 Starry 客户机的
`client/pairwise.c` 和 `apps/starry/ivshmem/src/starry_ivshmem.c`。该用例从已打开的
peer lane 借用 fd，通过真实的 `SYS_mmap` 和 `SYS_mprotect` 验证权限，不重新打开
peer 或关闭 lane；成功时在普通 pairwise PASS 前输出
`IVSHMEM_STARRY_PERMISSIONS_PASS peer=2`。VM 3 的单条多行成功正则会同时匹配该标记
和紧邻的 `peer=2 peers=4 rx=3 ack=3` PASS 行，因此旧 bundle、漏定义宏或只编译一侧
都不会被当作成功跳过。

### 2.3 Zephyr 构建与设备树

Zephyr 客户机由 tgosimages 使用本目录 `client/CMakeLists.txt` 构建。源码覆盖
qemu_cortex_a53 的 PCI 窗口和 GICv3 ITS 配置，同时删除 stock e1000 function
child，避免无 INTx 映射的设备继续要求 `interrupt-map` entry。

```mermaid
flowchart TD
    A[west 构建 Zephyr 应用] --> B[生成 zephyr.dts]
    B --> C[dtc 转换为 runtime DTB]
    C --> D[删除保留地址名的 stock PCI host]
    D --> E[fdtget -p 枚举 chosen 属性]
    E --> F[删除全部 zephyr,* 选择器]
    F --> G[设置 stdout-path 为 PL011 节点]
```

overlay 修改 `&pcie` 的 `reg` 不会重命名 Devicetree 节点，因此生产脚本优先删除 stock
路径 `/soc/pcie@4010000000`，同时保留对地址派生路径的兼容检查。物理 UART 节点名
是 `/soc/uart@9000000`，不是 `serial@9000000`。

Zephyr 的 `/chosen/zephyr,*` 属性描述编译期软件选择，不是 AxVisor 运行期固件引用。
生产脚本使用 `fdtget -p` 枚举实际属性，删除全部 `zephyr,*` 项，同时保留 GICv3、ITS、
UART、memory、flash 等物理节点。随后脚本把标准 `/chosen/stdout-path` 设置为
`/soc/uart@9000000`，使 AxVisor 从已验证的 PL011 节点建立 guest console。

### 2.4 Linux 客户机

`ivshmem-mix/linux` payload 把内核、匹配模块和用户态绑定在同一次生产构建中。设备
节点名为 `/dev/tgos-ivshmem-<BDF>`，并使用 Normal Inner Shareable Write-Back BAR2
映射。

Linux initramfs 包含 BusyBox、`ivshmem.ko` 和静态 `ivshmem-pairwise-linux`。
`linux-init.sh` 在加载模块前比较启动内核的 `uname -r` 与 payload 中的内核 release，
避免把不匹配的 module 加载进 guest。

## 3. 本地运行

正常入口会从 registry 自动准备 `qemu-aarch64` bundle：

```sh
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mix
```

本地验证尚未发布的 `qemu-aarch64` 条目升级时，按
[镜像管理](../../../../../../docs/docs/build/image.md) 的 registry 配置方式覆盖
`tmp/axbuild/.image.toml`。VM 配置固定引用工作区 `target` 路径，因此
`CARGO_TARGET_DIR` 必须与 workspace 的 `target` 保持一致。指向新归档的本地 registry
仍必须包含带强制权限标记的 Starry `metadata.toml` 和不含标记时会让 VM 3 失败的同一
`qemu-aarch64` 条目。

## 4. 产物与检查

axbuild 将 bundle 解压到 `target/axbuild/images/qemu-aarch64/`；本用例读取其中的
`ivshmem-mix/` 子树。

### 4.1 bundle 产物

升级后的 `qemu-aarch64` 归档除原有 payload 外，还在 `ivshmem-mix/` 子树包含：

- Linux `Image` 与包含匹配 `ivshmem.ko` 的 initramfs；
- Starry kernel 与 initramfs；
- Zephyr binary 与 runtime DTB。

`zephyr-runtime.dtb` 是实际提交给 AxVisor 的模板。生产方在其上完成 stock PCI host
删除、`zephyr,*` chosen 属性清理和 `stdout-path` 设置，不会修改 Zephyr ELF 或
Zephyr 编译期设备树。

### 4.2 运行期检查

宿主先启动 VM 1、VM 3 和 VM 4，并只准备 VM 2。测试先接入 VM 1 console，确认
`IVSHMEM_PAIRWISE_START peer=0 peers=4 handles=3` 标记后发送 `Ctrl-X h` 返回 AxVisor
prompt，再执行 `vm start 2` 并确认 `✓ VM[2] started successfully`。之后按下列顺序
逐个接入客户机 console。VM 1 至 VM 3 在完整 PASS 行出现后等待一次 READY，再发送
`Ctrl-X h`。VM 4 作为最后一台检查对象，只需要完整的 PASS 行。

| VM | 精确成功条件 | 后续动作 |
| ---: | --- | --- |
| 1 | `IVSHMEM_PAIRWISE_PASS peer=0 peers=4 rx=3 ack=3` | READY 后 detach |
| 2 | `IVSHMEM_PAIRWISE_PASS peer=1 peers=4 rx=3 ack=3` | READY 后 detach |
| 3 | `IVSHMEM_STARRY_PERMISSIONS_PASS peer=2` 紧邻 `IVSHMEM_PAIRWISE_PASS peer=2 peers=4 rx=3 ack=3` | READY 后 detach |
| 4 | `IVSHMEM_PAIRWISE_PASS peer=3 peers=4 rx=3 ack=3` | 用例结束 |

上述模式与保留的 `ivshmem-mesh` console 检查方式一致，不依赖宿主日志级别。VM 3
使用单条多行正则消费相邻的权限标记和 pairwise PASS，其他 peer 仍只要求原有精确
PASS；VM 1 至 VM 3 随后使用 passive READY 步骤和主动 detach 步骤。全局失败规则仍包含
`IVSHMEM_PAIRWISE_FAIL`。

## 5. 维护约束

本用例维护的是四类客户机同时使用公共 IVSHMEM ABI 和同一 message-lane profile 的真实
装配。修改客户机构建方式、BAR2 几何或 console 检查步骤时，必须保持四端 peer 身份、
Linux kernel/module 配对和 DTB 转换顺序一致。

### 5.1 配置同步

四个 guest 配置必须保持相同的 `group_id`、`max_peers` 和 `output_size`，并解析
出相同的 common 区大小、message-lane 与 cache profile。当前配置省略
`common_size`、`message_lanes` 和 `bar2_cache`，由默认值得到 0、lanes 和
Write-Back。Zephyr 编译期 PCI 地址、AxVisor 运行时 ECAM/memory aperture 与
guest 配置之间不能各自维护不同数字；相关地址变更时应同时更新 overlay、运行时
DTB 检查和本文档。

### 5.2 已知边界

本用例假设四台客户机在同一 link 生命周期内启动并完成交换。Linux kernel 与 module
虽然在同一 bundle 中生成，仍不能替代真实 module load 和运行日志检查。Zephyr 的
runtime DTB 清理只适用于 qemu_cortex_a53 的 AxVisor 虚拟设备布局；其他板卡必须从
对应最终 guest FDT 重新确认 UART、PCI 和 ITS 节点。
