# ax-sync：可按需绑定的同步接口

## 1. 选择需要的能力

组件声明它实际依赖的最低能力，最终程序选择符合目标环境的实现。是否适用要同时看等待期间能否睡眠、临界区会做什么，以及由谁负责恢复中断和抢占状态，不能按锁的“强弱”替换。

### 1.1 Feature 与绑定

默认不启用任何 feature。Cargo 合并 feature 只会增加可用 API，不改变已有布局、语义或绑定身份。每个被实际调用的接口在最终链接中实现一次；只启用但不调用的接口不要求额外符号。

| Feature | 类型或入口 | 必需接口 | 按需扩展 |
| --- | --- | --- | --- |
| `mutex` | `Mutex<T>` | `mutex::MutexOps` | `MutexOwnerOps`：任务所有权查询和遗忘 Guard 后的释放 |
| `spin` | `RawSpinLock<T>` | `spin::SpinOps` | `RawSpinOps`：裸获取；`SpinForceOps`：遗忘 Guard 后的释放 |
| `rwlock` | `RawSpinRwLock<T>` | `rwlock::RwLockOps` | `RawRwLockOps`：裸读写及移除遗忘的裸读者 |
| `context` | `PreemptGuard`、`IrqSaveGuard`、`PreemptIrqSaveGuard` | `context::ContextOps` | `HardIrqOps`、`IrqReturnOps`：内核专用 |
| `lockdep` | 跟踪控制和转储 | `lockdep::LockdepOps` | 无 |
| `lock-api` | 与已启用锁族相交的兼容入口 | 对应锁族 | 不隐式装配 Provider |
| `host-test` | `host::Mutex<T>`（同时启用 `mutex`） | 无 | 不导出全局 Provider，不模拟原生调度或 IRQ |

`context` 和 `spin` 或 `rwlock` 一同启用时才提供 IRQ-save 获取。原生诊断元数据独立于 `lockdep` 开关；这个开关只控制额外的诊断 API。

### 1.2 等待、临界区与释放

`Mutex<T>` 允许等待时睡眠，但不要求后端一定睡眠。它只保证非递归的独占同步，不隐含公平性、IRQ 安全或 PI。TGOSKits 原生 `ax-runtime` 使用可睡眠 PI 后端，在任务上下文中保留所有权、调度和诊断行为。普通 Mutex 包装不改变上下文，后端独立保存和恢复自己的状态。

自旋和读写锁获取、持有和释放均不得睡眠，普通路径禁止抢占但不屏蔽本地 IRQ。会被中断处理器重入的锁需用 IRQ-save：先保存并屏蔽本地 IRQ，底层释放后恢复先前状态，再恢复抢占。失败的 `try_*` 不等待，也不留下上下文状态。裸获取不改变上下文，只能在调用方已满足排斥和进度条件时使用。不能用独占锁冒充可并发的共享读。

所有成功获取具有 Acquire 语义，释放具有 Release 语义。Guard 不能移到其他线程或 CPU 释放；在同一 CPU 的嵌套上下文按后进先出释放。选择 Provider 时还须检查锁序、重入、分配器、阻塞回调、抢占模型、持有者进度，以及最大关中断时间。

## 2. 绑定和初始化

`*Request` 借用本次获取所需的 `*Storage`、诊断身份和调用位置。独立的 `*State` 拥有这一次获取的真实状态；`unlock` 消费它，不重建、复制或使用其他获取的状态。

### 2.1 从第三方实现接入

通过锁族的 `#[impl_extern_trait] unsafe impl` 直接实现最低能力，或使用 `bind_mutex!(unsafe Type)`、`bind_spin_lock!(unsafe Type)`、`bind_rwlock!(unsafe Type)` 接入 `lock_api` 0.5。宏要求 Raw 类型满足 `Send + Sync + 'static`，并在编译期检查对象及每次获取的 Guard 容量、对齐和类型。每次获取最多内联两个 `usize` 的 Guard 载荷，额外上下文状态单独存放。各锁族独立限定容量，超限实现应由 OS 提供小型句柄。

`mutex` 不要求目标支持 64 位原子操作。互斥锁为后端预留 8 字节对齐的内联空间，32 位目标为 48 字节，64 位目标为 72 字节。原生绑定由 `ax-runtime` 检查容量和对齐，`ax-task` 定义并析构整个 PI 对象。普通调用方无需选择原子兼容包。

第三方类型的 `INIT` 不一定是全零。动态构造用 `new_initialized(value)`；`const new` 构造的静态对象需要在共享前独占调用 `init_backend`，原生 const-ready 后端不需要这一步。未预热时 `try_*` 返回 `None`、`is_locked` 返回 `false`、阻塞获取明确报错。用户不必手动初始化业务库内部构造的动态锁。

例如，目标系统保证分配和回调不阻塞、临界区无重入、持有者能前进，且最坏关中断时间可接受时，可以为 `MutexOps` 绑定自行保存和恢复 IRQ 状态的实现。若分配可能睡眠，或单核高优先级等待者自旋会饿死持有者，则不能为那段临界区选择这种锁。

### 2.2 共享绑定和反向适配

应用可以通过业务库重导出的接口完成一次绑定，例如通过 `rsext4::sync` 绑定 Mutex，另一个库仅补装实际需要的 SpinOps。若 Provider 在单独的依赖 crate 中，最终程序用 `use provider_crate as _;` 将其纳入链接。不要重复绑定同一个接口；也不要为了绑定被重导出的接口直接依赖传递包。

`lock_api::SleepingMutexAdapter<C>` 则是反方向：让原生可睡眠 PI 锁接入第三方泛型 API。运行时通过 `SleepingMutexClass` 为 `MutexClass::SITE` 对应的逻辑锁类提供明确安全证明；每个可嵌套的角色用独立位置。不得再把适配器绑定回同一 MutexOps，否则会递归调用自身。

原生接口、0.5 接入和反向适配的代码分别见 `MutexOps`、`bind_mutex`、`SleepingMutexClass` 的 rustdoc。仓库的 `tools/ci/ax-sync-contract` 及 `components/fs/rsext4/fixtures` 保留独立装配示例，覆盖业务库重导出和单一 Provider。

## 3. 版本边界

本次接口变更自 `ax-sync 0.8` 生效。旧 `sleep` 改为 `mutex`，原先隐式可用的自旋和上下文能力必须显式声明。原 `ax-lock-api` 睡眠适配迁入 `ax_sync::lock_api`，使用新的 `SleepingMutexClass` 证明及关联 Guard。

### 3.1 库和应用升级

库只声明自己实际调用的 feature，按需重导出整族最低接口和确实需要的扩展。最终应用在一处装配 Provider。按库自身的等待和锁内条件检查新的动态初始化路径，不要借 Cargo feature 合并隐藏缺失的能力。

### 3.2 兼容层隔离

0.4 和 0.5 的 `lock_api` 类型不兼容。0.5 使用按值传递的实际关联 Guard，不能把较旧版本的 Guard 标记当成真实获取状态。Starry 的[探针锁适配](../../../kernels/starry/src/compat/probe_locks.rs)仍依赖 0.4，单独维护在内核的兼容模块中。
