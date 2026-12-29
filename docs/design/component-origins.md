# 组件来源

## 1. 维护方式

TGOSKits 使用单一仓库维护源码、依赖与测试。修改组件时直接提交当前目录下的文件。引入其他项目的代码时，保留原有版权声明和许可证，并在此记录来源。下表中的分支仅记录导入时的登记信息，空白项表示当时未指定分支。具体变更及历史版本以 Git 记录为准。

## 2. 导入记录

下表列出目录调整前登记的全部来源。原有独立软件包合并为模块后，现位置指向模块目录。各组件的许可证和声明仍适用于相应源码。

| 现位置 | 原始仓库 | 登记分支 |
| --- | --- | --- |
| [`kernels/arceos`](../../kernels/arceos) | [arceos-org/arceos](https://github.com/arceos-org/arceos) | dev |
| [`kernels/axvisor`](../../kernels/axvisor) | [arceos-hypervisor/axvisor](https://github.com/arceos-hypervisor/axvisor) |  |
| [`kernels/starry`](../../kernels/starry) | [Starry-OS/StarryOS](https://github.com/Starry-OS/StarryOS) |  |
| [`components/virtualization/aarch64_sysreg`](../../components/virtualization/aarch64_sysreg) | [arceos-hypervisor/aarch64_sysreg](https://github.com/arceos-hypervisor/aarch64_sysreg) |  |
| [`components/virtualization/axaddrspace`](../../components/virtualization/axaddrspace) | [arceos-hypervisor/axaddrspace](https://github.com/arceos-hypervisor/axaddrspace) |  |
| [`components/virtualization/axdevice`](../../components/virtualization/axdevice) | [arceos-hypervisor/axdevice](https://github.com/arceos-hypervisor/axdevice) |  |
| [`components/virtualization/axdevice_base`](../../components/virtualization/axdevice_base) | [arceos-hypervisor/axdevice_base](https://github.com/arceos-hypervisor/axdevice_base) |  |
| [`components/virtualization/axhvc`](../../components/virtualization/axhvc) | [arceos-hypervisor/axhvc](https://github.com/arceos-hypervisor/axhvc) |  |
| [`components/base/axklib`](../../components/base/axklib) | [arceos-hypervisor/axklib](https://github.com/arceos-hypervisor/axklib) |  |
| [`components/virtualization/axvm`](../../components/virtualization/axvm) | [arceos-hypervisor/axvm](https://github.com/arceos-hypervisor/axvm) |  |
| [`components/virtualization/axvmconfig`](../../components/virtualization/axvmconfig) | [arceos-hypervisor/axvmconfig](https://github.com/arceos-hypervisor/axvmconfig) |  |
| [`components/virtualization/x86_vlapic`](../../components/virtualization/x86_vlapic) | [arceos-hypervisor/x86_vlapic.git](https://github.com/arceos-hypervisor/x86_vlapic.git) |  |
| [`components/virtualization/arm_vgic`](../../components/virtualization/arm_vgic) | [arceos-hypervisor/arm_vgic](https://github.com/arceos-hypervisor/arm_vgic) |  |
| [`components/virtualization/riscv-h`](../../components/virtualization/riscv-h) | [arceos-hypervisor/riscv-h](https://github.com/arceos-hypervisor/riscv-h) |  |
| [`components/virtualization/riscv_vplic`](../../components/virtualization/riscv_vplic) | [arceos-hypervisor/riscv_vplic](https://github.com/arceos-hypervisor/riscv_vplic) |  |
| [`components/arch/ax-cpu`](../../components/arch/ax-cpu) | [arceos-org/ax-cpu](https://github.com/arceos-org/ax-cpu) | dev |
| [`components/base/axio`](../../components/base/axio) | [arceos-org/axio](https://github.com/arceos-org/axio) | dev2 |
| [`components/runtime/axsched`](../../components/runtime/axsched) | [arceos-org/axsched](https://github.com/arceos-org/axsched) |  |
| [`components/arch/cpumask`](../../components/arch/cpumask) | [arceos-org/cpumask](https://github.com/arceos-org/cpumask) |  |
| [`components/base/crate_interface`](../../components/base/crate_interface) | [arceos-org/crate_interface](https://github.com/arceos-org/crate_interface) |  |
| [`components/base/ctor_bare`](../../components/base/ctor_bare) | [arceos-org/ctor_bare](https://github.com/arceos-org/ctor_bare) |  |
| [`components/base/ax-lazyinit`](../../components/base/ax-lazyinit) | [arceos-org/lazyinit](https://github.com/arceos-org/lazyinit) |  |
| [`components/base/linked_list_r4l`](../../components/base/linked_list_r4l) | [arceos-org/linked_list_r4l](https://github.com/arceos-org/linked_list_r4l) |  |
| [`components/sync/percpu`](../../components/sync/percpu) | [arceos-org/percpu](https://github.com/arceos-org/percpu) | dev |
| [`components/runtime/timer_list`](../../components/runtime/timer_list) | [arceos-org/timer_list](https://github.com/arceos-org/timer_list) |  |
| [`drivers/rtc/arm_pl031`](../../drivers/rtc/arm_pl031) | [arceos-org/arm_pl031](https://github.com/arceos-org/arm_pl031) |  |
| [`drivers/intc/riscv_plic`](../../drivers/intc/riscv_plic) | [arceos-org/riscv_plic](https://github.com/arceos-org/riscv_plic) |  |
| [`components/diagnostics/axbacktrace`](../../components/diagnostics/axbacktrace) | [Starry-OS/axbacktrace](https://github.com/Starry-OS/axbacktrace) |  |
| [`components/base/axpoll`](../../components/base/axpoll) | [Starry-OS/axpoll](https://github.com/Starry-OS/axpoll) |  |
| [`components/fs/axfs-ng-vfs`](../../components/fs/axfs-ng-vfs) | [Starry-OS/axfs-ng-vfs](https://github.com/Starry-OS/axfs-ng-vfs) |  |
| [`components/fs/fatfs`](../../components/fs/fatfs) | [Starry-OS/rust-fatfs](https://github.com/Starry-OS/rust-fatfs) |  |
| [`components/fs/rsext4`](../../components/fs/rsext4) | [Starry-OS/rsext4](https://github.com/Starry-OS/rsext4) |  |
| [`components/sync/scope-local`](../../components/sync/scope-local) | [Starry-OS/scope-local](https://github.com/Starry-OS/scope-local) |  |
| [`kernels/starry/src/signal`](../../kernels/starry/src/signal) | [Starry-OS/starry-signal](https://github.com/Starry-OS/starry-signal) |  |
| [`kernels/starry/src/user_abi`](../../kernels/starry/src/user_abi) | [Starry-OS/starry-vm](https://github.com/Starry-OS/starry-vm) |  |
| [`drivers/net/fxmac_rs`](../../drivers/net/fxmac_rs) | [DeathWish5/fxmac_rs](https://github.com/DeathWish5/fxmac_rs) |  |
| [`drivers/npu/rockchip-npu`](../../drivers/npu/rockchip-npu) | [drivercraft/rknpu](https://github.com/drivercraft/rknpu) |  |
| [`drivers/soc/rockchip/rockchip-pm`](../../drivers/soc/rockchip/rockchip-pm) | [drivercraft/rockchip-pm](https://github.com/drivercraft/rockchip-pm) |  |
| [`drivers/soc/rockchip/rockchip-soc`](../../drivers/soc/rockchip/rockchip-soc) | [drivercraft/rockchip-soc](https://github.com/drivercraft/rockchip-soc) |  |
| [`drivers/firmware/arm-scmi-rs`](../../drivers/firmware/arm-scmi-rs) | [drivercraft/arm-scmi.git](https://github.com/drivercraft/arm-scmi.git) |  |
