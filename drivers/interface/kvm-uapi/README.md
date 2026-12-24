# Linux KVM 二进制接口

本包定义 Linux 64 位小端 `x86_64` `/dev/kvm`（`KVM_API_VERSION = 12`）的系统、虚拟机与虚拟处理器三级 `ioctl` 编号、运行页布局及线协议结构体，供操作系统虚拟化设备适配层与二进制接口校验复用。

## 1. 协议边界

布局依据为 Linux `include/uapi/linux/kvm.h` 与 `arch/x86/include/uapi/asm/kvm.h`（LP64）。结构体中的整数、标志位与用户空间地址均为未验证的原始协议输入，本包不包含设备状态机、用户内存拷贝、错误码映射或能力策略。

### 1.1 三级命令与变长头部

`ioctl` 模块按 `asm-generic` 规则对类型字节 `KVMIO`（`0xAE`）编码命令号，保留上游历史方向位约定（例如 `KVM_SET_IRQCHIP` 使用 `_IOR`，`KVM_REINJECT_CONTROL` 使用 `_IO`）。部分不同命令共享低 8 位序号（如 `0x67`、`0x9f`、`0xa0`、`0xa2`、`0xa3`、`0xa5`），调用方分发时必须匹配完整 32 位命令值与所属描述符层级。

`KvmCpuid2Header`、`KvmMsrsHeader`、`KvmMsrListHeader`、`KvmIrqRoutingHeader` 与 `KvmSignalMaskHeader` 仅描述变长请求的固定头部。操作系统适配层必须先拷入头部，校验条目上限并用溢出安全算术计算总字节数后，再访问尾随数组。

### 1.2 共享运行页与三页布局

`vcpu_fd` 的共享映射区约定为 `KVM_VCPU_MMAP_PAGES`（`3` 页，共 `12288` 字节）：第 `0` 页存放 `KvmRun`（`2352` 字节），第 `1` 页（`KVM_PIO_PAGE_OFFSET`）作为端口输入输出数据缓冲，第 `2` 页（`KVM_COALESCED_MMIO_PAGE_OFFSET`）预留给由 `KvmCoalescedMmioRingHeader` 与最多 `KVM_COALESCED_MMIO_MAX`（`170`）项 `KvmCoalescedMmio` 构成的合并 MMIO 环。未开启 `KVM_CAP_COALESCED_MMIO` 时第 `2` 页保持清零。

`KvmRun` 处于与用户态并发共享的映射页中，适配层不得在活跃共享映射上直接构造 `&KvmRun` 或 `&mut KvmRun` 引用，应按 `core::mem::offset_of!` 字段偏移结合 `volatile` 字节读写或拷贝快照访问。前 `KVM_RUN_USER_OWNED_HEADER_BYTES`（`8`）字节由用户态并发写入 `request_interrupt_window` 与 `immediate_exit`，内核退出回写时必须跳过该前缀。

## 2. 使用与安全约束

本包为 `#![no_std]`，限定 64 位小端目标，零 `bindgen` 或宿主 C 头文件构建依赖。

### 2.1 内存布局与零填充

所有公开结构体均采用 `#[repr(C)]` 并显式声明对齐填充字段，派生 `bytemuck::Pod` 与 `bytemuck::Zeroable`。内核构造输出结构时以零值初始化保留字段与联合体存储（如 `KvmRun::write_payload` 与 `KvmIrqchip::set_ioapic`），防止向用户态泄漏未初始化内核栈字节。

### 2.2 头文件核对与能力边界

`caps` 模块中的 `KVM_CAP_*` 仅描述上游能力编号空间，不代表内核已实现对应能力；设备层必须按实际已验证的后端能力回答 `KVM_CHECK_EXTENSION` 与 `KVM_ENABLE_CAP`。包内编译期 `const` 断言与 `tests/linux_header_abi.rs` 集成测试对全部 `ioctl` 编号、结构体尺寸、对齐及关键字段偏移进行 Linux 系统头文件对照校验。
