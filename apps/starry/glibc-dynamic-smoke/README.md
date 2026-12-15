# glibc-dynamic-smoke

> Debian/glibc 用户态动态链接兼容性 smoke workflow

This case is an operator-facing StarryOS app workflow, not a unit test.
It verifies that StarryOS can boot a QEMU guest, prepare a rootfs overlay,
install the glibc dynamic loader and shared libraries, and execute a dynamically
linked Linux user program through PT_INTERP.

## 测试命令

```bash
cargo xtask starry app run -t glibc-dynamic-smoke --arch aarch64
cargo xtask starry app run -t glibc-dynamic-smoke --arch riscv64
cargo xtask starry app run -t glibc-dynamic-smoke --arch x86_64
```

## Result

| 架构 | rootfs | glibc-test | proc-self-exe | pthread | regex | dlopen-tls | signal | locale |
|------|--------|------------|---------------|---------|-------|------------|--------|--------|
| aarch64 | Alpine | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** (C) |
| aarch64 | Debian | **PASS** | **PASS** | **PASS** | **PASS** | - | - | - |
| riscv64 | Alpine | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** (C) |
| x86_64 | Alpine | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** (C) |

成功输出示例（Alpine rootfs，无 glibc `C.UTF-8` locale 数据时走 `C` 分支）：

```text
glibc dynamic test OK
GLIBC_TEST_DONE RC=0
/proc/self/exe -> /usr/bin/proc-self-exe-test
PROC_SELF_EXE_TEST_DONE RC=0
pthread test OK
PTHREAD_TEST_DONE RC=0
regex match: OK
regex test OK
REGEX_TEST_DONE RC=0
dlopen/TLS/threads test OK
DLOPEN_TLS_TEST_DONE RC=0
signal test OK
SIGNAL_TEST_DONE RC=0
locale test OK (C)
LOCALE_TEST_DONE RC=0
=== ALL TESTS COMPLETED ===
```

## 结论

StarryOS can load glibc dynamic ELF through PT_INTERP on aarch64, riscv64, and x86_64.
- `/proc/self/exe`: available on all architectures
- `pthread`: working on all architectures
- `regex`: working on all architectures
- `dlopen`/DSO TLS/threads: working on all architectures (`libglibc-dynplug.so` + `dlclose` destructor)
- `signal`: working on all architectures (`SA_ONSTACK` 备用信号栈地址校验 + `SIGUSR2` 定向投递)
- `locale`: `C` + `newlocale`/`uselocale`/`strcoll_l` working on all architectures（当前 Alpine rootfs 缺少 glibc `C.UTF-8` locale 数据时执行 `C` 分支并输出 `locale test OK (C)`；若 rootfs 提供 `C.UTF-8` 数据则额外验证 `mbrtowc`/`wcrtomb` 并输出 `locale test OK (C + C.UTF-8)`）
- No missing syscall or loader blocker observed.

## INTERP 路径

| 架构 | INTERP | NEEDED |
|------|--------|--------|
| aarch64 | `/lib/ld-linux-aarch64.so.1` | `libc.so.6` |
| riscv64 | `/lib/ld-linux-riscv64-lp64d.so.1` | `libc.so.6` |
| x86_64 | `/lib64/ld-linux-x86-64.so.2` | `libc.so.6` |

## 测试内容

- `glibc-dynamic-smoke` - 最小 printf 程序
- `proc-self-exe-test` - `/proc/self/exe` readlink 验证
- `pthread-test` - pthread 线程创建/同步
- `regex-test` - POSIX regex 正则表达式
- `dlopen-tls-test` + `libglibc-dynplug.so` - `dlopen`/`dlsym`/`dlclose`（含 `dlclose` 析构）、DSO 与主程序 TLS、`pthread_once`/mutex/condvar、`pthread_key_create` 析构
- `signal-test` - `sigaction`、`pthread_sigmask`、`sigpending`、`kill`、`pthread_kill`、`SA_ONSTACK` 备用信号栈地址校验（每线程 `pipe` + `poll()` 有界等待）
- `locale-test` - `setlocale`、`localeconv`、`strcoll`、`newlocale`/`uselocale`/`strcoll_l`（存在 `C.UTF-8` 数据时额外测试 `mbrtowc`/`wcrtomb`）

## 文件说明

- `glibc-dynamic-smoke.c` - 最小 glibc 动态链接测试程序
- `proc-self-exe-test.c` - `/proc/self/exe` 验证程序
- `pthread-test.c` - pthread 测试程序
- `regex-test.c` - regex 测试程序
- `locale-test.c` - glibc locale 测试程序（缺 `C.UTF-8` 数据时走 `C` 分支）
- `../dynamic-smoke-common/libdynplug.c` - 跨 libc 共享动态库源码（编译为 `/usr/lib/libglibc-dynplug.so`）
- `../dynamic-smoke-common/dlopen-tls-test.c` - 跨 libc 共享 dlopen/TLS/线程测试源码
- `../dynamic-smoke-common/signal-test.c` - 跨 libc 共享信号与备用栈测试源码
- `prebuild.sh` - 在临时目录（`mktemp -d`）交叉编译并安装到 overlay（不污染源码目录）
- `glibc-dynamic-smoke.sh` - QEMU 内运行的测试脚本（逐项校验 `RC`，全部通过才输出 `=== ALL TESTS COMPLETED ===`）
- `qemu-aarch64.toml` / `qemu-riscv64.toml` / `qemu-x86_64.toml` - QEMU 运行配置
- `build-aarch64-unknown-none-softfloat.toml` / `build-riscv64gc-unknown-none-elf.toml` / `build-x86_64-unknown-none.toml` - 内核构建配置

## 环境依赖

| 依赖 | 版本/说明 |
|------|----------|
| Rust toolchain | `nightly-2026-11-13` |
| aarch64-linux-gnu-gcc | Debian 交叉编译工具链 |
| riscv64-linux-gnu-gcc | Debian 交叉编译工具链 |
| x86_64-linux-gnu-gcc | Debian 交叉编译工具链 |
| readelf | binutils |
| qemu-system-aarch64 / qemu-system-riscv64 / qemu-system-x86_64 | QEMU 系统模拟 |

## 已知配置要求

| 架构 | 特殊要求 |
|------|----------|
| aarch64 | QEMU 需要 `-append root=/dev/nvme0n1` |
| riscv64 | 不需要 `-append`，kernel 自动检测 |
| x86_64 | 需要 `-cpu max`，`to_bin=false`，不需要 `-append` |
