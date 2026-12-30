# ArceOS驱动集成测试

本目录是normal方式的驱动测试程序，实际驱动实现位于仓库根drivers目录。Intel HDA 使用 x86_64 Q35、cpu=max、UEFI、512MiB、SMP1；VirtIO Sound 分别运行于 x86_64 Q35 与 aarch64 `virt`。所有镜像均为 freestanding，不启用内核 TLS。ACPICA 与 HDA 输出验收共用一次启动；HDA 双工采集及两个 VirtIO 架构因设备后端或目标架构不同而独立启动。

```text
drivers/
├── Cargo.toml                  一个测试包：arceos-driver-tests
├── suite.toml                  唯一批次/顺序/成员/入口/所需features
├── build.rs                    读取同一清单，生成所选普通顺序调用
├── src/
│   ├── main.rs                 唯一薄入口，整批结束后退出
│   ├── acpica.rs               原ACPICA测试，run入口
│   ├── audio.rs                真实IRQ注册和事件驱动service辅助
│   ├── intel_hda.rs            HDA播放波形与双工采集
│   └── virtio_snd.rs           VirtIO四流共享队列与流间隔离
├── build-x86_64-unknown-none.toml
├── build-aarch64-unknown-none-softfloat.toml
├── qemu-*.toml                  各批次运行环境及音频后端
└── README.md

x86-q35                         1次启动，2项
├── acpica-interpreter           AML解释、通知、退出同步
└── intel-hda                    PCI INTx、显式播放、排空及4096帧输出

x86-q35-hda-duplex               1次独立启动
└── hda-duplex                   双工跨DMA环、采集哨兵、单侧停止与重开

virtio-snd-x86_64                1次启动，virtio-sound-pci streams=4
└── virtio-snd                    两播放/两采集共享队列、pending Abort与重开

aarch64-virtio-sound             1次启动，virtio-sound-pci streams=4
└── virtio-snd-aarch64            与x86相同的跨架构流隔离验收
riscv-aia                       1次启动，1项
└── aplic                        完成令牌、延期屏蔽与来源退休

riscv-plic                      1次启动，1项
└── plic-ownership               宿主线路归属和批量申请回滚
```

## 登记与执行

suite.toml顶部run_order决定启动顺序，batches下嵌套tests决定批内顺序。tests登记ID、名称、唯一函数入口及追加features；pcm_waveform声明该成员需要宿主验证输出。Cargo维护真实依赖：批次启用所选成员所需的依赖。宿主按清单配置 QEMU，构建脚本只生成所选成员的调用和条件编译标记。

Cargo.toml的package.metadata.axbuild.qemu_suite显式选择axbuild的通用declared执行器，package、features、环境与完成协议由suite.toml提供。目标build.rs通过arceos-test-build构建依赖生成绑定，不引用axbuild私有源码。AX_DRIVERS_BATCH/CASES进入构建身份，避免单项/整批混用产物；批次顺序和单项名称只有清单一处登记。架构模块和依赖在编译边界选择，RISC-V 的 `ax-std` 依赖追加 `hv`、`smp`，不改变 x86 批次的运行条件。

生成的selected_drivers.rs仅位于target构建目录，不提交Git。每项正常返回后才打印DRIVER_TEST_PASS；panic立即中止后续调用。全部结束才输出DRIVERS_BATCH_OK，宿主只接受当前批次/选择对应的最终标记。HDA内部不直接exit，退出由统一main负责。

## 功能与边界

ACPICA运行真实解释器和ArceOS线程/分配器/计时，输入为合成ACPI表/AML，检查初始化唯一性、设备ID/资源解析、Notify回调与退出排空。它不验证真实主板固件或实际ACPI IO/PCI/SCI操作。Engine退出及后台工作排空完成后才开始HDA。

HDA 通过新 `rdif-audio` 能力接口运行真实 QEMU 设备。WAV 工况要求 PCI INTx、显式 `start`、写入后立即清零调用方缓冲、全部4096帧硬件进度和 `Drain`；宿主还校验完整 WAV 格式、声道、内容、顺序和静音边界。QEMU 配置明确使用 `msi=off`，防止测试误走 MSI。双工工况使用 `-audiodev none`，播放与采集都跨越 DMA 环；采集要求真实组 IRQ、有效静音帧和有效区间外的哨兵不变，然后单独停止采集、确认播放继续，再重开采集。

VirtIO Sound 根据四条实际 `StreamInfo` 选取共同支持的48kHz立体声S16配置，要求两条播放流共享TX组、两条采集流共享RX组。测试交错不同长度的流数据，pending 时 Abort 并重开一路，逐流核对帧进度，确认同组其他流继续推进。x86_64 和 aarch64 各运行一次。

单项 ACPICA 仍保留共同 HDA 设备和 WAV 捕获后端，但不调用 HDA，不要求不存在的音频输出；选择 `intel-hda` 或整批时，必须验证 `host_pcm_waveform`。临时 WAV 在 target 下独占创建，成功/失败后均清理，不手写第二个 `-audiodev`。波形验证不代表物理声卡可听效果，无需扬声器。
两个 RISC-V 批次都验证宿主登记、失败回滚、共享线路释放和整批申请的归属检查。APLIC 验证真实 MSI、延期完成和退休后迟到完成。PLIC 用 VirtIO RNG 生成真实中断，验证退休时可以先屏蔽再经原端口完成一次，后续硬件认领不受旧令牌影响。两种控制器各启动一次。 [APLIC 来源生命周期](APLIC.md)


## 命令

在tgoskits根目录：

```bash
# x86_64 的三种启动环境，ACPICA 与 HDA 波形共用一次启动
cargo xtask arceos test qemu --arch x86_64 --test-group drivers

# 显式批次或单项
cargo xtask arceos test qemu --arch x86_64 --test-group drivers --test-case x86-q35
cargo xtask arceos test qemu --arch x86_64 --test-group drivers --test-case acpica-interpreter
cargo xtask arceos test qemu --arch x86_64 --test-group drivers --test-case intel-hda
cargo xtask arceos test qemu --arch x86_64 --test-group drivers --test-case hda-duplex
cargo xtask arceos test qemu --arch x86_64 --test-group drivers --test-case virtio-snd
cargo xtask arceos test qemu --arch aarch64 --test-group drivers --test-case virtio-snd-aarch64

# 多选去重，执行顺序仍由清单决定，只启动一次
cargo xtask arceos test qemu --arch x86_64 --test-group drivers --test-case intel-hda,acpica-interpreter,intel-hda

cargo xtask arceos test qemu --arch x86_64 --test-group drivers --list
cargo xtask arceos test qemu --arch x86_64 --test-group drivers --plan

# RISC-V 默认执行两个控制器批次，也可单独选择
cargo xtask arceos test qemu --arch riscv64 --test-group drivers
cargo xtask arceos test qemu --arch riscv64 --test-group drivers --test-case aplic
cargo xtask arceos test qemu --arch riscv64 --test-group drivers --test-case riscv-plic
cargo xtask arceos test qemu --arch riscv64 --test-group drivers --plan
```

plan输出JSON，展示架构、所选成员、features、生成环境/构建身份、配置及是否验证波形。保存文件请写已忽略的target目录。未知、空和不支持架构的显式选择报错，不静默跳过。

CI的drivers组使用原ubuntu-base runner和空cache_key，按声明运行各目标批次，不重复跑单项。PCI/音频中断进度必须来自真实 IRQ 回调；超时失败不通过轮询或放宽时间门限掩盖。

## 新增、修改和删除

遵守[启动复用约束](../../../../../.agents/skills/test-quality/SKILL.md#36-优先复用启动)。新增功能先加入运行条件兼容的批次，所需features取并集；只有明确不兼容或改变被测条件时才新增启动并解释原因。

1. 在src保留唯一实现并提供普通unit返回run入口，正常返回必须意味着检查完成；不得在成员内直接退出整个程序。
2. 在清单登记成员/入口/依赖，更新对应Cargo依赖；不要复制另一份调用名单。涉及新环境时同步batch和run_order及build/qemu配置。
3. 有宿主输出要求的成员必须登记夹具要求，保留单项与整批判定，不能用内核标记替代宿主核验。
4. list/plan核对架构、调用顺序、实际features及启动数，实跑原基线、修改后整批/受影响单项，并注入能被原断言识别的真实错误。
5. 失败应阻止后续成员/整批成功并让外层非零；宿主波形错误即使内核整批已完成也必须失败。恢复后再次通过，保留命令、源码及首错日志。
6. 删除成员时清理独有模块/依赖/夹具；删除批次同步run_order。CI源码路由以声明批次为单位，源文件移动后检查仍被当前组覆盖。
