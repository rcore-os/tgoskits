# ax-plat

本组件定义内核向平台请求硬件操作的接口。下游选择一个内核后，通过该内核的 `platform` 模块访问接口、参数类型和实现宏。每项必需的操作由最终镜像中的一个实现者提供。

## 1. 平台如何接入

板卡工程负责启动栈、内存范围、处理器本地存储和最终链接。以 ArceOS 为例，板卡通过内核提供的宏实现平台名称查询。

```rust
use arceos::platform::{impl_extern_trait, platform::PlatformInfoIf};

struct Board;

#[impl_extern_trait]
impl PlatformInfoIf for Board {
    fn platform_name() -> &'static str {
        "static-virt"
    }
}
```

启动所需的完整实现见[独立静态平台](../../platforms/examples/static)。已知硬件布局的开发板可以直接描述资源。依赖设备树或固件发现的项目可参考[官方动态平台](../../platforms/examples/axplat-dyn)。

## 2. 能力由谁负责

平台提供启动参数、内存范围、串口、时钟和中断控制器。处理器后端提供寄存器、异常、上下文切换和页表项操作。主处理器完成硬件准备后交出 `PrimaryBoot`。启用多核时，每个从处理器分别交出 `SecondaryBoot`。

公共组件分别负责中断登记和分派、时间换算、页表和跨核失效。板卡只需要实现所选能力对应的硬件操作。各项安全前提和启动顺序见[平台契约](../../docs/docs/architecture/platform/contract.md)。
