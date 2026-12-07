---
sidebar_position: 5
sidebar_label: "挂载与命名空间"
---

# 挂载与命名空间

挂载拓扑由 `axfs-ng-vfs::Mountpoint` 维护，`axfs-ng-vfs::MountNamespace` 持有 namespace root、扩展状态和变更观察者，并提供 clone/walk。挂载树不是文件系统目录树的复制品：每个 mount node 记录自身根 `DirEntry`、父挂载中的弱 attachment 引用和直接 child mounts，长期路径通过 `MountTreeLease` 保留祖先。

## 1. 挂载拓扑

挂载拓扑由 `Mountpoint` 节点和 `Location` 查找规则共同实现。节点保存 namespace-local parent/children 与传播关系，查找规则则负责在目录 entry 和覆盖它的 child mount 之间切换。

### 1.1 挂载状态

`Mountpoint` 的状态与接口区分文件系统设备身份、挂载实例身份、父子拓扑和传播边。该拆分允许同一个文件系统或 bind source 在一个 namespace 中出现多次。

| 状态/接口 | 语义 |
| --- | --- |
| `root` | 这个挂载实例暴露的根 entry；bind mount 可以不是文件系统根 |
| `attachment` | `MountAttachment` 保存父位置 `WeakLocation`、弱租约缓存和匿名树根标记；树根没有父位置 |
| `children` | 以 attachment entry key 索引的直接子挂载 |
| `device` / `device()` | 从 `FilesystemMountState` 取得并保存在节点上的设备身份；bind clone 保留 |
| `mount_id` | 每个挂载实例唯一，namespace clone 和传播副本重新分配 |
| `source` / `source()` | 节点保存的挂载来源名称，供 `/proc/*/mountinfo` 等接口展示 |
| `mount_options` | 一次原子发布的 `MountOptions`，包含 mount-local 限制和 atime 策略 |
| `mount_locks` | `MountLocks` 区分 attachment 边界锁与只读、设备、执行等属性锁 |
| `owner_scope` | 树根一次绑定的 `MountOwnerScope`，供传播时比较 owner 身份 |
| `propagation` / `peer_group_id` | private/shared/unbindable 标记和 shared group 身份 |
| `peers` / `slaves` / `masters` | weak propagation graph；master 独立于 shared 状态 |
| `filesystem_state` | bind 和 clone 共享的文件系统实例状态，包括设备身份与实例只读状态 |
| `_cache_lease` / `_filesystem_lease` | 挂载对象持有的缓存与后端租约，保持到该对象最终释放 |

`device` 和 `mount_id` 不同：多个 bind mount 可共享设备号，但每个挂载实例必须有独立 mount ID。`walk_tree()` 返回 `(mount_id, parent_id, mountpoint)`，root 的 parent ID 等于自身，符合 mountinfo 的根表示。

`Location` 和 `MountUseGuard` 持有 `MountTreeLease`，租约强引用当前 mount 与父租约；mount 仅弱缓存租约，父链接也使用 `WeakLocation`，从而避免 parent/children 强引用环。`set_location_locked()` 在拓扑事务内同时更新父链接和活跃租约，旧路径与租约由 `TopologyUpdate` 延后到锁外释放。普通 `Arc<Mountpoint>` 保留对象和子树，`Location` 才保留祖先路径。

`MountLocks::ATTACHMENT` 限制拆开挂载边界，属性锁则禁止清除已经冻结的限制或改变被冻结的 atime；二者不等于禁止所有挂载操作。`update_mount_options_locked()` 在同一拓扑锁内检查后一次发布选项，保持原值或增加未锁限制可以成功。

### 1.2 路径查找

父 `Mountpoint::children` 使用被覆盖 entry 的 `ReferenceKey` 索引 child，`Location` 则在向下 lookup 和向上 parent traversal 时解释这个索引。两种方向必须使用同一 attachment 事实，才能正确跨越 mount root。

`Location::lookup_no_follow()` 先在当前目录查出 entry，再进入覆盖它的 child root，并继续解析已有覆盖链，直到最上层 effective mount。具体变更入口分别执行目标 slot 和节点类型的准入检查。

向上遍历的方向相反：在 child root 上调用 parent 时，通过 `Mountpoint::location()` 升级弱父链接，回到父 mount 中 attachment 的父目录。路径租约保证父树在句柄存活期间仍可访问，这样 `/mnt/file` 的 parent 关系不会落到被挂载文件系统内部根 entry 的伪 parent。

## 2. 拓扑变更

普通 mount、bind、move 和 pivot 都会改变 parent/children 关系，但它们对 root entry、device identity 和 subtree 的处理不同。所有变更由 topology mutation guard 串行，并在发布后增加 topology version。

### 2.1 普通挂载

`Location::mount_with_source()` 创建新 `Mountpoint`，把 child 插入当前 mount 的 `children`，再在父为 shared 时传播新 child。具体文件系统 callback 和可能阻塞的初始化不应在全局 topology guard 内执行。

### 2.2 绑定挂载

bind mount 共享 source `DirEntry`、device、source 和 `FilesystemMountState`，复制 mount options 与属性锁，但创建新的 mount ID。复制根清除 attachment 锁，recursive bind 的子挂载保留原有边界锁。非递归复制不能遗漏 source location 下的 locked child；递归复制通常跳过 unbindable 子树，但同时被锁的 unbindable child 返回权限错误，不能被静默省略。clone 完成后再重建传播关系。

```mermaid
flowchart LR
    A["source Location\nmp=A entry=/srv/data"]
    B["bind Mountpoint B\nroot=same DirEntry\nnew mount_id"]
    T["target /mnt"]
    Cache["shared node user_data\npage cache"]
    A --> Cache
    B --> Cache
    B --> T
```

该关系使 source 和 target 共享节点 user data 与页缓存，同时保持独立的 absolute path、父挂载和 mount identity。recursive clone 完成后才重建传播边，避免中间节点引用未完成的副本。

### 2.3 移动挂载

`move_to()` 在 topology guard 内验证 source 不是 root、attachment 未锁、旧父不是 shared、target 是空 mount slot 且目录、target 不位于 source subtree，然后从旧父 children 移除并接到新父。namespace 消费者使用 `move_mount_in()`，在同一事务内核对 source 和 target 的实际归属。

匿名树通过 `DetachedMount::attach()` 或 `attach_in()` 发布，namespace root 不能充当匿名句柄。句柄的 `attached` 标志检查、父链接发布和标志置位在同一拓扑事务内完成；句柄一旦附加，之后即使 lazy detach 也不能再次作为 fresh anonymous root 使用。`MountAttachment::anonymous_root` 另行记录树当前是否匿名，发布时同步转出匿名状态，供传播筛选使用。

### 2.4 根切换

`pivot_mount(old_root, new_root, put_old)` 要求 `put_old` 位于 `new_root` 内部或就是其根目录、是目录且没有 mount，且 new root 的 attachment 未锁。namespace 消费者通过 `pivot_mount_in()` 在同一事务内核对相关节点归属，并检查 shared 父关系。事务先把 new root 从 old tree 脱开，再把 old root 接到 `put_old`；旧根的 attachment 锁若存在，会移交新根并从旧根清除，属性锁仍留在各自节点。`FsContext::pivot_root()` 更新当前上下文，再由 `propagate_pivot_root()` 更新其他受影响上下文的 root/cwd。

## 3. 命名空间传播

mount namespace clone 与 propagation 都会复制挂载节点，但二者目的不同：namespace clone 建立独立的本地 topology，propagation 则把一个 topology event 传给 peer 或 slave。底层 filesystem 与 entry 可以共享，mount relation 必须按目标树重建。

### 3.1 传播类型

`PropagationType` 保存 private/shared/unbindable 标记，master 关系独立保存；`is_slave()` 根据有效 master 判断接收关系，因此同一节点可以同时 shared 和 slave。`MountPropagation` 表达转换请求。peer 是对称关系，master/slave 是有向关系，常驻边均使用 `Weak<Mountpoint>` 防止关系图形成强引用环。

| 类型 | 新 child 是否向外传播 | 是否接收上游传播 | bind 限制 |
| --- | --- | --- | --- |
| private | 否 | 否 | 可 bind |
| shared | 向 peer 和下游 slave | 从 peer 接收 | 可 bind |
| slave | 不向 master 反向传播 | 从 master/上游链接收 | 可 bind |
| shared + slave | 向本地 peer 和下游 slave，不向 master 反向传播 | 从上游和 peer 接收 | 可 bind |
| unbindable | 否 | 否 | 源不能 bind；递归子树跳过受第 2.2 节锁规则约束 |

修改关系时清理 dead 和 duplicate edge，身份比较使用弱引用身份，必须升级的对象由 `TopologyUpdate::upgrade_mount()` 保留到锁外。`MS_SHARED` 保留已有 master；退出 shared group 时，下游按剩余 peer 或原 master 重新链接。`MS_PRIVATE` 退出当前 peer/master 关系；`MS_SLAVE` 保留选定上游，没有上游时不制造空的 slave 状态。

新 child 的传播遍历完整下游图，而不只处理直接 peer：`shared A -> shared+slave B -> slave C` 必须让 C 收到事件。遍历用 `mount_id` visited set 阻止 shared peer clique 回环，排除匿名树和本次正在附加的 source subtree。同一 filesystem 还要按 entry/reference 的祖先范围筛选接收 root，file-root 相等也可作为目标，不能一律当成目录 lookup。所有目标通过检查后才发布完整子树副本，副本使用目标专属 mount ID，并按接收 peer group 重建 shared/master 关系。

### 3.2 命名空间克隆

`MountNamespace::clone_namespace()` 和 `clone_with_locations_in()` 复用 `clone_tree_locked()` 建立独立 topology。clone 共享文件系统实例和 entry，但重新创建 mount 节点、parent/children 状态和 mount ID。`MountNamespaceCloneMode::Preserve` 保留传播关系及既有属性锁；`SlaveAndLock` 让 shared 源副本接收原源挂载的传播，非 shared 而已有 master 的源则继续使用原 master，不把 master 错映射到新树。

```mermaid
flowchart TD
    A["选择 owner 与 clone mode"] --> B["TopologyUpdate: clone_tree_locked"]
    B --> C["复制节点与 parent/children，重建传播关系"]
    C --> D{"SlaveAndLock?"}
    D -->|是| E["冻结继承属性与非根 attachment"]
    D -->|否| F["保留现有锁"]
    E --> G["重绑定路径，发布新 namespace"]
    F --> G
```

复制根清除 attachment 锁，子挂载保留原边界锁；跨 owner 复制再锁住非根挂载，冻结已置位的只读等限制与当前 atime 策略。同 owner 的再次复制保留现有属性锁，不重新冻结本地新增挂载。独立 parent/children 保证本地 move/unmount 不直接改动其他树；保留的传播关系仍可按规则同步事件。

Starry 的 `MountAuthority.owner` 保存实际 user namespace，`may_mount()` 在该 owner 中检查能力。`unshare_mount_namespace()` 根据 owner 是否改变，选择 `FsContext::unshare_mount_namespace_in()` 的复制策略。VFS 的 `MountOwnerScope` 只比较不可变 owner 身份，不负责能力判定；同根 namespace wrapper 共享一次绑定的身份，后续跨 owner 传播的新副本也会冻结继承限制。

## 4. 卸载语义

卸载同时涉及文件系统 flush、传播目标、busy admission 和 topology commit。实现把 flush 等可能阻塞的回调与持有拓扑互斥锁的提交阶段分开，避免在全局 guard 内等待块设备或文件系统锁。

### 4.1 卸载事务

正常 unmount 采用 plan/flush/commit 三阶段。`UnmountPlan` 保存目标集合和 topology version，flush 完成后必须重新验证父槽位、child mount 和传播目标没有发生不兼容变化。filesystem flush 可能等待块 IRQ 或取得 sleep mutex，因此不在 topology guard 下执行。

```mermaid
sequenceDiagram
    participant Caller
    participant Plan as UnmountPlan
    participant FS as Filesystem callbacks
    participant Topo as Topology guard

    Caller->>Plan: plan_unmount(kind)
    Plan->>Topo: 收集传播目标 + topology_version
    Topo-->>Plan: release
    Caller->>FS: sync cached pages / flush targets
    FS-->>Caller: complete
    Caller->>Topo: commit(plan)
    Topo->>Plan: revalidate version, parent slot, children
    Plan->>Topo: detach all targets atomically
```

`UnmountKind::Normal` 拒绝任何目标带 child mount；`Detach` 收集完整传播 subtree，选定根的 attachment 必须未锁。lazy detach 按 child-first 顺序处理，但父子都在退休集合中的 locked 内部边保持连接，其余边才拆开。旧路径租约因此仍能看到被锁子挂载的覆盖，而不是露出底层目录。正常卸载在 flush 期间遇到无关 topology 变化时会在 guard 内重新计划，但只有新旧 target set 完全一致才提交；若新增了未 flush 的传播 target，则返回 `ResourceBusy`，不会部分 detach。

提交同时清理退休节点的 propagation edges。`TopologyUpdate` 保留升级的关系对象、旧路径、租约和 namespace wrapper，先释放拓扑锁，再通知观察者并析构旧 owner；错误早退也遵守同一规则。挂载租约保持到对应对象最终释放，底层共享资源仍由各自 owner 管理，detach 不会立即夺走仍被路径句柄使用的资源。

`retire_tree_locked()` 还处理最终 owner 关闭：最后一个 namespace wrapper 退出时按 `NamespaceLazy` 保留 locked 内部边；未附加的 `DetachedMount` 关闭时按 `AnonymousConnected` 保留全部内部边。两者都清除传播关系，派生 `Location` 的最后一个租约释放后，弱父链接使整棵退休树能够回收。

### 4.2 忙碌判定

normal unmount 的 busy 状态来自 child mount 和真实使用者，不能用单一 `Arc::strong_count()` 或 children 数量近似。`MountUseGuard` 在 `active_uses.users` 中计数，`PinnedLocation`、开放文件和文件映射等消费者保留 guard；普通 `Location` 的路径租约只保证生命周期，不替代 busy admission。

mount busy 不只等于“还有 child mount”。StarryOS umount admission 还检查：

- 每个目标是否仍有任务 root/cwd、开放文件或映射持有的 active use；
- 正常 unmount target 是否出现 child；
- 原父槽位与传播 target set 是否仍与计划一致；
- topology 在 flush 和 commit 之间是否变化，以及是否需要重新计划。

`acquire_use()` 和正常卸载提交在同一拓扑锁下检查使用状态，提交成功后用 `normally_unmounted` 拒绝迟到的新使用；lazy detach 允许已有使用继续存活。拓扑变更通过 `VfsDomain::topology_changed()` 推进域内版本，多目标传播保持 all-or-nothing，relation 双向边对称更新，flush 和最终资源析构保持在拓扑锁之外。
