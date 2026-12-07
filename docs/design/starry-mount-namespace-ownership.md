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

shared 与 slave 是可以同时存在的状态。`render_mountinfo()` 必须独立输出 `shared:` 和 `master:`；传播计划只作用于目标 dentry 位于接收挂载根之下的 peer，匿名树在发布前不接收外部传播。所有接收目标先完成检查，再统一发布，错误不留下部分挂载。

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

路径需要在 lazy detach 后继续访问内部仍连接的挂载，但最后一个路径关闭后又必须能释放整棵树。`Location` 与 `MountUseGuard` 持有路径租约，挂载父链接使用弱引用，避免父子强引用互相保活。

### 2.1 树租约

`MountTreeLease` 保留当前挂载与动态父租约；已有路径的租约随 move/pivot 更新父关系。`TopologyUpdate` 延迟释放替换的路径、挂载、租约、升级的 namespace 和传播关系临时引用，确保最终 filesystem 回调发生在拓扑锁外。

```mermaid
flowchart LR
  Path[Location / MountUseGuard] --> Lease[MountTreeLease]
  Lease --> Mount[Mountpoint]
  Lease --> ParentLease[Parent lease]
  Mount --> Child[Child Mountpoint]
  Child -. weak parent .-> Mount
  Mount -. weak canonical lease .-> Lease
```

lazy detach 允许未锁根整体离开活动 namespace，并保留锁定内部边；未附加匿名树关闭采用 connected 清理语义。最后一个 namespace wrapper 退出与最后一个路径退出是不同事件，不能仅靠挂载根的引用计数推断 namespace 仍然有效。

### 2.2 后备路径

overlay 的 lower/upper/work、file-image 与 loop 不能通过后备文件路径重新持有安装它们的父挂载树。`clone_private_backing()` 与 `FileBackend::into_private_backing()` 固定独立后备路径，同时保留 inode、filesystem、缓存和已打开 I/O 对象。overlay 的 upper/work 共用一个 private mount，以保持重命名的同挂载语义。

FileImageDevice 在转换前保存显示路径；LoopBinding 在其状态锁外准备后备对象，再按已有事务发布。此转换仅用于内核后备资源，普通用户文件描述符的路径不变。

## 3. 实例与视图事务

挂载选项与共享实例状态具有不同作用域。`mount_setattr` 和 bind-remount 只改挂载选项；共享实例重配置按 filesystem owner 授权，并通过每实例 mutex 串行处理。

### 3.1 重配置

`reconfigure_mount()` 先取得实例 mutex，在短拓扑临界区检查归属和属性锁，随后在拓扑锁外执行 backend 操作，成功后提交同一保留挂载的选项和实例只读状态。合法 detach 可以发生在 callback 期间，不能再用 namespace membership 重检把成功操作变成失败。`fsconfig` 的 RECONFIGURE 使用同一实例 mutex。

这个无失败提交依赖发布后属性锁不增长：匿名句柄的一次性状态检查、挂载发布和状态迁移必须处于同一拓扑事务；旧的原始 attach 旁路已移除。可能阻塞的设备 I/O 不占用全局挂载锁。

### 3.2 可见范围

`FilesystemMountPolicy` 保存 filesystem 固有限制和稳定类型身份。新 proc/sysfs 挂载在非初始 owner 的 namespace 内需要已有完整同类型根，并继承不能放宽的只读和 atime 限制；覆盖非永久空目录的锁定子挂载使候选不完整。`DirNode` 在创建时捕获 `is_permanently_empty()` 的结构性保证，检查不依赖目录当前恰好为空。

sysfs 按捕获的 net namespace 通过弱缓存复用实例，第一次创建才设置初始 readonly，取得已有实例不改变其共享状态。网络目录和属性均读取同一个捕获视图；这不代表已经实现独立网络数据面。

## 4. 验证与剩余边界

验证使用 `cargo xtask`，并分别记录精确源码、错误实现、正确实现与运行目标。默认测试配置不新增启动项，增强已有传播、bind 和 sysfs 用例；定向 QEMU 调试逐项执行，包含实际 KVM 参数与根盘 discard 证据。

### 4.1 回归证明

系统回归复用 `test-mount-propagation`、`test-mount-bind`、`test-sysfs-mount`、`test-vfs-ownership`、`bugfix-mount-setattr` 与 `test-nixpkgs-first-divergence`。增强的三个 C 用例在旧 e768 实现上失败，在宿主 Linux 6.8 的隔离 user/mount/network/PID namespace 与私有根中通过。宿主运行版本与 Linux 7.1 静态对照版本分开记录。

主机回归从公开挂载和文件映像边界观察结果，分别检查重配置期间 detach 后的提交、后备 I/O 缓存与挂载树释放、失败传播计划的锁外析构，以及 file-root 传播的全部目标校验。错误逻辑临时恢复在独立本地分支，不进入交付分支；单元测试失败会阻止同包集成测试执行，因此文件传播的红证明单独运行。最终提交、命令、退出状态与实际系统用例结果在 [兼容性验证记录](starry-mount-namespace-validation.md) 和 PR 中维护。

### 4.2 性能与回滚

路径租约按需建立并通过弱引用复用；传播计划按实际挂载图遍历并用 mount ID 去重，临时所有者在拓扑解锁后释放。新增分配与遍历的性能影响尚未专项测量。同步依靠实例 mutex、拓扑事务和实际回调完成，不加入固定时间等待。

本轮改动不迁移持久磁盘格式。公共 VFS 接口及其所有工作区调用者一并迁移；回滚也须一起还原，不能单独回退某个返回值或恢复原始 attach 旁路。高风险设计仍需领域审查认可，本地通过不能替代最终提交的远端 CI。

### 4.3 剩余边界

完整递归与 idmapped mount、独立网络数据面以及未覆盖的执行入口仍有独立验收缺口。接口 ioctl 仍有按当前 net namespace 视图分派的路径，并未给全部 socket 类型固定 `sock_net`。这些限制不通过返回成功或调整测试匹配掩盖。

龙芯专项与两个 OrangePi 任务仍有未定位问题；此前出现、随后通过的上传停滞没有经过针对性修复。新内核的桌面启动、Firefox 视频和音频也需要单独复验，历史桌面录像不作为新提交的运行证据。
