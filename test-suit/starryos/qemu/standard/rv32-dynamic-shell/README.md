# rv32-dynamic-shell

阶段三 A-6 用例：以动态链接的 musl `/bin/sh` 执行 initramfs 中的 `/init` 脚本。

## 组成

| 路径 | 内容 |
|---|---|
| `root/init` | `#!/bin/sh` 脚本：打印 `STARRY_RV32_DYNAMIC_SH_PASSED`，随后阻塞在 `read` |
| `root/bin/sh` | BusyBox v1.38.0，ELF32 PIE、软浮点、`PT_INTERP=/lib/ld-musl-riscv32-sf.so.1` |
| `root/bin/busybox` | 与 `sh` 相同的 BusyBox 二进制 |
| `root/lib/ld-musl-riscv32-sf.so.1` | musl libc (riscv32-sf)，同时作为动态链接器 |
| `qemu-riscv32.toml` | QEMU `virt`、单 hart；成功匹配 `STARRY_RV32_DYNAMIC_SH_PASSED` |
| `host-initramfs.toml` | 以 `root/` 为 initramfs |

## 来源与版本

两个共享库与 BusyBox 取自社区 Linux 发布包
`esp32s31-linux-v0.11.0-esp32s31-flash/rootfs.squashfs`（v0.11.0）：

| 项 | 值 |
|---|---|
| BusyBox | v1.38.0 |
| musl | riscv32-sf |
| `busybox` / `sh` SHA-256 | `da945f6bddf513df25a608302f889a8ae53d0d341a0db23d4da492cc40188e75` |
| `ld-musl-riscv32-sf.so.1` SHA-256 | `26557750c6460fb57247a99b890f7ea239aacfd2cfb18842d8e90070e7f8cde7` |

许可：BusyBox 为 GPL-2.0，musl 为 MIT。

`sh` 与 `busybox` 为同一二进制副本，避免 initramfs 打包对符号链接的处理差异；
动态链接器以实际文件形式放置，不依赖 `/lib/libc.so` 符号链接。

## 运行

```bash
cargo xtask starry test qemu --arch riscv32 -c rv32-dynamic-shell
```

成功标记：`STARRY_RV32_DYNAMIC_SH_PASSED`。
`read` 使 init 保持阻塞，避免测试期间 init 退出触发内核 panic。
