---
sidebar_position: 6
sidebar_label: "客户机控制台"
---

# Axvisor 客户机控制台架构

Axvisor 只有一个物理宿主控制台，但管理 shell 和多台客户机都需要收发字符。这个共享边界由 Axvisor 应用层的 `GuestConsoleMux` 管理：它是物理宿主输入的唯一读取者，决定当前前台，把输入送进对应 VM 的有界队列，并在多个客户机写同一个物理终端时完成输出仲裁。可选的 `web` 控制面还可以把管理 shell 和每个已登记 VM 映射到独立 WebSocket 字节流，而不改变物理 UART 前台。虚拟 UART 只通过 `SerialBackend` 读写字节，不拥有前台、快捷键或宿主终端策略。

本文说明应用层的输入 ownership、前台状态、backend generation/identity 有效性、输出模式和 VM 生命周期接入。UART 寄存器、FIFO、IRQ endpoint 与 vCPU poll 的完整语义见[设备运行时与中断架构](./device-runtime.md#5-串口完整路径)。

## 1. 模块与职责

控制台代码是 VM manager、shell、设备配置和虚拟串口之间的应用层适配器。

| 位置或对象 | 主要职责 | 所在阶段 |
| --- | --- | --- |
| `guest_console::GuestConsoleMux` | 全局入口；组合输入路由、前台切换、active generation/stable identity 校验和输出仲裁 | Axvisor 全生命周期 |
| `ConsoleCore` / `ConsoleState` / `GuestState` | 保存每 VM 的 `backend_generation`（active admission）与 `backend_identity`（stable incarnation identity）、4096 字节输入队列、运行集合、前台、上次前台与快捷键前缀状态 | 输入、输出和 lifecycle 更新 |
| `GuestSerialBackendFactory` / `GuestSerialBackend` | factory 为一个 host-console serial request 创建带 `(VMId, BackendGeneration)` 身份的 backend；backend 的 `try_write()` 把设备层字节调用转入 mux。`SerialBackend::try_write` 是通用 accepted-prefix 接口，当前 `GuestSerialBackend` 对 ordered record queue 的提交是 all-or-zero：整条 record 被接受时返回 `bytes.len()`，`WouldBlock` 或 stale 时返回 0 | configured node 创建；UART runtime 读写 |
| `GuestOutputMux` | 在 `BootMultiplex` 与 `Interactive` 间切换，补齐物理行，维护每 VM 16 KiB 环形输出，并生成回放 | 客户机输出与前台变化 |
| `guest_console/host.rs` | 在 vCPU 启动前取得唯一的 task-console RX、日志订阅与 output；output 移交给专用任务，其他路径只向固定队列提交事务 | Axvisor 初始化与 shell 主循环 |
| `network_console` | 在运行期登记与释放客户机通道（管理通道加 8 条客户机通道）、维护独占网页会话和 Axvisor 网页行编辑；不提供 raw TCP listener | `web` 功能启用时 |
| `shell/mod.rs` | 作为输入事件循环的唯一 owner，消费 `ConsoleInputEvent`，调用 `activate()`，每轮 reconcile VM 状态 | 管理 shell |
| `shell/command/vm.rs` | `vm start --console`、`vm console` 以及 start/stop/reset/resume/delete 的 mux lifecycle 调用 | 管理命令 |
| `AxvmManager` 接入 | 提供 VM registry/status；输入入队后、以及 ordered record 被消费释放容量后唤醒对应 VM；后台设备 poll 由指定 poll owner 执行 | VM lifecycle 与运行期 |

`GuestConsoleMux` 持有一个共享的 `ConsoleCore`。`ConsoleCore` 有两把任务上下文可睡眠的
`std::sync::Mutex`：`state` 保护以上全部可变状态以及 `backend_generation`/`backend_identity`，
`output_lock` 串行化输出提交以及 backend replacement/invalidation。客户机输出路径的固定
顺序是 `output_lock` → `state`（active admission）→ ordered `ConsoleLogSubscription`
record queue；提交阶段只做 admission 并把记录入队，不触碰物理 UART。其他同时使用两把 mux
锁的路径仍按 `output_lock` → `state` 加锁，禁止反向获取。网络分支不同时持有这两把锁：
它先在 `state` 下校验 generation，释放后才向对应的固定网络队列复制原始字节。

## 2. 初始化与宿主输入 ownership

`main.rs` 在打印 Axvisor banner、发布普通启动日志和创建宿主 selector 选中的 VM 的 vCPU task 之前调用
`configure_host_console()`。该函数从
`ax-runtime::console` 取得唯一的 `TaskConsoleInput`、`TaskConsoleOutput` 和可选的
`ConsoleLogSubscription`。配置过程由可睡眠的一次性锁串行化；只有 output worker 创建成功
后才发布 `HostConsole`，因此不会暴露半初始化 capability，也不会并发创建两个 worker。
所有读写入口先通过 `OnceLock::get()` 做非阻塞 ready 检查；发布前不会等待配置锁或进入
可睡眠 output，提前到达的内部事件也不会触发未初始化 panic。
runtime UART 已接管时，RX IRQ 与 owner worker 发布输入并唤醒 shell；没有匹配的 runtime
UART 时，同一 capability 内部使用 RawHal。Axvisor 不维护另一条 platform reader 或亲和性状态。

```mermaid
flowchart LR
    UART["物理宿主 console"]
    Reader["shell loop<br/>task-console event wait"]
    Route["GuestConsoleMux<br/>route state"]
    Shell["ShellByte / ShellSequence<br/>命令行编辑器"]
    Queue["GuestState.input<br/>4096-byte queue"]
    Notify["锁外 AxvmManager::notify_vm"]
    Poll["指定 poll owner 轮询虚拟设备"]
    Backend["GuestSerialBackend::read"]

    UART --> Reader --> Route
    Route -->|未附着| Shell
    Route -->|已附着| Queue
    Queue --> Notify --> Poll --> Backend
```

`read_host_byte()` 每次从唯一的 `TaskConsoleInput` capability 消费至多一个有效字节；RX
错误项保留在公共 runtime 层并在这里跳过。输入与日志都暂时为空时，shell 调用
`wait_event()`，由 RX worker 或完整日志记录发布直接唤醒，不进行 `yield_now()` 忙轮询。模块
契约明确禁止其他 Axvisor 组件再次取得输入 capability，否则初始化会得到明确错误，而不会
形成两个 reader 拆分输入流。

日志订阅只在完整 record 边界切换。shell 未附着 guest 时，mux 先清除当前编辑行、输出宿主
日志，再重画 prompt、内容和光标；guest 位于前台时，宿主日志按完整记录进入 2 MiB 有界
backlog，返回管理 shell 后再回放。底层 64 条 record 队列对宿主日志发布路径的溢出以摘要
报告；guest raw output 的提交在队列满时返回 `WouldBlock`，由 PL011 retained TX FIFO 重试而
不计入丢弃摘要。mux backlog 的溢出同样以摘要报告，不把宿主日志字节注入 guest 虚拟 UART。

## 3. 输入状态机与前台选择

`ConsoleState.attached` 为 `None` 时，普通字节返回 shell；为 `Some(vm_id)` 时，普通字节写入该 VM 的输入队列。`Ctrl+X`（`0x18`）只设置 `shortcut_prefix_pending`，等下一个字节再决定动作。

| 当前状态与输入 | 状态变化 | 字节去向 |
| --- | --- | --- |
| shell + 普通字节 | 保持 shell | `ShellByte(byte)` |
| shell + `Ctrl+X` 后跟未知字节 | 保持 shell | `ShellSequence(Ctrl+X, byte)`，由 shell 按原顺序消费 |
| attached + 普通字节 | 保持当前前台，并进入 interactive output | 当前 VM 队列 |
| `Ctrl+X h` | 清除 `attached` 和前缀状态 | 返回 shell；不把快捷键送给客户机 |
| `Ctrl+X [` | 选择前一个 running VM | 新前台；按 VM ID 向前环绕 |
| `Ctrl+X ]` | 选择后一个 running VM | 新前台；按 VM ID 向后环绕 |
| `Ctrl+X Ctrl+X` | 前台不变 | 向当前 VM 发送一个 `Ctrl+X`；在 shell 中返回一个 `ShellByte(Ctrl+X)` |
| `Ctrl+X` 后跟其他字节 | 前台不变 | 向当前 VM 原序发送两个字节；在 shell 中返回 `ShellSequence` |

`running` 是按 VM ID 排序的 `BTreeSet`。宿主 selector 启动不会选择前台 VM；快捷键切换以当前 `attached` 为锚，没有当前前台时以 `last_attached` 为锚，并在集合首尾环绕。两者都不存在时，`[` 从最大 ID 开始、`]` 从最小 ID 开始。集合为空则返回 `NoRunningGuest`，由 shell 打印诊断并重绘当前命令行。

### 3.1 有界输入与唤醒

每个 `GuestState.input` 最多保存 4096 字节。一次路由只写剩余容量，超出部分从本次输入尾部丢弃；已有队列内容不会被淘汰，调用者不阻塞，也不会把溢出字节改投给 shell。第一次溢出发布一条完整宿主 warning，guest 读出至少一个字节后才允许报告下一次溢出，避免静默丢失和 warning flood。backend 的 `read()` 按调用方 buffer 大小从队首取出字节。

`route_host_byte()` 在持有 mux 锁时只完成状态修改和入队，把待唤醒的 VM ID 放进 `RoutedInput`。公共入口释放 `state` 和 `output_lock` 后才调用 `AxvmManager::notify_vm()`；唤醒失败只记录 warning，已入队字节仍保留。这个锁外调用避免 mux 锁跨入 VM manager 和 scheduler。

通知只设置可合并的 device-work 标志，不为每个字节保留一次 poll。虚拟 UART 首次接收至多 64 字节，此后由 RBR/DR 消费释放空间继续接收；FIFO 满时余量留在 `GuestState.input`，不靠重复通知填满或排空队列。后台 poll 与寄存器续读共享同一接收读锁，后台 poll 会等待在途读完成，因而不会吞掉在途空读期间新输入的唯一通知；这个锁不跨越 UART 状态锁调用 mux，详见[串口完整路径](./device-runtime.md#5-串口完整路径)。

`route_network_input(vm_id, bytes)` 复用同一有界队列和锁外唤醒，但它先要求目标
VM 仍在 running 集合且存在当前 backend generation。该入口按 VM ID 直接路由，
不取得物理 `TaskConsoleInput`、不解析 `Ctrl+X` 快捷键，也不改变 `attached`。

### 3.2 命令附着与 foreground 激活

`vm console <VM_ID>` 和 `vm start --console <VM_ID>` 最终都调用 `guest_console::attach()`。它先从 manager 查找 VM。`Running` VM 被记入 running 集合并设置 `attached`；`Stopped` VM 则只在 `output_lock` 下 drain 仍保留的 ring，补齐未结束行，不设置前台也不接收输入。不存在、没有 console state，或处于 Ready/Paused/Stopping 等中间状态时返回明确错误。

运行中 VM 的命令先打印“已附着”提示，再调用 `activate(vm_id)`。`activate()` 只有在该 VM 仍是当前前台时才把输出切到 `Interactive { foreground: Some(vm_id) }` 并回放缓存，因此 shell 提示与客户机历史输出不会颠倒。快捷键切换也由 shell 收到 `Attached` 事件、打印提示后调用同一入口。已停止 VM 的 replay 在 `attach()` 内完成，命令随后打印完成信息并由 shell 正常重画提示符。

## 4. Backend generation 的创建与有效性

generation 用来拒绝仍持有旧 backend Arc 的设备实例。它的数值和“哪个 generation 当前有效”都属于 mux，不属于 UART、device graph 或 VM manager。

### 4.1 Factory 何时创建 generation

Axvisor 在 `AxVMConfigParams` 中为每台 VM 注入一个 `GuestSerialBackendFactory`，但持有 factory 不等于已经分配 generation。configured serial request 转成 `DeviceNodeSpec` 时，`SerialDeviceModel` 只在以下两种情况调用 factory：

1. request 显式设置 `backend = { type = "host-console" }`；
2. request 没有 `backend`，并且该实例的 `host_console_by_default` 为 `true`。默认 `console0` 使用这条规则。

显式 `null` 不调用 factory；额外普通串口没有 backend 且 `host_console_by_default == false` 时也直接使用 `NullSerialBackend`，不会产生 mux generation。配置装配还拒绝一台 VM 拥有多个 host-console serial owner。

factory 调用 `ConsoleCore::create_serial_backend()` 时，在 `output_lock` → `state` 下递增 `next_backend_generation`，用新的 `GuestState` 替换该 VM 的旧状态，并重置其 output state。新 backend、`GuestState.backend_identity` 与 `GuestState.backend_generation` 同时记录该值，因此同 VM 的下一次 factory 创建会立即使前一个 backend 的 identity 与 active admission 一起失效。

### 4.2 Reset 复用同一 generation

reset 是最容易误判 generation 语义的路径，因为它重建 runtime 却不重新走配置。下图从 configured request 出发追踪 backend `Arc` 的传递：factory 只在 request 转成 `DeviceNodeSpec` 时调用一次，之后 model、device plan 和两次 runtime 构建共享同一个 `Arc`。

```mermaid
flowchart TD
    Request["configured serial request"]
    Factory{"host-console 条件成立？"}
    Create["factory.create<br/>mux 分配 generation g"]
    Null["NullSerialBackend<br/>无 mux generation"]
    Model["SerialDeviceModel 持有 Arc backend(g)"]
    Plan["AxVMResources.device_plan<br/>保留同一 model"]
    Runtime1["第一次 DeviceRuntime build<br/>clone Arc backend(g)"]
    Reset["AxVM reset<br/>teardown runtime + prepare"]
    Runtime2["重建 DeviceRuntime<br/>再次 clone Arc backend(g)"]

    Request --> Factory
    Factory -->|是| Create --> Model --> Plan --> Runtime1
    Factory -->|否| Null --> Model
    Runtime1 --> Reset --> Runtime2
    Plan --> Runtime2
```

factory 返回的 `Arc<dyn SerialBackend>` 被 `SerialDeviceModel` 持有；model 又保存在 `AxVMResources` 的不可变 device plan 中。`SerialDeviceModel::build()` 每次只把这个 Arc clone 给新 UART runtime。`AxVM::reset()` 会停止旧 runtime、重置 transient resources、再从同一 device plan prepare，因此 reset 前后的 UART 使用同一个 backend Arc 和同一个 generation。reset 命令成功后调用 `mark_running()`，不会分配新 generation，也不会恢复一个此前已被显式清除的 generation。

只有重新走 configured request → `DeviceNodeSpec` 并再次调用 factory，才会为该 VM 创建新 generation。不能把“runtime rebuild”或“reset”泛化成 generation replacement。

### 4.3 Active admission 与 stable identity

`GuestState` 为每个 host-console backend 保存两个 generation 角色：

- `backend_generation` 是 active admission：`read_guest_input()` 和 `write_guest_output()` 都要求传入的 generation 与它相等，否则分别返回 0；`mark_stopped(vm_id)` 清空它并清输入、从 running 移除，因此 stop 后新的输入和输出提交都被拒绝。
- `backend_identity` 是该 backend incarnation 的稳定身份：`mark_stopped()` 保留它与该 VM 的有界输出；`replay_guest_output(tag, bytes)` 消费已经进入 ordered record queue 的记录时按 identity 校验，所以 stop 前已接纳的记录仍跨 stop 回放。backend replacement 或 `remove(vm_id)` 删除整个 `GuestState`，旧 identity 随之失效，旧 backend 的新提交与 replay 都被拒绝。

`GuestSerialBackend::try_write()` 先检查 active generation，再把整段 bytes 作为一条带 `(VMId, BackendGeneration)` tag 的记录提交给 ordered `ConsoleLogSubscription` queue。队列满时 runtime 以 `WouldBlock` 拒绝整次提交，`try_write()` 返回 0，PL011 retained TX FIFO 保留字节等待下一次 poll；这不算作 host-log drop，只有 runtime 实际丢弃的记录才计入摘要。

被拒绝的提交会在该 VM 的 `GuestState.retained_tx` 上记下本次提交的 active generation，把容量
释放后的 device-poll 唤醒留给 pop 路径发布（见 6.1 节）。

设备 runtime 的底层 stop、drop、reset 或 manager remove 不会自动调用这些应用接口。下一节列出了 Axvisor 应用层的实际调用路径。

## 5. VM 生命周期接入

控制台状态由命令路径主动更新，再由 shell 周期性对账；它不随 `VmStatus` 自动同步。

| Axvisor 路径 | manager 操作成功后的 mux 调用 | generation / 输出 / foreground 结果 |
| --- | --- | --- |
| 宿主 selector 启动 | `start_selected_vms()`；按 `axvisor.vm_start` 顺序创建、启动并登记 | 不选择 foreground；每台选中的 VM 输出保留在自己的有界 ring 中，等待显式附着 |
| 无 selector | 只建立 builtin catalog，不创建 VM | console 只保留管理通道；Web/shell 后续按需创建并登记 |
| `vm start` | `mark_running(vm_id)` | 保留现有 generation；加入 running，不自动改变 foreground |
| `vm start --console` | start 的 `mark_running`，再 `attach()`、打印提示、`activate()` | 切到目标并进入 Interactive，回放其 ring |
| `vm console` | `attach()` 根据状态选择交互附着或停止后回放 | Running 时切 foreground；Stopped 时 drain ring 后留在 shell |
| `vm stop` | shutdown request 成功后立即 `mark_stopped(vm_id)` | 请求发出即清 active generation 和输入，保留 identity 与输出；若是前台则转为无 foreground，不等待最终 `Stopped` |
| `vm reset` | reset 完成且新 runtime 已 Running 后 `mark_running(vm_id)` | device plan 复用原 backend；generation 不变。该命令没有先调用 `mark_stopped` |
| `vm resume` | resume 成功后 `mark_running(vm_id)` | 加入 running，generation 与 foreground 不变 |
| `vm delete` | 先取 `backend_identity(vm_id)`，manager registry 成功移除后 `remove_if_backend(identity)`，再调用 `vm.destroy()` | 删除所有 mux state 并让旧 identity 失效；若是前台则返回 shell。destroy 失败不会恢复已删状态 |
| guest 自行退出、deferred reset、HTTP 等非 shell 状态变化 | 没有直接 mux lifecycle hook；shell 循环调用 `reconcile_vm_states()` | 以 registry 中实际 `Running` 集合修正 running 和 foreground；当前前台的已接纳记录尚未回放时延后解除前台，保留输出行；其他 VM 的状态不等待队列排空 |

`reconcile_vm_states()` 每轮读取 manager registry，只把状态恰为 `Running` 的 ID 放入运行集合，并保留其他 VM 的 output ring。有序队列接纳 guest 写入时，`GuestState.queued_output_bytes` 记录尚未回放的字节数，`replay_guest_output()` 从队列取出同一代际记录时扣减。如果不再运行的 VM 仍是当前前台且有这些已接纳字节，`set_vm_states()` 暂缓解除前台，并在 `GuestOutputMux::reconcile_running()` 中保留该 VM 的物理行所有权；这些记录仍可按 `backend_identity` 校验回放。最后一条记录回放后，下一轮对账才清 `attached`、补齐物理行并重绘 shell 提示符。停机不等待物理 UART，队列持续不出队时也不会阻塞 vCPU；显式 `vm stop` 命令仍按其独立的立即失效语义处理。

reconcile 不是 `mark_stopped()` 的别名：它只按 manager 的完整 Running 集合对账 foreground，不失效 generation 或输入，避免 Paused 等非 Running 状态丢失可恢复 backend。两条路径都保留 bounded ring；只有 backend replacement 或 `remove()` 会明确删除旧输出。

## 6. 输出模式与行级仲裁

客户机 TX 由 `GuestSerialBackend::try_write()` 进入 mux，但该回调可能位于 vCPU 固定且禁止
抢占的区域，不能分配、睡眠或等待物理 UART。`SerialBackend::try_write` 是通用
accepted-prefix 接口，但当前 `GuestSerialBackend` 对 ordered `ConsoleLogSubscription` 的提交
是 all-or-zero：`try_write()` 先在 `output_lock` 下用 `backend_generation` 做 active
admission，再把整段 bytes 作为一条带 `(VMId, BackendGeneration)` tag 的记录提交；整条记录
被接受时返回 `bytes.len()`，队列满返回 `WouldBlock` 或 generation stale 时返回 0，因此当前
backend 不会部分接收一条 record。队列满时 PL011 retained TX FIFO 保留未接受的字节等待下一次
poll；这条路径不记 host-log drop，也不会回滚已经排队的记录。

shell task 每次取出完整 record 后以 tag 调用 `replay_guest_output()`，由 `backend_identity`
校验该 incarnation 是否仍然存在，再在 `GuestOutputMux` 中流式格式化并提交到固定 64 KiB
host transport queue。host transport 满时，直接提交（shell 输出、宿主日志回放，以及没有
ordered subscription 时的 guest 直接 replay）整事务回滚并累计丢弃摘要；专用 output worker
从该队列取出批次，可睡眠地写 `TaskConsoleOutput`。没有 ordered subscription 时，
`write_guest_output()` 跳过 record queue，直接在 host transport 上 replay，成功返回全长
（`bytes.len()`），失败返回 0。`web` 分支复制 `try_write()` 实际返回的 accepted
字节；在当前 `GuestSerialBackend` 中即整段或 0。

```mermaid
flowchart LR
    TX1["VM 1 backend.try_write"]
    TX2["VM 2 backend.try_write"]
    Lock["output_lock"]
    Valid{"backend_generation current?"}
    Record["ordered ConsoleLogSubscription<br/>record queue + (VMId, generation) tag"]
    Full["WouldBlock<br/>记 retained_tx 并返回 0"]
    Retry["PL011 retained TX FIFO<br/>device poll 重试（被阻塞的 guest）"]
    Shell["shell task<br/>read_host_log + replay/route"]
    Drain["take_retained_tx_retry_vms<br/>output_lock → state，锁外 notify_vm"]
    Identity{"backend_identity valid?"}
    Mode{"GuestOutputMux mode"}
    Boot["显式 BootMultiplex<br/>完整行 + 可选 [VM n]"]
    Fore["Interactive foreground<br/>ring replay + direct output"]
    Back["Interactive background / detached<br/>16 KiB ring"]
    Queue["HostOutputTransaction<br/>固定 64 KiB 队列，整事务提交或回滚"]
    Worker["output worker<br/>可睡眠 write_all"]
    Host["TaskConsoleOutput<br/>物理 console"]

    TX1 --> Lock
    TX2 --> Lock
    Lock --> Valid
    Valid -->|否| Drop["丢弃且不改仲裁状态"]
    Valid -->|是| Record
    Record -->|queue 满| Full
    Full -->|保留未接受字节| Retry
    Full -->|记当前 active generation| Drain
    Shell -->|任何 record 被消费| Drain
    Drain -->|generation 仍有效| Retry
    Record --> Shell --> Identity
    Identity -->|否| Drop
    Identity -->|是| Mode
    Mode --> Boot --> Queue
    Mode --> Fore --> Queue
    Mode --> Back
    Back -->|以后 select_foreground| Fore
    Queue --> Worker --> Host
```

### 6.1 队列容量释放后的 retry 唤醒

`WouldBlock` 只表示“这一次提交被容量拒绝”，被拒绝的字节仍由 PL011 retained TX FIFO 持有；恢复
信号必须交给真正持有字节的那个 VM 去重新 poll 设备，而不是交给被消费记录的 owner。因此
`ConsoleCore::write_guest_output()` 在 `output_lock` 下完成 active admission 与 ordered record
提交，并且只有 host 返回**恰好** `RuntimeError::WouldBlock` 时，才在同一个 `output_lock`
临界区内给该 VM 的 `GuestState.retained_tx` 记下本次提交的 active generation。这个标记是
`GuestState` 上的一个 `Option<BackendGeneration>`：producer 只翻转已存在 entry 的字段，不分配、
不睡眠，也不新建平行队列、计时器或事实源。提交成功（`Ok(true)`）或没有 ordered subscription
（`Ok(false)`，直接 replay 到 host transport）时清掉旧标记。

shell task 从 ordered queue 取出一条 record 后调用 `replay_guest_output()`（带 tag）或
`route_host_log()`（宿主日志或合成空记录）；两个入口都会在锁外发布唤醒：
`take_retained_tx_retry_vms()` 在 `output_lock` → `state` 下遍历各 `GuestState`，把
`retained_tx` 仍是当前 active generation 的 VM 取出并清标记，返回后两个锁都已释放，才逐个调用
`AxvmManager::notify_vm()`。被弹出的 record 可能是宿主日志（没有 tag），也可能属于另一台 VM，
所以唤醒集合只来自被阻塞 backend 自己的 generation，绝不会来自 record 的 tag。没有 pending
标记时不调用 `notify_vm()`，因此不会为未阻塞的 guest 产生多余唤醒。

`output_lock` 同时串行化 producer 的“提交 + 记标记”和 consumer 的“drain”，因此
pop/write 交错只剩三种可观察结果，“检测到队列满”和“记下等待 retry 的 backend”之间不会
丢唤醒：

| 交错 | 队列状态 | 结果 |
| --- | --- | --- |
| drain 早于 producer 的提交 | 容量已释放 | 提交返回 `Ok(true)`，不记标记，不需要唤醒 |
| pop 落在提交与记标记之间 | 容量已释放，但 producer 已判定 `WouldBlock` | drain 被 `output_lock` 挡到 producer 记完标记之后，仍能看到该 VM 并发布 poll |
| drain 晚于提交 | 对本次提交容量仍然满 | producer 记标记，之后一次 pop 的 drain 再发布 poll |

唤醒只在 mux 锁全部释放后发布，因此不会把 `output_lock`/`state` 带进 manager 与 scheduler；`notify_vm`
设置 Release 的 pending device-poll flag 并 kick vCPU0，即使请求早于 guest 进入 WFI 也会在
park 前被看到，guest 随后的 device poll 会让 PL011 `drain_tx()` 重试 retained FIFO。

drain 挂在 `replay_guest_output()`/`route_host_log()` 两个 pop 入口上：shell 每消费一条 record
后调用其中之一，mux 不校验这次调用是否真的对应一次弹出。因此在容量并未真正释放时调用同一
入口（例如宿主日志 drop 摘要的合成空记录路径）只会多发布一次幂等的 device-poll 请求，不会
漏唤醒，也不会重复投递字节。

生命周期上，标记只在仍有效时发布：`mark_stopped()`、reconcile 的 terminal 转换与
`set_vm_states()` 的 inactive 转换都会走 `GuestState::invalidate_backend()` 清掉
`retained_tx`；backend replacement 用新的 `GuestState` 覆盖旧状态；`remove_if_backend()`/
`remove()` 删除整条 entry。因此 stop 或 replacement 之后不会再有针对旧 generation 的 retry
唤醒，而 stop 前已经进入 ordered queue 的记录仍按 identity 正常 replay，与 4.3 的
active admission/stable identity 语义一致。

### 6.2 缓存启动输出

`GuestOutputMux` 默认处于 `Interactive { foreground: None }`：无论当前有一台还是多台 running VM，客户机 TX 都只写入各自的 ring，不写宿主终端。Axvisor 的宿主 selector/按需启动路径不自动附着客户机，也不进入 `BootMultiplex`。因此管理 shell 和宿主日志始终可见，而 Linux/ArceOS 等客户机的启动输出要到 `vm console <VM_ID>` 成功后才回放。

`BootMultiplex` 仍是仲裁器可显式选择的完整行输出模式，但不属于 Axvisor 的宿主 selector/按需启动流程。它只在调用方明确要求时同时观察多个 VM：只有一个 running VM 时，pending 字节立即输出且不加前缀；多个 VM running 时，mux 等某个 VM 的 pending 中出现 `\n`，再一次取出一条完整逻辑行并加一个 `[VM n] ` 前缀；同一行被多次 backend write 分片时仍只加一次前缀。未结束片段留在该 VM 的 ring，不与另一 VM 的行拼接。

### 6.3 `Interactive`

`activate()` 或附着后的第一次普通输入会选择 foreground 并进入 Interactive。前台写先回放它在 ring 中的内容，再直接输出当前 bytes；后台 VM 只追加 ring，不写宿主。`Ctrl+X h`、前台 stop/delete/reconcile 会调用 `buffer_all()`，把 mode 设为 `Interactive { foreground: None }`，此后所有 guest 都只缓存。对 Stopped VM 执行 `vm console` 使用非交互 replay：drain 指定 ring、补齐物理行，并保持 `foreground: None`，因此 shell 可继续执行下一条命令。

每 VM ring 上限是 16 KiB。它在 backend 注册的任务上下文中一次预分配；vCPU 热路径满后只执行 pop/push，不扩容。继续追加会从头淘汰最旧字节并累计丢失数，因此保留最新日志并限制内存。下次形成可输出的 boot 行或切到该 VM 时，mux 先输出 `[Axvisor VM n console dropped N buffered bytes]` 摘要，再回放保留内容。`select_foreground()` 在同一个 `output_lock` 临界区内 drain ring 后接入直写；并发 writer 必须等回放完成，不能插到回放中间。ring 保存原始客户机字节，`[VM n]` 只在 BootMultiplex 输出完整行时临时生成，不会回流到客户机输入。

### 6.4 物理行完成

`physical_line_open` 和 `owner` 描述宿主终端当前未以换行结束的输出。以下转换会在 owner 不兼容时先补一个 `\n`：BootMultiplex 从一个 VM 的未结束片段切到另一 VM 的完整行、切换 interactive foreground、detach/stop/delete 返回 shell。这个补行是宿主显示边界，不写入任何 VM ring。

## 7. 并发边界与当前限制

控制台的并发正确性依赖几个显式约束：宿主输入单 reader、双锁固定顺序、运行期指定一个设备 poll owner。下表逐条列出这些边界的当前保证与已知限制。

| 边界 | 当前保证 | 限制 |
| --- | --- | --- |
| 宿主 RX | shell loop 独占 `TaskConsoleInput`；runtime RX IRQ/worker 或 RawHal fallback 保持单 owner | capability 已被取得或 runtime 停止时，初始化/等待返回明确错误 |
| 宿主日志 | 唯一 `ConsoleLogSubscription` 按完整 record 投递；guest raw output 以 `(VMId, generation)` tag 进入同一 ordered queue；编辑行清除后重画，guest 前台期间有界缓存 | guest 提交遇到满队列时返回 `WouldBlock`，由 PL011 retained TX FIFO 重试且不计 host-log drop；释放容量后的 retry 唤醒只在 record 被消费时按 `retained_tx` 发布；只有 runtime 实际丢弃的记录才报告摘要，panic/emergency 不保证重画 |
| mux 锁 | 双锁路径固定 `output_lock` → `state`；卸载硬件后的 vCPU 任务通过 `std::sync::Mutex` 调用 mux | hard IRQ 不进入 mux；新增路径必须保持同一锁顺序 |
| VM notify | 输入入队后、以及任何 ordered record 被消费后按 `retained_tx`，都在锁外 notify，不把 mux 锁带进 manager/scheduler | notify 失败只告警，字节等后续 poll；唤醒只针对被阻塞且 generation 仍有效的 VM |
| 虚拟设备 poll | `RunSignals::poll_owner()` 指定一个在线 vCPU；其退出时 control owner 转交给其他在线 vCPU | 后台 poll 只有一个 owner；任意 vCPU 的 RBR/DR 消费也可触发有界续读，UART 接收读锁串行化 backend 读取 |
| 单 vCPU guest | `notify_vm()` 设置 Release 发布的 pending device-poll flag 并唤醒；指定 poll owner 用 Acquire/AcqRel 消费 | flag 只表达“需要 poll”，不计数；队列才保存字节 |
| SMP guest | 与单 vCPU guest 一样先发布 pending device-poll flag，再通过线程世代绑定的 capability 定向 kick 当前 poll owner | flag 只表达“需要 poll”，不计数；队列才保存字节 |
| 输出并发 | `output_lock` 覆盖 active admission、record 入队、`retained_tx` 记/清与 retry drain；ordered record queue 保持 guest 写入顺序，固定 64 KiB transport 保持直接 replay 的事务边界，只有 output worker 等待 UART | guest record queue 满时 `try_write()` 返回 0 且不丢弃已排队记录，由 PL011 重试，并由 pop 路径锁外 `notify_vm()` 唤醒；直接 host transport 事务满时整事务回滚并报告摘要；per-guest ring 淘汰最旧字节；这些路径不等待 UART；任务 mutex 竞争可以睡眠 |
| 网络输出 | 每端点独立 64 KiB 固定队列；vCPU 复制原始字节并通过 `IrqNotify` 唤醒对应网页输出任务 | 无连接时也保留最近 64 KiB，后来接入的会话会回放；慢客户端只影响自身通道并最终触发该端点队列丢弃摘要 |

统一的 `web` 功能提供控制台字节流的 WebSocket 网关，`web-ui` 在其上增加由 initramfs builtin
包提供的管理台静态资源；管理台通过 HTTP API 读取 VM registry。`web-ui` 只能在 `web` 之上启用，
API、WebSocket 和管理台共享同一监听器。

`network_console` 的通道表是运行期注册表而不是启动快照：VM 创建时为它登记一条客户机通道，
VM 删除时释放，通道号取最小空位，因此释放过的通道可以复用，客户机也可能出现在任意通道上。
表容量是 1 条管理通道加 8 条客户机通道，通道满时 VM 创建失败而不是静默降级。
`GET /api/consoles` 报告每条通道的 `route`、`name`（客户机 TOML 的 `base.name`，缺省时回落
到 `VM <id>`）与 `attached`；`attached` 表示该通道当前是否已被浏览器会话持有，因此客户端
能区分“通道被另一个页面占用”和“通道不可用”，而浏览器的 WebSocket 失败只会给出无法区分的
关闭码。

管理通道用 `/ws/axvisor`，客户机通道用 `/ws/vm-<真实 ID>`。这些 WebSocket 是无 TLS、无认证
的原始控制台字节流，每通道同时只接受一个会话，只能用在受信任的管理网络。网络 shell 不给
客户机提供 IP 栈；连接终止在 Axvisor 现有的 virtual-UART backend。命令执行主机不参与运行时
链路，页面的 HTML、CSS 和 JavaScript 均编译进 Axvisor，不依赖 GitHub、CDN 或开发板根文件
系统，也不存在需要命令主机持续运行的网页代理路径。

SMP 路径仍不能让任意 vCPU poll，那会破坏设备 poll 的 single-owner 假设。线程世代绑定的 vCPU0 kick capability 只解决定向 wait/wake；设备 poll 的所有权仍固定在 vCPU0。

## 8. 实体板卡网络资源

板载网页由 Axvisor 直接发布，因此它的可用性不仅取决于 `network_console`、WebSocket 队列和 HTTP task，还取决于宿主实体网卡的完整硬件资源。客户机不需要自己的网络协议栈即可使用网页控制台，但 passthrough 客户机必须避开 Axvisor 网卡使用的控制器、PHY、时钟、复位和电源依赖；否则网页可以先成功监听，再在客户机驱动初始化真实硬件后永久失联。

### 8.1 宿主所有权边界

实体板卡启用网络 Shell 时，构建配置需要同时提供平台总线、实体网卡驱动和 `web`。`AXVM_HTTP_BIND` 只决定 HTTP 监听地址，不会自动隔离客户机设备，也不会让 Axvisor 与客户机共享同一物理控制器。

| 配置或资源 | 所有者 | 维护含义 |
| --- | --- | --- |
| `ax-driver/rk3588-pcie` 与 `ax-driver/realtek-rtl8125` | Axvisor | 探测并驱动 Orange Pi 5 Plus 的 RTL8125 管理网卡 |
| `web` 与 `AXVM_HTTP_BIND` | Axvisor | 发布 `web-ui` 仪表盘（若启用）、`/api/consoles` 和各控制台 WebSocket |
| PCIe Host Bridge、PCIe PHY 和网卡依赖 | Axvisor | 客户机不得重新配置、复位或关闭这些实体资源 |
| 客户机虚拟 UART backend | 对应 VM，Axvisor 路由 | 只承载 Shell 字节，不要求客户机拥有实体网卡 |

`guest_type = "passthrough"` 且 `devices.passthrough = []` 会使用隐式根 selector。`setup_guest_fdt_from_vmm()` 会从这种客户机的设备树移除 PCIe Host Bridge，但独立的 PCIe PHY、USB 控制器和 USB/DP PHY 不属于 Bridge 子树，不会随 Bridge 自动删除。配置必须用 `devices.disabled` 明确表达宿主资源闭包，不能把“客户机设备树中没有 PCIe Bridge”等同于“客户机无法修改 PCIe 相关硬件”。

### 8.2 Orange Pi 资源隔离

Orange Pi 5 Plus 的 RTL8125 管理网络需要保留完整 PCIe PHY 集合。此外，Linux 启动和 systemd 的 USB gadget 流程会激活未用于机器人摄像头的 USB0 DWC3/OTG 控制器；其 USB3/DisplayPort Combo PHY 驱动会操作 PLL、lane mux、GRF、时钟和批量复位。当前验证配置把 USB0 控制器与 PHY 作为一个所有权单元留给宿主。

| 必须排除的客户机节点 | 作用 |
| --- | --- |
| `/phy@fee00000` | PCIe 2.0 Combo PHY，包含 RTL8125 所用 PCIe 路径之一 |
| `/phy@fee10000` | PCIe 2.0 Combo PHY，作为宿主 PCIe fabric 的一部分统一保留 |
| `/phy@fee20000` | PCIe 2.0 Combo PHY，包含 RTL8125 所用 PCIe 路径之一 |
| `/phy@fee80000` | PCIe 3.0 PHY，作为宿主 PCIe fabric 的一部分统一保留 |
| `/usbdrd3_0` | 未用于机器人摄像头的 USB0 DWC3/OTG 控制器 |
| `/phy@fed80000` | USB0 使用的 USB3/DisplayPort Combo PHY |

六个节点在 eMMC 和 SD Linux 配置中保持一致。机器人摄像头实际连接在 `/usbdrd3_1/usb@fc400000`，因此隔离 USB0 不影响摄像头、RKNPU、根存储或 Zephyr UART6。配置采用以下固定排除集合：

```toml
[devices]
passthrough = []
disabled = [
  { path = "/phy@fee00000" },
  { path = "/phy@fee10000" },
  { path = "/phy@fee20000" },
  { path = "/phy@fee80000" },
  { path = "/usbdrd3_0" },
  { path = "/phy@fed80000" },
]
```

`/usbdrd3_0` 与 `/phy@fed80000` 应同时排除。只移除控制器仍可能让独立 PHY 节点被驱动探测；只移除 PHY 会给 DWC3 留下不完整依赖。即使构建配置暂时注释掉网络 Shell，也保留这些 `disabled` 项，使以后启用网页时不改变客户机可访问的实体硬件集合。

### 8.3 失联判定

硬件所有权冲突与网页任务拥塞的处理方法不同。判断时应同时观察 HTTP、WebSocket、ICMP、物理串口和客户机执行状态，不能仅凭页面上的 `connecting` 状态修改网络线程或调度策略。

| 现象 | 首先检查 | 判定依据 |
| --- | --- | --- |
| 网页从未出现 | 三项 feature、`AXVM_HTTP_BIND`、DHCP 和 `Axvisor network ready` | HTTP 服务或宿主网络尚未就绪 |
| Linux 启动后 HTTP、WebSocket 和 ICMP 持续失联，但物理串口与 VM 继续运行 | Linux TOML 的六个 `disabled` 节点 | 优先判定实体网卡依赖被客户机重配，而不是 Shell 队列拥塞 |
| 只有一个 WebSocket 返回 `409` | 对应端点是否已有浏览器会话 | 每个端点同时只允许一个会话，宿主网络仍正常 |
| 高频日志下请求偶发超时后立即恢复 | 输出队列丢弃摘要、HTTP task 调度和请求超时 | 与永久链路失联分开处理，不扩大设备直通范围 |

受控 A/B 测试中，只保护 PCIe PHY 后，网页能够越过 Linux 早期初始化，但仍在 systemd 的 `Manage USB device functions` 附近永久失联；继续排除 `/usbdrd3_0` 与 `/phy@fed80000` 后，eMMC 完成 300 次、SD 完成 229 次连续 HTTP `200` 探测，三路 WebSocket 和完整机器人流程均通过。该证据确认的是设备组冲突；尚未把最终失联归因到单个 CRU、GRF、复位或 IRQ 位。

可直接运行的 eMMC/SD 配置、网络 Shell 注释开关和机器人验收步骤保存在 `tests/system/axvisor/board/orangepi-5-plus/robot/dual-linux-zephyr/README.md`。`clk_ignore_unused` 和 `pd_ignore_unused` 只能阻止 Linux 启动末尾清理未使用资源，不能阻止已绑定驱动主动复位设备或关闭时钟，不能替代上述 `disabled` 集合。

## 9. 故障定位

控制台问题通常表现为丢字符、无响应或输出交错，多数可以从 mux 的状态直接定位。下表把每种现象映射到应首先检查的状态，第三列给出对应的机制事实。

| 现象 | 首先检查 | 对应事实 |
| --- | --- | --- |
| shell 和客户机都偶发丢字符 | `TaskConsoleInput` 是否被第二次取得；runtime RX error/overrun 统计是否增长 | 当前契约是 capability single-owner；RX IRQ 只采样并由 owner worker 发布 |
| 输入空闲时 shell 占用 CPU | `wait_for_host_event()` 是否走 `wait_event()` / `wait_readable()` | shell 不应以 `yield_now()` 轮询 task-console |
| 宿主日志插入正在编辑的命令 | 是否取得唯一日志订阅；记录是否经 `route_host_log()`；drop 摘要是否增长 | shell 模式必须清行、输出完整记录并重画；guest 前台模式必须缓存而非直写 |
| `vm console` 报错 | VM ID 是否存在；Running VM 是否可附着；Stopped VM 是否仍有 console state | attach 不接受 Ready、Paused、Stopping；删除或从未建立 backend 的 VM 没有可回放 ring |
| 客户机不立即收到输入 | 输入队列是否满及 overflow warning；`notify_vm` warning；vCPU0 是否持续产生可处理的 VM-exit | 4096 字节尾部丢弃并按 drain 周期报告一次；kick 会定向唤醒或退出 vCPU0 |
| 网页终端没有回显，但客户机输出照常到达 | 该通道的 VM 是否在运行（`GET /api/vms` 的状态是否为 `running`）；该 VM 是否经过 `mark_running()` 登记：宿主 selector、`vm start`、HTTP start/resume/reset 都必须登记 | mux 只把输入交给 running 集合中的 VM；未登记时输入被丢弃，且输入链路会向该通道回一行说明丢弃原因；客户机输出不受 running 限制，所以现象是“看得到、打不进” |
| reset 后控制台永久无输入输出 | reset 前是否调用过 `mark_stopped()`；是否误以为 reset 会创建 backend | reset clone 同一 backend Arc，不会发布新 generation；已失效 generation 不会自动复活 |
| stop 后仍看到 guest output | 记录是 stop 前已进入 ordered record queue 的，还是 stop 后新的提交 | stop 清 active generation 并拒绝新的 input/output submission，但保留 identity，已排队记录仍可 replay；replacement/remove 才让旧 identity 失效，旧 backend 的新提交与 replay 都被拒绝 |
| guest 输出停止或丢字 | PL011 retained TX FIFO 是否积压、`FR.TXFE/BUSY` 电平、ordered record queue 是否持续返回 `WouldBlock`、`notify_vm` warning、host transport 是否报告 drop 摘要 | record queue 满时 `try_write()` 返回 0 并记 `retained_tx`，PL011 在下一次 poll 重试；容量被消费后 pop 路径锁外 `notify_vm()` 发布该 poll，被唤醒的是被阻塞 VM 而不是被消费记录的 owner；只有 runtime 实际丢弃的记录或 direct host transport 溢出才报告摘要 |
| 多 VM 启动日志看似停住 | 对应 VM 是否只写了未结束片段 | BootMultiplex 在多 VM 时等完整 `\n` 行；切换 owner 才做物理补行 |
| 切换前台后少了早期日志 | 该 VM ring 是否超过 16 KiB，是否出现 dropped 摘要，reconcile 是否 buffer 了未完成行 | ring 淘汰最旧字节并在回放前报告；stop 保留 output ring 与 identity，只有 backend replacement 或 remove 会删除该 VM 的 output state |
| detach 后 shell prompt 接在 guest prompt 后 | 检查 `buffer_all()` 是否返回补行、调用方是否写出其结果 | `physical_line_open` 为真时必须先写 `\n` |

## 10. 测试覆盖与验证命令

`kernels/axvisor/src/guest_console/mux/tests.rs` 的测试覆盖范围应按实际断言理解：

- `Ctrl+X h` detach，`[`/`]` 环绕切换，未知后缀与重复 `Ctrl+X` 的原序路由；
- 最小 running VM 默认附着、输入只到前台、前台从 running 集合消失后返回 shell；
- 输入队列只在每个 drain 周期报告一次 overflow；
- `mark_stopped` 只清 active generation 并保留 identity，已进入 ordered record queue 的输出仍可 replay；`remove` 与 backend replacement 让旧 identity 失效，stale writer 的提交和 replay 都不改变 output snapshot；
- BootMultiplex 多 VM 行前缀、默认附着和输入触发的抢占、命令 echo 后的前台结果；
- 第一次前台输入进入 Interactive、切换时回放后台 ring、detach 后全部缓存；
- foreground 或 background 未结束物理行在切换时正确补行。
- VM 2 网络输入不改变物理 VM 1 foreground，并拒绝 stopped 或 stale backend；
- 有连接的 VM 输出只进入对应网络通道，无连接时输出仍入该通道队列（容量淘汰最旧字节），供后来接入的会话回放；
- 运行期登记与释放客户机通道，客户机可以出现在任意槽位，并使用配置名称。

`kernels/axvisor/tests/axtest.rs` 另有一组只在该 kernel harness 中运行的用例：它们编译真实的
`guest_console/mux`，只把 host 侧 stub 成一个有界 ordered record queue，并让
`kernels/axvisor/tests/manager.rs` 的 `AxvmManager::notify_vm()` 记录收到的 VM ID。因此这些用例
覆盖的是 production 的 admission、`retained_tx` 记账、pop 发布与 generation 过滤，而不是测试
自己实现的生产行为。

- `ordered_queue_pop_notifies_the_blocked_vm_through_the_mux`：先用另一台 VM 的记录占满单槽
  ordered queue，让目标 VM 的提交收到 `WouldBlock`；此时断言 manager 收到 **0 次** `notify_vm()`，
  再弹出这条**属于另一台 VM** 的记录并调用 production 的 `replay_guest_output(tag, bytes)`，
  断言 manager 恰好收到被阻塞 VM 一次；随后重试提交必须成功并进入网络输出。它同时排除“按记录
  tag 唤醒”“唤醒所有 running VM”和“没有 pop 就提前消费通知”的实现。
- `host_log_pop_notifies_the_blocked_vm_through_the_mux`：把一条 untagged 宿主日志记录放进同一
  个单槽 ordered queue（host stub 现在同时保存 tagged guest 输出与 untagged 宿主日志），让目标
  VM 的提交收到 `WouldBlock`；先断言失败提交本身不产生唤醒，再 pop 出这条宿主记录并把它交给
  shell 使用的 `route_host_log()`，断言被阻塞 VM 恰好被通知一次，证明唤醒由宿主记录释放容量
  驱动，而不是 stub 自己伪造。
- `pop_notifies_only_blocked_backends_that_are_still_current`：被 stop 的 incarnation 与被
  replacement 替换的 generation 在一次 pop 之后不得出现在 manager 的 `notify_vm()` 记录里，
  而仍然存活的被阻塞 VM 必须出现。

这些用例观察的是真实 pop 入口到 `AxvmManager::notify_vm()` 的连接（manager 由 stub 记录），
证明 tagged/untagged 两条 pop 分支都会触发唤醒、且只唤醒当前 generation。它们不是端到端
验证：没有在 QEMU 中真正让 guest 进入 WFI 再走 PL011 retry 的完整中断路径，也没有覆盖真实
UART、SMP kick 与真实 manager/runtime 的 `notify_vm()` 组合。

`mux/output.rs` 另有 16 个内部测试，直接覆盖完整行选择、分片只加一次前缀、pending/total 容量上界、超大单次 write、16 KiB 淘汰与回放、Interactive 前台分片、reset/reconcile 后物理分隔符。`console_mux/transport.rs` 的 4 个测试验证 FIFO、队列满、超大事务和分块溢出时的整事务回滚。顶层 mux 测试还覆盖宿主完整日志隔离、guest 前台缓存与返回 shell 后回放；`RunSignals` 的测试验证持久 work 发布、指定 poll owner 与退出后转交，单 vCPU 和 SMP 共用相同语义。

现有测试仍没有直接断言 shell 命令解析。以上测试也不是完整的真实 UART、VM lifecycle 和终端端到端覆盖，不能把顶层 mux 测试泛化为所有边界都已验证。

目标环境中的建议命令如下：

```bash
cargo xtask ktest qemu -p axvisor --test axtest --arch aarch64
cargo xtask axvisor app qemu --app-root apps/suite/axvisor --group qemu --arch aarch64 --app aarch64/console --test-case atomic-output
cargo xtask axvisor app qemu --app-root apps/suite/axvisor --group qemu --arch aarch64 --app aarch64/console --test-case interleave
cargo xtask axvisor test qemu --arch x86_64 --test-case qemu/x86_64/vmx/functional/direct-acpi
```

第一条在受支持的 aarch64 target 上运行带 `axtest` 标记的 Axvisor 控制台测试。
两项控制台检查已迁到 `apps/suite/axvisor/qemu/aarch64/console`，由用户触发，未登记普通 CI。`atomic-output` 保留连续输出、控制台切换与原失败签名，`interleave` 保留任务输出和宿主日志交错检查；它们使用同一应用启动和必要准备，不声称主动强制进入原子上下文。具体步骤和限制见该场景 README。最后一条使用包含一台 x86 Linux
guest 的 `qemu/x86_64/vmx/functional/direct-acpi` 检查：guest 通过 `console=ttyS0` 输出成功标记，因此可观察 VM 启动、
虚拟串口 TX 和宿主控制台输出组合路径；它不验证输入快捷键、foreground 切换或 4096 字节
队列边界。AMD/SVM 宿主上的对应 case 是 `qemu/x86_64/svm/functional/direct-acpi`。VMX/SVM 用例依赖 KVM 和相应的
CPU 能力。
