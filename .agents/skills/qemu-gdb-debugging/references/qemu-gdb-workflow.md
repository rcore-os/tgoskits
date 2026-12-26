# QEMU/GDB 调试命令手册

## 1. 构建和核验 ELF

先核对源码中的定义位置，再查本轮 ELF 实际保留的符号。`rg` 命中定义不代表优化后的 ELF 一定有可设点的函数；`nm -C` 也可能保留带 `.llvm` 后缀的原始 Rust 名称。

```bash
git rev-parse HEAD
sha256sum target/x86_64-unknown-none/release/starry
file target/x86_64-unknown-none/release/starry
readelf -hW target/x86_64-unknown-none/release/starry
readelf -lW target/x86_64-unknown-none/release/starry
readelf -SW target/x86_64-unknown-none/release/starry
rg -n 'fn (wake_thread_from_current_cpu|activate_waking_thread_locked|execute_switch_plan)' \
  components/runtime/ax-task/src/runtime components/runtime/ax-task/src/sched
nm -C --defined-only target/x86_64-unknown-none/release/starry | \
  rg 'sys_futex|collect_futex_wakes|wake_thread|activate_waking_thread_locked|execute_switch_plan|UserExecutionContext|prepare_user_return'
```

ELF 是 PIE/DYN 时，`PT_LOAD` 的 `VirtAddr` 是链接视图；运行时仍要用 GDB 停点确认 load bias。高地址内核不能因为 QEMU 物理地址较低而改用物理别名断点。

## 2. 启动 QEMU

保留项目生成的全部参数，只增加 gdbstub：

```bash
# 运行到串口提示符后再调试
<cargo xtask 生成的 qemu 命令> -s

# 从复位入口暂停，适合早期启动/重定位
<同一命令> -S -s
```

若 1234 已占用，改为 `-gdb tcp::2345` 并在 GDB 中连接 `:2345`。调试多核切换时不要改变 `-smp`、机器类型或时钟参数。

## 3. 连接、源码和断点

把源码目录替换为本轮检出的绝对路径，构建目录取自该 ELF 的 DWARF。先用 `info functions` 和 `list` 确认目标，再设置断点；源码行号从当前映射取得，不复用旧提交的数值。

```gdb
set pagination off
set confirm off
set disassemble-next-line on
set architecture i386:x86-64
target remote :1234
directory /abs/path/to/current/tgoskits-dev
set substitute-path /recorded/build/tgoskits /abs/path/to/current/tgoskits-dev
info files
info threads
info functions sys_futex
list 'starry_kernel::syscall::sync::futex::sys_futex'
tbreak 'starry_kernel::syscall::sync::futex::sys_futex'
commands
  silent
  printf "hit pc=%p\n", $pc
  bt 12
  info args
end
continue
```

Rust 名称含特殊字符时用单引号，并采用当前 ELF 显示的完整名称。函数被内联时从实际调用者的源码和反汇编定位；只有局部 LLVM 符号时，确认其函数身份后使用链接地址加已核实的 load bias，不能把 `nm` 链接地址直接当作运行地址。条件断点中的变量先用 `info args`/`info locals` 核对，不假设每个帧都有 `cpu_id`。

## 4. 动态重定位

在 GDB 中先停在一个已知运行时 PC，例如：

```gdb
info symbol $pc
info line *$pc
```

用同一条指令的运行地址和链接地址计算 `load_bias`。下面的 `RUNTIME_PC` 是当前 `sys_clock_gettime` 符号入口的实际运行地址；若观测点位于函数内部，用该指令的 `--link-pc` 替换 `--symbol`。让脚本根据 `PT_LOAD` 和节表生成节映射，不能把镜像起点当作 `.text` 起点：

```bash
python3 .agents/skills/qemu-gdb-debugging/scripts/locate_kernel.py \
  --elf /abs/path/starry \
  --symbol 'starry_kernel::syscall::time::sys_clock_gettime' \
  --runtime-pc "$RUNTIME_PC" \
  --gdb-script-out /tmp/starry-symbols.gdb
gdb -q /abs/path/starry -x /tmp/starry-symbols.gdb
```

脚本会优先用 `.text`/`.head.text` 节地址；如果 ELF 没有这些节，则使用第一个可执行 `PT_LOAD`。若当前 ELF 本来就是最终高地址 ET_EXEC/DYN 且无运行时偏移，不要重复 `add-symbol-file`。

## 5. 单步和一次性采样

先从 `info threads` 选择本轮实际 vCPU。源码单步的行号由当前 `list`/`info line` 得到；不带位置的 `until` 运行到当前帧中源码行号大于当前行的位置，可用于越过循环回跳，避免把旧文件行号当作固定停点。

```gdb
info threads
set scheduler-locking step
si                         # 一条机器指令
ni                         # 越过当前调用
step                       # 进入源码调用
next                       # 越过源码调用
until
finish
set scheduler-locking off
thread apply all bt 12
```

一次性采样可避免长时间停顿改变调度时序：

```bash
gdb -q /abs/path/starry \
  -ex 'set pagination off' \
  -ex 'target remote :1234' \
  -ex "tbreak '<starry_kernel::task::futex::ResolvedFutex>::wake'" \
  -ex 'continue' -ex 'bt 16' -ex 'info args' \
  -ex 'detach' -ex 'quit'
```

如果需要继续运行而只记录一次命中，把 `continue` 放进 `commands`，命中后执行 `disable N` 再继续。

## 6. 慢路径对照记录

从实际分支选择观测点，并在可用的帧中记录 CPU、目标 CPU、任务状态、策略、锁/guard token 和 `$pc`。当前 ax-task 将运行时接入与切换放在 `runtime`，调度状态与唤醒事务放在 `sched`；`TaskSystem` 的类型定义位于 `task_system::model`，不要用重导出路径猜测 ELF 名称。

| 阶段 | 当前定义与调用点 | 观测边界 |
| --- | --- | --- |
| futex 选择 | `kernels/starry/src/syscall/sync/futex.rs` 的 `sys_futex`；`kernels/starry/src/task/futex.rs` 的 `ResolvedFutex::wake`、`collect_futex_wakes`、`wake_batch` | bucket 锁下选择 waiter，释放锁后提交唤醒批次 |
| 普通线程唤醒 | `components/runtime/ax-task/src/thread/handle/wake_batch.rs` 的 `ThreadWakeBatch::wake_all`；`thread/handle/mod.rs` 的 `ThreadWakeHandle::wake`；`runtime/context.rs` 的 `wake_thread_from_current_cpu` | 包装函数可能内联；只有源码命中时不能宣称断点可用 |
| 调度唤醒事务 | `components/runtime/ax-task/src/sched/system/task_system/dispatch/wake/request.rs` 的 `TaskSystem::wake_thread_from_current_cpu`、`wake_thread_source`；同目录 `activation.rs` 的 `activate_waking_thread_locked` | 确认实际走入激活分支；已有通知或仍在运行的任务不一定立即入队或切换 |
| 执行切换 | `components/runtime/ax-task/src/runtime/switch/dispatch.rs` 的 `execute_switch_plan` | 消费已提交的切换计划，继续到切换完成阶段；不是每次唤醒都会经过此点 |
| 用户返回 | `kernels/starry/src/syscall/mod.rs` 的 `handle_syscall`；`components/runtime/ax-runtime/src/thread/user_entry.rs` 的 `UserExecutionContext::enter`；`guard/mod.rs` 的 `prepare_user_return` | `enter` 先准备用户返回，再消费私有 `PreparedUserEntry`；按当前调用链定位验证边界 |

下面给出完整名称候选。先与本轮 `nm -C`/`info functions` 输出逐字核对，只设置已确认存在的断点；优化后缺少某个包装符号时，改查它的实际调用者或对应指令，不用近似同名函数替代。

```gdb
info functions wake_thread_from_current_cpu
info functions activate_waking_thread_locked
info functions execute_switch_plan
break 'starry_kernel::syscall::sync::futex::sys_futex'
break '<starry_kernel::task::futex::ResolvedFutex>::wake'
break '<ax_task::sched::system::task_system::model::TaskSystem>::activate_waking_thread_locked'
break 'ax_task::runtime::switch::dispatch::execute_switch_plan'
break 'ax_runtime::guard::prepare_user_return'
break '<ax_runtime::thread::user_entry::UserExecutionContext>::enter'
```

futex 唤醒中，bucket/domain 查找、阻塞状态转换、就绪队列入队和真正 context switch 通常是语义必需的；重复的 `Arc` 克隆、调度实体快照、全量 guard 校验、无必要的远端通知或统计发布才是优先审计对象。用户返回中，need-resched/信号/地址空间代数检查是必需的；每次 syscall 都重新做不变的上下文验证可能形成通用固定成本。

## 7. 结束会话

```gdb
detach
quit
```

随后通过 QEMU monitor 的 `Ctrl-a x` 或项目脚本正常退出，并确认没有遗留 `qemu-system-*`/`gdb` 进程。不要用杀掉整个工作区进程的宽泛命令。
