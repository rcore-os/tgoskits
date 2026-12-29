---
sidebar_position: 1
sidebar_label: "ArceOS"
title: "ArceOS 快速上手"
---

# ArceOS 快速上手

完成[环境准备](./overview)后，在仓库根目录启动 ArceOS。首次验证可以显式传入 `--target` 运行 Hello World。需要反复修改和使用同一组构建参数时，先用 `defconfig` 导出配置。

## 1. QEMU 快速启动

`prepare_arceos_qemu_request()` 根据本次参数和最近一次的配置选择确定要构建哪个应用。快照 `tmp/axbuild/.arceos.toml` 记录最近一次成功解析的应用、目标以及配置文件路径。下面几种调用展示它何时参与解析。

| 调用场景 | 应用与配置选择 |
| --- | --- |
| 新检出，直接运行 `cargo xtask arceos qemu` | 选用默认 AArch64 目标和内置 Hello 预设。 |
| 已有快照，直接运行 `cargo xtask arceos qemu` | 恢复快照中的应用和目标。若快照来自 `defconfig`，还会重新读取导出的 TOML。 |
| 只传 `--target` | 跳过旧快照的继承，为指定目标选用内置 Hello 预设。 |
| 只传 `--package` | 跳过旧快照的继承，在默认 AArch64 目标上构建指定应用。 |
| 同时传 `--package` 和 `--target` | 使用本次指定的应用和目标。例如第 2 节的 Shell 启动命令。 |

也可以用 `--preset` 选内置预设，或用 `--config` 指定构建 TOML。传入 `--package`、`--target`、`--arch`、`--preset` 或 `--config` 中任一参数都会跳过旧快照的继承。通常 `qemu` 会把本次选择写回快照。下面四条命令可任选一条运行，都会在串口打印 `Hello, world!`，随后示例结束并返回终端。若在生成 FAT32 镜像时提示缺少 `mkfs.fat`，请安装 `dosfstools`，或使用[预构建容器](./overview)。

### 1.1 RISC-V 64

`qemu-riscv64` 使用 `riscv64gc-unknown-none-elf` target 和 QEMU virt 平台。

```bash
cargo xtask arceos qemu --target riscv64gc-unknown-none-elf
```

### 1.2 AArch64

`qemu-aarch64` 使用 `aarch64-unknown-none-softfloat` target 和 QEMU virt 平台。

```bash
cargo xtask arceos qemu --target aarch64-unknown-none-softfloat
```

### 1.3 x86_64

`qemu-x86_64` 使用 `x86_64-unknown-none` target 和 PC 类 QEMU 平台配置。

```bash
cargo xtask arceos qemu --target x86_64-unknown-none
```

### 1.4 LoongArch64

`qemu-loongarch64` 使用 `loongarch64-unknown-none-softfloat` target，运行环境需要提供 `qemu-system-loongarch64`。

```bash
cargo xtask arceos qemu --target loongarch64-unknown-none-softfloat
```

### 1.5 保存默认配置

需要反复使用同一组目标和编译选项时，可以选一个预设，由 `write_defconfig()` 把预设展开为可编辑的 TOML，并让快照指向该文件。以 RISC-V 为例，先列出预设，再保存 `qemu-riscv64`。

```bash
cargo xtask arceos config ls
cargo xtask arceos defconfig qemu-riscv64
```

`config ls` 的输出应包含 `qemu-riscv64` 及其板卡 ID 和 target。`defconfig` 成功后会打印 `Generated …/tmp/axbuild/config/arceos-helloworld/build-riscv64gc-unknown-none-elf.toml for preset qemu-riscv64`，此时可以编辑该 TOML，再启动 QEMU。

```bash
cargo xtask arceos qemu
```

无选择参数的 `qemu` 会读取已保存的配置，按默认应用启动时应看到 `Hello, world!`。切换长期使用的配置时，重新运行 `defconfig` 并传入新预设名。只想快速验证另一个目标时，前面的 `qemu --target` 命令可以直接运行，省去导出 TOML 的步骤，但会把最近一次的选择更新为新目标。

## 2. 常用包

`--package` 选择 `apps/arceos/` 下要构建或运行的示例包。用 `--target` 或 `--arch` 指明架构，就可以把命令交给使用不同本地配置的读者运行。

| 包名 | 功能 |
|------|------|
| `arceos-helloworld` | 最小 Hello World |
| `arceos-httpserver` | QEMU 下的 HTTP 服务应用启动检查 |
| `arceos-httpclient` | HTTP 客户端 |
| `arceos-shell` | 交互式 Shell |

### 2.1 启动示例与退出 QEMU

HTTP 服务示例在 ArceOS 模式下打印 `HTTP server smoke test ready` 后结束。Shell 示例会显示 `arceos:/$` 提示符，可以输入 `ls` 验证根文件系统。两个示例分别使用 RISC-V 和 AArch64。

```bash
# HTTP 服务启动检查
cargo xtask arceos qemu --package arceos-httpserver --target riscv64gc-unknown-none-elf

# 文件系统 Shell
cargo xtask arceos qemu --package arceos-shell --target aarch64-unknown-none-softfloat
```

Shell 持续运行时，按下 `Ctrl+A`，松开后按 `x`，即可退出 QEMU 并返回终端。`Ctrl+A` 后按 `h` 查看快捷键，按 `c` 在串口和 QEMU monitor 之间切换。这些按键适用于默认模板的 `-serial mon:stdio`。[QEMU 串口快捷键](https://www.qemu.org/docs/master/system/mux-chardev.html)

### 2.2 运行 HTTP 客户端

`arceos-httpclient` 默认向 `10.0.2.2:18080` 发送 HTTP 请求。这个地址通过默认 QEMU 用户态网络访问运行 QEMU 的环境中的 `127.0.0.1:18080`。默认 QEMU 模板只提供网络设备和网络后端。应用的 RISC-V 专用模板还声明了 `[host_http_server]`，`start_qemu_host_http_server()` 会在启动 QEMU 前按此配置监听端口。

```bash
cargo xtask arceos qemu --package arceos-httpclient --arch riscv64 \
  --qemu-config apps/arceos/httpclient/qemu-riscv64.toml
```

成功时串口会输出 HTTP 响应和 `HTTP client tests run OK!`。若启动前提示端口绑定失败，确认 `18080` 没有被其他进程占用。

如果要沿用默认 QEMU 模板，例如验证其他架构，在运行 QEMU 的同一宿主环境中另开一个终端，先启动监听服务。若 QEMU 在容器中运行，可从宿主机用 `docker ps` 找到容器，再用 `docker exec -it <容器名> bash` 在同一个容器里打开第二个终端。

```bash
http_demo_dir=$(mktemp -d)
printf 'ArceOS HTTP demo\n' > "$http_demo_dir/index.html"
python3 -m http.server 18080 --bind 127.0.0.1 --directory "$http_demo_dir"
```

看到 `Serving HTTP on 127.0.0.1 port 18080` 后，在运行 QEMU 的终端执行下面的命令。`--arch` 可换为 `aarch64`、`x86_64` 或 `loongarch64`，各架构继续使用自己的默认启动模板。

```bash
cargo xtask arceos qemu --package arceos-httpclient --arch riscv64
```

若客户机已经打印目标地址，随后出现 `Connection refused (os error 111)`，先确认 `127.0.0.1:18080` 的服务仍在运行，并且与 QEMU 共用网络命名空间。确认客户机输出成功标记后，可在服务终端按 `Ctrl+C` 停止 Python 服务。

### 2.3 仅构建

改动应用或编译选项后，可以先用 `build` 检查编译和链接，或取得供后续检查的 ELF。它无需启动 QEMU，适合在启动前检查产物或准备交给其他运行环境。

```bash
cargo xtask arceos build --package arceos-helloworld --target riscv64gc-unknown-none-elf
```

构建成功后，`[axbuild] cargo build elf=…` 会给出 ELF 路径。要检查应用是否能启动，再运行第 1 节的 QEMU 命令。

## 3. 测试入口

ArceOS 测试入口使用 `--test-group rust` 或 `--test-group c` 选择测试组，并通过 `--test-case` 进一步筛选单个用例。显式指定测试组可以避免当前板卡 `defconfig` 影响 QEMU 测试目录发现。

```bash
# Rust 测试组
cargo xtask arceos test qemu --target riscv64gc-unknown-none-elf --test-group rust

# C 测试组
cargo xtask arceos test qemu --target riscv64gc-unknown-none-elf --test-group c

# 指定单个 Rust 测试用例
cargo xtask arceos test qemu --target aarch64-unknown-none-softfloat --test-group rust --test-case task-affinity
```

Rust 测试组的成功标记为 `ArceOS test suite run OK!`，C 测试由各用例配置给出成功和失败判定。若用例未达成预期，先查看任务工具输出的失败用例及串口日志。[ArceOS 测试套件设计](/docs/build/arceos/test)
