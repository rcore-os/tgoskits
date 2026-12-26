---
sidebar_position: 5
sidebar_label: "验证与调试"
---

# 验证与调试

平台层改动会影响启动、内存、IRQ、timer、console 和设备发现。验证应从最小编译检查开始，再逐步到 QEMU 或板卡 bring-up。

## 1. 独立构建

从仓库根目录运行导出命令。输出目录必须不存在。导出工具按依赖关系复制选中的平台、应用、内核和本地依赖，保留目标描述文件和独立的构建入口。三个示例分别使用自己的目录。

```bash
cargo xtask platform export --platform axplat-dyn --kernel arceos --package arceos-helloworld --output /tmp/platform-arceos
cargo xtask platform export --kernel starryos --output /tmp/platform-starry
cargo xtask platform export --kernel axvisor --output /tmp/platform-axvisor
```

进入各自输出目录，使用对应的 `cargo xtask arceos build`、`cargo xtask starry build` 或 `cargo xtask axvisor build`。外部静态平台使用 `platforms/examples/static` 的独立清单。即使只运行一个处理器，也要覆盖定时器中断、任务调度和异常返回。

## 2. QEMU 验证

动态平台路径优先使用 `cargo xtask`：

```bash
cargo xtask arceos test qemu --arch aarch64
cargo xtask starry test qemu --arch riscv64
cargo xtask axvisor test qemu --arch x86_64
```

外部平台只有在补齐启动入口、链接脚本、console、timer、内存和 IRQ 后，才应宣称可启动 QEMU。

## 常见失败信号

| 现象 | 优先检查 |
| --- | --- |
| 链接重复 `__*If_*` 符号 | 是否同时链接了两个 `ax-plat` 实现 crate |
| 没有任何串口输出 | 入口符号、早期 console、地址转换、重定位窗口 |
| 清 BSS 后崩溃 | linker script、段地址、boot stack、保留内存范围 |
| 开 timer 后卡住 | timer IRQ 编号、ACK/EOI、one-shot 重编程顺序 |
| 设备找不到 | FDT/ACPI/PCI probe 是否注册，Static probe 是否执行 |
| IRQ handler 不触发 | IRQ source resolver、domain、enable、affinity、controller EOI |

## 调试建议

- 先确认最后一个可靠输出点：固件入口、退出 UEFI、开启 MMU、进入 `ax_plat::call_main()`、`init_early()`、`init_later()`。
- 早期启动问题优先用物理地址标记或最小串口输出，不要依赖完整日志系统。
- 检查最终链接镜像的符号和段布局，确认运行时地址而不只是编译期地址。
- QEMU 可加 `-d int,cpu_reset,guest_errors` 或 debug stub，但临时调试参数不要留在提交中。
