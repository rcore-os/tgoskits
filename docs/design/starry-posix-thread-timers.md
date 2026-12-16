# StarryOS 线程定向 POSIX 定时器

## 问题与验收

Alpine Vim 9.2.1202 使用 SIGEV_THREAD 实现输入超时。musl 先创建辅助线程，再以 SIGEV_THREAD_ID 和内部实时信号请求 timer_create。现有实现拒绝该通知方式，返回 EINVAL，导致 Vim E1286，影响 Esc 模式切换。

验收要求为线程定向信号仅到达同一进程的指定线程，携带 SI_TIMER 与 sigev_value。退出或其他进程的线程不能作为新目标，已有目标退出后不得改为进程投递。SIGEV_SIGNAL 与 SIGEV_NONE 的现有操作继续工作。musl 回调及真实 Vim 编辑、Esc、保存退出均需验证。

## 基准与既有能力

- [Linux v6.12 posix-timers.c](https://github.com/torvalds/linux/blob/v6.12/kernel/time/posix-timers.c) 的 good_sigevent、do_timer_create 和 posix_timer_event 定义校验、状态所有者及通知目标。
- [musl v1.2.5 timer_create.c](https://git.musl-libc.org/cgit/musl/tree/src/time/timer_create.c?h=v1.2.5) 说明 SIGEV_THREAD 转换。
- 仓库已有进程所有的 PosixTimerTable、代际 AlarmSlot、PidView/PidIdentity 与 send_signal_to_task。现有系统用例缺少线程定向 POSIX 定时器的完整证明，LTP 已选项目仅覆盖 timerfd。

临时使用 BusyBox vi 或关闭 Vim 超时不能满足 Vim 兼容性。将线程通知改为进程通知会使辅助线程无法可靠接收内部信号。选择扩展既有表和信号边界，无需新增后台任务或登记表。

## 所有权与同步

进程继续拥有定时器表，alarm worker 继续通过进程身份扫描。创建时按调用线程的 PID 命名空间解析目标，确认属于同一进程后保存稳定 PidIdentity 引用，避免到期时按数字 TID 重新查找。退出线程的 live_task 消失，到期通知丢弃。删除及 exec 清表释放目标引用。

定时器元数据仍由原 Mutex 保护，收集到期结果时复制目标引用，锁外执行通知和 alarm 更新。沿用 AlarmSlot 代际校验，保留已有替换、取消和 exec 的陈旧事件拒绝边界。没有新增锁或原子变量。

用户 sigevent 通过当前任务用户内存接口完整复制。只解释整数和 union 的值，不解引用用户指针。时钟先于通知目标校验。创建失败不登记定时器，timerid 复制失败沿用删除回滚。

## 范围、回滚与审查

此改动只补充通知目标，未增加 CPU 时钟支持，也不修改 POSIX 定时器排队、overrun 或绝对时间算法。每个线程定向定时器及在途到期结果额外持有一个引用。回滚源码并重启即可，无持久数据迁移。此 Linux ABI 和信号路径需要领域审查，本文及回归证据供合入前审查使用。

## 验证计划

复用 qemu/system 共享启动，新增一个完整 POSIX 定时器功能程序，不新增 QEMU 配置或默认独立启动。先在 Linux 对照，然后在未修复内核确认同一程序因 SIGEV_THREAD_ID 返回 EINVAL 而失败，再修复后验证。采用 cargo fmt、cargo xtask clippy --package starry-kernel --jobs 1 及定向 QEMU。标准库入口按实际软件包选择结果记录。真实 Vim 另在独立演示镜像快照验证，不触碰当前用户实例。
