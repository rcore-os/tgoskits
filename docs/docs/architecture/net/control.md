---
sidebar_position: 3
sidebar_label: "控制面"
---

# 控制面

同名接口可以出现在不同网络命名空间。查询和修改前先选定 `NetworkNamespace`，避免把另一个空间的接口编号交给当前路由表。

## 1. 接口与路由

`InterfaceId` 兼作 Linux ifindex。接口名可以更改，`DeviceBinding` 用稳定编号标识绑定设备。

### 1.1 地址变更

`set_interface_ipv4` 和 `remove_interface_ipv4` 根据接口编号把命令交给所属工作线程。调用者等待自己的回复，工作线程在更新设备和路由后返回结果。失败会传回原始错误，成功后可以用 `ipv4_config` 回读指定接口。

### 1.2 出站选择

`add_route`、`del_route` 修改路由。发送时 `select_route_for_source` 同时考虑目的地址和源地址，选出的设备和下一跳交给路由器。诊断时可分别检查 `default_routes` 与 `arp_entries`。

## 2. 独立运行的主机

`ax_net::route` 和 `ax_net::neighbor` 不依赖内核调度器。裸机和内核运行时可以用相同的路由表与邻居状态机。

### 2.1 路由更新

`RouteTable::with_limit` 预留固定数量的规则。查找依次比较最长前缀、较小的度量和插入顺序。替换地址或自动配置路由前先核对所需槽位，容量不足时旧配置保持可用。

### 2.2 邻居解析

每个逻辑接口持有一份 `neighbor::Cache`。当队首数据缺少目标 MAC，`resolve` 通过回调提交 ARP 或邻居请求。提交失败不消耗探测次数。`ingress` 校验应答并更新可达时限。单个缓存按 IP 区分邻居，同一地址在不同 VLAN 上复用时需要分别创建逻辑接口与缓存。
