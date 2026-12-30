# StarryOS `x86_64` `/dev/kvm` 嵌套虚拟化设计

## 背景与目标

StarryOS 在 `x86_64` 上缺少 `/dev/kvm` 硬件虚拟化接口，用户态 VMM（包括轻量自研 VMM 与原生 `qemu-system-x86_64 -enable-kvm`）此前只能依赖软件模拟（TCG）运行客户机。

本设计在 StarryOS 内核中实现 `x86_64` `/dev/kvm`（字符设备 `10:232`，Linux KVM API v12），依托 Intel VMX 与 EPT 在嵌套虚拟化环境下支持：

- 实模式与 32 位保护模式客户机执行（`kvm-realmode`）
- 64 位长模式客户机执行（`mini_vmm` 与 QEMU 10.2.1 `-enable-kvm -cpu host -machine pc` 启动 Linux `6.18.7-0-virt`）
- 用户态地址空间直接钉扎到 EPT 与内核态中断控制器（PIC / IOAPIC / PIT2 / per-vCPU LAPIC）

## 架构与模块划分

实现隔离在以下模块中，不修改 `virtualization/axvm` 与 `virtualization/axaddrspace`：

1. **KVM 设备与控制面（`kernels/starry/src/pseudofs/dev/kvm/`）**
   - `mod.rs` / `abi.rs`：注册 `/dev/kvm`（`10:232`），定义 Linux KVM UAPI 常量与结构体布局。
   - `vm.rs`：实现 `KvmDevice`、`KvmVmFile` 与 `KvmVcpuFile` 的 fd 生命周期及系统/VM/vCPU 三级 ioctl。
   - `percpu.rs`：按核惰性初始化 VMXON，提供当前物理核的 VMX 使能保障。
2. **用户态内存钉扎与 EPT 管理（`kernels/starry/src/mm/aspace/pin.rs`、`kvm/mem.rs`）**
   - `pin.rs` 提供 `pin_user_pages` / `pin_resident_pages` 与 `PinnedUserPage` 句柄，持有已钉扎物理页引用。
   - `mem.rs` 维护 `KvmMemorySpace`（memslot 到 EPT 页表映射）及内核控制页 `KernelControlPage`。
3. **vCPU 执行与 VM-Exit 分发（`kvm/vcpu.rs`、`kvm/decode.rs`、`kvm/cpuid_msr.rs`）**
   - `vcpu.rs` 实现 `KvmVcpu::run`、VMCS 控制域初始化、寄存器/段寄存器/MSR/XState 同步、快路径 `fast_iters` 循环与外部事件注入/重注入。
   - `decode.rs` 对 EPT violation 触发的 MMIO 访存指令解码。
   - `cpuid_msr.rs` 处理 `CPUID` 与被拦截 MSR 的读写模拟。
   - `components/arch/ax-cpu/src/arch/x86_64/virtualization/vcpu.rs` 补充 VMX 控制域访问接口。
4. **内核态中断控制器（`kvm/irqchip.rs`）**
   - 基于 `x86_vlapic` 集成 `EmulatedPic`、`EmulatedIoApic`、`EmulatedPit` 与每 vCPU `EmulatedLocalApic`，配合 `kvm-timer` 工作线程与 `VcpuIrqMailbox` 实现中断路由、MSI 投递与 `HLT` 唤醒。

## 内存所有权与 EPT 映射策略

- **直接钉扎（零复制）**：`KVM_SET_USER_MEMORY_REGION` 通过 `pin_user_pages` 对用户态虚拟地址范围逐页触发缺页并钉扎底层物理页帧，再建立 GPA -> HPA 的 EPT 映射。相比“进入前按页复制、退出后写回”，同一用户页被多个 GPA 别名映射时在同一次 `KVM_RUN` 内即可保持一致性。
- **CoW 预打破**：当用户态 VMA 具有 `READ | WRITE` 权限时，即使 memslot 以 `KVM_MEM_READONLY` 注册，也在 `pin_user_pages` 阶段以 `PageFaultFlags::WRITE` 预触发写时复制，避免后续 QEMU 对影子 ROM 等区域的写入落入共享零页而丢失。
- **TLB 失效**：每次更新 memslot 刷新 `ept_root`，并在外层 `KvmVcpu::run` 进入 VMCS 绑定后执行 `eptp.invalidate()`，避免线程跨核调度或 `fast_iters` 循环期间使用过期 EPT 缓存。

## 执行生命周期、锁边界与 MSR 隔离

- **VMX 绑定临界区**：`KvmVcpu::run` 持有 `KvmVcpu::inner` 互斥锁；进入硬件执行前通过 `PreemptIrqSaveGuard` 屏蔽当前核抢占与中断，再调用 `Vcpu::bind()` 并由 `VcpuUnbindGuard` 保证退出作用域时配对 `Vcpu::unbind()`。
- **快路径有界循环**：单次临界区内最多连续处理 `fast_iters < 128` 次无需退出用户态的 VM-Exit（如 `CPUID`、`XSETBV`、`CR` 访问、可内核处理的 `IO`、被拦截 `MSR` 读写），同时每轮检查 `KvmRun::immediate_exit` 与线程挂起信号；若需 `HltWait`，则先退出绑定临界区，释放硬件占用后再阻塞等待 `VcpuIrqMailbox::waitq`。
- **MSR 位图拦截**：`init_vmcs_controls` 明确开启 `PrimaryControls::USE_MSR_BITMAPS` 并写入 `MSR_BITMAPS_ADDR`，仅放行由 VMCS 与 `vmx.S` 原子保存恢复的段基址、系统调用及 `TSC` MSR，其余 MSR 访问统一触发 VM-Exit 并由内核模拟，防止客户机直接改写宿主硬件 MSR。

## 测试验证

- **无 VMX 的常规 CI**：
  - `Starry / QEMU x86_64 · Suites` 执行 `kvm-realmode` 的负向门控契约（断言 `/dev/kvm` 返回 `ENOENT`，输出 `KVM_NO_VMX_CONTRACT_PASSED`），并通过 `cargo xtask ktest qemu -p starry --arch x86_64` 运行 `pseudofs::dev::kvm` 下的 `axtest` 确定性单元测试（覆盖 `abi` 偏移/常量、`cpuid_msr` 白名单/canonical 检查、`decode` 真实 x86 MMIO 指令解码、`vm::check_extension` 能力矩阵、`mem::KernelControlPage` volatile 读写）。
- **具备嵌套 Intel VMX 的环境**（WSL2 `x86_64` + StarryOS `x86_64-unknown-none` `release` + `fat` LTO，及 `.github/ci/checks/starry.toml` 中的 `kvm-intel` 检查入口；注：`[profile.kvm-intel]` 要求 `required_owner = "rcore-os"` 且未启用 `allow_fork_pull_request`，故 fork PR 会跳过该任务，正向 CI 验证由合入后的组织分支或维护者侧补齐，且该检查在宿主机运行 `cargo xtask starry test qemu --arch x86_64 --test-case qemu/kvm-realmode` 并保留 `Cargo.lock` 漂移守护）：
  1. **静态检查**：`cargo fmt --check` 与 `cargo clippy --no-deps -p starry --release --target x86_64-unknown-none -- -D warnings` 全部通过（0 warnings）。
  2. **最小实模式测例**：`tests/system/starry/qemu/standard/system/devices/kvm-realmode/` 输出 `KVM_REALMODE_PASSED`。
  3. **轻量 VMM 启动 Linux**：`mini_vmm` 拉起 `6.18.7-0-virt` 内核并执行 `/init`，输出 `LINUX_VMM_GUEST_PASSED` 与 `MINI_VMM_RC=0`。
  4. **QEMU `-enable-kvm` 启动 Linux**：`qemu-system-x86_64 -enable-kvm -cpu host -machine pc`（QEMU 10.2.1）在约 `0.802s` 内拉起 `6.18.7-0-virt` 内核，输出 `LINUX_VMM_GUEST_PASSED` 与 `QEMU_KVM_MICROVM_PASSED`。

## 已知边界与后续方向

- 当前仅支持单 vCPU（`KVM_CAP_NR_VCPUS = KVM_CAP_MAX_VCPUS = 1`，`KVM_CREATE_VCPU(vcpu_id != 0)` 返回 `EINVAL`），面向 `x86_64` Intel VMX + EPT 嵌套虚拟化，尚未启用 `VMX_PREEMPTION_TIMER`。
- `KVM_SET_USER_MEMORY_REGION` 与 vCPU 硬件执行窗口通过 `active_vcpus` / `memory_updating` 原子状态互斥；`ActiveVcpuGuard` 仅覆盖 `ept_root` 读取与 VMCS `bind() -> run() -> unbind()` 窗口（不包含 `handle_captured_exit` 与 `HltWait` 等待期间），若该窗口内并发更新内存槽直接返回 `EBUSY`，防止释放仍在 EPTP 中的页表帧。
- 未实现能力（`KVM_CAP_IRQFD`、`KVM_CAP_IOEVENTFD`、`KVM_CAP_VCPU_EVENTS`、`KVM_CAP_SYNC_MMU`、`KVM_CAP_MCE`、`KVM_CAP_PIT_STATE2`）在 `KVM_CHECK_EXTENSION` 中统一返回 `0`，对应 ioctl（含 `KVM_ENABLE_CAP`、`KVM_GET_PIT2`/`KVM_SET_PIT2`、`KVM_GET_IRQCHIP`/`KVM_SET_IRQCHIP`）明确返回 `OperationNotSupported`。
- `KVM_SET_GSI_ROUTING` 复杂路由与压缩格式 XSAVE 尚未实测覆盖。
- 若上游后续统一复用公共 `kvm-uapi` crate（如 #3596）或与 #3463 协调唯一设备入口，可在不改动核心执行语义的前提下对接共享 UAPI 定义或按默认关闭的 feature 隔离。
