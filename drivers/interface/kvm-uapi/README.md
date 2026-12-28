# Linux KVM 二进制接口

本包定义 Linux 64 位小端 `x86_64` `/dev/kvm`（`KVM_API_VERSION = 12`）的系统、虚拟机与虚拟处理器三级 `ioctl` 编号、运行页线协议布局及结构体定义，供操作系统虚拟化设备适配层与二进制接口校验复用。

## 1. 协议边界

布局参考基线固定为上游 Linux `v6.12` 标签的 `include/uapi/linux/kvm.h`、`arch/x86/include/uapi/asm/kvm.h` 与 `include/uapi/linux/major.h`（LP64）。结构体中的整数、标志位与用户空间地址均为未验证的原始协议输入，本包不包含设备状态机、共享页访问实现、用户内存拷贝、错误码映射或能力策略。

### 1.1 三级命令与变长头部

`ioctl` 模块按 `asm-generic` 规则对类型字节 `KVMIO`（`0xAE`）编码命令号，保留上游历史方向位约定（例如 `KVM_SET_IRQCHIP` 使用 `_IOR`，`KVM_REINJECT_CONTROL` 使用 `_IO`）。部分不同命令共享低 8 位序号（如 `0x67`、`0x9f`、`0xa0`、`0xa2`、`0xa3`、`0xa5`），调用方分发时必须匹配完整 32 位命令值与所属描述符层级。

`KvmCpuid2Header`、`KvmMsrsHeader`、`KvmMsrListHeader`、`KvmIrqRoutingHeader` 与 `KvmSignalMaskHeader` 仅描述变长请求的固定头部。操作系统适配层必须先将头部拷入内核私有缓冲，校验条目上限并用溢出安全算术计算总字节数后，再读取尾随数组。

### 1.2 共享运行区与阶段所有权

用户态通过系统级 `KVM_GET_VCPU_MMAP_SIZE` 动态查询单个 `vcpu_fd` 共享映射区的字节长度，本包不将具体映射页数硬编码为协议常量，也不内置 `RunArea` 类型。在该映射区内，第 `0` 页存放 `KvmRun`（`2352` 字节）；当设备层暴露对应附加页时，`KVM_PIO_PAGE_OFFSET`（第 `1` 页）用作端口输入输出数据缓冲，`KVM_COALESCED_MMIO_PAGE_OFFSET`（第 `2` 页）用作由 `KvmCoalescedMmioRingHeader` 与最多 `KVM_COALESCED_MMIO_MAX`（`170`）项 `KvmCoalescedMmio` 构成的合并内存映射输入输出环形队列。实际映射页数、能力开关与单份共享运行区对象（例如 StarryOS 唯一 `/dev/kvm` 设备入口在交付项 E 约定的 3 页 `RunArea` 及其并发回归测试）均由设备适配层独立拥有。

`vcpu_fd` 映射页在运行期仍可被其他用户线程并发读写。适配层严禁在活跃共享映射上构造 `&KvmRun` 或 `&mut KvmRun` 引用；单独使用 `read_volatile`、`write_volatile` 或整块字节拷贝既不提供 Rust 并发内存模型下的原子同步保证，也不能构成跨字段一致快照。共享页各区域的所有权随 `KVM_RUN` 执行阶段切换，不可简化为跳过固定头部前缀。

| 执行阶段 | 活跃字段范围 | 适配层同步与校验边界 |
| --- | --- | --- |
| 入口采样及校验 | `immediate_exit`、`request_interrupt_window`、协商 `KVM_CAP_SYNC_REGS` 时的 `kvm_valid_regs` 与 `kvm_dirty_regs` | 支持 `KVM_CAP_IMMEDIATE_EXIT` 时，于 `KVM_RUN` 入口经满足宿主共享内存前置条件的原子同步原语按偏移采样一次 `immediate_exit`（非零仅标记阻止后续继续执行客户机指令，此处不提前返回；协议不承诺仅靠异步写该字节即可踢出已在客户机内运行的虚拟处理器，打断活跃运行仍依赖宿主信号投递，内部重入点的额外采样属设备层可选策略，且全程禁止构造共享引用）。同时将 `request_interrupt_window` 及协商开启时的 `kvm_valid_regs`、`kvm_dirty_regs` 拷入内核私有缓冲并优先校验掩码：`kvm_valid_regs` 与 `kvm_dirty_regs` 任一含 `KVM_SYNC_X86_VALID_FIELDS` 之外未知位时直接返回 `-EINVAL` |
| 脏寄存器消费及适用的 `cr8` 处理 | `kvm_dirty_regs` 置位组对应的 `sync_regs`（`regs`、`sregs`、`events`）、共享页中的 `kvm_dirty_regs`、未启用内核态本地高级可编程中断控制器时的 `cr8` | 当已校验的私有 `kvm_dirty_regs` 非零时，将对应 `sync_regs` 子结构拷入内核私有缓冲完成防竞争校验并加载至虚拟处理器，随后清除共享页 `kvm_dirty_regs` 中已成功消费的位（不做无差别整段覆盖），防止后续 `KVM_RUN` 重复应用陈旧状态；未启用内核态本地高级可编程中断控制器时，同时读取 `cr8` 更新客户机任务优先级寄存器 |
| 补全上一轮待完成操作 | 待完成读操作对应的 `KVM_PIO_PAGE_OFFSET` 数据区（`KVM_EXIT_IO_IN` 时 `data_offset` 所指的 `size * count` 字节）或 `KvmExitMmio::data[..len]`（读方向 `KVM_EXIT_MMIO`，`len` 为 `1..=8` 的单次分片有效字节数） | 是否存在待完成操作必须由设备层保存的运行态状态决定，严禁用共享页中用户态可改写的 `exit_reason` 推断；仅读补全需要从共享区对应缓冲拷入输入字节并在私有副本上完成边界校验，写补全不再重读共享数据区，挂起操作仅消费补全一次 |
| 判断是否允许继续执行 | 无新增共享页读取（依据前序阶段私有状态与入口采样的 `immediate_exit` 判定） | 若待完成操作补全产生更早的错误或立即产出下一段需要用户态处理的退出（如多段端口输入输出），直接转入局部写回并返回该错误或新退出；仅当无更早错误或新退出需要返回时检查入口采样的 `immediate_exit`，非零则阻止继续执行客户机指令并转入 `-EINTR` 返回路径，为零则进入客户机执行 |
| 按实际返回路径局部写回 | 用户态退出时的 `exit_reason`、当前有效 `exit_payload` 字节与 `KVM_EXIT_IO_OUT` 输出字节；公共返回出口的 `ready_for_interrupt_injection`、`if_flag`、`flags`、`cr8`、`apic_base`；协商 `KVM_CAP_SYNC_REGS` 时由入口 `kvm_valid_regs` 请求的 `sync_regs` 子结构 | 按本次实际返回路径（新用户态退出、补全产出的下一段退出、或 `-EINTR` 返回）仅局部回写该路径下由内核产出的字段；即使入口 `kvm_dirty_regs` 为 `0`，只要入口已校验的 `kvm_valid_regs` 请求了对应 `KVM_SYNC_X86_*` 寄存器组，公共返回出口仍回填相应 `sync_regs` 子结构，且不得盲目覆盖 `request_interrupt_window`、`immediate_exit`、`kvm_valid_regs` 或未接管的缓冲区 |

上表界定了本包与设备适配层之间的安全契约：本包仅提供 `KvmRun` 线协议布局与偏移基准，具体的共享内存同步原语、阶段状态机与并发回归测试由设备适配层的共享运行区实现负责。

## 2. 使用与安全约束

本包为 `#![no_std]`，限定 64 位小端目标，生产构建不依赖 `bindgen` 或宿主 C 头文件。

### 2.1 私有快照与零填充

所有公开结构体均采用 `#[repr(C)]` 并显式声明对齐填充字段，派生 `bytemuck::Pod` 与 `bytemuck::Zeroable`。`KvmRun::write_payload`、`KvmRun::read_payload`、`KvmRun::read_sync_regs` 与 `KvmRun::write_sync_regs` 仅用于在内核私有 `KvmRun` 值或局部缓冲区上编解码载荷，并在写入时清零未使用的联合体尾部字节，防止向用户态泄漏未初始化内核栈内存。所有线协议结构体的 `Default` 实现（含 `KvmFpu`）均返回全零字节，处理器架构复位初值由虚拟化运行态初始化策略负责。

### 2.2 参考基线与能力边界

`caps` 模块中的 `KVM_CAP_*` 仅描述上游能力编号空间，不代表内核已实现对应能力；设备层必须按实际已验证的后端能力回答 `KVM_CHECK_EXTENSION` 与 `KVM_ENABLE_CAP`。除 `KVM_DEV_MAJOR`（对应 `<linux/major.h>` 的 `MISC_MAJOR = 10`）与 `KVM_DEV_MINOR`（对应 Linux `Documentation/admin-guide/devices.txt` 分配给 `/dev/kvm` 的次设备号 `232`）两项设备号派生常量外，其余公开常量均直接来自上游 `<linux/kvm.h>` 与 `<asm/kvm.h>`，且本包导出的全部符号在 Linux `v5.19` 至 `v6.12` 之间二进制保持冻结不变。包内编译期 `const` 断言与 `tests/linux_header_abi.rs` 集成测试覆盖全部公开结构体、全部公开语义字段与全部公共常量，并在 `x86_64` Linux 宿主（要求系统头文件版本不低于 `5.19`）上强制编译执行 C11 头文件探针并输出可观察核验摘要，缺头文件或编译器时直接失败而不静默跳过。
