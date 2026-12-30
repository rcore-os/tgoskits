# kexec 系统调用验证

## 1. 运行条件

`kexec-abi` 使用单处理器和唯一的 NVMe 根盘，冷启动命令行包含 `kexec`。从仓库根目录运行 `cargo xtask starry test qemu --arch aarch64 -c kexec-abi`，或将体系结构换为 `riscv64`。

### 1.1 镜像检查

`c/tools/make_target.py` 生成包含 `Someboot` 热入口声明的最小 ELF 和故障变体。`check_malformed_targets()` 验证错误名称和重复声明被拒绝、无效归档描述符优先于延后的重定位检查，以及替换失败时旧镜像仍可卸载。

### 1.2 切换边界

本用例通过系统调用检查权限、命名空间、标志和镜像槽，不执行合成镜像。`kexec-two-hop` 使用当前源码构建的两个真实内核验证连续接管，`kexec-its` 和 `kexec-unsupported` 使用同一套装载程序验证设备准入。
