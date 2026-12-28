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

`resolve_async`、`metadata_async`、`read_dir_async`、`create_dir_async`、`link_async`、`rename_async` 和删除操作处理路径与名称。`read_at_async` 和 `write_at_async` 使用显式偏移，顺序读写在完成后更新文件位置。`append_async` 在事务内确定旧文件末尾并返回写入长度和新位置。`set_len_async` 和 `sync_async` 分别处理截断和持久化。

`Inode` 使用 `NON_CACHEABLE`，让同步和异步文件读写观察同一块数据。常规文件单次最多传递 128 KiB，调用者须处理短读和短写。旧的缓存文件和已打开设备继续遵守各自提供者的兼容契约。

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

`Versions` 将块映射到 4096 个版本槽。偶数表示可读，奇数表示有写入者。读前观察版本，授权时按序占用写槽并复核读版本。冲突会释放本次预留，等待版本改变并重取快照。碰撞只增加重试。不同文件可在多个 CPU 上计算和提交读请求。共用 JBD2 日志的写事务仍按序发布，当前实现没有组提交。

`Volume` 把分区起点加一次，每批最多 16 个请求。带异步端点的原生设备走拥有缓冲区的提交路径。设备完成前保留设备权限和缓存范围，等待者取消也不会提前释放。只有同步接口的文件镜像使用专用任务，队列中的命令拥有自己的数据。

### 2.2 目录与最后关闭

目录修改先保留相关目录的发布状态，再释放命名空间锁并等待后端。一次跨目录改名同时覆盖源和目标。对相同目录的访问会等待当前发布结束，同一目录内的不同名称仍会互相等待。完成时按 `NamespaceOutcome` 更新绑定和缓存，释放命名空间锁后再唤醒。取消后驱逐相关缓存，下次访问等待先前的操作结束并重新查找。

`Identity` 让多个硬链接共享 inode 锁、扩展和最后关闭标记。`Engine::displace` 持有被删除或替换者，直到事务成功才能标记回收。最后一个引用释放后，回收任务检查链接计数，再决定是否清除孤儿链及释放数据块。清理已提交事务的任务与等待这些事务的回收任务分开执行。

### 2.3 取消与卸载

`Ticket` 在写入授权前可放弃私有快照，授权后移交后台任务，保留块预留和请求资格。发布结果不确定时，`aborted` 阻止继续使用卷，重挂载时先恢复日志。挂载阶段的恢复完成前不发布根目录。

`Lifecycle` 给操作分配递增编号。`Sync` 等待先前进入的操作，不等待以后进入的操作，随后提交 flush。当前文件同步使用全卷的这个前缀。卸载关闭入口，等待在途操作和已经登记的回收，再刷新设备并退役文件系统缓存。

## 3. 切换与验证

工作区依赖固定到 Gitee 的完整提交号。实验分支仅跳过工作区发布预检，依赖发布策略留待独立版本可用后处理。该分支没有改变正式发布流程。

### 3.1 功能范围

在 `axfs-backends` 或向下传递该开关的系统入口启用 `kext4`。两个开关同时打开时只有共享后端注册 ext4，失败直接上报。要切回原实现需重新构建并关闭 `kext4`。同一卷不能被两套后端同时写入。

当前只写入支持的带日志 extent 布局。索引目录变更、深层 extent 树修改、部分孤儿恢复格式和根分区扩容尚未覆盖。保留 `rsext4`，直至这些卷格式、恢复和根分区维护用例达到兼容要求。

### 3.2 验收入口

`scripts/axbuild/src/test/std.rs` 为共享后端保留独立配置。宿主镜像用例在非零分区偏移上混合同步与异步操作，删除打开文件后继续读写，再卸载、重新挂载并用 e2fsck 检查。内核用例使用真实根盘，单独启动以便验证关机前的排空。

```sh
cargo xtask ktest qemu -p starry-kernel --test axtest_kext4 --arch riscv64 \
  --config test-suit/starryos/qemu/standard/build-riscv64gc-unknown-none-elf.toml
```

共享库的镜像和断电边界测试由 X-Kernel 的 `fs/filesystems/kext4/tests/operations.rs` 维护。KVFS 的测试另外验证缓存中尚未写回的目录变化，确保查找不会绕开已有事务。
