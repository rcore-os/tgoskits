# cpu-local

Typed ownership boundary for CPU-local architecture registers and synchronous
execution-context state.

The crate owns the fixed `CpuAreaPrefix`, architecture current-context source,
context CPU binding epochs, context-switch transactions, and the
architecture-selected preemption word. It does not allocate CPU areas, define
per-CPU variables, own tasks or run queues, choose scheduling policy, manage
IRQs, or deliver IPIs. Those responsibilities remain in `ax-percpu`, platform
boot code, `ax-runtime`, and the task layer.

| Architecture/image | CPU area | Current context | Kernel TLS |
| --- | --- | --- | --- |
| x86_64 | GS base | GS runtime anchor | FS base when enabled |
| AArch64 | TPIDR_EL1/EL2 | SP_EL0 | TPIDR_EL0 when enabled |
| RISC-V without TLS | header back-reference | `tp` | unavailable |
| RISC-V with TLS | `sscratch` | CPU runtime anchor | `tp` |
| LoongArch64 without TLS | r21, mirrored in KS3 | `tp` | unavailable |
| LoongArch64 with TLS | r21, mirrored in KS3 | CPU runtime anchor | `tp` |

Each final image selects exactly one current-context source. There is no second
pointer that is updated and cross-checked. AArch64 temporarily lends SP_EL0 to
userspace, so its user-transition assembly spills the current header in the
pinned kernel stack and restores it before returning to Rust. LoongArch KS4 and
KS5 remain outside this contract for vCPU scratch state.

The `tls` feature requests kernel TLS. The `uspace` feature takes precedence:
when both are enabled, the image uses the same register ownership as `uspace`
alone and does not provide kernel TLS. User-space TLS remains the responsibility
of the user-context APIs. `build.rs` derives the internal `kernel_tls` cfg from
these features; it is not a user-configurable feature. `kernel_tls` and
`install_kernel_tls` are available only in the effective kernel TLS mode.
`host-test` provides a thread-local register model; there is no runtime ABI mode
inside one final image.

Context publication follows a strict transaction: validate the outgoing
binding, bind the next `ExecutionContextHeader`, prepare fallible architecture
work, consume `PreparedContextSwitch` at the final IRQ-disabled boundary,
install the selected current source in the naked switch tail when required,
then consume `PreviousContextBinding` in the incoming tail. Dropping an
uncommitted prepared token rolls the next binding back. The binding epoch is a
stale-tail guard, not an ABI version.

`ExecutionContextHeader` starts with the CPU binding at offset zero and contains
only architecture/context mechanisms and an immutable distinction between the
permanent pre-runtime placeholder and an owned context. A runtime may embed it
as the first field of its own wrapper and recover that wrapper directly from
the current header address. `cpu-local` has no task owner pointer, runtime
cookie, run-queue publication, or scheduler baton.

Preemption is an architecture-selected linear capability. x86_64 owns its word
in the CPU runtime anchor; load/store architectures own it in the current
execution-context header. `enter_preemption` returns a non-`Send`, non-`Sync`,
non-`Copy` `PreemptionToken` bound to that exact word. A final pending exit
returns `PendingPreemption` without consuming the last depth. The runtime must
first claim its scheduler baton, then call `release` and enter its safe point.
Task policy and baton state never enter this crate.

默认从当前执行上下文头读取抢占快照。选择处理器本地抢占字的处理器后端通过
`CpuOwnedPreemption` 提供同一只读观察，并保证更新在本核中断边界内不可分割。
抢占深度、待处理标志和令牌生命周期由 `cpu-local` 管理。

On a CPU-owned preemption architecture, the exclusion covering a raw context
switch belongs to the CPU where each side executes. If a suspended context
resumes on another CPU, the runtime uses the hidden
`handoff_preemption_after_context_switch` operation to consume its old linear
proof and adopt the equivalent switch depth left on the resumed CPU. A context
running for the first time has no suspended caller, so its first-entry tail uses
the hidden `release_initial_context_preemption` operation. Context-owned
architectures keep the original token owner, start the new header enabled, and
perform neither CPU-owner transfer nor initial release.

`CpuPin` can only be created by the higher-ranked `with_cpu_pin` boundary and
cannot escape its migration guard. `ExclusiveCpu` additionally represents
excluded local IRQ/re-entry and conflicting remote access. The crate validates
those capabilities but does not itself mask interrupts.

Low-level owner code that must select CPU-owned state before constructing a
`CpuPin` can use the hidden, non-escaping `CurrentCpuArea` boundary. This path
reads the architecture CPU-area base directly without sampling the current
execution context. The caller keeps the selected CPU fixed. Mutable access also
requires IRQ, re-entry, and remote access exclusion. The runtime uses this path
to read the CPU remote handle, and the x86 platform uses it for local APIC state.

初始化后的 `CpuAreaRef` 地址标识其运行期布局。最终镜像通过 `ax-plat` 的
`CpuLocalRegisters` 绑定一个处理器寄存器实现。官方动态平台由 `someboot`
分配原始区域并启动处理器，`axplat-dyn` 验证布局后安装各个 `CpuAreaRef`。

官方入口状态由 `ax_cpu::registers::CpuEntryState` 描述，RISC-V 另有
`TaskEntryState`。`platforms/common/axplat-arch/src/entry_layout.rs` 将这些类型与 `cpu-local`
预留区的大小、对齐和指令立即数范围逐项核对，再根据实际布局生成隐藏的绝对链接符号。

官方四种架构的后端由 `axplat-arch` 选择寄存器并调用 `ax_cpu::registers`。
其中 x86 后端把预留区的字段偏移传给 GS 相对读写原语。`cpu-local` 负责核对区域
和当前执行上下文，并通过 `host-test` 提供线程局部寄存器模型。

`__AX_CPU_AREA_ARCH_STATE_OFFSET` 定位每核入口状态；RISC-V 的 `__AX_CPU_TASK_ARCH_STATE_OFFSET` 和 `__AX_CPU_TASK_CPU_BASE_OFFSET` 分别定位任务暂存区和 CPU 基址字段。入口汇编只读取链接后的立即数，不增加运行期初始化、动态重定位或恢复 TLS 之前的 Rust 回调。RISC-V 的整个预留区必须位于正的 12 位有符号立即数范围内，防止 `%lo` 截断后变为负偏移。LoongArch 的共享 scratch CSR 分配从 `ax_cpu::registers` 取得。

| Operation | Required protection |
| --- | --- |
| Atomic per-CPU scalar | Migration disabled; local IRQs may remain enabled |
| Shared `T: Sync` object | Migration disabled; object-owned synchronization |
| Local mutable object | Migration, IRQ/re-entry, and remote conflicts excluded |
| Pre-pin CPU-owner object | Migration and context switches excluded; mutable access also excludes IRQ/re-entry and remote conflicts |
| Context switch | IRQs and migration disabled; prepared/previous tokens consumed |
| Preemption safe point | IRQs disabled; runtime baton claimed before pending release |
| vCPU execution | Migration disabled; host registers restored before host Rust |
| CPU-area installation | CPU offline, traps disabled, area exclusively owned |

Licensed under Apache-2.0.
