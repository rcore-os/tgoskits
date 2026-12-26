# StarryOS 挂载命名空间修复设计

本文说明 PR #3166 挂载修复的状态归属、事务边界和验收要求。设计材料用于先审查整体方案，再核对具体实现；本地验证不替代最终提交的 CI 和领域审查。Linux 语义固定对照本地 Linux 7.1 `8cd9520d35a6c38db6567e97dd93b1f11f185dc6`。

## 1. 正常挂载流程

目标是在新 user/mount/PID/network namespace 中运行既有 Nix 用例的正常挂载流程，同时保留旧树、共享实例和已经打开的路径所需约束。`Cred::has_cap()` 继续表达初始 namespace 的全局能力，实际资源的管理能力由 `has_cap_in()` 与对象保存的 owner 决定。

### 1.1 权限归属

`MountAuthority` 只保存 mount namespace 的 owner；`FsMountPolicy` 保存打开 filesystem context 时捕获的 owner 与新实例 owner。proc 从捕获的 `PidNamespace` 取得 owner，sysfs 从捕获的 `NetNamespace` 取得 context owner；sysfs 实例的管理权限仍属于初始 user namespace。

| 状态 | 权威对象 | 更新边界 |
| --- | --- | --- |
| mount namespace 管理权限 | `MountAuthority.owner` | clone/unshare 发布前绑定 |
| 传播归属身份 | `MountOwnerScope` | 同一根的 namespace wrapper 共享；不同 owner 复制采用 slave 和继承锁 |
| 挂载边界与选项限制 | `Mountpoint`、`MountLocks` | 同一 `TopologyUpdate` 中检查与提交 |
| filesystem context 权限 | `StarryMountConfig`、`FsMountPolicy` | 工厂创建时捕获，后续调用不重解释 |
| 共享 filesystem 权限与只读状态 | `FilesystemMountState`、`FsAuthority` | 所有 bind/clone 别名共用 |
| proc 与 sysfs 视图 | `PidNamespace`、`NetNamespaceView` | 路径和目录持有捕获对象，不随读取者切换 |

这些对象分别表示 namespace、挂载边和共享实例，VFS 不依赖 Starry 的凭据类型。原来保存在 namespace 外部的继承挂载指针名单被挂载对象自身的边界锁和属性锁取代。

### 1.2 继承与传播

`MountNamespaceCloneMode` 区分同 owner 复制和跨 owner 的 slave 复制。跨 owner 时，源 shared 关系转成单向 master 关系，继承现有选项限制；普通 bind/open-tree 复制清除新顶层的 attachment 锁，保留属性锁和递归子挂载边界。`MS_PRIVATE` 可以断开传播关系，不会清除属性锁。

一个挂载可以同时是 shared 和 slave。`render_mountinfo()` 分别输出 `shared:` 和 `master:`。`PropagationSnapshot` 收集下游挂载，跳过仍处于匿名状态的树。对于同一文件系统中的子目录绑定，挂载和卸载都按接收方的根目录计算相对路径。例如把 `/run/user` 绑定到另一个目录后，接收方看到的是 `120`，而非 `user/120`。位于 `/run/user` 之外的挂载不会传播到这个绑定目录。所有目标经过核对后才统一发布。

`open_tree(OPEN_TREE_CLONE | AT_EMPTY_PATH)` 从同一次 `FileLike` 快照同时取得路径和 `DetachedMount`。`clone_detached_mount_in()` 在同一拓扑事务内允许当前 namespace 的成员，或该句柄仍然新鲜且 `Location` 自身正是匿名挂载根；随后继续检查 unbindable 与 locked child。普通游离根、匿名树中的非根 entry、旧 namespace 的已附加句柄及曾附加后 lazy detach 的句柄均不能借此取得匿名权限。本轮仅支持原始 fresh 句柄的精确根，不扩展匿名树内任意相对路径或普通重开描述符的来源语义。

### 1.3 方案取舍

方案按实际可观察行为比较。现有 `has_cap_in()`、VFS 拓扑事务和路径对象可以复用；缺失的是正确状态归属与操作边界，而不是另一套能力登记表。

| 方案 | 行为与维护成本 | 结论 |
| --- | --- | --- |
| 保留统一初始权限门禁 | 改动小，正常新 namespace 的 tmpfs、loopback 和挂载流程继续被拒绝 | 不能满足既有回归 |
| 统一按调用者本地能力检查 | 调用能向前推进，但共享 filesystem、旧 FD 和捕获视图没有明确 owner | 缺少资源作用域 |
| 在 namespace 外部保存继承指针列表 | 可保守限制，无法准确表达属性、传播、复制根和卸载边界 | 只适合旧的受限阶段 |
| 对象保存 owner 和限制，现有 VFS 事务维护状态 | 需要迁移调用者与生命周期，状态来源集中，能按真实对象验证 | 当前选择 |

采用对象本体状态后，独立后备路径和锁外资源释放仍是必要条件；单纯更换权限 helper 不构成完整修复。

## 2. 路径与资源释放

路径持有当前挂载和目录项。普通绑定挂载的路径不会延长父挂载的寿命。对于继承时锁住的挂载边，子路径还需保留上层挂载，确保整组挂载脱离命名空间后，访问者仍能看到原来的覆盖关系。

### 2.1 锁定子树的寿命

`MountAnchor` 固定挂载槽位，以弱引用指向父挂载。`Location` 和 `MountUseGuard` 各自强引用当前挂载，并通过 `Mountpoint::locked_root()` 沿连续带有 `MountLocks::ATTACHMENT` 的边向上查找。只有经过锁定边时，`_locked_root` 才额外持有这段子树的顶层挂载。图中从顶层向下的强引用来自 `children`。

```mermaid
flowchart LR
  Path[Location / MountUseGuard] --> Mount[当前挂载]
  Path -->|仅沿连续锁定边| Root[锁定子树的顶层挂载]
  Root -->|children| Mount
  Mount -. MountAnchor.parent 弱引用 .-> Root
  Root -. 普通挂载边的弱引用 .-> Parent[外层挂载]
  Parent -->|children| Root
```

`MNT_DETACH` 可以整体卸下未锁的根。父子同时退出时，锁定的内部边仍连接。未附加的匿名句柄关闭时，`DetachedMount::drop()` 同样保留锁定边，并拆开普通边、清理传播关系。命名空间最后一个拥有者退出只会释放它对根挂载的引用。最后一个路径或使用者释放后，锁定子树也可以回收。`TopologyUpdate` 在解锁后通知观察者并释放临时保留的挂载、命名空间和旧锚点。

### 2.2 后备路径

overlay 使用 `Location::clone_private_backing()` 固定 lower 的独立挂载视图。upper 与 work 通过 `clone_private_backing_with()` 共用一个私有挂载，层内重命名仍在同一挂载上完成。后备视图通过 `MountAccess` 与来源挂载共享选项和目录写入计数，因此后续只读切换对已打开的后备文件也生效。普通绑定和命名空间副本各自持有独立的挂载选项。

loop 直接复用文件数据接口。`LoopDevice::bind()` 在状态锁外通过 `FileDataHandle::from_prepared_backing()` 或 overlay 的 `prepare_file_data()` 捕获实际后备对象，再发布 `FileDataBinding`。挂载映像时，`FileImageDevice` 分开保存显示名称和数据句柄。后续读写及同步使用同一后备对象，原文件描述符关闭后仍保留需要的设备打开引用。只读和撤销状态通过绑定传给已有数据句柄。

## 3. 实例与视图事务

挂载选项与共享实例状态具有不同作用域。`mount_setattr` 和 bind-remount 只改挂载选项；共享实例重配置按 filesystem owner 授权，并通过每实例 mutex 串行处理。

### 3.1 重配置

`MountNamespace::reconfigure_mount()` 先取得实例互斥锁，再在拓扑锁内核对归属和属性锁。执行后端操作前，它检查共享的 `FilesystemWritePolicy.namespace_writers`。任一别名有目录写入预留时直接返回 `ResourceBusy`。反过来，重配置设置 `reconfiguring` 后，新的 `reserve_namespace_write()` 也会返回 `ResourceBusy`。目录写入持有 `NamespaceWriteGuard` 直到后端操作和目录项发布完成。

后端操作在拓扑锁和写策略自旋锁外执行。期间允许合法卸载。操作成功后，VFS 在原先保留的挂载上提交选项和实例只读状态，无需重新检查命名空间归属。失败时预留随 `Reconfiguration` 释放。`fsconfig` 的 `FSCONFIG_CMD_RECONFIGURE` 通过 `Filesystem::reconfigure_readonly()` 取得同一实例互斥锁，设置共享只读限制时同样检查活动写入。

### 3.2 可见范围

`FilesystemMountPolicy` 保存 filesystem 固有限制和稳定类型身份。新 proc/sysfs 挂载在非初始 owner 的 namespace 内需要已有完整同类型根，并继承不能放宽的只读和 atime 限制；覆盖非永久空目录的锁定子挂载使候选不完整。`DirNode` 在创建时捕获 `is_permanently_empty()` 的结构性保证，检查不依赖目录当前恰好为空。

sysfs 按捕获的 net namespace 通过弱缓存复用实例，第一次创建才设置初始 readonly，取得已有实例不改变其共享状态。网络目录和属性均读取同一个捕获视图；这不代表已经实现独立网络数据面。

## 4. 验证与剩余边界

系统用例位于 `test-suit/starryos/qemu/standard/system/`。下文列出当前源码入口。历史运行结果按当时的提交和用例名保存在[兼容性验证记录](starry-mount-namespace-validation.md)中。

### 4.1 回归证明

`fs/test-remount-flags` 集中检查重新挂载、传播、绑定继承和 tmpfs 归属。其中 `src/propagation.c` 检查传播方向，`src/bind_inheritance.c` 检查继承限制，`src/tmpfs_ownership.c` 检查实例管理权限。sysfs 视图和 Nix 流程分别由 `fs/test-sysfs-mount` 和 `compat/test-nixpkgs-first-divergence` 检查。原 `fs/mount-setattr` 已在 syscall 测试迁移中退出；挂载属性及跨命名空间描述符场景的覆盖损失见迁移账本。

主机测试 `file_bind_anchor_does_not_keep_its_containing_mount_alive` 与 `namespace_copy_enforces_attributes_and_preserves_detached_locked_subtree` 分别检查普通父挂载释放和锁定子树存续。`readonly_publication_respects_active_namespace_writes` 检查只读发布与目录写入的互斥范围。`reconfiguration_commits_to_retained_mount_after_detach` 还覆盖两个别名间的双向互斥和回调期间卸载后的提交。

### 4.2 性能与回滚

普通挂载的 `locked_root()` 在第一条未锁定边停止，锁定子树的查找成本取决于连续锁定边的数量。传播计划按挂载图遍历并用挂载 ID 去重。遍历和临时引用的性能影响尚未专项测量。写入与重配置依靠状态检查和预留互斥，无需固定等待。

本轮改动不迁移持久磁盘格式。公共 VFS 接口及其所有工作区调用者一并迁移；回滚也须一起还原，不能单独回退某个返回值或恢复原始 attach 旁路。高风险设计仍需领域审查认可，本地通过不能替代最终提交的远端 CI。

### 4.3 剩余边界

完整递归与 idmapped mount、独立网络数据面以及未覆盖的执行入口仍有独立验收缺口。接口 ioctl 仍有按当前 net namespace 视图分派的路径，并未给全部 socket 类型固定 `sock_net`。这些限制不通过返回成功或调整测试匹配掩盖。

此前龙芯专项与两个 OrangePi 任务出现过未定位问题，上传停滞也没有经过针对性修复。当前分支的桌面启动、Firefox 视频与音频需单独验证。历史桌面录像只对应录制时的版本。
