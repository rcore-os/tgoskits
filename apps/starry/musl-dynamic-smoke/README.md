# musl-dynamic-smoke

> Alpine/musl 用户态动态链接兼容性 smoke workflow

This case is an operator-facing StarryOS app workflow, not a unit test.
It verifies that StarryOS can boot a QEMU guest, prepare a rootfs overlay,
install the musl dynamic loader and shared libraries, and execute a dynamically
linked Linux user program through PT_INTERP.

## 测试命令

```bash
cargo xtask starry app qemu -t musl-dynamic-smoke --arch aarch64
cargo xtask starry app qemu -t musl-dynamic-smoke --arch loongarch64
cargo xtask starry app qemu -t musl-dynamic-smoke --arch riscv64
cargo xtask starry app qemu -t musl-dynamic-smoke --arch x86_64
```

## Result

| 架构 | 结果 |
|------|------|
| aarch64 | **PASS** |
| loongarch64 | **PASS** |
| riscv64 | **PASS** |
| x86_64 | **PASS** |

```text
dynamic musl test OK
MUSL_BASIC_TEST_DONE RC=0
dlopen/TLS/threads test OK
DLOPEN_TLS_TEST_DONE RC=0
signal test OK
SIGNAL_TEST_DONE RC=0
locale test OK
LOCALE_TEST_DONE RC=0
DYNAMIC_MUSL_TEST_DONE RC=0
```

## 测试内容

- `dynamic-test` - 最小 musl 动态链接测试程序
- `dlopen-tls-test` + `libdynplug.so` - `dlopen`/`dlsym`/`dlclose`、DSO 与主程序 TLS、`pthread_once`/mutex/condvar、`pthread_key_create` 析构
- `signal-test` - `sigaction`、`pthread_sigmask`、`sigpending`、`kill`、`pthread_kill`、`SA_ONSTACK` 备用信号栈地址校验（每线程 `pipe` + `poll()` 有界等待）
- `locale-test` - 校验 `C` locale 与 musl 内置 `C.UTF-8` locale（`setlocale`、`localeconv`、`strcoll`、`mbrtowc`/`wcrtomb`；musl 自带 `C.UTF-8` 支持，无需外部 locale 数据包）
- `loader-advanced-test` + `/usr/lib/musl-adv/lib*.so` - `dlopen(NULL)`、`RTLD_NOW` 未解析符号拒绝、`$ORIGIN` `RUNPATH` 传递依赖与构造顺序、`RTLD_LOCAL` 隔离及 `RTLD_NOLOAD|RTLD_GLOBAL` 升级、独立 `libnodelete.so` 的 `RTLD_NODELETE` 状态保持、`dladdr`、`dl_iterate_phdr`、`LD_PRELOAD` + `dlsym(RTLD_NEXT)`、跨库 `pthread_atfork`

## 文件说明

- `dynamic-test.c` - 最小 musl 动态链接测试程序
- `locale-test.c` - musl `C` 与 `C.UTF-8` locale 测试程序
- `../dynamic-smoke-common/libdynplug.c` - 跨 libc 共享动态库源码（编译为 `/usr/lib/libdynplug.so`）
- `../dynamic-smoke-common/dlopen-tls-test.c` - 跨 libc 共享 dlopen/TLS/线程测试源码
- `../dynamic-smoke-common/signal-test.c` - 跨 libc 共享信号与备用栈测试源码
- `../dynamic-smoke-common/loader-advanced-test.c` - 跨 libc 共享高级动态装载器与 `LD_PRELOAD` 测试主程序（编译期以 `-DADV_LIB_DIR_DEFAULT="/usr/lib/musl-adv"` 指定默认库目录）
- `../dynamic-smoke-common/libchain_a.c` / `../dynamic-smoke-common/libchain_b.c` / `../dynamic-smoke-common/libmissing_sym.c` / `../dynamic-smoke-common/libnodelete.c` / `../dynamic-smoke-common/libpreload_hook.c` - 跨 libc 共享高级装载器辅助库（编译安装至 `/usr/lib/musl-adv/`）
- `prebuild.sh` - 交叉编译并安装到 overlay（在临时目录构建）
- `dynamic-test.sh` - QEMU 内运行的测试脚本（逐项校验 `RC`，全部通过才输出 `DYNAMIC_MUSL_TEST_DONE RC=0`）
- `qemu-aarch64.toml` / `qemu-loongarch64.toml` / `qemu-riscv64.toml` / `qemu-x86_64.toml` - QEMU 运行配置
- `build-aarch64-unknown-none-softfloat.toml` / `build-loongarch64-unknown-none-softfloat.toml` / `build-riscv64gc-unknown-none-elf.toml` / `build-x86_64-unknown-none.toml` - 内核构建配置

## 结论

StarryOS can load a dynamic musl ELF through PT_INTERP on aarch64, loongarch64, riscv64, and x86_64.
No missing syscall or loader blocker observed.

| 架构 | INTERP | NEEDED |
|------|--------|--------|
| aarch64 | `/lib/ld-musl-aarch64.so.1` | `libc.musl-aarch64.so.1` |
| loongarch64 | `/lib/ld-musl-loongarch64.so.1` | `libc.musl-loongarch64.so.1` |
| riscv64 | `/lib/ld-musl-riscv64.so.1` | `libc.musl-riscv64.so.1` |
| x86_64 | `/lib/ld-musl-x86_64.so.1` | `libc.musl-x86_64.so.1` |

## 环境依赖

| 依赖 | 版本/说明 |
|------|----------|
| Rust toolchain | `nightly-2026-11-13` |
| lld | clang 链接器，`apt-get install lld-14`（提供 `lld` 或 `ld.lld` 二者之一即可，`prebuild.sh` 自动识别） |
| clang | 交叉编译器，支持 `--target={aarch64,loongarch64,riscv64,x86_64}-linux-musl` |
| debugfs | 从 rootfs 提取 sysroot |
| qemu-system-aarch64 / qemu-system-loongarch64 / qemu-system-riscv64 / qemu-system-x86_64 | QEMU 系统模拟 |

## 已知配置要求

1. **aarch64 QEMU 需要 `root=/dev/nvme0n1`**：在 `qemu-aarch64.toml` 的 args 中添加 `-append root=/dev/nvme0n1`。
2. **loongarch64 使用独立软浮点配置**：使用 `build-loongarch64-unknown-none-softfloat.toml` 与 `qemu-loongarch64.toml`，由 `qemu-system-loongarch64` 启动并自动检测 NVMe 根设备。
3. **riscv64/x86_64 不需要 `-append`**：kernel 自动检测 NVMe 根设备。
4. **x86_64 需要 `-cpu max`**：否则 SSE4.2 指令导致 SIGILL。
5. **x86_64 `uefi = true` 与 `to_bin = true`**：x86_64 通过 UEFI handoff 启动，由构建流程产出二进制镜像交由 OVMF 引导。
6. **需要 build config**：必须包含 `ax-driver/nvme` 等驱动特性。
7. **prebuild.sh 必须安装 `dynamic-test.sh`**：除了编译产物，还需安装运行脚本到 overlay。
8. **riscv64 lld 需要 `--strip-debug`**：musl CRT 对象包含 lld 不支持的 RISC-V debug relocation。
9. **声明依赖满足时可直接复现**：按"环境依赖"表装齐 `clang`、`lld`/`ld.lld`、`debugfs`、`qemu-system-*` 与 musl rootfs 后，"测试命令"一节中的 4 条 `cargo xtask starry app qemu -t musl-dynamic-smoke --arch {aarch64,loongarch64,riscv64,x86_64}` 可直接复现四架构 PASS，无需额外 PATH shim。

## 编译方式

使用 clang + lld 交叉编译，prebuild.sh 自动处理：

```bash
clang --target=$MUSL_TARGET \
    --sysroot=$SYSROOT \
    -isystem $SYSROOT/usr/include \
    -fuse-ld=lld \
    -nostdlib \
    -Wl,--strip-debug \
    -L$SYSROOT/usr/lib \
    -Wl,--library-path=$SYSROOT/usr/lib \
    $SYSROOT/usr/lib/Scrt1.o \
    $SYSROOT/usr/lib/crti.o \
    -lc \
    $SYSROOT/usr/lib/crtn.o \
    -o dynamic-test \
    dynamic-test.c
```

其中 `$MUSL_TARGET` 为 `aarch64-linux-musl`、`loongarch64-linux-musl`、`riscv64-linux-musl` 或 `x86_64-linux-musl`，`$SYSROOT` 从 Alpine rootfs 镜像用 `debugfs` 提取。
