---
sidebar_position: 1
sidebar_label: "概览"
slug: /architecture/arceos
---

# ArceOS 架构

ArceOS 将内存分配、任务调度、中断和时间服务组装为内核库。板卡工程决定采用哪些硬件实现，选择应用库并生成最终镜像。Starry 和 Axvisor 直接复用公共组件，各自维护进程和客户机语义。

## 1. 从应用到镜像

执行 `cargo xtask arceos build --package arceos-helloworld --arch aarch64` 时，构建工具选择 `platforms/axplat-dyn/bin/arceos`。这里仅演示 Hello World：`main()` 直接调用 `apps/arceos/helloworld/src/lib.rs` 提供的 `arceos_helloworld::run()`。

指定其他内置 Rust 应用时，例如 `--package arceos-thread-test`，构建工具选择 `apps/arceos/runner`，只链接选中的应用库。镜像仍按请求的应用包名保存。添加这类应用时，在 `apps/arceos/` 下维护应用和选择逻辑，无需改平台示例。

### 1.1 入口选择

在最终程序的 `main.rs` 中，`Machine` 为 `arceos::platform::Platform` 选择硬件实现。主核把 `PrimaryBoot` 交给 `Kernel::<Machine>::new(boot)`。裸机应用通过 `kernel.run(application)` 传入回调；标准库应用通过 `kernel.run_rust_main()` 完成标准库初始化，再由二进制的 Rust 主函数调用应用。C 程序由平台静态库和 C 编译器共同链接。

```mermaid
flowchart TD
    P["板卡启动代码"] --> B["主处理器交接 PrimaryBoot"]
    B --> K["Kernel::run 或 run_rust_main"]
    K --> R["ax-runtime::start"]
    R --> A["内存分配和调度"]
    A --> D["中断、时钟和可选设备"]
    D --> U["应用库 run"]
    U --> T["刷新输出并关机"]
```

多核平台通过 `Kernel::<Machine>::start_secondary(boot)` 接收从核。主核按照硬件数量、处理器区域数和构建容量确定实际参与启动的处理器集合。所有参与者发布就绪后，应用才开始执行。

### 1.2 可选能力

独立平台可以从关闭默认功能开始。具体接入方式见[平台契约](../platform/contract.md)。开启一个内核功能后，平台提供该功能需要的硬件操作，编译检查和最终链接分别验证类型与实现是否完整。

| 功能 | 主要组件 | 使用场景 |
| --- | --- | --- |
| 基础执行 | `ax-runtime`、`ax-task`、`ax-alloc`、`ax-irq`、`ax-time` | 启动、调度任务、计时和串口输出 |
| `builtin-arch` | `axplat-arch`、`ax-cpu` | 使用官方处理器实现 |
| `smp`、`ipi` | `ax-percpu`、`ax-irq::ipi` | 多核调度和跨核调用 |
| `paging` | `ax-mm` | 地址空间和页表失效 |
| `drivers` | `ax-driver` | 设备发现和运行时串口 |
| `fs`、`net`、`display`、`input` | 文件系统、网络、图形和输入组件 | 按应用需要启用 |
| `std-compat` | `components/compat/ax-std`、`components/compat/ax-posix-api` | 支持 Rust 标准库入口和系统服务 |

## 2. 共享服务的边界

平台通过 `arceos::platform` 获取接口、宏和启动类型，通过 `arceos::percpu`、`arceos::cpu_local` 建立处理器区域。内核使用 `arceos::task` 和 `arceos::thread` 管理任务。内存和时间服务分别由 `arceos::memory` 和 `arceos::time` 提供。

### 2.1 硬件和内存

静态平台明确划出固件、内核、启动栈和剩余可分配区。动态平台通过 `someboot`、`somehal` 处理固件交接。平台必须保持内存描述有效，禁止分配器回收仍被硬件、从核或活动地址空间引用的内存。

### 2.2 调度和中断

任务创建时分配后端定义的寄存器存储。切换阶段只交换已有状态。进入调度器前，平台需保证处理器本地存储可定位当前任务。定时器中断经过控制器确认和公共中断分发，唤醒已到期的任务。外部静态示例通过工作任务睡眠和主任务等待完成来验证这条路径。
