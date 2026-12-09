## 开发计划

计划在 StarryOS 上接入 [oh-my-pi v19.4.9](https://github.com/can1357/oh-my-pi/releases/tag/v19.4.9) harness。应用包将位于项目 `apps/starry/oh-my-pi`，支持 x86_64 架构。开发计划将分为三步依次实现：

1. 实现离线运行：`omp --help / --version` 可以正常输出；
2. 实现非交互模式：给一个单次任务（如 " 写一个程序并运行 "），能正常联网调用大模型 API，完成读写文件、执行 shell 等工具调用；
3. 实现交互模式：TUI 正常显示，可多轮对话。过程中碰到的内核问题（进程、pty、信号、inotify、网络等）逐个修复并附测例。

验收：oh-my-pi 在 StarryOS 上功能正常可用；测试套件能覆盖 Harness 的主要功能，在 Linux 上全部通过，并能用来检查 StarryOS 上的 Harness。
