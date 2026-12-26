<h1 align="center">axvm</h1>

<p align="center">面向 ArceOS 虚拟化形态的虚拟机资源与运行期管理组件</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/axvm.svg)](https://crates.io/crates/axvm)
[![Docs.rs](https://docs.rs/axvm/badge.svg)](https://docs.rs/axvm)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文

# 介绍

`axvm` 负责虚拟机、虚拟处理器、客户机地址空间、设备运行期和架构适配的组织。它是 TGOSKits 组件集合的一部分，可用于集成 ArceOS、Axvisor 及相关底层系统软件项目。

架构适配采用分层能力接口：通用代码只依赖所有架构都满足的统一入口，只有部分架构具备的处理器启动能力由独立接口表达，公共行为由默认方法提供，单一实现保留在具体架构路径。设备侧继续使用既有的访问、轮询、中断、生命周期和授权能力；资源需求与解析结果仍由封闭数据类型表达，不进行机械拆分。

AxVM 的公开入口只描述虚拟机能力和宿主服务。四种目标架构及“当前目标”的选择均为内部装配细节，不向调用者导出架构模块、架构专用中断函数或不同构造形式的镜像装载器。调用者通过统一的启动准备、虚拟机注册、设备直通准备和生命周期入口完成集成。

## 快速开始

### 添加依赖

在 `Cargo.toml` 中加入：

```toml
[dependencies]
axvm = "0.5.0"
```

### 检查与测试

```bash
# 代码格式化
cargo fmt --all

# 检查 AxVM 的所有目标组合
cargo xtask clippy --package axvm

# 运行可在开发主机执行的单元测试与集成测试
cargo test -p axvm --features host-test

# 生成文档
cargo doc -p axvm --no-deps
```

纯计算、解析、状态机和资源规划使用普通测试；单元测试放在对应源码末尾，跨公开入口的测试放在 `tests/` 目录。只有必须使用目标专有指令、真实中断、每处理器状态或完整宿主运行期的行为才进入内核测试或 Axvisor 虚拟开发板测试。

## 集成方式

### 直通中断配置迁移

原先调用 `AxVMConfig::add_pass_through_irq(source, trigger)` 的集成方需要改为按设备树路径选择设备。AxVM 在启动准备阶段解析中断路由。仅凭中断号和触发方式无法确定宿主控制器，当前没有按裸 IRQ 号添加路由的公开接口。批量方法 `add_pass_through_irqs()` 仅供 AxVM 内部使用。

使用 AxVisor 时，在客户机 TOML 的 `[devices]` 中填写 `passthrough`。例如，[K3 网卡配置](../../../tests/system/axvisor/board/bananapi-k3/passthrough/linux-gmac.toml) 用 `{ path = "/soc/ethernet@cac82000" }` 选择网卡，并列出板上所需的时钟、引脚等依赖。RISC-V 直通需要宿主 DTB 提供物理资源，客户机 PLIC 的中断源号须与宿主逐项一致。

下面的示例适用于显式指定直通设备路径的配置。若 `guest_type = "passthrough"` 且设备列表为空，[AxVisor 的配置构造流程](../../../kernels/axvisor/src/config.rs) 会在机器提供默认路径时补入该路径。AArch64 和 RISC-V 的[默认路径](src/machine/mod.rs)为根节点 `/`。直接集成 AxVM 时，`unresolved_host_devices()` 只转换显式路径，需要调用方自行补入默认路径才能复现这一行为。

示例假定 `guest` 是已解析的 `axvmconfig::GuestConfig`，`params` 是已填好其他字段的可变 `AxVMConfigParams`，`provider` 是 `&dyn axvm::boot::BootImageProvider`。启动准备成功后，从 `vm_config` 读取路由。

```rust
params.pass_through_devices = guest.devices.unresolved_host_devices();
params.excluded_devices = guest.devices.disabled_device_paths();
let mut vm_config = axvm::config::AxVMConfig::new(params);
let boot = axvm::boot::prepare_guest_boot(&mut vm_config, guest, provider)?;
let routes = vm_config.pass_through_irqs();
```

只读取路由的调用方可以继续使用 `pass_through_irqs()`。若原来完整解构 [`PassthroughInterrupt`](src/config.rs)，可改用 `PassthroughInterrupt { source, trigger, .. }`。新增的 `controller_trigger` 保存物理控制器的触发方式，RISC-V 还通过 `host_controller` 保存宿主 DTB 中控制器的 phandle。原来手动构造路由的代码应改为读取解析结果，避免猜测这些字段。

### 文档

- [AxVM 分层能力接口设计](../../../docs/design/axvm-capability-layering.md) —— 架构共同能力、部分能力、默认行为和设备体系边界的权威说明。
- [Axvisor 解析后设备图与客户机固件](../../../docs/design/axvisor-resolved-device-graph.md) —— 设备图、资源规划、注册事务与固件事实来源。

生成并查看 API 文档：

```bash
cargo doc --no-deps --open
```

在线文档：[docs.rs/axvm](https://docs.rs/axvm)

### VM 生命周期

- [VM 生命周期模型](docs/lifecycle.md) —— 权威生命周期模型参考（状态、转换、请求与完成语义）。
- [VM 生命周期实现者视图](docs/lifecycle-internals.md) —— 实现者视角内部细节（生命周期 × runtime
  两个维度、runtime 生命周期、不可观测状态与锁语义）。

# 贡献

1. Fork 仓库并创建分支
2. 在本地运行格式化与检查
3. 运行与该 crate 相关的测试
4. 提交 PR 并确保 CI 通过

# 许可证

本项目采用 Apache License 2.0 许可证。详情见 [LICENSE](./LICENSE)。
