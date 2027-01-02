# axloader

三种原生 UEFI 装载器、LoongArch64 `arceos-efi` 和 AArch64 `arceos-direct` 共用 HTTP v7 会话。详见[构建指南](../../docs/docs/build/axloader.md)和[共享启动流程设计](../../docs/design/axloader-rockchip.md)。

三种原生 UEFI 目标共用 ELF 装载与 `BootExecution`。通过 A/B 启动器进入已校验的槽位时，装载器使用 HTTP，忽略 ESP 上遗留的 `kernel.elf`。槽位状态、试启动标记或镜像摘要校验失败时，装载器将错误返回给启动器或固件，避免误启动旧内核。

直接执行主映像时，优先读取 `EFI/BOOT/kernel.elf`。没有文件系统或找不到该文件时启动 HTTP 服务，读取出错或内核无效时返回固件。直接执行主映像不启用槽位 OTA。网络启动仅用于可信隔离网络。

## RISC-V 本地启动

将 `target/riscv64-unknown-uefi/release/axloader.efi` 安装为
`EFI/BOOT/BOOTRISCV64.EFI`。同目录放可信的 RISC-V ELF64 内核
`kernel.elf`，保留符号表及 `efi_pe_entry`、`__rela_dyn_begin`、
`__rela_dyn_end`。someboot 在固件退出前读取可选的 `cmdline.txt` 和
`initramfs.cpio`。内核必须与固件提供的设备树和 RISC-V Boot Protocol 兼容。
装载器只检查 ELF 结构与装载契约，部署时由介质提供方保证内核来源可信。

QEMU 测试使用 EDK II 和独立的只读 ESP，覆盖平坦地址、高地址运行时服务及
启动栈重定位拒绝。固件文件可用 `--firmware-code` 和 `--firmware-vars` 成对指定。
请使用固件随附的原始 VARS 模板。旧虚拟机保存的启动项可能指向不同的 PCI 设备，
导致 EDK II 跳过测试磁盘，直接进入 Shell。

## 1. 网络控制

### 1.1 设备接口

x86_64、LoongArch64 和 RISC-V64 原生前端统一使用 `snp::run()` 控制循环。
`snp::Network` 独占一个 UEFI SNP 控制器，由 smoltcp 提供 DHCP、IPv4、UDP
发现与 TCP，在 UDP `2998` 广播自身 MAC、架构名称、`boot_epoch` 和 HTTP 端口，
并在 TCP `2999` 提供设备接口。MAC、公告地址与 HTTP 共用同一网卡和 DHCP 地址。
固件不需要提供 IP4、UDP4 或 TCP4 协议。

`Network::open()` 逐一初始化网卡并获取 DHCP 地址，每个候选最多等待 30 秒。
收发错误会停止该卡的通信。装载器仍会回收已提交的发送缓冲并停卡，
停稳后才尝试下一候选。整轮遇到 DHCP 超时或无链路时，
间隔 2 秒重新轮选，网络恢复后继续启动；停稳失败仍执行终结复位。
确定接口后才建立启动身份和串口绑定，服务期间保持同一网卡。

调用方可以直接按设备 IP 操作，ostool-server 也调用同一组接口；设备不发现、
轮询或下载服务端资源。`http_session::read_and_handle_request()` 处理共享路由，`BootController` 保存
启动事务。RISC-V 在网络初始化前用 `Fdt::prepare()` 确认固件设备树和计时频率。
串口在启动前输出本次身份帧和诊断，交接后供目标系统使用。连接重置只中止当前
请求，NIC 停稳失败则禁止交接。

每次启动创建新的 `boot_epoch`。所有 boot、serial 和 OTA mutation 均需
`X-Axloader-Protocol-Version: 7` 与 `X-Boot-Epoch`；GET 状态查询可省略版本头。
错误代次返回 `409 boot_epoch_mismatch`。v7 是唯一协议，不维护 v2 至 v6 运行分支、
旧 discovery/poll 路由或 arch/format/entry 请求字段。以下接口由
`http_session::BootController` 和 `axloader::ota::OtaController` 共享监听器：

| 接口 | 作用 |
| --- | --- |
| `GET /api/v1/status` | 读取启动代次、MAC、实际 UART 参数、绑定/错误、硬件、`boot_capabilities`（`dtb`/`max_kernel_bytes`/`entry_el`）、启动事务与 OTA 状态 |
| `POST /api/v1/serial/continue` | 当前 epoch、serial_id、binding_id、bound/direct；相同请求幂等 |
| `DELETE /api/v1/serial/bindings/{binding_id}` | 撤销当前匹配令牌，恢复身份帧 |
| `POST /api/v1/boot/jobs` | 提交启动 ID、内核和可选 `initramfs`/`dtb` 的长度、SHA-256 及命令行；不传 arch、image format 或入口 |
| `GET /api/v1/boot/jobs/{id}` | 查询 receiving/ready/failed、`dtb_received` 及首个错误，failed 仍返回 200 |
| `PUT /api/v1/boot/jobs/{id}/kernel` | 定长上传内核，要求匹配 `X-Image-Sha256` |
| `PUT /api/v1/boot/jobs/{id}/initramfs` | 定长上传可选归档，要求匹配摘要 |
| `PUT /api/v1/boot/jobs/{id}/dtb` | 定长上传可选 DTB（上限 2 MiB），要求匹配摘要；不支持目标返回 `409 dtb_unsupported` |
| `POST /api/v1/boot/jobs/{id}/start` | 核对 `X-Serial-Binding` 后装载、回复 `202`，释放 UART 和固件网络后交接 |
| `DELETE /api/v1/boot/jobs/{id}` | 取消尚未启动的事务 |
| `GET /api/v1/ota/status` | 读取 ESP 稳定槽和待试槽状态 |
| `PUT /api/v1/ota/image` | 定长上传 EFI，写入非活动槽后回复 `202` 并重启 |
| `POST /api/v1/ota/confirm` | 用升级 ID 和来源确认当前待试槽 |

v7 设备必须与发送 v7 头和 `X-Serial-Binding` 的 ostool CLI/server 配套使用，
板卡 ESP/U 盘中的 `axloader.efi` 也要更新到同一版本。
不需要串口隧道时仍须显式发送 `direct` continue；启动返回 `409 serial_binding_required`
时，先检查服务端/loader 版本是否配套，再检查串口身份是否完成绑定。

内核与归档各限 256 MiB，DTB 上传上限 2 MiB，EFI 上限 32 MiB，请求头上限
4 KiB。`POST /api/v1/boot/jobs` 的 JSON 正文独立限长 9214 字节，容纳最长
4095 字节的可打印 ASCII 命令行经过 JSON 转义后的内容，以及各文件描述符。
只接受定长请求体，连接空闲 30 秒后取消，SHA-256 不符时不发布文件。
上传时 `snp::Network::drive()` 仍推进网络和串口身份帧；同一时间只处理一个上传事务。
`BootController::create()` 允许同 ID、同清单重试，其他并发事务返回冲突。upload 只在
move 后核对一次长度和摘要，任务只向 backend 借用不可变文件切片。start 每次从内存
读取并在 `ElfImage::parse(image, target)` 中解析一次；machine 不匹配、缺少/不可执行
本地 EFI 符号、坏段或 handoff 准备失败会记录首个错误、释放上传缓冲并返回 422。
只有文件和 handoff 准备成功、`202 ready_to_handoff` 完整写出且收到 TCP ACK 后，
才停止控制面并进入内核。`snp::connection::Connection::finish()` 在入口及每次推进网络后，先
确认 DHCP 地址有效、连接处于 `Established` 或 `CloseWait`，再检查发送队列为空。
这使客户端正常半关闭后仍能接收并确认响应；RST、租约丢失或发送超时会撤销已准备的
交接并释放本次租约，原 ready 事务仍可再次 start。ACK 确认后才关闭连接并停稳 NIC，
后续 FIN 交换不决定响应是否已确认。

原生 UEFI 通过 SNP 和 smoltcp 接收内核和 initramfs，每次最多把 64 KiB 写入最终缓冲区。
短读从实际接收位置继续。单次接收等待数据的超时时间为 30 秒。

固件屏幕和已绑定的串口分别显示 `kernel` 和 `initramfs` 的接收进度。每跨过一个
10% 区间显示当前百分比，短文件可能跳过中间值。若串口已是固件控制台，只输出一次。
`received kernel 100%, verifying SHA-256` 表示已收齐内核字节，随后出现
`kernel verified` 才表示摘要匹配。`preparing kernel handoff` 表示开始准备内核交接。
进度按每个文件单独计算，沿用原有 v7 接口和文件格式，更新板上的 axloader 后生效。

所有 HTTP 前端共用 `http_session`（`BootController`、`read_and_handle_request()`、`handle_request()`、`BootBackend`、`OtaBackend`、`RequestIo`、`SessionAction`），确保顺序固定为版本、epoch/trial、当前 ID/failed、长度/摘要、body 读取与分配，最后才进入 route。传输与目标准备仍按前端分离：原生 UEFI 使用 `loader::boot_server::UefiBackend`，LoongArch `arceos-efi` 使用 `axstd_loader::LoongBackend`，AArch64 `arceos-direct` 使用 `axstd_loader::Arm64Backend`（不挂载 OTA，`ota = None`）。旧 epoch 不因 failed 事务改成 422；当前 failed
PUT/start 则在检查新长度或分配恢复缓冲前重放首错。真实 QEMU 构建启用默认关闭的
`qemu-fail-202-write` feature，对固定测试 boot ID 的前两次提交分别注入响应写失败
和响应确认前的 socket 复位。测试检查两次失败后 ready 事务仍可重试，随后用同一
ID 和正常半关闭请求验证目标交接。生产构建不保留注入分支，HTTP 也没有开关。三种原生架构均验证
错误 machine、缺符号、不可执行入口和坏段的拒绝路径。
`snp::device::Device` 保留已提交的发送缓冲，直到固件 `GetStatus` 返回原指针。
`Network::close()` 在交接前关闭 SNP；无法停稳时保留仍可能被固件访问的缓冲并复位，
不能释放这些资源后继续进入目标。

`cmdline` 与 `initramfs` 相互独立且都可省略。设备端固定 `TargetSpec` 决定 ELF
machine、EFI 入口符号和装载约束，状态里的 `arch` 只是开放字符串诊断值；当前实现
x86_64、RISC-V64、LoongArch64 原生 UEFI，以及 LoongArch64 arceos-efi 和 AArch64 arceos-direct 前端。
原生 RISC-V/LoongArch 的重定位校验读取 `__rela_dyn_begin`、`__rela_dyn_end`
声明的已装载字节，并同时检查重定位节。someboot 在执行重定位时，另按运行中的
linker 地址检查整张实际表及写入范围，全部通过后才写入；篡改节类型或边界符号
不能关闭执行端检查。非法表从 EFI 入口返回 `LOAD_ERROR`。
axloader 把命令行编码成带 NUL
结尾的 UCS-2，临时安装到自身 `EFI_LOADED_IMAGE_PROTOCOL.LoadOptions`；没有
命令行时显式安装空 LoadOptions，避免把 axloader 自身参数传给内核。归档存在时，
axloader 注册 Linux EFI initrd 约定的 `EFI_LOAD_FILE2_PROTOCOL` 提供者和
`MEDIA/VENDOR` 设备路径；EFI 入口异常返回时会恢复
原 LoadOptions，并释放本次事务持有的命令行与归档。

### 1.2 启动流程

调用方无需提供 ostool-server 地址。宿主可查询设备 IP，直接提交启动事务；
ostool-server 在实验网收到广播后先 GET 状态，再依据板卡 MAC 和 Session 决定是否上传。

```mermaid
sequenceDiagram
    participant C as 直连工具或 ostool-server
    participant L as axloader
    L-->>C: UDP 2998 单向广播（可选）
    C->>L: GET /api/v1/status
    C->>L: 确认实际串口身份，或显式 direct continue
    C->>L: POST /api/v1/serial/continue（epoch、serial_id、binding_id）
    C->>L: POST /api/v1/boot/jobs（X-Boot-Epoch）
    opt RISC-V 清单声明 dtb
        C->>L: PUT dtb
        L->>L: 校验并安装设备树，申请静态保留页
    end
    C->>L: PUT kernel，可选 PUT initramfs
    C->>L: POST /api/v1/boot/jobs/{id}/start（X-Serial-Binding）
    L-->>C: 202 ready_to_handoff
    C-->>L: TCP ACK 确认完整响应
    L->>L: 关闭网络对象，执行内核交接
```

同一 Session 设备复位后得到新启动代次，服务端可以按旧 `boot_id` 重新推送。
待试 EFI 槽必须先收到对应来源的确认，才接受启动事务。原生前端需要固件提供可用
SNP 并从 DHCP 取得地址；smoltcp 负责 HTTP 监听，运行中保持同一 SNP 所有者。

## 2. 自动串口

`loader::serial::SerialBeacon` 从固件 `ConOut` 设备路径匹配唯一 UART，读取 `Serial::io_mode()`
的生效波特率、数据位、校验、停止位和硬件流控。无法读取线路参数时状态保持
`ready=false`，HTTP 状态和 ConOut 诊断记录具体原因；不得用固定的 115200 参数伪造
一个可绑定的 UART。无法唯一选择 UART 或没有 SerialIo 时同样明确报告自动绑定不可用。
身份帧会先应用有效参数写出，再恢复固件原设置。不以 USB SN 或 SMBIOS serial 作为启动身份。

### 2.1 本次身份与门禁

每次启动的 `serial_id` 是独立 128 位 ID。三个原生 UEFI 目标都优先使用 UEFI RNG；
x86_64、LoongArch64 在缺失时保留固件单调计数和运行时信息回退，RISC-V 则返回错误。
身份种子与派生算法由 `loader::identity::BootIdentity` 共享，回退和失败重试策略由 `loader::arch` 选择。
`SerialBeacon::progress()` 每 250 ms 用一次有超时限制的串口写入发送完整 ASCII 身份帧，避免共享 UART 的上传进度日志插入帧中。
写入超时后不续写残帧，下个周期从换行符开始重发完整帧。
`BootController` 状态与 UDP 公告关联同一 serial_id 和 epoch；网络确认后停止身份帧。

```text
\nAXLOADER-SERIAL/1 <32位小写十六进制 serial_id>\n
```

发送端使用 LF 分隔；固件可转换为 CRLF。不要显式发送 CRLF 后再由固件补充 CR，否则严格身份解码会收到双回车。

`bound` 对应宿主 UART 身份匹配；`direct` 由不需要隧道的客户端显式放行，不能显示为串口已绑定。
启动需当前 epoch 和绑定令牌；上传、查询、OTA 不受 UART 门禁影响。撤销当前令牌后恢复发送。
设备重启后任何旧 ID 和绑定均无效。

### 2.2 U-Boot 串口选择

首次上传 FIT 时，板池根据板卡租约选择宿主串口。直连的 axbuild U-Boot 入口可以在本地配置中设置 `serial = "auto"`，多个 USB 串口并存时使用明确的序列号、接口或物理路径。具体写法见[构建指南](../../docs/docs/build/axloader.md)。

AArch64 运行时通过活动控制台发送同格式的身份帧。`session` 在本次租约上核对宿主生成的随机标识，再发送 `AXFETCH`。`--transport direct` 表示网络可直达，板测仍需将身份帧与 HTTP 的 `serial.serial_id` 匹配并取得 `bound` 授权。绑定后停止重复发送，撤销后恢复。

### 2.3 固件借用与退出

现有 console driver 保持连接。每次参数读取或写入使用短期非独占 `GetProtocol` guard，
在 `TPL_CALLBACK` 阻止竞争回调，先关闭 guard 再恢复 TPL；没有协议引用跨越网络轮询。
写入暂用 5 ms 超时并恢复原属性，无事件回调保留 Rust 上下文。
`snp::run()` 在 OTA reset 和内核交接前停稳 SNP，释放网络对象与 beacon 计时器。
约束依据 [UEFI Boot Services](https://uefi.org/specs/UEFI/2.10/07_Services_Boot_Services.html)
和 [Serial IO](https://uefi.org/specs/UEFI/2.11/12_Protocols_Console_Support.html#efi-serial-io-protocol-write)。

## Hardware identity

The permanent SNP MAC is preferred. If it is empty, the current link MAC is
used. Only six-byte Ethernet addresses are accepted.

SMBIOS 3 is preferred and SMBIOS 2 is the fallback. The loader reports only
Type 1 manufacturer, product, version, and serial through HTTP. Parsing checks
entry-point checksums, structure bounds, string termination and string indexes,
and rejects tables larger than 1 MiB.

## Supported targets

| 架构 | UEFI 目标 | 固件启动文件 | 启动方式 |
| --- | --- | --- | --- |
| `x86_64` | `x86_64-unknown-uefi` | `BOOTX64.EFI` | A/B 启动器加载网络装载器 |
| `loongarch64` | `loongarch64-unknown-uefi` | `BOOTLOONGARCH64.EFI` | A/B 启动器加载网络装载器 |
| `loongarch64` | `loongarch64-unknown-none-softfloat` | `axloader` (`arceos-efi`) | ArceOS post-EBS 继承 EFI 状态与 A/B OTA，不接受 DTB（`dtb = false`） |
| `aarch64` | `aarch64-unknown-none-softfloat` | `axloader` (`arceos-direct` / `direct-el2`) | 单核内存启动（QEMU EL1，RK 板非 VHE EL2），只读探测文件，通过 `session` 或 v7 接收未压缩可重定位 `Image` 及可选 `dtb`/`initramfs`（无 OTA） |
| `riscv64` | `riscv64-unknown-uefi` | `BOOTRISCV64.EFI` | 本地 ELF、HTTP 网络启动与 A/B OTA |

原生 UEFI（`x86_64`、`loongarch64`）保留 ACPI，并仅在 `ExitBootServices` 前通过 `PreparedHandoff::prepare_with_dtb()` 将校验后的可选 FDT 装入 `EfiACPIReclaimMemory` 下的 `FDT_TABLE_GUID`（取消或返回时恢复原表项）；LoongArch `arceos-efi` 在 post-EBS 阶段不接受 DTB，携带 `dtb` 的清单返回 `409 dtb_unsupported`。

AArch64 `arceos-direct` 面向 `qemu-aarch64`、`orangepi-5-plus` 与 `roc-rk3568-pc` 预设：两块 Rockchip 预设均启用 `direct-el2` 并在非 VHE EL2 运行与交接（`entry_el = 2`），`qemu-aarch64` 运行在 EL1（`entry_el = 1`）。第一阶段保持板载 U-Boot 不变，仅由原 U-Boot 选择 `axloader` FIT 与初始板级 DTB 装入 RAM 并设置临时变量（无刷写/持久化、无 U-Boot 菜单、不改 OS 代码、不新增 CI 工作流，也不执行 fsck）；两块 RK 配置仅在装载器阶段传入 `irqchip.gicv3_nolpi=1`，确保 GICv3 LPI 保持未初始化以避免交接后出现悬空引用。第二阶段通过 `RootPolicy::Deferred` 与 `open_readonly_volume()` 严格只读探测预设 TOML 指定的普通文件（OrangePi-5-Plus：`PARTLABEL=bootfs` VFAT `/orangepiEnv.txt`；ROC-RK3568-PC：`PARTLABEL=boot` ext4 `/rk3568-firefly-roc-pc-se.dtb`；QEMU：`/dev/vda` ext4 `/etc/hostname`），遇到脏 ext4 卷直接中止并关闭句柄。

`cargo xtask axloader test board` 通过 `--transport session|direct` 显式选择传输方式，默认 `session` 复用现有 `ostool-server` U-Boot 板卡租约（无需升级服务端），并支持 `--kernel`、`--target-dtb`、`--overlay`、`--initramfs`、`--cmdline`、`--success-regex` 及 `--wait-secs`（默认 `300`）、`--device-port`（默认 `2999`）等参数。`session` 模式将 `kernel.bin` 及清单声明的同级 `target.dtb`、`initramfs.bin` 暂存为临时会话文件，将紧凑 `DeviceBootJob` JSON 的 SHA-256 写入临时 `axloader.fetch=`，在串口身份匹配且收到 `axloader_fetch_ready` 后经受管串口发送 `AXFETCH ${sessionFile:kernel.bin} <manifest-json>`；`fetch::run_pull()` 校验清单摘要后发起明文 HTTP/1.1 GET（`sibling_url()` 将末尾 `/kernel.bin` 替换为同级文件名），核对长度与 SHA-256 并复用同一 `BootJobStore` 与 `Arm64Backend`，输出 `axloader_fetch_ok:`。`session` 模式不是 v7 入站事务，也不宣称完成了 v7 上传。未设置 `axloader.fetch=` 的设备始终进入 v7 服务端模式；`--transport direct` 要求宿主可路由到板卡 IP（支持 `--device-host`）。默认内置 `arceos-helloworld` 的命令行由 `payload_cmdline()` 仅保留 `console=`、`earlycon=` 与 `axloader.run_id=`；自定义 `--kernel` 原样透传可选 `--cmdline`。这些板卡不启用 OTA、A/B 槽或持久化；严格 ARM64 启动契约、DTB 合并规则与判据见[构建指南](../../docs/docs/build/axloader.md)与[共享启动流程设计](../../docs/design/axloader-rockchip.md)。实际验证结果归入对应拉取请求，本文不作未验证目标已通过的结论。

三种原生架构使用共享 SNP/smoltcp 控制循环、HTTP v7/OTA 事务和串口身份。
各架构提供本地时钟与 ELF 交接策略；LoongArch64 axstd/arceos-efi 前端继续使用其运行时网络。

The device target selects the ELF machine, local EFI entry symbol and load/link contract;
QEMU still selects its firmware architecture and boot filename. x86_64 accepts
`__x86_64_efi_pe_entry`; LoongArch accepts ELF64 `EM_LOONGARCH` with
`efi_pe_entry`. The maximum uploaded target is 256 MiB.

The native loader keeps UEFI Boot Services active. Target LoadOptions and the
Linux EFI `LoadFile2` initramfs provider are published through
`someboot::handoff::PreparedHandoff`, which retains the loader's exclusive
publication guard. The target kernel installs its own execution environment
and calls `ExitBootServices`. The loader never enters
LoongArch inherited-handoff mode and never runs ArceOS as loader internals. A
target uploaded over HTTP is ordinary ELF and must
complete its own EFI-entry relocation and handoff.

固件 BDS 通常在 `StartImage` 时启动五分钟看门狗。原生入口初始化 UEFI helpers 后，
在等待 OTA、网络或串口之前，使用零超时和应用区 `WatchdogCode`（`>= 0x10000`）
关闭看门狗。`SetWatchdogTimer` 失败时输出诊断并返回错误。
`ExitBootServices` 仍由目标内核调用。
The Loongson `V00011003` event from
`WatchdogTimerDxe` is a watchdog expiry, not a LoongArch CPU exception.

原生网络只要求固件提供 SNP；DHCP、UDP 发现和 TCP 由 smoltcp 提供。
`loader_snp_open` 与 `loader_snp_dhcp` 分别标明网卡和实际地址，
`loader_snp_dhcp_lost` 表示租约丢失。自动串口身份需要与 ConOut 对应且可唯一选择的
UEFI SerialIo，失败时通过 `loader_serial_probe`、`loader_serial_unavailable`
报告原因，不用固定 115200 参数伪造身份。固件 RNG 和平台身份回退策略见第 2.1 节。

`boot-resources` 可独立于网络、OTA 和交接生产端使用；`efi-handoff` 组合 EFI 与
资源能力，替代已经删除的 `efi-loader`。普通 EFI 内核消费交接始终随 `cfg(efi)`，
无需开启生产端。原生 `target_os = "uefi"` 依赖只编译公共能力和固件适配，不带入
someboot 内核入口、分页或 SMP。模块、协议与所有权依据见
[启动资源设计](../../docs/design/someboot-boot-resources.md)。

ArceOS 激活 runtime UART 后，axstd 前端报告实际波特率和 8N1 参数，未绑定时
输出身份帧；没有活动 UART 时状态为 `ready=false`，客户端必须显式 `direct` continue。

RISC-V 原生前端接受 `EM_RISCV` ELF64，固定入口为 someboot 的
`efi_pe_entry`。接收端要求固件以 S-mode 进入并保持 EFI 内存恒等寻址，提供
`RISCV_EFI_BOOT_PROTOCOL` 和有效 FDT。固件启动服务由内核退出。SNP 计时取自 FDT 的
`/cpus/timebase-frequency`，支持 32 位和 64 位大端编码。该属性必须唯一且非零。
`fdt-validation` 检查设备树结构并遍历静态保留区。AxLoader 对照 EFI 内存图检查页归属，
someboot 在接管后按平台地址规则规划内存。
构建及交接约束见 [axloader 使用文档](../../docs/docs/build/axloader.md#16-risc-v-原生-efi)。

RISC-V 前端从固件 RNG 生成本次 epoch 和串口身份，无法取得随机数时停止。
串口复用标准 Serial I/O；没有匹配 UART 时不报告 ready。

## Build and test

Use the project task runner:

```bash
rustup target add x86_64-unknown-uefi
cargo xtask axloader build --target x86_64-unknown-uefi --release
cargo xtask axloader build --target loongarch64-unknown-uefi --release
cargo xtask axloader build --target riscv64-unknown-uefi --release
cargo xtask clippy --package axloader
cargo xtask axloader test qemu --target x86_64-unknown-uefi
cargo xtask axloader test qemu --target loongarch64-unknown-uefi
cargo xtask axloader test qemu --target riscv64-unknown-uefi
cargo xtask axloader test qemu --target loongarch64-unknown-uefi \
  --firmware-code /path/to/code.fd --firmware-vars /path/to/vars.fd
```

以下路径使用 Cargo 默认产物目录。设置 `CARGO_TARGET_DIR` 或 `build.target-dir`
后，构建和安装脚本都会使用 Cargo 解析出的目录。

```text
target/x86_64-unknown-uefi/release/axloader.efi
target/x86_64-unknown-uefi/release/axloader-launcher.efi
target/loongarch64-unknown-uefi/release/axloader.efi
target/loongarch64-unknown-uefi/release/axloader-launcher.efi
target/riscv64-unknown-uefi/release/axloader.efi
target/riscv64-unknown-uefi/release/axloader-launcher.efi
```

三种原生架构共享 `ota::State`、`ota::OtaDisk` 和 launcher 的 A/B 选择逻辑。
使用 A/B 布局时，RISC-V 的 `BOOTRISCV64.EFI` 应部署 `axloader-launcher.efi`，主映像放入
`EFI/AXLOADER/A.EFI`、`B.EFI`，并初始化两份状态记录。首次安装使用
`build-install-efi.sh --fresh --target riscv64-unknown-uefi --device <ESP>`。
直接把主映像作为 `BOOTRISCV64.EFI` 运行时，不启用 A/B OTA。

### Native QEMU verification

三种架构均验证持久 FAT、OTA 和 HTTP。RISC-V 在网络测试前还会执行三条本地 ESP 用例。
RISC-V 固件与 BananaPi 板卡的验证方法见
[成功判据](../../docs/docs/build/axloader.md#32-成功判据)。
The Loong profile selects `qemu-system-loongarch64`, `virt`, `la464`, Loong
UEFI firmware, `BOOTLOONGARCH64.EFI`, and the local LoongArch `TargetSpec`
whose EFI symbol is `efi_pe_entry`. Its ArceOS smoke target must print `HOST_CMDLINE` and
`HOST_INITRAMFS_PASSED`; `ready_to_handoff` alone is not success. The QEMU
test uses SLiRP host forwarding and proves HTTP, not real UDP broadcast
discovery. UDP discovery still requires an isolated TAP network or a physical
board.

The default LoongArch run validates the native loader, HTTP v7, OTA, and
direct ArceOS handoff scenarios with standard QEMU. The target is an ordinary
ArceOS ELF whose `efi_pe_entry` calls `ExitBootServices`; no AxVisor host or
virtual machine is involved.

`--firmware-code` and `--firmware-vars` must be supplied together and override
only the test invocation's firmware pair. Loong QEMU copies both files into the
run directory and pads short copies to 16 MiB without modifying the source.
Loong profile 添加 `virtio-rng-pci`，供固件提供 RNG；virtio-net/rng 使用空
`romfile`，由固件提供设备驱动。网络路径通过 SNP 收发以太网帧，不要求固件
IP4、UDP4、TCP4 或 Hash2 生产者。

使用 `cargo xtask axloader build --target loongarch64-unknown-uefi --release` 构建原生镜像。
CI 的 `test-axloader-loongarch64-native-uefi` 运行上述原生 QEMU 测试，覆盖 HTTP 启动和 OTA。
另一个检查 `test-axloader-loongarch64-efi` 运行 `loong-qemu-smoke.py`，覆盖旧版 `arceos-efi` 后端。

Native Loong QEMU coverage is not evidence that physical LoongArch firmware,
USB installation, network protocols and SerialIO have been accepted on
hardware. The physical-board entry boots the same native loader directly into
the ArceOS Hello image:

```bash
cargo xtask arceos test board \
  --board loongson-3a6000-ll --test-case http-boot
```

## 原生 UEFI OTA 布局与状态

安装后，ESP 中当前架构的 `EFI/BOOT/BOOT*.EFI` 是独立构建的
`axloader-launcher.efi`；`EFI/AXLOADER/A.EFI`、`B.EFI` 是可升级装载器。
全新安装时 A、B 初始使用同一份新装载器，A 为稳定槽且没有待试升级；迁移安装时
A 保存旧装载器，B 使用新装载器。`STATE0.BIN` 与 `STATE1.BIN` 分别存放 256 字节
`State::encode()` 记录。记录包含代次、稳定槽、待试槽、两槽 SHA-256、
升级 ID、来源、试运行标志、上次结果和记录校验和。`OtaDisk::load()` 只选择
校验通过且代次较新的记录，`OtaDisk::commit()` 只写另一份，Flush 后读回
核对。FAT 不是事务性文件系统；两份记录都不可用时启动器停止并显示诊断。

```mermaid
stateDiagram-v2
    [*] --> Stable: A 稳定、B 空闲
    Stable --> Staged: 分块写非活动槽，核对长度/摘要/PE/LoadImage
    Staged --> Trial: 启动器先持久标记 attempted
    Trial --> Stable: 匹配 ID 与来源的确认持久提交
    Trial --> RolledBack: 启动失败或未确认便复位
    RolledBack --> Stable: 校验原稳定槽后启动
```

`launcher::launch()` 从同一 ESP 的完整设备路径调用 `LoadImage`／`StartImage`；
只信任状态记录中对应的文件摘要。待试槽在接收服务端确认指令或直连方确认前
不会接收内核启动命令。待试装载器宕机或断电，下一次启动先回滚。旧稳定槽
也无法核对时，必须使用外部介质修复；回滚会清除未确认槽的可信摘要，
防止它在稳定槽随后损坏时被提升为稳定槽。普通升级只写非活动槽；32 MiB 是
镜像上限。

`loader::snp::Network` 同时处理上述启动和升级路由。直连上传不依赖
ostool-server。`OtaController::finish_update()` 持久提交后，主循环通过
`reboot_pending()` 执行重启；即使 `202` 写入或响应确认失败，也不能取消已提交的
升级。上传方在响应不确定时等待设备重启，先核对运行摘要与升级 ID，再用当前启动代次
确认。服务端指派传入 `X-Update-Source: server` 和 `X-Update-Id`，只在再次
发现匹配升级 ID 与运行摘要的待试槽后发送同来源确认。直连任务无法由服务端
误确认；确认状态写入并 Flush 成功后才接收内核启动事务。

仅在可信隔离实验网使用：SHA-256 检查传输一致性，不认证上传者或服务器，
MAC 也不是身份认证。若以后要求内核验签，须先让 A/B 都执行同一验签策略并
验证拒绝路径，再允许回滚；旧槽可能恢复旧的内核认证缺口。

## Install to removable media

RISC-V 原生 UEFI 使用独立测试 U 盘的 FAT ESP，将构建产物
`target/riscv64-unknown-uefi/release/axloader-launcher.efi` 放入
`EFI/BOOT/BOOTRISCV64.EFI`，并按上述 A/B 布局安装主映像和状态记录。
启动网络时，`Fdt::prepare()` 只从 EFI 配置表获取初始设备树，忽略 ESP 中遗留的
`EFI/BOOT/board.dtb`。固件树应完整落在 `ACPI_RECLAIM` 或 `BOOT_SERVICES_DATA` 中，
后者先复制到独立的 `ACPI_RECLAIM` 页。缺少有效固件树时，axloader 在网络初始化前
报告 `loader_fdt_unavailable` 并返回固件。

RISC-V 主映像在零初始化段中为网络树和 DT Fixup 预留 16 MiB，为 EFI 内存图预留 128 KiB。
扩容重试复用同一缓冲区。axloader 在私有栈上记录保留区，按地址占住所有目标空闲页，再分配
`ACPI_RECLAIM` 页并复制最终设备树。固件加载映像前就需要保留的数据仍须由固件提前保护。

固件树的普通静态保留区需要完整的 EFI 内存覆盖，可由 `BOOT_SERVICES_DATA` 承载。
固件树的 `no-map` 可以跨越内存图空洞，与 EFI 描述符重叠的页必须是未标记
`RUNTIME` 的 `RESERVED`。网络树以 DT Fixup 后的静态保留区为准。axloader 按地址
申请其中的 EFI 空闲页，持有到内核接管或应用返回。EFI 内存图空洞中的约束
留在树中。预留冲突或申请失败时，当前任务返回 `dtb_prepare_failed`。
内核从 EFI 内存图获取 RAM，在分配前应用 FDT 保留区和 `no-map` 约束。
EFI 启动不要求 FDT 含有 `/memory`。
使用独立测试盘保留板载系统已有的 EFI 启动文件，部署步骤见
[部署与验证说明](../../docs/docs/build/axloader.md#16-risc-v-原生-efi)。

仓库锁定的 `ostool 0.35.0` 支持在 `ostool axloader run` 中指定 `--dtb board.dtb`。
直连客户端和 `ostool-service 0.3.0` 均先发送设备树，再发送内核和可选的 initramfs。
上传的树只用于当前任务，须与固件树的时基一致，并通过固件 DT Fixup 和保留区校验。
两端只读取根节点下唯一的 `cpus` 节点。修正后的网络树中，按页合并后的 `no-map`
最多 128 段，已由固件保护的页也参与计算。固件树和网络树均使用 someboot 的规划逻辑，
按固件表占用和运行时属性划分内存，检查普通保留区切分 RAM 后的容量。
装载 ELF 后还会根据最新内存图和实际内核范围复核 512 项上限，超限时在返回 HTTP 202 前撤销交接。
固件树超限时仍可通过 HTTP 提供替代树，
未提供时 start 返回 `dtb_prepare_failed`。若 `chosen` 仍带有 `linux,initrd-start`
或 `linux,initrd-end`，上传返回 `dtb_prepare_failed`。请移除这两个属性，通过任务
上传归档或使用 ESP 回退文件。
收到 `loader_fdt_installed: source=http` 后，按新树的预留区装载内核。
任务取消或进入失败状态时恢复原配置表。未提供网络树时继续使用固件树。
BananaPi K3 的固件树若缺少串口中断或保留区描述，应通过网络提供匹配的运行时树。

网络联调也可以先由板载 GRUB 临时加载 axloader 和匹配 DTB，再通过
`cargo xtask arceos board` 上传内核并检查目标输出；此流程不要求 U 盘或 Linkr。

脚本支持三种原生架构的全新安装，以及 x86_64 的旧布局迁移。全新安装适用于已经格式化但没有
可用架构 launcher 的可写 FAT ESP，不需要旧装载器：

```bash
./boot/axloader/scripts/build-install-efi.sh \
  --fresh --device /dev/sdb1
./boot/axloader/scripts/build-install-efi.sh \
  --fresh --device /dev/sdb1 --target loongarch64-unknown-uefi
./boot/axloader/scripts/build-install-efi.sh \
  --fresh --device /dev/sdb1 --target riscv64-unknown-uefi
```

全新安装会把新装载器复制到 A、B，生成稳定状态记录，再写入 launcher。
如果 ESP 原先有 `BOOTX64.EFI`，脚本会把它保存为
`EFI/AXLOADER/BOOTX64.PREVIOUS.EFI`，但不会把它作为回滚槽使用。首次启动不需要
确认；后续 OTA 从非活动槽开始试运行。首次替换 launcher 仍有断电窗口，必须保留
外部恢复介质。

迁移已有系统时，保留旧版 `BOOTX64.EFI` 并省略 `--fresh`：

```bash
./boot/axloader/scripts/build-install-efi.sh
./boot/axloader/scripts/build-install-efi.sh --device /dev/sdb1
```

默认按 `OSTOOLBOOT` 查找分区。脚本会按 `--target` 构建并校验两个同架构 PE 映像、
检查空闲空间、写入 A/B 和双状态记录、同步并逐项核对，最后替换
`BOOTX64.EFI`、`BOOTLOONGARCH64.EFI` 或 `BOOTRISCV64.EFI`。迁移模式还会把旧文件保存为同名的
`.ORIGINAL.EFI`，B 首次作为直连待试槽，
安装命令打印升级 ID，上传方须在首次启动后核对摘要并调用确认接口。两种模式都
会拒绝已有 `EFI/AXLOADER` 文件的 ESP，避免覆盖未知状态；请先离线恢复或清理。

LoongArch64、RISC-V64 的首次原生安装使用 `--fresh`。从 legacy ArceOS LoongArch loader 切换时，该模式
把 A、B 都写成 native loader，旧 `BOOTLOONGARCH64.EFI` 只保存为
`BOOTLOONGARCH64.PREVIOUS.EFI` 备份，不进入 OTA 回滚槽，避免静默回退到旧
ArceOS loader。

`cargo xtask axloader test qemu --target x86_64-unknown-uefi` 使用同一块真实
FAT 映像跨多次启动，检查 `hostfwd` 上的直连、错误摘要、短请求、待试复位、
持久确认及旧槽恢复。宿主需要 `qemu-system-x86_64`、KVM 和 `python3`。
测试使用 `fatfs` 创建 ESP。完整的本地服务端联调以隔离配置和 loopback
管理端口运行，不安装 systemd 服务，也不修改 runner。

LoongArch native uses the same installer and QEMU flow. For that target the
launcher is `BOOTLOONGARCH64.EFI`, the PE machine must be LoongArch64, and the
installer accepts only the matching boot filename. The Loong QEMU command
requires `qemu-system-loongarch64` plus Loong UEFI CODE/VARS firmware; it does
not require an ArceOS loader configuration. Physical 3A6000 validation uses
the ArceOS board case above rather than an AxVisor host shell.

## Troubleshooting

`loader_snp_candidate_open_failed` 表示候选 SNP 打开失败，继续检查对应的 start、
initialize 或接收过滤错误；`NO_MEDIA` 表示未检测到链路。
`loader_snp_retry` 表示本轮没有取得地址，稍后重新轮选；`loader_snp_unavailable`
表示初始化失败且无法按临时网络故障重试。`loader_snp_dhcp` 给出实际地址，
`loader_snp_dhcp_lost` 表示租约丢失。
`loader_http_response_failed` 表示响应尚未完成确认。内核启动的原 ready 事务可以用同一 ID 重试；OTA 已持久提交时仍会重启，应按升级 ID 和运行摘要查询试运行结果。
UDP 公告只用于自动发现；有设备 IP 的直连调用仍可用。NIC 关闭失败时
`loader_snp_stop_failed` 记录原因并复位。
返回 `409 boot_epoch_mismatch` 时重新 GET 状态，使用新的启动代次发起请求。
`ready_to_handoff` 后出现交接错误，应核对 ELF/归档入口和 UEFI 退出路径。


LoongArch 交接的资源容量与存活对象分开管理。等待下载的 axloader 继续保有声明容量；
普通目标没有资源计划时，只保留当前镜像、未消费归档及显式存活分配。旧镜像、栈、
页表和逐核区在目标安装自身执行环境并绑定 CPU-local 后才回收，随后才初始化普通分配器。
`someboot::handoff::SealedHandoff::publish()` 在运行时停稳后的无分配窗口发布最终快照，持有交接守卫，直到目标接管或返回。
initramfs 解包借用结束后通过唯一所有者归还完整页；冻结的平台 map 不再修改。
机制、内存分类与失败边界见[启动内存回收设计](../../docs/design/someboot-boot-resources.md#4-启动内存回收)。
