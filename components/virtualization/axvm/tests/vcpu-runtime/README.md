# vCPU 运行时测试

`axvm` 的 [vcpu_runtime](../vcpu_runtime.rs) 在每个目标架构上启动一次双核 QEMU。AArch64 验证定向中断与客户机生命周期，RISC-V 验证远程地址转换缓存失效、异常转交和 PLIC 物理中断直通。两者都需要宿主内核实际执行虚拟化操作。

## 1. 架构配置

每个架构目录用 `build.toml` 选择宿主目标和特性，用 `qemu.toml` 指定机器与超时。运行器从同一目录读取 `host-initramfs.toml`，仅在存在 `guest-builds.toml` 时准备外部客户机资源。

### 1.1 AArch64

[aarch64](aarch64/) 使用 GICv3 和两个宿主 CPU，超时为 900 秒。`guest-builds.toml` 的 `host_prepare` 调用 [Zephyr 客户机准备脚本](../guests/virq/prepare.py)，将镜像、`vm.toml` 和测试数据写入 `<target>/axbuild/axvm/vcpu-runtime`。宿主从内存根读取以下文件。

| 路径 | 用途 |
| --- | --- |
| `/guest/builtin/configs/vm-2.toml` | 引用打包到 `/guest/builtin/images` 的双 vCPU 客户机镜像 |
| `/tests/vcpu-runtime.toml` | 保存从 ELF 读取的入口和邮箱地址，供宿主核对启动地址、投递计数与挂起次数 |

[定向中断测试](aarch64/mod.rs) 分别使用 Fair 和 FIFO(80) 调度策略，通过 `VmHandle::interrupt_port` 向指定 vCPU 投递中断，检查另一个 vCPU 保持挂起。复位后，测试使用新 `RunId` 获取端口并再次验证。[生命周期测试](../../src/control/lifecycle/tests.rs) 在同一次启动中检查客户机复位或启动失败后执行任务停止，仍可能被 DMA 访问的内存继续保留。

### 1.2 RISC-V

[riscv64](riscv64/) 启用 `sstc` 和 QEMU 的 H 扩展，超时为 120 秒。[RFENCE 测试](../../src/arch/riscv64/rfence/hardware_tests.rs)和[PLIC 测试](../../src/arch/riscv64/irq/hardware_tests.rs)使用[同一个客户机夹具](../../src/arch/riscv64/hardware_guest.rs)装载汇编指令，因此 `vm_configs = []`，无需构建 Zephyr。

一个宿主 CPU 缓存旧的 VS 阶段地址转换，另一个 CPU 发起远程刷新。测试检查调用返回后旧映射已失效。另一个用例运行 [Legacy SBI 客户机代码](../../src/arch/riscv64/rfence/legacy_fault.S)，检查读取 hart 掩码发生的异常能否正确转交给客户机，并指向发起调用的 `ecall`。

PLIC 用例从宿主设备树读取 Goldfish RTC 寄存器和中断来源，从宿主 phandle 确认物理 PLIC。宿主独占空闲闹钟并建立临时设备映射，仅将中断交给客户机。[VS 客户机](../../src/arch/riscv64/irq/plic_guest.S)使用硬件线程编号 8，实际运行在宿主 CPU 0。它等待外部中断，读取虚拟 PLIC 的监管者上下文并核对来源。第一轮在 EOI 后再次触发，第二轮在 EOI 前排入下一次请求。每轮都保留第二次认领到停机，检查停机成功和同一虚拟机的重新启动。结束后关闭闹钟、销毁虚拟机并撤销临时映射。同一轮启动还验证 DBCN 控制台缓冲区的释放。物理设备直通的停机和 DMA 隔离另由 [Axvisor 用例](../../../../../tests/system/axvisor/qemu/riscv64/aplic-passthrough/)验证。

## 2. 运行与判定

在仓库根目录按目标架构运行对应命令。AArch64 的客户机构建依赖见 [Zephyr 客户机说明](../guests/virq/README.md)。

```sh
cargo xtask ktest qemu -p axvm --test vcpu_runtime --arch aarch64 \
  --config components/virtualization/axvm/tests/vcpu-runtime/aarch64/build.toml \
  --qemu-config components/virtualization/axvm/tests/vcpu-runtime/aarch64/qemu.toml

cargo xtask ktest qemu -p axvm --test vcpu_runtime --arch riscv64 \
  --config components/virtualization/axvm/tests/vcpu-runtime/riscv64/build.toml \
  --qemu-config components/virtualization/axvm/tests/vcpu-runtime/riscv64/qemu.toml
```

[CI 配置](../../../../../scripts/jenkins/checks/test-suit/axvisor/qemu.toml) 按架构分别登记这两组路径。运行器检查 `AXTEST_CASE` 和 `AXTEST_SUMMARY`，要求至少一个用例通过、没有失败，并收到 `AXTEST_SUITE_OK`。
