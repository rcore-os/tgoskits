# Starry syscall 测试续迁记录

## inotify_add_watch 与 LTP 20260529 候选探测

按固定 LTP `20260529`（`3a64d78f58bdceba93ed321e91215fb969a047ed`）源码补充 `inotify07`、`inotify08`、`inotify10`、`inotify12` 至 `probe-cases.txt`，并在 `minimum-passes.txt` 中按源码核定 7 项完成门槛（`inotify01: 7`、`inotify02: 9`、`inotify04: 5`、`inotify07: 4`、`inotify08: 3`、`inotify10: 10`、`inotify12: 9`）。现有共同清单中的 `inotify_init1_01`/`inotify_init1_02` 仅覆盖描述符初始化标志，不接管 `inotify_add_watch` 与生命周期语义。

在 `x86_64` 临时选入 7 项候选后逐项执行 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/<case>`，实测结果如下（日志位于实施机 `/tmp/starry-inotify-ltp-probes/x86_64-<case>.log`）：

| 候选 | 源码门槛 | `x86_64` 实测结果 | 失败原因（独立设施缺口，非 PR #3268 语义缺陷） |
| --- | --- | --- | --- |
| `inotify01` | 7 TPASS | 0 TPASS / 7 TFAIL（status=1） | StarryOS 正常发出 `IN_MODIFY`/`IN_CLOSE_WRITE`，但尚未实现 `IN_ATTRIB`、`IN_OPEN`、`IN_ACCESS`、`IN_CLOSE_NOWRITE` |
| `inotify02` | 9 TPASS | 0 TPASS / 9 TFAIL（status=1） | StarryOS 正常发出 `IN_CREATE`/`IN_CLOSE_WRITE`/`IN_DELETE`，但尚未实现 `IN_ISDIR\|IN_ATTRIB`、`IN_OPEN`、`IN_MOVED_FROM`、`IN_MOVED_TO`、`IN_MOVE_SELF` |
| `inotify04` | 5 TPASS | 2 TPASS / 3 TFAIL（status=1） | `rmdir` 的 `IN_DELETE_SELF` 与 `IN_IGNORED` 2/2 `TPASS`；`unlink` 阶段缺少 Linux `fsnotify_link_count` 的 `IN_ATTRIB` |
| `inotify07` | 4 TPASS | 0 TPASS / 1 TCONF（status=32） | `tst_test.c:1576: TCONF: The ext2 filesystem is not supported`（上游 `.mount_device=1` 默认挂载 ext2，且后续依赖 `/proc/sys/vm/drop_caches` 与 `IN_ATTRIB`/`IN_OPEN`） |
| `inotify08` | 3 TPASS | 0 TPASS / 1 TCONF（status=32） | 同 `inotify07`，`TCONF: The ext2 filesystem is not supported` |
| `inotify10` | 10 TPASS | 0 TPASS / 1 TBROK（status=2） | 仅监听 `IN_ATTRIB`/`IN_OPEN` 并阻塞 `read()`，30s 后触发 `Test timeouted, sending SIGKILL!` |
| `inotify12` | 9 TPASS | 6 TPASS / 3 TFAIL（status=1） | 3 组事件的 6 项 `IN_MODIFY` / `IN_ONESHOT` / `IN_EXCL_UNLINK` 断言 **6/6 `TPASS`**；3 项 `TFAIL: Could not parse inotify fdinfo` 因 `/proc/<pid>/fdinfo/<fd>` 尚未输出 `inotify wd:... ino:... sdev:... mask:...` |

因上述 7 项候选均受超出本 PR 范围的独立设施缺口阻塞（未修改上游、未放宽 wrapper 或超时），均保留在 `probe-cases.txt` 与 `minimum-passes.txt` 作为候选，不加入 `cases.txt`。原生回归 `tests/system/starry/qemu/standard/system/fs/bugfix-inotify-add-watch` 的 12 项系统级场景（掩码与 `fd`/`path` 错误优先级、`IN_ONLYDIR`/`IN_DONT_FOLLOW`/`IN_MASK_CREATE`/`IN_MASK_ADD`/`IN_ONESHOT`/`IN_EXCL_UNLINK`、`MAY_READ` 权限校验、硬链接与 `dup` 最后关闭延迟退休、`rmdir` 清 `IN_ISDIR`、`rename` 与同名替换、单 fd `unlink` 事件顺序、短缓冲 `EINVAL` 与 `PROT_NONE` copy-fault `EFAULT`、无 `IN_DELETE_SELF` 仍发 `IN_IGNORED`）无正式 LTP 接管，全部保留；内部双索引一致性与父子写事件派发顺序由 `kernels/starry/src/file/inotify.rs` 单元测试确定性覆盖。

四架构本地验证（`efacf843d`，日志位于 `/tmp/starry-inotify-ltp-probes/final-<arch>-*.log`）全部通过：`bugfix-inotify-add-watch` 在 `x86_64`/`aarch64`/`riscv64`/`loongarch64` 均 1/1 `PASS`；正式 `qemu/system/ltp-syscalls` 分别为 `x86_64` 284/284、`aarch64` 281/281、`riscv64` 281/281、`loongarch64` 280/280 全部通过。

## TCP 半关闭与 IPv6 地址探针

合入 `dev 33ab5505f7` 后，继续对照两个原生 socket 测试。原
`tcp-half-close-shutdown` 检查 TCP `SHUT_WR` 后对端发送、本端 `poll`
唤醒及数据读取；现有 `shutdown01` 使用 Unix socket，不能证明这些 TCP
场景，原断言按本轮取舍退出。`shutdown02` 在 x86_64 有 3 项 TPASS，
但未连接 socket 的预期 `ENOTCONN` 实际成功而 TFAIL，不接入。

原 `af-inet6-v4mapped` 检查 IPv6 映射地址和 `IPV6_V6ONLY`；其中
写 1 后预期读回 0 及原生 `::1` 返回映射地址与 Linux 语义不一致。
候选 `bind04` 的 6 个通信场景通过后，在 SCTP 报 `TCONF`，不接入；
`bind05` 此前也因 UDP-Lite 报 `TCONF`。原测试与未承接断言退出，
两个历史议题继续保留。候选日志为 `/tmp/pr3537-round2-bind04-x86_64.log`
和 `/tmp/pr3537-round2-shutdown02-x86_64.log`。

基于 `dev 33ab5505f7`，x86_64 完整 `qemu/system` 的 452 个 system
条目及物理读错配置通过；282 个正式 LTP 条目逐项核对无遗漏或重复，
两个退出程序均未运行。日志为 `/tmp/pr3537-round2-system-x86_64.log`。
主线 someboot 新增错误枚举的 12 项公共说明已补齐，仓库文档覆盖率由
先前 CI 的 99.96% 恢复到本地检查的 100%。

## 管道字节计数与 Unix pathname 续迁

基于合入 `dev 5ecaec91ac` 的 PR，新增上游 `pipe12`，验证非阻塞管道的
满管道 `EAGAIN`、短写和写端 `FIONREAD` 字节数。上游三个场景各有两项
通过断言，`minimum-passes.txt` 要求至少 6 项。x86_64、AArch64、RISC-V、
LoongArch 定向 QEMU 均完成 6 TPASS；日志为
`/tmp/pr3537-pipe12-<架构>.log`。原普通文件 `FIONREAD` 的偏移和 EOF
边界，以及管道读端计数没有被该上游测试承接，按本次取舍退出。

Unix pathname 原测试部分依赖已接入的 `bind03`，但后者使用流式 socket，
不等同原数据报场景。候选 `bind05` 在 x86_64 的 pathname 和 abstract
数据报通信各有 TPASS，随后 UDP-Lite 返回不支持并报告 TCONF，故未加入
正式清单；原数据报通信、非 root 文件所有权及 unlink 等场景退出。
详细对应与覆盖损失见 [`migration.csv`](migration.csv)。

合入 `dev 5fdc0ed908` 时，主线在此前退出的七个 syscall 测试中新增了
挂载命名空间、inode 初始时间、procfd 重开、socket 选项和 fd 表交互等
场景。按同一取舍，这些新增场景未作为原生测试保留，也未被声明为已由
LTP 等效覆盖；具体损失逐项追加在迁移账本。

合入 `dev 5fdc0ed908` 后再次执行四架构 `pipe12` 定向 QEMU，均为
6 TPASS；x86_64 日志为 `/tmp/pr3537-pipe12-newdev-x86_64.log`，其余
架构日志为 `/tmp/pr3537-pipe12-detached-<架构>.log`。

继续核对主线新增的动态 fd 表检查：`kcmp02` 检查无效进程、非法类型及
无效 fd 的错误返回，在四架构定向 QEMU 均达到 6 TPASS，加入共同清单并
设置完成门槛。`kcmp01` 的跨进程比较在 x86_64 返回 `EOPNOTSUPP`，未
接入；原文件身份排序、线程私有文件表和错误优先级等检查退出。主线另有
未接入 CMake、没有调用方的 `parts_kcmp.c`，原本不会运行，现一并清理。
日志为 `/tmp/pr3537-newdev-kcmp0{1,2}-x86_64.log` 和
`/tmp/pr3537-kcmp02-<架构>.log`。合并主线后 `bind05` 重试仍在 UDP-Lite
报告 `TCONF`，日志为 `/tmp/pr3537-newdev-bind05-x86_64.log`。

主线新增的 `test-ioprio` 与 `test-timer-slack` 按同一规则迁移。共同清单
新增 `ioprio_get01`、`ioprio_set02` 和 `ioprio_set03`，分别要求至少
1、3、3 项 TPASS；四架构定向 QEMU 全部达到门槛。它们检查 I/O 优先级
读取、合法范围和非法值错误，原 `CLONE_IO`、线程及进程组选择、权限、
调度默认值、exec 与退出生命周期不由这些用例接管。`ioprio_set01` 在
x86_64 报告优先级越界 `TCONF`，未接入。

`prctl08` 在 x86_64 的基本定时器容差调用得到 10 项 TPASS，但因缺少
`/proc/self/timerslack_ns` 报 `TCONF`，整体未接入；原 timer slack
宽参数、线程隔离、fork/exec 和调度策略生命周期断言退出。候选日志为
`/tmp/pr3537-newmain-<用例>-x86_64.log`，其他三架构的 ioprio 日志为
`/tmp/pr3537-ioprio-group-<架构>.log`。

基于 `dev 5459375dc3` 的最终迁移版本，x86_64 完整 `qemu/system` 通过
454 项 system 检查，另通过物理读错配置；282 个正式 LTP 条目逐项比对
无缺漏、额外或重复。日志为 `/tmp/pr3537-system-final-x86_64.log`。
随后合入 `dev 968bfc55c7`，新增主线 Studio 和 someboot 模块更新。
合入后 `user-ns-permissions-depth` 在 x86_64 定向 QEMU 通过；日志为
`/tmp/pr3537-final-userns-latest-main.log`。

主线新增的 `test-user-namespace-ids` 侧重用户命名空间中凭据、proc 映射、
socket 凭据与 exec 的系统交互；`user-ns-permissions-depth` 则检查映射
授权与嵌套深度限制。两者的系统交互和限制场景不同，继续分别运行。
后者原有的子进程辅助函数在 `fork` 失败时会误报通过：对同一函数注入
`fork` 失败后，修复前产生两项 PASS，修复后产生 FAIL。

## 剩余 syscall 用例迁移

本轮以 `dev 74f7377351` 开始，逐项对照固定 LTP 20260529 源码与现有原生用例。
按本轮决定，未被正式 LTP 承接的 syscall 场景退出；每项退出内容和候选验证边界
见 [`migration.csv`](migration.csv)。设备指令、procfs 内容和系统装配测试保留。

新增共同用例 `creat01`、`futex_cmp_requeue02`、`shutdown01`、
`timer_delete02`、`timer_gettime01`；`getrlimit03` 仅加入 x86_64、AArch64 和
RISC-V，LoongArch 的旧入口未通过。上述共同项分别在四架构完成新增的最少
TPASS 契约，`getrlimit03` 在前三架构各 16 TPASS。单项和架构候选日志位于
实施机 `/tmp/tgoskits-ltp-continuation-probes/`；最终累计 system 验证另记。

`timer_create01` 虽在上游源码中存在，x86_64 根文件系统内既无对应 runtest 条目
也无二进制；不能将其算成执行失败或通过。固定 LTP `recvmsg02` 的一处上游
内容比较失败分支也输出 TPASS，不能据此声称它验证了相应数据内容。

原 `setns-requires-cap-sys-admin` 移除 setns 专项断言后，更名为
`user-ns-permissions-depth`，保留 uid/gid 映射和用户命名空间深度系统检查；
x86_64 定向 QEMU 已通过。

变基到 `dev 07e010fd01` 后，使用 `cargo xtask starry test qemu --arch <架构>
-c qemu/system` 串行完成四架构验证。AArch64 的四个运行配置均通过：普通
system 411/411、perf 23/23、root-growth 1/1、readonly-mount 1/1。

| 架构 | 完整 system | 正式 LTP 实际通过 |
| --- | --- | --- |
| x86_64 | 439/439 | 277/277 |
| AArch64 | 411/411，另有上述三个配置 | 274/274 |
| RISC-V | 436/436 | 274/274 |
| LoongArch | 435/435 | 273/273 |

逐架构日志为 `/tmp/tgoskits-ltp-continuation-probes/final-system-<架构>.log`。
按共同及架构清单核对通过标记，各架构均无遗漏、额外项或重复项；
LoongArch 未执行 `getrlimit03`。


## 旧版 pilot 文件接口

以 `dev 472d5f4ced` 为基准，新增 `mknod01`（7 TPASS）、`stat02`（2 TPASS）、`statfs02`（6 TPASS）。固定 LTP 20260529 在四架构达到相同的完成数量。
原生 `syscall-test-ltp-pilot-min` 删除已迁入口的多组件长路径断言，保留对原始 `SYS_creat`、`SYS_eventfd` 的检查。
`inotify01` 和 `inotify04` 的事件序列未通过，`inotify_add_watch` 长路径检查继续执行。

完整 x86_64 system 通过 460/460，共同清单共 265 项，x86_64 连同专用清单共 268 项且全部通过。
接管行为与退出的参数组合逐项见 [迁移账本](migration.csv)。

## 信号、套接字和文件路径

基于 `dev 472d5f4ced` 加入 `chdir04`、`chroot03`、`connect01`、
`name_to_handle_at02`、`pause02`、`socket01`。固定 LTP 20260529 在 x86_64、
AArch64、RISC-V 和 LoongArch 分别达到同一组断言门槛，依次为 3、5、7、9、1、9 TPASS。

`name_to_handle_at02` 修复前 7 项通过、2 项失败，修复后 9 项通过。
`connect01` 修复前在连接 `0.0.0.0` 的准备步骤中断，修复后 7 项通过。
连接准备完成后，`recvfrom01`、`sendmsg01` 和 `sendto01` 仍有其他断言失败。
`getrlimit03` 在 LoongArch 所选旧入口仍返回 `ENOSYS`，原生测试继续验证旧入口。

本轮撤下 3 个原生程序，并迁出 3 个混合程序的同入口断言。
完整 x86_64 system 通过 457/457，其中 265 个正式 LTP 均已执行并通过。
共同清单 262 项。原测试退出的参数和组合见 [迁移账本](migration.csv)。

## 剩余 C 程序续迁

以 `dev 246a04a8f6` 为基准，从 200 个原生 C 程序中继续迁移。撤下 4 个程序，
精简 5 个混合程序，复用已有 LTP 并新增 `listen01`、`open_tree01`、`setns01`。
退出场景逐项见 [迁移账本](migration.csv)。

`setns01` 在修复前有五个普通文件描述符场景错误返回 `EBADF`。修复后四种
架构都取得 25 项 TPASS。`listen01` 在四架构各有 3 项 TPASS，`open_tree01`
在 ext4、vfat、tmpfs 上各有 2 项 TPASS。

最终 x86_64 完整 system 通过 453/453，核对所有 259 个正式 LTP 用例已执行。
共同清单为 256 项，x86_64 专用清单为 3 项。Clippy 84 项全部通过。

## 定位读写、套接字名称与共享内存

基于 `dev 246a04a8f6` 继续迁移，沿用 LTP `20260529`。本轮撤下 28 个原生程序，
精简 3 个程序中已有 LTP 覆盖的断言，退出的场景逐项见 [迁移账本](migration.csv)。
共同清单从 239 项增至 253 项，x86_64 连同 3 个专用条目共 256 项。

新增 `clone302`, `delete_module02`, `fsopen01`, `getpeername01`, `getsockname01`, `ioctl03`, `memfd_create02`, `setgid01`, `setgid02`, `setns02`, `shmctl08`, `shmdt01`, `shmdt02`, `shmget04`。

`clone302`、`getpeername01`、`getsockname01` 和 `memfd_create02` 修复后分别达到
12、7、6 和 14 项 TPASS。`shmctl08` 和 `shmget04` 修复后分别达到 6 和 3 项
TPASS。`fsopen01` 在 ext4、vfat、tmpfs 上分别完成两种标志组合。
共同清单生成器复核通过的用例，未通过的候选继续记录在案。

最终 x86_64 `qemu/system` 通过 454/454，全部 256 个 LTP 用例和本轮涉及的
31 个接管用例均实际运行。撤下的程序已退出运行清单，三个精简后的原生程序通过。
LoongArch 以最终组权限校验单独复验 `shmget04`，取得 3 项 TPASS。

## 描述符、内存与命名空间

本轮基于 `dev` 的 `f0f03da603`，使用固定的 LTP `20260529`。撤下 25 个原生程序，新增 7 个 LTP 用例。共同清单从 211 项增至 218 项。
新增用例为 `dup3_01`、`dup3_02`、`getrlimit01`、`getrlimit02`、`syslog12`、`unshare01`、`unshare02`。

已有 LTP 用例接管消息队列发送、带管道描述符的 `fsync`、挂载、内存映射、epoll
和 futex 等入口。原程序中未接管的参数、时序和后置条件逐项见
[`migration.csv`](migration.csv)。

候选清单试跑为 x86_64 48/51、AArch64 48/51、RISC-V 48/51、LoongArch 48/51。共同集生成器从四份日志中筛选通过的用例，核对上游
`TPASS` 下限。未接入的候选包括 `memfd_create01`、`memfd_create02`、`pivot_root01`，对应原测试继续执行。

最终 x86_64 `qemu/system` 通过 491/491，核对了 41 个接管用例都实际执行，
以及撤下的 25 个程序已退出运行清单。

## 文件描述符、进程等待和内存映射

本轮从 `dev` 的 `ba17145098` 开始，沿用 LTP `20260529`。原生程序退出后，同一
syscall 继续由 LTP 执行。原测试中未承接的参数组合、时序和后置条件逐项记在
[`migration.csv`](migration.csv)。

- 打开文件、重命名、文件偏移、记录锁、`execve` 和其他已覆盖入口复用正式清单中的用例。
- 新增通过四架构定向测试的用例，完成数量按固定上游源码中的断言设定。
- `getpeername01`、`getsockname01` 和 `getdents01` 在上一批 x86_64 探测中未通过，
  对应原生程序继续运行。未通过的 `close_range01`、`msync03` 和 `sendfile07`
  继续作为候选记录，相同 syscall 由本轮通过的其他用例接管。

本轮撤下 41 个原生程序，共同清单从 194 项增至 211 项。新增 17 项为 `close_range02`、`dup201`、`dup202`、`dup203`、`epoll_ctl01`、`mremap01`、`mremap02`、`mremap03`、`msync01`、`msync02`、`personality01`、`sendfile02`、`sendfile03`、`setgroups02`、`waitid02`、`waitid03`、`waitid04`。

四架构定向验证通过，x86_64 37/37、AArch64 37/37、RISC-V 37/37、LoongArch 37/37。清单生成器复核四架构日志及完成数量。
`personality01` 在 x86_64 校验 19 个值，其余三种架构校验 18 个值。
上游仅在 x86_64 启用 `PER_LINUX32`。
[固定的上游用例](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/personality/personality01.c)

最终 x86_64 的 `qemu/system` 通过 509/509。从最终日志核对了全部接管用例已运行，
以及撤下的程序已退出运行清单。


## 1. 范围与基准

本轮从 `origin/dev e8c2e66466682528d64e4b8102d5940333beaabb` 开始，继续上一轮已合入的 PR #2322。LTP 固定为 `20260529`、提交 `3a64d78f58bdceba93ed321e91215fb969a047ed`；Linux 对照仍为 v7.1、提交 `8cd9520d35a6c38db6567e97dd93b1f11f185dc6`。本轮先按名称审计 `bugfix-*`，首个可在现有功能内修复的普通缺陷为 `linkat` 绝对目标路径错误校验 `newdirfd`；完成该修复及此前成功迁移后停止新增候选。

### 1.1 执行与提交

`cases.txt` 是实际累计执行集合，`probe-cases.txt` 保存候选。探测期间临时选择候选集合，探测日志与最终累计验证分别保存；失败候选保留在候选清单，不进入最终执行集合。每个原程序只在对应 LTP 完成四架构验证后单独提交，共用用例只安装一次；提交主题写入 `migration.csv` 以免变基使账本 hash 失效。

### 1.3 本轮首个缺陷

`bug-linkat-flags-symlink` 的原测试首先按固定 LTP `linkat01.c` 进行等效审计。LTP 用例第 11、15 项使用绝对目标路径，同时传入非目录或无效 `newdirfd`；Linux v7.1 的 `filename_linkat()` 通过 `filename_create()` 解析目标路径，绝对路径因此忽略该描述符。Starry 原实现直接以 `new_dirfd` 调用 `with_fs()`，修复前分别返回 `ENOTDIR`、`EBADF`，修复后把绝对目标路径的解析基准改为 `AT_FDCWD`。

同一 LTP 用例提供确定性红绿证据：修复前累计 x86_64 集合 `total=90 passed=88 failed=2`，修复后移除不适用的 `linkat02` 后 `total=89 passed=89 failed=0`，`linkat01` 22 项全部 `TPASS`。原测试中 symlink 目标类型、坏用户指针的非法 flags 优先级和 `EEXIST` 等断言，以及 `linkat02` 依赖 ext2 工具的错误组合没有由 `linkat01` 承接，均记录为覆盖损失；不通过放宽 wrapper 或隐藏 `TCONF` 接入。

### 1.2 覆盖边界

部分替代逐条列出未承接断言，不能将同一 syscall 的其他输入视为完整等效。IPv6、fallocate 和 fchmodat2 已记录的失败项本批不重新修复。`bug-fb0-offset` 直接检查 framebuffer 设备偏移，属于设备验证，保留。尚未完成等效审计或缺少通过候选的锁测试也保留，不因旧账本标注“待清理”就直接删除。

## 2. 逐项映射

每小节记录原程序的输入、生命周期断言和上游承接范围。上游源码链接固定到 LTP 提交；日志保存在实施机器 `/tmp/starry-ltp-next-evidence/`。

### 2.8 linkat 路径与 flags

`bug-linkat-flags-symlink` 部分替换为 [linkat01.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/linkat/linkat01.c)。该用例承接相对和绝对源/目标路径、目录描述符边界、跨设备链接、目录链接及非法 flags 的 22 项断言。固定 Linux v7.1 的 [`filename_linkat()`](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/fs/namei.c#L5808-L5883) 先校验 flags，再解析源路径和目标路径；目标路径为绝对路径时，`newdfd` 不参与路径起点选择。

Starry 调用链为 `sys_linkat` → `resolve_at` → `with_fs`/`FsContext::resolve_nonexistent` → `Location::link`。原实现只在源路径的 `resolve_at` 中处理绝对路径，目标路径无条件进入 `with_fs(new_dirfd, ...)`。修复后目标路径以 `/` 开头时改用 `AT_FDCWD`，所以 LTP `linkat01` 第 11、15 项从 `ENOTDIR`、`EBADF` 恢复为成功；这也是本轮首个普通可修复缺陷，之后停止探索新的候选。

未承接的原断言包括：flags=0 对 symlink 本体的硬链接、`AT_SYMLINK_FOLLOW` 对目标文件的硬链接内容、坏 old/new 用户指针下非法 flags 的优先级以及已存在目标的 `EEXIST`。固定 LTP [linkat02.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/linkat/linkat02.c) 还覆盖过长路径、ELOOP、EACCES、EROFS、EMLINK，但当前镜像没有 `mkfs.ext2`，运行结果为 `TCONF`，因此没有接入累计集合；原测试只删除已被 `linkat01` 部分承接的专属程序，覆盖损失保留在账本中。

x86_64 修复前日志为 `/tmp/starry-ltp-next-evidence/` 中本轮基线输出，显示累计 90 项中 88 项通过、`linkat01` 两项失败；修复后四架构日志 `linkat01-{x86_64,aarch64,riscv64,loongarch64}-green.log` 分别显示累计 `89/89`、`87/87`、`87/87`、`87/87`，且 `linkat01` 均为 22/22 `TPASS`。完整 `qemu/system` 日志 `full-system-{x86_64,aarch64,riscv64,loongarch64}.log` 分别显示 `515/515`、`513/513`、`513/513`、`513/513`，外层均为 `PASS`。

### 2.9 fcntl14 恢复与三个旧 C 锁测试的清理

`bug-fcntl-len-negative`、`bug-fcntl-posix-lock` 和 `bug-fcntl-whence` 曾被尝试部分替换为 [fcntl14.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/fcntl/fcntl14.c)。上游默认执行两个变体，每个变体完成 5000 次父子进程锁操作；父进程设置随机 `F_RDLCK`/`F_WRLCK`，子进程通过 `F_GETLK` 检查持锁 pid 和类型，再验证冲突时 `F_SETLK` 返回 `EWOULDBLOCK`、无冲突时可以加锁。正式接入要求两个变体都产生 `TPASS`。

最初按评审提议撤回：x86_64 CI 的第一个变体曾在 38.957 秒处超时。PR #2472 在 `cases-x86_64.txt` 恢复上游原用例，并以 `minimum-passes.txt` 中的 `fcntl14 2` 要求两个变体全部完成；不降低默认 5000 次操作数、不增加 `LTP_TIMEOUT_MUL`，也不改变 38 秒上游超时。较早的本地 x86_64 同一原始配置曾连续六轮得到 2 TPASS，但提交 `c0b8173e28` 的 x86_64 CI 第一变体在 39.057 秒失败；叠加退休 MM、memfd 与 COW 优化的提交 `1d45b580ee` 在 x86_64 CI 的第一变体仍于 39.040 秒超时。最终 VMA 优化后的提交 `117f7e99cf` 在 x86_64 CI 获得两次 5000 操作 `TPASS`，完整 system `511/511` 通过；该轮再次重基后的 head 当时仍待重新验证。其他架构未把该用例列入正式集合。[#2341](https://github.com/rcore-os/tgoskits/issues/2341) 在该阶段保持开放，后续状态见 2.10 节。

叠加退休 MM、memfd 与 COW 优化后，本地旧分组命令中的 `fcntl14` 曾得到 `2 TPASS`、耗时 69.810 秒，但目标结束后主动停止了剩余 LTP，不能宣称整组通过。变基到当时的 `origin/dev 9722a5e0fb` 后，使用新接入的 `-c qemu/system/ltp-syscalls/fcntl14` 单例运行，追加 VMA 非替换插入免全树查重和 fork 复用匹配的父 `MappingGroup` 之前，第一变体通过、第二变体在 75.527 秒处超时，见 `/tmp/pr2472-latest-dev-fcntl14-20260923.log`；追加后连续三轮单例各得 `2 TPASS` 且外层 `xtask` 退出成功，用时 56.127、56.608、54.879 秒，日志为 `/tmp/pr2472-latest-dev-fcntl14-vma-opt-20260923.log`、`/tmp/pr2472-latest-dev-fcntl14-vma-opt-r{2,3}-20260923.log`。当时再次重基至 `origin/dev 2896e4c94c` 后，从 tgosimages v0.0.14 重新解出带 OpenRC 0.63 的 rootfs，定向单例在未改变 5000 次循环和 38 秒门槛的情况下 `2 TPASS / 0 TBROK`，测试段 60.889 秒，见 `/tmp/pr2472-openrc-dev-fcntl14-refreshed-20260923.log`；该轮新 head 的远端 CI 当时仍待验证。

三个旧 C 测试按本次用户决定清理，不再保留原程序。x86_64 的 `fcntl14` 曾承接跨进程随机正长度锁竞争和 `F_GETLK` 持锁信息（自 #2512 起暂时退出正式集合，见 2.10 节）；其余架构仍只有正式集合中的 `fcntl17`、`fcntl15`、`fcntl34`、`fcntl36` 提供路径级部分覆盖。逐项未承接断言记录在 `migration.csv`：

- `bug-fcntl-len-negative`：负 `l_len` 区间归一化、负长度解锁、`INT64_MIN`、负起点 `EINVAL`；
- `bug-fcntl-posix-lock`：固定 `SEEK_SET` 非阻塞冲突、父解锁后子重试、固定读锁与读写冲突阶段；
- `bug-fcntl-whence`：`SEEK_CUR`/`SEEK_END`、非法 whence 的 `EINVAL`、`F_OFD_GETLK` 相对区间、FIFO 相对区间。

### 2.10 fcntl14 暂时退出 x86_64 正式集合

截至 2026-09-24，[#2512](https://github.com/rcore-os/tgoskits/issues/2512) 记录 `fcntl14` 暂时退出 Starry x86_64 正式测试。本轮从两处活跃清单删除该条目：LTP 正式集合 `tests/system/starry/qemu/standard/system/ltp/ltp-syscalls/cases-x86_64.txt`，以及 syscall app 跨架构共用的完整执行清单 `apps/starry/qemu/syscall-test/syscalls/fcntl.txt`。正式集合的影响仅限于 x86_64，`cases.txt` 与另外三架构的正式集合从未包含该用例；app 清单由各架构共享，默认 `RUN.txt` 不含 fcntl 分组，手动完整运行时启用该分组的架构都会跳过该条目，其中 `fcntl14_64` 保留，没有它也不稳定的证据。`minimum-passes.txt` 的 `fcntl14 2` 完成契约和 `probe-cases.txt` 的候选条目按原样保留。

该用例提供的覆盖是跨进程随机正长度 POSIX 锁区间竞争、`F_GETLK` 返回的持锁 pid 与类型，以及冲突时 `F_SETLK` 返回 `EWOULDBLOCK`。退出后这部分暂时没有替代项：正式集合里仍保留的 `fcntl15`、`fcntl17`、`fcntl34`、`fcntl36` 与 `flock02`、`flock04`、`flock06`、`flock07` 只提供路径级部分覆盖，不能承接随机区间竞争。2.9 节与 4.1 节记录的 2 TPASS 和完整 system `511/511` 属于 PR #2472 接入阶段的证据，不构成本轮门禁覆盖。

恢复时把 `fcntl14` 加回上述两个清单，但必须先满足下表条件，避免再次把间歇通过当作稳定门禁。目前只证实正式集合中的该用例间歇超时，是否与负载有关由 #2512 调查；下表的 38 秒门槛来自正式集合的固定上游超时，app 运行器自身使用 `LTP_TIMEOUT_MUL=20` 与 1800 秒单例超时，不受该门槛约束。

| 恢复条件 | 说明 |
| --- | --- |
| 完成契约 | `minimum-passes.txt` 的 `fcntl14 2` 契约始终保留；恢复清单条目后继续要求两个变体各完成 5000 次父子进程锁操作并输出 `TPASS` |
| 超时门槛 | 仅针对正式 LTP 集合：不降低 5000 次操作数、不增加 `LTP_TIMEOUT_MUL`，在未放宽上游 38 秒超时的前提下通过 |
| 稳定性 | 该用例此前为间歇超时，恢复前须在 x86_64 重复运行得到稳定 `2 TPASS`，并确认完整 `qemu/system` 分组无 `TCONF`/`TBROK`/`TFAIL` |
| 跟踪 | 修复与恢复由 #2512 跟踪，历史超时记录保留在 #2341 与 PR #2472 |

### 2.1 POSIX 锁死锁检测

`bug-fcntl-deadlock` 替换为 [fcntl17.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/fcntl/fcntl17.c)。承接行为：三进程管道同步建立锁等待环；F_SETLKW返回EDEADLK；GETLK核对持锁者及区间。

未承接：原两进程单字节区间；拒绝死锁后显式解锁使另一等待者成功获得锁的后置断言。本项是部分替代，原程序及专属 CMake 清理。

四架构03-candidates-<arch>.log实际通过；fcntl17=1 TPASS；未修改内核或上游测试；最终累计集合另验。提交主题为 `test(starry): migrate POSIX lock deadlock regression to LTP`。

### 2.2 OFD 锁竞争

`bug-fcntl-ofd-lock` 替换为 [fcntl34.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/fcntl/fcntl34.c), [fcntl36.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/fcntl/fcntl36.c)。承接行为：不同open形成独立OFD，F_OFD_SETLKW串行化线程写入；七种OFD/POSIX读写组合保证块内容一致。

未承接：非阻塞冲突精确EAGAIN/EACCES、F_OFD_GETLK类型报告、非重叠区间即时成功、close(dup)保留锁、最后close释放锁。本项是部分替代，原程序及专属 CMake 清理。

四架构03-candidates-<arch>.log实际通过；fcntl34=1 TPASS,fcntl36=7 TPASS；未修改内核或上游测试；最终累计集合另验。提交主题为 `test(starry): migrate OFD lock contention regression to LTP`。

### 2.3 关闭描述符释放记录锁

`bug-fcntl-posix-close-release` 替换为 [fcntl15.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/fcntl/fcntl15.c)。承接行为：dup和独立open关闭任一已参与加锁的FD释放本进程锁，其他进程锁保留；独立子进程分别观察关闭前后冲突。

未承接：关闭从未参与加锁的同inode FD这一精确输入；原同进程GETLK和再次加锁本身不能区分锁释放与自有锁。本项是部分替代，原程序及专属 CMake 清理。

四架构03-candidates-<arch>.log实际通过；fcntl15=12 TPASS；未修改内核或上游测试；最终累计集合另验。提交主题为 `test(starry): migrate POSIX close-release regression to LTP`。

### 2.4 flock 共享与排他

`bug-flock` 替换为 [flock02.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/flock/flock02.c), [flock04.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/flock/flock04.c), [flock06.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/flock/flock06.c)。承接行为：同进程不同open的排他冲突及解锁后成功；跨进程共享/排他组合；排他冲突EWOULDBLOCK及错误参数。

未承接：同进程两OFD的共享锁组合；共享锁阻止排他时精确EWOULDBLOCK（flock04只检查失败返回）。本项是部分替代，原程序及专属 CMake 清理。

四架构03-candidates-<arch>.log实际通过；flock02=4 TPASS,flock04=6 TPASS,flock06=4 TPASS；未修改内核或上游测试；最终累计集合另验。提交主题为 `test(starry): migrate flock exclusion regression to LTP`。

### 2.5 flock 信号中断

`bug-flock-blocks` 替换为 [flock02.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/flock/flock02.c), [flock07.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/flock/flock07.c)。承接行为：LOCK_NB排他冲突EWOULDBLOCK；无SA_RESTART处理函数中断阻塞LOCK_EX返回EINTR。

未承接：父进程显式解锁后阻塞者成功获得锁；至少50ms阻塞及非阻塞最多50ms的耗时断言；LTP信号场景仍使用上游一秒睡眠。本项是部分替代，原程序及专属 CMake 清理。

四架构03-candidates-<arch>.log实际通过；flock02=4 TPASS,flock07=2 TPASS；未修改内核或上游测试；最终累计集合另验。提交主题为 `test(starry): migrate interruptible flock regression to LTP`。

### 2.6 私有 futex 等待唤醒

`bug-futex-wait-wake` 替换为 [futex_wait03.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/futex/futex_wait03.c)。承接行为：线程私有FUTEX_WAIT返回0，FUTEX_WAKE准确唤醒一个等待者；LTP先观察主线程睡眠状态。

未承接：传入5秒相对超时及唤醒前把futex字从0写为1的输入；两者均未单独验证用户页缺页情形。本项是部分替代，原程序及专属 CMake 清理。

四架构03-candidates-<arch>.log实际通过；futex_wait03=1 TPASS；未修改内核或上游测试；最终累计集合另验。提交主题为 `test(starry): migrate private futex wake regression to LTP`。

### 2.7 getcwd 缓冲区与路径

`bug-getcwd-syscall-return` 替换为 [getcwd01.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/getcwd/getcwd01.c), [getcwd02.c](https://github.com/linux-test-project/ltp/blob/3a64d78f58bdceba93ed321e91215fb969a047ed/testcases/kernel/syscalls/getcwd/getcwd02.c)。承接行为：raw getcwd坏地址EFAULT、零/短缓冲ERANGE、NULL短缓冲的ERANGE优先；libc getcwd返回当前路径。

未承接：raw成功返回strlen(path)+1的精确数值；固定/tmp返回路径及长度恰好为strlen(/tmp)的NULL短缓冲输入。本项是部分替代，原程序及专属 CMake 清理。

四架构03-candidates-<arch>.log实际通过；getcwd01=5 TPASS,getcwd02=3 TPASS；未修改内核或上游测试；最终累计集合另验。提交主题为 `test(starry): migrate getcwd buffer regression to LTP`。

## 3. 暂缓记录

失败候选没有从候选清单中移除。它们与已通过候选分别记录，不通过更换上游参数、增加超时或删除完成门槛使其进入执行集合。

### 3.1 锁候选失败

`02-lock-probe-x86_64.log` 与旧 CI 记录的是修复前失败：第一个变体曾在 38 秒内 0 TPASS、1 TBROK。旧任务栈缓存、子进程页表失效策略和 `F_GETLK` ABI 回写尝试已经撤回。当前实现由 `PageTableRef::walk_occupied_range()` 缩短稀疏页表扫描，由 `AddrSpace::clear_quiescent_contents()` 对已退休、无 CPU/页表使用者的 MM 一次性拆树并释放 `MappingSlot` 所有权。x86_64 原始 LTP 连续六轮均得到 2 TPASS；没有缩减 5000 次操作、放宽上游超时或降低通过门槛。四架构完整 system 套件均已通过，但其他三架构的正式集合没有执行 `fcntl14`，不能外推 x86_64 的该用例结果。该用例自 #2512 起暂时退出 x86_64 正式集合，见 2.10 节。

`fcntl16` 输出三段 TINFO PASSED，但固定源码没有 TPASS 成功报告，wrapper 以 `0 TPASS, expected at least 1` 返回 1。它实际包含部分解锁场景，纠正旧账本关于无部分释放覆盖的说法；但不能通过把 TINFO 当作 TPASS 接入。`bug-fcntl-partial-wake` 与 `bug-fcntl-setlkw-blocks` 保留，也不只选同一原程序的绿色 OFD 候选掩盖 POSIX 候选失败。

### 3.2 其他保留项

`bug-fcntl-fd-mode-ebadf`、`bug-fcntl-ofd-pid-einval`、`bug-fcntl-posix-exit-release`、`bug-flock-failed-upgrade` 没有在本批建立完整等效映射，保留原程序和具体输入。普通 fcntl 无效 FD、正长度区间或 flock 排他冲突，不能分别证明读写模式不匹配、非零 OFD PID、退出自动释放或失败升级丢弃原共享锁。`bug-fcntl-len-negative`、`bug-fcntl-posix-lock`、`bug-fcntl-whence` 属于例外：本次按用户明确决定清理，未承接断言逐项记录在 `migration.csv` 与 2.9 节，不代表这些行为已被等效覆盖。

### 3.3 独立问题跟踪

每个暂缓问题单独跟踪，共用失败候选关联同一议题，避免为两个原程序重复建单。IPv6 的选项状态与原生地址身份属于不同问题，分别登记；历史问题的议题明确注明尚未在最新 dev 复验。

| 问题 | 议题 | 保留的原程序 |
| --- | --- | --- |
| fcntl14 修复前超时 | [#2341](https://github.com/rcore-os/tgoskits/issues/2341) | x86_64 历史上曾连续六轮得到 2 TPASS 且四架构完整 system 通过；该用例自 #2512 起暂时移出正式集合，恢复条件见 2.10 节；三个旧 C 程序按用户决定清理 |
| fcntl14 暂不进入 x86_64 正式门禁 | [#2512](https://github.com/rcore-os/tgoskits/issues/2512) | 无原程序保留，候选留在 `probe-cases.txt`；正式集合暂不执行该用例，恢复条件见 2.10 节 |
| fcntl16 无 TPASS 完成报告 | [#2342](https://github.com/rcore-os/tgoskits/issues/2342) | bug-fcntl-partial-wake、bug-fcntl-setlkw-blocks |
| ext4 SEEK_HOLE 返回 EINVAL | [#2343](https://github.com/rcore-os/tgoskits/issues/2343) | bug-fallocate-zero-punch |
| fchmodat2 O_PATH 空路径返回 EBADF | [#2344](https://github.com/rcore-os/tgoskits/issues/2344) | bug-fchmodat2-flags |
| IPV6_V6ONLY 状态与绑定约束 | [#2345](https://github.com/rcore-os/tgoskits/issues/2345) | 原 bug-af-inet6-v4mapped 本轮退出 |
| 原生 ::1 端点身份丢失 | [#2346](https://github.com/rcore-os/tgoskits/issues/2346) | 原 bug-af-inet6-v4mapped 本轮退出 |

其他议题未因本次修改而关闭；#2341 记录该用例修复前的超时，#2512 记录本轮暂时移出正式集合及其恢复条件，两者在恢复验证完成前保持开放。后续新增暂缓项仍须记录复现输入、失败证据与对应议题，不以原程序保留代替问题跟踪。

## 4. 验证与兼容性

本 PR 除测试清理外还包含 x86_64 的 `fcntl14` 接入和地址空间/页表性能修复（该接入自 #2512 起暂时移出正式集合，见 2.10 节）。任务栈缓存和 `F_GETLK` ABI 回写等旧尝试未重新引入；退休 MM 的整树释放只在生命周期门禁确认不可再次激活后生效，不改变普通 `munmap` 和未发布 loader 回滚。兼容性结论限定到新接入用例实际证明的输入；原程序未被承接的断言不因同名 syscall 就视为继续覆盖。

### 4.1 验证入口

本 PR 重基后曾通过 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls` 运行正式累计 LTP，再以四架构的 `-c qemu/system` 执行完整系统套件。该阶段 x86_64 正式 LTP 与完整套件均包含 `fcntl14` 的两种原始 5000 次操作变体，各得 2 TPASS；完整 system 计数分别为 x86_64 511/511、aarch64 484/484 加 perf 23/23、riscv64 507/507、loongarch64 507/507。日志为 `/tmp/pr2472-rebased-ltp-x86_64-20260923.log` 与 `/tmp/pr2472-rebased-system-<arch>-20260923.log`；另有六轮单独回归 `/tmp/pr2472-retired-no-preflight-fcntl14-r{1..6}-20260923.log`。提交 `c0b8173e28` 的 x86_64 CI 与后续高负载本地执行曾触发超时；提交 `117f7e99cf` 的完整 CI 已全部通过，其中 x86_64 原版 `fcntl14` 两次 5000 操作通过，完整 system `511/511`。`fcntl14` 曾位于 `cases-x86_64.txt`，以 `minimum-passes.txt` 的 2 TPASS 为完成契约；自 #2512 起该条目已暂时移出，完成契约保留待恢复。本节记录的 2 TPASS 与 `511/511` 属于移除前的接入阶段证据，不构成本轮门禁覆盖，恢复条件见 2.10 节。

### 4.2 syscall 对照

固定 Linux 基准与 Starry 状态所有者分别列出。测试替换不改变 syscall 实现，不能把本表中的局部结果外推为完整锁生命周期、超时、用户页缺页或所有错误组合兼容性。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| fcntl(F_SETLK/F_SETLKW/F_GETLK) / x86_64:72；其他三架构:25 | [Linux v7.1 posix_locks_deadlock](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/fs/locks.c#L1101) | POSIX 等待环返回 EDEADLK，查询持锁者和区间 | sys_fcntl → dispatch_fcntl → fcntl_setlk/getlk → PosixLockWaitGuard 与 FCNTL_LOCKS，进程身份所有权 | 无法确认 | fcntl17 四架构候选通过；x86_64 原版 fcntl14 在接入阶段的完整 CI 与定向单例各得 2 TPASS，该用例自 #2512 起暂时移出 x86_64 正式集合，恢复条件见 2.10 节；fcntl16 仍暂缓，其他架构未接入 fcntl14 |
| fcntl(F_OFD_SETLKW/F_OFD_SETLK) / x86_64:72；其他三架构:25 | [Linux v7.1 fcntl_setlk](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/fs/locks.c#L2506) | 独立 OFD 的读写互斥及与 POSIX 锁的竞争，解锁后可继续访问 | sys_fcntl → dispatch_fcntl → fcntl_setlk → FCNTL_LOCKS 的 OFD/POSIX 所有者及 inode 等待队列 | 正确 | fcntl34/36；四架构候选验证通过，不包含 OFD GETLK 或最后关闭语义 |
| close / x86_64:3；其他三架构:57 | [Linux v7.1 filp_flush](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/fs/open.c#L1456) | 关闭同 inode FD 释放当前所有者记录锁，保留其他进程的锁 | sys_close → close_file_like → release_locks_on_close → release_inode_posix_locks | 正确 | fcntl15 的 dup/open/fork 三种组合，四架构验证通过 |
| flock / x86_64:73；其他三架构:32 | [Linux v7.1 flock](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/fs/locks.c#L2214) | OFD 间共享/排他冲突、非阻塞 EWOULDBLOCK、阻塞信号中断 EINTR | sys_flock → flock_op → try_flock_once → FLOCK_LOCKS 及 inode 等待队列 | 正确 | flock02/04/06/07，四架构验证通过 |
| futex / x86_64:202；其他三架构:98 | [Linux v7.1 do_futex](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/kernel/futex/syscalls.c#L112) | 私有 WAIT 返回0，WAKE 的计数为1 | sys_futex → FutexContext::resolve → wait_nofault_until/wake，进程私有键及桶队列 | 正确 | 复用 futex_wait03，四架构验证通过 |
| getcwd / x86_64:79；其他三架构:17 | [Linux v7.1 getcwd](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/fs/d_path.c#L413) | 缓冲区过短先 ERANGE，足够长但地址无效 EFAULT；返回当前路径 | sys_getcwd → current_fs_context 当前目录 → absolute_path → vm_write_slice | 正确 | getcwd01/02，四架构验证通过；不证明 raw 成功长度 |

## 5. 全量续迁

2026-09-14 从 `51c2d5077938e535ea9b8a5ec468f33dbd3de765` 开始处理当前 `qemu/system` 中全部 139 个 `bugfix-*`、154 个 `syscall-*` 目录，共 295 个原程序。初始源码清单保存在本轮证据目录的 `inventory.json`，后续删除不改变清单范围。本节记录新的执行规则，不改变上文历史批次的事实。LTP 仍固定为 `20260529`、提交 `3a64d78f58bdceba93ed321e91215fb969a047ed`，本机上游源码检出干净。

### 5.1 逐项处理

按原目录名称先处理 bugfix，再处理 syscall。原程序只有在对应上游用例完成全部适用架构后才清理；LTP 部分承接时，未承接的断言写入 `migration.csv`，不补写自定义用例。完全没有对应项的程序保留，候选失败则恢复正式清单、保留原程序并继续下一项，不修改内核、上游测试、超时或通过门槛。本轮完成全部候选处置及必要验证后提交、推送并创建拉取请求；不创建缺陷议题。

`cases.txt` 保存正式共同集合；探测时临时选择当前候选，结束后恢复正式集合。相同 LTP 用例的本轮结果可复用于多个原程序，失败结果也复用，不反复探测直到通过。架构范围只依据原源码限定，不能依据失败缩减。`syscall-test-vectored-io` 的三个可执行程序必须分别处置，不因主程序迁移而删除其余程序。

全部 295 个原程序已逐项处置：137 个部分替代并清理、69 个无对应项保留、89 个失败跳过（保留原测试）。其中 134 行的 `commit_subject` 为 `test(starry): migrate bugfix and syscall probes to LTP`；另外三个 fcntl 程序按用户决定清理，原提交主题为 `test(starry): drop fcntl bugfix C tests`。x86_64 后续恢复 `fcntl14` 才形成其随机锁场景的部分替代，本轮按 #2512 又暂时撤出（见 2.10 节），其他架构仍仅有既有锁用例的路径覆盖；未承接断言保留在 `migration.csv` 与 2.9 节。其他行保留历史批次或范围外状态，不计入上述数量。混合目录保留 `test-special-fd-write-precedence`，仅删除已通过迁移的两个程序及它们的构建条目。

### 5.2 本轮证据

逐项命令、退出状态和失败输出写入 `migration.csv`，完整日志保存在实施机器 `/tmp/starry-ltp-5fb8-evidence/`。每个候选日志使用 `<LTP-ID>-<arch>.log`，历史日志不计入本轮通过证据。完成数量来自固定上游源码，并由 `minimum-passes.txt` 与现有 wrapper 检查；`TCONF`、`TBROK`、`TFAIL` 和零通过数均不能接入。

逐项处置及最终四架构累计 LTP、完整 system 验证均已完成。初始 x86_64 累计 LTP 基线已通过，见 `baseline-x86_64.log`。正式集合为 172 个共同用例，x86_64 另有 3 个专有用例；每个架构还有两个独立计数的 native 隔离回归。

`mprotect04` 在 aarch64 持续报告同一虚拟地址的页表映射冲突，未完成首条断言；本轮主动终止挂起的 QEMU 及同次 xtask，记录退出码 `-15`，不是自然超时。原程序保留，未重试；处置说明保存在 `mprotect04-abort.json`。

宿主派生 rootfs 镜像缓存累积导致空间耗尽：`mq_notify01` 的 riscv64 镜像准备失败，退出 1；随后 `msgctl12` 的 x86_64 日志和退出码未能落盘，退出码记为未知。两项按环境失败或证据缺失跳过，不据此认定内核行为错误，也不重试。相关说明见 `mq_notify01-environment.json`、`msgctl12-environment.json` 与 `progress-172-285.log`。清理本工作树 275 份旧派生镜像后释放约 608 GiB，保留源码、原始 rootfs 和运行日志，再继续其余候选。

最终整合基准为 `origin/dev 4a398bd618a5ad74b624d5668c3101d92a675839`，保留其新增 `nanosleep02` 及 `clock_nanosleep04` 完成门槛。重基前的累计验证仅作为阶段证据，日志统一为 `pre-rebase-*.log`；其中 aarch64 普通 system 分组通过，独立 system-perf 分组的 `perf-hw-sliced-period` 返回 1，协调器停止后未捕获该整条命令的退出码。重基后使用新的 `final-*.log` 和 `final-runs.json` 重新记录四架构结果。

### 5.3 最终验证

在整合基准上串行执行四架构定向 LTP，再执行四架构完整 `qemu/system`，八条命令退出码均为 0。定向计数包含两个 native 隔离回归；aarch64 完整套件分为普通 system 480 项和独立 system-perf 23 项，两组均通过。

| 架构 | 定向 LTP 分组 | 完整 system | 日志文件 |
| --- | --- | --- | --- |
| x86_64 | 177/177 | 506/506 | `final-ltp-x86_64.log`、`final-system-x86_64.log` |
| aarch64 | 174/174 | 480/480 + 23/23 | `final-ltp-aarch64.log`、`final-system-aarch64.log` |
| riscv64 | 174/174 | 503/503 | `final-ltp-riscv64.log`、`final-system-riscv64.log` |
| loongarch64 | 174/174 | 503/503 | `final-ltp-loongarch64.log`、`final-system-loongarch64.log` |

上述文件均位于本轮证据目录。`final-runs.json` 保存完整命令、退出码及耗时；`final-ltp-audit.json` 核对每个用例的最少 TPASS、16 条文件系统阶段契约和零失败标记。用现有 `generate-common.sh` 从四份新日志生成公共清单，与正式 `cases.txt` 逐字节一致。

`final-system-audit.json` 确认完整运行没有重复程序、已删除原程序残留或普通安装目录中的保留项遗漏。本轮保留的 161 个原程序中，155 个在普通套件实际执行，另 6 个维持既有 `starry-known-fail` 安装位置，不属于默认 system 执行集合。loongarch64 的 termios 测试在成功标记前输出 NUL 字节，离线核对解析时仅去除该前导字节，不修改原日志或运行器判定。

`integrity-audit.json` 核对全部 295 条本轮处置、293 个原目录和 466 个删除文件的初始源码哈希；保留源文件、混合目录构建引用和正式清单一致。`git diff --check` 与文档站点 `npm run build` 通过。最终累计验证没有失败，不需要撤销已通过迁移；重基前的 aarch64 perf 失败保留为阶段记录，本次新基线完整验证通过。

## 6. 按系统调用接管

本轮从 `origin/dev 893317d7a4` 开始，提交前变基到 `9120e2ca1c`，处理 `qemu/system` 下以 `syscall-test` 命名的 C 测试。固定 LTP 仍为 `20260529`。逐程序的对应关系和覆盖差异记录在 [`migration.csv`](migration.csv)。

### 6.1 现有正式用例

当正式集合中已有通过的同一 syscall 用例时，删除相应的原生程序，旧程序中 LTP 未覆盖的输入和后置条件随之退出门禁。已有正式 LTP 用例接管 15 个原生程序。三个同时测试其他 syscall 的程序去掉已接管的子段，继续执行其余 syscall。Orange Pi 5 Plus 的指令缓存板测把共享源文件移入板测目录。它仍通过 `exec-cache` 验证实板结果。

### 6.2 新候选

新候选沿用 `ltp-syscalls` 的版本检查、退出状态、逐断言完成数和文件系统完成数。`probe-cases.txt` 记录探测范围。x86_64 探测了 39 个用例，其中 12 个尚未接入正式集合的用例通过。四架构共同通过的 11 个用例进入 `cases.txt`，接管另外 11 个原生程序及原混合程序的 `openat2` 子段。共同 LTP 集合从 176 增至 187 个用例，共用现有启动批次。

这些用例在 x86_64、AArch64、RISC-V 和 LoongArch 上均达到下列完成数量。`minimum-passes.txt` 取自固定上游源码，`filesystem-passes.txt` 要求 `fsync01` 在 ext4、tmpfs、vfat 各完成 10 项断言。

| LTP 用例 | 每架构 TPASS | 接管的 syscall |
| --- | ---: | --- |
| `capget02` | 5 | `capget` |
| `clock_settime01` | 4 | `clock_settime` |
| `fsync01`、`fsync03` | 30、5 | `fsync` |
| `mq_notify01`、`mq_timedsend01`、`mq_unlink01` | 7、34、4 | `mq_notify`、`mq_timedsend`、`mq_unlink` |
| `openat203` | 9 | `openat2` |
| `rt_sigqueueinfo02`、`rt_sigtimedwait01` | 3、19 | `rt_sigqueueinfo`、`rt_sigtimedwait` |
| `setrlimit02` | 2 | musl `setrlimit` 进入 `prlimit64` |

`getrlimit03` 在 x86_64、AArch64 和 RISC-V 各通过 16 项断言，在 LoongArch 上因上游所选旧入口返回 `ENOSYS` 而被 wrapper 判为失败。原生的 `syscall-test-getrlimit-legacy` 保留。其他候选中的失败包括 `accept4_01` 的 `socketcall` 变体缺失、`clock_getres01` 的报警时钟不可用，以及 `sync_file_range01` 在 `/dev/null` 上意外返回成功。相关原生程序仍由原路径执行。

## 7. 继续接管文件、信号、消息队列和 Unix socket 用例

上一批 PR #2978 已合入。本轮仍使用 LTP `20260529`。七个原生程序退出
`qemu/system`，混合的 `test-socket-dataplane` 移除 `recvmsg` 子段。其余
socket 数据面子段继续运行。逐程序的映射和退出的旧断言见
[`migration.csv`](migration.csv)。

| 新增 LTP 用例 | 最少 TPASS | 承接行为 |
| --- | ---: | --- |
| `bind03` | 3 | Unix 路径 socket 首次绑定，拒绝重复绑定或已占用路径，失败后不创建新路径 |
| `fallocate02` | 8 | 只读 FD、非法 offset 或长度，以及过大分配区间的错误码 |
| `msgctl02` | 2 | `IPC_SET` 后通过 `IPC_STAT` 读回队列字节上限 |
| `msgctl03` | 2 | `IPC_RMID` 后再次查询该队列得到 `EINVAL` |
| `rt_sigaction02`、`rt_sigaction03` | 各 150 | 固定 LTP 对 30 个 musl 实时信号各执行 5 组非法指针或 sigsetsize 检查 |
| `sigaction02` | 3 | 通过 musl `sigaction` 验证无效信号及 `SIGKILL`、`SIGSTOP` 的拒绝 |

已有的 `rt_sigprocmask01` 同时检查实时信号处理器的交付，以及
`rt_sigpending` 返回的信号集合。已有的 `recvmsg02` 检查 IPv6 UDP 上
`recvmsg(MSG_PEEK)` 返回非负值。两项继续使用原有 wrapper。共同执行清单
从 187 增至 194 项，QEMU 启动批次保持原有配置。

`fallocate02` 只覆盖输入拒绝。原程序的成功分配、打洞和清零后的文件内容、
memfd 扩张与映射，以及 Unix socket 创建时的 UID/GID 检查随本轮退出。
`fallocate04` 仍受 [#2343](https://github.com/rcore-os/tgoskits/issues/2343)
记录的 `SEEK_HOLE` 前置条件限制。`shmctl`、`pidfd_send_signal` 和
`brk` 的探测结果含失败或不支持，其原生测试仍在执行。

## 进程、套接字与文件参数

本轮基于 `dev` 的 `aac1bde490`，沿用 LTP `20260529`，撤下 24 个原生程序。 新增 5 个共同用例，正式清单从 211 项增至 216 项。

用正式 LTP 用例接管 `ptrace`、`prctl`、`execve` 和文件描述符相关断言。
原程序中未承接的输入、生命周期与时序场景逐项记入 [迁移账本](migration.csv)。

四种架构都通过的新增用例为 `accept01`、`kill05`、`kill06`、`pidfd_open01`、`pidfd_open03`。

候选试跑为 x86_64 53/58、AArch64 25/25、RISC-V 25/25、LoongArch 25/25。x86_64 先试跑广泛候选，随后三种架构运行收窄后的集合。
x86_64 另定向补跑四个已在正式清单中的用例。共同集生成器按实际运行结果和完成门槛求交。

`test-accept4`、`test-sync-file-range` 的候选在试跑中未能通过四架构验证，原生程序继续执行。

最终 x86_64 `qemu/system` 通过 490/490。日志确认 23 个接管用例实际执行，
以及撤下的 24 个程序已退出运行清单。

## 8. 进程组与系统查询

上一批 PR #3137 已合入。本轮继续使用 LTP `20260529`，撤下 `qemu/system`
中的七个原生程序。共同清单新增七项，复用现有 QEMU 启动。

| 系统调用 | LTP 用例 | 接管的行为 |
| --- | --- | --- |
| `setpgid` | `setpgid01`、`setpgid02`、`setpgid03` | 自身设组及读回，拒绝非法组号或非子进程目标，拒绝跨会话及修改已 exec 的子进程 |
| `sysinfo` | `sysinfo01`、`sysinfo02` | 将运行时间、负载、内存和交换区数据与 procfs 对照，检查非法输出地址 |
| `uname` | `uname01`、`uname02` | 成功返回 Linux 系统名，拒绝非法输出地址 |
| `times` | 已有 `times03` | 检查自身 CPU 时间以及回收子进程前后的时间累计 |
| `rmdir` | 已有 `rmdir01`、`rmdir02` | 删除空目录，以 `ENOTEMPTY` 拒绝删除非空目录 |
| `getsockopt` | 已有 `getsockopt02` | 通过 `SO_PEERCRED` 核对 Unix socket 对端 PID |

撤下的边界断言包括 `setpgid` 的跨会话与 exec 错误优先级、`times(NULL)`、
`rmdir` 失败后子文件仍存在，以及 TCP/UDP 的部分 socket 选项。完整映射见
[`migration.csv`](migration.csv)。

本轮试跑中，`getsockopt01` 的错误码不匹配。它只留在候选清单，
实际接管用例为已通过的 `getsockopt02`。`shutdown01`、`shutdown02`、
`inotify01` 和 `inotify02` 也未通过，相关原生程序继续执行。

## 路径、文件描述符与调度参数

在 `dev` 的 `be0e2a5cce` 上合并前一节的改动后，撤下 10 个原生程序。
新增 5 个 LTP 用例，共同清单从 230 项增至 235 项，
沿用现有 `qemu/system` 启动批次。

新增用例为 `getpriority01`、`getpriority02`、`readlinkat01`、`sched_setaffinity01`、`setpriority02`。
其他接管关系与随本轮退出的原生断言列在 [迁移账本](migration.csv)。

x86_64、AArch64、RISC-V 和 LoongArch 的试跑均为 30/32，新增项达到固定上游源码的
完成门槛。`readlinkat02` 和 `statfs03` 分别在零长度和路径权限断言上失败，
留在候选清单。

`readlinkat01` 检查绝对、相对和空路径的链接目标，
原生用例中的零长度、短缓冲区及 procfs 专用场景随本轮退出。

## 文件打开、属主与子进程等待

本轮在 `dev` 的 `874a771aba` 上继续迁移，撤下 6 个原生程序。
文件打开、属主和等待用例复用共同清单中的 LTP 测试，已核对上一提交的四架构 CI 日志。
新增 `inotify_init1_01`、`inotify_init1_02`，共同清单从 235 项增至 237 项。
新增项在 x86_64、AArch64、RISC-V 和 LoongArch 均达到固定上游用例的完成门槛。
继续使用现有 `qemu/system` 批次。旧用例中随迁移退出的断言逐项记入
[迁移账本](migration.csv)。

候选试跑结果如下。

- `inotify04` 文件删除后读到的事件与预期不符。
- `renameat202` `RENAME_EXCHANGE` 返回 `EOPNOTSUPP`，相关原生测试继续执行。

## 文件范围同步与信号等待

本轮基于 `dev` 的 `6631ad61d0`。撤下 2 个原生程序，新增 `fstatfs01`、`sync_file_range01`。
共同清单从 237 项增至 239 项，沿用现有 QEMU 启动批次。

`sync_file_range01` 通过原始 syscall 检查五类错误。修复前 x86_64 上
`/dev/null` 被当成支持范围同步的文件，导致调用成功。修复后根据 VFS
节点类型返回 `ESPIPE`，定向运行在四个架构均得到 5 项 TPASS。
Linux v7.1 的文件类型检查见 [sync_file_range](https://github.com/torvalds/linux/blob/v7.1/fs/sync.c#L211-L256)。
按范围写回仍需单独实现。

等待进程、同步等待信号及休眠复用已有 LTP 用例。原生测试特有的管道
中断和重启时序场景随迁移退出。

`fstatfs01` 复用主线的匿名描述符文件系统支持，在 ext4、vfat 和 tmpfs
上分别验证普通文件和管道。根文件系统扩容和 `statfs` 挂载标志仍由原配置验证。

各项覆盖差异见 [迁移账本](migration.csv)。
