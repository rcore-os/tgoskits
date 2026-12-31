---
sidebar_position: 1
sidebar_label: "概览"
---

# 网络栈概览

从应用看，一次收包要回答三个问题。报文属于哪个网络命名空间，哪个套接字能读它，何时可以把数据从队列移走？

## 1. 网络栈分层

[总体架构](./architecture.md)区分可独立运行的协议核和负责设备、时钟、任务的运行时。[对外接口](./api.md)说明调用者何时交出请求。

### 1.1 沿报文查找

先核对[配置](./configuration.md)和[控制面](./control.md)，再从[设备](./devices.md)经[队列轮询](./queue-napi-runtime.md)进入[协议处理流程](./flows.md)。客户机访问物理网卡另走[二层上联](./uplink.md)。

### 1.2 沿请求查找

从[系统集成](./integration.md)进入 [Socket 系统](./sockets.md)。检查并发问题时，把[内存与队列](./memory.md)、[锁顺序](./locks.md)和[事件通知](./events.md)放在同一次调用中看。[测试与限制](./testing.md)区分协议核验证与系统调用验证。
