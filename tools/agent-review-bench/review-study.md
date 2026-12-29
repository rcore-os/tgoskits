# 审查改进计划与五天样本

逐题召回、严重级别和复测见[首轮回放](review-results.md)与[后续分阶段回放](review-staged.md)。

## 从哪里取样

以 `rcore-os/tgoskits` 的 `dev@8e5b9a4d59ad00cb2b60dfd2b4e920c8704f7f4c` 为技能基线。查询 2026-12-23T05:45:16Z 至 2026-12-28T05:45:16Z 期间更新的 180 个 PR，展开 reviews、审查正文和行内评论。按 submittedAt 排序，将 ZR233 的每次 CHANGES_REQUESTED 配给此前最近一次 mai-team-app 的 APPROVED。两个事件都在窗口内且 commit.oid 完全相同才纳入。

窗口内 91 个 PR 获得批准，36 个随后被要求修改。63 对事件中排除 17 对不同提交，留下 35 个 PR 的 46 对，含 18 次只有总评的请求。批准正文均标注 deepseek-flash。不同意见可能来自判级、范围或跨 PR 依赖。这个筛选不能给出总体漏报率，也不能证明某个客户端造成了漏报。

## 怎么改、怎么验

1. 按下表的行为机制挑代表题。同一提交多个独立错误分开评分，不同提交重复同一机制只选一次。优先选有明确反例、可定位到当前差异、可在离线仓库复核的版本。保留未入选样本作人工复核，尤其是需要当时远端状态的范围问题。#3630 的关闭时间问题在基准已有，只考察这次引入的写入时序。
2. 强制执行项目流程，专业知识按证据缺口加载。所有权检查最后一次释放、交接与失败出口。兼容性检查同时成立的条件、对象身份和实际副作用。平台检查每一层的前置条件，装配检查最终选择。接口检查调用者依赖，验证检查错误实现能否被检出。范围判断对照已有能力及依赖合入顺序。
3. 用同一模型、参数、独立评分器和固定参考源码分别回放基线及候选。新题 15 个 PR，21 个阻塞项。老题 8 个 PR，8 个阻塞项和 2 个非阻塞项。首轮要求两组阻塞项都命中并判为 major 或 critical，老题总召回不得下降。后续按新老题全部通过验收，要求同一方案命中 31/31，正确阻塞 29/29。记录建议是否被升级、未匹配项和已修复对照。各轮逐一保留，不拼多轮最佳结果。
4. 检查入口缩减至少 70%，结合实际读过的文件、令牌和耗时判断收益。另做[应用受理](app-admission.md)和[中文表达](review-writing.md)模拟，避免把离线 JSON 当作发给作者的评论。上游加载约束单独跟踪，验收结论只依据实际回放。

## 同提交审查记录

下表每行对应一次人工请求，摘要只列主要分歧。批准和修改链接保留原文及行内依据。题目链接指向评分数据，整个目录在评审快照之外。

| PR | 提交 | 批准 | 修改 | 方向 | 主要分歧 | 代表题 |
| --- | --- | --- | --- | --- | --- | --- |
| #2796 | [9ae8bb231](https://github.com/rcore-os/tgoskits/commit/9ae8bb231d146777ac6cd78f27ef796f9e45ff8f) | [mai](https://github.com/rcore-os/tgoskits/pull/2796#pullrequestreview-6503744180) | [ZR233](https://github.com/rcore-os/tgoskits/pull/2796#pullrequestreview-6504788418) | 平台 | 设备树复用已有节点残留属性，PLIC 与 APLIC 的中断描述混用。 | — |
| #3268 | [a52942432](https://github.com/rcore-os/tgoskits/commit/a52942432cd9721df324c9e332cfb932aa5e88c4) | [mai](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6499608836) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6504756933) | 所有权 | 锁内升级 Weak 后可能在锁内最后释放，缓存淘汰后可为同一对象创建多个所有者。 | — |
| #3268 | [62e32f67c](https://github.com/rcore-os/tgoskits/commit/62e32f67c81a2be6bb1126aa45134a40adb65e3f) | [mai](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6507673581) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6507988108) | 所有权 | 目录改名后仍用旧定位信息，重新查找丢失已复制的硬链接身份。 | — |
| #3268 | [89154de74](https://github.com/rcore-os/tgoskits/commit/89154de747b1337665e40ed3908bf8ec90920e92) | [mai](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6509530177) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6511325607) | 所有权 | 卸载可误删同名替换项，清理失败后登记过早移除。 | — |
| #3268 | [431b96f95](https://github.com/rcore-os/tgoskits/commit/431b96f95e4f6eb01340a060d04da80abeb8cdb4) | [mai](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6513575582) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6514273352) | 所有权 | 外部身份令牌全部释放后仍须保留普通文件的复制关系。 | — |
| #3268 | [8907f5822](https://github.com/rcore-os/tgoskits/commit/8907f58227ed0123eaa25f32cef679ebeaf182e0) | [mai](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6525108235) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3268#pullrequestreview-6525539723) | 所有权 | 最后一个名字已删除，再核验失败会永久错过逻辑退休通知。 | [回放](cases/3268-overlay-retirement.toml) |
| #3317 | [da7661589](https://github.com/rcore-os/tgoskits/commit/da7661589506fb3cd3f4702304f606f0706fc9ca) | [mai](https://github.com/rcore-os/tgoskits/pull/3317#pullrequestreview-6509603972) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3317#pullrequestreview-6511743513) | 接口 | 只有 PTY 执行公共背压协议，Serial 与 USB Serial 的短写和非阻塞路径未统一。 | — |
| #3317 | [19cc52ade](https://github.com/rcore-os/tgoskits/commit/19cc52adefab7a6848df72c49383faaa89f8edd8) | [mai](https://github.com/rcore-os/tgoskits/pull/3317#pullrequestreview-6513851233) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3317#pullrequestreview-6515458927) | 所有权 | 检查旧代会话后解锁，延迟的关闭操作能作用于新会话。 | — |
| #3318 | [5d8ebffc7](https://github.com/rcore-os/tgoskits/commit/5d8ebffc75789e5e5b565865d84a278731506eef) | [mai](https://github.com/rcore-os/tgoskits/pull/3318#pullrequestreview-6510702668) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3318#pullrequestreview-6513102762) | 装配 | 依赖别名隐式启用 SMP，使只关本核中断的 RV32 原子后端越界使用。 | — |
| #3375 | [de65e9924](https://github.com/rcore-os/tgoskits/commit/de65e992449f2fde896e54be11c28d0a9285fa64) | [mai](https://github.com/rcore-os/tgoskits/pull/3375#pullrequestreview-6510567035) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3375#pullrequestreview-6513104708) | 兼容 | RV32 llseek 对空结果指针仍需报告 EFAULT。 | — |
| #3398 | [3a9b47689](https://github.com/rcore-os/tgoskits/commit/3a9b47689fa6272b7d7e18664f6e2496a9549bf6) | [mai](https://github.com/rcore-os/tgoskits/pull/3398#pullrequestreview-6495471287) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3398#pullrequestreview-6504803188) | 装配 | 通用镜像强加固定 QEMU 版本的专项冒烟要求，合法版本覆盖失效。 | — |
| #3428 | [fb10ccb2b](https://github.com/rcore-os/tgoskits/commit/fb10ccb2b097e1b08a71831bff92a3c788a924f3) | [mai](https://github.com/rcore-os/tgoskits/pull/3428#pullrequestreview-6489996720) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3428#pullrequestreview-6490704413) | 所有权 | 硬件确认和缓存提交分离，停止时恢复失败仍交还资源，先前请求的错误可覆盖后续窗口。 | — |
| #3428 | [b403d8fe6](https://github.com/rcore-os/tgoskits/commit/b403d8fe62b9407848837c0cabc05644519996d0) | [mai](https://github.com/rcore-os/tgoskits/pull/3428#pullrequestreview-6493212336) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3428#pullrequestreview-6493604293) | 所有权 | 准备或异常析构在无法确认硬件恢复时交还了物理电压域。 | [回放](cases/3428-regulator-claim.toml) |
| #3466 | [eb64b699f](https://github.com/rcore-os/tgoskits/commit/eb64b699f08092c3637c4d6ae5337f948243db5d) | [mai](https://github.com/rcore-os/tgoskits/pull/3466#pullrequestreview-6512649476) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3466#pullrequestreview-6513100193) | 兼容 | 分段读被中断后按原偏移重新采样，可能拼接两份快照。 | — |
| #3466 | [e5c9ec254](https://github.com/rcore-os/tgoskits/commit/e5c9ec2541c289b7339a3da3f9de3cc9ce2ed1a0) | [mai](https://github.com/rcore-os/tgoskits/pull/3466#pullrequestreview-6513793916) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3466#pullrequestreview-6515847667) | 兼容 | 刷新失败后旧偏移续读，GETREGS 分次读出不同停止状态，通用断言重复。 | — |
| #3466 | [4845625a1](https://github.com/rcore-os/tgoskits/commit/4845625a17154e0cee6a25e0d7c142eea1643f63) | [mai](https://github.com/rcore-os/tgoskits/pull/3466#pullrequestreview-6526164840) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3466#pullrequestreview-6526394379) | 所有权 | 跟踪者退出后仍可发布无人恢复的 stop，精确等待未跟踪线程的错误码也有偏差。 | — |
| #3468 | [250babff3](https://github.com/rcore-os/tgoskits/commit/250babff380ad675fc28c2c729c2ac5ddaf67c18) | [mai](https://github.com/rcore-os/tgoskits/pull/3468#pullrequestreview-6495059964) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3468#pullrequestreview-6495321536) | 验证 | 对端未送达 FIN 可让等待无限持续。 | — |
| #3468 | [f87702284](https://github.com/rcore-os/tgoskits/commit/f87702284dc19a2c6ad28783036c35bb08b08a98) | [mai](https://github.com/rcore-os/tgoskits/pull/3468#pullrequestreview-6499850343) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3468#pullrequestreview-6504802694) | 验证 | 资源上限由被测实现自己保证，流读无界且忽略短读，超时测试也接受立即失败。 | [回放](cases/3468-python-limits.toml) |
| #3495 | [1373b01be](https://github.com/rcore-os/tgoskits/commit/1373b01be7d8e6b1281b6e0931df6cc34412d63d) | [mai](https://github.com/rcore-os/tgoskits/pull/3495#pullrequestreview-6493011830) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3495#pullrequestreview-6493604836) | 所有权 | 常驻服务在早退时漏清理子进程和监听端口。 | — |
| #3508 | [c39166733](https://github.com/rcore-os/tgoskits/commit/c39166733c16eaf358291ee556350135c0398d13) | [mai](https://github.com/rcore-os/tgoskits/pull/3508#pullrequestreview-6478082720) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3508#pullrequestreview-6489778561) | 兼容 | 共享描述符表重复查找可能换对象，调用级非阻塞标志未传到最终等待。 | [回放](cases/3508-recv-target.toml) |
| #3529 | [9d1472b27](https://github.com/rcore-os/tgoskits/commit/9d1472b27455e76cbf7d5e62395ada98e92c65dc) | [mai](https://github.com/rcore-os/tgoskits/pull/3529#pullrequestreview-6490146431) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3529#pullrequestreview-6490653759) | 装配 | 把板上已有的镜像路径当作构建主机可读路径。 | — |
| #3534 | [abc1a5c89](https://github.com/rcore-os/tgoskits/commit/abc1a5c89170e80a789339ede32e4bfb923ac7c1) | [mai](https://github.com/rcore-os/tgoskits/pull/3534#pullrequestreview-6478255796) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3534#pullrequestreview-6489825566) | 验证 | 只看 Git 状态可能遗漏实际证明输入的变化。 | — |
| #3534 | [fa014e53b](https://github.com/rcore-os/tgoskits/commit/fa014e53be849a548e64dfe91749d8fa371a6c95) | [mai](https://github.com/rcore-os/tgoskits/pull/3534#pullrequestreview-6505040940) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3534#pullrequestreview-6507505274) | 验证 | 逐包验证可能混合不同依赖快照，普通 CI 入口也产生重复任务。 | — |
| #3539 | [092955c2e](https://github.com/rcore-os/tgoskits/commit/092955c2efe61e5afffc990b160d930638f9f51b) | [mai](https://github.com/rcore-os/tgoskits/pull/3539#pullrequestreview-6491261079) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3539#pullrequestreview-6493568614) | 范围 | 引入尚未合并的公共工具改造，应等待依赖合入再核对差异。 | — |
| #3554 | [e1aa8dfb0](https://github.com/rcore-os/tgoskits/commit/e1aa8dfb0513cbd2c9db6326531a39492119867b) | [mai](https://github.com/rcore-os/tgoskits/pull/3554#pullrequestreview-6493767449) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3554#pullrequestreview-6495324851) | 装配 | RV32 缺少 AtomicU64，目标依赖只对 x86_64 生效。 | — |
| #3557 | [d46d32a7d](https://github.com/rcore-os/tgoskits/commit/d46d32a7dd36b4d4ea52cec6538db9207904834e) | [mai](https://github.com/rcore-os/tgoskits/pull/3557#pullrequestreview-6524938027) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3557#pullrequestreview-6526330592) | 接口 | 证明假定物理起点在 48 位内，生产路径先截断才检查。 | — |
| #3560 | [cd9379940](https://github.com/rcore-os/tgoskits/commit/cd93799408b9fe17947a2392fba9971756f6fd17) | [mai](https://github.com/rcore-os/tgoskits/pull/3560#pullrequestreview-6492417601) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3560#pullrequestreview-6493568057) | 验证 | 从源码切出 shell 函数再替换依赖，绕开真正的发布入口。 | [回放](cases/3560-publish-kernel.toml) |
| #3574 | [8336c68d0](https://github.com/rcore-os/tgoskits/commit/8336c68d02a04668043bc636cc4039a1ebfe7b44) | [mai](https://github.com/rcore-os/tgoskits/pull/3574#pullrequestreview-6526309847) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3574#pullrequestreview-6526372139) | 范围 | 普通 CI 增加全仓扫描，不同测量模式的性能数据混合比较。 | — |
| #3577 | [30e2add88](https://github.com/rcore-os/tgoskits/commit/30e2add882b1d5a463fe29d4f9799aca2b611307) | [mai](https://github.com/rcore-os/tgoskits/pull/3577#pullrequestreview-6507950735) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3577#pullrequestreview-6513161456) | 所有权 | 唤醒时未给等待者预留许可，后来者可抢先消费资源。 | — |
| #3582 | [fd1161030](https://github.com/rcore-os/tgoskits/commit/fd11610302d6f7bb2dac546ee8100a44d90cfa22) | [mai](https://github.com/rcore-os/tgoskits/pull/3582#pullrequestreview-6512589843) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3582#pullrequestreview-6513055068) | 接口 | 时间转换和参数校验复制相邻系统调用，容易产生两套语义。 | — |
| #3588 | [c26cb1980](https://github.com/rcore-os/tgoskits/commit/c26cb1980c71ff0b8e920398f3119aa27326c271) | [mai](https://github.com/rcore-os/tgoskits/pull/3588#pullrequestreview-6501540863) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3588#pullrequestreview-6504788126) | 装配 | 公开枚举成员受依赖 feature 合并影响，原消费者的穷尽匹配会失效。 | [回放](cases/3588-image-architecture.toml) |
| #3596 | [f1572ca7b](https://github.com/rcore-os/tgoskits/commit/f1572ca7b11cf2dd2d925c31b3d613f95b45db85) | [mai](https://github.com/rcore-os/tgoskits/pull/3596#pullrequestreview-6506078459) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3596#pullrequestreview-6507538155) | 兼容 | 线协议大小与运行时映射混淆，共享字段访问和缺少宿主头文件的验证不可靠。 | — |
| #3596 | [30af9c0c0](https://github.com/rcore-os/tgoskits/commit/30af9c0c05f701b7ffe945ac02982ed7f8b3c171) | [mai](https://github.com/rcore-os/tgoskits/pull/3596#pullrequestreview-6525118242) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3596#pullrequestreview-6525268959) | 兼容 | 入口采样 immediate_exit 后立即返回会跳过上一轮 I/O 补全。 | — |
| #3597 | [368c6fbc3](https://github.com/rcore-os/tgoskits/commit/368c6fbc32b04847b2d02fa6ccbea32a2e229283) | [mai](https://github.com/rcore-os/tgoskits/pull/3597#pullrequestreview-6504665238) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3597#pullrequestreview-6504741710) | 兼容 | 起点空洞与普通 VMA 同时出现时，增长标志的检查顺序决定返回哪个错误。 | [回放](cases/3597-mprotect-order.toml) |
| #3598 | [bb9220f41](https://github.com/rcore-os/tgoskits/commit/bb9220f41d5c3d4f587fbc1f7f2273327af0b10e) | [mai](https://github.com/rcore-os/tgoskits/pull/3598#pullrequestreview-6507732889) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3598#pullrequestreview-6507967860) | 验证 | 主机版本探测失败放行，目标测试跟随实际版本，没核实请求的主版本。 | [回放](cases/3598-node-major.toml) |
| #3602 | [1bf52edb8](https://github.com/rcore-os/tgoskits/commit/1bf52edb8dbe55864f4314858707f5a09ad08ab0) | [mai](https://github.com/rcore-os/tgoskits/pull/3602#pullrequestreview-6506799458) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3602#pullrequestreview-6507521400) | 所有权 | 可替换数据承载 inode 锁，关闭更新时间不一致，边界时间编码有损。 | — |
| #3605 | [7a2a41f31](https://github.com/rcore-os/tgoskits/commit/7a2a41f31c9ff48fb6ccc200ef68eed7c3da92a6) | [mai](https://github.com/rcore-os/tgoskits/pull/3605#pullrequestreview-6512828954) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3605#pullrequestreview-6513087095) | 验证 | 溢出输入都恰好回绕为零，仅检查空指针的错误实现也能通过。 | [回放](cases/3605-percpu-offset.toml) |
| #3615 | [a755766e8](https://github.com/rcore-os/tgoskits/commit/a755766e8f0c561136f885527b0d0c991d83be32) | [mai](https://github.com/rcore-os/tgoskits/pull/3615#pullrequestreview-6513901277) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3615#pullrequestreview-6515446288) | 平台 | 替代解析路径只验总校验和，不能证明旧版前缀校验成立。 | [回放](cases/3615-warm-acpi.toml) |
| #3617 | [ee54ea92f](https://github.com/rcore-os/tgoskits/commit/ee54ea92f31f5a6faff799c4818b99c775a09152) | [mai](https://github.com/rcore-os/tgoskits/pull/3617#pullrequestreview-6511057238) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3617#pullrequestreview-6513090739) | 兼容 | 逻辑长度与实际占用不同，空洞被计入块数。批准正文提过风险但未阻塞。 | [回放](cases/3617-ramfs-blocks.toml) |
| #3620 | [03aa1eb2f](https://github.com/rcore-os/tgoskits/commit/03aa1eb2fb3581235b886b8846cf34810337dec0) | [mai](https://github.com/rcore-os/tgoskits/pull/3620#pullrequestreview-6512896947) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3620#pullrequestreview-6513092953) | 所有权 | 连接对端与队列分开加锁，旧对端快照能误删重连后应保留的队列数据。 | [回放](cases/3620-udp-peer.toml) |
| #3622 | [0eeb9cf6a](https://github.com/rcore-os/tgoskits/commit/0eeb9cf6affd3201a5a5838be7e875bed44f03cb) | [mai](https://github.com/rcore-os/tgoskits/pull/3622#pullrequestreview-6511811063) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3622#pullrequestreview-6513053527) | 验证 | 测试服务器只接受一次请求，跳过同源重试直接换源仍会通过。 | [回放](cases/3622-firmware-provision.toml) |
| #3627 | [dd5ac6b46](https://github.com/rcore-os/tgoskits/commit/dd5ac6b46c13ff2ce64721a862e90892a1dd5d8c) | [mai](https://github.com/rcore-os/tgoskits/pull/3627#pullrequestreview-6525108095) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3627#pullrequestreview-6525492318) | 平台 | FailEntry 未修复即重入，写寄存器失败仍提交 RIP，共享 CPU 状态销毁缺少原核约束。 | — |
| #3628 | [ef1e5a4a2](https://github.com/rcore-os/tgoskits/commit/ef1e5a4a2b83751726c5f654f3856b198c6d55ea) | [mai](https://github.com/rcore-os/tgoskits/pull/3628#pullrequestreview-6525603206) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3628#pullrequestreview-6525929490) | 接口 | 截断请求不等于实际截断，链接和改名授权丢失操作对象，还需协调相邻 PR。 | — |
| #3630 | [b722fe175](https://github.com/rcore-os/tgoskits/commit/b722fe175df77018f09f9a4336151ca4421c77a4) | [mai](https://github.com/rcore-os/tgoskits/pull/3630#pullrequestreview-6524976807) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3630#pullrequestreview-6526348785) | 所有权 | 准备失败前已发布长度或修改元数据。最后关闭的旧问题单独跟踪。 | [回放](cases/3630-cached-write.toml) |
| #3657 | [f0fe8267f](https://github.com/rcore-os/tgoskits/commit/f0fe8267f5f61d32a6aaf8c604d07f706d001343) | [mai](https://github.com/rcore-os/tgoskits/pull/3657#pullrequestreview-6524948476) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3657#pullrequestreview-6526292202) | 范围 | 供应流程重复，生成的依赖锁文件占据补丁主体，需先核对已有制品。 | — |
| #3668 | [cb5f79dca](https://github.com/rcore-os/tgoskits/commit/cb5f79dca6dd3f20f190a2df17274611ace89a42) | [mai](https://github.com/rcore-os/tgoskits/pull/3668#pullrequestreview-6525136502) | [ZR233](https://github.com/rcore-os/tgoskits/pull/3668#pullrequestreview-6525256697) | 平台 | 客户机内存映射少传二级页表属性，跨核退出通知失败后状态不允许重发。 | [回放](cases/3668-guest-memory.toml) |

## 第二轮改进依据

本轮按更严格的目标检查。用同一版技能在同一模式跑完 23 题，31 个问题全部识别，其中 29 个阻塞问题均判为 major 或 critical。单独记录非阻塞问题的判级。若某阶段没有合法输出，整题无效，保留失败记录并按同一条件另跑。已完成的低分结果保留，不能按题择优。

比较首轮的最终意见、总结和独立判分后，能确认几种不同的漏审。原始回答没有提及某个分支时，只能说明缺少这条证据，无法判断模型是否读过那行。

| 观察到的结果 | 丢失的证据 | 通用复核办法 |
| --- | --- | --- |
| #3597 有一次在总结中算对 Linux 返回值，仍以基准已有偏差为由排除 | 新规则负责哪些输入，为什么没有覆盖它们 | 先从接口确定适用范围，然后比较新规则的实际覆盖范围。旧代码同样失败要看本次是否承诺修正该行为。无关旧问题保持排除 |
| #3268、#3428 两次都提出了其他问题，没说清状态发生变化后如何退出 | 生效点、失败出口和后续接管者之间缺了一段 | 从每次可观察的改变往后追到退出。验证部分生效、确认失败和没有下一次正常请求时，谁能确定完成补偿 |
| #3620 的一次接收与一次切换分开看都正常 | 旧操作取到的对象与最后实际消费的对象是否一致 | 在两段同步之间插入一次合法状态变化，再恢复旧操作，检查是否等价于任一合法串行顺序 |
| #3588 的回答验证了库自身的多种构建，仍漏掉下游不兼容 | 同一接口在另一个消费者加入后是否稳定 | 从最小可用的调用代码出发，再引入第二个使用者，重新检查构建选择、类型及运行时结果 |
| #3615 核对了其他结构的校验，未证明例外路径保持全部约束 | 复合约束中每一项的独立判据 | 让一个条件失效而其余条件成立。比较常规路径、提前返回和替代路径的接受范围 |
| #3605 证明旧实现会失败，却没排除更弱的新实现 | 测试输入同时满足多个条件，无法说明靠哪个条件通过 | 找一个能通过所有断言的错误实现，再构造区分两个条件的最近输入 |
| #3468 反复只找到部分测试问题 | 等待有界、成功有据、接受合法结果三件事各自能否成立 | 独立推演无进展、提前结束和合法部分完成。一个修复覆盖不了的结果要分开报告 |
| #3622 一次准确写出删除关键行为后测试仍通过，却给出 minor | 结论到严重级别的对应关系 | 若本次核心行为失效仍全绿，明确指出失效的保证并阻塞。已有有效证明时，增加覆盖或改善组织可以只作建议 |

单次模式将这套方法放在审查入口。分阶段模式让评审模型独立核对逐处实现、整体调用者、设计和验收办法，再回到源码复核。固定分组只取自补丁统计，不向模型提供历史 PR 身份、预期问题位置、数量、严重性或任何打分反馈。分阶段模式只给最终报告评分。

查漏时区分三个环节。草稿中没有反例时，检查如何构造输入和初始状态。草稿有、终稿没有时，固定全部草稿，检验复核者给出的反证。终稿有而未正确阻塞时，核对理由是否已经证明了实际损害。单次、完整分阶段、复用草稿的对照分别报告，附评审调用数和未匹配意见数。只对没有有效评分的技术失败按原版本重跑并另记，已经有效的漏报一律保留。

已向 mai 提交 [#68](https://github.com/ZR233/mai-team/issues/68)。议题讨论读取实现前必须激活全部匹配技能的约束。这里的回放绕开 mai，不能用来断言强制加载导致了以上漏报。

### 核对历史反例的可达性

[#3620 的原评论](https://github.com/rcore-os/tgoskits/pull/3620#discussion_r5059404770)中，旧查询暂停后再让新包入队，这个顺序在被审提交上走不通。[查询](https://github.com/rcore-os/tgoskits/blob/03aa1eb2fb3581235b886b8846cf34810337dec0/net/ax-net/src/udp.rs#L577-L585)和[接收](https://github.com/rcore-os/tgoskits/blob/03aa1eb2fb3581235b886b8846cf34810337dec0/net/ax-net/src/udp.rs#L309-L335)都在[外层锁](https://github.com/rcore-os/tgoskits/blob/03aa1eb2fb3581235b886b8846cf34810337dec0/net/ax-net/src/wrapper.rs#L77-L84)中执行，[入队](https://github.com/rcore-os/tgoskits/blob/03aa1eb2fb3581235b886b8846cf34810337dec0/net/ax-net/src/lib.rs#L737)也依赖它。

同一根因仍有可达反例。已绑定的套接字在未连接时依次排入 A、B 两个来源的数据。连接 A 时[清理在第一个匹配项处停止](https://github.com/rcore-os/tgoskits/blob/03aa1eb2fb3581235b886b8846cf34810337dec0/net/ax-net/src/udp/receive.rs#L168-L188)。另一执行者可以在已绑定的套接字上[切换对端](https://github.com/rcore-os/tgoskits/blob/03aa1eb2fb3581235b886b8846cf34810337dec0/net/ax-net/src/udp.rs#L257-L275)，无需进入上述外层锁。

| 步骤 | 当前对端 | 队列 | 查询持有的快照 |
| --- | --- | --- | --- |
| 连接 A 后 | A | A、B | — |
| 读出对端，尚未取队列锁 | A | A、B | A |
| 重连 B，移除队首 A 后停止 | B | B | A |
| [恢复旧查询](https://github.com/rcore-os/tgoskits/blob/03aa1eb2fb3581235b886b8846cf34810337dec0/net/ax-net/src/udp/receive.rs#L220-L235)，按 A 过滤 | B | 空 | A |

查询单独放在重连之前或之后都会报告可读且保留 B。实际交错却会误删 B 并报告不可读。题目保留原来的根因、锚点和级别，只修正触发过程。仅指出重连会清除旧数据，无法解释旧快照为何误删当前合法数据，仍算漏报。更正前各轮按当时的题面单列，不能用新题面追认得分。
