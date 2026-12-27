# StarryOS 的 RISC-V 用户向量上下文

## 目标与边界

Ubuntu 26.04.1 的 RISC-V 桌面镜像在启动 init 时执行 `vsetivli zero,2,e64,m1,ta,ma`。在 QEMU `rva23s64` 上，原先的用户态返回路径关闭了向量状态，首条指令就会引发非法指令异常。用 `riscv-thead-mae` 同时打开厂商页表行为会改变平台契约，单独打开 VS 又会让进程读到上一个任务的寄存器。

[光盘构建配置](../../scripts/images/kernels/riscv64.toml)通过 `starry-kernel/riscv-vector` 选择标准向量支持。目标是同构、VLEN 为 128 位的 QEMU，内核仍按 riscv64gc 编译。其他镜像默认不扩大上下文。没有可用的标准向量扩展或寄存器宽度不匹配时，保持用户 VS 关闭，不执行整组传输。该方案不覆盖异构向量宽度迁移，也不承诺 Linux 的向量 ptrace 接口或可变长信号帧 ABI。

## 状态所有权与切换

[UserContext](../../components/axcpu/src/arch/riscv64/uspace.rs) 在通用寄存器之后保存 32 个向量寄存器及 vstart、vl、vtype 和 vcsr。每份上下文增加 544 字节，不含指针。新程序的寄存器清零，vl 为零，vtype 置 vill。fork 复制独立的寄存器值，exec 使用全新上下文。信号帧保留一份副本，返回时只从其中读取向量值，不能从用户栈恢复 sstatus 或内核地址。

向量传输位于关中断的用户态入口与陷阱返回之间。在进入前检查当前 hart 的 vlenb，恢复向量寄存器后才交给用户代码。陷阱返回时先保存向量，再关闭内核 VS，最后分派中断或系统调用。这样调度器不需要携带指向用户寄存器的活动指针。整组传输复用[向量汇编](../../components/axcpu/src/arch/riscv64/entry/vector.S)，在传输前清除 vstart，传输结束后才恢复用户控制字段。代价是每次往返都探测并复制向量状态，后续优化需要独立测量。

## 用户态缓存块清零

GNOME Shell 还会直接执行 `cbo.zero`。标准 V 状态和缓存块操作由不同的 CSR 控制。光盘配置单独选择 `riscv-zicboz`，参照 [Linux 的每核初始化](https://github.com/torvalds/linux/blob/v6.12/arch/riscv/kernel/cpufeature.c#L865-L871)，在每个 hart 安装陷阱入口之后探测 senvcfg。可访问时仅置 CBZE，保持其他控制位不变。没有该 CSR 的平台跳过写入。硬件和上层固件仍须支持 Zicboz。用对齐的 64 字节非零缓冲区检查 QEMU 的清零结果。

## 验收与回滚

在相同的 QEMU CPU 上先用最小 init 验证向量运算、信号处理程序改写寄存器后返回、fork 继承以及子进程改写后父进程仍持有原值。再通过 `cargo xtask images starry build --arch riscv64 --rootfs ubuntu` 构建，检查串口、登录页和终端。若出现异常，移除光盘配置中的可选特性并重建即可恢复原来的上下文布局。合入前需要体系结构维护者审查寄存器布局、信号路径和中断边界。
