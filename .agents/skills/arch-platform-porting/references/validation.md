## 验证层级

按实际改动选择受影响软件包、体系结构和用例。下面是可选的验证入口，不是提交拉取请求前逐项执行的清单；仅在失败或尚未覆盖的风险要求时扩大范围：

```bash
cargo xtask test --since <committed-base>
cargo xtask cross-test --arch <arch> --package axvm --features host-test --lib
cargo xtask ktest qemu --package <package> --arch <arch>
cargo xtask arceos test qemu --arch <arch> --test-group <group> --test-case <case>
cargo xtask starry test qemu --arch <arch> -c <case>
cargo xtask axvisor test qemu --list --arch <arch>
cargo xtask axvisor test qemu --arch loongarch64 --test-case qemu/loongarch64/smoke
```

`ktest qemu --arch <arch>` 的目标声明由 [discovery.rs](../../../../tools/axbuild/src/test/ktest/discovery.rs) 中的 `axtest_metadata()` 解析：优先使用 `[package.metadata.axtest].target_triples`，仅缺省时回退到 `[package.metadata.docs.rs].targets`。两者都缺省时默认 x86_64；有待执行测试的软件包，其已声明集合由 [plan.rs](../../../../tools/axbuild/src/test/ktest/plan.rs) 中的 `supported_targets()` 筛选、排序和去重，空集合或过滤后没有受支持裸机目标会报错，不回退到默认架构。

`[package.metadata.axtest] runtime = "board"` 的软件包不加入隐式 QEMU 计划，显式选中该软件包时会要求使用 `ktest board`。`[package.metadata.axtest.targets.<test>].board_only` 按 Cargo 测试名标记仅板卡目标，不是架构支持列表；默认 QEMU 不选中它，显式选中该测试时会给出同样提示。同一体系结构中选中的 ArceOS 内核测试软件包可放在一次串行 `ktest` 调用中；它不能替代受影响的 ArceOS Rust 与 C 测试套件用例。

LoongArch Axvisor 虚拟化扩展验证使用仓库容器，并在容器内构建 `xtask`：

```bash
docker run --rm -v "$PWD:/workspace" -w /workspace \
  ghcr.io/rcore-os/tgoskits-container-axvisor-lvz:latest \
  bash -lc 'cargo xtask axvisor test qemu --arch loongarch64 --test-case qemu/loongarch64/smoke'
```

修改 Rust 逻辑后再运行相应格式化和定向静态检查：

```bash
cargo fmt
cargo xtask clippy --package axbuild
cargo xtask clippy --package someboot
```

软件包列表按实际差异调整。

## 调试流程

Axvisor 的虚拟 Q35 根桥只注册一个 ECAM 窗口。核对 OVMF 的 `PcdPciExpressBaseAddress`、客户机 PCIEXBAR、MCFG 和 Linux 的 `/proc/iomem` 均指向 `0xe0000000..0xf0000000`。该地址由虚拟设备处理，即使与宿主资源的数值相同，也不允许直通宿主配置空间。

Axvisor x86 固件即使没有 TPM 也会探测 TIS 寄存器。核对 `plan_devices` 只为固件 TPM 窗口 `0xfed40000..0xfed50000` 和独立的 AMD FCH 窗口注册 `X86UnassignedMmioDevice`，读取返回全一，写入忽略。不得把探测地址直通给客户机或在 ACPI 中声明实际不存在的 TPM。分别用 VMX 和 SVM 的 `ovmf-acpi` 验证固件进入客户机。

Axvisor x86 默认 Linux 客户机由 `platforms/axplat-dyn/boards/qemu-x86_64/axvisor/guests/linux-smp1.toml` 和 Web API 的 `FORM_CMDLINE_DEFAULT` 提供启动参数。不要预设 `tsc=unstable`：Linux v7.1 的 `arch/x86/kernel/tsc.c::tsc_setup()` 会因此主动停用 TSC，退到 `drivers/clocksource/acpi_pm.c::read_pmtmr()` 的 PIO 读时钟；嵌套虚拟化中每次读取都会进入设备模拟，可能导致启动阶段超时。保留 Linux 自身的校准和不稳定检测，不用 `tsc=reliable` 强行跳过检测。修改两处默认值时，复用 `web-ui-vmx` 的真实 Linux 时钟源、命令交互、删除与重建检查，并在可用的 AMD 运行器上核验共享客户机基线；不能通过增加 `GUEST_BOOT_DEADLINE` 掩盖时钟开销。

Build Config 需要在 axbuild 默认参数上追加 CPU 或代码生成选项时，使用根级 `CommonConfig.rustflags` 数组，不通过 `[env] RUSTFLAGS` 整体替换来源；后者会遮蔽自动栈保护及 `DWARF`/`BACKTRACE` 参数。核对真实 rustc argv 与 ELF，而不只检查导出的 TOML。提取 ELF section 时为 `llvm-objcopy --dump-section` 显式指定独立输出 ELF，并核对输入摘要不变，避免取证过程重写原产物。

1. 定位最后一个可靠输出或机器状态转移：统一可扩展固件接口入口、内存映射、`ExitBootServices`、重定位、启用内存管理单元、安装陷阱向量、释放次处理器、第一条内核输出。
2. 在转移前后加入临时单字节串口或设备映射标记，找到根因后删除。
3. `xtask` 能传递或可临时改造时，使用 QEMU `-d int,cpu_reset,guest_errors` 或 `-S -s`。
4. 用 `llvm-objdump`、`readelf` 和映射文件检查符号与生成映像，确认运行时地址而不只看链接地址。
5. 顺序不确定时，先搜索本地 Linux 源码树，再检查匹配 `arch/<linux-arch>` 的内存管理单元、陷阱、对称多处理和缓存或地址转换缓存屏障；不得假设固定路径。
6. 一次性定时器平台必须先确认当前定时中断，再进入会重新编程下一事件的代码。LoongArch 定时处理器不能在 `_handle_irq()` 或 `dispatch_irq()` 后清除 `TICLR`，否则时钟滴答路径刚设置的近截止事件可能被迟到确认清除，使定时休眠挂起。
   LoongArch EIOINTC 的锁存事件也必须在设备派发前确认：`EioIntcCpuInterface::claim()` 已清除返回的 pending 位，平台的 `ActiveIrq` 不得在处理结束后再次清除，否则会覆盖处理期间同来源的新事件。LIOINTC 的电平来源和其他控制器的完成协议独立，不能套用 EIO 的规则。
7. RISC-V 平台级中断控制器平台在启用 `sie.SEXT` 前检查 `CPU_ENDPOINTS` 已发布且本核有端点。空槽次核保持外部中断关闭。对已绑定的监管者上下文取得所有权：清除固件或启动加载器遗留来源启用位、初始化阈值，并维护软件“来源已启用”状态，不从非零优先级推断。中断框架可以在动作禁用时设置亲和性，但亲和性变化不得提前启用来源。
8. 可行时把根因转化为回归测试或定向 QEMU 用例。

当前 `.vscode` 的 AArch64 调试路径按 axbuild 后端区分：ArceOS 与 Axvisor 的 `std` PIE ELF 位于 `target/aarch64-unknown-linux-musl/debug/`，Starry 的 bare ELF 位于 `target/aarch64-unknown-none-softfloat/debug/starry`。Axvisor 调试固定使用 `--preset qemu-aarch64`（`vm_configs = []`）和 `platforms/axplat-dyn/boards/qemu-aarch64/axvisor/qemu-aarch64.toml`，不依赖可变的默认文件或旧快照。

## 常见失败信号

- 停在 `Exiting UEFI boot services...`：检查陈旧内存映射键、退出后仍调用启动服务、退出后控制台、错误交接地址、内存管理单元切换或陷阱向量有效前异常。
- 高地址取指、装载或存储错误：检查内核高地址映射、直接映射、直接映射窗口、重定位偏移和符号地址基准。
- 地址转换缓存填充递归或静默复位：检查填充入口物理地址、陷阱向量映射、栈映射和地址转换缓存刷新。
- panic无帧而符号图已经加载：核对真实FP所处的永久boot stack是否在回溯器可读范围；LoongArch DMW boot stack可能不在最终高地址内核区。通过HAL实际boot_stack_bounds精确登记保留栈范围并检查整条Frame边界，不扩大成含未映射空洞的全地址范围。panic profile须完成AXBT文件系统加载，严格检查符号与行号。
- 次处理器没有输出：检查固件标识映射、启动参数缓存可见性、次处理器栈、逐处理器基址、页表根和逐处理器陷阱设置。
- Starry 启动但交互或系统测试失败：检查根文件系统准备、输入与控制台功能、终端尺寸假设和成功匹配规则。
- SE3588 的 [开机显示实验](../../../../platforms/axplat-dyn/boards/se3588/boot/display/README.md)要求厂商固件已启用 VP3 和 Esmart3。原生 HDMI0 路径要求固件未开启 HDMI0，由 StarryOS 读取 EDID、配置 PHY 与 VP0 并观察换帧。不要在 U-Boot 中访问未上电的 HDMI 控制器。仅固件对照路径需要匹配的 U-Boot 构建产物。分别检查帧缓冲、接收端画面和桌面图标，SCDC 未报告状态时不能据此认定已出图。
- SE3588 的 [Mali-G610 检查](../../../../apps/starry/ubuntu-desktop/se3588/README.md#61-csf-固件通信)使用根总线上的 `gpu@fb000000` 和独立的非一致性 DMA 映射。改动地址窗口时，分别验证复位中断、AS0 固件启动和 PING 应答。外部 IOMMU 或总线重映射需要单独适配。加速桌面另用 `--ubuntu --glamor` 检查上下文切换、GBM 和原生 HDMI0 指针。仅在独占的临时桌面中启用[拖动检查](../../../../apps/starry/ubuntu-desktop/se3588/README.md#32-窗口移动)。
- 非易失性存储或根文件系统缺失：检查外围部件互连总线命令启用、设备映射、直接内存访问转换、消息信号扩展中断或传统中断注册、启动硬件上下文和根文件系统修补路径；不得重新启用 `virtio-blk` 掩盖失败。
- Axvisor 只在 LoongArch 虚拟化扩展容器失败：检查容器 QEMU 路径、`cargo xtask ovmf --arch loongarch64`、`TGOS_OVMF_DIR`、目标工具链、虚拟化标志，以及 `xtask` 是否在挂载工作区内构建。
