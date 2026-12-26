---
sidebar_position: 1
sidebar_label: "概述"
---

# Axvisor

Axvisor 构建固定 package `axvisor`，并可在 Build Config 或 CLI 中选择一个或多个 VM 配置。它的核心职责是构建 hypervisor 本体；guest 的内存、设备、启动协议、firmware 路径等由 `vm_configs` 及 QEMU TOML 显式描述。

## 1. 命令边界

Axvisor 命令在固定 hypervisor package 上叠加 VM 描述选择；Build Config、VM TOML 和 host QEMU TOML 由不同入口消费。下表概括各命令的责任。

| 命令 | 职责 |
| --- | --- |
| `build` | 构建 Axvisor ELF 并准备客户机资源归档 |
| `qemu` | 准备 rootfs、读取 QEMU TOML 并启动 |
| `uboot` / `board` | 通过 U-Boot 或远程板卡启动 |
| `test qemu` / `test board` | QEMU 与板卡回归 |
| `test uboot` | Axvisor 专属的 U-Boot 真实板卡测试 |
| `defconfig <preset>` / `config ls/show` | 导出、列出或展示内置 Rust 配方 |

通用参数是 `--preset`、`--config`、`--arch`、`--target`、`--smp`、`--debug`；`--vmconfig <PATH>`（兼容 `--vmconfigs`）可以重复传入。QEMU 另有 `--qemu-config` 和 `--rootfs`。

## 2. 配置布局

### 2.1 文件组织

host 构建配方、QEMU 配置与 guest VM 配置分别维护，使 target 能力、host 启动和 guest 引导协议可独立演进。`axvisor/config/presets/` 的静态 registry 替代旧 board 文件扫描，`ConfigSource` 记录来源而不是伪造文件路径。

```text
platforms/examples/axplat-dyn/axvisor/configs/
├── qemu/                  # host QEMU boot contract
│   └── qemu-x86_64.toml
└── vms/                   # guest VM 描述，按 qemu/或具体板卡组织
    └── qemu/x86_64/linux-smp1.toml
```

请使用 `configs/vms/`（复数）路径。`configs/vm/` 是过时的文档路径，当前源码树不存在该目录。

Axvisor board Build Config 的额外字段为：

```toml
target = "x86_64-unknown-none"
features = ["ax-driver/nvme"]
vm_configs = ["platforms/examples/axplat-dyn/axvisor/configs/vms/qemu/x86_64/linux-smp1.toml"]
```

### 2.2 VM 选择

CLI 传入的 `--vmconfigs` 非空时覆盖该配置中的 `vm_configs`；否则使用 Build Config 中的列表。
相对 VM config 路径相对于 workspace 根解析；其中五个 `[kernel]` 镜像路径字段支持 Ostool
变量，并按原 VM config 目录解析相对路径。解析后的配置用于生成宿主 initramfs 的 `/guest/builtin/configs` 和
`/guest/builtin/images`；镜像旁的 `.axbt` sidecar 放入 `/guest/builtin/symbols`，与 Cargo 构建请求分离。Axvisor 统一按文件路径加载启动资源。

启动只索引 `/guest/builtin/configs`，不会因为配置被打包就创建客户机。宿主启动参数
`axvisor.vm_start=1,2` 选择按序创建并启动的 builtin ID；未选择的配置由 Web 或
shell 按需创建。`/guest` 下的动态池不覆盖 builtin ID，`/guest/vm_default` 不再
是启动覆盖目录。

## 3. 虚拟化后端

x86 后端由 CPUID 在运行时选择；QEMU TOML 暴露 VMX 或 SVM 扩展，Build Config 不选择同名 Cargo feature。SVM现有`smoke`和`functional`两个启动组，构建及运行配置分别位于`test-suit/axvisor/qemu/x86_64/svm/<启动组>/`。`functional`将原五项功能按`checks`顺序放在同一次启动中执行，逐项准备和回收客户机。

Smoke 显式使用 NVMe 磁盘根，并验证宿主文件读写和双 VM 磁盘隔离。SVM functional从该组宿主 initramfs 加载各项客户机。没有显式 `root=` 时保持内存根，不切根；没有块设备驱动或磁盘根也可直接运行客户机。

## 4. 默认配置

`cargo xtask axvisor defconfig <preset>` 将 Rust 配方展开后原子写到：

```text
tmp/axbuild/config/axvisor/build-<target>.toml
```

写出成功后更新 Snapshot 的文件选择，清除旧 SMP、VM 和 QEMU/U-Boot 路径，避免切换预设后混入旧资源；失败不更新快照。`config ls/show` 不写快照，既有 `config vm` 编辑入口保留。

无文件来源时按 target 的明确映射展开标准 QEMU 预设，不隐式生成文件。`--config` 可以选择完整自定义 TOML 或在 preset 上应用稀疏覆盖；显式缺失文件报错。

## 5. 命令示例

以下命令分别覆盖 QEMU guest 选择、x86 后端测试与 defconfig 流程。

```bash
# 默认 aarch64，指定 QEMU guest 描述
cargo xtask axvisor qemu \
  --vmconfigs platforms/examples/axplat-dyn/axvisor/configs/vms/qemu/aarch64/linux-smp1.toml

# x86 VMX 和 SVM smoke 验证宿主 NVMe 与双 VM 磁盘隔离
cargo xtask axvisor test qemu --arch x86_64 --test-case qemu/x86_64/vmx/smoke
cargo xtask axvisor test qemu --arch x86_64 --test-case qemu/x86_64/svm/smoke

# 板卡配置
cargo xtask axvisor config ls
cargo xtask axvisor defconfig qemu-x86_64
cargo xtask axvisor build
```

详见 [构建](./build)、[运行](./runtime) 和 [测试](./test)。
