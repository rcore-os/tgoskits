# Axvisor Stage-2 资源授权与退休

本文规定 [#3325 资源与配置规范](https://github.com/rcore-os/tgoskits/pull/3325#issuecomment-7611052715) 和 [属性交接续篇](https://github.com/rcore-os/tgoskits/pull/3325#issuecomment-7611095191) 的目标契约，不代表所有板卡已验证。配置继承决定尝试选择什么；资源 grant 决定允许映射什么；VM control owner 决定何时发布和退休。CPU Stage-2 不提供设备 DMA 隔离。

## 从配置到真实资源

外部 `base.guest_type` 保留原名字与字符串，内部 `GuestProfile` 只选默认设备与机器基线。同一发现、overlay、资源池和 resolved graph 链路保留选择器、排除及替换语义。FDT `reg`、PCI aperture 和裸地址分配只是候选描述；真实设备 owner 按总线翻译、页粒度、实际资源归属和硬件能力授权。默认只选择允许分配的资源；显式请求的不可用项、依赖冲突、重复排他 claim 返回错误。固定资源也须有平台授权。已授权范围可局部拆分并留 trap，不能因对齐映射相邻未授权寄存器。

`GuestLayoutPlanner` 从空布局收集 RAM、MMIO、共享 BAR 的 lease，以及 reservation 和 trap 描述。检查半开范围、溢出、对齐、GPA 能力、权限和冲突。未知洞、已禁用或宿主专属/其他 VM 资源不做映射。最终 graph 和布局生成固件、PCI 视图及 Stage-2；不能在生成固件后另发现一套设备。合并区域也必须保留可追踪的同一 owner。删除按 profile 建立的宽恒等窗及同址映射捷径。

## RAM owner 与有效属性

`GuestRamRequest` 以纯数据描述来源、放置、大小与权限。`RamSource::Allocate` 通过 host provider 转为 `PageRequest` 并持有 `OwnedPages`；现有连续路径仍连续，identity 取实际 HPA，fixed GPA 不等于 HPA；请求物理范围、对齐和实际块必须满足约束，rounded padding 不对 Guest 公布。`RamSource::Assigned` 要求启动/平台交接中的真实命名保留 owner：已排除分配器、无冲突且生命周期覆盖整个 VM，由 owner 独占签发 `AssignedRamLease`。普通保留区、标有 `MemoryMapping::NoMap` 的区间、内核和可回收区均不隐式授权。镜像与 DTB 按最终 RAM 布局校验。页表专用 raw frame provider 不授予 Guest RAM 访问。

`GuestRamAccess` 与来源、放置及 profile 独立，由已选设备的实际访问需求和架构能力决定，可在一个 VM 混用：

- `HostShared` 保留 Host 软件设备及普通 VM 的访问能力；只有实际有效内存属性和 shareability 相容才允许共享，包含 Guest 启动/关闭 cache 的交接。AArch64 Stage-2 WB 不单独证明有效 WB；采用 `FEAT_S2FWB` 时须验证所有可运行 CPU、对应编码、控制位和迁核/失效，不得全局强制 WB 阻断直通 Guest 的有效 NC。没有硬件保证时只对经验证的可信 Guest 协议提供支持。
- `GuestExclusive` 在准备阶段独占完整直映叶并装载镜像，完成 cache 维护、关闭 Host 访问并撤销 canonical 和其他有效 Host 别名，确认 BBM/TLB 后才交给 Guest 管理属性。运行时禁止用 `GuestMemoryPort`、`DecodeMemory` 或地址转换访问该 RAM。设备若需任意读 Guest RAM，必须使用相容的 HostShared RAM；显式共享区必须由实际设备协议识别。退出后先确认 vCPU/设备/DMA 静默、旧 Stage-2 退休和 Guest cache 属性交接，再恢复 Host WB、清零并归还；无法确认就持有 owner 并隔离。复用 `ax-mm` 整叶事务，不拆有活跃邻居的叶。

Buddy 只回收已确认退休的页；通过持有真实 owner 排除 Guest 对 free RAM 的合法访问，不设置固定 VM/NC 池，也不扫描所有 VM。

## 统一映射事务

`MappingLease` 在共享边界持有 `RamGrant`、`SharedMemoryGrant` 或 `MmioGrant` 及 GPA、权限。Grant 只能由 provider 签发，持 backing 引用及可用范围、权限和实际属性；派生子范围不得提升权限或更换属性。租约不是 `Copy`。设备侧 `GuestMappingPort` 只在自己的 aperture 提交 `MappingUpdate { owner, expected_revision, changes }`；`MappingChange` 支持 `Install`、`Remove { id }`、`Replace { id, with }`，ID 绑定 VM/run generation 和 owner。局部删除/替换先从合法 lease 派生范围。`GuestMemoryPort` 及 decode 只取得允许 Host 访问的 RAM 子集，不以裸 Stage-2 translate 取得 Host 指针。

| 阶段 | 控制 owner 的义务 |
| --- | --- |
| 准备候选 | 从当前权威 lease 集合生成目标布局和完整候选根，校验 ID、权限、属性、冲突、revision 和容量；准备期也使用同一套检查，无运行成员时可直接构建。失败不改旧状态。 |
| 关闭访问 | 按实际影响 quiesce producer、关闭并 drain 受影响的 Host 内存访问，取得必要的真实 DMA 静默/撤销证明；无法撤销的受影响设备明确拒绝。 |
| 切根与确认 | 复用 `PreparedMemoryUpdate`、`InstallRoot`/`RootInstalled` 和 `invalidate_root`。当前、候选和待退休根持有各自租约，不能靠裸页表快照重建 owner 集合。 |
| 发布与退休 | 在所有相关 vCPU 确认与旧翻译失效后一次发布新 root、revision 与 owner 集合，退休旧根、DecodeMemory 和 leases 后按同一运行状态恢复准入。 |
| 不确定失败 | 保留可能仍活动的新旧根、访问元数据和租约，关闭准入，记录错误；后续 stop/reset/destroy 重试真实退休，不先清 registry，不以 Drop 或 warn 代替证明。 |

运行前以最终设备图为准。CPU 能访问直通窗口，不等于对应设备能访问 guest backing；暂停 vCPU、退出客户机或撤去 Stage-2 映射，也不能证明物理 DMA 已停止。直通能力以设备 owner 为单位，由已验证的平台或设备契约提供：

- `NoGuestDma`：设备暴露给客户机的完整能力不会向 guest backing 发起 DMA。
- `Managed`：拥有实际停止并确认 DMA 退休的设备生命周期能力；不能仅声明可管理。一个 owner 即使覆盖多个窗口，在同一退休事务中也只需停止一次。
- `Unmanaged`：缺少上述证据，包括默认的原始直通地址和端口。不能从地址、长度、中断、缓存策略或 Stage-2 属性推断能力。

规范化窗口时保留相关 owner：对齐、合并和切分不能丢掉风险归属。`CommittedMappings` 记录已提交的 revision、窗口及关联 owner；可能已部分安装的候选也参加检查。`HostAccess` 保有资源租约，不另记一份安装状态。混合窗口中任何一个未确认停止的 DMA owner 都不能被另一个 owner 的证明覆盖。

内部 CPU quiesce 和保留既有 backing 的纯增量切根不需要假定物理 DMA 停止。公开暂停若承诺设备也已暂停，不能由 CPU quiesce 冒充。真正撤销或替换 DMA 可达 backing、释放 owner、销毁或重新启动旧 run 时，必须在释放前取得停止证明。能在改动运行状态前判定的管理端拒绝保持原运行状态；客户机不可返回的退出可以停执行，但失败或不确定时保留本次运行的资源，不启动下一代。尚未开放执行且确定未对设备开放资源的启动失败仍可回滚。

BAR/MemorySpace trap 的发起 vCPU 已退出硬件后交出意图并挂起该 exit；不持锁同步请求暂停自己。其他参与者完成切根后，结果经现有 command/event 边界返回，再提交 guest 可见 PCI 状态或保留旧状态。复位、关闭解码、离组和 teardown 使用同一协议。`Stage2AddressSpace` 隶属 VM control/resources；低层 `axaddrspace` 和 NPT 算法不另承接设备业务或维护平行状态。先复用完整根方案，增量优化不得绕开证明。

### BAR 写入的完成顺序

复用现有 `VcpuTask` 的退出请求与等待循环。MMIO/PIO 解码遇到需要真实映射变更的 PCI config write 时，用已验证的设备身份和旧、新配置准备可转交的意图；不能把有锁 guard 或活跃设备访问借用转交给 control owner。普通配置读及无需映射的写保留现有快路径。退出侧挂起该次指令的完成而不是阻塞任务：等待结果期间仍处理 `Park`、`InstallRoot` 和 `Stop`，禁止再次进入硬件。映射结果走控制回复，不能当成 hypercall 返回值写入 Guest 寄存器。

control owner 在处理请求前核验发起者仍是当前 run 的有效参与者，并校验 BAR revision、设备代次和 aperture。准备期间同一 BAR 的其他写不得越过未完成事务；并发、reset、错误或取消不能让旧意图提交到新代次。新 root 安装、旧翻译确认失效后，在准入仍关闭的同一发布边界提交 PCI 配置和映射 revision，再恢复 producer/vCPU 准入并完成该次退出。配置失败但映射可能已生效属于不确定发布：保留新旧状态，关闭准入并转退休，不向 Guest 发送成功，也不在已提交错误后用旧回调直接写回页表。停机取消尚未执行的意图；已触及硬件的意图与根一起保存到可确认退休为止。

## 验收证据

验证 selector 兼容、资源排他、布局与固件一致、启动区与身份分配约束、故障后根和租约保留、最终 Buddy 可复用；测 BAR/toggle、复位、多 vCPU 和发起 vCPU 不自等。验证 HostShared 的真实 Host 访问和启动属性变化、GuestExclusive 的无 Host 别名/实际 NC/同步回收。以四架构 QEMU 验证支持组合，记录 Stage-2 更新耗时和页表资源；Orange Pi 5 Plus 原 Starry 直通另需启动 RAM/保留图、授权 graph、DTB、Stage-2 摘要、实际 DMA 范围与缓存属性。未验证组合保持 Draft，不使用旧宽窗或假 owner 回退。

直通退休回归应覆盖纯 CPU 窗口、多个窗口同一 owner、混合及未知 owner、已确认与失败的停止、疑似部分安装，以及保留 backing 的增量更新与真正撤销的差别。Orange Pi 5 Plus 双 guest 验证两组实际启动和受支持的停机；失败日志记录请求、运行状态及相关 owner 或范围，不能用 QEMU 通过替代真实设备证据。

### 旧启动图对配置迁移的约束

以下来自 `273b147ac` 的 [CI 48689440064](https://github.com/rcore-os/tgoskits/actions/runs/48689440064)，只说明当时启动时的宿主内存分类，不是当前版本的启动、可分配性或 DMA 验收。

| 启动环境 | 宿主实际内存图 | 对旧配置迁移的约束 |
| --- | --- | --- |
| [Orange Pi 5 Plus](https://github.com/rcore-os/tgoskits/actions/runs/48689440064/job/149664177080) | `0x20000000..0xebf16000` 为 Free，`0xebf16000..0xecbdb000` 为 Reserved | 一些 `0x40000000` 起始的 RAM 请求及其实际分配块完整落在 Free，可按严格 identity 约束向 allocator 请求；旧 Linux 的 `0xc0000000..0xf0000000` 跨宿主保留区，不能按原范围整体分配，也不能当成命名保留授权。 |
| [Phytium Pi](https://github.com/rcore-os/tgoskits/actions/runs/48689440064/job/149664177021) | `0x2000000000..0x2080000000` 为 Free | 覆盖这块板旧示例的 512 MiB 区段，可检查严格 identity 分配请求；不能把该证据用于 TAC-E400。 |
| [LoongArch QEMU](https://github.com/rcore-os/tgoskits/actions/runs/48689440064/job/149664177101) | `0..0x10000000` 在宿主启动时分为多个 Reserved 区段 | QEMU 提供 RAM 不等于当前宿主可将其整段交给客户机；没有实际 owner 与用途证据时，拒绝整段 `assigned`。 |

严格 identity 请求仍须由当次 allocator 实际兑现，并检查装载地址、真实 DMA 约束和 CPU 属性。范围冲突或没有空闲连续块时明确失败，不自动搬移固定 GPA、缩减内存、扩展物理窗口或重新启用宽映射。
