# 地址空间切换与 TLB 回收事务化

## 1. 基线、问题与目标

本文对应 PR #1775 之上的通用性重构。实现和验证基线固定为：

- PR #1775 head：`23a075fe88b1bebac5fc345ef2a7fb4602b2c943`；
- parent branch：`codex/refactor-ax-task-from-1596`；
- 本地 Linux 对照树：`/home/zhourui/linux-src`，head
  `8cd9520d35a6c38db6567e97dd93b1f11f185dc6`（Linux v7.1）。

原问题不是某一条漏掉的 `flush_tlb`，而是一个跨层状态转换被拆成了多个可独立调用的动作：
调度器先选择任务，runtime 再切地址空间和寄存器上下文，OS 的页表后端又独立删除 PTE、
释放页框。开发者只要漏掉一步、交换两步，或者把物理 root 当成逻辑 mm 身份，就可能产生：

- 新任务使用旧任务页表，或 execution context 与地址空间不配对；
- 同一 mm 的线程切换错误撤销 active-mm lease；
- 不同 mm 恰好复用同一个 root 数值时错误跳过硬件安装；
- CPU 仍缓存旧 PTE 时释放、复用 frame 或 VA；
- 普通 Rust 调用者绕过 runtime 检查直接进入用户态。

本次目标是把这些顺序变成类型和对象所有权的一部分，而不是依赖调用点记忆。非目标包括：

- 不把 PID/TID 可见编号用作硬件切换身份；
- 不在每次 user/kernel trap 上切到独立内核页表；
- 不把 boot page table、Axvisor stage-2/EPT/NPT 纳入本次 stage-1 统一；
- 不把 page-table-generic 扩成跨 CPU shootdown 或 OS 资源回收层；
- v1 不采用 per-core replicated page table。

本文开头的基线与 §9 保留的三次 CI 历史交付门禁服务于“PR #1775 之上的通用性重构”这一历史提交范围。§3 与 §9 中
关于 AArch64 tagged lazy 与 ASID 0 卫生的段落记录的是叠加在该基线之上的用户态地址空间优化行为：它们
沿用本文已有的架构结论，但不改写 §1 的基线和 §9 该历史交付门禁的原始条款。

## 2. 架构裁决：行为对象加单向 prepared token

采用两类互补对象：

1. 行为对象拥有长期资源和身份：`TaskAddressSpace`、`AddressSpaceCpuState`、
   Starry `AddrSpace`、ax-mm `AddrSpace`；
2. move-only prepared token 表达一次性状态转换：`RuntimeSwitchPlan`、
   `PreparedAddressSpaceSwitch`、架构 `PreparedContextSwitch`、`PreparedUserEntry` 和
   `TlbGather`。

不采用“拿到 guard 后由上层任意执行，Drop 时再完成正常切换”的设计。`Drop` 只适合回滚尚未
commit 的本地准备；正常页表安装、远端 shootdown、可睡眠资源回收都具有外部可观察副作用，
不能靠隐式析构决定发生时机。所有正常转换必须由消费式 `commit/enter` 明确完成。

这一设计把可失败阶段和不可逆阶段分开：

```text
prepare（可失败、无发布）
  ├─ 校验 previous/next execution context
  ├─ 校验 CPU binding、FP 状态和 switch-tail
  ├─ 校验 previous/next 逻辑 mm 与 active-mm lease
  └─ 校验 membarrier identity

commit（不可失败、不得插入可失败逻辑）
  ├─ 发布 next 的 CPU footprint
  ├─ 安装 next root（按逻辑 mm 判断）
  ├─ 发布 CPU-local active handle
  ├─ 撤销 previous footprint / lease
  └─ 立即进入裸 context switch 汇编
```

任务退出遵循同一边界。`CurrentExitPermit` 在 OS 可见完成态发布前完成 switch-tail、owner work、
placement、PI 和 callback 校验，并关闭该线程新的 scheduler activity；发布完成态后的
`commit_prepared_current_exit()` 只消费 permit，不再重复进入可失败的 switch-tail 或 inbox drain。
架构 switch-tail 自身也在 `finish_context_switch_tail()` 前完成 migration/deadline 校验；该发布点
之后的状态不一致只能作为 fatal invariant，禁止返回一个看似可重试、实际已部分提交的错误。

调度器只构造并消费一个 `RuntimeSwitchPlan`，不再先调用独立的
`TaskRuntime::activate_address_space()`。这样 execution context 和 address-space handle 不会在
两个 runtime 调用之间失配。

## 3. 逻辑 mm、root 与 active-mm lease

`AddressSpaceCpuState` 是逻辑 mm 的硬件身份和 CPU footprint 账本。判断 same-mm 只允许比较
共享 tracker 的对象身份，不能比较线程 token、raw handle、PID/TID 或 root 数值。

| previous → next | 行为 |
| --- | --- |
| 同一 `AddressSpaceCpuState` | 保留既有 active token/lease，不重复换账本 |
| 不同 `AddressSpaceCpuState`、root 不同 | 发布 next footprint，安装 root，撤 previous footprint |
| 不同 `AddressSpaceCpuState`、root 数值相同 | 仍按 `DifferentAddressSpace` 安装，禁止把 root 相等当 same-mm |
| user → kernel thread | 通常保留 lazy active-mm lease；退休请求允许按下述安全顺序释放，不因普通 trap 切页表 |

CPU footprint 的发布顺序是安全性的组成部分：进入 mm 时先发布 CPU bit，再安装 root；离开 mm
时先安装 replacement/safe root，再清 CPU bit。前者保证并发 PTE 修改不会漏掉正要进入的 CPU，
后者保证 shootdown 不会忽略仍可能使用旧 root 的 CPU。

exec、任务退出、normal schedule 和 CPU offline 使用同一 active-mm 状态机。CPU offline 先安装
安全 kernel root，再撤 active handle 和 CPU bit；只有之后才允许发布 CPU offline。

### 3.1 AArch64 lazy 进入与保留 ASID 恢复

AArch64 在用户线程暂时切到内核线程时走 `enter_lazy_kernel_address_space()`（
[address_space.rs](../../components/runtime/ax-runtime/src/thread/address_space.rs)）。
当本 CPU 仍有 active mm 且当前安装的是非零 tag 时，它把整个 `TTBR0_EL1` 写成 0，也就是低半 root 归零并
同时把 ASID 切换到预留 ASID 0，并且**不做 TLBI**；`write_user_page_table()`（
[asm.rs](../../components/arch/ax-cpu/src/arch/aarch64/asm.rs)）的文档也明确它不失效 TLB。
这一状态同时保留 active-mm lease 和 active CPU bit，并要求调用者处于 IRQ 排除区间，三者共同构成它安全的
前提。若当前已是 root 0、tag 0，函数直接返回；对于 FullFlush（tag 0）或没有 active mm 的 CPU，函数改走
`install_hardware_root(0, DifferentAddressSpace)`，由
[address_space.rs](../../components/runtime/ax-runtime/src/thread/address_space.rs)
在非 x86 后端执行全量 `flush_tlb(None)`。

下表对照 lazy 进入的两条路径，说明它们在硬件动作与失效范围上的差别，同 mm 恢复的省略前提见本节下段。

| 场景 | 硬件动作 | 是否失效 |
| --- | --- | --- |
| user → kernel，持 lease 且 tag 非零 | 整个 `TTBR0_EL1` 写 0：root 归零、ASID 切到预留 ASID 0 | 不失效 |
| user → kernel，tag 为 0 或无 active mm | 安装 replacement root 0 | 全量 `flush_tlb(None)` |

同 mm 从保留根恢复由 `install_mm_identity()`（
[address_space.rs](../../components/runtime/ax-runtime/src/thread/address_space.rs)）
判定：仅当 `transition == SameAddressSpace`、`current_root == 0`、`installed.hardware_tag() != 0` 且该 tag
小于 `address_space_tag_capacity()` 时才允许省略 TLBI。命中后顺序固定为
`synchronize_page_table_writes()`（`dsb ishst`）→ `El1::write_user_address_space()`（写回 `TTBR0_EL1`）
→ `instruction_sync()`（`isb`），不再发 TLBI。省略的书面前提是：保留的 activation
属于同一逻辑 mm，lazy 进入时安装的是保留 ASID 0，所有用户叶子为非全局，此后本 CPU 未运行过其它用户 mm，
且 active 目标位持续发布以接收同步 shootdown。lease 只固定逻辑 mm 身份，不预留数值
ASID，因此“持有 lease”本身不能让跨 mm 安装跳过失效。

退休回收可显式结束这种借用。Starry 的 `MmInner::request_lazy_cpu_reclaim()` 在
`Retiring` 且 `kernel_pins == 0` 时，于生命周期锁外置位永久的 `lazy_reclaim_requested` 并通知
仍持引用的 CPU。已经处于 lazy 的 CPU 在 IPI 入口由 `reclaim_current_lazy_address_space()`
处理；通知先于 lazy 进入时，`PreparedAddressSpaceSwitch::commit()` 的 `KernelLazy` 分支
在 `enter_lazy_kernel_address_space()` 之后检查同一标志。两条路径均调用
`release_active_address_space()`：安装安全 kernel root → 全量本地 TLB 失效 → 释放 scheduler
activation → 清 active handle → 归还 runtime lease。Starry 的 authoritative CPU footprint
在 activation 的 `release_activation_accounting()` 中撤销；runtime 自管的 footprint 则在清
active handle 后由 `deactivate()` 撤销，两者均晚于全量失效。activation 回调已经可以把 Starry
MM 加入 `RETIRE_QUEUE`；最后一个 runtime lease 释放所产生的 ax-task 资源回收通知才按上下文
区分：IPI 路径直接发布，调度切换路径延迟到 switch tail。这里先完成全量失效，再结束借用。
active handle 清零后，下次用户切换无法命中 same-mm
保留根恢复分支，必须按不同地址空间重新安装，因此没有扩大上文省略 TLBI 的适用范围。

该通知不是 shootdown 完成确认。`lazy_reclaim_requested` 只表达永久逻辑请求，不再禁止
后续物理通知。`MmInner` 在首次通知前通过独立的 `lazy_reclaim_link` 将自己加入
`LAZY_CPU_RECLAIM_QUEUE`；已有 sleepable reclaimer 每轮最多重试 16 个 MM，轮间休眠
10 ms。只要仍是 `Retiring` 且没有 pin、仍有 active CPU，就重新排队。
`MmInner::lazy_reclaim_retry` 的 IRQ-safe 锁串行化 `LazyReclaimRetry::claim()`：首次立即通知，
后续间隔从 10 ms 倍增并封顶于 1 秒，只有到期才发送；重复生命周期回调也使用同一准入。
每个 MM 独立计时，新退休 MM 不受其他故障 MM 的退避影响。通知在重试锁外执行，避免本地
释放回调重入。退避不设置重试次数上限、不撤销 lease，也不阻止已完成 MM 出队和析构；
永久故障仍不能保证回收完成，但不会对同一 MM 每 10 ms 持续发送。即使第一次
发送失败，或返回 `Coalesced` 的原发送者随后失败，也不依赖外部再次释放 owner 或普通 IPI
才能重新尝试。独立链允许 activation 回调同时加入退休队列，不能与 destruction/repair 共用链接。

发送失败通过 `try_publish_deferred_record()` 向有界串口 mailbox 尽力写入诊断，不立即
唤醒串口 worker，避免日志再次进入同一故障 IPI 通道；每个 MM/CPU 最多报告一次，重试不会刷屏。
支持 lazy 驱逐的运行时仅为当前活动控制台保留一秒本地等待超时，由 CPU-affine worker
睡前注册，超时后重新检查 mailbox。其他 IRQ 串口仍按普通通知休眠；轮询串口使用既有轮询路径。
mailbox 满或没有 runtime console 时仍可丢弃，并沿既有丢弃统计报告。

`CpuOffline` 沿既有 CPU offline 释放协议处理。重试成功也不减少 lease；必须等目标安装安全根、
刷新 TLB 并归还引用后才回收。永久控制器故障或目标 CPU 永远不能执行时仍保留全部资源，
不能承诺故障硬件下有限时间完成。这里与 Linux v7.1 `cleanup_lazy_tlbs()` 同样要求目标完成
根切换后才能释放；Starry 使用有界后台重试承接可报告失败的 IPI 接口。

### 3.2 跨 mm 失效、FullFlush 与混合模式 ASID 0 卫生

安装新用户身份统一进入 `install_user_address_space()`（
[asm.rs](../../components/arch/ax-cpu/src/arch/aarch64/asm.rs)）：tag 非零且小于
`address_space_tag_capacity()` 时先 `flush_tlb_asid(tag)`（`tlbi aside1is`）再写带 tag 的 `TTBR0_EL1`，
否则写裸 root 后执行全量 `flush_tlb(None)`。在前句那条合法 tagged 安装（tag 非零且小于
`address_space_tag_capacity()`）上，且为不同逻辑 mm 的切换时，安装前总是先失效 incoming ASID，因此不同
逻辑 mm 即使复用同一个数值 tag 也会互相隔离——这正是
[reuse.rs](../../tests/system/arceos/common/cpu/src/user_entry/aarch64/reuse.rs) 覆盖的场景（两个 mm 都用 tag 1）。

`hardware_root_install_required()`（
[address_space.rs](../../components/runtime/ax-runtime/src/thread/address_space.rs)）
在 root 不同或 transition 为 `DifferentAddressSpace` 时要求安装，而同文件的
`same_logical_address_space()` 只比较共享 tracker 的对象身份；因此“不同 mm、root 数值相同”仍按不同身份安装并失效 incoming tag。
tag 非零但达到或超过 ASID 容量时，`install_user_address_space()` 落入与 FullFlush 相同的全量失效分支，
未 tagged 的安装同样全量失效，这两条回退不依赖调用点记忆。

混合模式分支位于 `install_mm_identity()` 的 else 路径（
[address_space.rs](../../components/runtime/ax-runtime/src/thread/address_space.rs)）：
当 `current_root != 0`、当前读取到的 `TTBR0_EL1` tag 为 0、而将安装的 tag 非零时，在安装前补一次
`flush_tlb(None)`。原因是一次直接的 FullFlush→tagged 切换会把旧的非全局 ASID 0 翻译留在本 CPU，只失效
incoming tag 不足以清除它们；之后本 CPU 进入“保留 root + ASID 0”的 lazy 状态时，这些旧翻译会与保留
ASID 0 共用同一缓存域。

这里需要区分两件事。ASID 0 本身是真实 FullFlush mm 的合法 ASID，问题不在“把 ASID 0 分配给真实 mm”，
而在于该 mm 离开本 CPU 时是否已被正确清理，使之后以保留 ASID 0 运行的根不再命中它的旧翻译；执行 AT/EL1
探测本身也不破坏不变量，只有当保留根允许访问未清理的旧翻译，或无有效身份就进入用户态时才会出问题。
AArch64 用户叶子在 `leaf_attr()`（
[stage1.rs](../../components/arch/ax-cpu/src/arch/aarch64/paging/stage1.rs)）中带 `NON_GLOBAL`，
因此 tagged 翻译不会与保留 ASID 0 混用；跨 CPU 页表写入仍由 `synchronize_page_table_writes()`（`dsb ishst`，
[asm.rs](../../components/arch/ax-cpu/src/arch/aarch64/asm.rs)）先发布，再进入同步 shootdown，
这条顺序不因省去本地 TLBI 而改变。

上述省略 TLBI 的静态前提一旦被破坏，就不能再套用省 TLBI 的论证，必须重新验证映射生命周期、IRQ 排除和
同步失效链。这里的 IRQ 排除只要求在地址空间切换事务内成立，即进入 lazy（
`enter_lazy_kernel_address_space()`）与恢复用户 mm（`install_mm_identity()`/`install_hardware_root()`）
写入 `TTBR0_EL1` 的这段时间保持 IRQ 关闭，使该事务不会被中断打断或重入；它**不要求内核线程整个 lazy 驻留期
禁中断**，lazy 期间线程照常以开中断运行，只要其执行不破坏“保留根 + 保留 ASID 0”的既有前提。真正使省 TLBI
证明失效的是另外两类改动：一类是删除或绕过 `restore_lazy` 的身份与范围约束——例如让 `SameAddressSpace`
身份判定不再命中同一个逻辑 mm、或删除、放宽 `installed.hardware_tag()` 非零且小于
`address_space_tag_capacity()` 的有效 tag 范围校验，使本不该走保留 ASID 0 恢复的切换也进入省略 TLBI 分支，
这时恢复出的 tag 可能对应别的 mm 或越出有效范围，不再满足“保留 activation 属于同一逻辑 mm”；另一类是
`synchronize_page_table_writes()` 之后同步 shootdown 的完成顺序不再成立。这两类改动都要求重新验证而不是默认
沿用结论；丢失 active-mm lease、撤销 active bit 这类破坏更不能只靠补一次 TLBI 补救。注意 `SameAddressSpace`
身份判定不命中或恢复 tag 越界时，当前实现本身就落入安全的 else 回退（走 `install_user_address_space()`，
对越界 tag 会退到全量 `flush_tlb(None)`），并不构成漏洞。用户叶子改为 global、
`enter_lazy_kernel_address_space()` 不再安装保留根或不再保留 active-mm lease 与 CPU bit、混合分支被删除或
改序、保留根不再是低半空根或在保留状态下又发布新的用户翻译，同样使原论证不再成立。

## 4. 用户态入口边界

四架构 `UserContext` 只保留带完整 `# Safety` 合同的
`unsafe run_unchecked()`。普通调用者使用 runtime 的 `UserExecutionContext`：

- `bind()` 把寄存器镜像绑定到当前 execution-context identity 和逻辑 address-space identity；
- `enter()` 先耗尽 scheduler work，再验证 current context、switch tail、preempt/IRQ 状态、逻辑
  mm、active handle、硬件 root 和架构返回镜像；AArch64 还要求固定的 EL0t/DAIF profile，
  ptrace 先在临时镜像上验证再提交；
- 私有 `PreparedUserEntry` 借用寄存器镜像，既不可复制也不可 `Send/Sync`，并在最终验证后立即
  消费进入汇编；
- 上层拿不到一个可在 prepare 和 enter 之间插入任意安全代码的 guard。

入口失败恢复调用前的 IRQ 状态并返回 typed error；一旦形成 `PreparedUserEntry`，后续不再运行
可失败逻辑。

## 5. 页表修改、失效与回收

### 5.1 共同事务

所有 published stage-1 destructive mutation 固定为：

```text
修改 PTE
  → 记录所有受影响 VA range
  → 对可能使用该 root 的 CPU 同步失效
  → 全部确认后释放 frame / VA / backend / page-cache owner
```

`TlbGather` 是 `#[must_use]` 的 move-only 所有权包。published backend unmap 使用
`unmap_page_deferred()`，把数据 frame 与中间页表 frame 所有权交给 gather，不能在普通 leaf
removal 后直接 `dealloc_frame()`。部分 populate 失败时，尚未发布的 frame 可以立即回滚；已经安装过
PTE 的 frame 必须进入 gather。

数据 frame 之外，中间页表 frame 也属于同一回收屏障。清除最后一个 leaf 后，远端 CPU 可能仍
持有旧 translation 或 page-walk cache；因此不能在 IPI ACK 前释放变空的下级页表。generic 层的
`unmap_page_deferred()` 复用 `unmap_range_deferred()` 的范围遍历，清除 leaf 并返回 move-only
`DeferredPageTableFrames`，不执行 shootdown；ax-mm/Starry gather 接管 token，确认后才调用
`reclaim()`。token 未确认即 Drop 时只记录诊断并泄漏，禁止把超时降级为 table-page UAF。
普通 `unmap_page()` 只完成调用域内的 leaf flush，并保留空中间表供后续复用或 root 安全销毁，
不会在远端 walker 仍可能访问时立即释放子表。`components/virtualization/axvm/src/npt.rs` 的
`LeveledPageTable::unmap()` 当前调用此单页入口，因此同一个 VM 在不同 2 MiB 区域反复映射、
解映射 4 KiB 页时，每个曾使用的区域最多可保留一个空的末级表，祖先表也会保留到 root 销毁；
这不是脱离 root 的泄漏，但页表帧占用可能随曾访问的稀疏地址范围增长。需要通过 Axvisor 的
`PagingHandler::alloc_frame()`/`dealloc_frame()` 观察这类负载的页表帧余额与 VM 析构后的回落，
不能只观察当前仍映射的页数。

generic 的范围入口 `unmap()`/`unmap_with_config()` 仍按调用域失效并即时回收空中间表；
`LeveledPageTable::unmap_region()` 调用该入口。只有调用方已独占相应硬件 walker 的使用权，
或已完成覆盖它们的失效确认，才能依赖这种即时回收。Axvisor 若要为单页高 churn 路径恢复
即时回收，应先把这一前提落实为可检查的调用契约和对应测试，再选择范围入口或专用 API；
不能把 stage-1 的远端确认策略反向强加给所有调用方。所有 published stage-1 调用点必须
显式选择 deferred API，不能依赖 generic 层的本地 flush 推断远端 CPU 已经失效。
尚未发布的多页 map 失败前缀仍可由 generic rollback 立即回收，因为没有 CPU 或 hardware walker
能够观察该临时层级。

页表查询明确区分两种语义：`query()` 回答“当前是否存在可用于地址翻译的 present leaf”，
`query_occupied()` 回答“这个 slot 是否仍由一个 leaf descriptor 占用”。后者包括 `PROT_NONE`、
lazy marker 等 non-present software mapping，只允许用于 ownership、rollback 和 destructive
mutation，不能作为用户地址可访问的证据。所有销毁、移动和 owner/accounting 对账路径必须按
occupied leaf 判断；copy/access/page-fault 权限判断继续使用 present translation。LoongArch 的
`PROT_NONE` PTE 正是 occupied 但 non-present：若 unmap 预检误用 `query()`，它会跳过清除，随后
`MAP_FIXED` 的 replacement 在同一 slot 得到 `MappingConflict`。

多页 map 同样服从 prepare/rollback 边界。Starry `SharedBackend` 在第一条 PTE 前检查整个目标
range 未被任何 descriptor 占用，并预留 gather 的 range/backend retention；若后续页表分配或
安装中途失败，已安装前缀立即撤回、RSS 同步回滚，但 backend owner 仍由 gather 持有，直到该
短暂发布过的 range 完成 shootdown。这样 `MemorySet::map` 返回错误时不会留下无 VMA owner 的
orphan PTE，也不会让共享 frame 在 stale translation 仍存在时析构。

事务区分“逻辑提交”和“硬件确认”。PTE、VMA 与 RSS 等逻辑账本在地址空间锁内一起提交；RSS
不是可在 shootdown 后才补写的 deferred resource。shootdown 失败时，已发布 mutation 的结果不能
被重新包装成普通 `Err`，否则 `mremap`、`brk`、clone 或清理路径会错误执行“操作未发生”的补偿。
实现保留原 mutation 结果，把确认失败的 range 和 owner 放入 quarantine；下一次 mutation 在任何
新 PTE 修改或 VA 复用之前必须先成功重试，否则以“本次操作尚未开始”返回错误。

DMA coherent alias 的 release 是例外：它的调用者会在 unmap 返回成功后立即把原物理页交还 allocator，
因此必须使用 confirmed mutation 结果。alias PTE 已清除但 shootdown 失败时，ax-mm 仍把 detached
页表资源放入地址空间 quarantine，同时向 DMA owner 返回 `TlbShootdown`；DMA 层据此保留 alias 与
原物理页，禁止普通 published-mutation 的“逻辑成功”语义导致原 frame 提前复用。

跨 CPU 失效即使遇到一个远端错误，也先完成当前 CPU，并继续尝试所有其余目标 CPU，只保留第一
个错误用于诊断。这样发起 syscall/page fault 的 CPU 不会因为远端超时而携带自己的旧 translation
返回；未确认的远端仍由 quarantine 阻止 frame/VA 回收和复用。

shootdown 确认之前还必须存在独立的“页表写入已发布”边。AArch64 发起 CPU 在任何本地 TLBI 或
远端 IPI 前执行 `dsb ishst`；每个目标 CPU 的常规失效只执行本地
`dsb nshst → TLBI → dsb nsh → isb`。`ArchPagingMeta::flush_batch` 和
`El2PagingMeta::flush_batch` 保持本核语义，CPU mask、online 状态、失效确认和资源回收仍由
ax-hal/runtime 软件 shootdown 事务拥有。break-before-make 的预写入硬件事务由
`ax_hal::paging::ArchPagingMeta` 实施；`ax_cpu::paging::{ArchPagingMeta, El2PagingMeta}`
只保留本地失效，`ax_cpu::mmu::{El1, El2}` 提供底层 TLBI 指令原语：
`Frame::remap_recursive` 更换物理页，以及 huge leaf 与子表互换时，必须先清除旧描述符，再由
`TableMeta::flush_before_make` 在平台声明的失效域完成同步，最后才能写入新描述符；
`TableMeta::publish_new_mapping` 再完成新项的可见性屏障。AArch64 EL1/EL2
对单页分别使用 `vaae1is`/`vae2is`，对覆盖多个翻译的 huge 变更使用全域失效；这些同步 TLBI
按 `dsb ishst → TLBI ...IS → dsb ish → isb` 完成。后一个 `dsb ish` 等待同一
Inner Shareable 域内目标 PE 的 TLBI 完成，因此在该域内为写入新描述符提供
break-before-make 完成边界；它不是按 CPU 返回的运行时回执。该广播范围与指令序列见
[Arm 内存管理指南](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/LearnTheArchitecture-MemoryManagement-101811_0100_00_en.pdf)，
`DSB ISH` 的 TLBI 完成语义见
[Arm ARM 已知问题说明](https://documentation-service.arm.com/static/69aac74fe79f9a1d642aa91f)。所有可能同时使用这张
stage-1 页表的 PE 必须属于同一域，平台配置不能仅凭 `TCR_EL1.SH0/SH1` 或
`TCR_EL2.SH0` 设为 Inner 就推断这一点。如果平台不能保证同域，必须在写入新项前
另行完成覆盖所有使用者的失效，例如两阶段软件 shootdown 或平台专用的更宽域操作。
`ax-plat::mem::StageOneTlbDomain` 将这一硬件前提交给平台实现声明；
`ax-hal` 在每次清旧描述符之前检查域，不从 FDT 根兼容串推断，也不设置跨页表实例的
全局开关。动态 AArch64 平台按 Linux 兼容的 SMP 启动契约声明
`InnerShareable`，不以 FDT 根兼容串或单个构建配置决定能否执行 BBM。
[Linux AArch64 启动协议](https://docs.kernel.org/arch/arm64/booting.html)要求所有将由
内核启动的 CPU 在入内核前属于同一 coherency domain，并能接收维护操作；
[Linux v7.1 的 TLB 实现](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/arch/arm64/include/asm/tlbflush.h)
使用 `DSB ISHST → TLBI ...IS → DSB ISH` 覆盖共享页表的处理器。本平台实现采用
相同的硬件前提，保留原有多核启动能力。动态 AArch64 平台不会将多核构建静默降为单核。
若固件或 interconnect 不满足这一启动契约，该平台不能按当前配置安全运行多核页表替换。
`someboot` 的 AArch64 EL1/EL2 启动后端已在各自的 `flush_tlb(Some(_))` 中使用
Inner Shareable TLBI；`ax_cpu::mmu::{El1, El2}::configure_stage1` 也把页表遍历配置为
Inner Shareable。这些源码只表明软件采用该启动契约，不能单凭寄存器设置证明硬件域的覆盖范围。
Linux 的启动前提与 TLBI 实现共同说明所采用的软件契约，但不能单凭寄存器设置或协议文本
证明每块实体板卡的固件和 interconnect 实际满足该契约。当前 QEMU 回归覆盖跨核替换；
RK3588 Orange Pi 5 Plus、PhytiumPi、Rock 4D、ROC-RK3568-PC 与 ACPI 启动仍需实体回归。
为检查平台判定不再依赖 FDT 根兼容串，在 QEMU virt 512 MiB、4 CPU 的自动生成 FDT 中，
仅将根节点 `compatible` 从 `linux,dummy-virt` 改成未列名的
`tgoskits,unlisted-virt`，保留设备节点与 QEMU 配置；运行期
`mm-transition-safety` 的跨核权限转换、两核 COW 和 refault 均通过，输出
`STARRY_SYSTEM_TEST_PASSED: /usr/bin/starry-test-suit/mm-transition-safety`。
这一回归只证明动态 AArch64 QEMU 构建在未知根兼容串下不触发
`prepare_break_before_make()` 的缺页失败；
QEMU 的同域行为不能代替上述实体平台的 interconnect 与固件验证。
该硬件完成边界不提供目标 CPU 的 online 状态、逐目标失败报告或 owner 回收许可；
frame/VA/backend/page-cache owner 的释放仍依赖 ax-hal/runtime 的目标确认、失败
quarantine 和最终 shootdown。若只在远端回调中执行 DSB，
它不能排序发起 CPU 先前清除 parent PTE 的写入：远端可能在 ACK 后仍走旧 table 层级，而 gather
随即回收并复用中间页表 frame，形成 page-walk use-after-free。CI run `33142588973` 中随后出现的
AArch64 `IrqWaitCell::wake_registration` 无关对象损坏与这一缺口的下游表现一致；同配置 ELF 将
faulting load 还原为损坏的 `ThreadCore.state` 引用，而不是 IRQ wait 自身的所有权错误。该 fault
用于暴露缺失的架构顺序，不能单独证明损坏只可能来自这一条路径。

### 5.2 ax-mm kernel stage-1

ax-mm 的 gather 面向所有可能使用全局 kernel root 的在线 CPU，跨 CPU 失效由 ax-hal/runtime
完成。kmod、kprobe、eBPF、perf/JIT、kernel text patch 和 kernel page fault 不再取得
`kernel_aspace` 的裸 mutable 入口，而是通过 `ax_runtime::kernel_mapping` 的
`map/protect/unmap/query` 门面。

ax-mm 每次 mutation 最多拥有一个未确认 gather，因此 range 用单个保守并集、quarantine 用单槽
owner 表达，不维护可增长的重复队列。frame 与中间页表 token 的容量必须在第一条 PTE 修改前
`try_reserve`；修改后的 `defer` 只做无分配的所有权转移。部分 populate 回滚不仅转移 frame，
还必须把曾发布过的前缀并入同一 invalidation range；否则 gather 会在没有 shootdown 的情况下
回收刚从 PTE 撤下的 frame。非连续物理页的 kernel 映射也以一个 gather 批量提交，失败时在同一
事务内撤销已发布前缀，避免逐页创建互不关联的 shootdown/reclaim 窗口。

失败的 gather 连同 deferred frame 进入 ax-mm address-space quarantine。重试点包括下一次安全
mutation、kernel mm teardown 和 CPU offline 的 active-mm 撤销之前；只有 quarantine 重试成功后，
offline commit 才安装安全 root、撤 active handle/CPU bit 并停止本地 clock event。overwrite mapping
在 unmap 与同 VA 安装之间还会显式重试一次，确认前 VA 和 frame
都不能复用。

动态 DMA 内存属性转换是独立的规范直映事务，不经通用 `protect()` 修改
带活跃邻页的大映射。其整叶所有权、cache maintenance、BBM、全作用域失效和
失败隔离约束见[共享 DMA 设计](dma-coherent-remap.md#属性转换事务)。

### 5.3 Starry user stage-1

Starry 保留自己的 active-mask gather，因为它还拥有 COW backend、file backend、
`DeferredFrameRelease` 和 `PageCache` 等 OS 资源，不能复制成 ax-mm 的 frame-only 实现。
published `AddrSpace::page_table_mut()` 不再公开；loader 只能在页表尚未发布时调用专用的
`initialize_kernel_root_entries_from()`。

Starry quarantine 保存 range、backend、frame 和被逐出的 page-cache owner。失败时下一次安全
mutation 或 mm teardown 会重试；teardown 仍失败时输出 root identity、active CPU mask、range
数量、pending 数、失败次数和最后错误。最终 slot 释放前把预分配的 intrusive retention node
转移到全局 owner list；node 持有完整 `Arc<AddrSpace>`，因此 page-table root、VMA、backend 和
pending gather 一起存活。teardown 是单向状态，开始后 process/scheduler slot 都不能重新 attach；
确认成功后才允许最后一个强引用进入 `Drop`，禁止用 `mem::forget` 静默掩盖。

同一 cached file 可被多个地址空间映射。容量淘汰按 address-space owner 给 listener 分组：持有
当前 `AddrSpace` 锁的 populate 只排除自己的 owner，并把其全部 VMA 失效并入当前 gather；其余
owner 必须各自完成 unmap 与 shootdown。任一非当前 owner 返回 false，cache 就把旧页回插并返回
`ResourceBusy`，不能让当前 gather 只确认一个 mm 后释放仍被另一个 mm 映射的 frame。替换页的
分配和 backing read 在旧页脱离 cache 之前完成，gather 的 retained-page 容量也在驱逐之前预留。
普通 LRU 拒绝 eviction 时回插的是同一 `(file, page number, frame)`，不是把 frame 交给 allocator；
同一 mm 的下一次 eviction 会先重试其 TLB quarantine。truncate 已经提交新 EOF 后不能把 listener
拒绝重新包装成“truncate 未发生”，也不能丢弃 EOF 外旧 frame；这些 page 进入 cached-file 所有的
单槽 quarantine，后续 task-context truncate 或最后 backend owner teardown 确认安全后才释放。
eviction 先在 listener registry mutex 下克隆 callback `Arc`，随即释放 registry mutex，再调用外部
callback；这样 callback 可以安全登记或移除 listener，不会自锁。snapshot 发生在旧 page 已从
cache 摘下之后，晚到的 listener 只能映射 replacement page，不能漏掉对旧 frame 的失效确认。
容量淘汰为保持 pop/restore 原子性仍持有 cached I/O/page lock，因此其 callback 合同保持非阻塞；
truncate 和全局 reclaim 则在 callback 前释放这些 lock。

gather 的 bookkeeping 也属于 prepare/commit 合同：多 frame/backend owner 的 overflow capacity
必须在对应 backend 修改第一条 PTE 前用 `try_reserve` 准备；多 range 容量在 operation 前准备，若
修改后的离散 range 超出容量，则无分配地折叠成覆盖全部地址的保守区间。retained file-page owner
处理逐个克隆现有 `Arc`，不在 PTE 修改后 `collect` 临时 `Vec`。

`move_pages` 先把源 range 的全部 backend（包括 file eviction listener owner）转移一份引用到
gather，再完整预检 Cow RSS charge map、移动 PTE，最后以无失败 commit 更新 RSS；即使 shootdown
进入 quarantine，后续 source VMA metadata commit 也不能提前析构最后一个 backend owner。不同 VMA
的 `protect` 先完成全部 backend/PTE prepare，任一失败则按逆序恢复旧 flags，成功后才拆分并发布
VMA metadata。unmap 在第一条 PTE/owner 修改前预检所有 backend；backend/PTE 阶段完全结束前不
删除任何 VMA metadata，因此后续 area 失败时全部 owner 仍存活且同一请求可安全重试；已经脱离
PTE 的 frame、file-page 与 backend owner 进入 gather。因此 operation error 表示逻辑状态已回滚、
尚未开始，或保留完整 owner metadata 的可重试中间状态；post-commit 的
shootdown error 只进入 quarantine，不会触发 syscall 层的错误补偿。

普通 unmap 和最终 `AddrSpace::clear` 还要处理 inode-scoped memfd writable-shared VMA 计数。
该计数不属于 deferred frame，不能在可能失败的 VMA/PTE 清理之前修改：range unmap 先准备
`SharedWritableUnmap` delta plan，在 `MemorySet::unmap` 成功后才 commit；clear 先分配并填充 move-only
`SharedWritableRelease`，`MemorySet::clear` 成功移除全部 VMA 后才无分配地消费 release plan。
中途失败直接丢弃未 commit 的 plan，普通 retry 和 whole-owner teardown 都不会重复修改同一
memfd 计数。

CPU offline 的 runtime hook 处于 IRQ-off、scheduler lock 持有阶段。所有可能失败的 kernel gather
重试必须先完成；之后才以不可失败 commit 安装安全 root、撤 active bit。这里不能获取 Starry
`Mutex` 或析构可能睡眠的 file/backend owner。因而 Starry per-mm quarantine 在 CPU bit 撤销后
变为可重试，但资源释放仍由
下一次 task-context mutation 或 teardown 执行。这是有意的上下文边界，不把可睡眠回收塞进
offline guard。

## 6. Linux v7.1 对照

本地 Linux v7.1 的关键顺序如下：

- `kernel/sched/core.c`：`context_switch()` 对 kernel thread 借用 previous
  `active_mm`，user task 在切换 mm 前执行 membarrier 相关顺序；
- `kernel/fork.c`：`cleanup_lazy_tlbs()` / `__mmdrop()` 在释放 mm 前先把 lazy CPU
  切离；
- `kernel/cpu.c`、`kernel/sched/core.c`：CPU offline 先切到
  `init_mm`，再 drop 旧 active_mm；
- `arch/x86/mm/tlb.c`：`switch_mm_irqs_off()` 以 `LOADED_MM_SWITCHING` 和 CPU mask 包住 CR3/
  `loaded_mm` 切换；
- `arch/x86/mm/tlb.c`：`should_flush_tlb()` 对正在切换 mm 的 CPU 采用保守 flush；
  `native_flush_tlb_multi()` 在 `freed_tables` 为真时要求目标 CPU mask 中的所有 CPU 参与，包括 lazy CPU；
- `arch/x86/mm/tlb.c`：`flush_tlb_mm_range()` 发布 generation，`flush_tlb_func()` 更新本地 generation，
  `native_flush_tlb_multi()` 等待目标 CPU 的回调完成，形成回收屏障；
- `mm/mmu_gather.c`：页表/TLB flush 完成后才执行批量 free。
- `arch/arm64/include/asm/tlbflush.h`：range TLBI 先执行 `dsb(ishst)` 发布页表写入，
  再发出 TLBI 并以同步屏障收尾。

TGOSKits 不照搬 Linux 的散布式 C 宏和隐式约定，而是保留其语义顺序，再用 Rust ownership、
对象 identity 和线性 token 收紧可调用状态。

## 7. 论文证据与采用边界

| 材料 | 可复用结论 | 本次采用 | 仅作为后续方向或限制 |
| --- | --- | --- | --- |
| [Theseus](https://www.usenix.org/conference/osdi20/presentation/boos) | 用所有权和 affine type 表达资源边界，`MappedPages` 把映射和生命周期结合 | address-space 行为对象、move-only transition/gather | unsafe context switch 仍需显式小边界，类型系统不能替代硬件顺序 |
| [Asterinas](https://arxiv.org/abs/2506.03876) | 把敏感资源收敛到小 TCB；任务在任一时刻最多运行于一个 CPU | runtime 独占 user-entry 能力、CPU-bound prepared token | safe scheduler 仍可能产生逻辑错误，因此保留运行时 identity 验证 |
| [RadixVM](https://pdos.csail.mit.edu/papers/radixvm:eurosys13.pdf) | per-mapping CPU footprint；unmap 等待相关 CPU 后再 free | `AddressSpaceCpuState::active_mask` 与确认后回收 | per-core replicated page table 会复制 fault/同步复杂度，v1 不采用 |
| [RelaxedVM](https://arxiv.org/abs/2203.00642) | Arm TLBI、DSB、ISB、break-before-make 必须按弱内存模型验证 | 将 shootdown acknowledgment 视作资源回收屏障；四架构 SMP 测试 | 后续增加 litmus/model/hardware 三层验证，不把 QEMU 当弱内存完备证明 |
| [Hyperkernel](https://www.helgikrs.com/papers/hyperkernel.pdf) | 小状态机、表示不变量、失败时状态不变更容易验证 | prepare 可失败、commit 不可失败的小转换 | 论文验证范围偏 UP/IRQ-off，不能直接证明本实现 SMP 正确性 |
| [Singularity](https://www.microsoft.com/en-us/research/wp-content/uploads/2016/02/osr2007_rethinkingsoftwarestack.pdf) | contract state machine 与 ownership transfer 缩小信任边界 | runtime/OS capability 分层和消费式所有权转移 | language isolation 不证明 MMU/TLB 硬件一致性 |

## 8. 分层边界

| 层 | 负责 | 不负责 |
| --- | --- | --- |
| page-table-generic | walker、PTE 结构、调用域内普通回收、detached table-frame token | CPU footprint、IPI、shootdown/quarantine、OS deferred owner |
| ax-cpu / ax-hal | stage-1 flags、本地 root/TLB 指令、架构 user entry | OS backend 生命周期 |
| ax-task | 调度决策、execution/address-space handle 的单次 switch plan | 解引用 OS mm、直接操作页表 |
| ax-runtime | prepared switch 组合、active-mm lease、kernel mapping 门面、跨 CPU shootdown | Starry VMA/COW/file policy |
| ax-mm | kernel stage-1 aspace、frame deferred reclaim/quarantine | Starry page cache/backend |
| Starry mm | user VMA、COW/file backend、active-mask gather/quarantine | 调度器 context switch 细节 |

## 9. 回归和验收台账

确定性低层回归包括：

- ax-mm：shootdown 失败时 frame 不 reclaim，重试确认后才 reclaim；partial populate rollback 中
  已发布 frame 同样 deferred；动态属性转换无法确认恢复时必须阻止原物理页回到 allocator；
  page-table-generic 的 red/green 回归证明普通 range unmap 和未发布 map rollback 不积累空表，
  普通单页 unmap 保留空子表供后续复用或 root 销毁，deferred leaf 删除在确认前也不释放
  变空的中间页表；AArch64 源级合同固定发起 CPU 的
  `dsb ishst` 早于任何
  目标失效，并固定本地 `dsb nshst → TLBI → dsb nsh → isb` 顺序，ax-hal 模型同时证明即使发起
  CPU 不在 active mask 中，写入发布仍早于第一条远端 IPI；
- runtime：`A(same mm) → B(same mm) → C(other mm)` 保留共享 lease 后再按序撤销；不同
  逻辑 mm 即使 root 相同仍安装；
- user entry：current context 错误、switch tail 未完成、mm/root 不匹配、IRQ/preempt 状态不安全，
  以及可返回特权态或屏蔽中断的寄存器镜像都不能进入；raw entry 保持
  `unsafe run_unchecked()`，rustdoc `compile_fail` 证明安全代码不能直接调用，四架构构建中的
  `unsafe fn` 类型断言防止任一实现把签名退回安全函数；AArch64 DAIF validator 必须使用
  `FieldValue::mask()` 的已移位硬件 mask，禁止把字段宽度 `Field.mask` 当成 SPSR 位掩码；
- Starry：shootdown 失败把 backend/frame/file-page owner 原样返回 quarantine；published
  `page_table_mut` 只在 `AddrSpace` 私有实现和 mm backend 的受控 gather 范围内可见，外部代码
  由 Rust visibility 无法取得裸 mutable 页表；多 VMA unmap 的第二个 backend 失败时，前一个虽已
  移除 PTE，全部 VMA/backend owner 仍保留到 retry；memfd unmap delta 只在 VMA transaction 后
  commit；`mremap`
  source backend 在 unconfirmed shootdown 中由 gather 继续持有；所有 published backend unmap
  都必须预留并转移 `DeferredPageTableFrames`；page-table-generic 回归固定
  present query 与 occupied descriptor query 的差异，四架构 `mm-transition-safety` 用
  `PROT_NONE + MAP_FIXED` 固定覆盖 shared/private replacement，证明 non-present leaf 会被清除；
- `qemu/system/mm-transition-safety`：两个 CPU 上以 affinity、barrier 和 `/proc/.../status` 的
  sleeping-state 观测固定顺序，覆盖共享 mm 的 writable translation、worker 已阻塞后的
  `mprotect`/远端唤醒、`sched_yield` 和 fork COW kernel-copy；
- ArceOS `mem-stage1-transition`：显式持有 original 与 replacement 两个不同 frame，远端 CPU 缓存
  old VA 后，controller 把 PTE 改成只读且不恢复 WRITE，远端真实 store 必须进入临时
  page-fault handler；handler 记录 WRITE fault、恢复权限并让原指令重试，若远端仍携带 stale
  writable TLB 则不会 fault，测试确定性失败。随后再执行 unmap 并立即复用同一 VA，分别写入
  stale/replacement sentinel，确定性证明远端看到 replacement translation。低层单测独立证明
  shootdown 确认先于旧 frame reclaim。
- AArch64 tagged lazy 与 ASID 0：[reuse.rs](../../tests/system/arceos/common/cpu/src/user_entry/aarch64/reuse.rs)
  用两个同用 tag 1 的存活 mm 固定 tagged→tagged 的 incoming ASID 失效；
  [aarch64.rs](../../tests/system/arceos/common/cpu/src/user_entry/aarch64.rs) 通过 tag 0/1 固定 tag 0 安装与恢复、
  lazy 恢复和远端重映射。直接 FullFlush（tag 0）→ tagged 的混合模式防护没有 QEMU 红绿回归，按 9.1 登记。

交付门禁不是“跑过一次”。每次 parent rebase 或 child SHA 变化都重置为 `0/3`。最终 child SHA
必须以 `since_sha=23a075fe88b1bebac5fc345ef2a7fb4602b2c943` 连续完成三次独立 CI
workflow_dispatch；每次 required static/workspace job 和
ArceOS、Starry、Axvisor × x86_64、aarch64、riscv64、loongarch64 全部成功，且每个 QEMU
子任务存在 success marker。cancelled、skipped、timeout、缺 marker 或仅 rerun failed job 均不计绿。

### 9.1 FullFlush 到 tagged 混合模式的静态登记

当前实现的 `install_mm_identity()` 在混合分支（
[address_space.rs](../../components/runtime/ax-runtime/src/thread/address_space.rs)）
安装非零 tag 前补一次 `flush_tlb(None)`，**该 ASID 0 防护仅有静态分析支撑**：现有 QEMU 套件没有能让
“删除该行”确定性失败的用例。预期触发序列是：(1) 以 FullFlush 身份（tag 0）安装 mm A，并让 EL0 访问其
`DATA`，在 ASID 0 下留下翻译；(2) 不经过中间清理，直接切到 tagged mm B；(3) 让 B 阻塞，使本 CPU 进入
保留 root 的 lazy 状态；(4) 在 EL1 读取同一 VA（或读取 `PAR_EL1`）。有防护时应为 translation fault，
缺防护时可能命中 A 的旧翻译。该序列历史探测使用的测试入口是
`cargo xtask arceos test qemu --arch aarch64 --test-group cpu --test-case user-entry`；当前套件不含撤回的
探测，只有 `aarch64.rs` 的 tag 0/1 安装/恢复/远端重映射与 `reuse.rs` 的同数值 tag 隔离，因此这条入口
现在无法分辨防护是否存在。

历史尝试的原始记录如下，用于说明为何采用静态登记，而不是红绿回归。

| 记录 | 内容 |
| --- | --- |
| `resume594-status.json`、`resume594-asid0-safety.patch` | 历史 head `4d523844b1`（base `7898c42fc1`）上的 ASID 0 防护补丁与元数据 |
| `resume594-red.log` | 旧实现上的混合模式 `PAR_EL1` 探测**也通过**，末尾打印 `CPU_USER_MIXED_MODE_LAZY_OK`，不是红灯 |
| `resume594-after-rebase-user-entry.log` | 撤回探测后普通 `user-entry` 通过，不能当作同一测试的绿色 |
| `experiment-ledger/attempts/resume594.md` | 决定“不称红绿”，并登记证据限制 |

这些记录来自 `/home/zhourui/.codex/artifacts/issue2308-perf/` 下的归档，历史对应 head 为
`4d523844b11daee3e47a2491ae9debc6ed5f70d8`、base 为 `7898c42fc186d6ec499eb13330f7ec78607b9966`，
均非本次在该 head 上重新运行。早期夹具尝试的失败来自编译错误和等待调度超时，不是缺陷回归；探测源码未
完整归档，只有日志与元数据，因此复现能力受限。

该序列在已核验的归档模型上无法构造稳定红绿：归档的 QEMU v11.1.1 `target/arm/helper.c` 中
`vmsa_ttbr_write()` 在 64 位 TTBR 写入使 16 位 ASID 字段变化时执行整 TLB `tlb_flush`，
而混合序列的 0→1 和随后进入 lazy 的 1→0 都会触发，从而抹掉本应残留的 ASID 0 翻译。这里参考固定版本
官方源码 [qemu v11.1.1 的 target/arm/helper.c](https://raw.githubusercontent.com/qemu/qemu/v11.1.1/target/arm/helper.c)，归档副本 sha256 为
`5f20c7fc533d89e42277956c10d6951d90192049a9b6aef321b7a92f303427b6`；这不代表已核验当前安装的 QEMU
二进制与该归档源码完全对应。结论仅限该归档模型和这一序列，不能推广为任意 QEMU 都无法回归，也不能把
TLB 缓存留存当作架构保证，或假定 AT 必然读取真实缓存。

未来要有缺陷敏感回归，需要一种能分辨“保留 ASID 0 下是否仍存在 mm A 旧翻译”的观测：真实硬件或模型
提供的 per-ASID TLB 状态可观测性，或一个在 ASID 数值变化时不隐式全量失效的模型，或在撤掉该行后能确定
性暴露 stale 翻译的插桩。在该类观测到位前，这条防护只按静态分析记录，不宣称红绿回归。

### 9.2 交付门禁的适用范围

§9 保留的三次 CI 交付门禁（每次 parent rebase 或 child SHA 变化都重置为 `0/3`，最终 child SHA 以
`since_sha=23a075fe88b1bebac5fc345ef2a7fb4602b2c943` 连续完成三次独立 CI）描述的是 §1 所列
“PR #1775 之上通用性重构”的原始交付范围。该条款保留不变，本节新增的 AArch64 lazy/ASID 登记不改写它，
也不代表该历史范围之外的地址空间优化已经满足这条门禁。

### 9.3 退休驱逐和启动对齐的验证边界

`qemu/system/mm-transition-safety` 的 `exited_file_mapping_sync()` 验证子进程带私有文件映射
退出后，父进程 `fsync` 与内容读回正常。它不隔离其他用户进程，不观测该 mm 的 lazy 借用数或
主动驱逐次数；旧实现也可能由普通调度归还引用后通过。因此它是退出后同步与内容的系统冒烟
证据，不能证明主动驱逐路径已执行或在没有新用户任务的情况下及时回收。组件用例
`lazy_reclaim_notification_failures_preserve_cpu_leases()` 通过实际通知遍历逻辑注入失败，验证
失败不会急停或阻断剩余目标、请求仍有效、通知不会代替 CPU 释放 lease；它不证明硬件 IPI
投递或真实调度时序。`lazy_reclaim_retries_failed_and_unacknowledged_kicks_until_lease_release()`
进一步验证错误后仍可重试，未确认的成功通知不能提前释放 runtime lease，实际 lease 归还后
产生回收通知。Starry 的 `last_user_owner_cannot_reclaim_an_active_address_space()` 验证未确认
activation 的重试项跨 worker 批次保留、完成后清除及退休回收；其中 activation 为受控的逻辑
租约，不作为硬件根切换证据。

AArch64 内核 axtest `lazy_mm_failed_notification_retries_on_the_production_reclaimer()` 使用
真实 `MmHandle::scheduler_address_space()` 与 user-context 任务实际安装页表，然后切换到
同 CPU 的 kernel-lazy 任务。按 MM/CPU 限定的故障注入仅使首次 lazy 通知返回 `Timeout`，
不改变普通调度和串口 IPI。目标用 250 ms 硬截止的 IRQ 关闭握手保留现场，恢复 IRQ 后的禁抢占观察最多 100 ms；
`release_user_ref()` 入队后，回收线程可能先取得通知资格，再在实际发送前被调度出去；
协调者因此先在原 IRQ 关闭窗口内有界等待首次通知尝试，再检查活动 MM 仍被保留，
不能把释放用户引用返回视为首次通知已经尝试。正常路径观察到自主重试后立即解除握手，
不用固定时长忙等作为成功条件。
纯状态机用例 `notification_backoff_bounds_traffic_without_abandoning_retries()` 使用受控时间
验证到期边界、倍增、封顶后持续重试及 MM 之间互不延迟。协调者不再次调用
request/retry/reap，而由固定在另一 CPU、运行同一 `run_reclaimer()` 的可停止工作线程
自主重试。解除握手后，测试观察真实 IPI consumer 完成 root/TLB/lease 释放、MM 进入 `Freed`
和 backing 最终释放；失败分支也先解除握手并停止工作线程，再报告断言。该用例不进入 EL0，
证明的是 user-context 安装与 kernel-lazy 生命周期，不是用户指令执行或硬件控制器故障本身。

`serial-rx` 先等待旧日志离开 mailbox，再用既有 output drain 排空当前日志和 UART；
在真实 IRQ worker 已进入 `Blocked` 且持有已登记 IRQ waiter 后，只发布 deferred 诊断。注入时禁止日志订阅，以免 `publish_log()` 直接转发绕过 mailbox；消费证明来自实际
`LogReader::take()` 之后对唯一完整记录的观测。随后无 RX/TX/control 门铃，必须由本地超时
让 worker 取得记录。该回归通过 `fault-injection` 暴露状态观察与故障日志入口，不改变普通
发行构建的公共接口。

`qemu/system/test-aarch64-cpu-feat` 的普通未对齐 LDR 及搬移后 LDP Q 检查验证 EL0 访存及内容。
该用户态用例保留端到端访存检查；固件初值的判别由 ArceOS `cpu/paging` 的
`alignment::run()` 补足。它在本 CPU 屏蔽 IRQ 后主动设置并读回 `SCTLR_EL1.A=1`，调用
生产 `El1::enable_mmu_and_caches()`，检查 A 已清零、SPAN 已设置，并在该控制状态下实际
执行 Normal memory 的非对齐 LDR、核对内容。恢复原寄存器后才断言，错误实现不会污染
后续执行。删除生产入口清 A 的操作会使同一测试明确失败。该用例复用已经安装的合法页表、
MAIR 和 TCR，证明的是启动入口对该寄存器初值的处理；不把它描述为某个实体固件的完整启动
实验。主次核调用同一生产入口，仍保留 SMP 启动及 Starry EL0 访存的独立覆盖。
该控制位语义依据 [Arm AArch64 memory attributes and properties：Alignment](https://support.arm.com/documentation/102376/latest/Alignment-and-endianness/Alignment)。
