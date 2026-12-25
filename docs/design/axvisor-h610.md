# H610 上的 AxVisor 与 Linux 引导

## 1. 平台与启动入口

H610 服务器经 GRUB 加载 x86_64 EFI 程序。AxVisor 先接管物理机，再通过 VM 1 的引导配置启动 Linux。宿主命令行内置于 EFI 镜像中，部署时还需复制包含客机资源的宿主 initramfs。

### 1.1 地址与设备

[旧版 x86_64-pc-oslab 平台](https://github.com/qclic/arceos-bqs/blob/2680a16ff0e737e0dbce89dfe2070d8fdb5af0c9/platforms/x86_64-pc-oslab.toml) 配合 Multiboot 使用固定内存窗口。H610 的 ACPI MCFG 同样报告 PCIe ECAM 基址 0xc0000000，但总线范围为 00–ff，旧表上限为 7f。新平台沿用动态平台的 UEFI 内存描述符和 ACPI 设备发现，避免固定 2 GiB RAM、PCI BAR、内核虚拟地址和计时器频率。此机无 SPCR 表，宿主用 earlycon 指定 COM1 的 I/O 端口 0x3f8。

板型在 ax-config 登记，AxVisor 预设选择两个宿主逻辑 CPU。VM 1 使用一个 vCPU，亲和掩码 2 对应 CPU 1，保留 CPU 0 给管理终端。客机内存为 256 MiB，根文件系统来自 BusyBox initramfs，无需直通系统盘。旧 ArceOS 示例中的网卡与块设备驱动选项属于应用构建需求，本次启动不依赖它们。

### 1.2 固件运行时

故障现场的 RIP 0x73edf11c 落在本机 EFI 运行时代码区。写入缺页地址 0xffff800073e51018 去掉线性映射偏移后落在运行时数据区。该证据指向地址转换期间的映射问题，尚不能确定哪次固件访问触发了故障。直接更换客户机配置无法改变宿主切换页表的时机。

[UEFI 2.10 第 8 章](https://uefi.org/specs/UEFI/2.10/08_Services_Runtime_Services.html) 描述退出启动服务后的运行时接口及地址转换。H610 预设显式选择 `efi=noruntime`。someboot 保留引导内存规划与固件区域保护，跳过运行时虚拟地址转换和系统表发布。此路径不向内核提供 EFI 变量、时钟或复位服务，调试时需保留独立复位手段。未指定该参数的机器继续按原路径交接。若以后验证了可用的转换方案，可删除本平台参数重新构建，对照启动日志确认。

## 2. 构建与交付

### 2.1 原生 EFI 和独立宿主归档

[H610 预设](../../scripts/axbuild/src/axvisor/config/presets/h610_x86_64.rs) 内置串口、`efi=noruntime` 和 `axvisor.vm_start=1`。客机使用[单核 Linux 配置](../../os/axvisor/configs/vms/h610/linux-smp1.toml)。构建时复用现有的 `to_bin` 转换，将 ELF 导出为原生 EFI，并从本次构建返回的宿主归档路径取得 Linux 客机资源。

```bash
cargo xtask axvisor build --preset h610-x86_64
```

构建成功后，使用 `target/axbuild/axvisor/native/h610-x86_64/` 下的 `EFI/AxVisor/h610.efi` 和 `EFI/BOOT/initramfs.cpio`。只部署同一次成功构建的两个文件。

构建工具先把两个文件复制到同一文件系统的临时目录，首次发布时将目录重命名为 `EFI`，再次发布时通过 Linux 的 `RENAME_EXCHANGE` 整体交换目录。复制或交换失败时，原目录保持不变。已有的 `EFI` 目录仅用于这两个产物，遇到额外文件、符号链接或不支持原子交换的环境时，工具会停止替换并报错。请在构建完成后再复制文件到启动分区，目录交换不覆盖手动部署过程。

[GRUB 菜单片段](../../os/axvisor/configs/vms/h610/grub.cfg) 用 `chainloader` 加载原生 EFI。部署时把两个文件按输出目录内的相对路径放在同一个固件可读的 FAT 分区，保留原有 GRUB 菜单和默认项。菜单片段只供追加，不能替换整份系统配置。若多个分区有同名镜像，使用对应文件系统 UUID 指定分区。

[someboot 的 load_efi_payload](../../platforms/someboot/src/source/efi/payload.rs) 优先接收 Linux EFI initrd 协议交付的归档。没有该归档时，从当前 EFI 程序所在卷读取 `/EFI/BOOT/initramfs.cpio`。这是与其他 someboot 系统共享的固定路径。优先使用独立分区，避免覆盖已有归档或让其他系统误读。检查同卷的 `/EFI/BOOT/cmdline.txt` 是否会影响宿主参数。H610 预设无需这个文件。GRUB 的 `initrd=` 字符串不会自动提供归档；本次 x86_64 GRUB 的 `linux` 和 `linuxefi` 都拒绝此 EFI 头。

在启用嵌套 VMX 的 QEMU/KVM、OVMF 和 GRUB 环境中，用两个 vCPU、1536 MiB 内存验证。串口出现 `UEFI host initramfs loaded` 后，检查 `vm list` 中的 `linux-h610` 为 `running`，执行 `vm console 1`，在 BusyBox 内执行 `uname -a`。仅有宿主报告启动一个客机不足以确认 Linux 进入用户空间。本次 H610 裸机测试已确认 GRUB 能启动 AxVisor。Linux 用户空间的验证记录来自上述 QEMU/KVM 环境。

### 2.2 实机与回退

使用允许加载该未签名镜像的固件策略。保留 Ubuntu 默认项和物理复位手段。串口使用 COM1，115200 8N1，无流控。检查 `efi=noruntime` 生效，再核对归档长度和虚拟机状态。如果固件交接异常，保存 RIP、CR2、CR3 与串口日志，复位后选择 Ubuntu。
