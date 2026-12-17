# FML13V03 StarryOS 启动测试

在 DeepComputing FML13V03（双 EIC7702、8 HART、双 PLIC）上，从 initramfs
内存根启动 StarryOS，检查内核能进入用户态并得到可交互 shell。

## 为什么使用 initramfs 根

其他 StarryOS 板端 boot 测试使用的根文件系统已经安装在板载块设备
（SD/eMMC/NVMe/SATA）上。FML13V03 的这两类控制器目前都没有 StarryOS 驱动：

- PCIe/NVMe：`eswin,win2030-pcie`
- eMMC：`eswin,emmc-sdhci-5.1`

因此本测试复用 StarryOS `host-initramfs` QEMU 用例的内存根机制：BusyBox 和
musl loader 取自受管的 Alpine riscv64 rootfs，用户态不依赖板载存储。

## 文件

| 文件 | 用途 |
| --- | --- |
| `build-riscv64gc-unknown-none-elf.toml` | 内核构建配置（仅串口控制台，`max_cpu_num = 8`） |
| `board-fml13v03.toml` | 板端测试：DTB、装载地址、cmdline、成功判据 |
| `init` | initramfs 的 `/init`；打印 `STARRY_FML13V03_BOOT_OK` 后启动 shell |
| `make-boot-assets.sh` | 生成 initramfs，并把完整设备树复制为启动用 DTB |

`os/StarryOS/configs/board/fml13v03.dtb` 是交接归档中的完整实板设备树
（310749 字节，CRC32 `d95fb708`，SHA-256
`353e0c408ceec63306e103638cc7e4f87b79e8fdf435829a3a395bed1f5192a7`）。
它包含四条 `/memory`（两段主 DDR 加两段 SPRAM）和完整
`/reserved-memory`；`make-boot-assets.sh` 把它复制为
`target/axbuild/fml13v03-starry/fml13v03.dtb`，启动测试直接使用完整树，
两段 DDR 都交给 StarryOS。

## CPU-local 存储与直映

早期的 `PERCPU_BASE` 是编译期常量 `0xffffffe000000000`，第二段 DDR 的物理
地址 `0x2000000000` 正好直映到该常量附近，独立 PerCpu 别名与 NUMA1 直映
重叠，启动页表拒绝重叠映射，板子在打印 `PerCpu` 后关机（ArceOS
`cpu-01-normal-riscv-nofault` 是同一失败）。

现在 RISC-V 不再保留独立 PerCpu 别名：CPU area 是物理 RAM 中的保留区，
启动页表的 RAM 直映（`PAGE_OFFSET + PA`）已经覆盖它，最终 VA 由同一份
RAM 布局构造。`MemoryType::PerCpuData` 仍作为物理保留区存在，不能进入
Buddy 分配器；它只不再要求第二个虚拟窗口。8 个 HART 的 metadata、boot
stack 和 linker data 仍然按连续 stride 预留并一次性构造。

2026-12-07 曾在旧 `PERCPU_BASE` 机制下用完整 DTB 实板验证：两个 PLIC 注册、
`STARRY_FML13V03_BOOT_OK`、shell 可输入，`/proc/meminfo` 的 `MemTotal`
约 19.7 GiB。`MemTotal` 只证明内存图把两段 DDR 合并进了分配器，不能证明
第二颗 die 的高地址物理内存被实际分配过；高地址分配、每 HART 在线状态和
双 die 内存使用都需要单独的板测证据。删除别名后的直映版本尚未在实板复验；
当前代码对应的任何板端检查都还不能视为已验证。

## 8 个 HART

`build-riscv64gc-unknown-none-elf.toml` 设置 `max_cpu_num = 8`，替换了此前
只允许 1 个逻辑 CPU 的 smoke 配置，显式选择 SMP 构建。FML13V03 的固件设备树
报告 8 个 HART，SBI 启动路径会尝试上线全部 HART。该配置目前
**没有实板验证**，也不承诺 8 核 SMP 可用：审查要求的每 HART 在线状态、
CPU-local 数据、IPI/timer 和双 PLIC 路由都需要在实板上逐一检查。若只想
复现旧的单核构建，使用：

```bash
cargo xtask starry build \
  --config test-suit/starryos/board/fml13v03/build-riscv64gc-unknown-none-elf.toml \
  --smp 1
```

## 构建

```bash
cargo xtask starry build \
  --config test-suit/starryos/board/fml13v03/build-riscv64gc-unknown-none-elf.toml
test-suit/starryos/board/fml13v03/boot/make-boot-assets.sh
```

内核 Image 位于 `target/riscv64gc-unknown-none-elf/release/starryos.bin`。
资源生成脚本调用 `cargo xtask image busybox-initramfs`，通过宿主的 `debugfs`
读取 BusyBox 和 musl 加载器，由 axbuild 生成压缩归档。脚本使用 `sha256sum`
输出校验和。默认使用受管的 Alpine 根盘，缺失时会执行
`cargo xtask starry rootfs --arch riscv64`。也可用 `STARRY_ROOTFS` 指定已有的
RISC-V Alpine 根盘。每次
运行前都要重新生成，因为板端和 U-Boot runner 会就地追加内核符号表。

## 手动 U-Boot 启动

把以下三个文件复制到 FAT32 U 盘：

```text
/starry/Image                target/riscv64gc-unknown-none-elf/release/starryos.bin
/starry/initramfs.cpio.gz    target/axbuild/fml13v03-starry/initramfs.cpio.gz
/starry/fml13v03.dtb         target/axbuild/fml13v03-starry/fml13v03.dtb
```

在 U-Boot 提示符（`115200 8N1`、无流控）执行：

```text
usb reset
usb storage
fatls usb 0:1 /starry
fatload usb 0:1 0x84000000 /starry/Image
fatload usb 0:1 0x90000000 /starry/initramfs.cpio.gz
fatload usb 0:1 0x88000000 /starry/fml13v03.dtb
fdt addr 0x88000000
fdt print / model
booti 0x84000000 0x90000000:<initrd-size-hex> 0x88000000
```

`<initrd-size-hex>` 是 `initramfs.cpio.gz` 的字节长度（十六进制）。地址沿用
交接记录中已验证的布局：U-Boot 把 Image 搬到 `0x80200000`，DTB 保持在
`0x88000000`，initramfs 放在 `0x90000000`，三者不重叠。Image 或 initramfs
变大时需要重新核对范围。

预期输出：

```text
STARRY_FML13V03_BOOT_OK
root@starry:~#
```

再执行 `echo STARRY_FML13V03_SHELL_OK`，确认串口输入可用。

`board-fml13v03.toml` 也允许通过 ostool-server 板型运行
（`board_type = "FML13V03"`，可用 `-b` 覆盖）：

```bash
test-suit/starryos/board/fml13v03/boot/make-boot-assets.sh
cargo xtask starry test board --board fml13v03 -c boot --server <host> --port <port>
```