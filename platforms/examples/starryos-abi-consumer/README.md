# StarryOS 用户执行接口的独立消费示例

这是独立的 Cargo 工作区，唯一直接依赖是 `starryos`。`run_user_image` 从已准备的用户任务调用运行时，将体系结构提供的寄存器映像绑定到当前调度上下文，再经统一检查进入用户态。`deliver_signal` 将信号帧的构造和恢复交给外部提供者。关闭示例的默认功能时，只编译 StarryOS 的通用用户执行接口。

默认配置使用 `starryos/linux`，并编译 `start` 和 `ExampleContext`。前者为 StarryOS 注册外部系统调用处理器，后者使用数组实现寄存器和内存访问接口，让同一个处理器也能接收外部提供的上下文。

从 TGOSKits 根目录执行编译检查。

```bash
cargo check --manifest-path platforms/examples/starryos-abi-consumer/Cargo.toml --target x86_64-unknown-none
cargo check --manifest-path platforms/examples/starryos-abi-consumer/Cargo.toml --target x86_64-unknown-none --no-default-features
```

示例验证公开接口和依赖边界。硬件启动、地址转换和异常返回由实际平台提供，用户态入口要求实现 `UserRegisterImage` 并安装运行时所需的处理器接口。
