# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.14.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.13.6...ax-net-v0.14.0) - 2026-12-26

### Added

- *(starry-kernel)* align filesystem, network and input semantics with Linux ([#3166](https://github.com/rcore-os/tgoskits/pull/3166))
- *(ax-net)* support IPv4 UDP broadcast socket semantics ([#3354](https://github.com/rcore-os/tgoskits/pull/3354))
- *(axloader)* add LoongArch EFI with shared someboot capabilities ([#2620](https://github.com/rcore-os/tgoskits/pull/2620))
- *(axvisor)* generalize physical uplink and reuse QEMU builds ([#2588](https://github.com/rcore-os/tgoskits/pull/2588))
- *(axvisor)* bridge virtual NICs to the host uplink ([#2544](https://github.com/rcore-os/tgoskits/pull/2544))
- *(ax-net)* expose per-queue state and net:* tracepoint events ([#2559](https://github.com/rcore-os/tgoskits/pull/2559))
- *(net)* implement TUN/TAP virtual network devices ([#1566](https://github.com/rcore-os/tgoskits/pull/1566))

### Fixed

- *(ax-net)* report Unix stream hangups to poll and epoll ([#3458](https://github.com/rcore-os/tgoskits/pull/3458))
- *(ax-net)* release wildcard TCP port registration after connect ([#3339](https://github.com/rcore-os/tgoskits/pull/3339))
- *(ax-net)* isolate Unix abstract socket routing by type ([#3323](https://github.com/rcore-os/tgoskits/pull/3323))
- *(ax-net)* preserve TCP receive TTL options across passive opens ([#3098](https://github.com/rcore-os/tgoskits/pull/3098))
- *(ax-net)* trace expected UDP receive truncation ([#3129](https://github.com/rcore-os/tgoskits/pull/3129))
- *(ax-net)* bind the vsock connection request before publishing it ([#2774](https://github.com/rcore-os/tgoskits/pull/2774))
- *(ax-net)* check UDP ephemeral ports outside the allocator lock ([#2752](https://github.com/rcore-os/tgoskits/pull/2752))
- *(ax-net)* drop rejected unix datagrams outside socket locks ([#2745](https://github.com/rcore-os/tgoskits/pull/2745))
- *(ax-net)* drop unread unix control messages outside socket locks ([#2742](https://github.com/rcore-os/tgoskits/pull/2742))
- *(ax-net)* drop unix datagram channels after releasing the connected lock ([#2740](https://github.com/rcore-os/tgoskits/pull/2740))
- *(ax-net)* drop unix stream channels after releasing the channel lock ([#2738](https://github.com/rcore-os/tgoskits/pull/2738))
- *(benchmarks)* stabilize Starry board performance checks ([#2645](https://github.com/rcore-os/tgoskits/pull/2645))
- *(virtio-net)* stabilize AArch64 QEMU guest connections ([#2612](https://github.com/rcore-os/tgoskits/pull/2612))
- *(ax-net)* preserve TCP state across half shutdown ([#2602](https://github.com/rcore-os/tgoskits/pull/2602))

### Other

- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- Enhance documentation and improve error handling across modules ([#3437](https://github.com/rcore-os/tgoskits/pull/3437))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(vfs)* unify path lookup and preserve open file identity across renames ([#3287](https://github.com/rcore-os/tgoskits/pull/3287))
- *(starryos)* migrate syscall probes to LTP ([#3312](https://github.com/rcore-os/tgoskits/pull/3312))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))

## [0.13.6](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.13.5...ax-net-v0.13.6) - 2026-09-22

### Other

- updated the following local packages: ax-hal

## [0.13.5](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.13.4...ax-net-v0.13.5) - 2026-09-21

### Other

- updated the following local packages: ax-hal

## [0.13.4](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.13.3...ax-net-v0.13.4) - 2026-09-18

### Fixed

- *(ax-net)* allow sleeping in Unix pathname socket operations ([#2443](https://github.com/rcore-os/tgoskits/pull/2443))
- *(starry)* align syscall and Unix socket semantics with Linux ([#2270](https://github.com/rcore-os/tgoskits/pull/2270))

## [0.13.3](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.13.2...ax-net-v0.13.3) - 2026-09-13

### Fixed

- *(ax-net)* wake only the peer on unix stream I/O. ([#2194](https://github.com/rcore-os/tgoskits/pull/2194))

## [0.13.2](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.13.1...ax-net-v0.13.2) - 2026-09-11

### Other

- *(ax-task)* unify thread lifecycle and PREEMPT_RT lock semantics ([#2357](https://github.com/rcore-os/tgoskits/pull/2357))

## [0.13.1](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.13.0...ax-net-v0.13.1) - 2026-09-09

### Fixed

- *(ax-net)* skip absent devices after owner startup ([#2288](https://github.com/rcore-os/tgoskits/pull/2288))

## [0.13.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.10...ax-net-v0.13.0) - 2026-09-09

### Added

- *(aic8800)* integrate AKA WPA2 Wi-Fi and iperf validation ([#2222](https://github.com/rcore-os/tgoskits/pull/2222))

### Fixed

- *(net)* preserve ARP replies and stabilize board WiFi tests ([#2309](https://github.com/rcore-os/tgoskits/pull/2309))
- *(net)* prevent Wi-Fi transmit and receive starvation ([#2299](https://github.com/rcore-os/tgoskits/pull/2299))
- *(ax-net)* release queue backpressure before recycling RX frames ([#2294](https://github.com/rcore-os/tgoskits/pull/2294))
- *(ax-net)* publish seqpacket EOF before waking readers ([#2269](https://github.com/rcore-os/tgoskits/pull/2269))

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(ax-task)* [**breaking**] organize scheduler namespaces and unify runtime APIs ([#2313](https://github.com/rcore-os/tgoskits/pull/2313))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(net)* optimize RTL8125 data path and polling ([#2227](https://github.com/rcore-os/tgoskits/pull/2227))
- *(repo)* narrow SDIO rearm and TX queue policies ([#2250](https://github.com/rcore-os/tgoskits/pull/2250))

## [0.12.10](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.9...ax-net-v0.12.10) - 2026-08-27

### Other

- *(sdmmc)* unify SDIO protocol and AIC8800 driver ([#2201](https://github.com/rcore-os/tgoskits/pull/2201))
- *(runtime)* make IRQ and multitasking mandatory ([#2188](https://github.com/rcore-os/tgoskits/pull/2188))
- *(ax-net)* add queue-level NAPI runtime ([#2178](https://github.com/rcore-os/tgoskits/pull/2178))

## [0.12.9](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.8...ax-net-v0.12.9) - 2026-08-25

### Fixed

- *(ax-net)* validate packets before TCP snooping ([#2036](https://github.com/rcore-os/tgoskits/pull/2036))

## [0.12.8](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.7...ax-net-v0.12.8) - 2026-08-20

### Added

- *(starry)* add reproducible iperf3 board benchmark ([#1948](https://github.com/rcore-os/tgoskits/pull/1948))

### Fixed

- *(starry-kernel)* unify PID namespace identity ownership ([#2023](https://github.com/rcore-os/tgoskits/pull/2023))
- *(ax-net)* avoid sleeping mutex under datagram spin lock ([#1963](https://github.com/rcore-os/tgoskits/pull/1963))
- *(starry-kernel)* support IPv4 ping syscall paths ([#1896](https://github.com/rcore-os/tgoskits/pull/1896))

### Other

- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))

## [0.12.7](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.6...ax-net-v0.12.7) - 2026-08-09

### Fixed

- *(ax-net)* complete Unix socket introspection and credentials ([#1905](https://github.com/rcore-os/tgoskits/pull/1905))

## [0.12.6](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.5...ax-net-v0.12.6) - 2026-08-03

### Added

- *(kernel)* browser-prerequisite syscall support and tests, aligned to Linux ([#1569](https://github.com/rcore-os/tgoskits/pull/1569))
- *(starry-nix)* activate nixpkgs on StarryOS (with sandboxed nix) ([#1520](https://github.com/rcore-os/tgoskits/pull/1520))

### Other

- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

## [0.12.5](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.4...ax-net-v0.12.5) - 2026-07-23

### Added

- *(starry)* /proc/net/dev stats implement ([#1645](https://github.com/rcore-os/tgoskits/pull/1645))
- *(starry,ax-net)* return L2 frame length from Device send/recv for net_stats byte counters ([#1571](https://github.com/rcore-os/tgoskits/pull/1571))

### Fixed

- *(starry)* correct /proc/pid/comm padding and non-blocking partial TCP send ([#1558](https://github.com/rcore-os/tgoskits/pull/1558))
- *(ax-net)* publish socket write shutdown to peers ([#1639](https://github.com/rcore-os/tgoskits/pull/1639))

### Other

- support IP_MTU_DISCOVER and flush UDP egress before close ([#1568](https://github.com/rcore-os/tgoskits/pull/1568))
- *(ci)* update Rust nightly to 2026-07-15 ([#1626](https://github.com/rcore-os/tgoskits/pull/1626))

## [0.12.4](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.3...ax-net-v0.12.4) - 2026-07-10

### Other

- updated the following local packages: ax-hal, ax-hal, ax-task, ax-task, ax-sync

## [0.12.3](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.2...ax-net-v0.12.3) - 2026-07-08

### Other

- updated the following local packages: ax-hal, ax-hal, ax-task, ax-task, ax-sync

## [0.12.2](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.1...ax-net-v0.12.2) - 2026-07-08

### Other

- updated the following local packages: ax-hal, ax-hal, ax-task, ax-task, ax-sync

## [0.12.1](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.12.0...ax-net-v0.12.1) - 2026-07-08

### Other

- updated the following local packages: ax-kspin, ax-kspin, ax-task, ax-task, rd-net, axpoll, ax-hal, ax-hal, ax-sync

## [0.12.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.11.0...ax-net-v0.12.0) - 2026-07-07

### Added

- *(starry)* back /proc/diskstats, /proc/net/dev and /proc/mounts with real data ([#1504](https://github.com/rcore-os/tgoskits/pull/1504))
- *(starry)* support rtnetlink IPv4 configuration ([#1497](https://github.com/rcore-os/tgoskits/pull/1497))

### Fixed

- *(ax-net)* continue blocking TCP sends until complete ([#1533](https://github.com/rcore-os/tgoskits/pull/1533))
- *(starry)* harden path, random, and icmp behavior ([#1517](https://github.com/rcore-os/tgoskits/pull/1517))

### Other

- *(starry)* add gateway and higress reverse-proxy carpets ([#1502](https://github.com/rcore-os/tgoskits/pull/1502))

## [0.11.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.10.0...ax-net-v0.11.0) - 2026-07-02

### Added

- *(kspin)* add lockdep-aware spin rwlock ([#1397](https://github.com/rcore-os/tgoskits/pull/1397))

### Fixed

- *(ax-net)* preserve network poll wakeups ([#1432](https://github.com/rcore-os/tgoskits/pull/1432))
- *(irq)* separate IRQ domains from trap vectors ([#1346](https://github.com/rcore-os/tgoskits/pull/1346))

### Other

- *(irq-framework)* require boxed IRQ callbacks ([#1452](https://github.com/rcore-os/tgoskits/pull/1452))
- *(net)* split IRQ handlers from NIC queues ([#1435](https://github.com/rcore-os/tgoskits/pull/1435))
- *(ax-runtime)* resolve device IRQ bindings to IrqId
- Revert "fix(irq): separate IRQ domains from trap vectors ([#1346](https://github.com/rcore-os/tgoskits/pull/1346))" ([#1424](https://github.com/rcore-os/tgoskits/pull/1424))

## [0.10.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.9.0...ax-net-v0.10.0) - 2026-06-27

### Fixed

- *(starry-kernel)* align socket QoS options with Linux ([#1319](https://github.com/rcore-os/tgoskits/pull/1319))

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.8.0...ax-net-v0.9.0) - 2026-06-23

### Other

- *(ax-net)* add locking and concurrency documentation and remove deprecated interfaces ([#1340](https://github.com/rcore-os/tgoskits/pull/1340))

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.7.3...ax-net-v0.8.0) - 2026-06-22

### Added

- *(poll)* add irq-safe deferred notifications ([#1278](https://github.com/rcore-os/tgoskits/pull/1278))
- *(ax-net)* add multi-interface support with per-interface routing, DNS, and SO_BINDTODEVICE ([#1244](https://github.com/rcore-os/tgoskits/pull/1244))
- runtime Wi-Fi AP/STA mode switch for AIC8800 on SG2002 (LicheeRV Nano) ([#1266](https://github.com/rcore-os/tgoskits/pull/1266))
- AIC8800 Wi-Fi SoftAP for SG2002 (LicheeRV Nano) ([#1185](https://github.com/rcore-os/tgoskits/pull/1185))

## [0.7.3](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.7.2...ax-net-v0.7.3) - 2026-06-12

### Added

- *(axruntime)* add runtime IRQ registration adapters

### Fixed

- *(axtask)* use monotonic deadlines for sleeps ([#1240](https://github.com/rcore-os/tgoskits/pull/1240))

### Other

- *(irq)* carry ACPI IRQ routing metadata
- *(starry)* rename axnet crate references to ax-net ([#1220](https://github.com/rcore-os/tgoskits/pull/1220))

## [0.7.2](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.7.1...ax-net-v0.7.2) - 2026-06-11

### Other

- updated the following local packages: ax-config, ax-hal, ax-hal, ax-task, ax-fs-ng, ax-sync

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.7.0...ax-net-v0.7.1) - 2026-06-09

### Added

- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))
- *(starry-kernel)* implement TCP_INFO sockopt ([#1044](https://github.com/rcore-os/tgoskits/pull/1044))
- *(vfs)* pass uid/gid through creation path to filesystem nodes ([#1097](https://github.com/rcore-os/tgoskits/pull/1097))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.6.1...ax-net-v0.7.0) - 2026-06-03

### Added

- *(irq)* introduce shared IRQ framework ([#1065](https://github.com/rcore-os/tgoskits/pull/1065))
- *(ax-net)* implement SO_TYPE, SO_PROTOCOL, SO_DOMAIN socket options ([#884](https://github.com/rcore-os/tgoskits/pull/884))

### Fixed

- *(ax-net)* drain entire ARP-pending queue, lift cache TTL and capacity ([#911](https://github.com/rcore-os/tgoskits/pull/911))
- *(starry-kernel)* support TCP socket FIONREAD ([#869](https://github.com/rcore-os/tgoskits/pull/869))
- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))

### Other

- *(deps)* update spin 0.10→0.12, ostool 0.19→0.21 ([#978](https://github.com/rcore-os/tgoskits/pull/978))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.6.0...ax-net-v0.6.1) - 2026-05-22

### Other

- updated the following local packages: ax-errno, axfs-ng-vfs, ax-hal, ax-task, ax-fs-ng, ax-io, ax-driver, ax-sync

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.5.13...ax-net-v0.6.0) - 2026-05-19

### Fixed

- *(net)* correct UDP sendto/recvfrom/sendmsg/recvmsg semantics to match Linux ABI ([#598](https://github.com/rcore-os/tgoskits/pull/598))
- *(starry)* weston bringup fixes + IRQ wakers + AF_UNIX cmsg byte marks ([#509](https://github.com/rcore-os/tgoskits/pull/509))
- *(unix-stream,poll_io)* non-blocking accept, peer EOF, waker registration ([#697](https://github.com/rcore-os/tgoskits/pull/697))

## [0.5.13](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.5.12...ax-net-v0.5.13) - 2026-05-15

### Added

- *(realtek-rtl8125)* complete OrangePi board bringup ([#404](https://github.com/rcore-os/tgoskits/pull/404))
- *(ax-net)* add ICMP raw socket support ([#368](https://github.com/rcore-os/tgoskits/pull/368))
- *(net)* migrate ax-net to crates.io smoltcp ([#410](https://github.com/rcore-os/tgoskits/pull/410))
- *(runtime)* extend IRQ, RTC, and tty event support ([#287](https://github.com/rcore-os/tgoskits/pull/287))

### Fixed

- *(ax-net)* route connected socket wakeups by peer ([#583](https://github.com/rcore-os/tgoskits/pull/583))
- *(starry-kernel)* close CLI compatibility gaps ([#524](https://github.com/rcore-os/tgoskits/pull/524))
- UDP recv returns EAGAIN on unconnected socket, sendto dispatches loopback ([#529](https://github.com/rcore-os/tgoskits/pull/529))
- *(proc)* expose arp table for busybox arp ([#480](https://github.com/rcore-os/tgoskits/pull/480))
- *(ax-net)* call poll_interfaces() after TCP send to wake epoll waiters ([#485](https://github.com/rcore-os/tgoskits/pull/485))
- *(arceos)* adjust dynamic platform and network integration
- implement close_all_fds function and enhance pipe and syscall handling ([#305](https://github.com/rcore-os/tgoskits/pull/305))

### Other

- Adds a StarryOS YOLOv8 UVC camera demo for OrangePi 5 Plus with RKNN/NPU inference and HTTP MJPEG streaming. ([#574](https://github.com/rcore-os/tgoskits/pull/574))
- 增强 ArceOS 中 VirtIO Net、Vsock 及通用探测路径 ([#376](https://github.com/rcore-os/tgoskits/pull/376))
- separate TCP and UDP bind checks ([#543](https://github.com/rcore-os/tgoskits/pull/543))
- *(kernel)* remove unused user interpreter base constants and clean up socket handling ([#421](https://github.com/rcore-os/tgoskits/pull/421))
- *(starry)* drop outdated and unmaintained stuffs ([#353](https://github.com/rcore-os/tgoskits/pull/353))

## [0.5.12](https://github.com/rcore-os/tgoskits/compare/ax-net-v0.5.11...ax-net-v0.5.12) - 2026-04-27

### Fixed

- *(net)* return EOF on unix stream recv when peer sender dropped ([#311](https://github.com/rcore-os/tgoskits/pull/311))
