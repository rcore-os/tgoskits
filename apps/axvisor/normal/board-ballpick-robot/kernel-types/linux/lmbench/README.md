# LMBench 汇总对照测试

用例在 AxVisor 启动的 Ubuntu 客户机内运行 LMBench，记录系统调用、进程与信号、上下文切换、本地通信、文件与内存映射，以及读写和复制带宽。需要预置根盘中的 `/guest-tests/lmbench/bin/Linux/`。测试入口为本目录的 `run-reference.sh`。

## 准备和启动

1. 开发阶段将 `run-reference.sh` 和同一源码版本的上游 `getsummary` 放入测试专用 Ubuntu 根盘的 `/guest-tests/lmbench/`。此目录内的 `bin/Linux/` 保存 LMBench 程序，Ubuntu 根盘需提供 `perl`。使用共用板卡时，复制现有根盘至独立目录，通过 `--vmconfig` 指定指向该副本的客户机配置。跟随被测板型使用交互配置。Ubuntu 的内核和根盘路径应指向本次使用的板端文件。在开发主机下载汇总脚本。

   ```sh
   curl -fsSL https://raw.githubusercontent.com/intel/lmbench/5a386c1c32a84898151dade7754031813e33994e/scripts/getsummary -o getsummary
   ```
2. 在开发主机进入 `tgoskits` 目录，执行以下命令启动 BallPick-Robot 上的 LMBench 客户机。

   ```sh
   cargo xtask axvisor board \
     --config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/lmbench/build-aarch64-unknown-none-softfloat.toml \
     --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/linux/configs/linux-uboot-shell.toml
   ```

3. 看到 `axvisor:/$` 后，确认 Ubuntu 客户机正在运行，然后进入 Ubuntu 客户机的 Shell。

   ```text
   vm list
   vm console 1
   ```

## 测量和汇总

在 Ubuntu 客户机中执行以下命令。串口依次显示测试项、实际执行命令、程序原始输出以及 `[PASS]` 或 `[FAIL]`。失败项会显示退出码或缺失输出，独立项目继续运行。脚本成功结束时输出 `LMBENCH_REFERENCE_DONE`。

```sh
sh /guest-tests/lmbench/run-reference.sh
echo $?
```

默认设置为 `ENOUGH=50000`、每项 `-N 1`，带宽项目使用固定大小的数据块。上下文切换测 2、8 和 16 个进程，额外工作集为 0、16 或 64 KiB，组合与汇总列对应。文件系统项目由 `lat_fs` 测量 0、1、4 和 10 KiB 小文件，默认使用 `ENOUGH=5000` 缩短在板端存储上反复建立临时文件的时间。网络时延和带宽均在客户机内使用回环地址。记录对照环境使用的重复次数、缓冲区和文件大小。

测试结束后，脚本调用预置的 `getsummary`，在串口直接显示 LMBench 汇总及 `[RESULTS]` 目录。目录中以客户机主机名命名的文件保存原始测量数据，`summary.txt` 保存同一份汇总。需要留档时，将这两个文件和串口日志保存到开发主机。

核对各项结果及单位。创建和删除的原始输出单位为文件数每秒，汇总按每个文件的微秒数显示。比较性能时，使用匹配的测量参数和运行环境。

按 `Ctrl+X`，松开后按 `h` 返回 AxVisor。再按 `Ctrl+A`，松开后按 `x`，退出串口会话并释放板卡。保存原始输出和汇总后，清理本次部署的私有根盘及脚本。
