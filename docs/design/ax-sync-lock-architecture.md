# TGOSKits 锁实现、桥接与 OS facade 分层

## 1. 问题与目标

本设计是高风险、跨 crate 的同步架构重构。锁算法、执行上下文、调度等待、PI donation
和 lockdep 如果同时散落在 `ax-sync`、`ax-task` 与 runtime provider 中，会出现两类根本
问题：同一个状态有多个事实源，或者调度器通过外部锁 crate 间接调用自己拥有的能力。
这两种结构都会放大丢唤醒、错误 handoff、锁顺序和 feature 组合问题。

目标调用方分为两类：

- 驱动、文件系统、网络、内存和其他 OS 无关组件需要稳定的 `ax-sync` API；
- ArceOS、Starry、`ax-std` 和 Axvisor 需要使用所属 OS 的原生锁 facade。

成功标准是：

1. TGOSKits 原生生产锁算法、执行上下文事务、PI 状态机和 lockdep 只有 `ax-task::sync` 一个实现所有者；
2. `ax-sync` 不依赖 `ax-task`、`ax-irq`、`ax-runtime` 或其他 OS 组件；
3. OS 无关组件仍可使用固定布局、稳定 API 的 `ax-sync` 锁；
4. `ax-runtime` 是 ArceOS 唯一的 `ax-sync` 生产 provider，同时重导 `ax-task` 原生锁；
5. 本分支已有的 Linux-RT 风格 PI waiter、generation、donation、park/wake 和 handoff
   语义不因分层迁移而退化；
6. Starry 用户态 ABI、syscall 行为、pthread C 布局和 spin rwlock 公平性不变。

## 2. 依赖方向

终态依赖图如下：

```text
portable components / drivers / fs / net
                     |
                     v
                  ax-sync
                     ^
                     | trait-ffi (Rust ABI)
                     |
ax-task <-------- ax-runtime --------> ArceOS / Starry facade
   ^                 |
   | native API      +-------------> ax-std / axlibc
   +------ ax-log / ax-graphics / ax-input

Axvisor ordinary state ----------> std::sync
Axvisor special contexts --------> ax_std::os::arceos::sync
```

硬约束如下：

- `ax-task` 不依赖 `ax-sync`。锁的 native API、算法和 task-owned 状态都在
  `ax-task::sync`。
- `ax-sync` 只依赖基础 crate；所有 OS 能力通过按能力绑定的 provider 请求。
- `ax-runtime` 同时依赖 `ax-task` 与 `ax-sync`：它从 `ax-task::sync::api` 重导原生锁，
  并用 `ax-task::sync::bridge` 实现 `ax-sync` provider。
- Starry 内核的常规业务代码从 `crate::sync` 导入锁。`crate::sync` 只聚合
  `ax-runtime::sync` 与少量语义明确的 wrapper。文件系统拥有的 `FsContext` 使用
  `ax-fs-ng::Mutex`，与 OS 原生 `crate::sync::Mutex` 用模块路径区分来源。
- ArceOS API、POSIX API、`ax-std` 和 `axlibc` 使用 `ax-runtime::sync`。
- Axvisor 普通任务状态使用真实 `std::sync`；IRQ、guest-entry 和 no-preempt 路径使用
  `ax_std::os::arceos::sync`。
- `ax-log`、`ax-graphics`、`ax-input` 属于 ArceOS 内部基础模块，可直接使用
  `ax-task::sync` native API。
- 为解除真实依赖环，`ax-irq`、`ax-mm` 等比 `ax-task` 更低的模块可使用
  `ax-sync`。新增例外必须以 `cargo metadata` 证明依赖环，并在设计材料中记录理由与
  复核范围。
- 不允许 `ax-kspin`、`ax-kernel-guard`、`ax-lockdep` 或第一方 crates.io `spin`
  重新进入依赖图。

## 3. `ax-task::sync` 的实现所有权

`ax-task::sync` 按职责分层：

- `api`：稳定的 native 锁与 guard 出口；
- `context`：preempt、IRQ 与组合 guard 的进入、嵌套和逆序恢复；
- `spin`：native `RawSpinLock`、`RawSpinRwLock` 与 raw/preempt/IRQ-save 获取；
- `rt_spin` / `rt_rwlock`：可睡眠竞争并约束持锁任务迁移的 `RtSpinLock`、`RtSpinRwLock`；
- `mutex`：本分支的 urgency-ordered PI mutex；
- `lockdep`：lock class、依赖图、task held-lock stack、trace 与诊断；
- `bridge`：只供 `ax-runtime` 调用的非泛型 external-layout 事务。

原生锁和经 `ax-sync` 绑定的锁调用同一组内部算法。两种互斥锁都使用 `ax-task` 定义的
`MutexStorage`，其中的 `PiMutexCore` 和等待序号始终一起借用。自旋锁和读写锁仍借用各自的原子锁字。
禁止 bridge 复制 owner、waiter、grant、donation 或 wake 状态。

`ax-task` 不直接访问 `ax-irq`。IRQ、preempt、current-thread、scheduler entry、硬中断状态
以及 lockdep 紧急诊断输出继续通过 `TaskRuntime` 能力边界取得。这样 native 锁属于调度层，
但具体 OS/架构实现仍由 runtime 提供，Cargo 依赖方向不反转。

context capability 必须区分两种 IRQ 所有权：raw local-IRQ save/restore 只传递架构中断
状态，不进入 scheduler owner scope；scheduler IRQ guard 同时拥有 CPU pin、publication 和
最终退出安全点。IRQ-return preempt guard 必须搭配前者，否则后者会把 preempt entry 判定
为已有强 owner 并返回 `NONE`，从而丢掉 IRQ-return 调度点。两者不得共享 token 类型或
互相兜底。

## 4. `ax-sync` 薄桥接层

`ax-sync` 只拥有 OS 无关 wrapper 所必需的表示与 Rust API：

- 泛型数据 `T`；
- 各锁族的内联存储与锁类元数据；
- `Deref`/`DerefMut`、RAII guard 和 guard 的 `Drop`；
- provider 返回的固定布局 `ContextState`；其中 preempt token 与 raw local-IRQ state
  分占两个机器字，不能合并、复用或互相充当无效值；
- 与 pinned toolchain 一起演进的 Rust ABI，不承诺跨编译器二进制兼容。

它不拥有：

- spin、rwlock 或 PI mutex 算法；
- task identity、task registry、runqueue 或调度策略；
- waiter 节点、donation graph、effective priority 或 `blocked_on`；
- IRQ/preempt 的硬件实现；
- 生产 lockdep 图或 task held-lock stack；
- fallback、超时重试或另一套生产 provider。

这里不承诺兼容旧 `ax-sync` 接口。若旧接口要求 wrapper 执行算法、保存中间事务或复制
task-owned 状态，直接调整接口并迁移调用方；不得为兼容保留第二套实现、转发算法或双重
事实源。

### 4.1 组件声明最低能力，最终程序绑定实现

`components/sync/ax-sync` 默认不启用任何锁族。库按实际调用显式启用并重导出所需接口；
不得在库内替最终程序绑定实现。相同接口在一次最终链接中只绑定一次。若实现来自
独立的包，最终程序用 `use provider_crate as _;` 让它参与链接。没有弱默认实现。

```mermaid
flowchart TD
  A[rsext4] --> M[mutex]
  B[axfs-ng-vfs] --> M
  B --> S[spin]
  D[显式 IRQ 保护的驱动] --> S
  D --> C[context]
  E[并发读写组件] --> R[rwlock]
  M --> MO[MutexOps]
  S --> SO[SpinOps]
  R --> RO[RwLockOps]
  C --> CO[ContextOps]
  MO --> T[trait-ffi 每族绑定一次]
  SO --> T
  RO --> T
  CO --> OS[系统上下文实现]
  T --> N[原生 Provider]
  T --> L[lock_api 0.5 适配的锁 Provider]
```

| feature | 类型或入口 | 使用时需要 | 可选扩展 | 场景 |
| --- | --- | --- | --- | --- |
| `mutex` | `Mutex` | `MutexOps` | owner 查询、强制释放 | 非递归独占，允许等待者睡眠 |
| `spin` | `RawSpinLock` | `SpinOps` | `RawSpinOps`、强制释放、`context` | 禁止睡眠的短临界区 |
| `rwlock` | `RawSpinRwLock` | `RwLockOps` | `RawRwLockOps`、读计数调整、`context` | 不可睡眠的共享读与独占写 |
| `context` | 上下文守卫、配合锁族的 irqsave | `ContextOps` | 内核 hardirq 和 IRQ return hooks | 恢复进入前的本地状态 |
| `lockdep` | 诊断控制 | `LockdepOps` | — | 跟踪和转储 |
| `lock-api` | 已启用锁族的绑定宏和对应 trait | 所绑定锁族的接口 | 原生睡眠锁输出 | 接入 0.5 后端，不自动选择算法 |
| `host-test` | 测试组合标记 | 无额外接口 | — | 不装配全局实现 |

Cargo 合并 feature 只扩展可用 API，不改变锁布局、方法表、链接身份或已用方法的语义。
未调用的能力不要求实现。普通获取和守卫析构不经可选的上下文接口。`is_locked` 只报告
瞬时状态，不证明任务所有权。只有显式 raw 获取才能要求完全不改变上下文的扩展。

### 4.2 锁对象与每次获取的状态

互斥锁为后端预留一段不透明的内联空间。自旋锁和读写锁分别只预留独占锁字和读写状态字。
原生 `const new` 可直接使用。0.5 后端的动态对象用 `new_initialized`，静态对象在发布前
独占调用 `init_backend`，写入真实的 `INIT` 后才标记就绪。重复预热不得覆盖活对象；
未预热时 try 失败、查询返回 false、阻塞获取报告错误。销毁时只析构已初始化对象一次。

```mermaid
sequenceDiagram
  participant C as 组件
  participant A as ax-sync
  participant P as 已绑定后端
  C->>A: try_lock
  A->>P: 尝试一次
  alt 获取失败
    P-->>A: 回滚本次状态并返回 None
    A-->>C: None
  else 获取成功
    P-->>A: 返回本次状态
    A-->>C: RAII Guard
    C->>A: drop Guard
    A->>P: 用同一状态释放
    P-->>A: 恢复后端负责的上下文
  end
```

请求只在调用期间借用存储、锁类、原锁地址、subclass 和调用位置。解锁不能把请求地址
当作锁身份。每次获取的 Guard 载荷最多两个机器字，按机器字对齐，独立于上下文状态；
即使是零大小值也必须原样消费。类型过大或对齐过高时由接入方提供小句柄，不隐式分配。
成功获取具有 Acquire 语义，释放具有 Release 语义。只有绑定的后端能按原类型取回载荷。

原生后端负责 lockdep、等待、捐赠、唤醒及失败回滚。普通 Mutex 不重复进入上下文；
兼容自旋后端须自己确保普通获取禁止抢占。显式 irqsave 在调用后端前保存并禁用本地 IRQ，
失败或展开时回滚，成功时先释放后端再恢复外层状态。后端若也保存状态，按严格逆序各恢复一次。
原生组合上下文的 preempt token 与本地 IRQ 状态独立，不得相互充当无效值。

## 5. 公共锁语义

### 5.1 Raw 锁与执行上下文

`RawSpinLock` 与 `RawSpinRwLock` 的竞争和持有均不可睡眠。锁对象不固化获取上下文，调用方法表达本次约束：

| 获取方法 | 进入动作 | 退出动作 | 典型场景 |
| --- | --- | --- | --- |
| `lock()` / `try_lock()` | 禁止 preempt | 恢复 preempt token | 不会被本地 IRQ 重入的短临界区 |
| `lock_irqsave()` / `try_lock_irqsave()` | 禁止 preempt，再保存并关闭 IRQ | 恢复 IRQ，再恢复 preempt | IRQ 与任务共享状态 |
| `unsafe lock_raw()` / `try_lock_raw()` | 不改变 context | 不改变 context | 外层已建立排他性 |

`RawSpinRwLock<T>` 提供相同三种策略并保留非公平算法，不引入 writer preference。raw 获取
保持 `unsafe`，调用方必须证明 UP 与 SMP 下都不会发生同 CPU 重入或违反共享/独占规则。

所有 context guard 和锁 guard 都是 `!Send`。原生组合上下文的顺序为：

```text
acquire: disable_preempt -> irq_save_and_disable
release: irq_restore -> enable_preempt
```

try 失败、lockdep 诊断 panic 或部分获取 unwind 时，pending RAII 状态必须释放已取得的
锁状态，并按相反顺序恢复 context。

嵌套的 IRQ-save 守卫必须按获取顺序的逆序释放。每个守卫保存自己进入前的状态，
不维护全局嵌套栈；若显式先丢弃外层守卫，可能在内层临界区仍活跃时提前开启中断。
`!Send` 只能阻止跨线程转移，不能证明同一线程内的释放顺序。

### 5.2 PI mutex

`ax_task::sync::Mutex<T>` 与绑定了 TGOSKits 原生实现的 `ax_sync::Mutex<T>` 表示无 poison 的可睡眠 PI mutex；它们不会因 feature
退化为 spin lock。当前 PI 语义必须完整迁入 `ax-task::sync::mutex`：

1. lock-local state 包含 owner word、waiter bit、generation 和固定大小的 opaque waiter
   storage；
2. task-local state 包含 waiter node、`blocked_on`、donor tree、effective priority、grant
   与 park handshake；
3. waiter 注册在同一事务内提交 owner snapshot、ordered waiter tree 和 donation edge；
4. ownerless handoff、deboost、选择、wake 和 claim 由 task/scheduler owner 协调；
5. cancel 与 timeout 必须通过 generation 验证，不能把旧 wake 当成新一代 waiter；
6. `try_lock` 不调用 `might_sleep`，不初始化 waiter storage，不分配，也不进入 scheduler；
7. release、claim、cancel、waiter 注册和 drop 不分配；
8. drop 只在 waiter tree 为空且没有可达 lock reference 时销毁 external storage。

使用 `ax_sync::Mutex` 时，锁本身拥有存储的生命周期，`ax-task` 拥有 PI 表示和算法。
`ax-sync` 保留 8 字节对齐的空间，32 位目标为 48 字节，64 位目标为 72 字节。
`ax-runtime` 在编译期检查整个 `ax_task::runtime::sync::MutexStorage` 的大小和对齐，
每次操作都按同一类型借用这段空间。元数据继续使用 `core` 的指针和 32 位原子类型。
需要宽原子兼容实现的目标只在实际持有 PI 状态的 `ax-task` 选择实现。

全零是这个后端的有效初态。持有者、代次和等待序号均为零，等待树尚未初始化。
更改字段或原子实现时必须重新核实这一点，容量检查无法证明初值有效。
静态锁在发布前就满足初态，无需首次加锁时分配或等待初始化。原有的等待树仍在竞争时
按需构造，由就绪标记的 Release 写入和 Acquire 读取发布。最后一次独占析构通过
`PiMutexCore::drop` 回收已初始化的等待树。宿主测试绑定只使用一个独立的机器字作为线程标识，
分配耗尽时拒绝复用。以上绑定都不能与需要显式预热的后端混用。

POSIX pthread 因 C ABI 无法保存 Rust guard，只能经专用 wrapper 泄漏 guard，并调用隐藏
的 `unsafe force_unlock`；该路径仍须验证当前 task 是 owner。

### 5.3 RT 锁与标准名称

`RtSpinLock` 与 `RtSpinRwLock` 由 native 任务同步实现，竞争可以睡眠，成功获取后保持迁移约束，硬件 IRQ 和任务抢占仍可发生。它们只提供普通获取接口；旧 `lock_irqsave` 拼写没有 IRQ 语义，已经删除。硬中断和调度器使用 raw 原语。

原生公共名称按阻塞类别区分，facade 只重导标准名称；同名锁的 poison、PI 和运行时来源由模块说明。

| 名称 | 阻塞类别 | 内部所有者 |
| --- | --- | --- |
| `Mutex` | 可睡眠互斥 | native PI 算法或所属 `std` 实现 |
| `RwSemaphore` | 可睡眠读写 | native 任务同步 |
| `RtSpinLock` / `RtSpinRwLock` | 竞争可睡眠，持锁约束迁移 | native RT 锁 |
| `RawSpinLock` / `RawSpinRwLock` | 获取与持有不可睡眠 | native raw 算法与 portable provider |
| `LocalLock` | 当前 CPU 本地状态保护 | native 本地同步 |

`IrqMutex`、`IrqSafeMutex`、`NoPreemptMutex`、`SleepMutex`、`PiMutex` 和纯同义领域锁别名不再导出。`MutexBackend` 和 `RwSemaphoreBackend` 是实现细节。跨层固定布局仍由 `MutexStorage` 承载。

### 5.4 原生守卫与第三方接入

项目代码按调用上下文选择上表的类型。普通内核代码使用 `ax-task::sync`，需要跨内核运行的组件可使用 `ax-sync` 接口。守卫与加锁任务绑定。只有 pthread 这类分离加锁和解锁的接口才移交守卫的释放责任，解锁前检查所有权。

| 原有调用 | 迁移入口 |
| --- | --- |
| `RwSemaphore::const_new(RwSemaphoreBackend::new(), data)` | `RwSemaphore::new(data)`，初始化位置决定锁类 |
| `InterruptibleMutexExt`、`TimedMutexExt`、`LockdepMutexExt` | 删除扩展 trait 导入，直接调用 `lock_interruptible`、`lock_until`、`lock_nested` 等固有方法 |
| `unsafe { lock.raw() }.is_owned_by_current()` | `lock.is_owned_by_current()`，查询不改变所有权 |
| `ax-sync/sleep` | `ax-sync/mutex`；原来隐式获得的自旋和读写锁分别声明 `spin`、`rwlock` |
| `ax-lock-api` | `ax_sync::lock_api`，显式开启 `mutex` 和 `lock-api` |
| 原全量运行时接口 | 按族实现 `trait-ffi` 接口，或在最终程序使用 `bind_mutex!`、`bind_spin_lock!`、`bind_rwlock!` |

第三方库要求 `lock_api::RawMutex`，且所有调用都允许睡眠时，由原生运行时为锁类显式 `unsafe impl SleepingMutexClass`，再传入 `ax_sync::lock_api` 的 `SleepingMutexAdapter<C>`。它把获取、等待、优先级继承和释放交给 `ax_sync::Mutex<()>`。库使用 `RawMutex::INIT` 创建实例，无法从该常量获得各角色的初始化位置。因此每个角色在独立位置实现 `MutexClass::SITE = Location::caller()`。同一角色的实例共享锁类。若两个角色需要嵌套，库必须能分别传入类型或提供显式构造入口。

输出适配器消费实际获取状态，不得绑定回自身。`lock_api` 0.5 与 0.4 的 trait 不可互换；仅 Starry 的 kprobe 0.6 和 kbpf-basic 0.6 私有适配继续使用 0.4。陷阱回调不能睡眠。Starry 在私有模块 `compat::probe_locks` 分别为 kprobe 和 eBPF 提供 `KprobeLock`、`BpfMapLock`。它们只共用原生 `RawSpinLockIrqSaveBackend` 的获取和释放协议。单核也保留互斥状态，只有获取成功才能存入本次 IRQ 和抢占状态。外层守卫仍存活时，失败的尝试必须恢复进入这次尝试时的状态。新库需要其他语义时，在集成层单独适配并登记到根清单的 `workspace.metadata.axbuild.sync-lint`。

### 5.5 文件系统和音频

`rsext4` 的 `SharedInodes.entries` 在复制或扩容时可能分配内存，写者使用允许等待者睡眠的互斥锁。`InodeCacheReader::try_get` 只尝试一次，遇到竞争、事务暂停、退役或缺失立即返回 `None`。慢路径由调用方串行查找。设备读写和修改回调在守卫释放后执行。独立宿主工具可启用 `std`，裸机只需通过 `rsext4::sync` 绑定 `MutexOps`。若分配不阻塞、不会重入、持有者可前进且最坏 IRQ 延迟可接受，可选择保存 IRQ 的实现；分配可能睡眠或单核高优先级自旋会饿死持有者时，不可这样选。通用 Mutex 不保证 PI、公平性或 IRQ 安全。

音频驱动通过 `rdif_audio::locking::AudioLocks` 选择平台提供的 `TaskMutex`。调度器就绪后，`ax-driver` 使用 `PlatformAudioLocks` 为控制和数据任务提供睡眠锁。IRQ 回调仅确认硬件事件和发布通知。关闭时先停止事件来源，再在任务上下文释放队列与 DMA 资源。

## 6. Lockdep 所有权

生产 lockdep 完全属于 `ax-task::sync::lockdep`：lock class、依赖图、task held-lock stack、
获取模式、trace 和诊断只有一个事实源。`ax-sync` 只保存 external wrapper 的固定 class
metadata，provider 将其借用为 ax-task 的 external lock class view。

spin、rwlock 和 PI mutex 共享同一张图：

- raw 获取标记 `sleep_forbidden=true`，mutex 与 RT 锁的可睡眠竞争按实际上下文记录；
- 可能等待的请求在同一次图锁保护下检查并记录依赖，获取成功后才登记持有者。中断或超时保留曾经可能发生的等待关系，不留下持锁记录。
- release 校验 task held-lock 栈顶与实例地址；
- read、write、exclusive 和 subclass 是明确的 typed mode；
- raw read 跨 task 的特殊路径只能由专用 wrapper 使用。

### 6.1 读写锁的等待关系

对应 Linux v7.1 的 `kernel/locking/rwsem.c` 和 `kernel/locking/rwbase_rt.c`，`Admission` 只在读者登记期间持有 PI 互斥锁，`RwSemaphoreReadGuard` 从登记成功到析构始终是共享持有者。写者先阻止新读者，再等待已有读者退出。最后一名读者在内部锁外唤醒写者。读者没有唯一的 PI 接收者。

`HeldLockKind::blockers` 按 Linux `Documentation/locking/lockdep-design.rst` 的强路径规则选择可能阻塞请求的持有者。原始读锁允许递归，读请求只会等待写者。信号量读者可能被排队的写者挡住，因此不能假定递归读取安全。每个类分别保存独占和共享两种节点，启用 lockdep 时可达性位图从 128 KiB 增至 512 KiB，锁类上限仍为 1024。

### 6.2 非阻塞尝试

`try_lock`、`try_read` 和 `try_write` 失败时不登记持有者或等待边。成功时只登记持有者，后续阻塞获取仍可从该持有者产生依赖。这样既能允许反向尝试，又能捕获成功尝试之后发生的真实等待环。关闭 lockdep 时不分配依赖图，锁算法和上下文约束保持不变。

## 7. Host test 与 provider 选择

`ax-sync` 在 host 与裸机目标上都只调用 external provider；crate 内不编译 std backend、
TLS context、独立 waiter/condvar 或测试 lockdep 图。`host-test` 只标记测试组合，不改变
wrapper 代码路径，也不选择算法。锁算法的 host test 由测试 runtime 链接真实
provider，经过 `ax-runtime -> ax-task::sync` 验证同一算法。设备组件的宿主测试可以仅在正式
`SpinOps` / `MutexOps` 接口提供测试环境，以验证真实设备行为和 wrapper 契约；这种环境
不证明 native PI、硬件 IRQ 恢复或真实调度，不能作为这些门禁的替代。

`ax-task` host test 使用测试 `TaskRuntime` provider 和真实 `TaskSystem/ThreadCore` 当前任务
验证 native 算法；不得另建 TLS held-lock stack、host mutex engine，也不得通过依赖 feature
反向选择 `ax-sync` 内部实现。最终 runtime 决定生产或 host 组合，底层 crate 不能自行猜测
provider。未链接 provider 的独立 wrapper 测试只验证布局、RAII 类型和编译契约。测试辅助 provider
不得进入生产依赖或成为第二套生产算法。

## 8. 子系统规则与机器约束

- OS 无关组件使用 `ax-sync`；允许阻塞的状态声明 `mutex`，由原生运行时提供 PI，IRQ/短临界区使用明确的
  spin 获取策略。
- Starry 常规路径使用 `crate::sync`。第三方探针的私有适配见第 5.4 节。
  DRM 的宿主测试使用 `ax-sync` 的宿主提供方。业务代码不能穿透 `ax-task::sync::bridge`。
- `ax-std`、ArceOS API 和 POSIX API 只使用 `ax-runtime::sync`。
- Axvisor 普通路径使用 `std::sync`，特殊路径使用 `ax_std::os::arceos::sync`。
- OS facade 不能导出 `bridge`；external-layout API 保持 `#[doc(hidden)]`。
- 新增依赖、源码导入、provider 实现或 host 配置时，必须按本节约束进行架构评审，
  通过 `cargo metadata`、分层契约测试和三 OS 构建/运行矩阵证明实际组合；不恢复已下线的
  专用全仓扫描器。
- [`sync-lint`](../docs/build/sync_lint.md) 检查原子发布与观察顺序，也核对第三方锁依赖、适配文件和类型。
  它不展开任意宏或跨文件推导类型，审查时仍需沿调用链核实上下文与锁序。

不能用 allowlist 掩盖未完成的普通迁移。依赖环例外必须是路径级、原因明确、可由依赖图
复核的最小集合。

## 9. Linux PREEMPT_RT 对照

参考源码为本地 Linux `v7.1`，commit
`8cd9520d35a6c38db6567e97dd93b1f11f185dc6`：

- `include/linux/rtmutex.h` 的 `rt_mutex_base` 保存 lock-local owner/waiters，而 task PI
  状态不放进通用 wrapper；
- `kernel/locking/rtmutex.c` 由 `lock->wait_lock` 保护 lock waiter tree，由
  `task->pi_lock` 保护 `pi_waiters`/`pi_blocked_on`，chain walk 和 priority 更新属于 task；
- unlock 在 wake 前完成 top waiter、deboost 与 handoff 协调，避免双事实源和
  deboost-after-wake；
- `include/linux/spinlock.h` 的普通/raw/irqsave 获取族说明 context 策略属于获取动作；
- `kernel/locking/lockdep.c` 的 class/held-lock graph 说明不同锁算法必须共享诊断状态。

本设计借鉴的是所有权与事务顺序，不复制 Linux 对象布局。TGOSKits 的 generation-bearing
task identity、runtime capability 和固定 external ABI 仍由本项目边界表达。

## 10. 方案比较

1. **保持 `ax-sync` 为算法所有者。** 会让调度器通过外部 crate 使用自己的 PI/task
   能力，并使 lockdep/task state 跨层，拒绝。
2. **让 `ax-sync` 依赖 `ax-task`。** 会破坏 OS 无关边界并形成依赖环，拒绝。
3. **采用 #1962 的普通 WaitQueue mutex。** 分层正确，但会丢失本分支 urgency ordering、
   generation waiter、donation chain 和 ownerless handoff，拒绝该具体实现。
4. **采用 #1962 分层并迁移本分支 PI 实现。** 依赖方向正确，同时保留 Linux-RT 风格
   语义，选用。
5. **所有状态统一为 sleep mutex。** IRQ、调度器和早期启动路径不能睡眠，不成立。
6. **保留第二套 host/provider crate。** 增加重复注册和 feature 漂移风险，拒绝。

## 11. 迁移与验证

以下是原生实现的分层基线。对 [#3589](https://github.com/rcore-os/tgoskits/issues/3589) 的接入，还须分别验证无绑定缺失符号、重复绑定失败、两种后端最终链接，以及内存盘挂载与 inode 读取。仅 `cargo check` 或宿主模拟 token 不能证明裸机链接或真实 IRQ 恢复。

原生迁移按可审计层次进行：

1. 建立 `ax-task::sync::{api,bridge}` 命名空间，runtime 只经 bridge 使用 task 能力；
2. 迁移 context 与 native spin/rwlock；按单一实现需要同步破坏性调整 external
   `ax-sync` API；
3. 迁移 lockdep 图和 task held-lock state，建立 external class view；
4. 将当前 PI physical/task transaction 移入 ax-task，并建立 external PI layout view；
5. 把 `ax-sync` 改为 wrapper/provider ABI，删除 `ax-task -> ax-sync`；
6. 收紧 lint 与 Cargo feature，迁移 OS consumers，并证明旧算法和兼容路径已删除。

每一步必须有在旧实现上失败、在新实现上通过的确定性测试。最终验证至少包括：

- ax-task native 与 ax-sync bridge 的 UP/SMP Acquire/Release、try/unwind 和 `!Send`；
- PI 单/多 waiter、priority ordering、donation chain、ownerless handoff、cancel/timeout、
  generation、防丢唤醒、非分配 fast/slow path 与 drop；
- lockdep 递归、反向锁序、subclass、sleep-in-atomic 和 panic rollback；
- `cargo fmt`、三 OS 目标 clippy、rustdoc 和 `sync-lint`；
- `components/runtime/ax-task/tests/` 的分层、活跃调度状态和有界 IRQ 契约测试；
- Starry 四架构 QEMU 与 Axvisor 四架构 build/smoke；
- 与 `dev` 相同命令的耗时对比，明显变慢视为实现缺陷，不能用 timeout 或轮询兜底。

## 12. 非目标

- 不改变 Starry syscall、用户 ABI、pthread C 布局或 errno；
- 不改变 spin rwlock 公平性；
- 不把 raw 获取变成安全 API；
- 不为 Axvisor 普通路径引入内核锁；
- 不使用 timeout、fallback、全局 task registry 或第二份 waiter 状态掩盖模型问题；
- 不修改 `[patch.crates-io]`；
- 不更改发布流程；不兼容的接口迁移同步调整依赖版本约束。
