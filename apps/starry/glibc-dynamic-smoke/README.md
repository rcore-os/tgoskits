# glibc-dynamic-smoke

> Debian/glibc 用户态动态链接兼容性 smoke workflow

This case is an operator-facing StarryOS app workflow, not a unit test.
It verifies that StarryOS can boot a QEMU guest, prepare a rootfs overlay,
install the glibc dynamic loader and shared libraries, and execute dynamically
linked C/C++ Linux user programs through PT_INTERP.

## 测试命令

```bash
cargo xtask starry app qemu -t glibc-dynamic-smoke --arch aarch64
cargo xtask starry app qemu -t glibc-dynamic-smoke --arch riscv64
cargo xtask starry app qemu -t glibc-dynamic-smoke --arch x86_64
```

## Result

| 架构 | rootfs | 基础 7 项（glibc/proc/pthread/regex/dlopen-tls/signal/locale） | loader-advanced | LD_PRELOAD | cxx-exception | utf8-iconv |
|------|--------|--------------------------------------------------------------|-----------------|------------|---------------|------------|
| aarch64 | Alpine | **PASS** | 需交叉 `g++` 复验 | 需交叉 `g++` 复验 | 需交叉 `g++` 复验 | 缺目标 gconv 时 `SKIP` |
| aarch64 | Debian | **PASS**（基础 3 项） | - | - | - | - |
| riscv64 | Alpine | **PASS** | 需交叉 `g++` 复验 | 需交叉 `g++` 复验 | 需交叉 `g++` 复验 | 缺目标 gconv 时 `SKIP` |
| x86_64 | Alpine | **PASS** | **PASS** | **PASS** | **PASS** | **PASS** |

成功输出示例（`x86_64` Alpine rootfs，`prebuild.sh` 已注入 `C.utf8` 与 `gconv` 数据）：

```text
=== GLIBC BASIC TEST ===
glibc dynamic test OK
GLIBC_TEST_DONE RC=0
=== PROC_SELF_EXE TEST ===
/proc/self/exe -> /usr/bin/proc-self-exe-test
PROC_SELF_EXE_TEST_DONE RC=0
=== PTHREAD TEST ===
pthread test OK
PTHREAD_TEST_DONE RC=0
=== REGEX TEST ===
regex match: OK
regex test OK
REGEX_TEST_DONE RC=0
=== DLOPEN TLS THREADS TEST ===
dlopen/TLS/threads test OK
DLOPEN_TLS_TEST_DONE RC=0
=== SIGNAL TEST ===
signal test OK
SIGNAL_TEST_DONE RC=0
=== LOCALE TEST ===
locale test OK (C + C.UTF-8)
LOCALE_TEST_DONE RC=0
=== LOADER ADVANCED TEST ===
LOADER_ADVANCED_TEST_DONE RC=0
=== LD_PRELOAD + RTLD_NEXT TEST ===
LD_PRELOAD_TEST_DONE RC=0
=== CXX EXCEPTION + RTTI TEST ===
CXX_EXCEPTION_TEST_DONE RC=0
=== UTF8 LOCALE + ICONV TEST ===
UTF8_ICONV_TEST_DONE RC=0
=== ALL TESTS COMPLETED ===
```

## 结论

StarryOS can load glibc dynamic ELF through PT_INTERP on aarch64, riscv64, and x86_64.
- `/proc/self/exe`: available on all architectures
- `pthread`: working on all architectures
- `regex`: working on all architectures
- `dlopen`/DSO TLS/threads: working on all architectures (`libglibc-dynplug.so` + `dlclose` destructor)
- `signal`: working on all architectures (`SA_ONSTACK` 备用信号栈地址校验 + `SIGUSR2` 定向投递)
- `locale`: `C` + `C.UTF-8`（`prebuild.sh` 会注入 `/usr/lib/locale/C.utf8`，执行 `setlocale`/`newlocale`/`uselocale`/`strcoll_l` 与 `mbrtowc`/`wcrtomb`）
- 高级装载器（`loader-advanced-test` + `LD_PRELOAD`）：覆盖 `dlopen(NULL)`、`RTLD_NOW` 未解析符号拒绝、`$ORIGIN` `RUNPATH` 传递依赖、构造顺序、`RTLD_LOCAL` 隔离及 `RTLD_NOLOAD|RTLD_GLOBAL` 升级、独立 `libnodelete.so` 的 `RTLD_NODELETE` 状态保持、`dladdr`、`dl_iterate_phdr`、`LD_PRELOAD` + `dlsym(RTLD_NEXT)` 与跨库 `pthread_atfork`
- C++ 跨 `.so` 异常与 RTTI（`cxx-exception-test` + `libcxxplug.so`）：覆盖跨共享库异常抛出与捕获、RTTI `dynamic_cast`、`typeid` 以及跨线程 `std::exception_ptr` 传递
- UTF-8 locale 与 `iconv`（`utf8-iconv-test`）：覆盖真实 `C.UTF-8` 多字节转换与 glibc `gconv` 动态模块（`UTF-16.so`）的 `iconv_open("UTF-16LE", "UTF-8")` 往返转码
- No missing syscall or loader blocker observed.

## INTERP 与运行库路径

| 架构 | INTERP | 核心运行库（overlay `/lib/`） |
|------|--------|-------------------------------|
| aarch64 | `/lib/ld-linux-aarch64.so.1` | `libc.so.6`、`libm.so.6`、`libstdc++.so.6`、`libgcc_s.so.1` |
| riscv64 | `/lib/ld-linux-riscv64-lp64d.so.1` | `libc.so.6`、`libm.so.6`、`libstdc++.so.6`、`libgcc_s.so.1` |
| x86_64 | `/lib64/ld-linux-x86-64.so.2` | `libc.so.6`、`libm.so.6`、`libstdc++.so.6`、`libgcc_s.so.1` |

## 测试内容

- `glibc-dynamic-smoke` - 最小 printf 程序
- `proc-self-exe-test` - `/proc/self/exe` readlink 验证
- `pthread-test` - pthread 线程创建/同步
- `regex-test` - POSIX regex 正则表达式
- `dlopen-tls-test` + `libglibc-dynplug.so` - `dlopen`/`dlsym`/`dlclose`（含 `dlclose` 析构）、DSO 与主程序 TLS、`pthread_once`/mutex/condvar、`pthread_key_create` 析构
- `signal-test` - `sigaction`、`pthread_sigmask`、`sigpending`、`kill`、`pthread_kill`、`SA_ONSTACK` 备用信号栈地址校验（每线程 `pipe` + `poll()` 有界等待）
- `locale-test` - `setlocale`、`localeconv`、`strcoll`、`newlocale`/`uselocale`/`strcoll_l` 与 `C.UTF-8` 的 `mbrtowc`/`wcrtomb`
- `loader-advanced-test` + `/usr/lib/glibc-adv/lib{chain_a,chain_b,missing_sym,nodelete,preload_hook}.so` - 高级动态装载器语义与 `LD_PRELOAD` + `dlsym(RTLD_NEXT)` 校验
- `cxx-exception-test` + `/usr/lib/glibc-adv/libcxxplug.so` - 跨 `.so` C++ 异常展开、RTTI 与跨线程 `std::exception_ptr`
- `utf8-iconv-test` - `C.UTF-8` locale 与 glibc `gconv` 动态模块（`UTF-16.so`）`iconv` 转换

## 文件说明

- `glibc-dynamic-smoke.c` - 最小 glibc 动态链接测试程序
- `proc-self-exe-test.c` - `/proc/self/exe` 验证程序
- `pthread-test.c` - pthread 测试程序
- `regex-test.c` - regex 测试程序
- `locale-test.c` - glibc `C` / `C.UTF-8` locale 测试程序
- `../dynamic-smoke-common/loader-advanced-test.c` - 跨 libc 共享高级动态装载器与 `LD_PRELOAD` 测试主程序（编译期以 `-DADV_LIB_DIR_DEFAULT="/usr/lib/glibc-adv"` 指定默认库目录）
- `../dynamic-smoke-common/libchain_a.c` / `../dynamic-smoke-common/libchain_b.c` - 跨 libc 共享 `$ORIGIN` RUNPATH 两级传递依赖与构造/析构顺序共享库
- `../dynamic-smoke-common/libmissing_sym.c` - 跨 libc 共享 `RTLD_NOW` 拒绝未解析符号测试库
- `../dynamic-smoke-common/libnodelete.c` - 跨 libc 共享独立共享库，用于验证 `RTLD_NODELETE` 在 `dlclose` 后保持加载与状态
- `../dynamic-smoke-common/libpreload_hook.c` - 跨 libc 共享 `LD_PRELOAD` 劫持与 `dlsym(RTLD_NEXT, ...)` 透传测试库
- `cxx-plug.hpp` / `libcxxplug.cpp` / `cxx-exception-test.cpp` - 跨 `.so` C++ 异常、RTTI 与 `std::exception_ptr` 测试
- `utf8-iconv-test.c` - 真实 `C.UTF-8` locale 与 glibc `gconv` (`UTF-16.so`) `iconv` 测试（仅当目标 `C.utf8` 与 `gconv/UTF-16.so` 均存在时安装并执行，否则输出 `UTF8_ICONV_TEST_SKIPPED`）
- `../dynamic-smoke-common/libdynplug.c` - 跨 libc 共享动态库源码（编译为 `/usr/lib/libglibc-dynplug.so`）
- `../dynamic-smoke-common/dlopen-tls-test.c` - 跨 libc 共享 dlopen/TLS/线程测试源码
- `../dynamic-smoke-common/signal-test.c` - 跨 libc 共享信号与备用栈测试源码
- `prebuild.sh` - 在临时目录（`mktemp -d`）交叉编译全部 C/C++ 程序与 `/usr/lib/glibc-adv/*.so`，并向 overlay 安装 `ld-linux`、`libc.so.6`、`libm.so.6`、`libstdc++.so.6`、`libgcc_s.so.1`、`/usr/lib/locale/C.utf8` 与 `/usr/lib/<triple>/gconv/{gconv-modules,gconv-modules.cache,UTF-16.so}`
- `glibc-dynamic-smoke.sh` - QEMU 内运行的测试脚本（逐项校验 `RC`，全部通过才输出 `=== ALL TESTS COMPLETED ===`）
- `qemu-aarch64.toml` / `qemu-riscv64.toml` / `qemu-x86_64.toml` - QEMU 运行配置
- `build-aarch64-unknown-none-softfloat.toml` / `build-riscv64gc-unknown-none-elf.toml` / `build-x86_64-unknown-none.toml` - 内核构建配置

## 环境依赖

| 依赖 | 版本/说明 |
|------|----------|
| Rust toolchain | `nightly-2026-11-13` |
| `aarch64-linux-gnu-gcc` / `aarch64-linux-gnu-g++` / `libc6-dev-arm64-cross` | aarch64 Debian/glibc C & C++ 交叉编译工具链与运行库（含 `libstdc++.so.6`、`libgcc_s.so.1`） |
| `riscv64-linux-gnu-gcc` / `riscv64-linux-gnu-g++` / `libc6-dev-riscv64-cross` | riscv64 Debian/glibc C & C++ 交叉编译工具链与运行库（含 `libstdc++.so.6`、`libgcc_s.so.1`） |
| `x86_64-linux-gnu-gcc` / `x86_64-linux-gnu-g++` / `libc6-dev` | x86_64 Debian/glibc C & C++ 编译工具链与运行库（含 `libstdc++.so.6`、`libgcc_s.so.1`） |
| glibc `C.utf8` locale 数据 | 宿主机或 sysroot 存在 `/usr/lib/locale/C.utf8` 目录（例如 `locales` / `libc-bin` 提供） |
| glibc `gconv` 模块 | 对应目标库目录（`$LIBC_DIR/gconv` 或 `/usr/lib/<triple>/gconv`）包含 `gconv-modules` 与 `UTF-16.so` |
| `readelf` / `install` | `binutils`、`coreutils` |
| `qemu-system-aarch64` / `qemu-system-riscv64` / `qemu-system-x86_64` | QEMU 系统模拟 |

> 说明：
> - 若在预构建容器内运行（`TGOSKITS_PREBUILT_CONTAINER=1`），`prebuild.sh` 不会尝试调用 `apt-get`，缺失目标 `gcc`/`g++`/`readelf`/`install` 时会直接报错退出。
> - Debian/Ubuntu 的交叉包（如 `libc6-arm64-cross`、`libc6-riscv64-cross`）默认不含目标架构 `gconv` 模块；当目标 `C.utf8` 目录或 `gconv/UTF-16.so` 不可用时，`prebuild.sh` 不会中断，而是跳过安装 `/usr/bin/utf8-iconv-test`，运行脚本打印 `UTF8_ICONV_TEST_SKIPPED: target C.utf8 or gconv module unavailable`，其余 10 项测试照常运行。

## 已知配置要求

| 架构 | 特殊要求 |
|------|----------|
| aarch64 | QEMU 需要 `-append root=/dev/nvme0n1`；需提前就绪 `g++-aarch64-linux-gnu`；缺目标 `gconv/UTF-16.so` 时自动跳过 `utf8-iconv-test` |
| riscv64 | 不需要 `-append`，kernel 自动检测；需提前就绪 `g++-riscv64-linux-gnu`；缺目标 `gconv/UTF-16.so` 时自动跳过 `utf8-iconv-test` |
| x86_64 | 需要 `-cpu max`，`uefi = true` 与 `to_bin = true`（UEFI handoff），不需要 `-append`；宿主机具备 `C.utf8` 与 `gconv/UTF-16.so` 时全 11 项均执行 |
