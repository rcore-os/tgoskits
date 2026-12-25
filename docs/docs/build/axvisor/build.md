---
sidebar_position: 2
sidebar_label: "构建"
---

# Axvisor 构建

`cargo xtask axvisor build` 构建固定 package `axvisor`，随后准备客户机资源归档。内核只依赖 `CommonConfig` 中的驱动、CPU 容量、runtime 及功能配置；`vm_configs` 和 `--vmconfig` 是宿主 initramfs 的打包输入，客户机镜像不再编入内核。

## 1. 内核构建

`prepare_axvisor_request()` 选择架构、target 和 Build Config，`load_cargo_config()` 生成 Cargo 请求。改变客户机配置或镜像不会改变 Cargo 参数及环境。

### 1.1 配置装载

`--preset` 直接展开 `axvisor/config/presets/` 中的静态配方；无来源选择时使用 target 对应的标准 QEMU 预设，不生成文件。`--config` 可选择完全自定义 TOML 或叠加在预设上的稀疏覆盖，显式文件读取失败报错。统一的 `AxvisorConfig` 解析公共字段和 `vm_configs`，不再尝试多种嵌套格式；CLI `--smp` 覆盖 CPU 容量。`defconfig` 才显式导出到 `tmp/axbuild/config/axvisor/build-<target>.toml`。

文件系统是 Axvisor 的必需能力，无需 `fs` feature。块设备驱动仍由配置显式选择；只用 initramfs 启动客户机不需要块设备驱动。x86 虚拟化后端由运行时 CPUID 选择，QEMU TOML 控制暴露 VMX 或 SVM 扩展。

### 1.2 Cargo 装配

`load_cargo_config()` 固定 package/binary 为 `axvisor`，写入 `AX_ARCH` 和原始裸机 `AX_TARGET`，合并 `FEATURES` 后排序去重并验证平台边界。裸机 target 映射到工作区 musl PIE target，链接方式与交叉 C 环境由 axbuild 的共享适配函数维护。

工具构建 `axplat-dyn-axvisor` 软件包的 `axvisor` 目标并产出 ELF。QEMU 读取实际 TOML 后按 `to_bin` 决定是否转换为 BIN。客户机配置进入宿主启动归档，由 Axvisor 在运行时读入。

配置中的 `ax-driver/*` 直接选择平台驱动。`net`、`lockdep`、`rtc`、`rt-trace` 与 `efi` 由平台软件包转发。文件系统和对称多处理由官方装配启用。`vm_configs` 相对工作区根目录解析，配置内的相对镜像路径以其 TOML 所在目录为基准，`${package}` 指向官方动态平台目录。

`runtime.task_stack_size` 和 `runtime.scheduler_tick_ms` 通过本次 Cargo 子进程环境进入 runtime/HAL 的共同 helper。host facts 的容量使用 `ax_runtime::CPU_CAPACITY`，物理 CPU 数和 shell 的 SMP 展示使用实际在线数量；不再读取 `AX_SMP`。参数优先级和旧 env 迁移见[运行参数](../configuration#34-运行参数)。

## 2. 自带资源打包

`load_vmconfigs()` 与 `bundle::attach()` 在内核构建之外解析客户机配置、准备镜像并复用现有 newc 打包器。运行器将归档交给 QEMU、FIT 或板卡 HTTP Boot。归档中的配置只建立 builtin catalog；Axvisor 启动时按宿主 `axvisor.vm_start=<id>[,<id>...]` 延迟创建选中客户机。

### 2.1 打包输入

CLI 的 `--vmconfig <PATH>` 可重复，`--vmconfigs` 为兼容别名；非空 CLI 列表覆盖 Build Config 的 `vm_configs`。对于固定构建产物，Build Config 的 `vm_configs` 是 builtin 资源的权威来源；测试用例可在自己的 `host-initramfs.toml` 中指定列表，与共享 Build Config 分离。它们不会决定开机是否创建 VM，启动选择由宿主 cmdline 控制。

`kernel_path`、`dtb_path`、`bios_path`、`uefi_firmware_path`、`ramdisk_path` 可引用构建机文件，支持 `${workspace}`、`${workspaceFolder}`、`${package}`、`${tmpDir}`、`${env:NAME}`；相对路径按 VM TOML 所在目录解释。板卡自行构建的资源使用 `${env:AXVISOR_GUEST_ASSETS}` 指定本地资产目录。板卡启动也允许保留 rootfs 已提供的绝对资源路径；可取得的本地文件仍优先复制到自带包。客户机可写磁盘路径维持原值。

### 2.2 归档发布

`bundle::attach()` 校验镜像非空，将启动镜像放入 `/guest/builtin/images`，生成路径已重写的 `/guest/builtin/configs`；若镜像旁有同名 `.axbt` sidecar，则同步放入 `/guest/builtin/symbols`。内容哈希用于共享同一镜像；配置在内存根和磁盘根中使用相同路径。已有宿主归档保留，通过串接 newc 添加客户机资源；打包失败保留之前的输出。

构建命令也生成宿主归档。QEMU 用例会分别输出内核和归档的 SHA-256，便于核对复用的内核及实际资源。

## 3. 命令示例

以下命令使用默认构建、board 配置和显式 VM 输入。运行客户机还需按 [运行](./runtime) 选择宿主启动入口。

```bash
cargo xtask axvisor build --arch aarch64
cargo xtask axvisor build --preset qemu-x86_64
cargo xtask axvisor build --arch x86_64 \
  --vmconfig platforms/axplat-dyn/boards/qemu-x86_64/axvisor/guests/linux-smp1.toml
```

### 3.1 H610 原生 EFI

在仓库根目录运行以下命令。H610 预设使用工具链中的 LLVM 工具导出原生 EFI，并将本次生成的宿主归档复制到同一目录树。

```bash
cargo xtask axvisor build --preset h610-x86_64
```

默认输出目录为 `target/axbuild/axvisor/native/h610-x86_64/`。

| 相对路径 | 用途 |
| --- | --- |
| `EFI/AxVisor/h610.efi` | GRUB 通过 `chainloader` 加载的宿主程序 |
| `EFI/BOOT/initramfs.cpio` | someboot 从同一卷读取的 Linux 客机配置、内核和根文件系统归档 |

构建保留 ELF 和带哈希的宿主归档。其他预设沿用原有产物布局。构建不会安装文件或修改 GRUB。部署前检查同卷共享路径是否冲突，详见 [H610 引导与 GRUB 配置](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/axvisor-h610.md)。
