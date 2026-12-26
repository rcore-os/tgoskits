# RISC-V 虚拟 APLIC 与 IMSIC 文件

本组件实现[议题 #2805](https://github.com/rcore-os/tgoskits/issues/2805)中的单个 S 级 MSI 域和每核文件分配。客户机只能指定本域的 hart 索引和 EIID。宿主负责把索引解析为本虚拟机独占的硬件文件。AxVM 默认提供 PLIC。QEMU virt 和 BananaPi-K3 上的单核客户机可以显式选择 AIA，接入方式见[设备树身份设计](../../../docs/design/axvisor-fdt-identity.md#risc-v-虚拟-aia)。

## 投递

`AplicDevice` 提供 16 KiB 的小端 MMIO 窗口，只接受自然对齐的 32 位访问。设备模型通过 `set_input` 更新线路。上升沿和下降沿只锁存有效转换。电平源发送成功后清除 pending，线路持续有效时由客户机写 SETIP 重新采样。屏蔽期间保留的请求在使能后按当前 TARGET 投递。控制器按源维护 pending 与 enabled 的交集，按源号从小到大遍历位图。目标无效或接收方拒绝时保留相应位，只有成功投递才消费该请求。

构造设备前，调用方需要为每个目标备好固定映射。发送回调在关本地中断并持有域锁时执行，只能做保证成功的短操作，不能休眠、重新进入设备或在回调里分配文件。需要处理可恢复失败的调用方应直接使用 `Aplic`，串行执行状态更新与 `deliver`。回调返回错误表示当次写入尚未发生，调用方应在下一次状态变更前重试。成功写入的消息不会重复发送。

## 文件所有权

AxVM 采用上下文交换模式。同一宿主 hart 上的 vCPU 分时使用 VS 文件 1。绑定时装入客户机状态，卸载时完整保存，再恢复宿主状态。软件截获门铃，设备不能向已卸载的文件直接投递。该模式下文件 1 由绑定路径独占，不能同时交给 `GuestFiles` 分配。

长期独占模式由 `GuestFiles` 管理租约，CPU 套件单独验证这种模式。接入硬件直投或迁移前，需要先让两条路径共享同一份文件所有权记录。每个宿主 hart 由一个所有者维护一个 `GuestFiles`。分配范围取固件地址范围、guest-index-bits 和实际探测的 HGEIE 位图的交集，跳过文件 0。硬件容量必须单独确认。绑定前用 `index_on` 核对当前 CPU，向客户机开放的范围必须受租约限制。

宿主按 hart 管理 HGEIE 和 HIE.SGEIE。绑定时保留这些通知位，按 vCPU 切换 VSISELECT。等待者登记后才能调用 `set_guest_notification`。如果复查发现已经 pending，应取消等待。否则仍需复查软件事件。宿主处理程序使用 `take_guest_notifications` 屏蔽并取得就绪位图，按文件唤醒等待者，保留客户机领取 EIID 的权利。CPU 套件验证硬件通知位图。AxVM 当前使用陷入式门铃，所有异步消息先经过软件队列和已有的运行期唤醒通道。只有绑定的 vCPU 写入硬件，因此卸载期间无需依赖 HGEIE 通知。

回收前应停止投递并撤销映射，排空设备写入，解除绑定并关闭该文件的通知。随后在所属 hart 调用 `PerCpu::clear_guest_file` 清理完整硬件容量，再调用 `GuestFile::release`。无法证明写入已停稳时保留隔离。丢弃租约不会归还文件，所有者必须保留原池，禁止通过重建池重新开放隔离的文件。

`virtualization-tests/tests/aia.rs` 覆盖控制器和资源分配。硬件投递、领取与文件复用见 [CPU 套件](../../../tests/system/arceos/qemu/cpu/README.md#risc-v-vs-外部中断)。
