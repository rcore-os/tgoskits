---
sidebar_position: 3
sidebar_label: "控制面"
---

# 控制面

同名接口可以出现在不同网络命名空间。查询和修改前先选定 `NetworkNamespace`，避免把另一个空间的接口编号交给当前路由表。

## 1. 接口与路由

`InterfaceId` 兼作 Linux ifindex。接口名可以更改，`DeviceBinding` 用稳定编号标识绑定设备。

### 1.1 地址变更

`set_interface_ipv4` 和 `remove_interface_ipv4` 持有服务锁更新地址，失败时向调用者返回错误，成功后释放锁并调用 `request_poll`。可用 `ipv4_config` 回读指定接口。

### 1.2 出站选择

`add_route`、`del_route` 修改路由。发送时 `select_route_for_source` 同时考虑目的地址和源地址，选出的设备和下一跳交给路由器。诊断时可分别检查 `default_routes` 与 `arp_entries`。
