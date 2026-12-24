---
sidebar_position: 5
sidebar_label: "挂载与命名空间"
---

# 挂载与命名空间

`axfs-ng-vfs::MountNamespace` 持有命名空间的根挂载、扩展状态和变更观察者。`Mountpoint` 记录挂载根目录项、父挂载中的槽位和直接子挂载。多个挂载可以使用相同的文件系统和目录项，各自维护独立的拓扑关系。

## 1. 挂载拓扑

挂载拓扑由 `Mountpoint` 节点和 `Location` 查找规则共同实现。节点保存 namespace-local parent/children 与传播关系，查找规则则负责在目录 entry 和覆盖它的 child mount 之间切换。

### 1.1 挂载状态

`Mountpoint` 的状态与接口区分文件系统设备身份、挂载实例身份、父子拓扑和传播边。该拆分允许同一个文件系统或 bind source 在一个 namespace 中出现多次。

| 状态/接口 | 语义 |
| --- | --- |
| `root` | 这个挂载实例暴露的根 entry；bind mount 可以不是文件系统根 |
| `anchor` / `anonymous_root` | `MountAnchor` 固定挂载槽位和被覆盖的目录项，以弱引用指向父挂载。独立标志标识当前匿名根 |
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

`Location` 和 `MountUseGuard` 强引用当前挂载。普通绑定路径不保留父挂载。`Mountpoint::locked_root()` 沿连续带有 `MountLocks::ATTACHMENT` 的边向上查找，遇到未锁定的边就停止。若经过锁定边，`_locked_root` 额外持有这段子树的顶层挂载，由它的 `children` 保持内部连接。

`MountLocks::ATTACHMENT` 限制拆开挂载边界。属性锁禁止清除已冻结的限制或改变被冻结的 atime。`MountNamespace::update_mount_options()` 在拓扑事务内检查归属和限制，再由 `publish_options()` 发布选项。

### 1.2 路径查找

`Mountpoint::children` 通过 `MountAnchor` 固定的 `ReferenceKey` 索引子挂载。覆盖挂载根时使用独立的根槽位，即使绑定源的目录项并非文件系统根。向下查找和向上遍历都依据同一个挂载槽位。

`Location::lookup_no_follow()` 先在当前目录查出 entry，再进入覆盖它的 child root，并继续解析已有覆盖链，直到最上层 effective mount。具体变更入口分别执行目标 slot 和节点类型的准入检查。

向上遍历时，`Mountpoint::location()` 通过当前的 `MountAnchor` 和仍可升级的父引用还原挂载位置。移动挂载会替换锚点，后续遍历使用新槽位。父挂载已经释放时，普通绑定路径仍可访问自身对象，无法再沿原挂载边回到父树。

## 2. 拓扑变更

普通 mount、bind、move 和 pivot 都会改变 parent/children 关系，但它们对 root entry、device identity 和 subtree 的处理不同。所有变更由 topology mutation guard 串行，并在发布后增加 topology version。

### 2.1 普通挂载

`Location::mount_with_source()` 创建新的挂载。传播时，`PropagationSnapshot::resolve()` 在拓扑锁外解析候选目标，发布前再次核对传播图和目标槽位。所有目标就绪后，`publish_sites_locked()` 在同一事务内发布挂载。

目录写入通过 `reserve_namespace_write()` 同时在当前挂载和共享实例上计数。`NamespaceWriteGuard` 覆盖后端操作与目录项发布。在此期间，当前挂载和共享实例都不能新增只读限制，其他别名仍可独立设为只读。

`MountNamespace::reconfigure_mount()` 与同一实例上的目录写入预留互斥。存在活动写入时，重配置在调用后端前返回 `ResourceBusy`。重配置期间，新的目录写入预留也返回 `ResourceBusy`。后端操作不持有拓扑锁，成功后即使目标已经脱离命名空间，保留的挂载和共享实例仍会收到更新。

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

`move_to_scoped()` 核对源挂载不是树根且挂载边未锁定，目标是未被占用的目录且不在源子树内。它捕获新 `MountAnchor`，在同一事务内更新两个父挂载的 `children` 和源挂载的 `anchor`，解锁后释放旧锚点。命名空间调用者通过 `move_mount_in()` 同时核对源和目标的归属。

匿名树通过 `DetachedMount::attach()` 或 `attach_in()` 发布，namespace root 不能充当匿名句柄。句柄的 `attached` 标志检查、父链接发布和标志置位在同一拓扑事务内完成；句柄一旦附加，之后即使 lazy detach 也不能再次作为 fresh anonymous root 使用。`Mountpoint::anonymous_root` 另行记录树当前是否匿名，发布时同步转出匿名状态，供传播筛选使用。

### 2.4 根切换

`pivot_mount_in()` 要求新根与旧根位于同一命名空间，新根的挂载边未锁定。`put_old` 必须是新根挂载上的目录，位于新根内部或等于其根目录，且没有被其他挂载覆盖。`pivot_mount_scoped()` 核对相关 shared 关系后，将新根移到旧根的位置，再把旧根接到 `put_old`。旧根原有的挂载边界锁移交给新根，属性锁仍留在各自节点。`FsContext::pivot_root()` 更新当前上下文，再由 `propagate_pivot_root()` 更新其他受影响上下文的根目录和工作目录。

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

传播会沿完整的下游图遍历。例如，A 将事件传给同时为 shared 和 slave 的 B，B 的下游 C 也会接收。遍历按 `mount_id` 去重，跳过匿名树。`PropagationSnapshot::resolve()` 按相对路径在接收挂载中定位目标。路径为空时直接使用接收挂载的根，因而文件根也能作为目标。接收方类型和槽位通过检查后，`publish_sites_locked()` 统一发布副本，每个副本都有独立的挂载 ID。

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

`UnmountKind::Normal` 拒绝任何目标带 child mount；`Detach` 收集完整传播 subtree，选定根的 attachment 必须未锁。lazy detach 按 child-first 顺序处理，但父子都在退休集合中的 locked 内部边保持连接，其余边才拆开。持有锁定子树顶层的旧路径仍能看到内部挂载的覆盖。正常卸载在 flush 期间遇到无关 topology 变化时会在 guard 内重新计划，但只有新旧 target set 完全一致才提交；若新增了未 flush 的传播 target，则返回 `ResourceBusy`，不会部分 detach。

提交同时清理退出节点的传播关系。`TopologyUpdate` 暂时保留升级的关系对象、旧锚点和命名空间，先释放拓扑锁和命名空间写锁，再通知观察者并释放旧引用。缓存和后端资源随相应挂载对象最终释放。

未附加的 `DetachedMount` 关闭时，`DetachedMount::drop()` 遍历匿名树，拆开普通挂载边并清除传播关系，仅保留带有 `ATTACHMENT` 锁的内部边。已经附加的句柄关闭时跳过此清理。最后一个命名空间引用释放后，仍被路径或使用者持有的挂载可以继续存活。锁定子树在最后一个持有者退出后即可回收。

### 4.2 忙碌判定

normal unmount 的 busy 状态来自 child mount 和真实使用者，不能用单一 `Arc::strong_count()` 或 children 数量近似。`MountUseGuard` 在 `active_uses.users` 中计数，`PinnedLocation`、开放文件和文件映射等消费者保留 guard；普通 `Location` 只保证相关对象的生命周期，不替代 busy admission。

mount busy 不只等于“还有 child mount”。StarryOS umount admission 还检查：

- 每个目标是否仍有任务 root/cwd、开放文件或映射持有的 active use；
- 正常 unmount target 是否出现 child；
- 原父槽位与传播 target set 是否仍与计划一致；
- topology 在 flush 和 commit 之间是否变化，以及是否需要重新计划。

`acquire_use()` 和正常卸载提交在同一拓扑锁下检查使用状态，提交成功后用 `normally_unmounted` 拒绝迟到的新使用；lazy detach 允许已有使用继续存活。拓扑变更通过 `VfsDomain::topology_changed()` 推进域内版本，多目标传播保持 all-or-nothing，relation 双向边对称更新，flush 和最终资源析构保持在拓扑锁之外。
