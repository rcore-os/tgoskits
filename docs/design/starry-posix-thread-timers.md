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

周期定时器到期时，`ExpiryOutcome::apply` 在锁外查找目标线程。如果线程已经退出，`PosixTimerTable::stop_thread_alarm` 在表锁内核对定时器 ID、槽位和代际，取消当次调度并更新进程的活动标志，再在锁外清理队列。并发的 `timer_settime` 如果已替换代际，旧事件就不能撤销新设置。`do_exit` 在同一 `thread_group_update` 门控下发布 `begin_exit`，定向发送也持有该门控。信号管理器再通过共享的处置锁串行化 `begin_exit` 与 `try_send_signal`。如果退出先发布，发送结果表示目标已退出，内核不入 pending、不处理 SIGCONT 的恢复副作用，也不唤醒 signalfd，并停止该 timer 的周期 alarm。

`AlarmSlot::is_armed` 表示内核是否需要安排唤醒。停止唤醒后，进程仍持有定时器 ID、周期和期限。参照 Linux [信号目标查找](https://github.com/torvalds/linux/blob/7b20d05fd38de8e0be168956f6fd241d750c7d69/kernel/signal.c#L2056) 和 [周期回读](https://github.com/torvalds/linux/blob/7b20d05fd38de8e0be168956f6fd241d750c7d69/kernel/time/posix-timers.c#L684-L746)，`PosixTimer::remaining_ns` 按经过的整周期计算到下一个周期的剩余时间，供 `timer_gettime` 和 `timer_settime` 的旧值共用。显式解除定时后剩余时间为零。

## 范围、回滚与审查

此改动覆盖线程定向通知和目标退出后的周期调度。CPU 时钟、信号排队和 overrun 计算沿用原有实现。每个线程定向定时器及在途到期结果额外持有一个引用。回滚源码并重启即可，无持久数据迁移。此 Linux ABI 和信号路径需要领域审查，本文及回归证据供合入前审查使用。

## 验证计划

历史 `qemu/system/test-posix-timers` 曾验证真实线程退出后仍可查询、解除和删除定时器，并核对信号没有误投；该程序已退出，所述线程退出后的用户态场景未由选定 LTP 接管。内核用例 `periodic_timer_stops_waking_after_target_exit` 使用可控的到期时间，直接检查目标退出后队列中是否仍有该定时器，并在旧到期事件处理期间重新设置定时器，验证新的唤醒仍然有效。`periodic_timer_rejects_a_target_exiting_before_pid_retirement` 将线程停在 `begin_exit` 已发布、PID runtime link 尚未退休的窗口，验证定向 `SIGCONT` 不进入 pending、不推进进程继续代际，且周期 alarm 被停止。这些用例当时复用了既有 QEMU 启动批次。
