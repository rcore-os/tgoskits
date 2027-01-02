# 启动调试参考

AArch64 和 RISC-V64 的热入口由 `Someboot` ELF note 声明。核对热入口 ELF 时，检查 `Someboot` note 的名称、机器类型和入口偏移。名称含结尾零字节共 9 字节，不按目标操作系统名识别。关闭 MMU 后先按物理地址校验交接窗口和设备树，再建立内核映射。此时不得使用依赖镜像边界的 `phys_to_virt`。
接收端的链接基址为 `0xffff_ffff_8000_0000`，与加载端地址无关。RISC-V64 不接受搬迁后的低地址恒等映射镜像，否则目标映射会与原有物理内存直接映射冲突。

## x86_64 ACPI 热启动入口

someboot 的最终 ELF 导出 `x86_64_warm_entry` 符号。可信加载器须已验证重定位和映射，并在单核、关闭本地中断、恒等映射和 SysV `RSP % 16 == 8` 条件下进入。
`arch/x86_64/head.rs` 的冷、热入口共用重定位循环，进入 Rust 前清除 DF。热入口保留 RDI 和 RSI。
`arch/x86_64/entry.rs` 负责 CPU 初始化和启动编排，`handoff/received/x86_64.rs` 校验并发布接收状态，`handoff/received/takeover.rs` 恢复内存图并在接管时回收旧页。
x86_64 和 LoongArch 恢复继承内存图时，先校验镜像边界，再将当前内核实际占用的页登记为 `KImage`，保留分配区两端的填充页。启动布局检查要求镜像范围完整覆盖。
RDI 为有效 post-EBS v5 且 `resource_count=0` 的 `HandoffRecord`，RSI 为 ACPI 2 RSDP 物理地址。
record、栈和全部 ACPI 表位于 RESERVED 区域。空或无效记录直接拒绝，不退回冷启动。
RSDP 的 OEM ID 含非 UTF-8 字节时仍可热启动，但前 20 字节和完整 36 字节的校验和必须分别为零。
RSDP 与 XSDT 的保留区、签名、长度和 XSDT 校验和检查仍然生效。
接收端在完成新栈、页表、异常向量及 CPU 本地区域接管后，才通过 `complete_boot_takeover()` 将
`BootReclaimable` 转给分配器。冷启动跳过该步骤。固件保留区、MMIO、新镜像与当前初始内存盘均不得提前释放。
`boot_memory_takeover` 只统计移交的物理区间，分配器可用量还需在用户态核实。

## StarryNixOS 块根初始化入口

`apps/starry/nixos/flake.nix` 的 `mkRootfs` 生成 `/init` 链接；块根默认候选
不包含该路径，NixOS 的 `qemu-x86_64.toml` 必须通过 `cmdline = "init=/init"`
显式选择它。普通应用由 `ostool` 在 ESP 写入 `EFI/BOOT/cmdline.txt`，
独立 `tests/system/starry/nixos/launch-vm.py::prepare_launch_plan()` 也从共享配置
读取该字段并写入自己的 ESP；`someboot::source::efi::payload::load_efi_payload()` 在没有
UEFI load options 时读取该文件。排查候选入口 panic 时先检查实际 ESP
及 `init_options()` 收到的参数，不给所有块根添加 NixOS 专用默认路径。
验收仍须获得 pid1、activation、systemd、marker 与
`STARRY_NIXOS_SYSTEM_PASSED` 的完整有序证据；ESP 准备测试不能替代真实启动。

宿主没有 Nix 时，先检查 `.github/ci/checks/starry-apps.toml` 中
`starry-nixos-x86-64-qemu` 的容器入口。该检查通过 `nixos/nix:2.33.1`
与 `nix develop --accept-flake-config -c` 提供固定开发环境，运行
`cargo xtask starry app qemu -t nixos --arch x86_64 --cap nix`；
不要仅因宿主缺少 Nix 就认定无法执行验收。
复用已有工作区时，为容器指定独立的 `CARGO_TARGET_DIR`。宿主构建脚本
可能依赖 `/lib64/ld-linux-x86-64.so.2`；在 Nix 容器中复用这些产物会报
文件存在却无法执行的 `No such file or directory`。

## x86_64 UEFI 运行时地址转换

天虹 D3 的 axloader 返回 `ready_to_handoff` 后，若串口一直没有内核输出，先区分 EFI 入口、`ExitBootServices` 和 `SetVirtualAddressMap` 三个阶段。固件的 `ConOut` 可能只显示在屏幕上。已确认进入内核后，可在 `boot/someboot/src/arch/x86_64/efi/transition.rs` 的 `finish_firmware_handoff` 调用前后对照执行进度。

D3 固件在 `SetVirtualAddressMap` 返回前就需要访问转换后的地址。每次获取 EFI 内存图时，`Transition::plan` 根据 `MappingPlan::runtime_aliases` 计算页表空间，只选用 EFI 常规内存与内核空闲区的交集。内存图键过期时一并丢弃本轮计划。若入口时 CR4.LA57 已置位或固件根页表位于物理地址零，返回 `UNSUPPORTED`。

退出启动服务后，启动核屏蔽本地中断，借用固件四级页表的低半区。高半区只映射 EFI 运行时区域，沿用最终映射的权限和缓存属性，并清除全局位。转换完成后恢复固件 CR3，刷新 TLB，解除对低半区的借用，再释放过渡页表。等最终页表生效后再使用转换后的运行时指针。复验时使用 x86_64 UEFI QEMU 和 D3 冷启动，确认 ArceOS 实际输出 `Hello, world!`。

## axloader x86_64 UEFI OTA 与恢复

迁移后的可移动介质启动路径固定是 `EFI/BOOT/BOOTX64.EFI` 小型启动器；
装载器镜像放在同一个 ESP 的 `EFI/AXLOADER/A.EFI`、`B.EFI`。
检查试运行失败时先读取 `STATE0.BIN` 和 `STATE1.BIN`：每份 256 字节，
代次位于偏移 `8..16`，稳定/待试槽位于 `16..18`，试运行标志在 `18`，
记录最后 32 字节是前 224 字节的 SHA-256。只使用校验通过且代次较新的
记录；若状态全坏，启动器停止并要求外部介质恢复。镜像摘要不匹配时同样
先检查对应槽的文件，而不是修改固件引导顺序。

调试顺序：确认固件实际从预期 ESP 启动 `BOOTX64.EFI`；确认启动器按当前
记录选槽，并在待试 `StartImage` 前持久标记 `attempted`；确认待试装载器
报告运行摘要/升级 ID 且只由相同来源确认；掉电后检查记录的
`rolled_back`。`ota_direct_listening` 证明 TCP4 服务已绑定；再通过
QEMU `hostfwd` 发 `GET /api/v1/ota/status` 才能证明客户端可访问。
`cargo xtask axloader test qemu --target x86_64-unknown-uefi` 使用真实 FAT
镜像跨 QEMU 启动，避免 `fat:rw:` 的实验性写入语义污染回滚结论。
迁移覆盖启动器时仍可能断电，需要保留
`EFI/AXLOADER/BOOTX64.ORIGINAL.EFI`；全新安装若原来存在启动器则保留
`BOOTX64.PREVIOUS.EFI`，两种安装都需要外部启动介质。没有同网卡 TCP4
服务绑定时观察 `ota_direct_unavailable`，服务端启动功能仍可使用。

## axloader AArch64 直接启动与 Rockchip 调试

UEFI 原生（`loader::boot_server::UefiBackend`）、LoongArch `arceos-efi`（`axstd_loader::LoongBackend`）与 AArch64 `arceos-direct`（`axstd_loader::Arm64Backend`）共用 `boot/axloader/src/http_session/` 的 v7 会话策略与 `202` 提交契约，传输与目标准备保持分离。AArch64 采用两段内存启动：第一阶段保持板载 U-Boot 不变，仅由原 U-Boot 选择 `axloader` FIT 与初始板级 DTB 装入 RAM 并设置临时变量（无刷写/持久化、无 U-Boot 菜单、不改 OS 代码、不新增 CI 工作流，也不执行 fsck）；第二阶段单核运行，无 OTA、无 A/B 槽（`ota = None`），不落盘缓存载荷。两块 Rockchip 预设（`orangepi-5-plus`、`roc-rk3568-pc`）均启用 `direct-el2` 并在非 VHE EL2 运行与交接（`entry_el = 2`），`qemu-aarch64` 运行在 EL1（`entry_el = 1`）。

调试前先确认预设、传输模式与证据链一致。构建与测试入口（`cargo xtask axloader build --preset ...`、`test qemu --target aarch64-unknown-none-softfloat`、`test board --board ... --transport session|direct`，以及可选 `--kernel`、`--target-dtb`、`--overlay`、`--initramfs`、`--cmdline`、`--success-regex`，默认 `--wait-secs 300`、`--device-port 2999`）、日志判据与预设文件位置见 [Axloader 构建指南](../../../../docs/docs/build/axloader.md) 与 [axloader README](../../../../boot/axloader/README.md)。磁盘选择器以预设 TOML 为准：`orangepi-5-plus` 为 `PARTLABEL=bootfs`（VFAT，`/orangepiEnv.txt`），`roc-rk3568-pc` 为 `PARTLABEL=boot`（ext4，`/rk3568-firefly-roc-pc-se.dtb`），`qemu-aarch64` 为 `/dev/vda`（ext4，`/etc/hostname`）。

排查重点按启动阶段区分：

- 只读文件探测：`main.rs` 使用 `ax_runtime::RootPolicy::Deferred` 延迟默认根挂载，`storage::inspect()` 调用 `open_readonly_volume()`（`VolumeAccess::ReadOnly`，脏 ext4 卷直接中止、无日志回放、不写盘）打开普通文件并关闭句柄；出现 `axloader_file_error:` 时按磁盘/分区/路径单独定位，诊断可继续执行后续网络步骤，但最终仍须核对 `axloader_file_ok:`。
- 串口识别分为两步。U-Boot 首次上传依赖板池租约或本地 USB 标识，本地 `serial = "auto"` 只在单个 USB 串口时可用。进入 axloader 后在同一连接查找完整的 `AXLOADER-SERIAL/1` 帧。`session` 必须匹配本轮 `axloader.seed` 才能下发 `AXFETCH`。AArch64 v7 板测按 `serial.serial_id` 匹配并取得 `bound`，同时独立核对 `boot_epoch`。不要把端口名或旧的启动代次当成当前串口身份。QEMU 的 PL011 若无初始速率，核对预设的 `axloader.baud=115200` 和运行时 `reconfigure()` 结果。
- 传输与能力声明：`test board` 默认 `--transport session` 复用现有 `ostool-server` U-Boot 租约（无需升级服务端），通过临时 `kernel.bin` 及按需声明的同级 `target.dtb`、`initramfs.bin` 会话文件、`axloader.fetch=`（紧凑 `DeviceBootJob` JSON 的 SHA-256）和受管串口 `AXFETCH` 行驱动 `fetch::run_pull()` 发起明文 HTTP/1.1 GET（`sibling_url()` 替换末尾 `/kernel.bin`），核对长度与 SHA-256 后复用 `BootJobStore` 与 `Arm64Backend`（不是 v7 入站事务，也不声称完成了 v7 上传）。未设置 `axloader.fetch=` 的设备始终进入 v7 服务端模式；`--transport direct` 要求宿主可达板卡 IP（支持 `--device-host`），使用类型化 `boot_capabilities`（`dtb`、`max_kernel_bytes`、`entry_el`）、`dtb_received` 与 `PUT /api/v1/boot/jobs/{id}/dtb`（上限 2 MiB）。原生 UEFI 保留 ACPI 并仅在 EBS 前通过 `PreparedHandoff::prepare_with_dtb()` 接受可选 FDT；LoongArch `arceos-efi`（post-EBS）不接受 DTB（`409 dtb_unsupported`）。`network_ready: arch=aarch64 ... epoch=...` 必须与 `GET /api/v1/status` 的 `boot_epoch` 一致。
- 内核参数与 ARM64 交接契约：内置 `arceos-helloworld` 仅经 `payload_cmdline()` 透传白名单 `console=`、`earlycon=` 与 `axloader.run_id=`，不透传 `root=`、`axloader.seed=`、`axloader.fetch=` 或 `irqchip.gicv3_nolpi=1`；自定义 `--kernel` 原样透传可选 `--cmdline`。两块 RK 装载器配置保留 `irqchip.gicv3_nolpi=1`，确保 GICv3 LPI 保持未初始化以避免交接后的悬空引用。`boot/axloader/src/arm64.rs` 与 `arm64_image.rs` 按 [Linux AArch64 启动规范](https://docs.kernel.org/arch/arm64/booting.html) 仅接受未压缩、小端、4 KiB 或未指定页大小且置位 `FLAG_PHYS_PLACEMENT_ANY` 的可重定位 `Image`（上限 128 MiB，拒绝 ELF/gzip），要求 2 MiB + `text_offset`、1 GiB 对齐 32 GiB 共享 initrd 窗口、4 级 4 KiB 分页及 `MAIR` 槽 1 = `0xff`。EL1（QEMU）要求 `CurrentEL == 1`、`TCR_EL1.EPD0 == 0` 并使用 `El1::enter_kernel_via_trampoline()`；非 VHE EL2（两块 RK 板 `direct-el2`）要求 `CurrentEL == 2`、`HCR_EL2.E2H == 0`，通过 `El2::enter_kernel_via_trampoline()` 同时映射切换存根与物理恒等跳板并清除二阶段与陷入。`arm64/dtb.rs` 与 `dtb/parse.rs` 校验显式根单元宽度与板卡 `compatible` 首项，合并 `memreserve`、`/memory`、`/reserved-memory`（跳过空实时占位符，对静态全零长度目标占位符保留 phandle 并仅填入实时 `reg`，拒绝 `no-map` 冲突）与 `/psci`；固件/EL3 须初始化 `CNTFRQ_EL0`、维持 `/psci` 一致性并在 EL1 路径允许按组和路维护缓存。遇到 `ram_probe_failed`、`runtime_handoff_failed`、`arm64_handoff_aborted` 或 `handoff_aborted` 时先核对实际硬件 DTB 保留区、设备停稳结果与缓存同步范围。
- 在内核入口用裸 Image 探针读回 `CurrentEL`、`DAIF`、`SCTLR_ELx`、`CNTFRQ_EL0`、`x0` 指向的 FDT 魔数及 `x1..x3`。EL2 同时核对 `ICC_SRE_EL2`、`CNTVOFF_EL2`、`CNTHCTL_EL2` 和 `HCR_EL2.VM`。装载器在准备阶段检查 GICv3 系统寄存器接口与活动 LPI。若拒绝交接，检查装载器启动参数和固件遗留状态。Linux 全核上线和入口探针分别取证，EL3 条件由固件保证。
- QEMU 与板测同时运行时，从 `target/axbuild/axloader/presets/<preset>/` 核对各自 ELF 与 BIN。自定义内核的成功正则只在停稳设备后才生效，后续可复用板卡配置里的 `shell_check_steps` 切换客机串口。
- 第二内核打印内存映射后卡在主入口时，对照同一 Image 经 U-Boot 直接启动的输出。核对 EL1/EL2 跳板（`components/arch/ax-cpu/src/arch/aarch64/boot.rs`）在关闭数据缓存后是否完整清理并失效了所有数据和统一缓存层（含 `FEAT_CCIDX` 分支），避免旧脏行覆盖目标重用的早期栈和每 CPU 数据区。该路径需要单核独占且上层固件允许按组和路维护缓存。
- 验收口径：须在同一租约内同时核对 `axloader_file_ok:`、对应传输证明（`session` 为 `axloader_fetch_ready`/`axloader_fetch_ok:`，`direct` 为匹配的 `network_ready:` 与 `epoch`），以及有序的 `ready_to_handoff`、`runtime_handoff_devices_stopped` 和第二内核输出（内置载荷为带本轮 `axloader.run_id=` 的 `HOST_CMDLINE:` 与 `Hello, world!`，自定义 `--kernel` 为其后匹配的 `--success-regex`）。实际验证结果归入对应拉取请求，不要在文档或调试结论中对未验证目标作已通过结论。

本文件记录 LoongArch 动态统一可扩展固件接口平台启动、someboot 对称多处理、Starry 测试和 Axvisor LoongArch 虚拟化扩展 QEMU 冒烟测试的项目经验。

## D3 外置 UEFI 栈无人值守启动

当前版本 D3 CI 检查在 `.github/ci/checks/axvisor.toml` 中保持注释；旧 CI 环境没有登记 D3 板卡，启用后会因板卡申请返回 HTTP 404，须待板卡服务迁移并确认可用后启用。在此之前，D3 验收只能按 [D3 test suite](../../../../tests/system/axvisor/board/tianhong-minipc-d3/README.md) 的构建与运行命令手动执行，历史记录不能替代本版 `test pass!`。

D3 若固件只提供 UNDI/NII，不先识别缺失的 DPC、SNP、MNP、ARP、IP4、UDP4、DHCP4 或 TCP 协议，就不能把“无网卡”归因于 Realtek NII。

自动入口使用 `edk2-stable202502` 提交 `fbe0805b2091393406952e84724188f8c1941837` 的 pinned Shell，`PcdShellDefaultDelay=0`；`EFI/BOOT/BOOTX64.EFI` 是该 Shell，同目录 `startup.nsh` 优先执行。脚本从 `%homefilesystem%` 显式选择并校验启动卷，再进入 `EFI/D3NET`，不依赖固定 `FS0` 或其他 ESP。

启动顺序是 RNG、Hash2、DPC、SNP、MNP、ARP、IP4、UDP4、DHCP4、TCP，最后 `connect -r`，以 `no-report` 运行 `load-network.nsh`，再链式执行原 `EFI/AXLOADER/LAUNCHER.EFI`。`no-report` 不依赖日志写入；装配器不创建或重置 A/B 与 `STATE`，自动入口也不能改变其字节。详细装配见 [D3 bootstrap](../../../../boot/axloader/scripts/d3-uefi-bootstrap/README.md)，板卡 suite 与验证边界见 [D3 test suite](../../../../tests/system/axvisor/board/tianhong-minipc-d3/README.md)。

QEMU 真实 FAT 零输入已观察到启动卷 `FS1`、10 个驱动、原 launcher、`loader_net_ready` 和 `device_listening`；缺 RNG 时停在 launcher 前，空驱动目录直接运行无参 `load-network.nsh` 返回 `0xE` 且无语法错误，A/B/STATE 哈希不变。自动入口也已安装到同一 OSTOOLBOOT USB，保留 `BOOTX64.PREVIOUS.EFI` 并完成 `sync` 后卸载；历史实机记录显示 D3 已完成自动入口到 AxVisor 入口，但这只证明启动链，不替代本版 Linux guest 验收。

物理板卡类型是 `TianHong-minipc-D3`；AMD SVM 由 CPUID 选择，构建不增加 `svm` feature。SerialIo 身份帧仍是自动串口绑定的必要条件，宿主 `/dev/ttyUSB1` 不能替代；2026-11-26 在 AML 关闭配置下连续通过两次正式 Linux guest case 属于迁移到当前具名 RAM schema 之前的历史记录，不能作为本版通过证据。

历史实机记录中，D3 已配置 AC 来电自启动，ostool 多次通过继电器完成冷启动，无需人工按电源；USB 外置 EDK2 网络/serial 驱动、loader 身份绑定和 HTTP 交接均正常。这些事实只描述当时的启动链，不证明当前版本客户机通过。默认 AML 路径仍会在 `_SB_.PCI0.GP19.XHC3.RHUB` 报 `LevelDoesNotExist` 并早期 panic，不能归因于 SVM。

历史正式 case 使用 `RDRIVE_ACPI_LOAD_AML=0`、`guest_type = "virtualized"`、guest CPU bitmap2 对应物理 CPU1；host 为 16 CPU、`Info`、300 秒，guest 为 1 CPU、256 MiB。该模式保留 RSDP 静态表、MCFG、MADT CPU/中断信息和根回调，只跳过 AML interpreter 与命名空间设备枚举。

SVM 当前对 guest 隐藏 MTRR、EXTAPIC 和 IBS。`setup_msr_bitmap()` 拦截 `0xfe`、`0x2ff` 与 `0x200..=0x26f`，`handle_unsupported_mtrr_msr()` 注入 `#GP Some(0)` 且不推进 RIP，不向宿主透传或伪造 MTRR；`handle_cpuid()` 隐藏 CPUID.1 EDX MTRR 及 `0x8000_0001` ECX EXTAPIC/IBS，标准 APIC/PAT 保持。`x86_vlapic` 尚无 EILVT，因此 AMD IBS/MTRR 虚拟化和完整 AML 不在支持范围，VMX 路径不变。

2026-11-26 连续两轮正式 case 均由 ostool relay 自动停电/上电冷启动，无人工操作且未改代码；两轮退出码均为 0、全部 groups 通过，BusyBox 输出 `test pass!` 后进入 `~#`，TSC 正常。第一轮 session `3cc01f10-8fc7-439f-ae59-a744514eadb0`、端到端 163.05 秒；第二轮 session `9bebb339-3cc8-44e2-9cd5-eaaaed79fa62`、端到端 63.80 秒。两轮 kernel SHA-256 同为 `324370754f2e374324ea845c2dc3bb94ce8c81ba6c7ab1c6bfa153beb1837466`；端到端时间包含串口身份绑定等待，不是 Linux 启动性能。这些 Session、时间与 SHA-256 只证明迁移前的历史运行，不能当作本版通过。当时远端 GitHub Actions 未执行，21 组 axvm clippy 与 `cargo fmt` 也只属于历史静态记录；本版仍需重新执行受影响的构建、静态检查，并按 [D3 test suite](../../../../tests/system/axvisor/board/tianhong-minipc-d3/README.md) 的手动入口在当前提交取得 `test pass!`。

## 分层映射

| 层 | 常见文件 | 必须一致的内容 |
| --- | --- | --- |
| 目标规格 | `tools/targets/**/<triple>.json` | 二进制接口、软浮点、重定位模型、链接器、内核恐慌、标准库或 musl 支持 |
| 构建编排 | `tools/axbuild/src/{build.rs,context,test/qemu.rs,*}` | 体系结构到目标映射、功能、统一可扩展固件接口模式、QEMU 命令、根文件系统映像 |
| 测试数据 | `tests/system/{arceos,starry,axvisor}/**` | 运行与构建 TOML、匹配规则、处理器数量、固件模式 |
| 启动加载器 | `boot/someboot/src/**` | 入口二进制接口、重定位、内存映射、分页、陷阱、对称多处理、电源 |
| 处理器运行时 | `components/arch/ax-cpu/src/arch/<arch>/**` | 陷阱帧布局、上下文切换、浮点或向量、用户返回、页表格式和地址转换缓存语义 |
| 动态平台 | `platforms/{axplat-dyn,somehal}/**` | 从固件取得的运行时内存、中断、定时器和电源事实 |
| 驱动 | `drivers/**`、`patches/virtio-drivers/**` | 设备资源映射、直接内存访问、外围部件互连总线命令位、虚拟输入输出传输 |

高层出现启动失败时仍要审计低层契约。例如 Starry 根文件系统失败可能由外围部件互连总线命令位造成，Axvisor 挂起也可能来自 someboot 退出固件服务后的交接。

## Axvisor 客户机内核镜像有效性

遇到客户机首次取指异常、入口落到零地址时，先核验实际加载的内核文件字节数，再排查二阶段页表。镜像归档通过 SHA-256 校验不代表其中每个文件都是有效内核；`qemu-riscv64` 归档曾包含零字节 `arceos/arceos-qemu`。

`prepare_guest_boot` 在体系结构固件准备和 VM 创建之前拒绝空内核；内存镜像与文件系统镜像遵循同一规则。可选初始内存文件系统及一般客户机字节写入不属于该限制。验证时同时检查空内核得到明确路径诊断、有效内核仍能启动，不能把拒绝错误输入当作已修复上游镜像。

## Axvisor 已解析设备图与客户机固件

各 Axvisor 体系结构在生成最终客户机固件前，自行构建并解析设备图。共享设备图不规定跨体系结构的统一设备顺序：AArch64 仍先安装虚拟通用中断控制器，再安装中断消费者；RISC-V 保留 PLIC 硬件线程和上下文设置；x86 保留本地高级可编程中断控制器、输入输出中断控制器、可编程间隔定时器和高级可编程中断控制器访问顺序；LoongArch 保留 IOCSR、EXTIOI 与 PCH 级联。

调试设备或中断缺失时，从 `DeviceModel::requirements()` 的一个资源槽，追踪到 `ResolvedDeviceGraph`，再追踪到扁平设备树或高级配置与电源接口计划及 `DeviceBuildContext`。运行时设备必须使用已解析地址和 `IrqLine.input()`。图保留的同一动态模型执行构建，所有 `ResourceClaimSet` 槽都成为租约后才能封装运行时。对 `console0`，先确认最终模型和固定绑定来自机器后备、宿主固件快照还是同标识用户覆盖。内存映射输入输出或端口输入输出退出只能执行一次可选分派；先 `find_*` 再第二次分派说明仍有陈旧路由。

默认 `console0` 跟随宿主选定的调试串口：AArch64/RISC-V 从 FDT `/chosen/stdout-path`（或 earlycon）解析，x86/LoongArch 从 ACPI SPCR 解析，虚拟 UART 在客户机相同地址应答，物理串口仍归宿主。宿主未选定串口时使用 machine profile 的固定资源；已选定但描述无效时报错。`[[devices.virtual]]` 串口 model 的显式 `address` 优先：取消宿主节点身份和固定 IRQ，IRQ 由图分配；不同型号按显式 model 配置。核验 UART 修复时还要检查实际客户机内核来源：若 CI 构建了当前源码的 Starry 内核，测试配置必须使用对应 `${workspace}` 构建产物路径作为宿主 initramfs 打包输入，避免无版本板卡文件覆盖新内核。

x86 直接启动 Linux 时，修改内核命令行策略前核验：

- 高级配置与电源接口映像完整位于 `0xe0000..0x100000`，根系统描述指针按 16 字节对齐；
- `boot_params.acpi_rsdp_addr` 保存该客户机物理地址；
- E820 保留高级配置与电源接口映像、传统低内存窗口，以及设备图解析出的 PCI ECAM 区间；
- 根系统描述指针、扩展系统描述表及所有表的校验和与指针闭包有效；
- 显式 `acpi=off` 后备使用同一高级可编程中断控制器计划生成多处理器表。

Q35 的 PCI ECAM 地址和几何必须由同一个已解析设备图同时驱动运行时映射、PCIEXBAR、MCFG 与资源保留。MCFG 和根级 `PNP0C02` `_CRS` 描述 ECAM；不要把 ECAM 加入 `PCI0._CRS` 的转发窗口。直接 Linux 启动还需在 E820 保留同一区间。验证时让 direct、fw_cfg/OVMF 与 PCI 枚举断言确认 MCFG 可读且 Linux `/proc/iomem` 登记相同的 `PCI MMCONFIG` 范围。细节见 [x86 Q35 ECAM 设计](../../../../docs/design/axvisor-x86-q35-ecam.md)。

x86 Q35 上，虚拟 PCI 根的 ECAM 窗口放在 OVMF [固件内置的 ECAM 基址](https://github.com/tianocore/edk2/blob/master/OvmfPkg/OvmfPkgX64.dsc) `0xe0000000`，MCFG 与 PCIEXBAR 指向同一地址，各启动模式共用一个 ECAM 前端。[固件探测的 TPM 窗口](https://github.com/tianocore/edk2/blob/master/OvmfPkg/Library/PlatformInitLib/Platform.c) `0xfed40000..0xfed50000` 按未安装设备处理。两者均由客户机设备图占用。验证时确认固件探测没有触发宿主直通映射，另用实际读写隐式窗口的客户机确认缺少 DMA 停稳证明时删除被拒绝。

x86 OVMF 或基本输入输出系统启动时，核验设备图固定的端口窗口 `0x510..0x512` 与 `0x514..0x51c` 已陷入，并确认 fw_cfg 发布 `etc/acpi/tables`、`etc/acpi/rsdp` 和 `etc/table-loader`。选择器读取成功不能证明表已安装；检查表加载器的直接内存访问操作，并确认 Linux 通过扩展系统描述表发现 `DSDT`、`APIC`、`FACP`、`SPCR`。Linux 的 `/sys/firmware/acpi/tables` 不导出根扩展系统描述表。

Axvisor x86 嵌套 OVMF 用例按下列顺序调试：

1. 从测试默认根列出 `qemu/x86_64/vmx/functional/ovmf-acpi` 和 `qemu/x86_64/svm/functional/ovmf-acpi`。VMX 只在 Intel/VMX 内核虚拟机宿主运行，SVM 只在 AMD/SVM 宿主运行；两个构建配置都不能选择后端 Cargo 功能。
2. 解释固件输出前先读文件准备证据。它记录 Ostool CODE 与 VARS 路径、字节数、SHA-256、分离或单体布局和最终 4 MiB 客户机映像。单体 CODE 映像必须说明记录的 VARS 未使用。
3. 确认最终客户机映像路径就是共享客户机 TOML 中 `uefi_firmware_path` 选择的路径，不能与启动 Axvisor 宿主的外层 QEMU 闪存混淆。
4. 核验 fw_cfg 发布三个高级配置与电源接口文件，再检查表加载器分配、指针、校验和与直接内存访问错误测试。选择器读取或固件横幅只是中间检查点。
5. 要求客户机初始内存文件系统输出 `AXVISOR_X86_OVMF_ACPI_PASSED`。该标记表示 OVMF 已交接给 Linux，Linux 接受 DSDT、APIC、FACP、SPCR、MCFG、Q35 PCI MMCONFIG 资源、ttyS0 和输入输出中断控制器。标记缺失时保留完整命令、固件证据、最后可靠状态和第一个确定错误。

这些嵌套开放虚拟机固件用例仍通过 `fw_cfg` 提供 Linux 内核、初始内存文件系统和命令行，不证明客户机外围部件互连总线启动磁盘、固件系统分区或 Linux 固件存根启动路径。后续能力失败不能通过修改这些只用于验证的用例解决。

AArch64 宿主替换中，把不可变固件计划中的每个 GICR 区域和步长，与传给运行时的 `ArmVgicConfig` 比较。不得通过向下转换已注册 GIC 前端推断配置。宿主 GIC 内存映射区域保持陷入，客户机写入不能改变宿主 GICD 或 GICR。 `virtualized` 客户机通过 `dtb_path` 或静态镜像提供 DTB 时，在保留 MMIO 区间与创建设备计划前，从该 DTB 选择 GIC 配置；缺失或无效的 GIC 描述使启动失败。未提供 DTB、直通地址空间客户机及 UEFI 路径继续采用原有宿主／机器配置。运行时用选定配置同时生成虚拟 GIC 和修补客户机 DTB，不能只改设备树中的地址。UART 和定时器的 `interrupt-parent` 必须引用最终客户机控制器，不能直接沿用宿主 phandle；回归需覆盖宿主与客户机 phandle 不同的情况。虚拟 UART 的资源图使用电平线语义，但显式 DTB 中的 GIC trigger flags 是客户机固件描述，不参与宿主虚拟线建立，因此 UART 解析不因 edge 描述拒绝启动。UART 仍必须直接引用选定的主 GIC 或 PLIC，避免按错误的控制器格式解码 specifier。替换 UART、定时器节点时优先保留客户机已有 phandle，使原引用保持有效；宿主编号仅可在未占用时复用，发生冲突时为新节点分配唯一编号。Zephyr 编译时固定硬件地址，需同时核对生成头文件、配套 DTB 和虚拟设备布局；此规则不意味着任意板卡 DTB 中的全部设备都能自动虚拟化。

显式客户机 DTB 的 `console_selection()` 校验 `stdout-path`（含 `linux,stdout-path`）和 `/chosen/zephyr,console`；多个控制台选择器必须指向同一节点，全部缺失时才回退到 `earlycon`。Zephyr chosen 属性同时接受绝对节点路径字符串与 phandle；`zephyr,shell-uart` 只校验引用有效性，不参与控制台选择，因为 Shell 后端可独立于控制台。所选 UART 的地址、中断和节点身份随后进入设备图。遇到固件访问编译期 UART 地址而发生二阶段缺页时，先检查解析是否选中原始 DTB 的串口，不能通过修改输入 DTB 添加 `stdout-path` 掩盖解析不兼容。

替换显式 `dtb_path` 的 UART 节点时，保留客户机 DTB 中的中断类型、编号及三单元或四单元宽度，但把 GIC trigger flags 统一写成 level-high（`4`），使输出描述与虚拟 UART 的电平线行为一致。宿主只用中断类型和编号建立虚拟设备资源，不根据输入 DTB 的 trigger flags 改变虚拟线语义。最终 GIC 保留客户机已有的 `#interrupt-cells`；四单元 binding 的末单元继续使用客户机已有的优先级，输入只有三单元而目标要求四单元时填默认值 `0`。

## Axvisor x86 默认网页流程

在 Intel/VMX Linux 构建机上确认 `/dev/kvm` 可访问，Node ≥ 24、npm ≥ 11 与仓库 Rust 工具链位于 `PATH`，然后在无旧 Axvisor 配置的检出执行 `cargo axvisor defconfig qemu-x86_64`、`cargo axvisor qemu`。默认 build 开启 `web-ui`、NVMe 和 `ax-driver/intel-net`，自动构建并打包网页；QEMU 使用 2 CPU、2 GiB、e1000，并把宿主 `127.0.0.1:8080` 转发到 Axvisor 8080。浏览器入口为 `http://localhost:8080/`，初始 VM 列表为空。

网页从 `GET /api/vms/defaults` 加载初始值，使用原始下载镜像已有的 `/guest/linux/linux-qemu` 和 `/guest/rootfs-x86_64-alpine-0.img`，无需上传。默认 1 vCPU、256 MiB、CPU1 affinity、virtualized direct boot 与只读 `virtio-blk` PCI 磁盘；空 ID 在管理器生命周期锁内分配。实际验收必须从浏览器创建、启动、执行有确定结果的算术命令及系统信息，并覆盖刷新重连、停止、删除、重新创建；只读 API 或 WebSocket 握手不能替代客户机输入证据。维护的定向入口是 `cargo xtask axvisor test qemu --arch x86_64 --test-case qemu/x86_64/vmx/web-ui`，HTTP 探针通过 `nic_model = "e1000"` 选择网卡。此流程只在 x86_64 VMX 验证，SVM 与其他架构需独立证据。

客户机在 90 秒内没有 shell 时保留完整输出并定位。Linux `virtqueue_add_split` 在根盘读请求上警告时，先核对 `VirtioBlockPciAdapter` 的 `seg_max`：未公告间接描述符的 128 槽队列只能接收至多 126 个数据段，另外两个槽用于请求头和状态。超额公告会让 ELF 缺页读盘无法入队，延长等待或修改前端内存参数都不能修复这个契约错误。运行步骤与错误处理见[Axvisor 运行文档](../../../../docs/docs/build/axvisor/runtime.md#16-x86_64-默认客户机)。

## Axvisor 板卡资源与磁盘根

`prepare_guest_payload()` 将构建机存在的镜像复制进宿主 initramfs；板卡磁盘提供的绝对路径保留到 `install_builtin()`，在准备好的磁盘根中校验后才发布配置、提交切根。准备阶段包含附加分区，提交时递归绑定整个已校验的挂载树。OrangePi 普通 Linux CI 直接使用板端绝对路径 `/guest/linux/orangepi-5-plus` 与 `/guest/rootfs-aarch64-orangepi-jammy-0.img`，不需要 `AXVISOR_GUEST_ASSETS`；ROC 使用 `AXVISOR_GUEST_ASSETS=/userdata/rootfs_overlay/guest`，镜像位于单独的 `/userdata` 分区。缺失的环境变量会展开为空字符串，不能让它把板卡路径变成 `/linux/...`。定制 BSP 打包仍可把该变量指向构建机资源目录。

ROC 部署固件会在交接时追加自身控制 DTB 的参数，控制 DTB 中的 `ro` 会覆盖普通 `bootargs` 中较早的 `rw`；只修改 FIT 内 DTB 不能消除该参数。用例通过 `BootPayloadConfig.cmdline` 显式指定磁盘根及 `rw`，并在本次启动的 U-Boot 命令中执行 `fdt addr ${fdtcontroladdr}`、`fdt set /chosen bootargs rw`，覆盖内存中的控制 DTB 参数。该流程使用发布版 ostool `0.30.3`。不要保存环境变量或写入固件，也不要改变内核对最后一个 `ro` 或 `rw` 生效的规则；磁盘根确实只读时必须拒绝安装和切根。

## 机器人单客户机交互

真机 CI 的 UART6 配置和运行包放置见源码路径
`tests/system/axvisor/board/orangepi-5-plus/robot/README.md`。AxVisor + Linux、AxVisor +
Starry 和原生 Starry 都让感知所在系统通过 `/dev/ttyS6` 控制执行器；双客户机由
Zephyr 持有 UART6。UART6 板卡启动时使用自动用例中的同一组 U-Boot 初始化命令。
单客户机的 VirtIO 根盘由宿主持有，客户机 DT 需要 UART6 的 pinctrl 和 GPIO 等依赖。
使用 `--pick-park` 验证两个性能窗口、模拟抓取、收臂反馈、停车和程序退出。

### USB 演示应用

单客户机应用位于 `apps/axvisor/normal/board-ballpick-robot/robot-real-linux` 和
`apps/axvisor/normal/board-ballpick-robot/robot-real-starry`。两者由单个客户机通过 USB
使用摄像头 `0ac8:0346` 和 Feetech 控制器 `1a86:55d3`，用
`./run_single_pick.sh auto 0` 启动完整捡球程序，两种客户机均使用 root Shell。
CI 另用 `FEETECH_DEV=auto ./run_single_pick_ci_once.sh 28.0` 执行有限测试流程。
USB 控制器可能呈现 USB 串口节点，但不使用 SoC UART6 `/dev/ttyS6`。

人工入口分别见
[Linux 机器人说明](../../../../apps/axvisor/normal/board-ballpick-robot/robot-real-linux/README.md) 和
[Starry 机器人说明](../../../../apps/axvisor/normal/board-ballpick-robot/robot-real-starry/README.md)。
从仓库根目录直接指定各应用的宿主构建配置和 `configs/uboot-shell.toml`，并显式传入
`--board-type <板卡类型> --server <服务地址> --port <端口>`。
交互配置保留自动用例的 `cmdline`，不注入客户机命令、不设置会话总超时或结果匹配；
自动入口仍由 `smoke/board-*.toml` 执行，并由 AxVisor Nightly 注册。

Linux 和 Starry 单客户机交互启动通过 `/usr/bin/setsid --fork --wait --ctty /bin/sh -i`
建立控制终端：`--fork` 创建会话首进程，`--ctty` 取得继承的 console，`--wait`
保持 PID 1 等待子会话。只从 `init=/bin/sh` 继承 `/dev/console` 不会自动建立终端
前台进程组；回显 `^C` 不证明应用收到 SIGINT。验证退出时应实际发送 Ctrl+C，
确认前台进程退出并返回可交互 Shell，再执行 `sync`。

双客户机 `aka-starry-shell/configs/starry-smp1.toml` 也通过相同的 `setsid` 参数建立
Starry 控制终端。其 `/usr/bin/setsid` 必须位于独立客户机根盘内部；
宿主或原生 Linux 上的工具不能代替该依赖。Zephyr 的执行器串口使用分配给该客户机的 UART6。

两个应用默认 `board_type = "BallPick-Robot"`，宿主使用 `/dev/mmcblk0p2`，
客户机通过 `virtio-blk` 挂载自己的 ext4 镜像，Linux 根设备为 `/dev/vda`，
Starry 的 `RootSpec` 使用 `root=/dev/sda` 选择第一块盘，不能直接套用 Linux VirtIO 设备名。
Linux 和 Starry 分别复用 `/guest/rootfs-aarch64-orangepi-jammy-0.img` 与
`/guest/rootfs-aarch64-orangepi-jammy-1.img`，运行包部署步骤见各应用 README。
`devices.disabled` 必须排除 `/mmc@fe2c0000`、`/mmc@fe2e0000`，让物理存储继续归宿主所有；
不能只改 `root=` 而继续直通根盘控制器，也不能同时 loop 挂载正在运行的客户机镜像。
Starry 客户机构建需启用 `ax-driver/virtio-blk`，机器人程序、模型、标定和 `setsid`
必须位于客户机镜像内，宿主同名文件不能替代。更换板卡时先核对根设备与资源文件。
Linux 启动参数保留 `clk_ignore_unused`，避免关闭宿主 eMMC 镜像后端仍依赖的时钟。
Linux 内核使用板端 `/guest/linux/orangepi-5-plus`，挂载独立 ext4 根，不加载
只启动 BusyBox 的 initramfs。Starry 的 `guest.toml` 引用工作区生成的
`target/aarch64-unknown-none-softfloat/release/starry.bin`，须先执行：

```bash
cargo xtask starry build --config apps/axvisor/normal/board-ballpick-robot/robot-real-starry/configs/starry-guest-build.toml --smp 1
```

上述构建是交互启动的前置步骤。自动 `app board` 入口由相邻的
`smoke/guest-builds.toml` 通过 `host_prepare` 执行同一构建，失败时不得继续打包宿主，
不能依赖其他 CI 任务留下的 `starry.bin`。

USB 单客户机使用默认宿主设备树，不附加 UART6 叠加层、不执行 UART6 寄存器初始化。
`guest_type = "passthrough"` 与空 `devices.passthrough` 选择默认设备基线，保留
USB、NPU 及其依赖，再显式排除两个 MMC 控制器；Starry 继续显式排除 PCI 主桥。物理串口和机器中断
provider 仍由宿主设备保护策略约束，不能为方便 USB 控制而显式分配宿主控制台。

板端运行目录为 `/home/orangepi/robot/aka-rk3588-single`，使用 `bin/tennis`、
`lib/`、模型、`run_single_pick.sh` 和本机真实标定，自动测试另用 `run_single_pick_ci_once.sh`。优先复用现有程序，
不要把旧 `build/tennis` 入口或 virtual 链路的 FT232 回环当作 real 机器人入口。
控制器枚举不等于执行器可用，须由应用完成车轮双向反馈、机械臂流程和安全停止。
自动测试先匹配最终 `[ROBOT_CI] RESULT=PASS attempts=1/2`，再由无命令的结果步骤
等待 `ROBOT_CHECK_EXIT=0`，确认启动器返回成功且 `sync` 完成。非零状态或总超时必须
使检查失败；只有发送 `sync` 的步骤会在命令发送后提前结束，不能用它证明同步完成。
全部标记与外层退出码 0 同时满足才通过，交互会话正常退出不代表应用通过。涉及设备直通时按板级复位流程重跑，不用 VM
停止或重置代替设备回收。按用户指定的板端改动边界执行，复用已有程序与标定；测试自身
产生的图片、日志等输出也应记录并在交付时说明。

## BallPick-Robot Linux 网卡直通

物理网卡用例位于 `apps/axvisor/normal/board-ballpick-robot/pci-network`，
实体板卡类型为 `BallPick-Robot`。
`configs/linux.toml` 使用板卡已部署的 `/guest/linux/orangepi-5-plus` 内核，要求 Rockchip BSP
版本 `6.1.99-rockchip-rk3588`；无版本号的路径不代表可以使用任意内核。
客户机通过 virtio-blk 挂载独立的 `/guest/rootfs-aarch64-orangepi-jammy-0.img`
作为 ext4 根盘，不再使用 `linux/initramfs.cpio`。根盘中的 `r8125` 模块必须与内核
版本一致，构建、部署及 SHA256 核对步骤见
[PCIe 网卡应用说明](../../../../apps/axvisor/normal/board-ballpick-robot/pci-network/README.md)。
网线连接直通 RTL8125，用例按 PCI ID `10ec:8125` 和 carrier 选择接口，不依赖固定接口名，
目标为板卡网络中的 `10.3.10.60`。用例显式选择 PCIe 控制器，并保留 `aliases`、
GPIO、SCMI、IOC、PHP GRF 和 PHY GRF 依赖。`pci=nomsi` 明确验证物理 INTx 级联；
这条证据不代表物理 MSI/ITS 直通已经实现。

通过 `cargo xtask axvisor app board -g normal -t board-ballpick-robot/pci-network/ping --board ballpick-robot-linux`
运行该用例，并按环境添加 `--server`、`--port`。`--board` 选择运行配置，实体板卡
取自配置中的 `board_type`；换板时用 `--board-type` 覆盖，并通过 `cargo xtask board ls` 核对。测试先校验
`uname -r` 为 `6.1.99-rockchip-rk3588`，再核验 PCI 身份 `10ec:8125`，通过该接口向 `10.3.10.60`
发送五个 ICMP 请求，只有在截止时间内收到全部回复才报告成功。

`boot::fdt::core::enrich_guest_config` 必须先执行 `parse_vm_interrupt`，再执行
`parse_passthrough_devices_address`。后者把原始设备树选择器替换为带 `-ecam`
等后缀的地址映射名，不能再用这些名字发现 PCIe 控制器和无寄存器子节点的中断。
顺序错误时可观察到 PCIe Link up、RTL8125 的 `INTx+`、客户机网卡中断计数为零，
以及 PHY 已协商但接口 `NO-CARRIER`。

## 处理器局部寄存器所有权

`cpu-local` 是宿主处理器区域、当前上下文、内核线程局部存储绑定和体系结构选择抢占语义的唯一所有者。实际寄存器指令由 `ax_cpu::registers` 提供，CPU 层不解释运行期头或抢占位。x86 GS 相对操作接收由 `cpu-local` 提供的常量偏移，保留单指令本核操作；不能将无 LOCK 的比较交换用于跨核共享状态。`ax-percpu` 只提供类型化模板、布局和区域实现，不能独立选择体系结构寄存器。最终映像的两种模式互斥：

| 体系结构 | 处理器区域 | Linux 当前上下文映像 | 单内核线程局部存储映像 |
| --- | --- | --- | --- |
| x86_64 | GS 基址 | 锚定当前上下文，FS 不使用 | 锚定当前上下文，FS 保存上下文线程局部存储 |
| AArch64 | 异常级 1 使用 TPIDR_EL1，异常级 2 使用 TPIDR_EL2 | SP_EL0 保存当前上下文，TPIDR_EL0 不使用 | SP_EL0 保存当前上下文，TPIDR_EL0 保存线程局部存储 |
| RISC-V | 从当前上下文指针或 `sscratch` 恢复 | `tp` 保存当前上下文，`sscratch` 为零 | 锚定当前上下文，`tp` 保存线程局部存储，`sscratch` 保存处理器基址 |
| LoongArch | r21，并镜像到 KS3 | tp 保存当前上下文 | 锚定当前上下文，tp 保存线程局部存储 |

最终可执行与可链接格式文件恰好含一个 `.percpu.template`、一个 `.percpu.init` 描述符表和一个 `.percpu.align` 表。someboot 或其他平台按该几何动态分配运行时区域，在最终地址初始化每个类型化对象，冻结布局后才绑定处理器。不存在已链接运行时别名，模板大小不能依赖对称多处理数量。链接边界只使用 `__PERCPU_*` 与 `__CPU_LOCAL_*`；x86 陷阱入口使用相对 `__CPU_LOCAL_TSS_OFFSET`。

精确初始化后的 `CpuAreaRef` 地址就是区域身份。最终映像不含处理器局部二进制接口版本、布局代数、标记或提供者特征外部函数接口。`CpuPin<'scope>` 检查实时处理器基址、前缀自指针、索引和当前头，并且不能逃逸保护。原子标量要求排除迁移；共享 `T: Sync` 还要求对象自身同步；可变局部对象要求在排除中断、重入和冲突远端访问后取得 `ExclusiveCpu`。处理器区域只能在目标处理器离线且原始目的区域独占时构造。

上下文切换发布顺序为：验证外出绑定，绑定下一稳定执行上下文头，准备全部可失败转移，提交选中来源，执行裸切换，在进入尾部解绑上一上下文头。中断关闭的 `CpuPin` 跨越整个序列。未提交准备令牌回滚下一绑定；前一绑定代数拒绝上下文重新绑定后的陈旧进入尾部。该代数是运行时并发保护，不是二进制接口版本。虚拟处理器退出必须在返回宿主 Rust 前恢复宿主寄存器契约；LoongArch KS4 与 KS5 保留为虚拟处理器暂存，AArch64 在调用 Rust 异常处理前恢复宿主 TPIDR_EL0。AArch64 把 SP_EL0 借给用户空间前，必须把唯一当前头保存到固定内核栈；处理器锚点镜像不是有效后备。

抢占入口返回绑定选定所有者的线性令牌。x86_64 使用处理器锚点；装载与存储体系结构使用当前上下文头。最后一个待退出深度保持为一，直到运行时取得逐处理器调度器接力棒。`cpu-local` 不能包含接力棒、任务待处理策略、运行时所有者标记或任何 `scheduler_*` 接口。处理器拥有抢占状态时，新进入上下文显式结束切换深度；暂停保护在另一处理器恢复时消费旧证明并接管目的处理器外出上下文留下的等价深度。上下文拥有状态时，令牌所有者跨迁移保持，新头从深度零开始。

调试时先确认类型化逐处理器布局已最终确定并冻结，再绑定处理器。次处理器同时检查体系结构寄存器及其定义镜像，例如 RISC-V `sscratch` 或 LoongArch KS3。第二个逐处理器当前上下文变量可能掩盖普通执行中的陈旧寄存器，却在陷阱或虚拟处理器退出时失败，因此不得作为后备。

RISC-V H 扩展的异常探测由 `ax_cpu::capability::has_hypervisor_extension` 维护。探测仅在固定 CSR 指令窗口借用 `sscratch`，正常路径和非法指令路径都必须在返回 Rust 前恢复原值，再恢复宿主向量和中断状态。检查迁移时运行 ArceOS `cpu/hypervisor-probe` 的 H 开启和关闭配置；ISA 字符串或 H 开启后的启动成功不能证明异常返回路径。宿主与客户机整数寄存器共用 `ax_cpu::registers::GeneralRegisters`，汇编偏移通过 `GprIndex::byte_offset` 获取。客户机入口位于 `axcpu/src/arch/riscv64/entry/guest.S`，在返回 Rust 前保存退出 CSR 并恢复宿主 FP、FCSR、TLS 和 scratch。ArceOS `cpu/guest-entry` 覆盖可信 VS 代码的两次进入与退出；Bare 翻译用例不能替代二阶段隔离和绑定生命周期验证。

排查 AxVM 客户机向量能力时，从最终 Guest DTB 的启用 CPU 节点开始核对。无 DTB 或无向量声明的客户机保留标量调度策略；向量客户机检查实际绑核的宿主设备树 ISA 与硬件探测 VLEN。AArch64 宿主次核初始化失败时，检查任务或独占核 IPI 的逐核结果。仅成功完成初始化的核进入 vCPU 候选，协调者会报告失败与超时。

## 最终映像运行模式

- Starry 使用原裸机目标，以 `build-std=core,alloc` 构建 `no_std`、`no_main` 位置无关可执行文件；对称多处理是构建能力，运行时处理器上限另行配置。最终文件必须为 `ET_DYN`，且没有 `PT_TLS`、`.tdata` 或 `.tbss`。
- Axvisor 保持标准库与 musl 位置无关可执行文件，并从 axruntime、axhal、`cpu-local`、axvm、axplat-dyn、somehal 到 someboot 显式选择完整线程局部存储链。AxVM 在每次客户机转换前后保存宿主内核线程局部存储值，并验证精确处理器区域。
- ArceOS 默认保留线程局部存储。用户空间构建使用同一体系结构寄存器保存 Linux 当前上下文，因此 `uspace + tls` 按 `uspace` 处理，`build.rs` 不输出 `kernel_tls` cfg，链接脚本也不启用内核 TLS。
- someboot 分别生成线程局部存储与无线程局部存储链接布局。可重定位直接映像应在多个加载偏移检查最终文件，只接受体系结构支持的相对重定位类型。

## AArch64 Axvisor 异常级 2 检查

- 若主核报告次核未到达 `alive`，先用 `cargo xtask arceos test qemu --arch aarch64 --test-group cpu --test-case arm-el2` 复现。在次核的物理入口跟踪 `init_mmu_secondary`，核对首次异常的 `ELR_EL2`、`FAR_EL2` 和 `SCTLR_EL2.M`。主核已将全局偏移表（GOT）重定位到内核虚拟地址，次核此时仍按物理地址执行。`assert_eq!` 可能让编译器在函数入口插入栈保护检查，导致次核在比较前就解引用 `__stack_chk_guard` 的虚拟地址。分页前用寄存器判断异常级，错误时直接停核，保留全局栈保护。
- `ax_cpu::virtualization::PerCpu` 替换当前物理处理器正在使用的 `VBAR_EL2` 时，先发布当前异常级宿主中断处理函数，再写入 `VBAR_EL2` 并执行指令同步屏障，随后更新 `HCR_EL2` 并再次执行指令同步屏障。否则异常可能观察到从未设计为同时生效的向量、处理函数和控制寄存器组合。当前异常级同步异常的内核恐慌报告至少包含 `ESR_EL2`、`FAR_EL2`、`ELR_EL2`、`SPSR_EL2` 和 `HCR_EL2`，以便把偶发宿主地址转换错误追溯到第一次无效访问，而不是只根据综合征分类。
- `axplat-dyn/hv` 同时启用 `somehal/hv` 和 `axplat-arch/hv`。AArch64 的 `ax_plat::arch::paging::KernelMmu` 在该模式选择 `ax_cpu::mmu::El2`，页表选择 `El2PagingMeta`，向量安装调用 `boot::El2::init_trap`。EL1 和 EL2 各用自己的页表项类型。
- 官方后端在安装主从处理器的本地区域前核对 `CurrentEL`。启用 `hv` 时检查 EL2，其他配置检查 EL1。EL2 启动交接须建立非 VHE 模式。若安装返回 `UnsupportedHostLevel`，先核对平台入口切换的异常级和 `axplat-arch/hv` 设置，再检查运行时向量或页表。
- 确认运行时报告 `EL: 2`，检查 `ax_plat::arch::paging::KernelMmu`、页表元数据与向量安装均选择 EL2，并在插桩驱动前验证 `ioremap` 后的设备访问。
- Axvisor QEMU 和板卡用例独占处理器数量契约。测试请求必须丢弃交互快照中的 `smp`，否则陈旧 `tmp/axbuild/.axvisor.toml` 会静默缩小宿主。Phytium 客户机分配逻辑处理器 2 时会退回处理器 0，并可能停在第一次虚拟定时中断，即使虚拟处理器切换本身正确。

## AArch64 客户机启动内存缓存发布

AxVM 的 `BootImagePlatform::make_guest_memory_visible()` 在客户机执行前发布宿主写入的镜像。宿主通过可缓存别名复制数据，而客户机可能先在 MMU/缓存关闭时修改重定位数据，随后才开启缓存；仅 Clean 会保留干净但陈旧的宿主缓存副本。因此加载器在独占镜像目标范围时使用 CleanAndInvalidate，并完成相应屏障。该操作负责启动内存的缓存交接，不替代运行期客户机缓存切换、共享内存或 DMA 的一致性协议。Linux KVM 对无 Stage-2 FWB 时非缓存写入与缓存旧副本的风险也有说明：[arm64 KVM 缓存维护](https://github.com/torvalds/linux/blob/master/arch/arm64/kvm/mmu.c)。

`MemoryBacking::allocate()` 对完整的零初始化 RAM 同样调用缓存发布钩子，且在 backing 发布给映射或客户机前完成。只清理镜像覆盖的页会遗漏客户机早期堆；客户机关闭缓存时复制到堆中的 DTB 可能被干净的旧零缓存遮蔽，启用 MMU 后 CPU 列表解析失败并回退到 CPU 0。不得等客户机已经运行或存在 DMA 写入时再对整个 backing 执行失效。

VM reset 和 stop/start 复用 RAM，分配时的发布不能覆盖上一轮运行留下的缓存。`Owner::prepare_run()` 在旧运行的 vCPU、设备生产者和 RAM 访问端口完全退休，且下一轮镜像与设备准备完成后，对 `PreparedMemoryLayout` 中 `needs_dealloc` 的私有 RAM 再次调用同一缓存交接钩子。必须把完整 RAM 交接放在准备流程末尾，避免后续准备访问重新填充缓存。该范围包括镜像文件之外的 BSS、早期堆和栈；不清零 RAM，不覆盖保留或共享区域，也不绕过直通设备的停止限制。已有 Starry 实板故障停在 MMU 入口最后一条日志，暂停后保存的 PC 实际位于早期 panic 的 WFI；panic 位置指向 `someboot::smp::initialize_percpu_layout()` 的初始化状态断言。复位验证必须确认新客户机 shell 及网络、文件读写恢复，不能只看宿主的 reset 成功提示。

早期启动停在 `Memory Map` 后时，先通过宿主暂停客户机并读取保存的 PC，区分 UART 轮询、异常和停机等待。运行时 CPU 本地状态尚未绑定时，panic 路径本身可能提前停机，串口没有 panic 文本不能证明未发生 panic。对照当前 MPIDR、CPU 元数据和保存的 DTB；在唯一客户机 CPU 已静默、DTB 不再写入且没有 DMA 写入时，比较失效缓存前后的 DTB 副本，以区分实际数据损坏与陈旧缓存。诊断插桩和缓存预读只能用于定位，正式测试前必须移除。

数据侧交接之后还有一次指令侧交接。镜像字节是客户机要执行的指令，而 D-cache 的 CleanAndInvalidate 不维护指令缓存：上一轮在同一宿主物理页执行过的处理器可能留下仍然有效的 I-cache 行，Stage-2 内存属性也不使其失效。`Aarch64Arch::prepare_entry()` 在镜像与设备准备、`bind_run` 成功后，且任何 vCPU 进入客户机之前执行一次 `ax_cpu::cache::flush_icache_all()`（`ic ialluis; dsb ish; isb`）。失效广播的覆盖范围仅限宿主 Inner Shareable 域：要覆盖该轮的所有 vCPU，允许它们运行的处理器必须处在该域内。客户机入口的异常返回提供远端处理器所需的 context synchronization。该步骤只说明启动镜像的交接顺序，不证明已分配未归还的旧页表根、域外处理器或真实 DIC/FWB 行为；不得把它下放到每次写入的通用发布钩子，也不以逐 vCPU 自旋或全局开关替代。QEMU 只覆盖该路径能否执行，不作为实板 I-cache 红绿证据。

遇到仅虚拟机启动不稳定、早期低地址 MMIO 错误或首次分配器初始化异常时，先核对镜像缓存发布以及实际进入阶段。对照必须保持客户机镜像与负载一致，不把带插桩或缺少宿主竞争负载的成功运行计入性能基准。

## 动态统一可扩展固件接口平台

Starry 的 x86_64 裸机产物是位置无关可执行映像，不带 QEMU 直接 ELF 加载所需的 Xen PVH note。若出现 `Error loading uncompressed kernel without PVH ELF Note`，说明尚未进入内核；随后出现的 shell check 未完成只是启动失败的结果。`apps/starry/mysql/qemu-x86_64*.toml`、`apps/starry/llvm22/qemu-x86_64.toml` 与 `apps/starry/memcached/qemu-x86_64.toml` 使用 `uefi = true`、`to_bin = true`，由项目运行器完成固件交接。该路径不使用 `-kernel`，因此也不能保留 QEMU 的 `-append` 参数；MySQL 配置由现有根文件系统发现机制选择唯一的 NVMe 根盘。不要通过调整 shell 成功匹配规则处理该加载错误。

将历史 Starry 应用迁入 `apps/starry` 时，同时核对当前 `qemu/system` 的装载方式。memcached 的 LoongArch 配置同样使用 `uefi = true`、`to_bin = true`，AArch64 与 RISC-V 保持直接二进制启动。应用只保留自身需要的 NVMe 和网络设备，避免继承无关的 USB 磁盘镜像依赖；协议测试必须在内核与服务启动后完成。

- 动态平台表示平台事实由 `someboot`、`somehal` 和 `axplat-dyn` 从固件或运行时发现，不表示可以省略体系结构特定页表、陷阱、定时器、中断和电源代码。
- 调试时分离页表阶段：`someboot` 负责启动页表和内存管理单元交接；`ax-cpu` 负责运行时第一阶段页表项与地址转换缓存；虚拟化组件负责第二阶段。三者可以使用 `page-table-generic` 执行通用操作，但该软件包不能选择活动体系结构。
- 先对齐 x86_64 动态路径中的固件磁盘布局、`to_bin`、闪存或 OVMF 和交接预期。
- 动态平台功能在 `ax-std`、`ax-runtime`、`ax-driver`、axvm 和操作系统软件包间保持一致。部分 `plat-dyn` 功能常能编译，却在设备或内存初始化后失败。
- 标准库或 musl 目标优先从已知 Rust 目标派生 JSON，再最小调整二进制接口、链接器、重定位和软浮点。`none-softfloat` 通过不能证明 musl 或标准库二进制接口正确。
- 优先使用运行时内存映射，少用板卡常量。`phys_to_virt` 等早期辅助函数必须适用于调用时所在阶段。

## someboot 启动顺序

审计早期启动时依次确认：

1. 入口保存固件参数，并在未初始化数据段清理或重定位破坏前记录。
2. `ExitBootServices` 前早期串口可用。
3. 取得固件内存映射，完成分类并转换为内核内存模型。EFI 地址转换前，以仍有效的固件地址保留系统表及其可达存储。转换后的高地址不能在内核页表建立前解引用。RISC-V 的 `uspace` 和 `hv` 使用非零直接映射偏移。
4. 地址转换辅助函数使用前，内核映像物理范围、加载偏移和高地址范围已经确定。
5. 页表或直接映射窗口覆盖当前代码、启动栈、页表、内核高地址、设备资源和启动数据。
6. 按当前阶段要求的地址形式安装陷阱向量。
7. 启用内存管理单元后执行所需屏障、地址转换缓存刷新和地址基准安全跳转。
8. 内存管理单元启用后控制台和内核恐慌路径仍可用。
9. 重定位后解析单一逐处理器模板和描述符表。
10. 动态分配运行时处理器区域和次处理器栈，每个类型化区域只初始化一次、冻结并通过体系结构处理器局部寄存器契约绑定。
11. 启动参数与页表对其他处理器可见后才释放次处理器。
12. someboot 的体系结构钩子负责唤醒传输。`somehal::power` 在调用前发布逐处理器 `KICKED`，等待次处理器在平台入口报告 `ALIVE`，再把该处理器释放为 `SHOULD_ONLINE`。握手状态由 `ax-percpu` 安装，与跳板记录及稍后的调度器在线状态各自独立。详见 `docs/design/someboot-secondary-cpu-startup.md`。

RISC-V 主核直接入口 `kernel_entry` 在目标启用 F 扩展时，先在汇编中开放
`sstatus.FS` 并清零 `fcsr`，再进入 Rust。Linux kexec 可以在 `FS=Off` 时交接，
而 RV64GC 早期 Rust（包括内存图的大小格式化）可在运行时初始化前执行浮点指令。
冷启动通过不能证明这项入口契约。主 CI 通过 `boot/someboot/tests/direct_boot_handoff_contract.rs`
的反汇编契约测试验证 `kernel_entry` 在进入 Rust 前完成 `sstatus.FS` 使能与 `fcsr` 清零；需要端到端手工验证 Linux kexec 交接时，使用 [apps/starry/linux-kexec](../../../../apps/starry/linux-kexec/README.md)。

### 启动资源和逐处理器状态的所有权

启动主核直接从固件枚举 CPU，将每核区域的物理区间和数量保存在 `BootCell` 中。命令行、内存图、启动页表和固件载荷同样由启动主核写入，读取方开始并发访问后保持只读。平台入口取得同步前的资源池和早期控制台，运行时的分配和控制台访问由 `somehal` 持有同步状态。

排查外部初始内存文件系统归还时，先区分 `mem::complete_boot_takeover()` 在分配器初始化前释放的旧阶段内存和解包后的归档页。归档页移交有三种终态：待移交只由唯一的 `InitramfsReclaim` 凭证持有，尚未提交时 `reclaimed_initramfs()` 返回 `None`；分配器返回非零管理量后，`complete()` 一次性消费凭证，退役原资源池分配成功才记录 `Transferred` 回执（区间与管理量）并使 `reclaimed_initramfs()` 返回该区间；退役时发现先前已验证的分配记录缺失属于不可恢复的内部不变量失败，返回错误且不记录终态或成功回执，启动方不得继续。整段留在接收方保留容量内时，`from_pages()` 退役原分配并记录 `ReturnedToPool`，公开回执仍为 `None`；`archive_tail()` 或该退役操作发现记录缺失同样按内部不变量失败中止，不记录 `Retained`。分配器拒绝、`retain()` 或丢弃凭证记录 `Retained`，原资源池分配保持存活且不退役。该启动阶段只尝试一次，不重试，也没有从存活资源池记录重建凭证的入口；保留记录用于追踪归属、阻止复用并作为存活分配进入下一次交接，不是重试凭证。若日志显示 `host initramfs pages retained`，检查保留容量、分配记录和分配器错误，不要把这些页再次加入堆。`host initramfs returned to resource arena` 表示整段已归还资源池但未向普通分配器发布回执；`host initramfs reclaimed` 记录管理量与转移区间大小。验证边界必须区分：somehal 宿主测试以真实 `BootResourceArena` 夹具验证资源池归还、普通分配器接纳后的退役与回执、拒收后保留及已验证记录缺失时不发布终态；隔离的 buddy-slab 分配器测试只证明分配器接纳后能重新分配和复用；QEMU axloader 交接用例的 `HANDOFF_INITRAMFS_RECLAIM_PASSED` 证明该 QEMU 路径的真实接管和写读；EFI 固件路径尚未通过，这些结果都不能标为 EFI 固件验证。

主核跳转到 `__someboot_main` 后，`somehal` 使用预留区域直接调用 `ax_percpu::initialize_layout()`，随后 someboot 冻结逐处理器数量和启动记录。在启动任何次核前，主核补齐 `PerCpuMeta` 的页表根并清理对应记录的缓存。次核读取物理启动记录并开启分页，从 `__someboot_secondary` 进入 somehal 的握手，再绑定逐处理器区域和内核页表。

使用动态平台的最终二进制以 `#[platform::export]` 选择板级实现，以 `#[axplat_dyn::primary_cpu]` 和 `#[axplat_dyn::secondary_cpu]` 接入启动入口。核对主次核的 `Kernel<Machine>` 使用相同的已导出装配，检查最终镜像中的 `__someboot_main` 和启用对称多处理时的 `__somehal_secondary` 各有一份。主核回调接收 `ax_plat::boot::PrimaryBoot`，次核回调接收 `SecondaryBoot`。动态平台未启用对称多处理时可省略次核回调。动态平台继续负责移交早期控制台、启动资源和启动内存，完成后才调用主核回调。内核通过 `ax_plat::boot` 查询启动信息和领取初始内存文件系统，通过 `ax_plat::mem` 查询启动栈与内存映射。资源池操作保留在动态平台，由需要装载下一阶段的二进制显式调用。

主核和从核凭证都绑定到创建凭证的处理器。排查早期停顿时，先核对本地存储与逻辑编号，再检查异常向量和 `InitIf` 早期钩子返回时的计数器读数。运行时此时在本地中断关闭的条件下调用一次 `ax_time::init_scheduler_clock`。平台只负责开启硬件计数器。不要在平台重复初始化调度时钟，或在后期钩子中提前开放中断。

### 从启动页表切换到运行期页表

排查切换后首条指令、栈或逐处理器数据访问失败时，对照
[someboot 的选定布局](../../../../boot/someboot/src/mem/layout.rs)、
[动态平台内存图](../../../../platforms/axplat-dyn/src/mem.rs) 和
[ax-mm 的接管流程](../../../../components/memory/ax-mm/src/boot.rs)。
`virtual_address_space().kernel()` 只描述页表管理的地址范围，不能据此继承整个内核半区。
`axplat-dyn` 在原有 `RESERVED` 和权限标志上保留 `KERNEL_IMAGE` 与 `PER_CPU` 用途。
逐核区包含启动栈和本地数据，默认可读写、不可执行。`mem-stage1-transition` 在换表后逐页核对这些权限，LoongArch 的硬件直映窗口不参与页表检查。
`phys_to_virt` 根据同一份启动布局选择最终地址。无需另存一份布局或猜测固定偏移。

| 架构 | 接管时核对 | 仍由启动层或硬件维护 |
| --- | --- | --- |
| [RISC-V](../../../../boot/someboot/src/arch/riscv64/paging.rs) | 镜像和逐核直映，按实际 RAM 段建表 | 跨越分页切换的低地址别名 |
| [x86_64](../../../../boot/someboot/src/arch/x86_64/paging.rs) | 高地址镜像、逐核直映和共享根目录 | 次核进入正式页表前的跳板映射 |
| [AArch64](../../../../boot/someboot/src/arch/aarch64/paging/mod.rs) | 镜像、独立逐核别名以及当前异常级使用的内核范围 | 过渡期的低地址视图 |
| [LoongArch](../../../../boot/someboot/src/arch/loongarch64/paging.rs) | 通过页表访问的镜像 | DMW 覆盖的 RAM 和逐核区不写入页表 |

主核在旧表上构建私有新表。普通 RAM、设备和 EFI 运行时区域按内存图重建。
`NO_MAP` 物理区间向外取整到整页，先从重建范围扣除，与关键页相交则终止接管。
只有内核镜像和页表覆盖的逐核区可以补齐缺页。整根复制要求允许范围覆盖完整根项且目标为空，
其余情况按区间补叶项。准备共享根目录后，沿两张表中较小的叶项边界逐段核对关键页物理地址，
并按运行期要求核对新表权限。成功才发布、切根和刷新。失败时保留旧根，释放私有页表帧，
不释放映射的数据页，不向其他处理器发起新表的解除映射请求。

通用复制接口允许错误前已有部分写入。未挂接子树直接回收，已挂接子树归目标表所有。
可见改动在成功和错误返回前都按页表元数据的既有契约刷新，不能据此推断远端处理器已确认。
用 `page-table-generic` 的 `copy` 测试核对分配失败与回收，另启用 `copy-from` 核对借用关系。
`ax-mm` 宿主测试覆盖跨根、权限和禁区。四架构实际换表沿用 ArceOS Rust 的
`mem-stage1-transition`，用户地址空间另用 Starry 的 `qemu/host-initramfs`。

### 早期串口的资源登记与重定位

K3 的早期串口需要跨启动与正式页表继续输出。只在 RISC-V 页表里补映射会遗漏后续内核页表，
切换后重新发现并打开串口会重置 FIFO 和线路状态。这里复用启动内存图登记设备页，
并把已打开的串口交给现有的 `BootConsole`。设备页随平台内存资源进入正式页表，
切换完成后只更新同一设备的地址，运行时继续走现有所有权交接。

`plan_console_memory()` 根据启动来源描述和资源清单确定控制台。原生 EFI 在退出启动服务前借用包含候选 UART 的内存清单做映射预检，通过后才提交 UART 区间。退出后由 `execute_primary()` 打开选定的 UART。
显式 `earlycon=` 优先。固件自动发现与 `rdrive_setup()` 使用同一固件来源，有 DTB 时
读取 `/chosen/stdout-path`，缺少标准属性时兼容 `linux,stdout-path`。只有 ACPI 时读取 SPCR。
固件未指定串口时尝试架构默认输出。x86 自动发现的固件串口描述无效、资源预检失败或
打开失败时，使用固定 COM1（PIO `0x3f8`）输出原始诊断。显式 `earlycon=`
选择失败或其他架构的固件串口失败时，保留当前可用的输出。RISC-V 没有显式且有效的
UART 选择时沿用 SBI。空的 `earlycon` 允许自动发现，未知 I/O 模式按无效的显式串口处理。
PL011 命令行接受原有的 MMIO 写法，寄存器布局由 PL011 驱动确定。
SPCR 的基地址为零时视为固件关闭串口重定向，即使 GAS 仍保留地址空间和访问宽度。
命令行选址适用于 ACPI 和 DTB 启动。直接启动、继承交接和原生 EFI 均在资源与映射预检通过后提交 UART 区间。接管后若初始化失败，保留已验证的区间，RISC-V 保持 SBI 输出。设备树父总线的
地址转换必须覆盖驱动会访问的整个寄存器区间。命令行地址与 RAM 重叠时还需要
匹配的固件设备描述。

`BootConsole` 保存选中的设备和串口的驱动状态。页表以入口传入的物理区间建立
设备映射，登记的 MMIO 也经动态平台内存图进入正式内核页表。AArch64 没有 DTB
RAM 描述时，`setup_page_table()` 从启动内存图映射当前内核、栈和保留的固件表，
使纯 ACPI 启动能够切换页表。主核在安装页表或
重置重定位前进入 `Relocating`，日志和同步异常诊断都跳过 UART。
最终入口完成映射切换、重定位和架构屏障后，独占更新 PL011 或 NS16550 的
寄存器地址，保留驱动的 RX/TX 状态，不访问寄存器或再次初始化 FIFO。
`Ready` 恢复主核输出，公共入口随后打印 `MMU ok...`。somehal 在运行时入口接收设备并提供同步。

### RISC-V UEFI 内核接管

axloader 验证和装载 ELF，并在启动服务仍可用时调用 `efi_pe_entry`。
`arch::riscv64::efi` 保存固件 ABI 状态，获取真实 boot hart，使用
`FirmwareBootContext` 持有本次 EFI 入口的服务访问权。EFI 侧负责交付 UEFI
内存图、加载选项与 Linux LoadFile2 载荷，内核侧负责逐核布局、Sv39 建表和
控制台接管。将加载器转换成 SBI 调用方会把退出服务和启动内存图准备转移到
每一个加载器。RISC-V 先校验 EFI 配置表中的必需设备树，再与其他架构共用
载荷准备、静态资源准备、退出前失败回收和退出循环。RISC-V 在同一张候选内存图上
完成 Sv39 地址范围和页表预算预检。

`boot/efi-boot` 提供 EFI 启动服务上下文、协议借用、配置表、载荷读取、
运行时服务和镜像调用 ABI。其 `publish` 模块向 UEFI 加载器提供 LoadOptions、
Linux LoadFile2 与退出通知。someboot 的 `source::efi` 把这些能力接入内核，
集中管理控制台、载荷、内存图、退出启动服务和运行时映射。各架构的 EFI 入口、
链接符号和重定位放在对应的 `arch/*/efi` 模块。AArch64 在该模块内检查
退出启动服务前后的异常级，再进入内核的异常级切换流程。LoongArch 在该模块内
识别原生启动或继承交接，继承路径直接恢复资源和运行时系统表。
`handoff` 持有 TGOSKits 自己的交接记录、资源描述与回滚顺序。
RISC-V、AArch64 和 x86_64 的原生 EFI 入口共用交接记录的错误转换，旧版记录返回
`EFI_UNSUPPORTED`，损坏的记录返回 `EFI_COMPROMISED_DATA`。
退出前由 someboot 停用固件控制台并校验内核映射，退出后接管中断及页表。
`FirmwareBootContext::exit_validated()` 在预检成功后提交同一张图的 key。
第一次调用 `ExitBootServices` 前的错误允许释放临时 EFI 页并恢复固件上下文。
若已经调用过退出服务，固件可能处于部分停用状态。此时仅刷新内存图并校验新 key，
重试耗尽或遇到其他错误时重置。退出成功后，运行时上下文保留系统表和最终内存图，
RISC-V 确定运行时地址并接管 SBI 或 UART。此入口要求 S-mode、EFI 恒等映射、
有效设备树与 RISC-V Boot Protocol。非零直接映射偏移需要固件支持运行时地址转换。

RISC-V 构造 `SetVirtualAddressMap` 参数时，以最终 EFI 内存图中每个描述符的 `EFI_MEMORY_RUNTIME` 属性选择条目。RISC-V 在退出启动服务前核对运行时 MMIO 和端口空间的设备类型、地址冲突、`no-map` 排除区及页表帧预算。退出成功后以同一次内存图创建可读写、不可执行的设备映射，普通 MMIO 留给设备驱动。对选中的 MMIO 和 MMIO 端口空间使用设备地址映射，其他条目使用内存地址映射。保留固件描述符的步长与扩展字段，并从可分配 RAM 和可回收 initramfs 中排除运行时页。

RISC-V 退出 Boot Services 前核对最终内存图。读取 EFI 描述符时先按 4 KiB 页校验页数和物理末地址；页数换算或末地址溢出时返回 `EFI_COMPROMISED_DATA`。Sv39 的每段映射必须完整落在同一规范地址半区，预检和实际建表共用这项检查。平坦地址配置若能恒等访问系统表及全部运行时区域，可继续使用物理运行时地址；需要地址转换时先检查固件 `EFI_RT_PROPERTIES_TABLE` 的支持位。RISC-V 的内核恒等映射和独立 KImage 映射均按实际占用页校验。链接地址与装载地址不同时，独立映射也只覆盖映像实际占用的页，保留随后可能属于设备或 `no-map` 的页。ESP 回退文件缺失可继续启动；设备和卷错误应在交接前返回加载器。

RISC-V EFI 在退出启动服务前确认启动 hart 对应逻辑 CPU 0；没有固件拓扑时，单核回退使用实际启动 hart ID。入口切换私有栈时短暂屏蔽中断，调用固件启动服务时启用 SIE，保留固件陷阱向量和 sscratch。退出服务成功后立即屏蔽本地中断，并使用 PC 相对地址把 stvec 指向内核的启动异常向量，再写入内核 sscratch。进入链接虚址后重新安装虚址形式的 stvec。退出前核对内核和逐处理器虚址与 RAM 映射的区间；映像装载地址偏离平坦链接地址时，链接地址可能已被 RAM 的恒等映射占用。启动服务仍可用时，载荷或静态资源准备失败应通过原 `FirmwareBootContext` 释放此前取得的 EFI 页，并将错误返回加载器。每次预检以该次原始 EFI 描述符核对 `earlycon` 的设备所有权。确认的 UART 页先记入候选内存图，再计算拆分后的 RAM 映射和 UART 别名的页表预算。UART 映射无法放入预算时，在退出服务前回退到保留原内存图的 SBI 方案。退出后才访问已选设备，实际建表消费已验证的映射序列。

使用 `cargo xtask axloader test qemu --target riscv64-unknown-uefi` 复现
`.github/ci/checks/boot.toml` 中的 `test-axloader-riscv64-efi`。
默认使用 ostool 缓存的 RISC-V EDK II，可成对传入 `--firmware-code` 和
`--firmware-vars` 复核其他固件。若内核在解析固件设备树时返回
`EFI_COMPROMISED_DATA`，在 `efi_pe_entry` 对照 `sp` 与设备树物理范围。
部分固件的启动栈紧邻设备树。axloader 自重定位后切到映像内的 128 KiB 栈，
仅在返回固件时恢复原栈。
两个内核的构建配置位于 `boot/axloader/test-payloads/`，
由 axloader 测试入口读取 ArceOS 构建返回的 ELF 路径。
EDK II 从 ESP 加载 `EFI/BOOT/BOOTRISCV64.EFI`，axloader 读取同目录下的
`kernel.elf`。检查各运行目录的 `serial.log`，对照 `elf_loaded` 与内核
`VM Load`。平坦地址用例须看到零装载偏移、命令行、启动资源和 initramfs
验证通过并进入应用。高地址用例根据固件实际分配的物理地址核对非零偏移、
UART 的恒等映射与直接映射，以及切换页表后调用 `GetTime` 得到的
`UEFI_RUNTIME_SERVICES_PASSED`。重定位拒绝用例将写入目标指向内核私有启动栈。
须先看到内核返回 `kernel_entry_returned: LOAD_ERROR`，随后由固件报告
`Load Error` 并执行关机脚本。装载器解析 ELF 失败不算验证了内核拒绝路径。

预检前采集平台资源。x86_64 从 APIC 寄存器确定 LAPIC 地址，LoongArch 记录原生 EFI
栈的恒等映射区间。固定保留区只裁剪可用 RAM，设备窗口检查固件归属和排除页。
若退出时 map key 失效，先丢弃旧计划和串口候选，再申请工作区。
`MappingPlanBusy` 表示上一份计划尚未释放，检查重试前的 `drop` 顺序。
执行阶段先登记 DTB 副本和逐核区域，再用冻结的请求建表。检查
`finish_table_allocation()` 在切换页表前只登记 `ram::used_range()`，预算尾部仍为 `Free`。
建表失败时检查页表预算与索引冲突。串口硬件初始化失败时按各架构的后备策略处理。

若 axloader 在 `elf_loaded` 之前拒绝 RISC-V 或 LoongArch64 内核，先确认
`efi_pe_entry` 落在可执行段的文件数据内，再检查 `__rela_dyn_begin` 到
`__rela_dyn_end` 的范围。以装载段的文件偏移和虚址核对 RELA 节，确保每个装入
内存的节都对应表内完整的 ELF64 RELA 记录。保留符号表，避免使用 `--strip-all`。

排查 EFI 表访问故障时，在每次退出服务前核对系统表与运行时服务表的完整范围。
以选定的 `RuntimeAddressing` 检查跨描述符边界的物理归属、`no-map` 排除页和最终地址翻译。
沿 MAT 细分区间，逐段比对冻结请求的 `PteConfig.cache`、读写和执行权限与清单的 `MemoryMapping`。
配置表数组仍需保留，原始 DTB 在切换前复制。x86_64 的运行时地址采用最终高地址别名。
LoongArch 只检查 DMW 段的覆盖范围、缓存类型及 PLV0 访问权限。

x86_64 多核启动在保留低地址 RAM 之前，从可写的普通空闲 RAM 认领
`[0x8000, 0x9000)`。串口内存清单应显示该页为 `Boot`，四核测试还需验证三个次核的初始化日志。
固件原有的 `Reserved` 页不允许用作跳板。单核不认领此页。
次核跳板通过 32 位寄存器加载 CR3。多核启动时核对 `BootAllocations.tables.start`，
它是放置 DTB 副本和逐核区后的根页表物理地址，必须小于 4 GiB。
根页可位于 `0xffff_f000`，下级页表可以跨过 4 GiB 边界。

预检要求 EFI 加载的 initramfs 整页范围连续由非运行时 LoaderData 覆盖。EFI 可以为这次分配中的相邻页报告不同属性，覆盖检查跨描述符进行。

RISC-V 在每次退出预检中解析 EFI Runtime 描述符的缓存能力。运行时 RAM 支持 WB 时采用普通 RAM 映射；仅支持 UC 时需要 T-Head MAE 的不可缓存 RAM 映射。运行时 MMIO 保持不可缓存设备映射。若固件只提供当前页表无法表达的缓存属性，预检返回 EFI_UNSUPPORTED。运行时 RAM 使用 FirmwareRuntime 表达归属，MemoryMapping 持有缓存和访问权限。RISC-V 的恒等映射、直接映射和正式页表消费同一属性，预检调用 `visit_boot_mappings()` 生成请求，建表按 `MappingPlan` 中保存的顺序安装映射。构建 T-Head 平台时启用 axplat-dyn/thead-mae，使两套页表使用同一种 PTE 编码。

`GetMemoryMap()` 广告运行时区域的缓存与保护能力。运行时 RAM 只按 EFI Memory Attributes Table（MAT）的 RO、XP 设置逐页权限。没有 MAT 条目覆盖的运行时描述符使用可读、可写、可执行的兼容映射。设备窗口可读写并保持页表的不可执行策略。

只从根节点的直接子节点定位 `/reserved-memory`。其他路径可以使用同名节点。
FDT 静态 `reg` 中长度为零的元组是空占位，不占用 RAM；非空元组仍校验长度、溢出并按页保护。
内存保留块中非终止的零长度 `memreserve` 同样跳过，但须继续读取后续非空条目；
只有地址和大小同时为零才终止，接收端的结构预校验和实际保留使用相同规则。
`reserve_static_memory()` 先检查设备树的完整结构，再按地址合并 `memreserve` 和静态 `reg`，
并与已有内存图合并，容量以最终描述符计。`no-map` 排除区仍独立检查，普通保留区不会把相邻的
排除区之间的地址变成 `no-map` 页。统一内存清单记录完整的 `no-map` 区间，包括原始清单的空洞，使平台固定 RAM 和 MMIO 补齐条目时保留这些排除区。
检查运行期物理内存清单时，一段 RAM 中的 128 个独立排除区可留下 129 个片段。
`axplat-dyn` 和 `ax-runtime` 的容量按裁剪后的内存图及平台固定 RAM、MMIO 边界计算。
直接启动的 `/memory/reg` 同样可能包含 U-Boot 未使用的 RAM bank，
`append_fdt_ram()` 通过 `fdt_ram()` 读取内存段，跳过空范围和溢出的区间；
启动内存规划在建立页表前扣除 `no-map` 页。
停在 `Mapping early memory regions...` 且没有首个 RAM 映射时，检查该阶段是否因
空 bank 拒绝而提前 panic；QEMU 会重写传入 DTB 的内存节点，复现时须在内核入口
确认实际 `reg` 内容。

`NoMapRegions::current()` 只解析排除区，不能提前要求固件传入的 DTB 自身可映射：
U-Boot 可能把它放在 framebuffer 的 `no-map` 区内。启动规划先校验并预留 RAM 副本的区间，
`fdt::save_fdt()` 按该区间复制输入并发布新地址。随后初始化页表分配器并建立内核页表。
必须保留原有 `no-map` 排除，不能通过删除保留区来兼容启动。

Axvisor 中最后可见的 `Setting up table registers...` 或部分 `MMU Entry point...`
不证明 guest 停在 MMU 指令。虚拟 UART 可能保留尚未输出的字节，guest 却已进入
post-MMU 的重复控制台 setup。停顿时同时采样 saved guest PC、调用者、
vCPU entry/exit 增量和 FR/CR：若 PC 在重定位后的 `Pl011::open()`，FR 含
BUSY/TXFF，且 entry/exit 仍增长，先核对重复初始化及发送使能状态。
旧驱动若先清 UARTEN 再等 BUSY，会让保留 FIFO 失去前进条件；有界轮询的
每次 FR 读取又会产生一次 MMIO 退出，固定循环预算并不意味着启动延迟很短。

真正的初始化或线路重配置仍遵守 drain-before-disable；该修复不等于允许
地址重绑重新初始化硬件。不要通过增加 timeout、丢弃输出或降低 vCPU 负载
处理这一所有权错误，也不要在 SCTLR.M 开启到重定位之间新增串口探针。

## AArch64 与 RISC-V 64 Linux Image 装载范围

AArch64 与 RISC-V 64 的 `_head` 都必须用 `__kernel_code_end - _head` 填写 Linux `Image` 头的 `image_size`，让内核段覆盖 `.bss`、CPU0 启动栈和页对齐末端。Linux `kexec_file_load` 以及遵循 AArch64/RISC-V Image 引导协议的装载器会把 initrd / DTB 放在 `kernel + image_size` 之后；若该字段像旧基线一样止于 `__kernel_load_end`（`_edata`），initrd 或 DTB 会落入新内核的 BSS 或启动栈，在清零 `.bss` 或建立内存图时发生冲突。`__kernel_code_end` 由 `boot/someboot/src/ld/bss.ld` 在 `.bss` 的 CPU0 栈和页对齐之后定义，字段分别位于 `boot/someboot/src/arch/aarch64/head.rs` 与 `boot/someboot/src/arch/riscv64/entry.rs`，分别与 Linux AArch64 `_end - _text` 及 RISC-V `_end - _start` 内核大小约定一致。主 CI 通过 `boot/someboot/tests/direct_boot_handoff_contract.rs` 与 `tools/axbuild/src/starry/build.rs` 中的 `validate_aarch64_image_artifact()` / `validate_riscv_image_artifact()` 自动校验该头部契约。

## GICv3 ITS 挂起表

`somehal::arch::gic::its::GicItsProvider::new` 必须为每个 redistributor 分配独立且按 64 KiB 对齐的 LPI pending table。`GICR_PENDBASER` 只保存物理地址位 `[51:16]`；即使 16 位 INTID 只需要 8 KiB 位图，也不能采用 8 KiB 步长。只对齐整个分配会让多个 CPU 的挂起表地址被截断为同一地址。按 [Linux v7.1 的 `LPI_PENDBASE_SZ`](https://github.com/torvalds/linux/blob/v7.1/drivers/irqchip/irq-gic-v3-its.c) 将每张表向上对齐，并检查总分配长度的乘法溢出。

SMP4、ITS、NVMe 测试停滞时，先采样各核调用栈和实际中断标识，再从当前设备树或 `PRIMARY_GICR_PHYS_BASE` 确认 redistributor 地址，读取各核 `GICR_PENDBASER` 的地址字段。所有地址必须独立；不能仅凭分配指针不同或某次完整套件通过就认定正确。保留原来的测试配置，不通过改用 GICv2、关闭 ITS 或改成单核绕过缺陷。

## RISC-V 扁平设备树多处理器

- 只枚举固件标为可用的处理器节点。没有 `status` 表示可用，`okay` 或 `ok` 表示可用，`disabled` 必须跳过。
- 扁平设备树 `reg` 硬件线程标识保持为固件处理器标识，再单独映射到连续逻辑标识。VisionFive2 的 `cpu@0` 是禁用的 S7 管理硬件线程，可用 U74 为 `cpu@1` 到 `cpu@4`；完整启动应从硬件线程 1 开始并拉起 2 到 4，不能退成单处理器。
- 释放次处理器时板卡陷入，修改 `max_cpu_num` 前先输出启动设备树的 `/cpus`。禁用或非操作系统处理器节点常导致 `cpu_on` 选择错误硬件线程。

## LoongArch EFI 继承记录的运行时内存

原生 EFI 入口在 `SetVirtualAddressMap` 成功后通过内核 DMW 发布 EFI 系统表，并归一化仍有效的表存储指针。EFI 函数入口沿用固件转换所得地址。Starry 的 LoongArch `qemu/openrc` 在内核初始化时调用 EFI `GetTime`，可用于验证离开固件恒等映射后仍能读取运行时服务表。

LoongArch 固件通过硬件 DMW 访问缓存 RAM 和设备窗口。DMW 按窗口选择缓存类型和特权级，访问时绕过页表。清单中的 RO、XP 和 `no-map` 约束软件创建的映射与分配，无法为整个 DMW 提供逐页访问保护。发布 v5 继承记录时，将缓存固件运行时 RAM 编码为 `RESERVED`，将设备窗口编码为 `MMIO`。两类区间继续排除在回收分配之外。接收端通过保留的 DTB 重新应用 `no-map`。排查 `efi_handoff_seal_failed` 时，在串口按顺序确认 `ready_to_handoff`、`runtime_handoff_devices_stopped` 和目标内核输出，并检查运行时描述符能否保留原有 DMW 缓存策略。

## Banana Pi BPI-SM10（K3）

BPI-SM10 使用 SpacemiT K3。早期启动和运行时使用同一个 XScale UART，运行时的外部中断经 APLIC 和 IMSIC 投递。

### RISC-V 早期串口

K3 的 XScale UART 可通过 `earlycon=xscale,mmio32,0xd4017000` 选择。设备树中
`reg-shift` 指定寄存器间距的二进制位移，`reg-io-width` 指定每次访问的字节数。
8250 系列（含 DesignWare）以设备树资源起点加 `reg-offset` 作为寄存器窗口起点。
父总线声明 `#size-cells = <0>` 且偏移为零时，使用所选寄存器布局需要的最小窗口；
有长度字段时，扣除偏移后的资源必须覆盖整个窗口。
RISC-V 上，`earlycon=uart8250,<addr>` 沿用 SBI 控制台。标准 8250 的直接访问
需要指定寄存器布局，例如 QEMU virt 使用 `earlycon=uart8250,mmio,0x10000000`。
AArch64 和 LoongArch 的 8250 命令行简写沿用四字节间距和单字节访问。
RISC-V 先用 SBI 输出。启动主核在内核映像和固件保留区登记后、启动分配前校验候选 UART，
通过整页归属及容量检查后才首次访问寄存器。若 `/memory` 把 UART 页列为可用 RAM，
只有已启用的 UART 节点能用完整的 `reg`、`ranges` 转换和匹配的寄存器布局确认设备。
缺少 `ranges` 无法确认物理窗口，显式空 `ranges` 表示恒等转换。FDT blob、
原始 reservation、`reserved-memory` 每个区间与候选页的交集均受保护。
核查冲突回退时，可在 QEMU 监测候选寄存器地址，包括误指内核映像大页对齐补齐区的情况，
应观察到零次串口写入。仅在 RISC-V 的 stdout-path 指定 PL011 时，早期输出继续使用 SBI。

在同一次 BPI-SM10 实板启动中依次核对 `EARLY_UART_SELECTED phys=0xd4017000` 的
XScale 布局、分配前内存图中的 MMIO 页、实际 `Console` 页表映射、
`EARLY_UART_REBOUND`、正式页表启用后的平台设备初始化和 `Hello, world!`。
`EARLY_UART_INIT_FAILED`、`EARLY_UART_RELOCATION_FAILED` 和回退输出都表示指定 UART
未通过验证。驱动在重绑期间保留状态，只更新寄存器地址。重新初始化 FIFO 会丢失尚未发出的字符。

```bash
cargo xtask arceos board -p arceos-helloworld --arch riscv64 --smp 1 \
  --board-type BananaPi-K3 --board-config "$K3_BOARD_CONFIG"
cargo xtask arceos test qemu --arch riscv64 --test-group cpu --test-case riscv-nofault
```

在板卡配置中使用 `earlycon=xscale,mmio32,0xd4017000`，应用构建日志级别设为 `Info`，
以便观察正式页表安装后的平台日志。QEMU 用例断言 NS16550 重绑到实际使用的高地址别名。

### SBI 直接启动的 initramfs 布局

若串口报告 `invalid direct boot initramfs` 和 `required mapping overlaps FDT no-map pages`，
将诊断中的物理区间与 U-Boot 的 `Loading Ramdisk to` 和实际下发的设备树对照。
即使应用没有指定 initramfs，构建工具也可能附带内核符号归档。

当板卡服务提供的设备树用 `starry-dma-limit@200000000` 排除
`[0x200000000, 0x300000000)` 时，可在本次板测配置的顶层设置
`uboot_cmd = ["setenv initrd_high 0x200000000"]`，将归档放到排除区以下。
核对归档的完整页范围位于可用 RAM，再检查 UART 重绑和应用输出。
这个上限只适用于上述设备树布局，无需写入板卡的持久环境。UEFI 交接不使用此参数。

### 监管者中断控制器与运行时串口

K3 在 SBI 之上使用监管者 APLIC 的 MSI 模式。somehal 从 IMSIC 的
`interrupts-extended`、`reg` 和索引属性解析每个逻辑 CPU 的监管者文件，再解析
APLIC 的 `msi-parent`。固件负责机器态 APLIC 和 MSI 地址寄存器。

启动时发布一个监管者外部中断后端，每个 hart 先初始化自己的 PLIC context 或
IMSIC 文件，再打开外部中断输入。中断入口按已选后端完成一次领取。APLIC 固定预留
`1..=min(num_sources,num_ids)` 的 EIID，通过同一份路由把 EIID 还原成 APLIC 来源，
再交给 IRQ 框架。发布后端前回读 `DOMAINCFG.DM`。EIID 预留范围只规定编号映射，
配置某个来源时还需回读触发模式和 MSI 目标，确认监管者控制器接受了配置后才允许启用。
硬件拒绝配置时保持屏蔽，并保留具体的触发模式和目标供下次启用时重试。
完成电平中断后重新采样来源。关闭来源无法撤回已发送的 MSI，首次
启用后固定目标 hart 和触发方式。PLIC 在原 context 完成领取的中断，继续支持延期完成。

运行时 XScale 绑定复用早期 UART 的寄存器布局和接收超时行为。时钟优先取非零的
`clock-frequency`、core 时钟提供者和固定时钟。没有已知输入时钟时保留固件分频。
串口探测只读取固件描述。运行时核对实际寄存器地址并取得独占所有权后，才读取 FIFO
状态并接管同一台 UART。独立启动 UART 时，`startup()` 按固件波特率提示或默认
115200、8-N-1 配置线路。

### Starry 原生启动

`tests/system/starry/board/bananapi-k3/boot/board-bananapi-k3.toml` 省略 `dtb_file`，由
`ostool-server` 提供租用板卡的设备树。服务端的 BPI-SM10 设备树应保留 16 核拓扑，
UART0 节点 `/soc/serial@d4017000` 的 `interrupts = <42 4>`（电平高），
`interrupt-parent` 指向 `0xe0804000` 的监管者 APLIC。

从仓库根目录拉取 RISC-V BusyBox 内存根。显式指定解压目录以匹配用例的
`initramfs` 路径，切换 Cargo 构建目录后仍可复用。FIT 通过 `rdinit=/init`
进入交互 shell。BusyBox 的 `/init` 会重新挂载 sysfs，遮住内核预先挂载的 debugfs。
若 `/sys/kernel/debug/serial_irq` 不可读，测例会先挂载 debugfs，再用
`/bin/busybox awk` 核对四次短输入前后的串口接收中断计数。

```bash
cargo xtask image pull initramfs-riscv64-busybox.cpio.gz --extract-dir target/axbuild/images
cargo xtask starry test board --board bananapi-k3 --list
cargo xtask starry test board --board bananapi-k3 --server <板卡服务地址> --port <端口>
```

板卡配置依次核对早期 UART 重绑、监管者 IMSIC/APLIC 注册、`ttyS0` 中断式运行时串口启动、
串口接收 shell 命令、RISC-V 用户程序运行及 16 个在线 CPU。

## RK3576 ROCK 4D 板卡

维护中的 ROCK 4D 使用仓库设备树和能通过板卡运行器加载 Starry 映像及设备树的 U-Boot 固件。固件必须实现设备树声明的 PSCI 1.0 `smc`，否则即使映像和处理器拓扑正确也无法释放次处理器。

- 使用 `platforms/axplat-dyn/boards/rock-4d/hardware/starry.dtb`，根兼容为 `radxa,rock-4d` 和 `rockchip,rk3576`。不得静默换成其他 RK3576 板卡的 U-Boot 驻留设备树。
- 控制台为 `serial0`，UART0 地址 `0x2ad4_0000`，波特率 1,500,000，8-N-1。本地模板 `platforms/axplat-dyn/boards/rock-4d/boot/rock-4d-uboot.toml` 使用 `/dev/ttyUSB0`；转接器枚举变化时只调整宿主串口路径。
- 设备树描述八个 PSCI 处理器：Cortex-A53 MPIDR `0x0..0x3`，Cortex-A72 MPIDR `0x100..0x103`。硬件标识与连续逻辑索引分离。维护中的单处理器和八处理器启动均已验证。
- GICv2 处理器目标位是固件或控制器接口标识，不是逻辑索引。逐处理器初始化扫描 32 个私有 `GICD_ITARGETSR` 字节，把唯一单位置位掩码记录到共享路由表，供共享外设中断亲和性、AxVM 分配物理中断和软件生成中断使用。只有 `GICD_TYPER.CPUNumber` 明确为单处理器且目标寄存器读零写忽略时，零掩码才有效；运行时处理器上限不足以证明。此时不改共享外设中断目标，软件生成中断使用自身过滤。找不到唯一目标位时，多处理器发现失败。
- AArch64 QEMU 保留 DTB GICv2 四核启动回归。`cargo xtask arceos test qemu --arch aarch64 --test-group rust --test-case task-ipi` 使用 EFI ACPI GICv2 四核，验证各核定时器回调、自身软件生成中断和定向跨核回调。GICv2 单处理器读零写忽略路由由独立单元回归验证。
- RK3576 时钟复位单元兼容为 `rockchip,rk3576-cru`，地址 `0x2720_0000`、大小 `0x50000`。早期证据应依次出现 `RK3576 CRU reg: addr=0x27200000, size=0x50000` 和 `RK3576 CRU clock/reset registered successfully`。
- 电源管理单元父节点地址 `0x2738_0000`，子节点兼容 `rockchip,rk3576-power-controller`。探测完成输出 `Rockchip power-domain provider registered successfully`，单域启用调试输出 `Rockchip power domain 0x... enabled`。
- 引脚控制提供者绑定 `rockchip,rk3576-pinctrl`，映射输入输出控制广义寄存器文件 `0x2604_0000` 和可选系统广义寄存器文件 `0x2600_a000`，从 `gpio-ranges` 发现 GPIO0 到 GPIO4。成功输出 `Rockchip RK3576 pinctrl registered successfully`。通用 `rdrive` 扁平设备树探测在调用控制器前应用 SDMMC0 默认 `pinctrl-0`。两侧都保留回归：`rdrive` 证明默认状态先于消费者回调，RK3576 引脚控制测试证明 ROCK 4D SDMMC 状态写入预期寄存器。不得增加第二个消费者专用应用调用，也不能只用稍后成功挂载作为证据，因为 U-Boot 可能留下可用引脚状态。
- 仓库设备树把 SDMMC0 `vqmmc-supply` 接到始终启用的 RK806 `vccio_sd_s0` 电源管理集成电路电源轨，没有为该控制器声明固定通用输入输出调压器。其他设备树变体采用固定通用输入输出供电时，卡初始化前必须出现 `Fixed regulator ... enabled via pinctrl` 或存储专用成功日志。
- 当前存储路径依赖时钟复位能力控制 SDMMC0 源时钟与总线时钟门控、源选择、分频和复位。启动到存储初始化却无法挂载根设备时，先检查时钟复位注册，再检查 SDMMC0 时钟与相关电源域，之后才调试文件系统。

板卡服务提供的精确名称必须先核验：

```bash
cargo xtask board ls
```

维护中的单处理器回归：

```bash
cargo xtask starry test board \
  -c boot \
  --board rock-4d \
  -b Rock-4D
```

已验证的八处理器路径：

```bash
cargo xtask starry board \
  --preset rock-4d \
  --smp 8 \
  --board-config platforms/axplat-dyn/boards/rock-4d/starry/rock-4d-board.toml \
  -b Rock-4D
```

两个运行都必须到达 `root@starry:/root #` 并输出独立 `STARRY_ROCK4D_BOOT_OK`；只有命令行提示符不算通过。按交接顺序排查：板卡服务选择、UART0 输出、仓库设备树兼容与 PSCI 方法、目标 MPIDR 发现、时钟复位和电源注册，最后才检查次处理器释放、存储或设备驱动。

## LoongArch 经验

- EIOINTC 在 `EioIntcCpuInterface::claim()` 内先确认返回的锁存事件，再交给设备处理器。平台 `ActiveIrq` 不再持有 EIO 延后清除责任；设备处理期间同来源的新 pending 必须留给下一次 claim。宿主回归的 IOCSR 后端必须模拟 W1 清零，不能把 ISR 写入当成普通赋值；复用 EIO 功能旅程验证同来源再次到达、相邻 vector 保留和最终排空，再执行原始 LoongArch QEMU 检查。不要把旧实现的偶发通过或带调试选项的通过认作修复证明。

- LoongArch QEMU virt 的 PCI I/O aperture 为 `0x1800_0000..0x1801_0000`，必须与 ECAM、memory aperture 一同由设备图封存并发布到 FDT／ACPI。仅支持 memory BAR 的 root 对未实现的 I/O 设备返回 open bus、忽略写；只有设备实际接管访问后才提交指令推进，不能跳过未处理的 MMIO fault。宿主物理 IRQ 使用 ACPI GSI，客户机 PCH-PIC 使用 input，两者通过 VM 资源计划中的不可变路由关联；全虚拟化设备不据固件默认 UART／PCI INTx 注册宿主物理来源。

- Linux 客户机不经过 UEFI 固件、由虚拟机监控器直接装载时，仍需遵守 LoongArch Linux 的直接启动 ABI：`a0 = 1` 表示 EFI boot，`a1` 指向命令行，`a2` 指向最小 EFI system table；配置表至少提供 Linux EFI boot memory map 和设备树指针，没有初始内存文件系统时省略 initrd media 表与设备树的 `linux,initrd-*` 属性。这里的 EFI system table 是 Linux 启动参数，不表示执行了 UEFI 固件。`axvm::arch::loongarch64::boot::linux` 在客户机高端 RAM 起点 `0x8000_0000` 构造启动信息，避免与 FDT、内核和 initramfs 装载区间重叠；`a1`、`a2` 和 EFI 配置表内部指针必须使用搬移后的客户机物理地址，不能改用 UHI 的 `a0 = -2`、`a1 = fdt` 约定。
- `cargo xtask starry perf --arch loongarch64` 必须消费用例的 `uefi` 和 `to_bin` 契约。当前动态内核是 UEFI PE 镜像，不能绕过 OVMF 直接传给 `-kernel`。`perf::qemu::prepare_boot_args` 使用共享 OVMF 缓存、独立 VARS 副本及 `EFI/BOOT/BOOTLOONGARCH64.EFI`；未进入内核且没有样本时先检查这条启动链路，再检查插件 ABI。x86_64 复用同一 ESP 准备逻辑，使用 `BOOTX64.EFI`。
- LS2K1000 在块硬件上下文激活后重复输出 `failed to lock LS2K1000 LIOINTC when claiming LIOINTC IRQ`，表示硬中断与控制器锁次序反转，不是无害伪中断。按 AArch64 GIC 模式拆分：`rdif_intc` 控制器和配置寄存器归任务，独立 LIOINTC 处理器接口只含中断状态、域、父线路和原子启用状态。硬中断查找或锁住控制器会在被中断任务释放设备保护前因电平中断不断重入。
- U-Boot FIT 启动中，生产与交接契约保持一致：使用规范体系结构名 `loongarch`；U-Boot 以符合设备树规范的 8 字节对齐地址传递设备树；FIT 提供的设备树通过 UHI 约定传给 someboot，即 `a0 = -2`、`a1 = fdt`。检查 `legacy_hdr_os` 的厂商 `CONFIG_LOONGSON_BOOT_FIXUP` 不能作用于 FIT 映像。
- 地址转换缓存填充入口和普通异常入口使用不同寄存器，可能需要不同地址形式。需要物理填充向量时，不能复用高地址虚拟符号。
- 启动与运行期共用 `ax_cpu::boot::tlb_refill_entry()`，不再保留 someboot 向量表中的第二份 walker。最终链接产物应只有一个 `__ax_cpu_tlb_refill`；改变普通向量间距不得改变填充入口选择。
- 重定位符号按正在运行的映像解析。LoongArch 多处理器次处理器异常向量使用 `sym_running_addr!(__exception_vectors)` 等运行时辅助函数，填充入口使用对应物理地址。
- 次处理器在串口可用前就可能陷入。在直接映射窗口、切栈、页表寄存器、陷阱向量和跳入公共入口前后放标记。
- 每个处理器都初始化陷阱向量，不只启动处理器。
- 体系结构启动传输前刷新启动参数或执行屏障，否则次处理器可能看到陈旧栈、页表或逐处理器数据。
- 逻辑处理器标识与固件标识分离，LoongArch 固件标识不保证是连续数组索引。
- 顺序不确定时对照本地 Linux LoongArch 代码，重点检查直接映射窗口、控制与状态寄存器写入、地址转换缓存填充向量、异常入口、多处理器参数交接和缓存屏障。

## Starry LoongArch64 应用启动

在 LoongArch64 上运行 Starry QEMU 应用时，先确认运行器是否需要传递宿主提供的 `initramfs` 或内核命令行。只要携带其中一项，当前 Ostool 就需要通过 UEFI 交接。以 [py-tui 的 QEMU 配置](../../../../apps/starry/py-tui/qemu-loongarch64.toml)为例，`uefi = true` 选择固件启动，`to_bin = true` 让构建器准备二进制镜像。单独开启 `to_bin` 不会启用固件交接。

即使应用使用 NVMe 上的 Alpine 根文件系统，启动时仍可能需要 `initramfs`。[Starry 应用运行器](../../../../tools/axbuild/src/starry/mod.rs)在 `run_qemu_artifact()` 中调用 [`append_backtrace_map()`](../../../../tools/axbuild/src/execution/qemu/host_initramfs.rs)，将构建生成的内核回溯符号文件 `starry.axbt` 和可用的 `starry.axks` 加入归档。如果应用没有提供归档，构建器会为这些文件创建一份。因此，仅查看应用目录中是否有 `host-initramfs.toml` 无法判断能否直接启动。

若出现 `direct QEMU host initramfs/cmdline handoff is unsupported for LoongArch64`，运行器在启动内核前就已拒绝直接加载。先核对实际选中的 QEMU 配置和日志中的 `host initramfs` 路径。使用 UEFI 时，Ostool 将镜像放在 EFI 系统分区的 `EFI/BOOT/BOOTLOONGARCH64.EFI`，并将归档放在同目录下的 `initramfs.cpio`。[someboot](../../../../boot/someboot/src/source/efi/payload.rs) 输出 `UEFI host initramfs loaded` 表示已读入归档，接下来还要检查应用是否运行成功。

从仓库根目录显式选择 `py-tui` 进行验证。该命令只使用应用的 LoongArch64 QEMU 配置，实体板卡的启动方式仍由各自的板卡配置决定。

```bash
cargo xtask starry app qemu -t py-tui --arch loongarch64
```

按当前[应用用例](../../../../apps/starry/py-tui/README.md)的验收条件，确认输出包含 `PY_TUI_OK=8/8` 和 `TEST PASSED`，且命令退出码为 0。若已进入 Starry 但缺少这些标记，检查 `/usr/bin/run-pytui.sh` 的输出和各组测试结果。

## 查找本地 Linux 源码

需要以 Linux 行为作为体系结构参考时，先找本地内核树，不依赖记忆或在线搜索：

```bash
find "$PWD" "$PWD/.." "$HOME" /home -maxdepth 4 -type f -name Makefile \
  -path '*/linux*/Makefile' 2>/dev/null
```

候选目录必须含顶层 `Makefile`、`Kconfig` 和目标体系结构目录。项目与 Linux 目录映射为：

| 项目体系结构 | Linux 目录 |
| --- | --- |
| `loongarch64` | `arch/loongarch` |
| `x86_64` | `arch/x86` |
| `aarch64` | `arch/arm64` |
| `riscv64` | `arch/riscv` |

打开大文件前先用 `rg` 搜索。首批模式可用 `setup_arch`、`start_kernel`、`smp_prepare_cpus`、`secondary_start`、`cpu_up`、`set_exception`、`tlb`、`fixmap` 和体系结构特定寄存器名。

## Axvisor LoongArch 虚拟化扩展容器

宿主 QEMU 可能缺少所需扩展，因此通过容器验证：

```bash
docker run --rm -v "$PWD:/workspace" -w /workspace \
  ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest \
  bash -lc 'cargo xtask axvisor test qemu --arch loongarch64 --test-case qemu/loongarch64/smoke'
```

注意：

- 在容器内构建并运行 `cargo xtask`。宿主构建的 `target/debug/tg-xtask` 可能固化容器中不存在的 `CARGO_MANIFEST_DIR`。
- 只借用容器的 QEMU 时，可由宿主 `cargo xtask arceos test qemu --arch loongarch64 --test-group cpu` 通过 PATH 包装器执行容器内的 QEMU；将工作区产物与 `/tmp/ostool` 按相同绝对路径挂载。此模式不运行容器内的 `xtask`，因此不存在固化工作区路径错配。不要直接复制 QEMU 到宿主运行：容器二进制可能要求宿主缺失的 GLIBC 或 libslirp 符号版本。
- ArceOS CPU 用例或独立 ktest 包不能假设 Axvisor 专用的 `AXBUILD_QEMU_SYSTEM_LOONGARCH64` 自动选择逻辑同样生效。核对 `context` 的实际包选择分支；使用容器包装器时，把名为 `qemu-system-loongarch64` 的入口目录放到 PATH 最前，并保留实际模拟器命令、版本与容器身份。若普通宿主 QEMU 在进入客户机前就失败于 LVZ 能力断言，这只是环境选择错误，不能计作客户机入口的回归失败。
- LVZ 在 EFI 交接后看似停止时，先用 QEMU `-d int,guest_errors` 核对是否已进入高地址内核。若中断初始化后出现 `FloatingPointUnavailable`，先解码 `BADI`。例如 `0x2bc00080` 是保存浮点寄存器的 `fst.d`。处理器后端会在切换任务时保存浮点状态，`axplat-dyn/hv` 也要启用本包的 `fp-simd`，确保主核和从核首次切换前都已开启硬件。用 `cargo tree -p axplat-dyn-axvisor --target loongarch64-unknown-linux-musl -e features -i axplat-dyn --depth 1` 核对平台开关。保留状态保存逻辑和异常检查。
- 认定内核错误前检查 `/opt/qemu-lvz/bin/qemu-system-loongarch64`、`/tmp/ostool/ovmf/loongarch64` 下固件和 musl 工具链。
- 输出到 `Exiting UEFI boot services...` 后停止时，在 `ExitBootServices`、内存映射交接、退出后第一次控制台调用和内存管理单元或陷阱设置前后立即插桩。
- 容器通过后，如果持续集成或开发流程依赖该映像，仍需编写与宿主无关的文档。
- 客户机控制台失败时区分宿主串口和机器所有客户机串口。宿主串口不得进入客户机直通集合。先检查固定 LoongArch 客户机资源、生成的扁平设备树或固件表、虚拟 PCH-PIC 电平状态和 Axvisor 控制台多路复用器，再修改宿主中断路由。

LoongArch CI 使用 `tools/ci/qemu_state_capture.py` 保存每十秒一次的 QMP
运行状态、各 CPU 寄存器和中断控制器状态，失败后输出最后三份快照。
`TGOS_QEMU_CAPTURE_REAL` 明确选择真实模拟器，`TGOS_QEMU_CAPTURE_DIR` 指定记录
目录；通过 `AXBUILD_QEMU_SYSTEM_LOONGARCH64` 选择同名启动链接。启动器直接
exec QEMU，旁路观察者随该 PID 退出，保留原串口、退出码、SMP 与超时。
这些无暂停采样用于定位运行期停顿，不计入性能比较，也不作为缺陷已修复的证明。

LVZ 客户机运行时，宿主 clockevent 必须能独立于客户机中断屏蔽触发退出。
`components/arch/ax-cpu/src/arch/loongarch64/entry/guest.S::PREPARE_GUEST_ENTRY` 保留宿主
`ECFG.LIE`，并设置 `PRMD.PIE`，使 `ertn` 恢复 root mode 的中断响应；客户机自己的
IE 来自 `GCSR_CRMD`。不能在整个客户机运行区间屏蔽宿主 timer，也不能在同步退出时
仅因保存的 `ESTAT` 含 TI 就提前清除 timer。对照 Linux v7.1
`arch/loongarch/kvm/switch.S::kvm_switch_to_guest` 与
`arch/loongarch/kvm/vcpu.c::kvm_handle_exit`：恢复宿主环境后打开中断，由正常 IRQ
入口确认和服务仍 pending 的源，不重放旧的中断快照。

`ECFG.LIE` 归宿主中断管理器所有：LVZ 退出与解绑只归还借用的 `ECFG.VS`
（bits 18:16，屏蔽 `0x70000`），不得用绑定时的 `ECFG` 快照整体回写，否则会把
宿主在绑定后自行屏蔽的 clockevent 线路重新打开。确定性断言按三个时刻检查：
绑定前宿主 timer 已使能；绑定后宿主把该线路屏蔽；真实客户机退出与解绑后仍保持
屏蔽，只有 `VS` 回到绑定值。断言只约束 `LIE` 的归属与还原时机，不表示整个
客户机运行区间都应该屏蔽宿主 timer。

跨架构所有权由 `VmArchVcpuOps::run` 约束：返回值只携带可在卸载后解释的 guest
退出；已确认的宿主令牌必须在原 CPU、IRQ 仍屏蔽时处理或移交给控制器持有的路由。
AArch64 的 `ArmRunExit::HostInterrupt` 只存在于后端内部，不能进入延后的 VM 工作；
RISC-V 与 LoongArch 的未确认源由宿主 IRQ 入口处理；x86 VMX 的 acknowledged vector
沿现有 IRQ-off dispatch 路径处理。任务侧 `VcpuAction` 只处理已经卸载的拥有值退出，
x86 虚拟 EOI 在已卸载后端的 guest 退出处理阶段完成；可能阻塞的 hypercall 仍有独立
生命周期。排查 Linux 客户机停在某条启动日志时，先检查宿主
timer 是否 pending、是否仍允许打断 guest，再判断该日志对应的设备是否故障。

LoongArch IOCSR 未建模地址不能默认转发宿主。Linux 初始化 `MISC_FUNC 0x420`
可能设置宿主中断硬件；先核对 AxVM 的 VM 自有寄存器集合、完整指令解码、
无副作用拒绝与最终 Fault 诊断，再继续不含直通授权的客户机运行。契约见
[`docs/design/axvm-loongarch-iocsr.md`](../../../../docs/design/axvm-loongarch-iocsr.md)。
CPU 可信 guest-entry 的退出调查可独立进行，不受该软件后备路径影响。

依赖真实启动、逐处理器或异常表装配的 AxVM 私有行为测试，若 cross-test 在
链接阶段失败，应保留首错，不增加符号桩。可按上述设计 4.3 通过独立 ktest
harness 链接同一库内测试；注册宏、可选普通依赖与 feature 转发必须完整，
实际日志还须证明全部目标 case 执行，描述符进入 ELF 不等于测试通过。
无默认输出的 LoongArch 内核测试也要在自己的运行配置中显式指定已核实的
earlycon；UEFI 交接后无输出不能直接判定内核未执行或已经挂起。

`ExitKind::Synchronous` 不是已执行 HVCL 的证明。失败时保留同一退出的
ESTAT、PC、BADI 与精确镜像反汇编；ECODE 为零且 IS 含 timer、PC 仍在忙循环时，
先核对向量来源和分类链。IRQ 的 BADI 可能保留旧同步异常值，不能据此模拟
HVCL 或认定 RDTIME 发生了特权陷阱，也不能仅按 TI pending 覆盖真实同步异常。

ArceOS `cpu/guest-entry` 的 LoongArch 用例以关闭 guest IE 的有限忙循环验证宿主
timer 退出。旧入口必然执行到 HVCL 并在退出类别断言失败；正确入口先返回 timer IRQ，
且保留 pending 位、恢复宿主 IRQ 屏蔽状态。它提供入口契约的确定性证明，Axvisor
`normal/smoke` 继续验证 Linux 启动、定时唤醒和块设备访问。

统一 LVZ 普通入口使用 `VS=0`，按保存的 `TLBRERA.IsTLBR` 与 ESTAT.ECODE
分类，不能只按 IS pending 判断。ISA 的分向量地址计算是 `EENTRY | offset`；
`VS=5` 的 timer 偏移 `0x2580` 在仅 4 KiB 对齐的实板装载别名下可能折到同步槽。
提高链接对齐不保证最终运行地址对齐，QEMU 的加法实现也不能替代实机 ISA 证明。
同一 guest-entry 用例还应在取消 timer 前核对 live TI，并屏蔽宿主 timer 线后
验证 `HVC ECODE + TI pending` 仍为同步退出，最后由 timer 所有者清理。

客户机长定时器在频繁宿主退出后不再唤醒时，核对 `TCFG/TVAL` 成对保存、
退出采样的 root 常量计数器及宿主经过 ticks。只恢复 `TCFG` 会反复重装初值；
只恢复未扣除宿主时间的 `TVAL` 也会推迟截止时间。保留已确认的一次性过期
哨兵，周期过期按原相位结转，不能在每次重入清掉属于客户机的 pending TI。
进入先停旧硬件计数器并清旧 TI，再恢复当前客户机。`cpu/guest-entry` 以短于
客户机周期的间隔反复 HVCL，验证到期与确认后不重新触发。

`IDLE` 让 vCPU 任务休眠时，CPU 保存并停用的硬件定时器不能自行唤醒宿主。
AxVM 在 `wait_for_event()` 的任务上下文以保存的剩余时间武装现有 run-bound
宿主注册；回调只发布 TI 并唤醒同一 run。等待因截止、外部中断或停止返回后，
先通过完成屏障撤销注册，再允许下一次硬件进入；已发布的 TI 仍由 run 队列拥有。
`prepare_vcpu()` 在任务阶段再次退休恢复的注册，才交给硬件绑定。
`TCFG/TVAL` 写入只更新保存的硬件状态并撤销旧休眠回调，不另注册宿主定时器；
`TICLR` 只确认 TI，不能重装周期初值或重新使能已过期的一次性定时器。
不在 CPU 绑定、关抢占或 IRQ-off 路径调用注册与取消服务，不用轮询代替休眠。

LVZ 缺目录不能直接把旧 `ESTAT/BADI` 当成本次访问返回 Rust。按
[`docs/design/loongarch-lvz-refill-exit.md`](../../../../docs/design/loongarch-lvz-refill-exit.md)
清零两个 `TLBRELO`，保留 fault VPPN 并设置 4 KiB PS，经 `TLBFILL/ERTN`
重试，由普通 page-invalid 异常报告真实 load/store/fetch 与 BADI。普通异常
再归还客户机 ID、页表和宿主现场，不手工从 refill 模式跳分页 Rust。
增强 `cpu/guest-entry` 的同一缺目录读取，要求真实 LD.D、原 PC/BADV 与补映射
后读取结果；旧 HVCL 状态必须使断言失败，不能只证明“有同步退出”。

`TLBRENTRY` 是物理向量，LA64 高于 PALEN 的位只读零，不能依赖 QEMU 保留
高位别名。`CSRWR` 会回填旧 CSR，安装相同根到 PGDL/PGDH 时先复制原输入。
需要机器边界证明时，在实际分页 wrapper 核对 TGID，在直映入口核对传入根和
写完的两侧根；停点由当前 ELF 和实际字节确认，协议失败不计为 red。

`GTLBC.TGID` 的客户机目标选择必须晚于进入直映汇编入口，返回分页 Rust 前
必须清零。不能在 `Vcpu::run()` 的分页 Rust 路径提前写客户机 ID：一次普通
宿主填充就可能被标成客户机条目，造成无法命中的重复填充。该故障会随布局
改变停点。对照 Linux 7.1 `arch/loongarch/kvm/switch.S`，先确认翻译缓存
失效、浮点切换及真实机器入口，再诊断客户机 walker。

可信 CPU 用例通过但 AxVM 在首条已映射指令上反复缺目录时，核对二阶段目录。
`LDDIR` 的目录值是下一级表的物理基址，不能添加叶子 `V/P/MAT`；AxVM 复用
CPU `Pte::new_table()` 与 `present()` 的地址目录判定。软件查询和模拟器通过
不能替代硬件基址契约，修复后仍以实际指令前进和 Linux 全部功能断言验收。

嵌套翻译下的调试内存读取也要核对地址空间：某些 LVZ QEMU 的
`get_phys_page_debug()` 只做 guest 第一阶段，直接读取低 guest PC 可能得到
GPA 对应的宿主物理字节，而非 CPU 实际执行的二阶段 backing。先从已验证的
root/refill 别名、实时 fault PC/地址和同 ELF 字节取证，不把调试读取的零字节
判为客户机代码损坏。RSP 寄存器编号从目标 XML 发现，不按架构名称猜编号；
无法验证所需能力时保留原始响应并停止该项判定。

Linux 已枚举 VirtIO 块设备却停在首次挂载时，还需检查延后队列是否在
WFI 前提交。`axvm::runtime::vcpus::run` 在后端卸载后通过
`RunServices::poll_devices` 推进设备，再进入体系结构等待；控制 owner
指定的 poller 退出时，将轮询所有权移交其他在线 vCPU。
队列通知先发布持久的 work 状态，再通过运行代次绑定的 `DeviceWorkPort`
唤醒 poller。文件完成同样先发布结果；旧端口不能唤醒新的运行期。
`FileBackend.shared` 使用可睡眠 `Mutex`；队列处理、文件 I/O 和完成解释
都在任务上下文，通知和 worker join 在状态锁外执行。验证同时保留等待前
轮询的行为测试和真实 Linux 挂载结果，重试成功不能证明已修复丢失进展。

ARM 的 `prepare_vcpu` 在 CPU pin 前失效并 disarm 旧等待，退休物理
定时器激活；硬件绑定内只发布 canonical 电平、保存定时器镜像以及执行
本 CPU 的 ACK/DIR。绑定内禁止同步等待另一 CPU。RISC-V SBI 控制台和
固件转发返回拥有值的 `RiscvSbiCall`，分别由卸载后的退出处理和
`finish_exit` 执行；DBCn 使用受控客户机内存复制及规范允许的部分传输，
不在硬件绑定内按客户机长度分配缓冲区。

AxVM 的 `vcpu_runtime` 在 `Jumping to main entry point` 后没有运行时输出时，
检查 Cargo 实际解析的 `cpu-local` 特性。`dev-dependencies` 也会参与内核测试
构建，不能在那里无条件启用 `ax-percpu/host-test`，否则 AArch64 的真实 CPU
寄存器后端会被线程局部存储模拟替换。宿主测试已经由 `axvm/host-test` 经
`ax-std/host-test` 传递同一能力；内核测试保持真实寄存器路径。复用原双 vCPU
测例验证重置、定向中断、宿主调度策略和完整套件结果，不延长超时掩盖启动失败。

## QEMU 调试模式

排查内核启动时，StarryOS 默认行号表支持源码定位。需要查看类型和变量时，用 `cargo xtask starry build --arch <arch> --debug` 生成完整调试信息。复现只出现在优化构建中的问题时，在 Build Config 的 `[env]` 中设置 `DWARF = "y"`，保持原优化级别。GDB 必须加载与本次启动匹配的 ELF。

### 测试资产 prebuild 的 system emulator

无 qemu-user 时，`tools/axbuild` 使用 `LinuxQemuSpec` 选择目标
`qemu-system-*`，以 snapshot 根盘启动 `/guest/linux/linux-qemu`，通过 9P 挂载
staging、case 和工作目录执行 `prebuild.sh`。排查时区分启动、网络、9P、脚本和完成
标记；只有完成标记出现后才终止 QEMU，不能把模拟器启动当作 Starry 测试通过。

### axloader UEFI 网络启动

- axloader 只接入 v7 控制协议，不保留 v2 至 v6 发现、poll 或 OTA 升级桥接。所有 boot、serial、OTA 修改请求和会话 HTTP Boot 上传必须携带 `X-Axloader-Protocol-Version: 7`，门禁先于 body 解析和副作用；UART 身份帧仍为独立的 `AXLOADER-SERIAL/1`。x86_64、LoongArch64 和 RISC-V64 原生控制面统一使用 `loader::snp::run()`：`snp::Network` 独占一个 UEFI SNP，由 smoltcp 提供 DHCP、IPv4、UDP 发现与 TCP。广播、MAC 和 HTTP 共用同一网卡及 DHCP 地址，不要求固件 IP4、UDP4 或 TCP4 协议。
- `ConOut` 输出诊断；实际控制台对应的唯一 `SerialIo` 以受控非独占短借用输出 `AXLOADER-SERIAL/1 <serial_id>` 身份帧并上报生效线参数。波特率、数据位、校验或停止位无效时拒绝自动绑定；读取流控位失败沿用既有无硬件流控策略并记录诊断。无法唯一选择 UART 仍失败，不能伪造 UART 存在。不能从 `ConIn` 或 `SerialIo` 解析 READY/BOOT、AT 命令或启动命令。借用限定 `TPL_CALLBACK`，写入有界且恢复原超时，guard 先于 TPL guard 释放。目标映像接管后，串口作为交互终端。
- 三种原生 UEFI 目标每次固件启动生成新的 `boot_epoch`，在 UDP 2998 单向广播，并在 TCP 2999 提供设备 HTTP 接口；即使 ostool-server 不在线，直连调用方仍可上传、确认和启动。修改请求携带 `X-Boot-Epoch`，旧代次必须拒绝。每次上电还生成新的 `serial_id`；UART 匹配后网络 continue 才允许带 `X-Serial-Binding` 启动，直连须显式 direct continue。`loader::identity::BootIdentity` 共享派生算法，三个目标都优先使用固件 RNG；x86_64、LoongArch64 缺失时保留平台单调计数等既有回退，RISC-V 则停止发布身份。
- x86_64、LoongArch64 和 RISC-V64 的原生 QEMU smoke 使用真实 SNP/smoltcp HTTP 接收启动及 OTA 文件，SLiRP `hostfwd` 将宿主空闲端口指向客户机 2999。ostool 的隔离服务端联调用私有 PTY 原样转发 OVMF UART，从真实 HTTP 状态取得启动身份，再构造公告调用同一设备协调入口；测试地址仅在夹具内映射到 `hostfwd`。该夹具不证明生产 UDP 路由或虚拟板卡 netns 路径，仍须独立联调。
- UEFI HTTP 修改请求明确携带准确的 `Content-Length`；核对内核与 initramfs 的长度和 SHA-256，并在 OTA 待试确认前拒绝启动。主机只传字节和事务元数据，`arch` 是开放的诊断名称，不传 `arch/image_format/entry_symbol`。设备在 start 的实际装载路径按本地 `TargetSpec` 解析一次 ELF：x86_64 使用 `__x86_64_efi_pe_entry`，原生 LoongArch 使用 `efi_pe_entry`，不回退到 ELF `e_entry`、`_start` 或 `httpboot_entry`。cmdline 以 UCS-2 EFI LoadOptions 交接，可选 initramfs 以 Linux EFI `LoadFile2` 提供者交接。someboot 在退出 Boot Services 前从实际 image handle 复制 LoadOptions，命令行来源优先级是 EFI LoadOptions、ESP `cmdline.txt`、FDT `/chosen/bootargs`、编译期命令行。
- create 只校验清单，upload 校验长度/摘要并移入不可变缓冲；`ready` 仅表示传输完成。装载或交接准备失败返回顶层 `{code,message}`，保留 failed 事务的首错并释放源缓冲；相同清单重试不清错，DELETE 后才可重新创建。旧 epoch、错误 binding、文件未齐或其他 boot ID 不得破坏当前事务。设备明确拒绝必须经 server/WebSocket 到达 CLI 并终止会话，不能继续等待广播。
- `prepare` 产生拥有目标镜像及载荷的执行对象；原生 UEFI 路径完整发送 `202 ready_to_handoff` 并收到 TCP ACK 后才能进入终结分支。`snp::connection::Connection::finish()` 在入口及每次推进网络后，先处理 ingress 和 egress 两阶段产生的 DHCP 事件，再确认 DHCP 地址有效、TCP 状态为 `Established` 或 `CloseWait`，再判断发送队列为空；无效连接的队列状态不能作为 ACK 证明。正常半关闭连接仍可确认响应，租约丢失、RST 或发送超时会析构本次 execution 并保留 ready 事务。确认后才进行有界 FIN 交换、关闭网络并释放 server 和源上传缓冲，再交接自有目标载荷。LoongArch axstd/arceos-efi 的运行时发送流程保持不变，普通 heap 析构必须早于运行时停稳和 handoff seal。主机 start 响应不确定时仅查询同 epoch/ID；明确 ready 才能同 ID 重试，否则报告交接结果未确认并继续串口观察，不能自动重建或跨代重启。
- OTA 的持久提交与内核交接采用不同失败语义。`OtaController::finish_update()` 提交非活动槽后，`reboot_pending()` 驱动共享 `snp::run()` 重启，响应写入、TCP ACK 或网络推进失败不能撤销已提交的升级；未提交或正在试运行时不触发该重启。复用原生 QEMU 的现有升级轮次，在仅测试 feature 中分别注入提交后响应写失败和 socket 复位，检查新 epoch、试运行摘要、确认及回滚。内核 start 仍须完整响应获得 ACK 才可交接。
- 切换 v7 前暂停新 session/OTA，确认旧设备没有 pending/trial，停止旧 server，备份配置及 OTA 数据。人工移除旧 `boot_arch`、`uefi_http` 和 `loader_network.public_base_url` 配置，仅清理已备份的 `loader-ota/devices.json` 观测缓存；保留 jobs、images、板卡身份、电源配置及设备回滚记录。离线安装配套 v7 launcher/loader 和 host/server，再重新发现验证，不通过旧协议 OTA 过渡。
- 实体板卡发布通过 `context::board_elf::BoardElf` 持有独立的 ELF 传输副本，使用固定 Rust 工具链 `llvm-tools` 组件中的 `llvm-objcopy --strip-debug` 去掉 DWARF，防止 Starry 的调试 ELF 超过已部署 ostool-server 的 64 MiB 内核上传上限。原始 ELF、AXBT/AXKS 保留用于调试；传输副本必须保留符号表、EFI 入口和全部装载段，不能使用 `--strip-all`。临时 ELF/BIN 由板卡运行结束后统一清理。ASUS NUC15CRH 沿用板卡配置中的 `RDRIVE_ACPI_LOAD_AML=0`；Linux 客体测试先执行 `.github/ci/checks/axvisor.toml` 中的两条镜像准备命令，缺少构建机镜像时不能将目标内核的路径错误归因于 axloader。
- `cargo xtask axloader test qemu --target x86_64-unknown-uefi` 必须上传真实 ArceOS UEFI ELF，跨同一 FAT 镜像的独立启动验证无附加字段、仅 cmdline、仅 initramfs、两者都有以及 ESP initramfs 回退；成功证据来自内核的 `HOST_CMDLINE`、`HOST_INITRAMFS_PASSED`，不能只停在 `ready_to_handoff`。
- 同一入口的 `ota_qemu::payloads::OsPayloads` 构建 Starry 和 AxVisor，再复用 HTTP 事务上传真实 ELF 与归档。Starry 用户态和 AxVisor Linux 客体须在内存根运行 `axloader-smoke.sh`、检查参数及文件写读，输出各自完整成功行；不能把 cmdline 回显、host banner 或 VM 创建日志当作客体执行证据。AxVisor 用例等待管理 shell 后执行 `vm console 1`，要求嵌套 KVM（VMX/SVM）、2 vCPU、2 GiB、`host,-la57`；不改为 TCG 或跳过客体来掩盖缺失能力。证据保存在 `target/axbuild/axloader/qemu/x86-*` 的独立 ESP、VARS、串口和 stderr。
- 三系统夹具通过 `AXBUILD_NO_SNAPSHOT=1` 子进程调用 OS 的 `cargo xtask` 构建，检查 `.starry.toml`/`.axvisor.toml` 构建前后字节不变。直接调用保存快照的 CLI 路径会改变用户后续默认选择；不要在多线程父进程中设置全局环境来关闭持久化。
- 确认准备交接响应后，`snp::Network::close()` 先停稳 NIC，再释放网络对象与 UART 身份计时器，然后在 Boot Services 存活时通过 someboot 固件交接调用目标 EFI 入口。loader 不调用 `ExitBootServices`；目标复制 LoadOptions/initramfs 并自行退出服务，再初始化 ArceOS。退出后不能再调用固件网络或控制台服务。
- 原生 launcher 和 loader 在 helpers 初始化后、OTA/网络/SerialIO 等待前关闭 BDS watchdog：timeout 为 0，`WatchdogCode` 使用应用区合法值 `>= 0x10000`；关闭失败须诊断并返回错误。`V00011003` 来自 `WatchdogTimerDxe`，不能直接判为 CPU 非法指令。
- `snp::device::Device` 保留已提交的发送缓冲，直到 `GetStatus` 返回原指针；无法停稳时保留所有者并复位，不能释放固件仍可能引用的缓冲。只有 SNP 声明接收过滤掩码为零时采用固件默认接收并保留软件 MAC 过滤，其他协议错误继续传播。`loader_snp_open`、`loader_snp_dhcp` 和 `loader_snp_dhcp_lost` 分别定位网卡、地址与租约丢失；`loader_http_response_failed` 表示响应未完成确认，`loader_snp_stop_failed` 表示 NIC 停稳失败。

- `Network::open()` 每个候选最多等待 30 秒获取 DHCP，初始化后的 `MediaPresent` 可能尚未反映 PHY 协商结果，不据此提前关闭网卡。收发出错后停止通信，仍须回收发送缓冲并停卡。只有确认停稳后才能尝试下一张网卡。整轮存在 DHCP 超时或无链路时，间隔 2 秒重新轮选。选定接口后才建立启动身份，服务期间不搬移事务。
- 原生 QEMU 测试在隔离网卡首次接收时注入 `DEVICE_ERROR`。检查 `loader_snp_receive_error_injected`、候选失败、轮选和另一张网卡的 DHCP 地址。整个过程应只出现一次 `loader_network_backend: snp`。若出现 `loader_snp_stop_failed`，排查缓冲回收和实际停卡结果。

- SNP 维持两个固定 TCP socket，业务仍串行；使用 `poll_ingress_single()` 在相邻帧间重听，不能重置 active handle 或吞掉 pending RST。smoltcp 按槽顺序分派，既有 peer 必须位于 Listen 前，否则重传 SYN 会建立重复四元组；完整移出/重加 socket 可保留 TCP 状态并重建邻居调度元数据，当前事务固定第一槽且处理中不重排它。双槽满载时，`SynBackpressure` 只延迟没有既有四元组的合法新 HTTP SYN，让客户端重传；既有连接的 ACK/FIN/RST 继续处理。

- `CheckEvent` 返回 `Result<bool>`，只有 `Ok(true)` 才表示串口周期到期。身份帧使用 LF 分隔，避免固件 Serial I/O 将显式 CRLF 再转换为 CRCRLF，导致严格身份解码失败。

#### RISC-V 原生 EFI

构建、U 盘安装、固件启动项和 OTA 操作见[Axloader 指南](../../../../docs/docs/build/axloader.md)。排查入口、内存或网络故障时，重点核对以下契约。

- RISC-V 和 LoongArch 的原生 axloader 自行重定位。OTA 返回 `422 invalid_ota_image` 时，除摘要和目标架构外，还要核对 PE32+ 的 `ImageBase` 是否为零、基址重定位目录是否为空。不能用固件 `LoadImage` 成功代替这两项检查。
- 部署网络树前，核对需要保留原始内容的物理区间在固件加载 axloader 映像前已受保护。检查 DT Fixup 扩容与静态保留区冲突时，比较扩容前后目标页的内容，再核对 `loader_fdt_installed` 中的申请结果。
- `cargo xtask axloader build --target riscv64-unknown-uefi --release` 同时生成 loader 与 launcher；首次安装使用 `--fresh`，`EFI/BOOT/BOOTRISCV64.EFI` 是 launcher，主映像位于 A/B 槽。直接执行主映像可以启动内核，但不启用槽位 OTA。
- RISC-V 默认测试先验证三条本地 ESP 路径，再用同一对固件验证 A/B 和网络启动。识别到 A/B 槽位后必须校验状态和摘要，失败时返回错误，不能回退到 ESP 或独立 HTTP 启动。校验通过的槽位使用 HTTP。直接启动的主映像优先读取 `EFI/BOOT/kernel.elf`。不得把本地内核读取或装载错误当作文件缺失。两个来源共用 `BootExecution`，写入失败或 TCP 响应未确认时须撤销已准备的交接。
- 检查固件树头部和全长的 EFI 内存覆盖。EDK II 可在 `BOOT_SERVICES_DATA` 中提供设备树，网络启动先将校验通过的树复制到独立 ACPI 可回收页。共享的 `ValidatedFdt::parse()` 只检查结构和保留区。RISC-V 的 `BootFdt::parse()` 要求 `/cpus/timebase-frequency` 唯一且非零，允许 32 位和 64 位大端编码。核对 someboot 接管后读取的频率与网络计时一致。缺少 RNG 时停止发布身份。
- `Fdt::prepare()` 使用映像内的 128 KiB 缓冲区取得 EFI 内存图，只从 EFI 配置表获取初始树。缺失或无效时在网络初始化前报告 `loader_fdt_unavailable`。ESP 上的 `EFI/BOOT/board.dtb` 不参与选择，RISC-V QEMU 的 ESP initramfs 回退场景放入无效的旧文件验证这一点。
- RISC-V HTTP Boot 未指定 DTB 时沿用固件树。K3 若需要补齐串口中断、监管者 APLIC 和保留区，先确认工具支持 `dtb` 清单扩展。仓库锁定的 `ostool 0.35.0` 支持 `axloader run --dtb board.dtb`。服务端使用预设 DTB 时，确认设备已声明 DTB 能力，并检查服务是否按 `ostool-service 0.3.0` 的顺序先上传设备树，再上传内核和归档。核对 `loader_fdt_installed: source=http`、内核保留区和实际装载地址。遇到 `dtb_prepare_failed` 时检查时基、DT Fixup 和预留冲突。取消后用不带 DTB 的任务验证固件树已恢复。QEMU 组合用例通过 `loader_fdt_page` 检查 EFI 内存图中同一页按持有、释放、重新持有的顺序变化。仅凭 `claims` 数量无法证明页面所有权。QEMU 日志出现 `qemu virt identity fixture` 表示测试固件缺少 DT Fixup，需在实机验证固件修正。
- 排查网络树时只核对根节点直接子节点 `cpus` 的唯一非零时基。`loader_fdt_external_initrd` 表示修正后的 `chosen` 仍带有旧归档地址，移除 `linux,initrd-start` 和 `linux,initrd-end` 后单独提供归档。`loader_fdt_capacity_exceeded` 出现时分别核对合并后的 `no-map` 是否超过 128 段、普通保留区切分 RAM 后的启动输入是否超过 512 项，以及按 EFI 描述符拆分的申请是否超过 512 段。先合并全部静态区间再求交，交换首尾元组不应改变结果。固件树出现 `loader_fdt_firmware_capacity_exceeded` 时，不带 DTB 的任务应在 start 返回 422。取消后创建带有效 DTB 的任务验证恢复。若上传成功但 start 返回 `dtb_prepare_failed`，核对 DT Fixup 后和装载 ELF 后的两次 EFI 快照。两次都要保留固件表并按 MAT 拆分运行时描述符。后一次还要计入实际内核范围，空闲区中间装载内核会新增两项。应用 `no-map` 前按物理地址排序，避免把追加在末尾的低地址内核误当成高地址排除区的一部分。预检保留仅支持 UC 的运行时 RAM 属性，接管内核再按实际能力检查映射。内核仍按最终 EFI 内存图复核。
- QEMU 的 `firmware-limit` 在同一客机内查找上传可接受的容量边界，再上传有效 ELF。检查 start 返回 422，串口依次记录 `loader_fdt_capacity_exceeded`、`loader_fdt_restored` 以及原申请页的 `loader_fdt_page: free`。随后取消失败任务并用正常设备树启动，确认交接资源可复用。
- 网络接收和 DT Fixup 扩容共用映像内的 16 MiB 缓冲区，私有栈最多记录 512 段按地址申请的范围。先申请修正后的静态保留页，再分配 ACPI 可回收页复制最终设备树并安装配置表。新旧 fixup GUID 对应不同 flags ABI，不能按 revision 猜测。返回时恢复旧配置表，恢复失败或表被其他所有者替换时保留页。网络树只能保护此后分配的内存。
- `ValidatedFdt::parse()` 检查完整结构和全部静态保留元组。只有 `/reserved-memory` 的直接子节点描述保留区，内层 NVMEM 布局中的偏移不计入物理地址。零长度 `reg` 作为空占位跳过，非空范围检查溢出。动态 `size` 请求须非零，仅传递给内核，不表示固件已经分配或保护该区。
- 固件树的普通静态保留区要求完整 EFI 保护，可由 `BOOT_SERVICES_DATA` 承载。固件树的 `no-map` 可跨越 EFI 内存图空洞，重叠页只接受未标记 `RUNTIME` 的 `RESERVED`。K3 上排查 `loader_fdt_unprotected_reservation` 时先核对 EFI 描述符，设备地址可能落在空洞内。网络树以 DT Fixup 后的静态保留区为准，对照分配前的 EFI 内存图。空洞保留原约束，空闲页按地址申请为 `EfiLoaderData`，遇到运行时内存或其他不兼容的占用时停止。检查 `loader_fdt_installed` 的 `claims` 区间数，申请失败时从 `loader_fdt_reservation_failed` 核对地址。应用返回时随配置表恢复释放申请，内核接管时由 someboot 在分配前应用保留区和 `no-map`。

#### LoongArch 原生 UEFI axloader

- 构建入口是 `cargo xtask axloader build --target loongarch64-unknown-uefi --release`，
  使用自定义 `os=uefi`、ELF/PIC、LP64 soft-float 目标；最终生成 Loong PE32+
  loader 和 launcher。裸入口先清 BSS、自重定位再进入 UEFI Rust 运行逻辑。
  loader 不链接 ArceOS、ax-net 或 YT6801 驱动；目标 ArceOS 在 EFI 交接后独立启动。
- Native LoongArch 的当前构建链接 ABI 要求每个 `PT_LOAD` 的 `p_vaddr` 与
  `p_paddr` 相等。axloader 按 `p_paddr` 分配和复制，someboot 对 `r_offset`
  加 `load_offset`；该相等关系保证 checked 8 字节目标映射回同一已装载可写段。
  启用 relocation policy 的 ELF 只要任一 `PT_LOAD` 布局不一致就拒绝，即使没有
  RELA section；x86 与 fixed-placement Loong 不受约束，`R_LARCH_NONE` 无写入。
- U 盘安装复用 `build-install-efi.sh --target loongarch64-unknown-uefi --fresh`，
  固件入口为 `EFI/BOOT/BOOTLOONGARCH64.EFI`，与 x86 共用 `EFI/AXLOADER`
  A/B 和持久状态布局。不要把 legacy `.bin` 文件当作原生 EFI 产物。
- 原生回归入口为 `cargo xtask axloader test qemu --target loongarch64-unknown-uefi`，
  使用 `virt`、`la464`、Loong UEFI CODE/VARS 和真实 HTTP ELF 交接。
  必须观察目标 `HOST_CMDLINE`、`HOST_INITRAMFS_PASSED` 和 `Hello, world!`；
  HTTP 成功或 `ready_to_handoff` 不能代替目标执行。SLiRP `hostfwd` 只证明 HTTP，
  真实 UDP 广播发现需要隔离 TAP 或实体板卡。
- LoongArch QEMU 只使用显式设置的 `AXBUILD_QEMU_SYSTEM_LOONGARCH64`，否则按
  `qemu-system-loongarch64` 从 `PATH` 查找；不探测固定 `/opt` 路径或读取环境
  专用别名。显式路径错误由进程启动失败直接报告，不能静默换用其他模拟器。
- LoongArch loader 回归使用 ArceOS payload 验证目标执行、命令行、initramfs 和 OTA。
  AxVisor 宿主和 Linux 客户机由独立的板测覆盖。
  QEMU 网络固件须提供 SNP，profile 提供 virtio RNG。可用成对的
  `--firmware-code`/`--firmware-vars` 选择测试固件。
- A/B 回归用一个待试槽不可加载镜像覆盖真实 `LoadImage` 失败，要求提交失败结果、
  清理 pending、校验稳定槽后回退，并再次启动稳定槽。上传完成仍须验证 PE 契约，
  但 launcher、loader 和回退路径不重复解析 PE 头。
- 固件须提供 SNP，由 smoltcp 提供 DHCP、UDP 和 TCP；不要求固件 IP4、UDP4、
  TCP4 或 Hash2。用 `loader_snp_open` 和 `loader_snp_dhcp` 核对网卡及实际地址。
  SerialIo 缺失时明确诊断，不能回退到自有网卡或串口驱动并称其为原生 UEFI 路径。
- 实机入口为 `cargo xtask arceos test board --board loongson-3a6000-ll --test-case http-boot`。
  最小 Hello 使用单核、`RDRIVE_ACPI_LOAD_AML=0`、上游 ACPI 和 earlycon；
  不启用 PCI、网络、文件系统或虚拟化。应核对自动串口绑定、目标命令行和
  `Hello, world!`，不能把 `ready_to_handoff` 计作目标启动成功。

没有 SPCR 不等于没有 UART。先区分默认控制台声明、DSDT 中的 `PNP0501`
设备资源与 earlycon 输出；Hello 在 AML 关闭时成功，只证明早期输出。
需要交互时恢复命名空间枚举，核对实际 MMIO 与 GSI，再由 `somehal::boot_console`
使用 `console=uart8250,mmio,0x<addr>` 精确选择已经注册的 ACPI 设备。
该参数只选择设备，不创建资源或重新配置线路；无效或未匹配的显式选择必须拒绝，
不能回退到其他串口。`ttyS0` 的 FDT 别名或 SPCR 解析不能替代按地址选择。
Loongson 3A6000 的资源和独立客户机板测契约见
[`docs/design/axvisor-loongson-3a6000-linux.md`](../../../../docs/design/axvisor-loongson-3a6000-linux.md)。

ACPI 统一使用发布的 `7.0.0-pre2`。适配 `Handler` 时返回
`RawPhysicalMapping`，直接读取表的调用方用 `PhysicalMapping::new()` 保留
RAII 生命周期；CPU 迭代器持有 MADT 映射直到遍历结束，不能只保存 `as_ptr()`。
永久固件直映的 unmap 不释放物理 backing。PM1 事件块的状态与使能寄存器分别
映射；GPIO/SerialBus 连接不能作为 GSI 发布。继续严格加载全部 DSDT/SSDT、
传播 AML 错误并终止 Fatal，依赖升级不能退回只记录错误后继续的装配入口。

默认龙芯板卡 CI 使用 `cargo xtask axvisor test board --board loongson-3a6000-ll --test-case smoke`，
原 ArceOS Hello 入口保留为手动诊断。Linux 与 BusyBox 来自受管理的发布镜像，
`image pull` 复用自托管宿主的持久下载缓存并校验 SHA-256；不要每轮清空缓存或
改为编译本地 Linux。`linux.toml` 直接使用完整发布 initramfs，通用镜像准备和
builtin 打包负责传输，不做板级裁剪或替换 `/init`。`prepare-board.py` 只生成
独立磁盘夹具及其宿主基底归档；损坏的 manifest 视为未命中，输出符号链接仍拒绝。
HTTP 上传默认上限为 64 MiB，是服务的 `upload_limits.session_file_max_mib`
策略，当前龙芯服务配置为 128 MiB；不要将默认值误认为硬件限制，也不要为绕过
旧上限保留镜像专用流程。缓存命中和上传成功都不替代实际客户机命令断言。

龙芯宿主网卡枚举还依赖 MCFG 的访问布局。`pcie::ConfigSpaceLayout` 统一维护
标准 ECAM 与 Loongson CFG1 的寄存器地址，`rdrive::AcpiPciEcam` 按 MCFG OEM
兼容项选择布局；AML PCI operation region 与控制器枚举必须使用同一布局。
原生布局使用总线位 16、设备功能号位 8、扩展寄存器位 24 和非根总线位 28。
如果 USB、显示和 SATA 被枚举为 `00:00.x`，先检查布局和配置窗口映射，再检查
网卡驱动。客户机 Linux 板测不覆盖宿主实体网卡；Web 验收还要证明真实 IP、
HTTP 和终端连接。设计和 Linux 7.1 对照见
[`docs/design/loongson-pci-config-space.md`](../../../../docs/design/loongson-pci-config-space.md)。

实际端点 `1f0a:6801` 使用 `ax-driver/motorcomm-yt6801`，不是 Realtek。
YT6801 的原生 INTx 需将 `DMA_MODE.INTM` 设为电平模式；复位的脉冲模式会使
收包完成后没有后续唤醒。PCH-PIC 同时要初始化 HTMSI 转换、HT0 路由与向量，
不能依赖固件遗留状态。网络仍使用固定 CPU 的已有 IRQ/轮询组，不增加定时轮询。


更新固定 Rust 工具链时，比较旧、新 rustc 的 LoongArch 裸机与 musl
`--print target-spec-json`。从 `nightly-2026-09-04` 到 `nightly-2026-11-13`，
裸机目标不变；musl 新增的 `-Wl,--no-rosegment` 属于 CC 驱动参数。
内核自定义目标直接使用 `gnu-lld`，someboot 的 LoongArch 链接脚本已有显式
`PHDRS`；保持 LP64S、禁用 F/D/非对齐指令与内核 TLS 契约，不照搬用户态目标。
编译器变化后重新执行 `loong-standard` 全批次和 Linux 实板验收，以新 ELF 的
真实运行检查汇编字段偏移、FP/TLS、缺页指令与定时器，不能复用旧编译器产物。

SMP 的 `task-stack-guard-page` 保留跨核创建与迁移，但按 QEMU profile 的串口
所有权在主核 0 触发故障。先用 `ax_console_flush()` 排空说明输出，再屏蔽该核
本地 IRQ，使普通 worker/IRQ 不能与紧急接管竞争；同步 page fault 仍可发生。
紧急输出允许有界接管失败，不能靠增加重试预算、睡眠或放宽正则稳定该用例。

UART GSI 不在 PCH 覆盖范围时，继续核对真实 MADT 的 LIOPIC，而不是套用 PCH
输入编号或猜 CPU 线。Linux LoongArch 的 GSI 16 起对应 LIO 本地输入，仍须受
32 输入边界与固件 cascade map 覆盖约束；CPU 父线来自命中位图的 cascade。
版本 1 的 ISR 布局是控制器基址加 `0x40 + physical_core_id * 8`，不能沿用
LS2K FDT 的独立 ISR 默认地址。`LioIntcConfig::from_firmware_routes()` 按 slot
顺序把重叠输入交给首个匹配父线，后续父线仍保留独有输入；ACPI 未覆盖输入保持
断开，不沿用 FDT 补到首个父线的规则。
核对真实启动物理核、LIO/EIO 级联冲突，以及域和 CPU interface 发布早于启用。
只看到 `runtime console active` 或 `irq=None, polling=true` 不能证明中断输入。

固件 UART 可能只为轮询输出配置，运行时 adopt 保留线路和 FIFO 时仍须由驱动
`rearm()` 打开设备自身的 IRQ 输出门控；NS16550 应保留其他 MCR 位，仅使能
OUT2 与所需 IER 来源，不能为此调用完整 startup 或重设波特率。串口停止在某个
字符不代表主任务停在同一源码位置：先把已输出内容与 banner、shell 欢迎语及
后台输出队列区分，再检查 TX 背压、中断和调度。诊断寄存器在现有所有者范围内
采样；紧急接管只作终结性取证，不与普通运行时并行访问。

#### LoongArch EFI 目标启动与通用交接

原生固件启动时，`Arch::efi_enter_kernel` 与 `kernel_entry` 保持镜像自有启动栈的
固件身份映射，直到 `ExitBootServices` 完成；`relocate_kernel_to_vm_code` 再安装
永久直映栈。固件函数可能用自己的栈帧进行设备传输，不能提前把该栈换成内核
专有地址形式。安装启动根表前，按 `__cpu0_stack` 到 `__cpu0_stack_top` 保留
完整的内核专用、不可执行的身份栈映射。最终跳转使用永久直映栈。身份映射随
`set_boot_table` 保存的启动页表保留，次处理器启动仍会取得该表的根地址；
当前实现没有在跳转后单独解除这段映射。
`ax_cpu::boot::install_boot_page_table` 为上下两侧根保留独立寄存器，
所有 `CSRWR` 交换操作都声明输入输出；不能把交换回来的旧值再次写入另一侧根。
`inherited_handoff()` 为真时保留调用方交接的直映上下文，不能
假定已经退出服务的继承路径仍有固件身份映射。定位这类停顿时保留同一 ELF、
固件及设备配置；用实际目标程序完成判据验收，不通过移除显示设备或修改超时绕过。

- PE 数据段的文件区间须满足 FileAlignment，并实际包含全部 RawData 字节。
- 目标退出 Boot Services 后的虚拟地址图不能假设只有 32 项；保留 descriptor stride、version 和尾随字节，避免早期堆分配。
- `Exiting UEFI boot services...` 是视频 ConOut 关闭前的最后输出。3A6000 ArceOS 板测通过 HTTP job cmdline 传入 `earlycon=ns16550,mmio,0x1fe001e0`，让目标早期日志进入同一 UART；不能依赖 USB loader 的 cmdline 自动继承，也不猜测 console 或 guest selector。

- 公共启动资源位于 `someboot::boot_resources`，交接描述、v5 协议和应用元数据位于
  `someboot::handoff`。`boot-resources` 可独立于交接、网络和 OTA 使用；
  `efi-handoff = ["efi", "boot-resources"]` 只开启交接生产。普通 EFI 消费随构建脚本
  派生的 `cfg(efi)`，不能替换成 `feature = "efi"` 或依赖生产端。旧 `efi-loader`、
  `loader_*`、`inherited_loader_slot` 已删除，无兼容别名。
- 原生 `target_os = "uefi"` 的 someboot 仅装配公共模块和固件适配；Cargo 依赖和
  `build.rs` 同时排除内核入口、分页、SMP 与内核链接配置。其他目标保持原有根模块
  及符号路径。不能用反向 feature 控制模式，避免 Cargo feature 合并改变构建。
  `someboot::handoff::load_options` 编码受交接协议约束的命令行。`efi-boot::publish`
  持有配置表、LoadOptions 和 LoadFile2 的 EFI 发布操作，宿主测试覆盖其中的设备路径和
  LoadFile2 回调。someboot 的 `handoff/firmware` 编排实际调用、发布和撤销事务。
- LoongArch 的 EFI 地址别名、重置和继承入口由 `arch/loongarch64/efi` 管理。
  `arch/loongarch64/efi/handoff.rs` 持有原生 EFI 及继承交接上下文，按
  `efi-handoff` 启用。通用配置表、initramfs 和退出启动服务继续由
  `someboot::source::efi` 处理。
- `handoff::source` 在已经重定位的 EFI 入口校验交接表。直接固件启动无记录，pre-EBS 记录提供应用元数据，两者由目标执行 `ExitBootServices`。LoongArch 的 post-EBS 记录须与调用方的直映射及实际目标入口一致，之后只从本地快照取得继承数据。原生加载器撤销失败时保留镜像、未撤销的 backing 和租约，复位后才能继续发布。
- LoongArch 原生 EFI 在固件栈和物理地址空间内完成启动预检及 `ExitBootServices`。首次尝试退出前拒绝时撤销临时配置表与资源分配，并按 EFI ABI 返回状态。退出成功后的运行时上下文通过原固件栈的一次性参数传给内核入口，再由内核的恒等映射栈执行 `SetVirtualAddressMap`。继承入口继续使用调用方保留的直映射，直接接管已退出启动服务的资源。
- AArch64 在分页开启后记录 PSCI conduit。写入 `METHOD` 时暂时屏蔽 DAIF 对应的本地异常，写完恢复原掩码，避免异常关机重入该启动状态。次核发布仍使用已有的架构缓存维护和唤醒顺序。
- `declare_boot_resources!` 写入 `.someboot.resources` 的无指针静态计划，退出服务前校验并预留；
  `__someboot_resources_start/end` 只界定计划元数据，不是实际资源池。无声明时不分配应用池，
  部分失败逆序释放。`Allocation` 是唯一所有者，所有池合计最多 128 个存活区间，
  支持任意顺序释放并用代际拒绝陈旧释放。`ResourceSnapshot` 保存 ID、范围和不可变前缀；
  没有历史水位。继承仅保留接收方静态计划需要的容量，`image`、归档及 `preserve` 显式选择
  存活对象，死亡分配可在继承池内复用；未请求池和多余容量扣除存活对象后回收。
- axloader 自己声明镜像区 32 MiB（`0x200000`）、归档区 256 MiB、EFI 槽执行区
  32 MiB 和固件原文件区 32 MiB。`InitialContents::FirmwareBootImage` 在退出服务前
  读取最初的 EFI 文件；继承阶段仍保留同一来源文件，不能当作当前子镜像。该 loader
  配置要求最初从可读 EFI 文件系统启动，源文件不超过容量；失败时停止必需计划。
  固件文件读取使用固件分配的单页缓冲，再 CPU 复制至内核直接映射；不要把内核
  虚拟地址交给固件 DMA。首个 A.EFI 必须保存原始文件，不能保存已修改的运行数据段，
  否则失败 trial 回滚时稳定槽可能无法重新执行。
- `handoff::protocol::HandoffRecord` v5 沿用 GUID
  `7b9fa931-a25b-d043-b13c-63435428c473`，不包含固定池或 OTA 槽字段。固件活动模式
  不替换内存图；继承模式要求资源由保留的启动内存覆盖，目标及
  initramfs 位于显式存活分配内且不覆盖不可变前缀。调用方镜像可以占用资源池的空余容量；
  `HandoffRecord::validate()` 要求整个存活分配（含归档填充页）由原图的 `BootData` 覆盖，
  且不能与 `caller_image` 重叠。v3 和 v4 通过版本和大小拒绝，v2 旧 GUID
  继续明确拒绝。生产者、
  目标与 A/B 槽必须一起重建。`handoff/received/loongarch64.rs` 将完整记录复制，
  并由 `handoff/received` 保存元数据；内存图恢复属于交接消费，`boot_payload` 仅管理 initramfs。
  消费端在复用共享表前将记录复制
  到本镜像私有存储后再允许复用共享表，避免继承引用被下一次事务改写。
- LoongArch 只接受 little-endian ELF64、`EM_LOONGARCH`（258）和 `efi_pe_entry`；
  EFI ABI 为 `efi_pe_entry(image_handle, system_table)`。段间空洞先清零、复制后刷新
  指令缓存，装载区域与当前镜像重叠时拒绝。固定地址属于 axloader 策略，当前目标
  已占该区时不能猜测 load bias 再覆盖。继承入口恢复内存图并跳过第二次
  ExitBootServices，退出后只能操作预留内存和运行时服务。
- axstd 镜像和 A/B 槽统一通过 `ax-runtime::handoff::enter()` 退出运行时再交接。
  前端入口及 HTTP 路由在 `boot/axloader/src/axstd_loader/mod.rs`，镜像装载、
  载荷所有者和最终进入在 `image.rs`，FAT 槽与状态持久化在 `ota.rs`；不能把
  设备停稳挪入文件存储层，或在交接闭包前释放镜像所有者。
  当前只支持一个运行处理器且不支持用户地址空间交接；应用先完成自己的 I/O 和 OTA 提交。运行时依次封存
  文件系统、停止块控制器并同步 IRQ、join 网络协议及队列任务并确认 DMA 停稳、
  排空并屏蔽串口，最后关闭本核 IRQ、抢占和 clockevent。VirtIO 网卡必须完成
  状态零的 reset 读回；仅关闭 socket、屏蔽中断或隔离旧 backing 都不能证明目标
  可重用原堆。任一步失败或目标返回都复位，不恢复已经退出的运行时。
  `runtime_handoff_devices_stopped` 在块设备、网络和非控制台串口停运后同步写出，
  此时控制台仍需工作线程和中断完成排空。若出现 `runtime_handoff_failed`，按后面的
  阶段和错误定位；只有停运标记不能证明目标已接管。真实目标的
  cmdline/initramfs 与执行输出仍是必需后置条件。
  封存被拒输出 `efi_handoff_seal_failed`，目标返回非 SUCCESS 输出
  `efi_handoff_entry_failed`，协作目标成功返回输出 `efi_handoff_entry_returned: SUCCESS`。
  三者均使用停运后仍可用的同步 emergency console，随后复位，不恢复旧运行时。
  退出时先停其他串口；本核 IRQ/抢占关闭后，选中控制台通过既有终态寄存器所有权
  屏蔽 IRQ 并封闭普通访问，保留 emergency 目的地及 TX 配置。不能先普通 shutdown
  再输出：该操作会撤销运行时路由，早期路径也已关闭，诊断将被丢弃。
  `ProtocolPollRuntime` 的等待谓词必须包含持久的 stop 状态，不能只依赖可被
  `finish_cycle()` 清除的 scheduled 位。返回式 EFI 目标须保留调用方栈、MMU、
  处理器局部状态和中断屏蔽；最小返回 ELF 的真实 smoke 验证零和非零 EFI 状态，
  要求先出现相应返回诊断，再观察复位后的新 epoch 和未改变的稳定 OTA 状态。
- LoongArch 的 `axloader::axstd_loader::handoff` 持有租约、归档和待发布记录。
  someboot 在退出固件服务前安装记录槽，平台接手后由 somehal 管理预留资源池。加载器从
  `axplat_dyn::boot_resources::snapshot()` 一次取得资源和存活分配记录。
  设备停稳、IRQ 和抢占关闭后，`ExecutionSnapshot` 由 ax-mm 的只读表帧遍历、栈与 TLS
  所有者形成，须包含根表跨度和全部中间表帧。someboot 的 `SealedHandoff::publish` 投影内存图并
  无分配地发布 v5 记录，随后由 someboot 调用目标 EFI 入口。目标返回时 `SealedHandoff` 先清除
  记录，再释放归档和租约。
  `BootData` 是本阶段启动占用，`BootReclaimable` 是旧上下文待回收内存，均不能供 early allocator 使用。
  目标在 `axplat-dyn::boot::main` 绑定 CPU-local 后、`call_main` 前调用 `complete_boot_takeover`，
  然后才冻结平台内存列表并初始化分配器。原生 UEFI 的返回式生命周期不经过这个回收点。
  固件 Runtime、系统表及仍可达配置表、ACPI、MMIO、当前镜像及未消费载荷继续保留。
  EFI 配置表仍指向共享记录，不能因接收方已经复制就释放它。
- `take_initramfs_range` 返回不可复制的 `Initramfs`，`bytes()` 借用结束后才能 `finish`。
  `finish()` 产生唯一待移交凭证 `InitramfsReclaim`。整段分配完全留在资源池时退役槽位并记录 `ReturnedToPool` 终态，公开回执仍为 `None`；
  否则通过 `add_boot_memory()` 归还池外完整页。分配器返回非零管理量时 `complete()` 退役原分配，成功后记录
  `Transferred` 回执；退役时发现已验证记录缺失属于不可恢复的内部不变量失败，返回错误且不记录终态或成功回执，启动方不得继续。返回 `Ok(None)` 或错误时调用 `retain()` 消费凭证并记录 `Retained` 终态，原分配
  保持存活且本阶段不再重试。`archive_tail()` 或整段归还资源池时的退役发现记录缺失同样按内部不变量失败中止，不记录 `Retained`。丢弃凭证也记录 `Retained` 终态。保留的资源池记录用于追踪和阻止复用，
  作为存活分配进入下一次交接，不是重试凭证。
  平台 map 冻结后不变；下一次交接只接受启动时归档范围内已归还给普通分配器的完整页。
  验收必须实际从旧镜像、
  资源池和已消费归档取得普通页并写读；分别记录原始回收字节和扣除 allocator 元数据后的管理量。
  somehal 宿主测试以真实 `BootResourceArena` 夹具验证 `ReturnedToPool`、`Transferred` 与 `Retained` 终态；
  隔离的 buddy-slab 分配器测试只证明分配器复用；QEMU axloader 交接用例证明该虚拟平台的真实接管路径；
  EFI 固件路径尚未通过，这些结果都不能当作 EFI 固件验证。
- x86 ELF 使用共同的 `HandoffSpec`。axloader 通过 `someboot::boot_resources::reserve`
  取得目标镜像的固件页，并把独占守卫交给 someboot 的 `PreparedHandoff`。
  someboot 发布 LoadOptions 和 Linux LoadFile2，axloader
  负责 OTA LoadImage/StartImage。返回且固件活动
  时撤销事务、恢复旧表和参数；服务已退出或撤销失败时保留被引用的分配，不再调用
  Boot Services。EFI 服务、地址转换、缓存和继承实现保持具体平台模块，不增加 trait。
- axstd UART 身份来自已激活的 runtime console；无活动 UART 或不需要隧道时显式
  `direct` continue。`run()` 在启动和连接处理后发送 UDP，阻塞接受连接期间不周期
  重发，服务端后上线可按已知 IP 直连。没有可信启动熵时先提交持久 OTA 代次，再以
  代次和运行槽摘要派生身份；继承入口复用父代次，不能退回时间或进程计数。
- FAT 文件为 `axloader/A.EFI`、`B.EFI`、`STATE0.BIN`、`STATE1.BIN`。进入 pending
  前提交 attempted，`ota/handoff.rs` 编解码应用自有槽位与代次，确认要求匹配 ID 和
  来源；未确认复位先回滚。继承槽缺失有效持久状态时拒绝从祖先文件重新建档。
  无效镜像返回 `422 image_digest_or_efi_validation_failed`；实际存储失败返回
  `409 ota_storage_failed`，不得把写满或 Flush 失败报告为镜像格式问题。
- 旧镜像范围由运行时控制台的 `axloader_memory inherited=0/1 start=... bytes=...` 报告，
  只使用最后一次冷启动记录及其后的继承记录。早期 `KImg` 内存图可能不被 CI 捕获，
  不能用它确定验收地址；仍须验证两级 loader 实际镜像页都能重新分配并写读。
- 完整验证使用 `python3 boot/axloader/scripts/loong-qemu-smoke.py`：先运行无
  网络、OTA 和交接生产端的资源应用，再通过同一 QEMU 模板创建独占 FAT、QMP 与
  空闲端口。loader 的构建配置声明 `to_bin = true`，让 `arceos build` 在准备 FAT 前
  通过既有转换生成 EFI `.bin`，验证时应移走旧 `.bin` 核对冷构建。
  覆盖写满状态保持、HTTP 幂等与拒绝、真实 trial、QMP 复位回滚、旧确认
  拒绝、再次确认及复位后稳定摘要持久化；上传独立 helloworld ELF 与宿主归档后，必须观察目标
  `HOST_CMDLINE: axloader-positive=1`、`HOST_INITRAMFS_PASSED`、`HANDOFF_MEMORY_RECLAIM_PASSED`、
  `HANDOFF_INITRAMFS_RECLAIM_PASSED` 和 `Hello, world!`。
  `ready_to_handoff` 单独出现只表示准备交接，`qemu-loongarch64.toml` 仅证明网络
  服务启动。AArch64 EFI 镜像生成、LoongArch 非 EFI 和 UHI handoff 不在该门禁范围。

- 首条可靠输出前失败时加入 `-S -s`，在复位处停止并连接 GDB。
- 加入 `-d int,cpu_reset,guest_errors` 记录陷阱、复位和无效客户机访问。
- 用短串口标记隔离阶段，例如 `E` 表示固件入口，`M` 表示内存映射，`X` 表示退出启动服务前，`x` 表示退出后，`P` 和 `p` 表示分页前后，`T` 表示陷阱向量后，`S` 表示释放次处理器前。
- 最终提交前删除标记，除非它们成为长期诊断接口。
- QEMU 由 `ostool` 启动时，临时修改本地 ostool 或 `xtask` 包装，不要手工拼接不同命令。复现命令必须忠于失败路径。

Intel HDA 的 PCM QEMU 契约要求在 80 ms 内再次轮询；共享宿主长暂停可导致合法的
`Device` 拒绝。该作业使用 `ubuntu-base` 独立虚拟机和标准容器，保留全部波形校验，
不要放宽驱动门限。本地 QEMU 11.1.1 的 x86 启动链在 `icount` 下触发了
`Bad icount read`，不为此用例启用该选项。

## 症状分类

| 症状 | 首要检查对象 |
| --- | --- |
| 停在固件退出处 | 内存映射键、退出后启动服务调用、退出后控制台、交接地址、陷阱向量前异常 |
| 启用内存管理单元后立即复位 | 页表根、身份或当前映射、屏障与地址转换缓存刷新、跳转目标 |
| 高地址取指错误 | 内核高地址映射、重定位偏移、符号地址基准、直接映射窗口 |
| 地址转换缓存填充递归 | 填充向量地址、栈映射、处理器映射、控制与状态寄存器顺序 |
| 次处理器无输出 | 先检查逐处理器 `KICKED/ALIVE/SHOULD_ONLINE` 与活动启动句柄；再查体系结构唤醒、启动参数、缓存刷新、栈、逐处理器基址、陷阱和逻辑标识。第二次 `start_secondary_cpu` 必须返回 `StartupInProgress`，不能自旋。x86 的 SIPI 必须是 `APIC_DM_STARTUP` 即 `0x600`，句柄丢弃或超时后不能清除所有者。 |
| ArceOS 工作但 Starry 失败 | 根文件系统准备、标准库或 musl 二进制接口、控制台输入功能、终端假设、控制程序尺寸 |
| Starry 命令行工作但分组测试失败 | 生成运行器路径、复制文件、成功匹配规则、`shell_init_cmd` 与 `test_commands` |
| AArch64 Axvisor 停在第一次动态设备读取 | `KernelMmu` 未选择 EL2、活动页表错误、陈旧 `TTBR0_EL2` 启动页表 |
| Phytium 客户机停在 `arch_timer` 后 | 继承的板卡测试处理器上限、虚拟处理器掩码后备、虚拟定时路由 |
| Axvisor 构建成功但 QEMU 挂起 | 固件路径、虚拟化扩展 QEMU、客户机映像、动态平台内存映射、退出固件后的转换 |
| 虚拟输入输出块设备缺失 | 外围部件互连总线命令启用、传输、设备映射、直接内存访问转换、根磁盘参数 |

## 验证命令

LoongArch 动态平台按下列层级验证：

```bash
cargo xtask test --since <committed-base>
cargo xtask ktest qemu --workspace --arch loongarch64
cargo xtask arceos test qemu --arch loongarch64
cargo xtask starry test qemu --arch loongarch64
docker run --rm -v "$PWD:/workspace" -w /workspace \
  ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest \
  bash -lc 'cargo xtask axvisor test qemu --list --arch loongarch64'
docker run --rm -v "$PWD:/workspace" -w /workspace \
  ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest \
  bash -lc 'cargo xtask axvisor test qemu --arch loongarch64 --test-case qemu/loongarch64/smoke'
```

修改相关 Rust 逻辑时，在格式化后执行定向静态检查：

```bash
cargo fmt
cargo xtask clippy --package axbuild
cargo xtask clippy --package someboot
cargo xtask clippy --package ax-cpu
cargo xtask clippy --package axplat-dyn
cargo xtask clippy --package ax-driver
```

软件包集合按实际差异调整。只修改技能文档时不需要运行静态检查。

Starry 的 eBPF `kret`、`mytrace`、`rawtp`、`upb`、`upb2` 的 x86_64 配置同样使用 `uefi = true`、`to_bin = true`。这些配置的结果判断必须晚于内核启动：eBPF 常驻示例等待加载和附着后的就绪输出；就绪输出不证明探针事件已正确处理。

Starry `qemu/system` 在 AArch64、RISC-V 与 x86_64 上要求 xHCI 使用传统 PCI 中断时，配置 `nec-usb-xhci,id=xhci,msi=off,msix=off`。QEMU 8.2.2 的 `qemu-xhci` 不暴露 `msi`、`msix` 属性，不能把上述开关加到该模型；用 `qemu-system-aarch64 -device nec-usb-xhci,help` 核对属性。单个 `qemu/system/test-dup2` 等子用例仍继承分组设备拓扑，设备参数错误会在子用例运行前终止 QEMU。
## ax-cpu 的启动与客体翻译边界

AArch64 的 `ax_cpu::boot::El1::enter`、`El2::enter` 负责异常级寄存器及最终 ERET，并在最后机器窗口用 x0 传递启动参数。someboot 继续拥有主次核栈、元数据发布、计时器模式选择和固件编排；不得依赖普通 Rust 调用后 x0 恰好保留次核元数据地址。早期向量由 `BootTrapHandler` 提供策略，CPU 向量按实际 EL 捕获 ESR/FAR，不能在 EL2 分派时读 guest ESR_EL1。

EL1/EL2 页表分别使用 `El1Pte`、`El2Pte`，启动 feature 只选择消费者采用的格式。EL2 stage-one 的 XN 与 EL1 PXN 不同；排查时同时检查实际取指和 someboot 描述符在运行期 CPU 格式中的解释。

`El2::flush_tlb` 只维护宿主 EL2 stage-one。客户机表使用 `virtualization::invalidate_guest_translations_inner_shareable` 的客体域广播，或在已安装 VTTBR 上调用 `invalidate_current_guest_translations`。不能用 VAE2/ALLE2 失效客体映射。`guest-entry-stage2` 用例在 CPU 0 客户机已缓存数据翻译后，由 CPU 1 完成 break-before-make，并检查客体最终读取新物理页。开始客体前必须等更新线程完成 CPU 1 亲和性握手，避免继承 CPU 0 亲和性导致测试自身挂起。

ArceOS 的用户态 CPU 集成镜像使用 `freestanding = true` 构建配置，经共享 `BareKernelLinkMode::Pie` 选择裸机 JSON、core/alloc 和真实内核链接脚本。普通 RustStd 镜像仍为默认值。不要用内核 TLS 存储绕过 `uspace` 的寄存器所有权契约，也不要用缺少 `-Tlinker.x` 的普通裸机链接替代完整启动映像。

AArch64 的 PMU `exclude_kernel` 只过滤计数事件；[IRQ 是异步异常](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/Exception%20model.pdf)，不能据此要求溢出 IRQ 一定打断 EL0。[用户入口用例](../../../../tests/system/arceos/common/cpu/src/user_entry/aarch64.rs)用 `PMOVSSET_EL0` 先触发真实 EL1 IRQ，检查内核 PC/SP 后清除并重装计数器，再要求真实 EL0 IRQ 满足原 PC/SP/FP 契约。Kernel 快照不得写入用户成功状态；缺少真实 User 快照仍必须失败。注入时保持本地 IRQ 关闭并结束 PMU 独占借用后才开放 IRQ，保留原 60 秒 QEMU 截止时间。

异常修复表保留链接时原位记录，不能在每核初始化时排序。AArch64、x86 和 LoongArch 的字段相对偏移会在原样移动表项后指向错误位置；RISC-V 当前格式以 section 起点为基址。CPU 使用只读查找，无需初始化锁或堆分配。`common/cpu/src/user_entry/fixup.rs` 用逆序记录和实际缺页验证这一契约，不能用源码字符串断言替代。


x86 的启动异常由 `ax_cpu::boot::BootVectorTable` 和共享 GPR 保存片段维护。IDT 门保存绝对代码地址，因此必须在实际使用的映射下构造；不能在移除低地址启动映射后重装旧表。调用方保持表地址不变，恢复原 IDT 后才能释放。`cpu/paging` 通过实际 INT3、someboot 策略返回和恢复运行期 IDT 验证该契约。最终栈切换由 `boot::jump_to` 安装满足 ABI 对齐的零返回槽。

LoongArch 和 RISC-V 的早期异常入口也归 CPU，someboot 仅实现 `BootTrapHandler` 的处理策略。LoongArch 启动与运行期使用同一四级 walker/refill；启动表安装和 DA/PG 转换分别通过 CPU boot 接口完成。RISC-V 的 T-Head 维护接收 `PhysicalCacheRange`，地址转换及 DMA 方向由平台决定，不能将虚拟地址直接交给物理 cache 指令；局部失效与 AArch64 共用 `ax_cpu::cache::plan_dcache_invalidate`，仅对完整对齐行执行 `dcache.ipa`，非对齐边缘行执行 `dcache.cipa` 以免丢弃相邻脏字节，且存在边缘清理时在维护前发出方向屏障。

四架构的 AxVM 映射变更由控制 owner 准备新的页表根，关闭入场并逐 owner 确认卸载；设备和在途内存访问也静默后才安装新根。收齐可能缓存旧翻译的 pCPU 失效确认，发布新 revision 后才退休旧根和 backing。安装或失效失败保持入口关闭并保留新旧资源；SVM 依赖每次 VMRUN 必经 FlushAll 的逻辑退休契约。LoongArch 的客体域采用 `INVTLB_ALLGID`，不能将宿主 INVTLB 视为所有 guest ID 的失效证明。


## AArch64 宿主虚拟化初始化与致命异常

`VmManager::new` 必须在每 CPU 的 `PreemptIrqSaveGuard` 之前完成 `prepare_host_virtualization`。`gic::host::HostGic` 同时发布已发现的 CPU interface 与已解析的 maintenance IRQ；失败不发布、不启用硬件。IRQ、VGIC save/load 和 maintenance enable/disable 仅通过 `OnceLock::get` 读取完成态，不执行 FDT 解析、rdrive 查找或等待初始化。不要在 `init_vm` 或线程创建入口添加预热：VM 创建晚于宿主虚拟化启用，预热不能表达此生命周期约束。

对照 Linux `8cd9520d35a6c38db6567e97dd93b1f11f185dc6` 的 `kvm_vgic_hyp_init`、`kvm_vgic_cpu_up` 和 `kvm_arch_enable_virtualization_cpu`：全局探测和 IRQ 解析先于每 CPU 硬件使能。AxVM 的 maintenance IRQ 仍沿现有退出路径折叠 VGIC 状态，本次不改变客户机 EOI/IRQ 退休协议。

AArch64 客户机向量中的致命宿主异常通过 `ax_cpu::trap::fatal::FatalTrap` 静态交给 `ax-runtime::panic_output`。运行期屏蔽中断并读取已安装 CPU-local 区域，不能通过 `this_cpu_id()` 取得任务抢占守卫，不能依赖 `SP_EL0` 或 `TPIDR_EL0` 仍属于宿主任务。输出只使用 emergency console；递归和并发终止复用 `axpanic`，不进入应用的 Rust panic hook，不回溯未知栈，不仅停驻持锁 CPU。该路径要求有效宿主栈和 CPU-local 区域；它不实现 Linux nVHE 的独立 overflow stack 或异常表恢复/宿主现场切换。

旧 `el2-fatal` 与 `el2-fatal-foreign-context` 专项曾用于四核 EL2 同步异常、应用 panic hook 绕过及清空 TLS/任务锚点后的诊断；这两个测试专用入口已随 #2450 移除，当前发现器不接受它们，不能把历史结果写成当前套件覆盖。若恢复相应验证，应在实际异常路径确认 `ARCEOS_PANIC_EMERGENCY` 和固定 BRK syndrome，并拒绝进入应用标准库 panic hook；常规 panic 与 browser-console 是不同的验证边界。

## 用户可执行页与指令缓存

Starry 的可执行文件页、COW 拷贝及预填充由 `PageObject::prepare_executable_mapping` 在可执行 PTE 发布前完成缓存同步，mprotect 同样先同步被保留的叶子页。AArch64 使用直接映射别名清理 D-cache 到 PoU，再以 `ic ialluis; dsb ish; isb` 完成 Inner Shareable 指令缓存失效；远端 CPU 的用户异常返回提供 context synchronization。只执行 TLBI、加原子屏障或只在首次进入用户态清缓存不能覆盖后续缺页。

对照 Linux `8cd9520d35a6c38db6567e97dd93b1f11f185dc6` 的 `__set_ptes_anysz -> __sync_cache_and_tags -> __sync_icache_dcache`。用 `cargo xtask starry test board --board orangepi-5-plus --test-case exec-cache` 验证文件页内核写入后的重新取指；QEMU 只作为执行路径检查，不作为 I-cache/D-cache 实机红绿证明。完整所有权与证据见 `docs/design/user-executable-cache-coherence.md`。

## SG2002 SD 临时启动

LicheeRV Nano SG2002 已验证可以由 U-Boot 从 SD 第二分区加载 `cargo xtask`
生成的同一份 Starry FIT，避免反复通过 115200 波特率串口传输内核。先在板端
核对 FIT 的 SHA256 和字节数并执行 `sync`，保留原 Linux 内核、`fip.bin` 和
持久 U-Boot 环境。以下路径为临时镜像示例，`setenv` 后不执行 `saveenv`：

```text
ext4ls mmc 0:2 /root
ext4load mmc 0:2 0x82200000 /root/starry.fit
setenv bootargs 'root=/dev/mmcblk0p2 rootwait rw console=ttyS0,115200 earlycon=sbi riscv.fwsz=0x80000 init=/bin/sh HOME=/root TERM=linux PS1=starry-voice> PATH=/usr/sbin:/usr/bin:/sbin:/bin -- -i'
bootm 0x82200000
```

此配置只被动等待行首 `(?m)^starry-voice>`，不设置会在 bootargs 回显中命中的
`shell_prefix`，看到真正的提示符后再发命令。需要自动 shell 步骤时，按后文
“宿主 initramfs”在 shell 内派生提示符。串口归单个完整事务独占；上传子进程
释放端口不表示其父脚本已结束。每次运行使用独立日志，避免截断仍在写入的文件。

2026-10-07 的实板中，Starry 新写文件经校验和 `sync` 后暂未出现在 U-Boot
`ext4ls` 中；原 Linux 启动后能读到同一散列，Linux 同步并正常重启后，U-Boot
成功加载。遇到相同现象先通过原 Linux 检查，不重写 SD 或直接判定文件丢失；
具体日志恢复或目录索引原因仍需另行定位。Starry 软件重启未回到 U-Boot 时，
先核对实际输出，再请求物理 RESET，不循环重发重启命令。Linux 正常重启需要
等待服务关闭，不能把中途仍有 shell 回显当作失败。

当前固件继承的串口线路为 115200。临时文件传送应保留该线路配置，仅调整
回显和原始输入模式；不要根据尚未与硬件同步的 `Terminal::default()` 波特率
重设设备。本次显式写入 115200 后，宿主 120192 才能稳定通信，复位后恢复
115200；这是分数分频支持的诊断线索，不是所有 SG2002 的固定波特率约定。

## 宿主 initramfs

板卡测试停在 systemd 的 `Freezing execution`，或 BusyBox 持续启动不存在的
`/dev/tty1`～`/dev/tty6` 时，先检查实际 `init=` 与根文件系统，不能仅延长超时。
等待测试 shell 的 `board-*.toml` 使用 `BoardRunConfig.boot.cmdline` 明确指定
`init=/bin/sh`，设置 `HOME=/root USER=root HOSTNAME=starry`，在 `--` 后传入
`-c "cd /root; export PS1=$USER@$HOSTNAME:~#; exec /bin/sh -i"`。
提示符只在 shell 中派生，不能把完整 `shell_prefix` 写入 cmdline，否则内核
打印参数时会触发测试步骤，命令会在运行时控制台接管前发出。
这是完整 cmdline，需保留实际 `root=`、`console=` 与 `earlycon`；仅加
测试 shell 参数会覆盖固件的串口选择。VisionFive 2 保留
`console=ttyS0,115200 debug rootwait earlycon=sbi`，JL LSGD2K10 保留
`earlycon`。OrangePi 5 Plus 和 SG2002 使用
`/dev/mmcblk0p2`，ROCK 4D 使用 `/dev/mmcblk0p3`。Axvisor Starry guest 在
`[kernel].cmdline` 中指定同样的客户机启动条件，不改宿主 cmdline。
确认提示符后仍须执行用例命令并检查成功标记；该测试模式不证明 OpenRC
生命周期或完整的终端作业控制。普通启动的可选 cmdline 仍可省略。

U-Boot 回显命令在中途缺字、尾部丢失或重试内容交错时，先区分固件命令行
长度限制与串口输入未被消费。宿主 `write_all`、`flush` 成功不能证明目标已
处理输入；`uboot-shell 0.2.9` 的 `UbootShell::cmd` 在回显开启的控制台中逐字节
等待设备确认，缺失回显时中断并重新取得提示符，不盲目重复整行。核对完整
`setenv bootargs` 的回显、`printenv bootargs` 和内核实际 cmdline；不要通过
缩短有效 cmdline 或恢复服务端持锁 `tcdrain` 掩盖输入流控制问题。该修复不
改变固件自身的命令行容量，YMODEM 二进制传输也不走命令回显路径。

宿主归档的构建、交接、预留、解包、根选择与回收顺序见
[`docs/design/host-initramfs.md`](../../../../docs/design/host-initramfs.md)。
诊断 QEMU `-initrd`、FIT ramdisk 或 UEFI/HTTP Boot 时，先区分宿主归档与
Axvisor Linux guest 的 `ramdisk_path`。FDT `linux,initrd-start/end` 必须在
页分配器启动前预留，按页扩展的范围也必须位于 RAM。UEFI 与 FDT 同时存在时，
UEFI 内存图负责 RAM 分类。FDT 保留区只覆盖已有 RAM 描述符，已有 MMIO 保留设备内存类型，内存图之外的条目留给相应设备使用。LoongArch UEFI 入口不能再次清零
已保存交接状态的 `.bss`。若要对固件 PE zero-fill 做兜底，必须在最早的
LoongArch EFI PE 裸入口、任何 Rust prologue 和重定位之前完成；用 PC-relative
边界和普通 store，保留固件参数与返回栈，不能在 `kernel_entry` 的 EFI 分支
再次清零。需要验证 zero-fill 时，可以把 PE 尾部扩成实际
非零 raw 数据作 QEMU 对照，但该实验不单独证明真实固件违反了清零约定。
启动规划在同一份内存清单中将 EFI、DT 和继承归档的可回收完整页登记为
`ReclaimableInitramfs`。`phys_ram_ranges()` 包含这些直接映射的 RAM 页，
启动分配器只取 `FREE`。LoongArch 继承接管时直接更新上一阶段可回收区域
的归属并保留其他区间的映射属性。

核对 `plan_archive()` 的完整页范围。x86_64 的低 2 MiB，以及 LoongArch 直接和原生 EFI
启动时的低 256 MiB，在解包后也不能加入普通分配器。只要完整页与固定保留范围相交，
整个归档仍可解包，但清单中不应出现对应的 `RECLAIMABLE`，且 `Initramfs::finish()`
必须返回 `None`。LoongArch 继承启动使用交接记录中的原始分配。退出 EFI 启动服务
失败时应保留暂存记录，只有成功候选能在 `execute_primary()` 中发布归档并清理暂存状态。

可回收归档属于物理 RAM，但在解包完成前仍须排除在
启动分配器之外。UEFI/HTTP 镜像必须在 `ExitBootServices` 前完成读取和校验。
UEFI 配置表和 ESP cmdline 含内部 NUL 时必须拒绝，不能静默截断启动参数。
内置归档通过同一解包器，但不能代替外部传输验证。
核对 KImage 时同时看镜像实际末尾、物理占用范围和页表映射范围。
`kimage_range()` 的占用和 `kimage_mapping_range()` 的镜像别名都应止于镜像末页的结束地址。
大页只用于范围内部满足对齐和长度的部分。若把映射长度向上扩至 2 MiB 的倍数，
相邻设备或固件页可能多出可写、可执行的别名，邻接的 `no-map` 页也可能令预检失败。
用非 2 MiB 对齐的镜像及紧邻的保留页、外部归档检查区间归属。
将 `no-map` 放在镜像末页之后时应能启动，排除页与镜像相交时必须拒绝。
实机 KImage 错误先用不经过 stdio、
堆或 CPU-local 的 earlycon 输出 Conflict/Capacity 及区间，再终止；std panic
自身可能发生次生异常并掩盖原始错误。
启动 UART 窗口以整页为单位检查。已有 MMIO 页通过保护范围检查后可以复用。
可信命令行或固件 UART 资源可登记 RAM 之外的设备页。只有独立设备节点能确认
`Free` 页中的设备窗口。原始 FDT 保留区覆盖寄存器只说明页被占用，`Reserved` 保持原归属。
映射与占用检查同时覆盖映像实际映射范围、逐核区、资源池、initramfs 及固件数据。
EFI 使用退出服务时快照中的原始 descriptor 区分 Runtime Services、ACPI、NVS 和保留表的 backing。
ACPI 还按 RSDP、根描述表、被引用的描述表以及 FADT 指向的 DSDT 和 FACS 的真实范围排除交集。
ACPI 1.0 的 RSDP 只覆盖 20 字节，2.0 及更高版本才检查扩展字段和声明的完整范围。
EFI 资源池和 initramfs 由固件在退出服务前分配。启动 UART 登记约束退出服务后的
someboot 和操作系统分配器，遇到固件先前分配的交集时拒绝启用 UART。

LoongArch 固件可能把 UART 页包在大块 `Reserved` 中，QEMU 也可单独提供 `Mmio`。
3A6000 实板提供 ACPI，缺少 DTB 和 SPCR。该固件把低地址设备窗口
`0x10000000..0x20000000` 标为 `RUNTIME_SERVICES_DATA`，属性为 `UNCACHEABLE | RUNTIME`。
运行时映射和启动串口预检使用同一识别规则。内存图附带的 RO、RP、XP 能力位不影响该窗口的设备归类。
UART0 位于手册定义的芯片配置寄存器页 `0x1fe00000..0x1fe01000`，启动参数为
`earlycon=ns16550,mmio,0x1fe001e0`。在该页没有 RAM 或受保护表数据交集时，精确的原始
EFI 描述符与寄存器布局允许沿用非缓存 DMW。窗口保持设备内存归属，并从分配器排除。
缺少这份原始描述符时，继承路径只依据已验证快照和已知设备页判定。
其 DSDT `\_SB.COMA` 供运行时枚举。用原有 `http-boot` 用例验证命令行回显、
UART0 重绑和 `Hello, world!`。
[Loongson 3A6000 用户手册（§3.1、§15.1）](https://www.loongson.cn/uploads/images/2024072510054986439.Loongson3A6000%20user%20book_V1.2.pdf#page=169)


AArch64 的 UEFI/ACPI GICv2 启动使用 MADT 的 GICD 和已启用处理器的 GICC，沿用 FDT 路径
的控制器初始化与 IRQ 域。GIC 版本为零时，只有无 redistributor 描述且 GICC 提供共用的寄存器地址才走旧式 GIC 路径。
先注册 GICv2，再从 GTDT 取当前模式的定时器 PPI。EL1 物理、
EL1 虚拟和 EL2 物理定时器各读自己的资源，各 CPU 的本地控制器就绪后配置触发方式。
有 DTB 时从 DTB 读取 PSCI method。ACPI 启动从 FADT 的 ARM Boot Architecture Flags
读取 PSCI 支持及 HVC/SMC 调用方式。缺少 PSCI 支持标志时保持不可用。

LoongArch 的 AML 初始化失败时，保留原始错误并离线提取 DSDT/SSDT，
通过真实解释器入口复现；不要把 tables-only 模式当成无损替代，也不要永久保留
全表转储框架。解释器缺陷应在上游 ACPI 仓库修复，项目只保留平台适配。
离线验证必须使用真实解释器和同一样本、同一判定；真实表访问芯片寄存器而
离线 Handler 不具备硬件能力时，应停在第一处访问并报告，不能返回猜测的零值。
接入上游修复要核对实际生产入口的失败语义：部分版本的
`Interpreter::new_from_platform()` 会记录表错误后继续返回成功，不能用单独
`load_table()` 的红绿结果证明其严格失败。rdrive 的严格装配使用公开
`Interpreter::new()` 与逐表 `load_table()`，同时保留 `Fatal` 的终止策略；
不发布部分命名空间，也不把丢弃解释器当成已执行 AML 硬件写入的回滚。
UEFI 实机在 `VM Load Offset` 后、`Memory Map` 前异常时，也要检查启动内存图
排序是否间接申请了全局堆。`sort_by_key` 的稳定排序可能在描述符较多时分配
scratch buffer；此时全局堆尚未初始化，应使用不分配堆的 `sort_unstable_by_key`。
检查 `early_init()` 与 `print_memory_map()` 两处，QEMU 中较短的内存图可能不会
触发分配分支。panic 后的日志递归可能进一步覆盖启动栈和 vtable，必须用精确
EFI 对应 ELF 定位原始阶段，不能把最终 callback 异常直接当作首因。
FIT 或 FDT initramfs 在 `VM Load` 后、`Memory Map` 前停住时，核对
`boot_payload::publish()` 的实际机器码。该发布只由启动 CPU 在次处理器和
消费者启动前执行，必须使用普通 load/store；AArch64 在 MMU 开启前不能
依赖 `LDXR/LDAXR` 等独占原子操作完成。运行时一次性领取由 somehal 持有同步状态。
x86_64 的 Rust 入口已在长模式分页环境。次核跳板设置 CR0.PG 后加载对齐的启动栈顶，
压入一个零返回槽，再跳转到 C ABI 入口，保证进入时 `RSP + 8` 按 16 字节对齐。
主核在固件调用结束后屏蔽本地 IRQ，随后切换到最终页表并安装启动 IDT。
LoongArch 直接入口先设置直接映射窗口和 CRMD.PG；EFI 初始路径由固件提供翻译，
交接记录仍由启动主核以普通读写初始化。
主核跳转到 `__someboot_main` 前使用已保留的启动栈和独占控制台状态。
入口宏导出无参数且永不返回的 `unsafe extern "C" fn() -> !`。
启动路径只在主核的最终映射栈上进入 `__someboot_main` 一次，保持本地 IRQ 屏蔽，且此时尚未启动次核。
入口宏在内核函数体前调用 `somehal::initialize_primary_runtime()`，构造类型化逐处理器数据，接收早期控制台，再发布逐处理器启动元数据。x86_64 还会发布 TSC 信息。
在串口移交前，平台紧急字节输出经 someboot 的独占访问守卫写入早期控制台。
早期控制台移交前，启动异常通过可用的早期控制台输出后停机。核对 MMU 打开前的异常路径时，
可在 QEMU 用 GDB 向 MMU 切换入口注入未定义指令，确认抵达 `abort_boot`。
动态平台先绑定主核逐处理器区，再调用 `somehal::initialize_boot_resources()` 接收
资源池和 initramfs。资源池由 someboot 提供，由启用 `someboot/boot-resources` 的 EFI 映像声明和预留。启用 lockdep 时，接收过程中的锁会读取当前处理器的任务状态。
内存接管在资源接收完成后执行。
串口接管、次核报到和 initramfs 的运行时领取由 somehal 同步。SBI 控制台读写经过接管门禁，沿用调用方的 IRQ 状态，UART 寄存器访问使用关中断锁。LoongArch 运行时复位和关机消息由 somehal 交给运行时日志。加载器拥有镜像交接事务，并将归档页的已完成回收记录显式传给 LoongArch 内存图导出。
次核开启分页并切到自身的映射栈后，以本核的只读启动记录进入 `__someboot_secondary`。
somehal 完成报到、放行、逐核绑定和本地 IRQ 初始化后，再调用 `__somehal_secondary`。
两个回调都使用 `unsafe extern "C" fn(&PerCpuMeta)`，回调返回后由 someboot 停驻该核。
若回调函数体声明为 `-> !`，入口宏保留该类型约束，编译器会拒绝任何可以返回的函数体。
主核通过 `BootLocalWord` 读写启动串口状态。串口接管的守卫保持 `InUse`，直到 somehal 接收并安装运行时回调。接管期间的诊断重入直接返回，次核通过现有架构启动发布顺序读取回调。
固件准备在独占的 `FirmwareBootContext` 内进行。协议的借用必须在消费该上下文前结束，
退出前关闭所有文件和协议并撤下固件串口输出。固件内存图在运行时地址转换前保留系统表和配置表的物理页。LoongArch 已退出服务的继承路径直接恢复经过验证的快照。
AArch64 的 Linux `Image` 同时保留 `-kernel` 入口和 EFI PE/COFF 入口。EFI 路径在固件原栈、
原异常级和原地址空间准备资源、读取 RNG、执行 `ExitBootServices`，并完成运行时映射交接。
PE 入口先用汇编保留固件参数并完成重定位，再进入 Rust，避免编译器生成的栈保护前序代码读取尚未修正的 GOT。
重定位表校验失败时，PE 入口恢复固件栈并返回 `EFI_LOAD_ERROR`，此时尚未调用 Boot Services。
交接后才屏蔽本地 IRQ、切换栈或异常级，随后安装 someboot 异常向量。`finish_primary` 建立
启动内存图和逐核保留区。`__someboot_main` 进入最终映射后，由 somehal 登记保留的运行时表。
AArch64 保持独立的两条 EFI EL2 到 EL1 启动验证。DTB 用例关闭 ACPI，检查原有交接顺序。
ACPI 用例启用 GICv2，由 SPCR 选择 PL011，并额外检查实际串口重绑和运行时 ACPI 平台。
两条路径均检查退出服务前后的异常级及资源池。已有 DTB SMP4 用例验证显式
`earlycon=pl011,mmio,0x09000000`。ACPI SMP4 复用 `task-ipi`，检查 MADT、GTDT、
四核在线、各核本地定时器回调及跨核 IPI 回调。关闭 QEMU virt 的 `virtualization` 可验证 EL1 固件。

```bash
FEATURES=boot-resources-smoke cargo xtask arceos qemu -p arceos-helloworld --arch aarch64 --smp 1 \
  --qemu-config apps/arceos/helloworld/qemu-aarch64-efi-el2.toml
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/axbuild/aarch64-efi-acpi" \
  FEATURES=boot-resources-smoke cargo xtask arceos qemu -p arceos-helloworld --arch aarch64 --smp 1 \
  --qemu-config apps/arceos/helloworld/qemu-aarch64-efi-acpi-el2.toml
cargo xtask arceos qemu --arch aarch64 --smp 4 \
  --qemu-config tests/system/arceos/qemu/boot/gicv2-boot/qemu-aarch64.toml
cargo xtask arceos test qemu --arch aarch64 --test-group rust --test-case task-ipi
```

AArch64 和 RISC-V 在切换前查询启动页表，逐页核对最终 UART 地址的物理页、
读写权限、不可执行和平台支持的设备属性。可选 UART 映射失败在旧地址仍有效时报告，
并在切换前退休该 UART。重绑失败移除失效 UART 后才恢复输出。没有可用后备输出时，
保留诊断到正式控制台可用。跨重定位的诊断只保存错误类别和数值地址，正式输出时在当前映射下格式化；
启动阶段写入的字符串指针不会被 ELF 重定位表修正。映射或重绑失败后继续保留 UART 页的内存归属。
AArch64 的 `qemu-aarch64-deferred-uart.toml` 用无效的 PL011 访问模式触发早期错误，
要求独立探测的运行时串口打印 `EARLY_UART_INIT_FAILED` 后应用继续启动。

RISC-V 主核在进入分页前读取时钟频率，分页前的页表查询沿用已构造的启动页表，之后读取本核 `satp`。
启动页表根分配失败时，`abort_boot()` 通过早期串口报告后停机。
AArch64 和 RISC-V 建立启动页表失败也走这条路径，直接保留 `PagingError`，避免在运行时分配器初始化之前分配堆内存。
`someboot/clippy.toml` 限制本 crate 源码中的原子类型、`StaticCell` 和 Rust 线程内存屏障。
AArch64 产物检查分别核对 EFI 和裸机的早期函数及可达辅助函数，防止通过依赖或内联汇编引入独占读改写。
各体系结构的缓存维护和次核发布屏障继续承担原有职责。
QEMU 定向回归使用 `cargo xtask starry test qemu --arch aarch64 --test-case
qemu/host-initramfs`、`qemu/host-initramfs-disk-fallback`，以及 `cargo xtask
axvisor test qemu --arch aarch64 --test-case qemu/aarch64/memory-web/memory-root`。
axbuild 读取 case 下的 `host-initramfs.toml` 生成归档，内存根用例不接磁盘，
磁盘回退用例保留主 rootfs drive。ArceOS 的内建和外部镜像测试命令见设计文档。
Axvisor 宿主 archive 可以与明确命名的 guest drive 并存；判断是否准备宿主根盘时
只把 `disk0`、匿名或直连盘视为宿主接线。检查 `root=` 时同时查看 ostool
`cmdline` 和原始 QEMU `-append`，显式磁盘根没有可识别的宿主根盘应在配置阶段失败。
补盘器同时接受 `-drive ...` 和 `-drive=...`，`-device` 亦然。
没有 `disk0` 接线时，`replace_drive_arg()` 仅改写唯一匿名文件后端；
多个匿名后端必须显式指定宿主 `disk0`，不能任意选择其中一个。
宿主根盘若使用 `-blockdev`，axbuild 当前不能改写其链式后端，应明确报错并改用
`-drive id=disk0`；不要让补盘器再插入一个同名 `-drive`。`-hda`、`-sd` 等
直连盘别名也不能改写，补盘器会明确报错。

### 宿主归档切根与回收

对照本地 Linux v7.1 `8cd9520d35a6` 的 `init/initramfs.c`、`fs/namespace.c`，确认 `take_initramfs()` 一次领取外部归档，解包借用结束后才回收确知归属的完整页；共享边界页、固件保留页和内置归档不得交回分配器。日志须区分归档页回收与解包 ramfs 的最终释放。

`prepare_block_root()` 不改变当前根；`PreparedRoot::commit()` 切根、更新同命名空间中的 root/cwd、脱离旧根。ArceOS 在应用启动前处理显式 `root=`；Starry 的 `rdinit=` 或 `/init` 可访问时由早期用户态切根，没有早期 init 时由内核切根。早期 init 执行失败不得再次挂载磁盘。

Axvisor 使用 `deferred-rootfs`，在读取 VM 配置前安装 `/guest/builtin`，然后提交磁盘切根。无块设备驱动、无宿主块设备或未请求磁盘根时，直接在 initramfs 运行 VM，不切根；无块设备时即使继承了 `root=` 也保持内存根。已接入块设备且显式选择的根不可用时报告错误。HTTP 删除、重建 VM 的验证应使用打包后或已安装的资源路径，不能依赖内核内嵌镜像。

Axvisor 启动阶段只索引 `/guest/builtin/configs`，不把归档中的配置直接实例化。
需要开机启动的客户机通过宿主参数 `axvisor.vm_start=1,2` 选择；该参数应出现在
QEMU `-append`、UEFI LoadOptions 或 U-Boot `bootargs`，不应写入 guest
`[kernel].cmdline`。板卡用例的 `cmdline` 字段（或 `uboot_cmd` 中的
`setenv bootargs`）就是宿主 bootargs 的完整唯一来源，必须携带该板卡所需的
全部宿主参数和 selector——接磁盘根的板卡要含 `root=`、`console=`、
`earlycon` 等，纯 initramfs、无磁盘根切换的板卡（如 ASUS NUC15CRH 的
x86_64 httpboot 用例）可以只含 selector；axbuild 不向板卡环境
`${bootargs}` 或 base preset 隐式追加，本地 `test uboot` 与远端
`test board` 路径都按该字段整体设置 bootargs。缺少参数表示零个 VM；
`/guest` 下的动态 pool（排除
`/guest/builtin`）由 HTTP/shell 的 start 命令按需创建。排查“guest 没有起来”时，
先核对实际宿主 cmdline、builtin catalog 的 VM ID 与测试 case 的 shell/HTTP 启动
步骤，再检查客户机内核或 initrd；不要恢复已删除的自动启动 feature 或
`/guest/vm_default` 启动覆盖路径。


## CPU集成测试批次的运行时装配

CPU 测试实现集中在 `tests/system/arceos/common/cpu/src/`，`qemu/cpu/normal/suite.toml` 声明实际架构、特权级、CPU型号和启动批次。先用cargo xtask arceos test qemu --arch <arch> --test-group cpu --plan核对所选std/freestanding入口、SMP、features和配置，再运行；板端使用 `board/orangepi-5-plus/suite.toml` 统一登记两批：kernel复用Rust标准库入口及runner顺序执行PMU/IPI/cpufreq，pmu-user复用 `common/cpu/normal/main.rs` 的 freestanding 构建；不保留功能专属包装包或boot重复启动。增改删规则见 `qemu/cpu/README.md`，避免凭目录名推断架构或把逻辑项数当启动数。

共享库启用 `ax-cpu/fp-simd` 时，运行时和平台入口都要启用浮点能力。处理器测试库的 `guest-entry`、`virtualization-lifecycle` 与 `fp-context` 同步启用 `ax-std/fp-simd`，防止 EL1 在测试开始前因保存浮点寄存器而异常。入口只编入所需能力，保留断言和 QEMU 的检查条件。

ARM EL0 批次继续使用 `freestanding/uspace`，关闭内核线程局部存储。RISC-V 和 LoongArch 保留无线程局部存储的 `nofault` 入口，进入用户态需要单独验证。预期启动异常独立运行，按专用诊断验收。普通批次只在全部成员返回后输出整批完成。

SMP 的 `task-stack-guard-page` 保留跨核创建与迁移，但按 QEMU profile 的串口
所有权在主核 0 触发故障。先用 `ax_console_flush()` 排空说明输出，再屏蔽该核
本地 IRQ，使普通 worker/IRQ 不能与紧急接管竞争；同步 page fault 仍可发生。
紧急输出允许有界接管失败，不能靠增加重试预算、睡眠或放宽正则稳定该用例。


## RK3588 共享 DMA 与动态 NC

核对 DTB 上启用的 `/reserved-memory` 节点和每个静态 `reg` 区间。
`someboot` 将禁映要求记为 `MemoryMapping::NoMap`，`axplat-dyn` 发布
`RESERVED | NO_MAP`。分别核对启动映射、最终直映和分配器，确保三者
都排除这些页。LoongArch DMW 的硬件访问能力不能由页表证明。

不声明板级固定 DMA32 池。诊断时对照真实 DTB、固件保留区、someboot
启动映射清单和 ax-mm 最终直映。AArch64 的启动页表只用于过渡，
为次核保留的最小页表和 EL1 空低地址页表也要计入启动内存预算。
使用 4 KiB 页时，最终直映中可分配和可回收的 RAM 叶最大为 2 MiB。
普通共享页保持 WB，非一致设备用实际
缓存维护。只有完整独占的受管直映叶可动态转换为 Normal-NC。核对所有仍可
使用 kernel root 的 CPU、缓存 PoC、BBM/TLB 确认，以及 NC 到 WB 恢复后
才返还 Buddy 的顺序。验收还要分别确认设备可达性和真实停机，不以缓存属性、
QEMU 或实际分配到低地址作为替代证明。见
[共享 DMA 设计](../../../../docs/design/dma-coherent-remap.md)。

排查 AArch64 次核在开启 MMU 后挂起时，先看启动记录中的过渡根/最终根及低 PC、
高 PC、低栈、高栈、每 CPU metadata 的实际可达范围。过渡根只映射永久镜像和
每 CPU 区，两者都有终跳所需的低、高入口；EL1 在过渡时两个寄存器共享一个根，
因此四个窗口的低 48 位页表索引不能重叠。高地址入口先切到最终内核根与 EL1
空下根，再调用通用启动逻辑；EL2 只有内核根。不要为恢复日志而向次核根添加 UART、
普通 RAM 或固件表。验证要覆盖 EL1 和 EL2 SMP、EFI 与设备树启动、晚启动次核
首次访问每 CPU 数据；`POST_PAGING` 发布旧启动根退役只是一项前提，不替代后续
跨核失效确认。

## 启动显示交接

启用 `ax-runtime/boot-splash` 后，先核对最终目标的 `AX_BOOT_PRODUCT`、固件输出和启动参数。
`splash=off` 只关闭绘制，不能授权释放扫描内存。原生 EFI 在退出启动服务前读取 GOP，
DT 从 `/chosen` 获取 simple-framebuffer。核对最终候选内存图、no-map、实际启动页表和像素格式，
只有覆盖与缓存策略一致时才能在主核写屏。跨映像交接双方使用同一 v5 记录，回滚时同步恢复。
首帧在设备探测前结束借用，VirtIO 探测可重置设备。结合串口和连续画面分别判断固件帧、
驱动首次绑定和应用接管，不能仅凭提交成功认定屏幕没有黑屏。

### 启动资源和本地终端

- 早期画面读取首段未压缩的 newc。用 `cargo xtask image pack-boot-assets THEME boot-assets.cpio` 生成，再用 `cargo xtask image compose-initramfs boot-assets.cpio ROOT OUTPUT` 拼接，保持原根归档和后续符号归档顺序。不能把整个组合再次压缩。
- 直接 EFI 启动可以传 `splash.assets=esp` 并提供 `\EFI\BOOT\boot-assets.cpio`。LoadFile2 已交付 initrd 时由加载器组合，固件不插入 ESP 文件。核对串口的 external assets 字节数、首帧和原生帧，再核对根选择。测试坏包、没有显示器和禁用画面的分支。
- `local-terminal` 需要可用的运行期显示和键盘。UEFI 下用标准 VGA 和 virtio-keyboard 检查 `Firmware framebuffer active`，再用 virtio-vga 和原生驱动检查 `native frame committed`。ArceOS Shell 的原生路径另开 `native-gpu`，Axvisor 固件路径显式开 `host-firmware` 并排除直通。检查本地键盘和独立串口。
- 原生探测前必须结束早期借用。控制器复位前声明冲突，归属未知按冲突处理。已撤销的固件地址不能在探测失败后再用。无原生驱动时逐页核对新映射的物理地址、写权限和缓存属性，验证主平面恢复和脏行刷新。详见 `docs/design/early-display.md`。
