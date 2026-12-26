---
sidebar_position: 2
sidebar_label: "平台契约"
---

# 平台契约

以一个串口程序为例，板卡工程选择 ArceOS 和一个应用库，自己提供启动代码、链接脚本、可分配内存和中断控制器。内核建立任务运行环境，随后调用应用库的 `run`。固定板卡可以从 `platforms/examples/static` 开始，通用固件平台可直接参考 `platforms/examples/axplat-dyn/arceos`。

## 1. 最终程序

一个镜像的每个底层接口只能有一个实现者。Cargo 的依赖和功能决定参与链接的组件，`trait-ffi` 定义和绑定调用符号。应用和公共运行时都不指定最终平台。

### 1.1 静态平台

板卡工程只依赖内核库即可取得所需的类型和宏。已支持的指令集可选用 `builtin-arch`，自带处理器实现的项目关闭它。下例在平台已安装处理器本地存储、栈、中断入口和内存描述之后运行。

```rust
use arceos::{PrimaryBoot, platform};

fn start(boot: PrimaryBoot) -> ! {
    arceos::start(boot, || {
        platform::console::write_text_bytes(b"ready\n");
    })
}
```

实际汇编入口在 `platforms/examples/static/src/aarch64.S` 和 `armv7.S`。平台在唯一的主处理器入口构造 `PrimaryBoot`。每个已获准启动的从处理器使用专属的 `SecondaryBoot`，两种凭证都只能在创建它的处理器上使用，不能复制、跨线程转交或共享。未建立相应硬件状态时构造凭证违反安全前提。

### 1.2 动态平台

`axplat_dyn::entry!` 把主处理器和从处理器回调绑定到 `__someboot_main` 和 `__somehal_secondary`。使用 Rust 标准库的最终程序由编译器提供标准库初始化入口，完成初始化后再调用应用库。

```rust
axplat_dyn::entry!(arceos::start_std, arceos::start_secondary);

fn main() {
    application::run();
}
```

StarryOS 使用自己的内核启动函数。Axvisor 的标准库入口在初始化完成后运行客户机管理服务。C 程序的启动适配由 `platforms/examples/axplat-dyn/arceos-c` 提供，构建工具把该静态库和 C 对象链接成一个镜像。

## 2. 硬件实现

`ax-plat` 只定义调用约定以及跨边界的数据类型。平台通过内核的公开路径取得这些接口。中断分发、时间换算和跨核页表失效分别归属相应的共享组件。

### 2.1 板卡接口

平台实现需要明确地址、资源和设备所有权。板卡名字是诊断信息，代码根据契约返回的能力选择行为。

| 接口 | 实现责任 |
| --- | --- |
| `boot::BootIf` | 发布启动参数、可选熵和初始文件系统。归档的读取、转移和释放分别有独立所有权 |
| `mem::MemIf` | 给出内存范围、直接映射、内核地址空间、启动栈及缓存维护条件 |
| `console::ConsoleIf` | 提供早期输出和输入，在串口接管失败时保持明确的所有权 |
| `irq::IrqIf` | 区分陷阱向量、控制器本地编号、全局中断标识和固件中断来源 |
| `time::TimeIf` | 读取单调计数器，提供频率和单次定时事件 |
| `init::InitIf` | 分开早期初始化和调度器可用后的硬件初始化 |
| `cpu::CpuTopologyIf`、`power::PowerIf` | 解析处理器拓扑、释放从核、关机和复位 |
| `platform::PlatformInfoIf` | 返回板卡名称 |

板卡需要通过 `BootIf::get_fdt` 提供设备树时，在所选内核上启用 `fdt`。固定硬件工程可以省去这个功能和解析器。

每个处理器进入运行时后，先核对本地存储和逻辑编号，再安装异常入口。平台的早期初始化钩子负责让单调计数器可读。返回后由运行时统一初始化调度时钟。只要硬件计数器已经可读，固定板卡就无需额外配置时钟。启用分页的内核随后建立正式页表。调度器就绪后，运行时调用可选的后期初始化钩子，最后完成中断注册和处理器上线。

平台移交初始内存文件系统时，只有实现 `unsafe trait InitramfsTransfer` 才能交出待回收页。实现者必须保证整页已映射、范围稳定且没有其余使用者。不能满足这些条件时保留归档内存，仍然可以提供只读归档。

中断控制器需要在允许设备注册前准备就绪。单次定时事件应在重新编程前按硬件规则完成确认。处理器间中断以实际的 `IrqId` 派发，调用方不假设中断域编号或寄存器编码。

三个内核都从根模块导出 `platform`、`percpu`、`cpu_local` 和 `irq`，其中 Axvisor 需启用 `runtime`。StarryOS 的内存管理和时钟分别通过 `paging`、`clock` 提供，关闭 `linux` 后这些底层接口仍然可用。ArceOS 分别在 `display` 和 `input` 启用时导出 `graphics` 和 `input`。

### 2.2 处理器接口

`ax-plat/src/arch` 规定中断屏蔽、异常向量、处理器本地寄存器、内存屏障和上下文切换契约。`ax-cpu` 提供已有处理器的底层指令，`platforms/arch` 将这些指令接到公共契约。

任务创建时使用后端提供的内存布局保存寄存器，切换时复用已有存储。启用分页后，描述符编码、页表几何和失效操作需要相互匹配。页表修改必须在相关处理器完成失效后才能回收旧页。使用用户态时用户寄存器优先于内核线程局部存储，具体硬件配置由平台和处理器后端保持一致。

## 3. 下游扩展

使用已有内核时，从该库的公开入口选择能力。无分页 ArceOS 无需设备树解析、动态驱动框架或虚拟化。StarryOS 的用户态扩展和 Axvisor 的客户机后端还需要各自的专属实现。

| 参考工程 | 可独立核对的契约 |
| --- | --- |
| `platforms/examples/static` | 已支持的处理器后端与外部 ARMv7-A 指令实现 |
| `platforms/examples/starryos-abi-consumer` | 用户寄存器、系统调用和用户地址访问边界 |
| `platforms/examples/axvisor-backend` | 客户机后端、生命周期动作和状态快照 |

接口消费工程用于检查内核导出的类型是否足够。某一指令集上的外部后端编译成功，只证明对应接口能够装配。该指令集上的用户程序或客户机仍需独立启动验证。
