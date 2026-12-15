# PLIC0 中断接收回归

## 1. 真实接收链路

`plic0-uart-rx` 在双 PLIC QEMU 机器上启动 ArceOS，要求运行时控制台为带硬件 IRQ 的 `NS16550 UART`。
用例从运行时解析结果取得串口 IRQ，确认其 domain 的 owner 就是该串口固件 `interrupt-parent`
（QEMU DTB 中 `interrupt-controller@c000000`）对应的控制器设备，而不是第二段 PLIC。

宿主通过 TCP 串口 chardev 分两批注入字节：看到 `PLIC0_SERIAL_RX_READY` 后发送 `Z`，看到
`PLIC0_SERIAL_RX_READY_2` 后发送 `Y`。两批分别把真实 PLIC0 的 affinity 固定到 socket0 的两个
不同逻辑 CPU。用例同时：

1. 在 `console::take_input()` 上阻塞接收两批字节并核对内容。
2. 注册一个额外 shared IRQ 观察器，记录 PLIC 实际投递该 UART IRQ 的逻辑 CPU；每批开始前清空
   记录，并要求该批的 CPU 掩码恰好等于 `set_affinity` 指定的 CPU。第二批同时证明控制面没有把
   投递留在旧 target 或错误 PLIC。
3. 要求第二批到达时 IRQ 计数必须增加：PLIC 只有在第一次 claim 被完成后才会再次投递同一 source，
   因此第二批接收同时证明 claim completion 生效。
4. 要求 `IrqId` 的 domain owner 等于固件 `interrupt-parent` 对应的控制器，且每批投递 CPU 掩码
   恰好等于该批 `set_affinity` 指定的 socket0 CPU；再把 affinity 指向一个不属于该 controller 的
   socket1 逻辑 CPU，要求得到 `InvalidCpu` 而不是假成功或改投另一个控制器。
5. 成功后打印 `ARCEOS_RISCV_PLIC0_UART_PASSED`。

第 2–4 项使轮询回退、错误 PLIC、错误 CPU 集合、affinity 未生效/越界假成功和丢失 completion
都会让用例失败：运行时串口初始化失败时没有活动控制台；UART 落到 PLIC1 时 socket0 的固定 target
无法生效或投递 CPU 掩码不符；轮询接收时观察器 CPU 掩码为 0；affinity 未迁移时该批掩码与目标
CPU 不符；非本控制器 CPU 被接受时 `InvalidCpu` 分支不成立；第一次 claim 未完成时第二个字节无法
经 IRQ 路径到达。

### 1.1 主 CPU 不在 PLIC0 的拓扑

`-smp 4,sockets=2,cores=2` 与两个 NUMA node 使 PLIC0 只覆盖 socket0 的两个 hart。OpenSBI 的冷启动
hart 由固件竞争决定，可能属于 socket1。串口运行时在 RISC-V 上先在未使能 source 上校验固定
worker CPU；控制器返回 `InvalidCpu` 时仅改用控制器自身 target set（`Any`），worker 仍固定于
boot CPU。因此 boot CPU 属于 socket1 时 PLIC0 仍可把 UART IRQ 投递到 socket0，并由 doorbell
唤醒固定 worker；其他架构直接以 worker CPU 作为 `Fixed` target。

用例本身不依赖冷启动 hart 落在哪个 socket：socket0 CPU 集合由 `cpu_id_to_idx(0/1)` 从本次启动的
映射推导，两种排列下 domain/affinity/completion 断言都成立；落在 socket1 的启动排列额外覆盖
控制器自身路由（`Any`）与固定 worker 的组合，因此不要用启动日志内容判定用例通过。

## 2. 执行条件

用例按 Rust suite 的 batch/case 声明和 Cargo feature 接入，仅列入 riscv64 矩阵，并复用本目录的
`qemu-riscv64.toml`。宿主需要 Linux，以便 QEMU chardev 日志沿既有 success/failure 匹配链路传播；
不使用 GDB 或客户机测试钩子。

该用例保留独立启动批次：它必须把 `-serial` 后端替换为宿主注入的 chardev，而 `/virtio-plic-routing`
的启动配置使用 `mon:stdio`，且两者的成功后置条件不同。独立批次避免把 VirtIO 路由证据与串口注入
fixture 绑在同一次运行的恢复规则上。

```bash
cargo xtask arceos test qemu --arch riscv64 --test-group rust --test-case plic0-uart-rx --list
cargo xtask arceos test qemu --arch riscv64 --test-group rust --test-case plic0-uart-rx
```

成功 marker 为 `ARCEOS_RISCV_PLIC0_UART_PASSED`，外层还要求 `ArceOS test suite run OK!`。

## 3. 缺陷敏感度

- 把 UART 的 `interrupt-parent` 改指第二段 PLIC，socket0 的固定 target 无法生效或投递 CPU
  掩码不符，用例失败。
- 在 boot CPU 属于 socket1 的启动排列中让 RISC-V 串口运行时跳过 `InvalidCpu` 检查并固定到
  boot CPU，运行时控制台无法启动，用例在活动控制台断言处失败。
- 只轮询而不注册 IRQ，观察器 CPU 掩码为 0，用例失败。
- 把注入字节改错，接收内容断言失败。
