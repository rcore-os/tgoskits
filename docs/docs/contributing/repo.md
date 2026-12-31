# 仓库结构与协作方式

## 1. 从开发板找到程序入口

以给新开发板运行 Starry 为例。先看 `platforms/axplat-dyn/bin/starry/src/main.rs`。这个文件决定最终执行哪个内核。`#[platform::export]` 标记的 `impl` 逐项选择硬件实现。主核调用 `Kernel::<Machine>::new(boot).run()`，次核调用 `Kernel::<Machine>::start_secondary(boot)`。替换板级实现不需要修改内核。

图中实线表示软件包依赖，虚线表示接口实现。每个程序独立编译，每次只选择一个内核。ArceOS 的平台示例只运行 Hello World，其他内置 Rust 应用共用 `apps/arceos/runner`。

```mermaid
flowchart TD
  A["bin/arceos"] --> AC["Hello World"]
  T["apps/arceos/runner"] --> TC["选中的其他应用库"]
  A & T --> K1["kernels/arceos"]
  S["bin/starry"] --> K2["kernels/starry"]
  V["bin/axvisor"] --> K3["kernels/axvisor"]
  A & T & S & V --> P["platforms/axplat-dyn"]
  P --> B["boot 与 platforms/common"]
  P -. 实现 .-> I["components/platform/ax-plat"]
  K1 & K2 & K3 --> R["ax-runtime 和各自启用的组件"]
  R --> I
```

部分板卡只需添加设备树、固件参数和启动配置。若固件交接、内存布局或设备发现机制不同，可创建独立平台工程，直接依赖 `starry` 并从 `starry::platform` 取得接口。硬件不支持虚拟化时，无须依赖 Axvisor。处理器上下文、用户态调用约定和客户机后端的边界见[平台契约](../architecture/platform/contract.md)。

## 2. 按职责放置代码

同一块板的资料集中在 `platforms/axplat-dyn/boards/<板卡名>/`。共享设备树放在 `hardware/`，固件与引导参数放在 `boot/`，系统特有配置放在对应的 `arceos/`、`starry/` 或 `axvisor/`。两个系统使用不同设备树时保留差异。模拟器按 `qemu-<架构>` 组织。

| 要修改的行为 | 从这里开始 |
| --- | --- |
| 启动交接与引导程序 | `boot/` |
| 平台实现、程序入口与板卡资料 | `platforms/axplat-dyn/` |
| 固定硬件的独立接入范例 | `platforms/static-virt/` |
| 系统启动及业务逻辑 | `kernels/<系统>/src/lib.rs` |
| 硬件契约、处理器指令和共享机制 | `components/platform/`、`components/arch/`、`components/runtime/` |
| 内存、文件系统、网络及虚拟化 | `components/{memory,fs,net,virtualization}/` |
| 驱动接口和设备实现 | `drivers/` |
| 应用及客户机工作负载 | `apps/` |
| 整机行为、外部接口、性能测量及夹具 | `tests/{system,contracts,benchmarks,fixtures}/` |
| 仓库命令、通用构建库、持续集成及工作台 | `tools/{xtask,axbuild,ci,hardware-kit}/` |

只有系统自身需要的实现放在该内核内。比如信号队列与用户内存访问由 `kernels/starry/src/signal/` 和 `kernels/starry/src/user_abi/` 管理。可被多个系统复用的机制按职责放入共享组件。独立软件包应有清楚的使用者、功能边界或单独的交付要求。

## 3. 构建与导出

在仓库根目录构建官方入口，或将其中一个入口和本地依赖导出到尚不存在的目录。导出工程有独立的 Cargo 工作区，保留同一套构建命令。

```sh
cargo xtask starry build --arch aarch64
cargo xtask platform export --kernel starry --output ../my-starry-board
cd ../my-starry-board
cargo xtask starry build --arch aarch64
```

从旧版本迁移时，内核依赖改为 `starry`，平台包名改为 `axplat-dyn-starry`，镜像使用 `starry` 和需要时生成的 `starry.bin`。外部脚本和本地保存的配置也需要同步更新。若需要退回旧版本，请同时恢复相应提交的清单、配置与链接脚本，重新生成镜像。

## 4. 维护来源与验证

`dev` 是默认开发分支。日常改动和手动生成的版本 PR 都合入 `dev`。维护者选定已验证的提交后，向 `main` 提 PR。若开发仍在继续，可以用短期 `release/*` 分支固定候选提交。合入 `main` 会自动发布新版本，操作步骤见[软件包发布](../ci/publishing/releases.md)。

整个工作区使用同一份 Git 历史。修改组件时同步提交使用者、声明、测试和说明。目录调整前导入的项目在[组件来源清单](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/component-origins.md)中保留原始地址与分支信息，原有版权和许可证继续保留。

根 `Cargo.toml` 记录成员和共享依赖。静态检查使用 `cargo xtask clippy --package <包名>`。宿主测试、内核测试和系统回归分别验证不同层次的行为，详见[测试指南](../build/test.md)。平台改动要实际确认启动路径、处理器状态和预期输出，不能仅凭镜像生成成功判断板卡可用。
