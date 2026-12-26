# K3 双客户机启动、虚拟 AIA 与物理直通测试

`smoke` 在 BananaPi-K3 上启动 Linux 和 Starry 两个虚拟化客户机，验证串口交互和双 vCPU 启动，再切回 Linux 确认其仍能响应。`passthrough/gmac` 和 `passthrough/ufs` 分别验证网卡和存储直通。`aia` 验证单核 Linux 客户机的虚拟 APLIC 和硬件辅助 IMSIC。四个用例通过 `cargo xtask axvisor test board` 手动执行，不注册到 CI。

## 1. 板上资源

`linux.toml` 与 `starry.toml` 引用 `/guest/linux/`、`/guest/starry/` 下已有的文件。K3 原生 Linux 在 UFS 上保存这些资源及 `/guest/axvisor-host.cpio.gz`；后者是包含相同目录的 AxVisor 内存根。当前 AxVisor 没有 K3 UFS 驱动，因此运行器使用该归档的本地缓存，将它放入 FIT 并交给宿主解包。客户机仍按配置中的绝对路径加载，`smoke` 不直通 UFS。

### 1.1 镜像路径

两份客户机各使用一个内核、一个设备树和一个初始内存文件系统。内核入口均为 `0x90200000`，由各自独立的 512 MiB 客户机内存承载，地址相同不会共享物理内存。

| 客户机 | 内核 | 设备树 | 初始内存文件系统 |
| --- | --- | --- | --- |
| Linux | `/guest/linux/Image` | `/guest/linux/guest.dtb` | `/guest/linux/initramfs.cpio.gz` |
| Starry | `/guest/starry/starryos.bin` | `/guest/starry/guest.dtb` | `/guest/starry/initramfs.cpio.gz` |

本地构建生成 `starry.bin`。制作宿主内存根时，按上表将它存为 `starryos.bin`，以便复用板上已有镜像。

两份初始内存文件系统均须提供 `/init`、`/bin/busybox` 和已挂载的 `/sys`；宿主内存根另须提供 `/bin/sh`。检查步骤等待 Linux 的 `~ #`、Starry 的 `starry-bpi>` 提示符；使用不同初始化脚本时同步调整 `smoke/board-bananapi-k3.toml` 中的 `shell_prefix`。更新板上镜像后，应同步重打包 `/guest/axvisor-host.cpio.gz` 并刷新本地缓存。

### 1.2 CPU 与设备树

`build-riscv64gc-unknown-none-elf.toml` 允许 16 核宿主；CPU0 留给宿主，两个客户机仅绑定支持虚拟化的 X100 核。`phys_cpu_ids` 表达客户机 hart ID，`phys_cpu_sets` 表达宿主 CPU 亲和，两者与设备树须保持一致。

| 客户机 | VM ID | 客户机 hart ID | 宿主 CPU | 预期在线 CPU |
| --- | --- | --- | --- | --- |
| Linux | 1 | 1、2 | 1、2 | `0-1` |
| Starry | 2 | 3、4 | 3、4 | `0-1` |

客户机设备树使用虚拟 PLIC、NS16550 串口和 24 MHz 时基，串口须有 `serial0` 别名。PLIC 的 `interrupts-extended` 依照本客户机 hart 顺序，逐个配置机器上下文占位和监管者中断 9。两份配置的 `passthrough` 均为空，只使用虚拟设备。

## 2. 手动运行

`smoke/board-bananapi-k3.toml` 指定 `BananaPi-K3` 板卡类型，使用 `earlycon=xscale,mmio32,0xd4017000` 维持早期串口输出，并通过 `axvisor.vm_start=1,2` 同时启动两个客户机。四个用例均省略 `dtb_file`，由 `ostool-server` 提供租用板卡的宿主 DTB，无需准备或上传本地 `board.dtb`。各 VM 的 `dtb_path` 仍指向客户机自己的设备树。请按 [Starry 原生板测说明](../../../../../.agents/skills/arch-platform-porting/references/boot-debugging.md#starry-原生启动)核对 UART0 和监管者 APLIC 的中断配置。`smoke` 的 `initramfs` 选择缓存的板上内存根，运行器在独立归档中追加本次客户机配置和宿主符号，不修改缓存输入。

### 2.1 命令入口

首次运行或板上资源更新后，将 `/guest/axvisor-host.cpio.gz` 缓存到仓库根目录下的 `target/axbuild/board-assets/bananapi-k3/host-root.cpio.gz`。这是预先准备的输入缓存，使用 `--target-dir` 或 `CARGO_TARGET_DIR` 切换构建输出目录时仍保留在此位置；`smoke/guest-builds.toml` 的校验与 `smoke/board-bananapi-k3.toml` 的 `initramfs` 均读取该文件。例如在 K3 原生 Linux 可通过 SSH 访问时，可以在仓库根目录执行下面的命令；传输后核对板上与本地 SHA-256 一致。

```bash
mkdir -p target/axbuild/board-assets/bananapi-k3
scp root@<K3_IP>:/guest/axvisor-host.cpio.gz \
  target/axbuild/board-assets/bananapi-k3/host-root.cpio.gz
sha256sum target/axbuild/board-assets/bananapi-k3/host-root.cpio.gz
```

在仓库根目录设置 `K3_SERVER` 为板卡服务的完整地址（含协议和端口）。`--list` 只检查用例发现。`smoke/guest-builds.toml` 在构建和分配板卡前仅检查 `host-root.cpio.gz` 非空。若出现 `Missing K3 root cache`，请检查缓存路径。若启动时缺少 `/guest` 文件，请检查归档内是否有第 1.1 节的六个文件。

```bash
cargo xtask axvisor test board --board bananapi-k3 --list
cargo xtask axvisor test board --board bananapi-k3 \
  --test-case board/bananapi-k3/smoke --server "$K3_SERVER"
```

若 FIT 生成时找不到宿主 DTB，请核对服务端板卡与设备树的绑定。若 FIT 已生成后串口 WebSocket 断开，记录断开阶段和服务端错误，单独报告直接运行 ostool 的结果。

`board_type` 与 `--board` 含义不同：前者是服务端资源类型 `BananaPi-K3`，后者是测试配置名 `bananapi-k3`。

### 2.2 结果判定

运行器依次接入两个客户机控制台，检查 `uname -m` 为 `riscv64`，以及 `/sys/devices/system/cpu/online` 为 `0-1`。只有 Linux 和 Starry 分别输出 `K3_LINUX_READY`、`K3_STARRY_READY`，且重新接入 Linux 后输出 `K3_MULTI_GUEST_PASSED`，整项检查才通过；任何检查失败均输出 `K3_MULTI_GUEST_FAILED` 并使运行器失败。

本用例仅验证多客户机启动与串口交互，不进行物理设备直通、网络、磁盘读写或持久化验证。缺少板上资源或宿主无法访问这些路径时，应修复板卡环境后重跑，不能把配置发现成功当作实板运行通过。

### 2.3 虚拟 AIA

按 [Linux 配置](aia/linux.toml)准备与 `qemu/riscv64/aia` 相同的 RISC-V Linux 和 BusyBox 镜像。宿主和客户机各自解包一份 BusyBox 镜像，避免板上缓存残留的旧虚拟机配置参与启动。客户机 hart 0 固定到宿主 CPU 1，使用 512 MiB 内存和 24 MHz 时基。修改[客户机模板](aia/guest.dts)后在其目录执行 `dtc -I dts -O dtb -o guest.dtb guest.dts`。

```bash
cargo xtask axvisor test board --board bananapi-k3 --test-case board/bananapi-k3/aia --server "$K3_SERVER"
```

客户机的 `dmesg` 必须显示 IMSIC 有 63 个中断 ID 且 APLIC 已启用 MSI 转发。用例分两次向虚拟串口发送输入，核对 `/proc/interrupts` 中唯一的 `ttyS0` 计数增长，打印 `K3_AIA_IRQ` 和 `K3_AIA_PASSED` 后退出客户机控制台。

## 3. 物理直通

`passthrough/gmac` 和 `passthrough/ufs` 分别启动一个绑定 X100 核的 K3 Linux 客户机，使用同一宿主 DTB 和内存根。将带 K3 GMAC、UFS 驱动的内核、可启动的 BusyBox initramfs 和两份客户机 DTB 放到 `target/axbuild/board-assets/bananapi-k3/passthrough/`，文件名依次为 `Image`、`initramfs.cpio.gz`、`gmac.dtb`、`ufs.dtb`。两份 DTB 各自启用客户机配置选中的设备及其依赖，按宿主 DTB 保留实际寄存器区间，虚拟 PLIC 使用 GMAC 133 或 UFS 135。客户机内存配置、虚拟控制台和一个可用的 S-mode PLIC context 须符合对应的 TOML。当前配置的 BusyBox 需要 `udhcpc`、`ifconfig`、`route`、`ping`、`blockdev` 和 `poweroff`。构建工具将这些本地资产随客户机配置打包。

```bash
cargo xtask axvisor test board --board bananapi-k3 \
  --test-case board/bananapi-k3/passthrough/gmac,board/bananapi-k3/passthrough/ufs \
  --server "$K3_SERVER"
```

GMAC 用例通过 DHCP 获取地址，使用 `eth0` 向默认网关分别发送五次单包 ping。任何一轮失败都会打印轮次并终止。通过时应看到 `K3_GMAC_PING replies=5` 和 `K3_GMAC_IRQ` 的前后计数，来源 133 的总计数必须增长，无需每包对应一次中断。UFS 用例将 `/dev/sda` 设为只读并确认后读取 1 MiB，验证来源 135 的计数增长。

两个用例各自启动宿主。客户机完成一次 IRQ 只表示中断已处理，不能证明设备已停止 DMA。关机后，宿主无法确认 DMA 停止时必须拒绝删除原 VM，并拒绝 VM 3 重复申请同一个无独立 IRQ 的 syscon 页面。当前版本的物理 IRQ 退役后需要平台复位才能重用，两个用例之间须由板卡服务复位平台。
