# 共享 ext4 的异步接入

TGOSKits 的 `kext4` 功能开关把 ext4 挂载交给 X-Kernel 仓库维护的独立 crate。上层通过可等待接口打开文件、修改目录并读写数据。原有同步入口和系统调用 ABI 保持可用。默认配置继续使用 `rsext4`。

## 1. 调用边界

文件系统操作在四层之间流转。例子中的用户进程创建文件时，路径解析会先找到父目录，VFS 再处理名称占用、权限和挂载点检查，最后才把一个目录内的操作交给磁盘格式层。

### 1.1 接口与职责

上层接口由路径到设备逐层缩小输入。设备只处理扇区和完成事件，核心只处理文件系统块和单个名称。

| 入口 | 持有的状态与责任 |
| --- | --- |
| `FsContext`、`OpenOptions::open_async` | 解析路径、跟随链接、执行打开策略和截断 |
| `File`、`DirNode`、`FilesystemOps` | 文件位置、节点身份、挂载关系、目录缓存和同步 |
| `axfs-backends/src/ext4/kext4` | 卷租约、请求编号、版本校验、失败隔离、最后关闭和卸载 |
| `kext4::Filesystem`、`Request` | 磁盘布局、推测修改、日志计划和完成状态 |
| `ax_block::AsyncBlockIo` | 区域转换、缓存范围、设备提交、缓冲区归还和唤醒 |

`VfsFuture` 把可等待方法保留在可动态分发的接口上。共享核心不引用 Future、Waker、锁类型或 OS 服务。其他后端可通过原有同步操作兼容新接口，等待能力以实际后端为准。同步调用通过 `runtime::wait` 等待通知，不能阻塞的环境返回 `WouldBlock`。

### 1.2 文件操作

`resolve_async`、`metadata_async`、`read_dir_async`、`create_dir_async`、`link_async`、`rename_async` 和删除操作处理路径与名称。`read_at_async` 和 `write_at_async` 使用显式偏移，顺序读写在完成后更新文件位置。`append_async` 在同一文件的布局变更范围内确定文件末尾并返回写入长度和新位置。`set_len_async` 和 `sync_async` 分别处理截断和持久化。

普通文件的同步、异步和追加写共用 `ax-fs-ng` 的页缓存。命中同一页的并发读取共用一次填充，等待者可取消。每个 inode 的布局变更和写回各有独立的执行资格。脏页带版本，旧写回完成不会把更新的内容标为干净。截断等待者消失后，下一次访问通过 `settle_resize_async` 等先前发布结束并重新确认磁盘长度。底层单次传输最多 128 KiB，缓存层继续推进剩余范围或返回已完成长度。

宿主管理页、内存回收、目录项和回写队列。共享引擎只在块版本有效时复用有限的元数据镜像，负责 extent、空洞、分配、日志和恢复。X-Kernel 使用 KVFS 和 PageCache，TGOSKits 使用自身的文件缓存。两边读写同一种磁盘格式。

## 2. 同一挂载点内的并发

不同任务各自持有一个请求。路径和目录缓存只在检查或发布时短暂加锁。等待设备时，内核保留对象引用、名称变更状态和写入权，释放锁守卫。

### 2.1 提交与完成

`Engine::drive` 负责把可查询状态机接到块设备。图中的每次循环都可以返回等待，已经完成的设备请求按编号交还给原始操作。

```mermaid
sequenceDiagram
    participant F as 文件 API
    participant E as Engine
    participant K as Request
    participant D as ax-block
    F->>E: execute
    E->>K: submit / advance
    loop 需要读取或发布
        K-->>E: SubmitIo
        E->>D: read / write / flush
        D-->>E: 完成并唤醒
        E->>K: Completion
        opt 发布前
            K-->>E: Access
            E->>E: 预留写集合并复核读版本
            E->>K: Grant 或放弃快照
        end
    end
    K-->>E: Complete
    E-->>F: try_take 的结果
```

`Versions` 在 64 个分片中按物理块保存独立的版本。每片最多保留八个元数据块。偶数表示可读，奇数表示有写入者。授权时先预留写集合再复核读版本。冲突会释放预留，登记等待者后再检查冲突条件并重新取数。不同文件可在多个 CPU 上计算和提交读请求。同一卷的 JBD2 日志按事务编号依次提交。

`Volume` 把分区起点加一次，每批最多接收 32 个核心请求。`device::coalesce` 在批内合并方向相同、物理块相邻的读写，合并上限为 128 KiB。空洞或不连续映射不会被填成一笔范围写。`Engine::device_batch` 并行推进独立请求，遇到 `Flush` 先等前面的传输结束，再单独提交屏障。`Run::complete` 将读结果按原长度拆开，整笔失败时向每个原请求返回错误。带异步端点的原生设备走拥有缓冲区的提交路径。设备完成前保留设备权限和缓存范围，等待者取消也不会提前释放。只有同步接口的文件镜像使用专用任务，队列中的命令拥有自己的数据。

### 2.2 目录与最后关闭

目录修改先保留相关目录的发布状态，再释放命名空间锁并等待后端。一次跨目录改名同时覆盖源和目标。对相同目录的访问会等待当前发布结束，同一目录内的不同名称仍会互相等待。完成时按 `NamespaceOutcome` 更新绑定和缓存，释放命名空间锁后再唤醒。取消后驱逐相关缓存，下次访问等待先前的操作结束并重新查找。

`Identity::regular_file` 通过弱引用复用同一个文件对象。硬链接按文件系统和 inode 编号共享缓存。缓存需要通过 `FileNode` 持有 inode 做后台写回，因此 `CachedFile::install` 把强引用放在 `DirEntry::dentry_data`。目录项释放后，inode 不会通过自己的扩展数据一直持有缓存。

`Engine::displace` 保留被删除或替换的节点，只有 `Request::committed_zero_link` 确认该 inode 的最后一个名字消失，才通知缓存。仍然打开或映射的文件可以读写。最后一个外部持有者退出后，缓存检查页固定状态和后端引用，再丢弃无须保存的脏页。最终释放 `Identity` 时，回收任务先移除旧缓存键，再执行 `Evict`，避免误删同一编号后来建立的缓存。

### 2.3 日志提交与文件同步

有日志的可写卷通过 `Request::buffered` 准备修改。`Engine::drive` 取得块预留后执行 `Request::join`，使多个请求的修改进入同一事务。事务已满时，先释放预留，再提交并重新计算。读请求先查询 `Writeback::lookup` 中的新版本，再查元数据缓存，最后访问设备。没有日志的卷直接推进核心产生的写入和屏障。

`Lifecycle` 分别记录挂载和每个 inode 上的在途操作。文件同步先写回该文件的脏页，再等待同一 inode 上更早进入的修改。`Writeback::request_sync` 根据 inode 和 `data_only` 选择需要持久化的事务。整卷同步等待挂载内更早进入的请求，取卷级目标，等待日志完成回写并刷新设备。

`Engine::sync_journal` 在短锁内通过 `Writeback::begin` 选出唯一提交者，随后把快照交给独立任务。任务在锁外执行 `Commit::publish`。日志提交成功后，`Writeback::committed` 允许对应的文件同步返回。随后 `Commit::checkpoint` 把元数据写到原位置，`Writeback::finish` 释放提交权。小事务可向日志的空闲位置追加，已提交的记录仍保护原位置。整卷同步通过 `request_sync(None)` 要求先刷新原位置再清理日志。即使没有新增修改，之前的提交也可能需要一次清理。`JournalTimer` 定期检查 `Writeback::due`，空闲期间仅持有弱引用。

### 2.4 取消与卸载

`Ticket` 在写入授权前可放弃私有快照，授权后移交后台任务，保留块预留和请求资格。已交给日志任务的事务独立于同步等待者，取消等待不会撤销提交。发布或回写失败时，`aborted` 阻止继续使用卷并唤醒等待者。重新挂载时先恢复日志，再发布根目录。

分步截断通过 `Lifecycle::exclusive` 等待同一 inode 上更早的访问。后来的共享访问等待截断完成。核心返回 `Output::Restart` 时，宿主先持久化本轮修改，保留 inode 的独占资格，再用 `Request::restartable` 继续。调用方此时取消，清理任务会完成剩余步骤。中途无法继续时，宿主停止使用该卷。

卸载时，`CachedWrites::close` 先拒绝新的缓存修改，等待现有写入结束。后端仍可写回之前的脏页。随后关闭挂载入口，等在途操作和已经登记的回收任务结束。最终同步等待日志回写完成并刷新设备，随后退役文件系统缓存。

### 2.5 挂载与多主机保护

`Volume::open` 识别多主机保护（MMP）卷。TG 的可写挂载要求可用的时钟、熵源和刷盘能力。`Config::probe` 检查记录及校验和，遇到文件系统检查程序占用时拒绝挂载。遇到非干净记录时，宿主按指定间隔再次读取，确认序号没有变化后写入随机序号并刷盘，再等待、回读并确认所有权。只有获得 `Lease` 后才允许重放日志。未提供租约的 `Filesystem::open` 和 TG 的 MMP 只读挂载均拒绝打开该卷。

`Guard` 定期检查并刷新记录。续约超时或所有权变化时，`Volume::check_lease` 拒绝后续操作。正常卸载在最后一次同步后停止续约，重新核对所有权并写入干净标记。失去租约后不能清除其他主机的记录。

日志恢复后，`check_groups` 每次检查最多 16 个组描述符块。旧式 `GDT_CSUM` 按文件系统 UUID、组号和跳过校验字段的描述符计算 CRC16，位图不启用元数据 CRC32C。`stat_async` 用 `Operation::Overhead` 扣除文件系统元数据和日志占用的块。

## 3. 切换与验证

工作区依赖固定到 Gitee 的完整提交号。实验分支仅跳过工作区发布预检，依赖发布策略留待独立版本可用后处理。该分支没有改变正式发布流程。

实验分支的同步预检通过 `cargo vendor` 导出锁定版本的 `kext4`。板卡和 KVM 任务从同一次运行接收这个 crate 和 Cargo 校验清单，避免多台机器同时下载整个 X-Kernel 历史。源替换仅写入任务工作区的 `.cargo/.config-local.toml`，其他依赖仍从各自的原始来源解析。本地开发直接使用 Git 依赖。

### 3.1 功能范围

在 `axfs-backends` 或向下传递该开关的系统入口启用 `kext4`。两个开关同时打开时只有共享后端注册 ext4，失败直接上报。要切回原实现需重新构建并关闭 `kext4`。同一卷不能被两套后端同时写入。

共享库处理 HTree 增量目录读取、传统直接和间接块、extent、两种孤儿记录、纳秒时间、扩展属性和配额。普通缓存写在弄脏页面之前，通过 `ReserveWrite` 取得新块与配额。已接受的范围转归文件，取消和短写通过 `ReleaseWrite` 退还剩余映射。后续元数据树分裂仍可能遇到空间不足。无脏映射时，读者固定块版本后可以跳过日志锁，返回前仍需核对读版本。

有日志卷支持分步截断恢复。无日志卷按先数据、后元数据的顺序写入，屏障只能分隔这两步，掉电后可能需要离线修复。传统 inode 支持读写和打洞，部分范围操作要求 extent。共享核心支持的操作仍需各自 VFS 暴露。TG 维持内部配额记账，暂未提供 X 的配额管理入口。

新卷可以通过共享库的 `format::Formatter` 在独占介质上分块创建。TGOSKits 的根盘准备沿用 `grow`，扩容结束后重新读取几何。外部日志和已挂载卷的在线扩容仍不支持。默认后端保留 `rsext4`。

### 3.2 验收入口

`scripts/axbuild/src/test/std.rs` 为共享后端保留独立配置。宿主镜像用例在非零分区偏移上混合同步与异步操作，覆盖硬链接共享、文件同步等待范围、删除打开文件后继续读写、最后关闭及取消同步等待。卸载后确认设备已释放，再重新挂载并用 `e2fsck` 检查。内核用例使用真实根盘，单独启动以便验证关机前的排空。

```sh
cargo xtask ktest qemu -p starry-kernel --test axtest_kext4 --arch riscv64 \
  --config test-suit/starryos/qemu/standard/build-riscv64gc-unknown-none-elf.toml
```

X-Kernel 的 `fs/filesystems/kext4/tests/` 验证真实镜像和断电边界。`kext4-kvfs/ut-tests/engine/` 验证内核 BIO、页缓存、挂载隔离及失败处置。
