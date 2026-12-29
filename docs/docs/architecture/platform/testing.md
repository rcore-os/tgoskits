---
sidebar_position: 5
sidebar_label: "验证与调试"
---

# 验证与调试

先检查独立工程能否生成镜像，再用 QEMU 验证启动、任务调度和设备访问。交叉编译成功只能证明类型和链接关系成立，不能证明中断、时钟和多核启动正常。

## 1. 独立构建

从仓库根目录运行导出命令。输出目录必须不存在。导出工具按依赖关系复制选中的平台、应用、内核和本地依赖，保留目标描述文件和独立的构建入口。ArceOS 默认导出 Hello World；指定其他应用时，从 `apps/arceos/runner` 导出仅含所选应用的工程。

```bash
cargo xtask platform export --platform axplat-dyn --kernel arceos --output /tmp/platform-arceos
cargo xtask platform export --kernel arceos --package arceos-thread-test --output /tmp/platform-threads
cargo xtask platform export --kernel starry --output /tmp/platform-starry
cargo xtask platform export --kernel axvisor --output /tmp/platform-axvisor
```

以下命令分别进入导出的目录构建 AArch64 镜像。每个目录有独立的工作区和构建工具。

```bash
(cd /tmp/platform-arceos && cargo xtask arceos build --arch aarch64 -p arceos-helloworld)
(cd /tmp/platform-threads && cargo xtask arceos build --arch aarch64 -p arceos-thread-test)
(cd /tmp/platform-starry && cargo xtask starry build --arch aarch64)
(cd /tmp/platform-axvisor && cargo xtask axvisor build --arch aarch64)
```

固定硬件平台可从 `platforms/static-virt` 的独立清单开始。先确认依赖树中没有动态平台、设备树解析器或固件发现组件，再按该目录的说明验证定时器、任务切换和异常返回。启用分页后还要检查页表切换及失效操作。

## 2. QEMU 验证

在原工作区中运行以下命令，分别验证应用入口、C 链接、处理器间中断和首进程。

```bash
cargo xtask arceos qemu --arch aarch64 --package arceos-helloworld
cargo xtask arceos qemu --arch aarch64 --package arceos-thread-test
cargo xtask arceos test qemu --arch aarch64 --test-group c
cargo xtask arceos test qemu --arch aarch64 --test-group rust --test-case task-ipi
cargo xtask starry test qemu --arch aarch64 --test-case qemu/host-initramfs
cargo xtask starry test qemu --arch aarch64 --test-case qemu/minimal/host-initramfs-minimal
```

Starry 两条命令都从内存盘运行 `/init`。精简配置的首进程应输出 `STARRY_INITRAMFS_MINIMAL_PASSED`，证明归档可读、本地套接字可用，外部网络和选定外设已关闭。

验证 Axvisor 从文件系统启动客户机时，可以在构建配置中关闭默认功能。以下命令需要预设对应的客户机内核和 Alpine 根文件系统镜像。

```bash
mkdir -p target
printf 'no_default_features = true\n' > target/axvisor-no-web.toml
cargo xtask axvisor qemu --preset qemu-aarch64 \
  --config target/axvisor-no-web.toml \
  --vmconfig platforms/axplat-dyn/boards/qemu-aarch64/axvisor/guests/linux-virtio-blk-fs.toml
```

在客户机中执行 `uname -m` 和 `cat /etc/alpine-release`，确认客户机能从虚拟块设备读取根文件系统。宿主机进入管理命令行只证明宿主启动完成。

## 3. 常见失败信号

| 现象 | 优先检查 |
| --- | --- |
| 链接时出现重复的 `__trait_ffi_` 符号 | 同一接口是否同时绑定了两个平台实现 |
| 没有串口输出 | 入口符号、早期控制台、地址转换和重定位范围 |
| 清零 BSS 后崩溃 | 链接脚本、段地址、启动栈和保留内存范围 |
| 启用定时器后卡住 | 中断编号、确认顺序和单次定时器重新编程 |
| 找不到设备 | 设备树、ACPI 或 PCI 枚举是否已注册，静态平台是否已发布设备 |
| 中断处理程序未执行 | 中断来源、中断域、使能、处理器亲和性和中断结束通知 |

## 4. 调试建议

- 沿固件入口、退出 UEFI 启动服务、启用内存管理单元、平台回调、`init_early()` 和 `init_later()` 找到最后一个可靠输出点。
- 早期启动优先用物理地址标记或最小串口输出。检查最终镜像的符号、段布局及运行时地址。
- 临时调试可给 QEMU 加上 `-d int,cpu_reset,guest_errors` 或使用 GDB 远程调试，提交前移除临时参数。
