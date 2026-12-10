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
| `build-riscv64gc-unknown-none-elf.toml` | 内核构建配置（仅串口控制台，1 CPU） |
| `board-fml13v03.toml` | 板端测试：DTB、装载地址、cmdline、成功判据 |
| `init` | initramfs 的 `/init`；打印 `STARRY_FML13V03_BOOT_OK` 后启动 shell |
| `make-boot-assets.sh` | 生成 initramfs，并把完整设备树复制为启动用 DTB |

`os/StarryOS/configs/board/fml13v03.dtb` 是交接归档中的完整实板设备树
（310749 字节，CRC32 `d95fb708`，SHA-256
`353e0c408ceec63306e103638cc7e4f87b79e8fdf435829a3a395bed1f5192a7`）。
`make-boot-assets.sh` 把它复制为
`target/axbuild/fml13v03-starry/fml13v03.dtb`，启动测试直接使用完整树，
两段 DDR 都交给 StarryOS。

## CPU-local 别名窗口

早期版本的 `PERCPU_BASE` 是编译期常量 `0xffffffe000000000`，而第二段 DDR 的
物理地址 `0x2000000000` 正好直映到 `[0xffffffe000000000, 0xffffffe400000000)`，
PerCpu 映射落在这个区间内，启动页表拒绝重叠映射，板子在打印 `PerCpu` 后关机
（ArceOS `cpu-01-normal-riscv-nofault` 是同一失败）。

现在 someboot 在 `mem::percpu_base` 里按启动页表使用的同一份 RAM 列表推导别名
基址：只有当最高线性别名结束于历史位置之前时才保留 `PAGE_OFFSET + 128 GiB`，
否则上移到最高 RAM 末端之上的 1 GiB 边界。本板推导结果是
`0xffffffe400000000`，即正好接在 NUMA1 直映之后。

2026-12-07 用完整 DTB 实板验证通过：`PerCpu : [0xffffffe480af1000, ...)`
（基址 `0xffffffe400000000`）、两个 PLIC 注册、`STARRY_FML13V03_BOOT_OK`、
shell 可输入，`/proc/meminfo` 的 `MemTotal` 约 19.7 GiB（两段 DDR 合计，扣除
固件保留区），第二颗 die 的内存已进入分配器。

## 构建

```bash
cargo xtask starry build \
  --config test-suit/starryos/board/fml13v03/build-riscv64gc-unknown-none-elf.toml
test-suit/starryos/board/fml13v03/boot/make-boot-assets.sh
```

内核 Image 位于 `target/riscv64gc-unknown-none-elf/release/starryos.bin`。
资源生成脚本需要宿主提供 `debugfs` 和 `cpio`，并使用受管的 Alpine
rootfs（镜像缺失时会执行 `cargo xtask starry rootfs --arch riscv64`）。每次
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
