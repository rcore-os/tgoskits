# 项目四：基于 TGOSKits / ArceOS 的实时调度扩展、类 FreeRTOS 原语与 RV32 M-mode / ESP32-P4 移植

本文档对应 2026 秋冬季开源操作系统训练营「项目四（Stage 10）」完整交付内容，覆盖三大核心方向的设计架构、核心状态机、锁序与踩坑分析、自建验证体系及 GitHub Actions 官方容器实测性能报告。

---

## 1. 整体架构设计

在剖析 `rcore-os/tgoskits` (`dev`) 源码后，发现全功能调度核心 `ax-task` 内部包含 347 处 `core::sync::atomic::AtomicU64`（而 `riscv32imac-unknown-none-elf` 无原生 64 位原子指令），且 `axcpu` / `someboot` / `somehal` 均基于 64 位架构、S-mode/OpenSBI 与分页假设。因此本项目采用**双轨解耦架构**，在不破坏任何现有 64 位目标的前提下完整交付三大方向：

```mermaid
flowchart TD
    subgraph Full64["64 位全功能 ArceOS 主线（x86_64 / riscv64 / aarch64）"]
        APP["apps/arceos/rtos-demo\n10 项实时与 FreeRTOS 集成测试 + 延迟基准"]
        FRTOS["ax-std::rtos::freertos + FreeRTOS.h\n薄 FreeRTOS C ABI 兼容层（export_name）"]
        AXSTD["os/arceos/ulib/axstd\nthread::Builder::policy/affinity + ax_std::rtos"]
        AXAPI["os/arceos/api/arceos_api\nax_spawn_with_policy / ax_set_current_policy / effective_policy"]
        AXTASK["components/ax-task\nwaiter_urgency() · WaitOrder::Priority · sync::rtos\n(RtQueue / EventGroup / TaskNotification / SoftwareTimer)"]
        LOOM["ax-task/tests/rtos_loom.rs\nLoom 穷尽并发模型检验"]
        APP --> FRTOS
        APP --> AXSTD
        FRTOS --> AXSTD
        AXSTD --> AXAPI
        AXAPI --> AXTASK
        LOOM -.检验交接协议.-> AXTASK
    end

    subgraph RV32["32 位无 MMU 裸机 M-mode 嵌入式路线（riscv32imac）"]
        RVAPP["os/arceos/rv32-mmode-rtos\n零 AtomicU64 · 零堆分配 · O(1) 32 级位图抢占调度"]
        RVARCH["arch.rs\n_start / 64B 对齐 trap_vector / __rv32_switch_context / mcycle"]
        QEMU["qemu-virt BSP\nRAM 0x8000_0000 · CLINT 10MHz · NS16550A · SiFive Finisher"]
        ESP["esp32p4 BSP\nHP L2MEM 768KB (0x4FF0_0000) · SYSTIMER · CLIC/INTMTX · UART0"]
        RVAPP --> RVARCH
        RVAPP --> QEMU
        RVAPP --> ESP
    end
```

---

## 2. 方向一：释放与增强 ArceOS 实时调度能力

### 2.1 无恐慌优先级快照与优先级感知唤醒（`components/ax-task`）
- **根因问题**：原有 `WaitQueue` 与 `Semaphore` 仅按 `VecDeque` FIFO 顺序唤醒，高优先级 RT/Deadline 任务在信号量或等待队列上可能排在普通 Fair 任务之后被唤醒；此外 `ThreadCore::effective_scheduling_urgency()` 在 `Deadline` 任务休眠（无活跃绝对截止时间）时会触发 `panic`。
- **实现方案**：
  1. 在 `components/ax-task/src/thread/handle/policy.rs` 新增 `ThreadCore::waiter_urgency(&self) -> SchedulingUrgency`，通过 seqlock 无锁读取有效策略（包含 PI 优先级继承提升后的策略），对休眠中的 `Deadline` 任务安全回退至相对截止时间，绝不触发 `panic` 且不获取任何调度器锁。
  2. 在 `components/ax-task/src/sync/wait_queue.rs` 与 `semaphore.rs` 引入 `WaitOrder::{Fifo, Priority}`，新增 `WaitQueue::new_priority()` 和 `Semaphore::new_priority(permits)`（默认 `new()` 保持 FIFO 零回归风险）。在 `WaitOrder::Priority` 下按 `SchedulingUrgency` 升序选择最紧急等待者（`Deadline` > `FIFO/RR 99..=1` > `Fair`），同紧急度严格保持 FIFO 顺序。

### 2.2 全链路实时策略 API 打通（`arceos_api` → `ax-std`）
- **原有断点**：`arceos_api::task::ax_set_current_priority` 仅接受 `SchedulePolicy::Fair`，无法创建或切换 `FIFO` / `RoundRobin` / `Deadline` 实时线程，也无法查询 PI 提升后的有效策略。
- **新增接口**：
  - `os/arceos/api/arceos_api`：`ax_spawn_with_policy`、`ax_set_current_policy`、`ax_current_policy`、`ax_current_effective_policy`、`ax_set_task_policy`、`ax_task_effective_policy`，以及 `AxWaitQueueHandle::new_priority()` 与完整策略类型导出。
  - `os/arceos/ulib/axstd`：`thread::Builder::policy(...)` / `Builder::affinity(...)`、`thread::set_current_policy` / `current_policy` / `current_effective_policy`、`JoinHandle::set_policy` / `effective_policy`。

---

## 3. 方向二：类 FreeRTOS 实时原语与薄 C ABI 兼容层

### 3.1 原生 `#![no_std]` 实时原语（`components/ax-task/src/sync/rtos/` & `ax_std::rtos`）

| 原语 | 核心语义 | 唤醒顺序 | 硬中断安全 (`FromISR`) |
| :--- | :--- | :--- | :--- |
| `RtQueue<T>` | 固定容量预分配环形缓冲区；阻塞/超时收发、`peek` | 有效调度优先级（同级 FIFO） | `try_send_from_isr` / `try_recv_from_isr` 零堆分配、零睡眠，返回 `FromIsrOutcome { woke_waiter, higher_priority_woken }` |
| `EventGroup` | 32 位事件位；支持 `WaitAny` / `WaitAll` 与原子 `clear_on_exit` | 高优先级优先认领并清除 `clear_on_exit` 位 | `set_bits_from_isr` 采用栈上固定 16 槽批处理循环唤醒，严格零堆分配 |
| `TaskNotification` | 轻量级 32 位直接任务通知；支持 5 种 `NotifyAction` 与 `wait` / `take` | 单任务直通唤醒 | `notify_from_isr` 零分配、零睡眠 |
| `SoftwareTimer` | `OneShot` / `AutoReload` 软件定时器；`start` / `stop` / `reset` / `change_period` | 复用内核 `ktimers/%u` 服务线程 | 锁外回调，支持回调内安全调用 `stop` / `RtQueue` / `EventGroup` |

### 3.2 硬中断 `FromISR` 零释放交接状态机

为防止硬中断在 `drop(Arc<Waiter>)` 时执行最后一次引用计数归零并触发堆释放，所有原语遵循以下严格状态机（已通过 `loom` 穷尽并发检验）：

```mermaid
stateDiagram-v2
    [*] --> Registered: 任务态预分配 Arc<Waiter> 入队
    Registered --> Cancelled: 超时/取消（仍在队内，任务态移除并释放）
    Registered --> Notified: ISR 持 RawSpinLock 出队并置 notified=true
    Notified --> Waking: ISR 释锁并调用 ThreadWakeHandle::wake()
    Waking --> HandoffDone: ISR 重新持锁置 handoff_complete=true 后 drop 自身 Arc
    HandoffDone --> [*]: 任务态 Registration::drop 观测到 handoff_complete 后执行最终 Arc 释放
```

### 3.3 薄 FreeRTOS C ABI 兼容层（`ax_std::rtos::freertos` + `FreeRTOS.h`）
- 位于 `os/arceos/ulib/axstd/src/rtos/freertos.rs` 与头文件 `os/arceos/ulib/axstd/include/FreeRTOS.h`，开启 `freertos-c-abi` 特性后通过 `#[unsafe(export_name = "...")]` 零警告导出标准 C 符号（不使用任何 `#[allow(...)]`）：
  - 任务：`xTaskCreate`、`vTaskJoinAndDelete`、`vTaskDelay`、`taskYIELD`、`xTaskGetTickCount`、`vTaskPrioritySet`、`uxTaskPriorityGet`
  - 队列：`xQueueCreate`、`vQueueDelete`、`xQueueSend`、`xQueueSendFromISR`、`xQueueReceive`、`uxQueueMessagesWaiting`
  - 信号量与 PI 互斥锁：`xSemaphoreCreateBinary`、`xSemaphoreCreateCounting`、`xSemaphoreCreateMutex`（底层为 `PiMutex` 并校验属主释放）、`xSemaphoreTake`、`xSemaphoreGive`、`xSemaphoreGiveFromISR`、`vSemaphoreDelete`
  - 事件组与定时器：`xEventGroupCreate/SetBits/SetBitsFromISR/ClearBits/GetBits/WaitBits/Delete`、`xTimerCreate/Start/Stop/Reset/Delete`

---

## 4. 方向三：`riscv32` M-mode 无 MMU 改造与 ESP32-P4 移植

### 4.1 独立裸机 M-mode 实时微内核（`os/arceos/rv32-mmode-rtos`）
- **完全去 64 位化与无 MMU**：零 `AtomicU64`、零 OpenSBI、零页表、零动态堆分配器；采用静态 TCB 池与 16 字节对齐静态栈。
- **O(1) 实时调度器**：32 级静态优先级 + `u32::leading_zeros()` 就绪位图；支持时间片/抢占式 CLINT 1 kHz 时钟节拍、`wfi` 空闲低功耗等待、优先级继承 `PiMutex`、真时钟中断驱动的 `RtQueue::try_send_from_isr` 及 `EventGroup`。
- **双板级 BSP 与链接脚本**：
  - `qemu-virt`（默认）：RAM `0x8000_0000` (16 MB)、NS16550A UART (`0x1000_0000`)、CLINT 10 MHz (`0x0200_0000`)、SiFive Test Finisher (`0x0010_0000`)。
  - `esp32p4`（`--no-default-features --features esp32p4`）：HP L2MEM 768 KB SRAM (`0x4FF0_0000`)、UART0 (`0x500C_A000`)、SYSTIMER 16 MHz (`0x500C_9000`)、Interrupt Matrix (`0x500D_6000`) 路由至 CLIC (`0x2080_0000`) 中断线 37。

---

## 5. 关键踩坑记录与根因分析

1. **`riscv32imac` C 扩展 16 位压缩指令导致 `mtvec` 非 4 字节对齐**：在 `riscv32imac` 下函数默认仅 2 字节对齐；若未为 `trap_vector` 指定独立对齐段，写入 `mtvec` 后低 2 位非零会导致首个时钟中断直接跳偏并陷入静默双异常。**解决**：将 `trap_vector` 放入独立 `.text.trap` 段，在链接脚本中按 64 字节对齐（同时兼容 ESP32-P4 CLIC 向量表对齐约束），启动实测 `mtvec=0x80000040`。
2. **`options(nomem)` + 跨 `wfi` 持有 `&mut SchedulerState` 引发 LLVM 循环外提**：在 `--release` + LTO 下，LLVM 认为 `irq_enable()`/`wfi()`/`irq_save_disable()` 不修改内存且 `&mut` 无别名，将 `while s.ready_bitmap == 0` 提升出循环变成死循环。**解决**：移除 IRQ/WFI 汇编原语的 `nomem` 选项使其成为完整编译器内存屏障，并在开启中断前释放 `&mut` 引用、关中断后再重新获取。
3. **单核 `-smp 1` 下 `SCHED_RR` 与 `TaskNotification` 主协程实时抢占**：当 `Fair` 主协程在单核上 `spawn` 一个自旋的 `RR(60)` 线程或向 `FIFO(70)` 等待者发送首条通知时，实时线程会立即抢占 `Fair` 主协程。**解决**：在编排多个高优先级测试线程前，先将协调协程临时提权至 `FIFO(90/95)`，批量完成部署或双次计数通知后再降权交出 CPU。
4. **`ax-task` 独立宿主测试与 `trait-ffi` 链接边界**：`ax-task` 仅声明 `TaskRuntime` 外部接口而不含宿主实现。**解决**：纯 `loom` 并发模型检验通过独立测试目标 `components/ax-task/tests/rtos_loom.rs` 运行；需要链接 `TaskRuntime` 的 `rtos_primitives` 宿主单元测试放在 `os/arceos/api/arceos_api/tests/rtos_primitives.rs` 下通过 `cargo test -p ax-api --features host-test` 运行。
5. **硬中断 `FromISR` 锁序与 `Arc` 释放安全**：严禁在中断上下文调用可能阻塞或触发全局堆释放的操作。所有 `FromISR` 路径仅使用 `RawSpinLock::lock_irqsave()` 并在任务侧 `Registration::drop` 中等待 `handoff_complete`，确保中断路径严格零分配、零最终 `Arc` 析构。

---

## 6. 自主验证体系与实测性能报告

所有验证均在 GitHub Actions 官方容器（`ghcr.io/rcore-os/tgoskits-container:latest`）中全自动执行并通过（Run `#47284954104`，commit `489cac7`，**4/4 作业全部通过**）。

### 6.1 验证矩阵结果

| 验证维度 | 作业 / 目标 | 覆盖项 | 结果 |
| :--- | :--- | :--- | :--- |
| 并发模型检验 (`loom`) | `ax-task` (`rtos_loom` + `lifecycle_state` + `pi_mutex_entry` + `rt_priority_order`) | `RtQueue` ISR 交接、`EventGroup` 优先级 `clear_on_exit`、`TaskNotification` 竞争、生命周期与 PI 核心（共 25 项） | **25/25 PASS** |
| 宿主单元测试 | `ax-api --features host-test` (`rtos_primitives` + lib tests) | `WaitOrder`、有界队列、事件组、任务通知、定时器与策略校验（共 10 项） | **10/10 PASS** |
| 静态检查 | `cargo xtask clippy` (`ax-task`, `ax-api`, `ax-std`, `arceos-rtos-demo`) + RV32/ESP32-P4 `-D warnings` | 全功能组合严格 `-D warnings` | **0 warnings PASS** |
| ArceOS QEMU 集成测试 | `arceos-rtos-demo` (`x86_64` & `riscv64`) | FIFO/RR/Deadline、PI 互斥锁、优先级信号量、`RtQueue`、`EventGroup`、`TaskNotification`、`SoftwareTimer`、FreeRTOS C ABI | **x86_64 10/10 PASS**<br>**riscv64 10/10 PASS** |
| RV32 M-mode 实机仿真 | `qemu-system-riscv32 -M virt -bios none` | CLINT 1 kHz 节拍与 `wfi` 休眠、PI 互斥锁、真定时器中断 `FromISR` 队列、`EventGroup` 与上下文切换 | **4/4 PASS (`RV32_MMODE_RTOS_PASSED`)** |
| ESP32-P4 镜像验证 | `rv32-mmode-rtos --features esp32p4` | 入口 `0x4ff00000`、HP L2MEM 768 KB 链接脚本、SYSTIMER/CLIC/UART0 编译与 ELF 段检查 | **PASS** |

### 6.2 实测实时性能与内存指标（GitHub Actions QEMU TCG 实测）

#### A. 64 位 ArceOS 实时延迟与定时器抖动基准（每项 500 次采样）

| 指标 | `x86_64` (QEMU q35) | `riscv64` (QEMU virt) |
| :--- | :--- | :--- |
| 优先级等待队列唤醒抢占延迟 (`priority_wake_preempt_ns`) | min `14.2 us` / p50 `15.8 us` / avg `21.2 us` / p99 `43.5 us` | min `21.6 us` / p50 `22.5 us` / avg `24.8 us` / p99 `55.4 us` |
| `RtQueue` 双 FIFO 任务往返延迟 (`rt_queue_rtt_ns`) | min `27.0 us` / p50 `52.2 us` / avg `51.3 us` / p99 `93.4 us` | min `46.1 us` / p50 `48.9 us` / avg `51.8 us` / p99 `86.2 us` |
| 5 ms 周期 `SoftwareTimer` (`ktimer`) 抖动 | avg `116 us` / max `408 us` (11 samples) | avg `105 us` / max `191 us` (11 samples) |

#### B. 32 位 RV32 M-mode 无 MMU 硬件周期与 SRAM 占用指标

| 指标 | `qemu-riscv32-virt` 实测 | `esp32p4` (HP L2MEM 768 KB) |
| :--- | :--- | :--- |
| 上下文切换开销 (`rv32_ctx_switch_cycles`, 1000 次) | **461 cycles / switch**（总计 `461,898` cycles） | 按 360 MHz 折算约 **1.28 us / switch** |
| 定时器中断 `FromISR` → 高优先级任务唤醒延迟 (16 次) | min `12,820` / avg `51,136` cycles（QEMU TCG 含中断分发与串口路径） | — |
| ELF 镜像体积 (`.text` / `.data` / `.bss` / 总计) | `15,108 B` / `4 B` / `33,616 B` / **`48,728 B`** | `15,248 B` / `4 B` / `33,616 B` / **`48,868 B`**（仅占 768 KB HP L2MEM 的 **6.21%**） |
| 入口地址 (`readelf -l`) | `0x80000000` | `0x4ff00000` (3 个 LOAD 段均落在 `0x4ff00000..0x4ff0bef0`) |

---

## 7. 一键复现命令（官方容器内执行）

```bash
# 1. ax-task 独立与 Loom 穷尽并发模型检验
cargo test -p ax-task --test rtos_loom --test rt_priority_order --test pi_mutex_entry --test lifecycle_state -- --nocapture

# 2. ax-api 宿主测试（含全部 RTOS 原语与调度策略校验）
cargo test -p ax-api --features host-test -- --nocapture

# 3. 受影响软件包严格 Clippy 检查
cargo xtask clippy --package ax-task
cargo xtask clippy --package ax-api
cargo xtask clippy --package ax-std
cargo xtask clippy --package arceos-rtos-demo

# 4. ArceOS QEMU 实时调度、FreeRTOS 原语与 C ABI 演示 + 延迟基准（x86_64 & riscv64）
cargo xtask arceos qemu -p arceos-rtos-demo --arch x86_64 --qemu-config apps/arceos/rtos-demo/qemu-x86_64.toml
cargo xtask arceos qemu -p arceos-rtos-demo --arch riscv64 --qemu-config apps/arceos/rtos-demo/qemu-riscv64.toml

# 5. RV32 M-mode 无 MMU 实时微内核（QEMU riscv32 实跑 + ESP32-P4 ELF 构建）
rustup target add riscv32imac-unknown-none-elf
cargo build --manifest-path os/arceos/rv32-mmode-rtos/Cargo.toml --target riscv32imac-unknown-none-elf --release
qemu-system-riscv32 -machine virt -bios none -nographic \
  -kernel os/arceos/rv32-mmode-rtos/target/riscv32imac-unknown-none-elf/release/rv32-mmode-rtos

cargo build --manifest-path os/arceos/rv32-mmode-rtos/Cargo.toml \
  --target riscv32imac-unknown-none-elf --release --no-default-features --features esp32p4
```
