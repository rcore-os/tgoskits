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

`Versions` 在 64 个分片中按物理块保存独立的版本。每片最多保留八个元数据块。偶数表示可读，奇数表示有写入者。授权时先预留写集合再复核读版本。冲突会释放预留，登记等待者后再检查冲突条件并重新取数。不同文件可在多个 CPU 上计算和提交读请求。共享 JBD2 日志的独立写事务仍按序发布。

`Volume` 把分区起点加一次，每批最多 16 个请求。带异步端点的原生设备走拥有缓冲区的提交路径。设备完成前保留设备权限和缓存范围，等待者取消也不会提前释放。只有同步接口的文件镜像使用专用任务，队列中的命令拥有自己的数据。

### 2.2 目录与最后关闭

目录修改先保留相关目录的发布状态，再释放命名空间锁并等待后端。一次跨目录改名同时覆盖源和目标。对相同目录的访问会等待当前发布结束，同一目录内的不同名称仍会互相等待。完成时按 `NamespaceOutcome` 更新绑定和缓存，释放命名空间锁后再唤醒。取消后驱逐相关缓存，下次访问等待先前的操作结束并重新查找。

`Identity` 让多个硬链接共享 inode 锁、扩展和最后关闭标记。`Engine::displace` 持有被删除或替换者，直到事务成功才能标记回收。最后一个引用释放后，回收任务检查链接计数，再决定是否清除孤儿链及释放数据块。清理已提交事务的任务与等待这些事务的回收任务分开执行。

### 2.3 取消与卸载

`Ticket` 在写入授权前可放弃私有快照，授权后移交后台任务，保留块预留和请求资格。发布结果不确定时，`aborted` 阻止继续使用卷，重挂载时先恢复日志。挂载阶段的恢复完成前不发布根目录。

`Lifecycle` 给操作分配递增编号。`Sync` 等待先前进入的操作，不等待以后进入的操作，随后提交 flush。当前文件同步使用全卷的这个前缀。卸载关闭入口，等待在途操作和已经登记的回收，再刷新设备并退役文件系统缓存。

## 3. 切换与验证

工作区依赖固定到 Gitee 的完整提交号。实验分支仅跳过工作区发布预检，依赖发布策略留待独立版本可用后处理。该分支没有改变正式发布流程。

实验分支的同步预检通过 `cargo vendor` 导出锁定版本的 `kext4`。板卡和 KVM 任务从同一次运行接收这个 crate 和 Cargo 校验清单，避免多台机器同时下载整个 X-Kernel 历史。源替换仅写入任务工作区的 `.cargo/.config-local.toml`，其他依赖仍从各自的原始来源解析。本地开发直接使用 Git 依赖。

### 3.1 功能范围

在 `axfs-backends` 或向下传递该开关的系统入口启用 `kext4`。两个开关同时打开时只有共享后端注册 ext4，失败直接上报。要切回原实现需重新构建并关闭 `kext4`。同一卷不能被两套后端同时写入。

可写模式要求内置日志和支持的 extent 布局。共享库处理 HTree、深层 extent、两种孤儿记录、扩展属性、内部配额以及挂载前扩容。TGOSKits 通过 `grow` 在独占卷上扩容，完成后重新读取几何。两边的 VFS 暴露能力各受其 API 限制，TGOSKits 当前未接入 KVFS 的配额管理接口。外部日志、外部配额和已挂载卷的在线扩容仍不支持。保留默认的 `rsext4`，直到兼容性验证完成。

### 3.2 验收入口

`scripts/axbuild/src/test/std.rs` 为共享后端保留独立配置。宿主镜像用例在非零分区偏移上混合同步与异步操作，删除打开文件后继续读写，再卸载、重新挂载并用 e2fsck 检查。内核用例使用真实根盘，单独启动以便验证关机前的排空。

```sh
cargo xtask ktest qemu -p starry-kernel --test axtest_kext4 --arch riscv64 \
  --config test-suit/starryos/qemu/standard/build-riscv64gc-unknown-none-elf.toml
```

X-Kernel 的 `fs/filesystems/kext4/tests/` 验证真实镜像和断电边界。`kext4-kvfs/ut-tests/engine/` 验证内核 BIO、页缓存、挂载隔离及失败处置。
