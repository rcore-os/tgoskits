---
name: arch-platform-porting
description: 为 ArceOS、Starry、Axvisor、someboot、动态统一可扩展固件接口平台启动、对称多处理启动、QEMU 启动配置、目标 JSON 文件、axbuild 体系结构映射、axcpu 陷阱与上下文代码、axplat-dyn、somehal，以及 LoongArch、x86、AArch64 或 RISC-V 平台调通工作新增、适配、调试或审查支持。
---

# 体系结构与平台移植

新增或修复体系结构、把 QEMU 用例切换到动态统一可扩展固件接口平台启动、为 someboot 启用对称多处理、调试早期启动挂起，或在新体系结构与平台路径上验证 ArceOS、Starry 或 Axvisor 时使用本技能。

## 审查时按问题查阅

从构建产物追到固件交接、启动核和次级核。区分静态声明与固件实际提供的数据，检查地址、结构长度、版本、拓扑、资源归属及失败后的状态。能用代码证据解释时直接判断。遇到不熟悉的概念、项目特有约束或不能排除的反例，只读相关章节。审查权限和验证方式由审查入口决定。

- [平台装配与内核边界、设备树身份与早期控制台](references/platform.md)
- [移植检查清单](references/porting.md)
- [someboot、容量和多核启动](references/startup.md)
- [验证层级与调试](references/validation.md)
- [完成条件与平台约束](references/completion.md)

## 设计、实施与验证

执行非审查任务时先读上述各篇，沿用以下适用规则。

Starry 发行版调试涉及串口登录、交互日志或从串口启动 Wayland 应用时，读取[串口与图形会话](references/starry-serial-console.md)，先区分控制台、登录服务和实际图形会话。

任务涉及早期启动、陷阱向量、内存管理单元、对称多处理、退出统一可扩展固件接口启动服务或 Axvisor LoongArch 虚拟化扩展 QEMU 时，完整读取 `references/boot-debugging.md`。
