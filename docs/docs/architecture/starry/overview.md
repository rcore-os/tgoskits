---
sidebar_position: 1
sidebar_label: "概览"
slug: /architecture/starry
---

# Starry 架构

Starry 是建立在 ArceOS 基础能力之上的组件化宏内核系统，继承了 ArceOS 的模块化、跨平台和 Rust 安全性，同时引入了更接近 Linux 的进程、线程、syscall、文件系统和 rootfs 语义。它介于"ArceOS 单内核应用运行时"与"完整 Linux 宏内核"之间。

## 1. 从平台入口读到首个进程

在官方平台上，选择 `axplat-dyn-starry` 会生成名为 `starry` 的程序。给一块新开发板接入 Starry 时，平台工程依赖的内核库是 `starry`。动态平台将启动函数绑定在 `platforms/axplat-dyn/bin/starry/src/main.rs`。内核从 `kernels/starry/src/lib.rs` 公开启动函数和硬件接口。

下面的图沿着主核启动顺序展开。左边的次核分支只在启用多核能力时使用。启动材料与可分配内存由平台准备，内核决定何时建立进程和用户地址空间。

```mermaid
flowchart TD
    entry["平台入口 axplat_dyn::entry!"] --> second["starry::start_secondary"]
    entry --> main["starry::start"]
    main --> runtime["ax_runtime::start"]
    runtime --> root["准备内存根或磁盘根"]
    root --> init["boot/init.rs 解析启动参数"]
    init --> proc["创建 PID 1 并加载 ELF"]
    proc --> user["进入用户态"]
```

## 2. 依赖与能力

平台可以从 `starry::platform` 获取硬件契约，从 `starry::user_abi` 获取用户寄存器、系统调用、地址访问和信号帧接口。外部实现见[平台契约](../platform/contract.md)。Starry 与 ArceOS、Axvisor 共同使用 `ax-runtime` 及其下层组件。

| 位置 | 维护内容 |
| --- | --- |
| `platforms/axplat-dyn/boards/` | 设备树、固件参数和按系统选择的运行配置 |
| `platforms/axplat-dyn/bin/starry/` | 正式程序的清单、启动绑定和根文件系统内容 |
| `kernels/starry/src/boot/` | 初始化策略、首进程和次核入口 |
| `kernels/starry/src/signal/` | 信号队列、处理动作与信号帧 |
| `kernels/starry/src/user_abi/` | 用户态执行契约与用户内存访问 |
| `components/runtime/` | 公共启动、任务调度、中断和时间服务 |

关闭平台包的默认功能后，可以从内存根执行 `/init`。外部网络、图形、输入、USB 和实时时钟分别通过功能开关启用。仅实现一套外部用户态接口时，可以单独依赖关闭默认功能的内核库。

## 3. 内核子系统

内核业务模块位于 `kernels/starry/src/`。下面的路径相对该内核包，生产代码与内核测试目标共用模块声明。

| 子系统 | 目录 | 职责 | 典型关联 |
| --- | --- | --- | --- |
| 启动入口 | `src/boot/init.rs` | 挂载伪文件系统、创建 init 进程与线程、绑定 TTY、安装 stdio、等待系统退出 | `mm`、`task`、`pseudofs`、`file` |
| crate 根 | `src/lib.rs` | 定义 kernel crate 的公共模块导出与依赖声明 | 全局 |
| syscall | `src/syscall/*` | 按 Linux syscall 语义分发系统调用（12 个功能域） | `task`、`mm`、`file`、`ipc`、`net` |
| task | `src/task/*` | PID 身份、进程/线程拓扑及创建回收（clone、fork、execve、exit、wait4）、futex、资源限制、信号 | `task/process`、`task/pid`、`signal`、`ax-task` |
| mm | `src/mm/*` | 地址空间管理、ELF 装载、brk/mmap/mprotect、COW 后端 | `starry::user_abi`、`ax-mm` |
| file | `src/file/*` | FD 表、文件/目录/管道/epoll/eventfd/signalfd/pidfd 操作 | `ax-fs`、`pseudofs` |
| pseudofs | `src/pseudofs/*` | `/dev`、`/proc`、`/tmp`、`/dev/shm`、`/sys` 等伪文件系统 | `file` |
| time | `src/time.rs` | 时间格式转换与时钟相关 syscall 支持 | `ax-task`、`ax-time` |
| trap | `src/trap.rs` | 异常/陷入处理，从用户态进入内核态的入口分发 | `syscall`、`task` |
| config | `src/config` | 内核构建配置与常量 | 全局 |

## 4. 进程与线程模型

Starry 在 `task` 子系统中把"进程共享状态"和"线程私有状态"明确分离。`ProcessData` 存放进程级资源（地址空间、FD 表、信号处理器），`Thread` 存放线程私有上下文。这种分离使得 `clone()` 可以通过 flags 精确控制哪些资源共享、哪些复制。

| 对象 | 主要内容 | 语义 |
| --- | --- | --- |
| `ProcessData` | `proc`、`exe_path`、`cmdline`、`aspace`、`scope`、`rlim`、`signal`、`futex_table`、`umask` | 进程级共享状态 |
| `Thread` | `proc_data`、线程级 signal、time、`clear_child_tid`、`robust_list_head`、退出标志 | 线程级运行状态 |

这种分离使得：

- `clone()` 可根据 flags 决定共享进程级资源或复制新的进程上下文。支持 `CLONE_VM`（共享地址空间）、`CLONE_THREAD`（同线程组）、`CLONE_VFORK`（挂起父进程直到 execve/exit）等标志位组合。
- `execve()` 可在保持进程身份的前提下重装用户地址空间与程序映像。
- `fork()` 等价于带默认 flags 的 `clone()`，使用 COW 后端复制地址空间。

CPU 调度策略和 I/O 优先级分别生效。`apply_scheduler_update` 在权限检查后通过 `ThreadHandle::set_policy` 更新运行时调度策略。进入实时策略时，`ThreadSchedulingState` 将定时器容差清零，回到普通策略时恢复线程创建时的默认值。原 `test-timer-slack` 已退出，策略切换与线程隔离断言未被选定 LTP 接管。

`ioprio_set` 设置线程的 I/O 优先级。普通 `clone` 复制已显式设置的优先级，`CLONE_IO` 共享已有的 I/O 上下文。`ioprio_get` 按线程查询时返回原始设置，按进程组查询时，`IoPriorityTarget::effective` 根据 CPU 策略和 nice 值为未设置优先级的成员计算默认值。原 `test-ioprio` 已退出；LTP 检查部分参数和错误码，原继承与策略切换断言未接管。当前 `ax-block` 未按该优先级调度请求，回读成功不能证明竞争 I/O 的完成顺序或吞吐量发生变化。

## 5. 系统调用分发

`src/syscall/mod.rs` 中的 `handle_syscall()` 是 Starry 的核心控制中枢。它从 `UserContext` 读取 syscall 编号，按功能域分发到对应子系统处理，再将返回值写回用户态。Linux 兼容行为明确定义在这一分发层及各子模块实现中。

`syscall/` 目录按功能域组织为 12 个模块（含入口 `mod.rs`）：

| 目录/文件 | 覆盖的 syscall 类别 |
| --- | --- |
| `mod.rs` | `handle_syscall()` 分发入口，Sysno 到子模块的路由 |
| `components/fs/` | `open`、`read`、`write`、`close`、`lseek`、`stat`、`mkdir`、`getdents64`、`chdir`、`symlink` |
| `io_mpx/` | `poll`、`select`、`epoll_create1`、`epoll_ctl`、`epoll_pwait` |
| `ipc/` | `msgget`、`msgsnd`、`msgrcv`、`shmget`、`shmat`、`shmdt` |
| `mm/` | `brk`、`mmap`、`munmap`、`mprotect`、`mremap` |
| `components/net/` | `socket`、`bind`、`listen`、`accept`、`connect`、`send`、`recv` |
| `signal.rs` | `rt_sigaction`、`rt_sigprocmask`、`kill`、`futex`、`sigaltstack` |
| `sync/` | futex 相关同步操作 |
| `task/` | `clone`、`clone3`、`fork`、`execve`、`exit`、`wait4` |
| `time.rs` | `clock_gettime`、`nanosleep`、`gettimeofday` |
| `resources.rs` | `getrlimit`、`setrlimit` 等资源限制 |
| `sys.rs` | `uname`、`getpid`、`getppid` 等系统信息 |

分发流程：

```mermaid
sequenceDiagram
    participant UserProg
    participant UserContext
    participant SyscallEntry
    participant SysHandler
    participant KernelService

    UserProg->>UserContext: 触发 syscall 并填入寄存器参数
    UserContext->>SyscallEntry: 进入 handle_syscall()
    SyscallEntry->>SysHandler: 根据 Sysno 分发到 sys_xxx
    alt 文件 进程 网络 内存等普通调用
        SysHandler->>KernelService: 调用 fs task net mm 等子系统
        KernelService-->>SysHandler: 返回 StarryResult
    else execve 等需要重装上下文的调用
        SysHandler->>KernelService: load_user_app 更新地址空间
        KernelService-->>SysHandler: 返回新的 entry 和 stack
    end
    SysHandler->>UserContext: 写回 retval 或错误码
    UserContext-->>UserProg: 返回用户态继续执行
```

## 6. 启动流程

`starry::start` 以 `RootPolicy::EarlyUserspace` 启动运行时。根文件系统就绪后，`start_init` 解析 `rdinit=`、`init=`、`--` 和环境变量，将候选程序交给 `init_candidates`。内存根和磁盘根的选择规则见[启动归档说明](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/host-initramfs.md)。

`platforms/axplat-dyn/bin/starry/src/main.rs` 不再编入 shell 启动脚本。默认候选路径按 Linux 顺序为 `/sbin/init`、`/etc/init`、`/bin/init`、`/bin/sh`；早期 `/init` 或 `rdinit=` 可用时先尝试它。

真正的宏内核初始化发生在 `src/boot/init.rs` 中：

```mermaid
flowchart TD
    rootfsReady["RootfsReady: rootfs 镜像已准备"]
    starryMain["解析启动参数 start_init"]
    kernelEntry["KernelEntry: starry::boot::init_candidates"]
    mountPseudo["MountPseudo: pseudofs::mount_all /dev /dev/shm /tmp /proc /sys"]
    spawnAlarm["SpawnAlarm: 创建 alarm task"]
    resolveExe["ResolveExe: 解析 args 可执行路径"]
    createAspace["CreateAspace: new_user_aspace_empty + copy_from_kernel"]
    loadElf["LoadElf: load_user_app 解析 ELF 映射段 设置栈"]
    buildCtx["BuildCtx: UserContext + new_user_task"]
    buildProc["BuildProc: Process new_init + ProcessData + Thread"]
    bindTty["BindTty: 绑定 N_TTY stdin/stdout/stderr"]
    addStdio["AddStdio: 安装 stdio 到 FD 表"]
    spawnInit["SpawnInit: spawn_task + add_task_to_table"]
    waitInit["WaitInit: 等待 init 进程退出"]
    unmountFs["UnmountFs: 卸载并 flush rootfs"]

    rootfsReady --> starryMain
    starryMain --> kernelEntry
    kernelEntry --> mountPseudo
    mountPseudo --> spawnAlarm
    spawnAlarm --> resolveExe
    resolveExe --> createAspace
    createAspace --> loadElf
    loadElf --> buildCtx
    buildCtx --> buildProc
    buildProc --> bindTty
    bindTty --> addStdio
    addStdio --> spawnInit
    spawnInit --> waitInit
    waitInit --> unmountFs
```

### 6.1 execve 与 ELF 装载

`execve()` 是 Starry 最能体现宏内核语义的场景之一，需同时重写地址空间、用户栈、命令行和线程上下文。

```mermaid
flowchart TD
    syscallExec["sys_execve: 读取 path argv envp"]
    checkThread["CheckThread: 多线程场景暂不支持"]
    pathLoad["PathLoad: vm_load_string / vm_load_until_nul"]
    userLoad["UserLoad: load_user_app"]
    scriptCheck["ScriptCheck: 处理 .sh 与 shebang"]
    elfLoad["ElfLoad: 解析 ELF 与 auxv"]
    stackMap["StackMap: 映射用户栈并写入 argv envp auxv"]
    heapMap["HeapMap: 建立用户堆区"]
    updateProc["UpdateProc: 更新 exe_path cmdline heap_top"]
    cleanFd["CleanFd: 关闭 CLOEXEC 文件描述符"]
    resetUctx["ResetUctx: 更新 IP 和 SP 返回用户态"]

    syscallExec --> checkThread
    checkThread --> pathLoad
    pathLoad --> userLoad
    userLoad --> scriptCheck
    scriptCheck --> elfLoad
    elfLoad --> stackMap
    stackMap --> heapMap
    heapMap --> updateProc
    updateProc --> cleanFd
    cleanFd --> resetUctx
```

## 7. 支持架构

Starry 当前支持四种目标架构。稳定验证内核语义时，建议优先使用 `riscv64`，该路径在文档和测试套件中覆盖最为全面。

| 架构 | 状态 |
|------|------|
| `riscv64` | 可用（稳定验证推荐） |
| `loongarch64` | 可用 |
| `aarch64` | 可用 |
| `x86_64` | 可用 |
