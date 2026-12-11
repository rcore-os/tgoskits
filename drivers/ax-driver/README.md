# ax-driver

## VirtIO GPU：按部署实例开启事务光标

默认不公布事务光标层。仅掌握内核构建和虚拟机启动配置的部署方，在确认指定 PCI
实例的完成语义后，才可在该部署专用的 axbuild 构建配置中加入：

```toml
[env]
TGOS_VIRTIO_GPU_CURSOR_COPY_PCI = "0000:00:08.0"
```

这是编译期承诺，不从 guest 用户环境、内核命令行、PCI ID 或特征位读取。格式为十六进制
`ssss:bb:dd.f`，只绑定一个完整的 PCI segment/bus/device/function。未设置、空值、格式无效、
地址不匹配、非 PCI 设备或 cursorq 不可用都不会开启事务光标。不要把启用此选项的内核作为
可用于任意宿主或拓扑的通用镜像。

部署方必须核实并固定实际 QEMU 构建和设备模型：同一实例在归还 cursorq 描述符前已经处理
命令，Set 已复制新图，替换或 Hide 已结束对旧图的光标访问。禁止会使此保证失效的迁移、
热替换或同地址复用。[QEMU v10.2.0 内置 2D 实现][qemu-gpu]可作为源码核对起点；
`-device` 的名称、地址或版本字符串本身都不是证明。

例如，x86 Q35 可在空闲根总线槽位使用 `-device virtio-gpu-pci,bus=pcie.0,addr=0x08`
（替换原设备项，不重复添加）。从可信宿主的 QMP `query-pci` 核对总线号、槽位和功能号；
单 segment 0 的该拓扑对应 `0000:00:08.0`。其他拓扑以实际 segment/BDF 为准，不猜测地址。
在具备 `lspci` 的 guest 可用 `lspci -Dnn -s 0000:00:08.0` 交叉核对位置。探测成功会记录
`virtio-gpu: cursor-copy contract bound for PCI …`；这条日志不是事务完成或显示呈现证据。

仅做编译期静态检查时，可用同一个项目命令覆盖未配置和已配置两种构建（不启动 QEMU）：

```sh
env -u TGOS_VIRTIO_GPU_CURSOR_COPY_PCI cargo xtask clippy --package ax-driver
TGOS_VIRTIO_GPU_CURSOR_COPY_PCI=0000:00:08.0 cargo xtask clippy --package ax-driver
```

[qemu-gpu]: https://github.com/qemu/qemu/blob/v10.2.0/hw/display/virtio-gpu.c
