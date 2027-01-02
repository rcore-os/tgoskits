# 共享 DMA：内存、设备视图和一次访问

一块内存可以同时有 CPU 映射和多个设备地址。**地址已登记不表示硬件可以访问，任务返回也不表示硬件已经停止。** 以 [RK3588 NPU](rk3588-npu-iommu.md) 和 JPEG 为消费者，目标是让编制命令的代码只处理设备地址、方向和硬件协议，不决定如何刷缓存、分配物理页或更新页表。

## 入口与边界

```text
文件句柄 → 已授权的对象 → SharedBuffer（原始页、CPU 属性、唯一访问门）
                       ├─ mmap / CPU 字节副本
                       ├─ 设备 A 的 DeviceDma → DmaMapping A → 作业访问 A
                       └─ 设备 B 的 DeviceDma → DmaMapping B → 作业访问 B
```

| 状态 | 唯一责任人 | 不能由它推断的事实 |
| --- | --- | --- |
| 已初始化的页、可访问字节、所有 CPU 别名的内存属性 | `ax-mm` 的 `SharedBuffer`；导出者另保留配额、VMA、PRIME 引用 | 它不是设备地址，也不证明硬件已停止 |
| 窗口、掩码、一致性、域、绑定身份 | 探测产生的 `DeviceDma`；克隆继承身份，独立绑定不能互换 | 两个 Direct、相同域号或相同地址都不能证明同一设备 |
| 地址段和翻译的存活 | 持久 `DmaMapping` 保留后备和后端；转换记录由 `IommuDma` 唯一持有 | 注册时取得地址不是授权 DMA |
| 读写冲突、代际与在途保持 | 设备会话中的 `DmaAccessPool` 与同一后备共享的 `DmaMemoryAccess` | 不能锁住不经门控的用户映射 |
| 描述符限制、发布顺序、完成或停机证据 | 对应控制器和设备适配层 | 不能凭超时、fd 关闭、提交复位或析构证明停止 |
| 权限、对象查找、配额、等待 fence、用户协议 | Starry 文件和导出者 | 句柄不是可解引用的地址，单个设备域也不隔离进程 |

### 方案选择

基线 `7457bdc145` 的 NPU 在导入时另传 `GemMapper`，Starry 选择低地址并在每次提交为每个对象新建池。仅把这些操作挪到辅助函数，仍可混用地址或绕过访问门。单次 `StreamingMap` 也不合适：命令里已经填好了地址，重映射或反弹复制会改变语义。沿用 `dma-api` 已有的持久映射、登记和访问池，不增加全局登记表。自有分配、单次借用和长期共享保持不同接口；显示扫描必须保持访问直至替换或停机，不能按单条命令的完成回收。

## 绑定与发布

1. 平台探测一次解析硬件路由。Direct 没有可验证的窗口就拒绝；设备树要求转换时不能静默降级。按真实窗口和偏移复用 `DirectPagePlan` 规划新页，不能用“低于 4 GiB”替代。转换设备的物理页编码上限与设备地址掩码分别检查。新分配初始化整段可达页，包括尾部；导入已有页不改写内容或属性。
2. 后备所有者在固定页的同时保留导出者。绑定入口接收长度、真实页段和保活引用，不允许普通调用者用任意物理地址、自填 IOVA 和不相关的对象拼装安全映射。Direct 根据窗口转换每段；转换后端保留页和 IOVA，按方向安装允许的读写权限。通用接口允许分段；NPU 只接受完整的 32 位单段设备视图。缺失能力、超界、对齐、段长、段数、周期边界或逻辑长度不匹配都在发布前拒绝。
3. 同一设备上同一存活后备、同一范围和权限只登记一次。约束只能收紧，使用窄视图时重新校验，不仅比较设备身份。不同设备分别映射，共用后备门。登记引用不能形成从导出者经映射回到自身的强引用环。重复导入复用或明确返回忙，失败回滚尚未交付的引用。地址是否与物理地址数值相等只作受控试验证据，不参与模式选择。
4. `registration_segments` 只供本身不能触发访存的登记使用。准备作业先合并重复后备和方向、校验容量，再获取租约。无法证明两个视图等价时拒绝合并。任一准备失败仅撤销本次未发布的访问。第一条可能触发访存的写入前，设备会话已经接管全部访问。原始命令没有可信完整的资源列表，NPU 必须保守覆盖设备上所有仍可达的登记，不能只保留当前文件或命令页。
5. 观察到与本批次匹配的全部完成或可证明的硬件停机并排空在途 DMA 后，归还访问。最后一个映射引用释放才撤销地址；所有 IOTLB 失效确认后才能复用 IOVA 和页。地址登记、访问批次和硬件提交须使用不同类型，不向驱动返回可伪造完成的布尔开关。

```text
准备（可取消） → 发布前移交设备会话 → 在途 → 已确认停止 → 归还
                                    │           ↑
                                    └─ 超时保留 ─┘
                                       └─ 无法确认：隔离，禁止新访问
```

## CPU 交接与故障

方向从设备看。设备可读前清理 CPU 写入，设备可写前保护脏数据，确认写完再失效；纯设备读结束不能失效。独占访问按 epoch 交接；存在用户映射的共享后备在非一致设备重复读前可能仍须清理。缓存操作不是 MMIO 屏障、互斥锁或 fence。CPU 与设备不得在同一缓存行并发写。

`MEM_SYNC` 把对象内偏移与请求偏移受检相加，零长度取剩余；双向先发布 CPU 写入再取回设备写入。`DMA_BUF_IOCTL_SYNC` 的 START/END 从 CPU 看，按方向和 fence 协议处理完整后备，不要求先挂到 NPU。CPU 访问会话归单个打开文件描述（`DmaBufFile`）所有，由 `dup`/`fork` 共享；GEM 句柄与 PRIME 导入只持有共享后备（`DmaBufBacking`：分配、导出缓存与设备映射缓存），不持有 CPU 会话。逐 fd 的 `on_close` 不结束会话；仅当最后一个 CPU 文件引用（最后一个 `DmaBufFile` 析构）时才收尾活跃会话（未隔离且含写方向时刷新脏 CPU 数据、发出一次配对 `End` 并释放访问门守卫）。两者共用受检区间与后备缓存原语，不创建或结束设备作业。AArch64 失效时只在非对齐边缘清理并失效，中间完整行只失效；禁止触及别的对象。处理器指令由平台选择；无需操作与没有能力操作不同。写回内存加非一致设备要求真实维护能力，不能以屏障替代。

单页失败须未发布；一般多页操作逐页记账并同步回滚前缀。只有能证明整段发布原子性的实现才可批量安装。回滚或失效失败保留地址、页和导出者，禁止复用，不用普通 `Drop` 抹掉错误。设备超时后即使文件消失仍由设备保留并处理迟到完成；若无法确认则终止接纳、记录隔离，直至安全停机或重启。保留失败阶段、忙、约束、方向、代际、内存与 IOVA 耗尽的区别；到用户边界再转 errno，不输出原始内核地址。

文件操作串行取得强引用，不持句柄表锁调用设备；设备会话、映射记录、硬件域只单向调用。等待 fence、复制用户内存、运行外部析构或慢速分配不在不可睡眠的锁内执行。解绑先停止接纳，不能以重建池绕过旧代际。中断不分配页或释放后备。

## 迁移和兼容性

| 基线入口 | 替代与可观察边界 |
| --- | --- |
| `GemImport<M>`、`GemMapped`、`GemMapper` 及手工传段 | 内存所有者的统一 attach；设备后端负责绑定，CPU mmap 永远使用原页 |
| `get_phys_addr_and_size`、整型 `obj_addr` 转指针 | `DmaAddr` 仅在设备编码处转整数；`obj_addr` 是不重叠的逻辑区间，按当前文件解析，既不是内核地址也不是用户指针 |
| 双重句柄表和 `Any` 回转 | 每次打开独立的强类型对象表；dup/fork 共享，PRIME 重叠导入复用；配额跟随后备而非 fd |
| `CpuSyncPhase::Start/End`、`end: bool` | 明确发布 CPU 写入、取得设备写入；受检范围共用整段与局部逻辑 |
| 每个对象一个装箱守卫 | 有界设备池和只能移动的作业批次；提交不重映射 |

按能力层、后端、消费者、验证的顺序迁移工作区 Rust 调用方，不保留旧入口。保留 RKNN/DRM 结构和权限，合法对象内偏移仍有效，令牌耗尽不回绕。不能兼容依赖内核指针的程序；如原版 RKNN 依赖这种行为，暂停迁移并重审，不能退回直接解引用。不改变其他设备路由，不提供热切换或异步提交。

### 证明与回退

- 同样的公共入口覆盖非恒等直连、转换、高物理页、窄约束和错误身份，验证回滚后状态及隔离。以受控交错覆盖重复导入、迟到完成和最后关闭。
- 在 AArch64 QEMU 的 `iommu-dma` 用共享页实际传输并验证解绑后故障，保留 NVMe 及原自有映射。普通 Orange Pi 5 Plus 用相同内核、两份仅提供者状态不同的 DTB，各跑 `native-hardware-smoke,rknpu-resources`，确认三图、地址、配额、共享、局部同步和退出。比较相同工作量的绑定次数、池创建、存活峰值、回收后基线与耗时分布；启动耗时不能代替推理耗时。
- 运行 `cargo fmt`、定向 `cargo xtask clippy` 和提交后的 `cargo xtask test --since 7457bdc145`。必须独立审查 unsafe、设备停止和地址失效。回退前先停机，整体使用 `7457bdc145` 配套代码和 DTB，不能混用两代在途状态。

### 依据

Linux v6.12 的 [DMA API](https://github.com/torvalds/linux/blob/v6.12/Documentation/core-api/dma-api.rst)、[dma-buf](https://github.com/torvalds/linux/blob/v6.12/drivers/dma-buf/dma-buf.c#L1112) 和 [arm64 缓存边界](https://github.com/torvalds/linux/blob/v6.12/arch/arm64/mm/cache.S#L136-L164) 分别说明设备映射、导入者与 CPU 交接、局部行操作。Rockchip [GEM](https://github.com/rockchip-linux/kernel/blob/77168c8d5ab82399f65a80e9f807b50ba37cf483/drivers/rknpu/rknpu_gem.c#L876) 和 [job](https://github.com/rockchip-linux/kernel/blob/77168c8d5ab82399f65a80e9f807b50ba37cf483/drivers/rknpu/rknpu_job.c#L346) 是私有 ABI 参照。对象令牌、配额与原始命令权限是本项目约束。

## 跨包接口约定

下面以 Rust 签名简记边界，省略命名空间、文档和错误转换。底层的 `unsafe` 只能在能证明固定页、访问独占或硬件停止的地方调用。

- `dma-api` 的 `SharedPages` 用 `unsafe fn new(runs: Box<[DmaPhysRun]>, len: NonZeroUsize, memory_type: CpuMemoryType, owner: Arc<dyn Send + Sync>, access: Arc<DmaMemoryAccess>) -> Result<Self, DmaAccessError>` 构造；`DmaPhysRun { start: DmaPhysAddr, len: NonZeroUsize }` 表示已固定物理段，`runs()`、`len()`、`memory_type()` 可读，`quarantine(&self)` 在回滚或失效失败时把共享访问门置为终态隔离，使后续新设备视图与 CPU 申请均以 `DmaAccessError::Quarantined` 拒绝，同时不清除已持租约（成功释放不得调用）。所有页（含末页可达尾部）归这一保活对象所有。只通过 `DeviceDma::bind_shared(&self, pages: SharedPages, direction: DmaDirection) -> Result<SharedBinding, DmaAccessError>` 建立地址；`SharedBinding::segments()` 借用结果，绑定本身保留释放义务。
- 直连走已有验证窗口；转换由共享后端实现 `DmaBinding::map_shared(self: Arc<Self>, pages: SharedPages, direction: DmaDirection, constraints: DmaConstraints) -> Result<SharedBinding, DmaAccessError>`。后端通过 `SharedPages::binding_proof(&self) -> Result<SharedBindingProof, DmaAccessError>` 取得绑定本次请求的不可伪造证明（私有字段、不可克隆），并以 `unsafe SharedBinding::new(segments: Box<[DmaSegment]>, owner: Box<dyn Send + Sync>, proof: SharedBindingProof) -> Self` 交付绑定，owner 是持有页的撤销令牌；必须把 `SharedPages` 留在可隔离的记录中。`DeviceDma::bind_shared` 在发布前校验 `proof` 与本次请求（请求序号、作用域、方向、约束、长度、访问门）完全一致，并校验段约束与精确覆盖；不匹配时正常释放错误绑定并返回 `WrongOwner`（不反向隔离）。用 `DmaBinding::shared_phys_limit(&self) -> Option<u64>` 表达转换后端可接受的物理地址**含尾**上限，由 `DeviceDma` 同名方法查询；转换后端返回 `None` 时 `bind_shared` 统一返回 `Unsupported`，没有证据不选任意地址。
- `ax-mm` 保留 `SharedBuffer::attach_with_owner`，新增 `SharedBuffer::allocate_for_device(dma: &DeviceDma, size: NonZeroUsize, memory_type: CpuMemoryType) -> MmResult<Self>`。`ax_mm::CpuSync` 的 `PublishCpuWrites`、`AcquireDeviceWrites` 区分观察点；`SharedBuffer::sync_range(&self, action: CpuSync, range: dma_api::ByteRange) -> Result<(), DmaAccessError>` 获取访问门。`ByteRange::new(offset: usize, len: usize, limit: usize) -> Result<Self, DmaAccessError>` 与 `offset()`、`len()` 表示受检字节区间，实际操作时也校验后备长度。空区间不触碰缓存。
- `DmaAccessPool::quarantine(&mut self)` 仅关闭本池并标记池内租约（确认停止后仍可退休恢复）；终态故障必须调用 `DmaAccessPool::quarantine_backings(&mut self)`，同时把池内每条记录的共享访问门置为终态隔离（幂等、不释放页/IOVA/导出者、不清除已持租约）。`DmaMapping::is_unique(&self) -> bool` 用于独占登记校验；`DmaMapping::quarantine_handle(&self) -> BackingQuarantine` 返回不保活页/映射的弱隔离句柄。
- `DmaAccessPool::prepare_batch(&mut self, requests: &[(&DmaMapping, DmaDirection)]) -> Result<PreparedBatch<'_>, DmaAccessError>`。`PreparedBatch::segments(index)` 按输入下标借用 `Result<&[DmaSegment], DmaAccessError>`；`prepare_batch_iter` 可直接读取定长迭代器，无需调用方构造临时数组。`publish(self) -> Result<PublishedBatch, DmaAccessError>` 在移交记录前复核跨池终态隔离，失败不得通知硬件，未发布的准备对象析构回滚。`unsafe DmaAccessPool::retire_batch_after_stop(&mut self, batch: PublishedBatch) -> Result<(), RetireBatchError>` 验证通过后逐项归还。校验拒绝时错误携带原令牌与原因，调用方可向正确的池重试。空批次没有访问，也不占用槽或消耗代际，丢弃不影响后续容量。已发布批次不能克隆，丢失时池仍保持访问，异常不得丢失隔离记录。
- `ax_driver::rknpu` 提供 `dma() -> Result<DeviceDma, Error>` 与 `register_mapping(bind: impl FnOnce(&DeviceDma) -> Result<DmaMapping, DmaAccessError>) -> Result<Arc<RegisteredBuffer>, Error>`。先在会话内阻止新提交，再在锁外绑定，直到登记成功或被拒映射撤销完毕才恢复提交，不能先装页表再申请登记。登记表按后备访问门和设备约束复用，返回对象的 `dma_addr() -> DmaAddr` 与 `len() -> usize` 只读。相同后备的重复映射应在绑定前复用；Starry 的后备只弱引用对应登记，活跃句柄持有强引用，映射保活不反向拥有登记。保留 `submit_rawio`、`action`、`normalize_core_mask` 和 ABI 类型；`Error` 的新增错误在用户边界按类别转换。

## 通用设备内存交接（0.11 迁移契约）

范围是能被设备访问的内存，不包括纯 CPU 缓冲区。`DeviceDma` 收窄能力，`DmaOp` 提供后端；地址域相等不说明设备作用域相同。地址、长度、方向、对齐、掩码、边界和段数必须在发布前校验。Direct 使用验证窗口，Translated 由域安装和失效，二者都不从裸物理地址猜测可达性。`ax-mm` 持有页与别名属性；文件权限、fence 和配额留在内核，协议、描述符可见性屏障、门铃与硬件完成证据留在驱动。参考 Linux v6.12 [page pool](https://github.com/torvalds/linux/blob/v6.12/Documentation/networking/page_pool.rst) 的回收原则及 [VirtIO 1.2 §2.7、§5.1](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html) 的队列与网络设备规则；下述 Rust 状态与拒绝策略是本项目选择。

| 入口 | 状态所有者 | 交接 |
|---|---|---|
| 固定描述符、借用式 streaming | 队列或独占借用 | 保留一致性数组及受检范围交接；不为 Ring 每项创建共享租约 |
| 网卡池与块请求 | 唯一令牌，提交后队列持有 | CPU → Prepared → InFlight → Completed → CPU/回池；未发布错误带回原所有权；发布后不得由普通析构归还 |
| 共享导入 | 后备拥有页，映射持有绑定，池持有每次访问 | 保留上文登记/访问分离；池身份、槽号、代际共同标识记录；代际耗尽拒绝再用，重复/跨池/陈旧完成不能退休新请求 |

只扩展共享池会给独占数据包带来不必要的引用和批处理开销；仅添加检查无法消除重复同步。使用三种存储策略和同一套交接规则。固定队列预分配并持久映射，空闲令牌归队列，跨核归还必须有界且不能丢令牌，耗尽产生背压而不是分配。增长模式显式选择。固定访问池批处理预留工作空间，容量不足在发布前拒绝。每次 CPU/设备转换只有一个维护者：TX 发布有效前缀，RX 发布可写容量、完成只取得已写前缀；保留原始报告长度供协议拒绝。CPU 已改写的数据不得再失效。隔离和范围检查先于任何免维护分支。

块请求持有全部片段而不是仅保存地址。受检设备段按逻辑顺序精确覆盖数据；仅相邻且符合 mask、边界、长度、对齐的段可合并。单段走内联路径；不支持的布局在发布前拒绝或上层拆单。NVMe PRP 首页可有偏移，后续页按控制器页对齐，跨片段的逻辑页不能有物理设备地址空洞；检查列表容量。PRP/PRD/ADMA 的编码不是 DMA 核心职责。多段部分失败退还所有未发布资源，已安装翻译须先撤销并确认失效，失败则隔离。

取消、关闭、超时、热拔插、复位都先阻止不安全的新发布。已发布请求须匹配完成或已证明静止的设备；否则保留队列和资源，迟到完成不可命中新一代。恢复失败终态隔离，不把超时当作停止。诊断计数从池/队列权威状态取得，不引入第二份所有权表。

### 0.11 接口的职责与失败边界

`dma-api` 保留一个包和一个面向设备的 `DeviceDma` 入口。设备能力定义可达范围，内存与映射持有真实存储，所有权层处理交接和隔离，后端完成实际分配、地址转换与缓存维护。槽位、活动索引和批次去重属于池的内部实现，不由消费者维护。

- `DmaConstraints.max_dma_addr` 是设备可达的**含尾地址上限**，不是地址位集合。通用交集取两者较小值；校验末地址须检查加法溢出。比如 `0x2fff` 和 `0x1fff` 共同允许 `0x1000..=0x1fff`。队列只补充协议长度、分配周期等特有限制，不再用位运算重算上界。寄存器的真实位域和物理页编码上限另计。
- 后端按分配、流式映射、设备绑定和缓存操作组合。分配、释放、映射、撤销使用单套 `Result`，区分能力缺失、物理内存、IOVA、安装和撤销失败。释放失败由后端保留仍可达的资源，不能让调用者重复释放。非一致设备使用写回内存必须先确认真实维护能力；一致设备和经批准的非缓存映射不需要这些操作，但仍执行必要的反弹复制和硬件屏障。
- 网卡缓冲区统一执行发布前的准备、转入在途和失败恢复。描述符写入、所有权位、门铃和停止证据仍归队列。批次校验失败不撤销任何未证实停止的访问；丢失非空批次令牌后只可根据真实停止证据逐租约释放。
- NPU 原始提交扫描设备全部存活登记，复用快照容量，消除重复遍历而不缓存上次的可达集合。对正在释放的登记仍检测隔离及撤销进度；快照失败不能在锁内释放最后一个强引用。不得由优化推断某个文件或缓冲区可以不受保护。

### 从请求者自动配置

由 `rdrive` 记录固件和枚举事实，`ax-driver` 找出实际发起读写的主设备并绑定。BSP 在探测前提供总线默认关系、可分配 RAM 与缓存能力，`axklib` 执行经检查的分配和映射。最终交给驱动的仍是 `DeviceDma`，不把固件格式、平台名单或内核回调带进 `dma-api`。例如音频外设的寄存器不是发起 DMA 的控制器，应沿 `dmas` 找到 DMAC；SDIO 功能使用宿主控制器的能力。共享同一份内存不意味着 TPU 和 JPU 可以共享一个设备地址。

1. 查转换要求。设备树按实际请求者解析 `iommus`、`iommu-map` 和掩码，ACPI 按 IORT、DMAR 等表的作用范围匹配。PCI 包含段、主桥、总线、桥路径与请求者 ID；端点可由枚举发现，不要求有独立固件节点。表存在不代表全部设备已启用转换。要求转换时，必须绑定可用的后端，或证实该请求者实际处于受支持的旁路状态；失败不得退回直连。
2. 查直连窗口。设备树沿 DMA 父链组合 `dma-ranges` 的偏移并逐段求交，空属性表示该级不换算，缺失不是声明。`reg` 和普通 `ranges` 是 CPU 侧信息。ACPI 从请求者向上查找 `_DMA`，核对所属对象的 `_CRS`，按地址描述符宽度、类型、生产者、长度和偏移解析。`_CRS` 和 MCFG 分别描述资源和配置空间，都不能充当 `_DMA`。按继承规则处理缓存属性和 `_CCA`。禁用 AML、对象缺失和读取失败必须能区分。
3. 缺少显式窗口时，只有 BSP 或架构对该总线有依据的默认换算才可补足；恒等映射也不例外。优先读取硬件寻址能力，再叠加协议上限。用实际 RAM、保留区、分配器限制与整段设备可达性约束分配，不能把地址位宽当作可访问的整片内存。坏表、冲突、无依据的总线关系或不具备必要缓存操作时，报告请求者及原因，不交付能力。不得保留无条件直连入口。
4. 借用内存仅在物理连续、整段可达、对齐且缓存行所有权都成立时才能原地映射；否则使用受检中转或拒绝。中转页也受同一总线窗口约束，不能弥补未知的地址关系。缓存屏障不能代替真实清理或失效操作。

配置依据与反例：

| 可追溯来源 | 用于核对的行为 |
|---|---|
| Linux v6.12 [平台设备](https://github.com/torvalds/linux/blob/v6.12/drivers/base/platform.c)、[PCI](https://github.com/torvalds/linux/blob/v6.12/drivers/pci/pci-driver.c)、[OF](https://github.com/torvalds/linux/blob/v6.12/drivers/of/device.c)、[ACPI](https://github.com/torvalds/linux/blob/v6.12/drivers/acpi/scan.c)、[地址转换](https://github.com/torvalds/linux/blob/v6.12/include/linux/dma-direct.h) | 由总线选择 DMA 配置来源，区分范围换算与架构默认值，不复制宽松的历史回退 |
| [Rockchip BSP](https://github.com/rockchip-linux/kernel/tree/77168c8d5ab8) 与项目 Orange Pi 5 Plus DTB | DWC3 的实际 DMA 父设备与寻址能力；即使整棵树没有 `dma-ranges`，NPU 仍有 `iommus` |
| [CV181x 设备树](https://github.com/milkv-duo/duo-buildroot-sdk/blob/5b1a8a0bd87bed8eec38b1670c790a4041c50155/build/boards/default/dts/cv181x/cv181x_base.dtsi)、[Sophgo TPU](https://github.com/sophgo/osdrv/blob/e3622ff59a71faf2c43c390921fb5544303111d1/interdrv/tpu/common/cvi_tpu_interface.c) | 非一致设备要做实际维护，控制器能力不能放宽下游字段的编码上限 |

验收要检查请求者最终获得的地址、缓存交接和归还。覆盖多级非零偏移、多段、无独立节点及桥后端点、继承、禁用 AML、坏表、缺转换后端、缺缓存能力；区分模拟、真实固件数据和实机运行。回滚须先排空请求或证实停机，再按依赖逆序撤回，禁止新旧令牌混用。

### 旧直连入口的迁移清单

以 `4b6ca3e15` 为基线，`axklib::dma::device()` 共 23 处引用：19 处生产入口见下表，另外 4 处是 Phytium MCI、RK3568 SDHCI（两处）和 Starry DRM 的测试夹具。测试使用独立的能力，不提供可供生产代码调用的兜底构造器。

| 基线入口 | 数量 | 现在如何取得能力 |
|---|---:|---|
| `ax-driver` 的 PCI 公共入口 | 1 | `pci::device_dma` 以实际枚举路径取得根桥窗口或已绑定的域；同一请求者只收窄已有能力，不新建地址空间 |
| MMIO USB 公共入口 | 1 | EHCI、xHCI、DWC2 分别绑定自身；DWC3 按 `linux,sysdev_is_parent` 确定主设备并核对硬件地址宽度 |
| MMIO AHCI、CV SD、K230 SDHCI、Phytium MCI、Rockchip DWMMC、RK3568 / RK3588 SDHCI、StarFive MMC | 8 | 由 `fdt_device_dma` 绑定实际宿主，协议字段与硬件位宽继续限制地址；控制器与块设备使用同一能力 |
| AIC8800、FXMAC、Loongson GMAC、RK3568 GMAC | 4 | SDIO 经宿主控制器；其余按网卡节点绑定。控制器、队列和注册使用同一作用域 |
| FDT / ACPI 网卡注册 | 2 | `register_net` 接收探测时取得的 `DeviceDma`，不在注册时重复解析、创建作用域 |
| SG2002 音频 | 1 | 跟随 `dmas` 的 phandle 绑定 DMAC，不使用音频外设寄存器推算 DMA 地址 |
| SG2002 TPU / ION、JPU | 2 | 各自按活动 FDT 的唯一可用节点绑定。ION 向 TPU 提供设备地址，用户映射只接受后备分配提供的连续物理地址凭据 |

VirtIO 还有协议层区分：协商 `ACCESS_PLATFORM` 的网络队列使用平台能力；只会传递客户机物理地址的 HAL 在建队列前检查一致性、恒等换算和完整 RAM 覆盖，不能把 IOVA 当物理地址。硬件允许 64 位不等于全部 64 位地址都可用。

### 跨内核接入与类型边界

类型化分配、借用和设备写回共用 `DmaPod`，采用 `bytemuck::Pod`。仅 `Copy` 不保证零值有效，也不保证任意写回都可读。设备表示不含引用、非法位模式或隐式填充。保留位显式存储并初始化；驱动按协议核对大小、对齐、字段偏移和字节序。外部对象不能证明布局时，使用本地整数或字节表示并在边界转换，不把原始设备数据直接解释成受限的 Rust 值。

`dma-api` 核心使用 `no_std`、`alloc` 和指针宽度原子。`DmaAccessPool` 由调用方独占操作，不引入锁提供者。只有可选的 `pool` 缓冲池通过 `dma_api::sync` 接入 `ax-sync` 的 `SpinOps` 和 `ContextOps`；最终系统各绑定一次，不能同时链接两套提供者。临界区保存并恢复进入前的抢占和本地中断状态。缺少原生 64 位原子时，池的代际和统计通过同一同步接口保护完整 64 位值，不缩短代际。

固定池独占构造，运行期不扩容。本地缓存命中不取共享队列锁；跨核归还和共享取槽短时互斥。增长池在任务上下文预留唯一位置，解锁后申请后备，复核是否仍接受增长后才能交给队列或申请者。失败、关闭或取消必须归还预留，在锁外撤销未发布的资源。保留底层错误，不能把映射失败误报为池满。驱动同时遇到提交和回收失败时保留两个原因；不能确认停止或回收失败时，诊断不得代替隔离。

独立消费者按默认和 `pool` 两种配置分别验证，不能依赖工作区特性合并、宿主测试提供者或直接依赖传递包。检查真实链接、取还、缺失和重复绑定、非法元素拒绝及无原生 64 位原子的目标。宿主模拟不证明真实中断屏蔽、固件路由或缓存可见性。

### 迁移与证明

| 包或调用方 | 迁移边界 |
|---|---|
| `dma-api` 0.10 → 0.11；`rdif-eth` 0.6 → 0.7；`rdif-block` 0.13 → 0.14 | 同步 workspace 与锁文件；不提供旧版绕过校验的入口，不发布 crate |
| `rd-net`、ax-net、VirtIO-Net、E1000、DWMAC、RTL8125、FXMAC、YT6801、AIC8800 | 固定池、队列令牌、设备作用域及一次交接，软件路径保留 CPU 完成语义 |
| ax-block、NVMe、AHCI、CQHCI、SD/MMC 与主控 | 独占单段与 SG；非 SG 设备显式收窄，保留协议上限 |
| axklib、ax-mm、ax-runtime、ax-driver、axvm、VirtIO 队列、Starry、图形/音视频/USB/TPU 及测试 | 核对所有直接/间接使用点，沿用适合各自的固定、借用或共享路径；不改用户 ABI |

在相同配置对照 `138bebeea7`，记录预留字节、预热后分配、重映射、复制次数与归还平衡。直接映射固定池每包前三项应为零；必要 bounce 单列。吞吐及尾延迟用相同工作量和计时窗口，不把启动时间当作收发时间。检查错误作用域、池满、代际、回滚及故障；运行 E1000 双 4 MiB、双 VirtIO-Net、NVMe direct/translated 跨页 SG、VirtIO Block、共享 IOMMU、PRIME 和 RK3588 双 DTB；硬件缺席不算通过。回滚时先排空或停机，逆序撤销本轮变更，统一恢复依赖版本并重建；不混用新旧令牌。

### 零额外复制与队列边界

- 块缓存写回只读快照共享原帧字节，写回期间若有并发修改才分离副本（COW）。独立保留脏位与代际，旧完成不能清掉新写入。沿用帧预算上限与满额就地写回策略；共享只发生在 CPU 缓存内，不改变已发布的设备映射。当前 `BlockDevice::write_block` 只接收连续切片，因此多帧合并写仍会拼接一次；这与 DMA 段的地址归并不同。
- 已独占的 Buffer 移交令牌，不克隆数据。只读且调用期内有效的字节或描述符优先借用；只有私有派生数据确需修改时才分配副本。不得对已登记 DMA 地址、`MAP_SHARED`、PRIME 或在途设备写入做透明写时换页。需要不可变快照的用户命令、设备不可达的 bounce 和可变别名边界的必要复制分别记录。SG 传递地址视图，不拼接 payload。
- 固定池连同令牌存储须足额预分配，现有 RX 启动预算至少容纳 ring 加上 `max(ring, QUEUE_BUDGET)` 及实际并发保留量。硬件只返回槽号时，新一代复用前必须排空旧完成，软件代际不能替代。批处理输入数与唯一租约数分别有界。封门与发布串行；队列已接收前缀不同于同一批映射的原子准备。无法确认停机需保留整条仍可达队列。E1000、DWMAC、YT6801 和 RTL8125 通过 `rdif_eth::QueueStopState` 传递停机结果；开始停机即拒绝后续提交，只有设备复位及停止条件确立后才能释放已暴露的环。
- NVMe 按逻辑顺序处理段，不按 DMA 地址排序。允许在页边界跳至更低的地址；禁止页内空洞与无法由 PRP 描述的布局。
