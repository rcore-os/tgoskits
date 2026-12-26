# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.10.0](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.9.1...axbuild-v0.10.0) - 2026-12-26

### Added

- *(someboot)* validate x86_64 warm kernel ELF images ([#3588](https://github.com/rcore-os/tgoskits/pull/3588))
- Add D3 network bootstrap scripts and configurations for TianHon… ([#2882](https://github.com/rcore-os/tgoskits/pull/2882))
- *(studio)* start first-time StarryOS sessions in the native shell ([#3558](https://github.com/rcore-os/tgoskits/pull/3558))
- *(starry-kernel)* align filesystem, network and input semantics with Linux ([#3166](https://github.com/rcore-os/tgoskits/pull/3166))
- *(tg-studio)* add a QEMU web shell and restore recorded CLI input ([#3533](https://github.com/rcore-os/tgoskits/pull/3533))
- *(axbuild)* prepare isolated host assets before rootfs cache lookup ([#3397](https://github.com/rcore-os/tgoskits/pull/3397))
- *(axloader)* enhance TCP4 file transfer progress reporting and verification ([#3506](https://github.com/rcore-os/tgoskits/pull/3506))
- *(ci)* add local CI checks command and integrate into CLI ([#3453](https://github.com/rcore-os/tgoskits/pull/3453))
- *(tg-studio)* manage adaptation plans, isolated experiments and test runs ([#3421](https://github.com/rcore-os/tgoskits/pull/3421))
- Implement AArch64 FPSIMD state handling and add tests
- Refactor cgroup migration authorization and enhance signal handling
- Implement AArch64 FPSIMD state handling and add tests
- *(someboot)* support RISC-V UEFI handoff from axloader ([#3083](https://github.com/rcore-os/tgoskits/pull/3083))
- *(starry)* support interrupt-driven serial on Banana Pi K3 ([#3316](https://github.com/rcore-os/tgoskits/pull/3316))
- *(axvisor)* add ivshmem PCI shared-memory communication ([#2239](https://github.com/rcore-os/tgoskits/pull/2239))
- *(ivc)* add fragmented Message V1 full-duplex transport ([#2068](https://github.com/rcore-os/tgoskits/pull/2068))
- *(axvisor)* boot Linux with Web management on Loongson 3A6000 ([#2799](https://github.com/rcore-os/tgoskits/pull/2799))
- *(axvm)* add AArch64 ECAM PCI host and memory test endpoint ([#2517](https://github.com/rcore-os/tgoskits/pull/2517))
- *(axloader)* support LoongArch native UEFI boot with protocol v7 ([#2791](https://github.com/rcore-os/tgoskits/pull/2791))
- *(ax-fs-ng)* support boot-time root growth with exclusive block access ([#2706](https://github.com/rcore-os/tgoskits/pull/2706))
- *(drm)* integrate shared DRM core with RDIF and StarryOS ([#2649](https://github.com/rcore-os/tgoskits/pull/2649))
- *(axloader)* add LoongArch EFI with shared someboot capabilities ([#2620](https://github.com/rcore-os/tgoskits/pull/2620))
- *(axvisor)* add OrangePi application runners and fair console service ([#2646](https://github.com/rcore-os/tgoskits/pull/2646))
- *(axvisor)* boot default x86 guests through the web UI ([#2642](https://github.com/rcore-os/tgoskits/pull/2642))
- *(axvisor)* make guest startup command-line driven ([#2618](https://github.com/rcore-os/tgoskits/pull/2618))
- *(sdhci-host)* enable RK3588 HS200 and owned CQHCI queues ([#2636](https://github.com/rcore-os/tgoskits/pull/2636))
- *(intel-itco-watchdog)* add explicit single-owner watchdog control ([#2564](https://github.com/rcore-os/tgoskits/pull/2564))
- *(axvisor)* serve a web control plane for guest lifecycle and file transfer ([#2514](https://github.com/rcore-os/tgoskits/pull/2514))
- *(ax-runtime)* bind stack hardening to paging ([#2605](https://github.com/rcore-os/tgoskits/pull/2605))
- *(backtrace)* move symbolization into target runtime ([#2589](https://github.com/rcore-os/tgoskits/pull/2589))
- *(axloader)* automate serial binding for network boots ([#2585](https://github.com/rcore-os/tgoskits/pull/2585))
- *(intel-hda)* integrate portable PCM playback and QEMU output validation ([#2563](https://github.com/rcore-os/tgoskits/pull/2563))
- *(axloader)* adopt Linux EFI initrd protocol ([#2591](https://github.com/rcore-os/tgoskits/pull/2591))
- *(axvisor)* generalize physical uplink and reuse QEMU builds ([#2588](https://github.com/rcore-os/tgoskits/pull/2588))
- *(cpufreq)* share RK3588 DVFS across three systems ([#2508](https://github.com/rcore-os/tgoskits/pull/2508))
- *(acpica-interpreter)* add caller-owned AML execution backend ([#2562](https://github.com/rcore-os/tgoskits/pull/2562))
- *(axvisor)* support board guests and preserve firmware identities ([#2502](https://github.com/rcore-os/tgoskits/pull/2502))
- *(axloader)* serve HTTP boot with A/B OTA recovery ([#2535](https://github.com/rcore-os/tgoskits/pull/2535))
- *(virtio-gpu)* async fire-and-forget submission with real fences ([#2536](https://github.com/rcore-os/tgoskits/pull/2536))
- *(initramfs)* unify host image boot flow ([#2528](https://github.com/rcore-os/tgoskits/pull/2528))
- *(arm-smmu-v3)* support PCI DMA translation on ArceOS ([#2505](https://github.com/rcore-os/tgoskits/pull/2505))
- *(starry)* migrate network throughput tests to ostool HTTP ([#2529](https://github.com/rcore-os/tgoskits/pull/2529))
- *(axbuild)* support external Starry QEMU runs ([#2509](https://github.com/rcore-os/tgoskits/pull/2509))
- *(axvm)* expose Q35 ECAM for x86 UEFI guests ([#2501](https://github.com/rcore-os/tgoskits/pull/2501))
- *(starry)* enable OpenRC as the default Alpine init ([#2446](https://github.com/rcore-os/tgoskits/pull/2446))
- *(axbuild)* run one Starry LTP case in QEMU ([#2495](https://github.com/rcore-os/tgoskits/pull/2495))

### Fixed

- *(axbuild)* distinguish host and target links on musl hosts ([#3599](https://github.com/rcore-os/tgoskits/pull/3599))
- *(axbuild)* default CMake jobs to host parallelism without overriding user settings ([#3472](https://github.com/rcore-os/tgoskits/pull/3472))
- *(sync)* track trylocks correctly and separate SysV shared memory locks ([#3527](https://github.com/rcore-os/tgoskits/pull/3527))
- *(axbuild)* show an offline boot command when StarryOS rootfs downloads fail ([#3475](https://github.com/rcore-os/tgoskits/pull/3475))
- *(ci)* allow UART6 robot jobs to prepare in parallel ([#3484](https://github.com/rcore-os/tgoskits/pull/3484))
- *(axbuild)* preserve input initramfs when adding kernel symbols ([#3379](https://github.com/rcore-os/tgoskits/pull/3379))
- *(ci)* harden LoongArch Starry APK policy and paired-TLB regression test ([#3276](https://github.com/rcore-os/tgoskits/pull/3276))
- *(starry-apps)* grow the per-run rootfs before overlay injection ([#3154](https://github.com/rcore-os/tgoskits/pull/3154))
- *(rsext4)* keep a failed shrink from losing or re-exposing the tail ([#2829](https://github.com/rcore-os/tgoskits/pull/2829))
- *(ci)* make incremental Std and Clippy ranges reliable ([#3106](https://github.com/rcore-os/tgoskits/pull/3106))
- *(axbuild)* initialize graphics in the Starry x86 QEMU preset ([#2908](https://github.com/rcore-os/tgoskits/pull/2908))
- *(axbuild)* apply bare target flags to Clippy dependencies ([#2853](https://github.com/rcore-os/tgoskits/pull/2853))
- *(ci)* stabilize guest clock checks and reclaim test assets ([#2731](https://github.com/rcore-os/tgoskits/pull/2731))
- *(usb)* preserve ISO packet errors through usbfs ([#2684](https://github.com/rcore-os/tgoskits/pull/2684))
- *(ci)* restore nightly validation and add selective Starry app runs ([#2707](https://github.com/rcore-os/tgoskits/pull/2707))
- *(benchmarks)* stabilize Starry board performance checks ([#2645](https://github.com/rcore-os/tgoskits/pull/2645))
- *(ax-task)* rearm local scheduler work without IPI ([#2611](https://github.com/rcore-os/tgoskits/pull/2611))
- *(ci)* route self-hosted Alpine APK downloads through local mirror ([#2624](https://github.com/rcore-os/tgoskits/pull/2624))
- *(axvisor)* keep the web feature compiling on the no-vector x86_64 target ([#2617](https://github.com/rcore-os/tgoskits/pull/2617))
- *(axvisor)* repair three broken nightly board cases ([#2597](https://github.com/rcore-os/tgoskits/pull/2597))
- *(axbuild)* run prebuilds without qemu-user ([#2539](https://github.com/rcore-os/tgoskits/pull/2539))
- *(nvme-driver)* decode namespace formats and enforce transfer limits ([#2565](https://github.com/rcore-os/tgoskits/pull/2565))
- *(axbuild)* match Linux PCI ECAM resource name ([#2523](https://github.com/rcore-os/tgoskits/pull/2523))

### Other

- *(ci)* standardize board test selection and simplify benchmark workflow ([#3573](https://github.com/rcore-os/tgoskits/pull/3573))
- *(sync)* unify native kernel locks and isolate lock_api adapters ([#3572](https://github.com/rcore-os/tgoskits/pull/3572))
- *(graphics)* migrate the display and shared buffer stack ([#3325](https://github.com/rcore-os/tgoskits/pull/3325))
- *(starry-fatfs)* share the in-tree FAT implementation across the workspace ([#3502](https://github.com/rcore-os/tgoskits/pull/3502))
- *(ci)* consolidate checks and enforce case resource ownership ([#3492](https://github.com/rcore-os/tgoskits/pull/3492))
- *(ci,someboot)* replace Linux kexec CI jobs with host contract checks ([#3452](https://github.com/rcore-os/tgoskits/pull/3452))
- *(ci)* streamline workflows, docs checks, and consolidate CI cases into xtask ([#3440](https://github.com/rcore-os/tgoskits/pull/3440))
- *(axvisor)* isolate real-time vCPU and interrupt execution ([#3285](https://github.com/rcore-os/tgoskits/pull/3285))
- *(deps)* unify workspace versions and migrate dependency APIs ([#3409](https://github.com/rcore-os/tgoskits/pull/3409))
- *(ax-task)* unify ordered waits and generation-safe handoff ([#3399](https://github.com/rcore-os/tgoskits/pull/3399))
- *(starry-apps)* narrow harness support and preserve system tests ([#3410](https://github.com/rcore-os/tgoskits/pull/3410))
- *(axbuild)* move Starry NixOS tests into the Starry suite ([#3310](https://github.com/rcore-os/tgoskits/pull/3310))
- *(ax-task)* reduce AxVisor guest task-switch latency ([#3128](https://github.com/rcore-os/tgoskits/pull/3128))
- *(axfs-ng-vfs)* isolate mount state and filesystem capabilities ([#2914](https://github.com/rcore-os/tgoskits/pull/2914))
- *(axbuild)* cover Starry QEMU run modes at the root CLI ([#2848](https://github.com/rcore-os/tgoskits/pull/2848))
- *(axvisor)* restore complete runtime test configs and preserve shared QEMU boots ([#2841](https://github.com/rcore-os/tgoskits/pull/2841))
- *(test)* organize Starry and AxVisor suites and reduce test boots ([#2813](https://github.com/rcore-os/tgoskits/pull/2813))
- *(ci)* consume prebuilt container dependencies ([#2812](https://github.com/rcore-os/tgoskits/pull/2812))
- *(test)* consolidate ArceOS suites and reduce test boots ([#2793](https://github.com/rcore-os/tgoskits/pull/2793))
- *(axbuild)* replace file presets with static configuration ([#2790](https://github.com/rcore-os/tgoskits/pull/2790))
- *(ax-config)* unify build inputs and runtime configuration ([#2780](https://github.com/rcore-os/tgoskits/pull/2780))
- *(ax-std)* reduce RK3588 task switch overhead ([#2690](https://github.com/rcore-os/tgoskits/pull/2690))
- *(axvm)* migrate feature-driven tests into axtest ([#2644](https://github.com/rcore-os/tgoskits/pull/2644))
- *(axvisor)* serve the web dashboard from the host initramfs ([#2610](https://github.com/rcore-os/tgoskits/pull/2610))
- *(ax-fs-ng)* connect owned ext4 IO and writeback lifecycles ([#2526](https://github.com/rcore-os/tgoskits/pull/2526))
- *(ci)* narrow incremental clippy selection ([#2603](https://github.com/rcore-os/tgoskits/pull/2603))
- *(ci)* unify board builds and initramfs staging ([#2590](https://github.com/rcore-os/tgoskits/pull/2590))
- *(axvm)* enforce owner and lock boundaries ([#2579](https://github.com/rcore-os/tgoskits/pull/2579))
- *(axvisor)* move nightly cases to apps/axvisor ([#2586](https://github.com/rcore-os/tgoskits/pull/2586))
- *(ci)* reuse axbuild artifacts across test cases ([#2584](https://github.com/rcore-os/tgoskits/pull/2584))
- *(axvisor)* install guest assets from initramfs ([#2567](https://github.com/rcore-os/tgoskits/pull/2567))
- Unified performance test cases, showing the daily build performance change graph ([#2504](https://github.com/rcore-os/tgoskits/pull/2504))
- *(gpu)* move all control-queue waits out of the device lock ([#2557](https://github.com/rcore-os/tgoskits/pull/2557))
- *(sg2002)* drop the stale host initramfs claim from the device trees ([#2548](https://github.com/rcore-os/tgoskits/pull/2548))
- *(axbuild)* retain functional tests and remove parameter cases ([#2496](https://github.com/rcore-os/tgoskits/pull/2496))

### Changed

- 按CLI、共用执行、测试机制、应用、性能分析及工具职责组织模块，保留原公开入口和命令语义。
- ArceOS Rust使用显式run_order和具名批次嵌套测试的单一声明，general替代all；按架构展开单项features，list显示启动边界，plan/run与目标函数表同源维护成员及顺序。

## [0.9.1](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.9.0...axbuild-v0.9.1) - 2026-09-22

### Added

- *(axbuild)* add opt-in bounded parallel clippy checks ([#2482](https://github.com/rcore-os/tgoskits/pull/2482))

### Other

- Revert "fix(starry-kernel): close container userland gaps found by the Debian rootfs case" ([#2480](https://github.com/rcore-os/tgoskits/pull/2480))
- Merge pull request #2466 from rcore-os/debin/container-guest-env-fixes

## [0.9.0](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.8.1...axbuild-v0.9.0) - 2026-09-21

### Fixed

- *(ci)* stabilize qemu and app test semantics ([#2461](https://github.com/rcore-os/tgoskits/pull/2461))

### Other

- *(axbuild)* move generated artifacts into Cargo target ([#2460](https://github.com/rcore-os/tgoskits/pull/2460))

## [0.8.1](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.8.0...axbuild-v0.8.1) - 2026-09-18

### Added

- *(vfs)* implement mutation credentials for directory operations an… ([#2287](https://github.com/rcore-os/tgoskits/pull/2287))
- *(sysbench)* unify reproducible QEMU and board benchmarks ([#2395](https://github.com/rcore-os/tgoskits/pull/2395))
- *(axvm)* support x86 virtio-blk file backends ([#2390](https://github.com/rcore-os/tgoskits/pull/2390))

### Fixed

- *(ax-net)* allow sleeping in Unix pathname socket operations ([#2443](https://github.com/rcore-os/tgoskits/pull/2443))
- *(ax-fs-ng)* bound page-cache writeback ([#2427](https://github.com/rcore-os/tgoskits/pull/2427))
- *(axvm)* reduce redundant vCPU scheduling and add board perf CI ([#2362](https://github.com/rcore-os/tgoskits/pull/2362))
- *(axbuild)* retry image downloads on fresh connections ([#2410](https://github.com/rcore-os/tgoskits/pull/2410))
- *(ci)* fix debugfs test execution and virtio input startup ([#2396](https://github.com/rcore-os/tgoskits/pull/2396))
- *(starry)* align syscall and Unix socket semantics with Linux ([#2270](https://github.com/rcore-os/tgoskits/pull/2270))

### Other

- *(repo)* remove nonfunctional and redundant test assertions ([#2440](https://github.com/rcore-os/tgoskits/pull/2440))
- *(starry)* simplify feature selection ([#2436](https://github.com/rcore-os/tgoskits/pull/2436))
- *(sched)* reduce scheduler and futex hot-path overhead ([#2399](https://github.com/rcore-os/tgoskits/pull/2399))

## [0.8.0](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.7.1...axbuild-v0.8.0) - 2026-09-13

### Added

- *(starry)* add AArch64 Linux perf support ([#2274](https://github.com/rcore-os/tgoskits/pull/2274))

### Other

- *(someboot)* publish Linux-style CPU capacity through topology ([#2386](https://github.com/rcore-os/tgoskits/pull/2386))

## [0.7.1](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.7.0...axbuild-v0.7.1) - 2026-09-12

### Fixed

- *(ax-task)* allow per-CPU timer wakes during CPU deactivation ([#2382](https://github.com/rcore-os/tgoskits/pull/2382))

## [0.7.0](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.6.1...axbuild-v0.7.0) - 2026-09-11

### Added

- *(axbuild)* reuse cross-tool wrappers for native binutils ([#2280](https://github.com/rcore-os/tgoskits/pull/2280))
- *(virtio)* add synchronized VirtIO block PCI ramdisk ([#2070](https://github.com/rcore-os/tgoskits/pull/2070))
- *(axloader)* move boot control to UEFI networking ([#2354](https://github.com/rcore-os/tgoskits/pull/2354))
- *(axbuild)* support to_bin in ArceOS build configs and log bin path ([#2336](https://github.com/rcore-os/tgoskits/pull/2336))

### Fixed

- *(some-serial)* preserve PL011 RX interrupts and add a real QEMU regression ([#2328](https://github.com/rcore-os/tgoskits/pull/2328))
- *(axbuild)* validate rootfs extraction and drop broken fakeroot wrap on non-Linux hosts ([#2279](https://github.com/rcore-os/tgoskits/pull/2279))
- *(rknpu)* add timeout error handling and update ioctl error mapping ([#2324](https://github.com/rcore-os/tgoskits/pull/2324))

### Other

- Merge pull request #2374 from rcore-os/arm-blk
- *(ax-task)* unify thread lifecycle and PREEMPT_RT lock semantics ([#2357](https://github.com/rcore-os/tgoskits/pull/2357))
- *(axbuild)* drop non-functional tests that pin instance parameters ([#2371](https://github.com/rcore-os/tgoskits/pull/2371))
- *(ax-cpu)* [**breaking**] centralize CPU mechanisms and architecture backends ([#2363](https://github.com/rcore-os/tgoskits/pull/2363))
- *(axbuild)* migrate test execution to shell check steps ([#2361](https://github.com/rcore-os/tgoskits/pull/2361))

## [0.6.1](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.5.3...axbuild-v0.6.1) - 2026-09-09

### Added

- *(axvm)* service virtio block images with on-demand file I/O ([#2310](https://github.com/rcore-os/tgoskits/pull/2310))
- *(nixos-tests)* add local StarryOS-backed nixosTest framework ([#2226](https://github.com/rcore-os/tgoskits/pull/2226))
- *(starry-mm)* redesign VMA lifecycle and transactional updates ([#2261](https://github.com/rcore-os/tgoskits/pull/2261))
- *(aic8800)* integrate AKA WPA2 Wi-Fi and iperf validation ([#2222](https://github.com/rcore-os/tgoskits/pull/2222))
- *(axvisor)* add generic vPCI foundation with x86 PCI enumeration ([#2197](https://github.com/rcore-os/tgoskits/pull/2197))

### Fixed

- *(release)* make package baselines and CI inputs reproducible ([#2331](https://github.com/rcore-os/tgoskits/pull/2331))
- *(release)* restore release-plz dependency updates ([#2329](https://github.com/rcore-os/tgoskits/pull/2329))
- *(starry-kernel)* limit clippy to package features ([#2312](https://github.com/rcore-os/tgoskits/pull/2312))
- *(net)* prevent Wi-Fi transmit and receive starvation ([#2299](https://github.com/rcore-os/tgoskits/pull/2299))
- *(qperf)* support QEMU 11.1.1 plugin API v7 ([#2293](https://github.com/rcore-os/tgoskits/pull/2293))
- *(starry-kernel)* support setting the realtime clock ([#2237](https://github.com/rcore-os/tgoskits/pull/2237))
- *(ax-fs-ng)* linearize block runtime lifecycle ([#2256](https://github.com/rcore-os/tgoskits/pull/2256))
- *(starry-test)* keep AKA Wi-Fi smoke to one transfer ([#2257](https://github.com/rcore-os/tgoskits/pull/2257))
- *(axvisor)* preserve structured console output ([#2204](https://github.com/rcore-os/tgoskits/pull/2204))
- *(starry)* enforce warning-free builds ([#2244](https://github.com/rcore-os/tgoskits/pull/2244))
- *(test)* separate host and QEMU test layers ([#2240](https://github.com/rcore-os/tgoskits/pull/2240))

### Other

- release ([#2210](https://github.com/rcore-os/tgoskits/pull/2210))
- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(ax-task)* [**breaking**] organize scheduler namespaces and unify runtime APIs ([#2313](https://github.com/rcore-os/tgoskits/pull/2313))
- *(axbuild)* retain general behavior tests and remove configuration-specific checks ([#2320](https://github.com/rcore-os/tgoskits/pull/2320))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(repo)* remove nonfunctional test scaffolding ([#2303](https://github.com/rcore-os/tgoskits/pull/2303))
- *(ci)* update Rust nightly to 2026-09-04 ([#2273](https://github.com/rcore-os/tgoskits/pull/2273))
- *(axbuild)* keep executable helpers off noexec tmpfs ([#2243](https://github.com/rcore-os/tgoskits/pull/2243))
- *(axbuild)* streamline test coverage ([#2245](https://github.com/rcore-os/tgoskits/pull/2245))
- *(repo)* migrate guidelines into project skills ([#2236](https://github.com/rcore-os/tgoskits/pull/2236))
- *(repo)* standardize project skill layout ([#2215](https://github.com/rcore-os/tgoskits/pull/2215))
- *(rsext4)* [**breaking**] align ext4 semantics with Linux 7.1 ([#1957](https://github.com/rcore-os/tgoskits/pull/1957))

## [0.6.0](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.5.3...axbuild-v0.6.0) - 2026-09-09

### Added

- *(axvm)* service virtio block images with on-demand file I/O ([#2310](https://github.com/rcore-os/tgoskits/pull/2310))
- *(nixos-tests)* add local StarryOS-backed nixosTest framework ([#2226](https://github.com/rcore-os/tgoskits/pull/2226))
- *(starry-mm)* redesign VMA lifecycle and transactional updates ([#2261](https://github.com/rcore-os/tgoskits/pull/2261))
- *(aic8800)* integrate AKA WPA2 Wi-Fi and iperf validation ([#2222](https://github.com/rcore-os/tgoskits/pull/2222))
- *(axvisor)* add generic vPCI foundation with x86 PCI enumeration ([#2197](https://github.com/rcore-os/tgoskits/pull/2197))

### Fixed

- *(release)* restore release-plz dependency updates ([#2329](https://github.com/rcore-os/tgoskits/pull/2329))
- *(starry-kernel)* limit clippy to package features ([#2312](https://github.com/rcore-os/tgoskits/pull/2312))
- *(net)* prevent Wi-Fi transmit and receive starvation ([#2299](https://github.com/rcore-os/tgoskits/pull/2299))
- *(qperf)* support QEMU 11.1.1 plugin API v7 ([#2293](https://github.com/rcore-os/tgoskits/pull/2293))
- *(starry-kernel)* support setting the realtime clock ([#2237](https://github.com/rcore-os/tgoskits/pull/2237))
- *(ax-fs-ng)* linearize block runtime lifecycle ([#2256](https://github.com/rcore-os/tgoskits/pull/2256))
- *(starry-test)* keep AKA Wi-Fi smoke to one transfer ([#2257](https://github.com/rcore-os/tgoskits/pull/2257))
- *(axvisor)* preserve structured console output ([#2204](https://github.com/rcore-os/tgoskits/pull/2204))
- *(starry)* enforce warning-free builds ([#2244](https://github.com/rcore-os/tgoskits/pull/2244))
- *(test)* separate host and QEMU test layers ([#2240](https://github.com/rcore-os/tgoskits/pull/2240))

### Other

- *(repo)* remove duplicated tests and configuration snapshots ([#2326](https://github.com/rcore-os/tgoskits/pull/2326))
- *(ax-task)* [**breaking**] organize scheduler namespaces and unify runtime APIs ([#2313](https://github.com/rcore-os/tgoskits/pull/2313))
- *(axbuild)* retain general behavior tests and remove configuration-specific checks ([#2320](https://github.com/rcore-os/tgoskits/pull/2320))
- *(repo)* continue removing nonfunctional test scaffolding ([#2307](https://github.com/rcore-os/tgoskits/pull/2307))
- *(ax-task)* rebuild scheduler and runtime ownership ([#1775](https://github.com/rcore-os/tgoskits/pull/1775))
- *(repo)* remove nonfunctional test scaffolding ([#2303](https://github.com/rcore-os/tgoskits/pull/2303))
- *(ci)* update Rust nightly to 2026-09-04 ([#2273](https://github.com/rcore-os/tgoskits/pull/2273))
- *(axbuild)* keep executable helpers off noexec tmpfs ([#2243](https://github.com/rcore-os/tgoskits/pull/2243))
- *(axbuild)* streamline test coverage ([#2245](https://github.com/rcore-os/tgoskits/pull/2245))
- *(repo)* migrate guidelines into project skills ([#2236](https://github.com/rcore-os/tgoskits/pull/2236))
- *(repo)* standardize project skill layout ([#2215](https://github.com/rcore-os/tgoskits/pull/2215))
- *(rsext4)* [**breaking**] align ext4 semantics with Linux 7.1 ([#1957](https://github.com/rcore-os/tgoskits/pull/1957))

## [0.5.3](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.5.2...axbuild-v0.5.3) - 2026-08-27

### Other

- *(sdmmc)* unify SDIO protocol and AIC8800 driver ([#2201](https://github.com/rcore-os/tgoskits/pull/2201))
- *(runtime)* make IRQ and multitasking mandatory ([#2188](https://github.com/rcore-os/tgoskits/pull/2188))
- *(ax-net)* add queue-level NAPI runtime ([#2178](https://github.com/rcore-os/tgoskits/pull/2178))

## [0.5.2](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.5.1...axbuild-v0.5.2) - 2026-08-25

### Fixed

- *(ci)* stabilize recent dev test failures ([#2189](https://github.com/rcore-os/tgoskits/pull/2189))
- *(ax-driver)* attribute RK3588 governor busy by FDT cpu topology ([#2165](https://github.com/rcore-os/tgoskits/pull/2165))

### Other

- *(test)* consolidate Starry and ArceOS test suites ([#2173](https://github.com/rcore-os/tgoskits/pull/2173))

## [0.5.1](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.5.0...axbuild-v0.5.1) - 2026-08-25

### Fixed

- *(axbuild)* use executable probe test fixtures ([#2183](https://github.com/rcore-os/tgoskits/pull/2183))
- *(axvisor)* restore runtime counter builds and probe shutdown ([#2181](https://github.com/rcore-os/tgoskits/pull/2181))
- *(ax-fs-ng)* stabilize block runtime lifecycle publication ([#2135](https://github.com/rcore-os/tgoskits/pull/2135))
- *(axbuild)* unify qperf support contracts ([#2123](https://github.com/rcore-os/tgoskits/pull/2123))
- *(axbuild)* narrow clippy for workspace dependency changes ([#2134](https://github.com/rcore-os/tgoskits/pull/2134))

### Other

- FDT IRQ binding validation ([#2062](https://github.com/rcore-os/tgoskits/pull/2062))

## [0.5.0](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.23...axbuild-v0.5.0) - 2026-08-20

### Added

- *(dma-api)* [**breaking**] add device DMA coherency with uncached-alias remap ([#2106](https://github.com/rcore-os/tgoskits/pull/2106))
- *(ci)* add impact-based PR test matrix ([#2097](https://github.com/rcore-os/tgoskits/pull/2097))
- add feature development and syscall compatibility guidelines ([#2095](https://github.com/rcore-os/tgoskits/pull/2095))
- *(axvisor)* axum management HTTP control plane with VM lifecycle API ([#1909](https://github.com/rcore-os/tgoskits/pull/1909))
- *(starry-nixos)* add Stage-2 NixOS userspace baseline ([#1923](https://github.com/rcore-os/tgoskits/pull/1923))
- *(axvisor)* Implement inter-VM communication (IVC) demo and protocol enhancements ([#1834](https://github.com/rcore-os/tgoskits/pull/1834))

### Fixed

- *(axvisor)* tighten aarch64 smoke failure matching ([#2112](https://github.com/rcore-os/tgoskits/pull/2112))
- *(axtask)* preserve scheduler-frame ownership across switches ([#2101](https://github.com/rcore-os/tgoskits/pull/2101))
- *(starry-kernel)* unify PID namespace identity ownership ([#2023](https://github.com/rcore-os/tgoskits/pull/2023))
- *(axbuild)* lint host-test targets with clippy ([#2022](https://github.com/rcore-os/tgoskits/pull/2022))
- *(axbuild)* isolate managed QEMU rootfs writes ([#2018](https://github.com/rcore-os/tgoskits/pull/2018))
- *(arm-gic-driver)* handle implicit GICv2 uniprocessor targets ([#2007](https://github.com/rcore-os/tgoskits/pull/2007))
- *(rdrive)* make FDT assigned-clocks best-effort, not probe-fatal ([#2002](https://github.com/rcore-os/tgoskits/pull/2002))
- *(axbuild)* preserve Axvisor QEMU group artifacts ([#1969](https://github.com/rcore-os/tgoskits/pull/1969))
- *(axbuild)* suppress debugfs copy noise in Starry image builds ([#1964](https://github.com/rcore-os/tgoskits/pull/1964))
- *(visionfive2)* restore booti and SD rootfs boot ([#1954](https://github.com/rcore-os/tgoskits/pull/1954))

### Other

- *(repo)* simplify internal dependency release checks ([#2127](https://github.com/rcore-os/tgoskits/pull/2127))
- *(ci)* narrow clippy and deduplicate event runs ([#2126](https://github.com/rcore-os/tgoskits/pull/2126))
- *(axtest)* standardize Cargo and QEMU test flow ([#2088](https://github.com/rcore-os/tgoskits/pull/2088))
- *(serial)* establish bounded owner-affine UART runtime ([#2076](https://github.com/rcore-os/tgoskits/pull/2076))
- Refactor image storage and update CI output directory options ([#2025](https://github.com/rcore-os/tgoskits/pull/2025))
- *(errors)* introduce domain-owned error boundaries ([#2024](https://github.com/rcore-os/tgoskits/pull/2024))
- *(arceos)* guard task IPI progress under constrained TCG ([#2019](https://github.com/rcore-os/tgoskits/pull/2019))
- *(repo)* move starry-process, starry-signal, and starry-vm to os/StarryOS ([#1974](https://github.com/rcore-os/tgoskits/pull/1974))
- *(sync)* move lock implementation into ax-task ([#1962](https://github.com/rcore-os/tgoskits/pull/1962))
- *(sync)* unify lock primitives in ax-sync ([#1956](https://github.com/rcore-os/tgoskits/pull/1956))
- *(axvm)* layer RISC-V SBI IPI routing ([#1920](https://github.com/rcore-os/tgoskits/pull/1920))
- *(axvisor)* validate x86 OVMF ACPI on VMX and SVM ([#1931](https://github.com/rcore-os/tgoskits/pull/1931))

### Fixed

- *(axvisor)* preserve one QEMU executable per VM configuration build group

## [0.4.23](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.22...axbuild-v0.4.23) - 2026-08-09

### Added

- *(axvisor)* build VMs from a resolved device graph ([#1718](https://github.com/rcore-os/tgoskits/pull/1718))
- *(axvm)* migrate to real Rust std ([#1910](https://github.com/rcore-os/tgoskits/pull/1910))
- *(posix)* implement eventfd and bridge epoll for std async ([#1887](https://github.com/rcore-os/tgoskits/pull/1887))
- *(axvisor)* support ROCK 4D guest boot ([#1880](https://github.com/rcore-os/tgoskits/pull/1880))
- *(axvisor)* adopt shlex command tokenization ([#1862](https://github.com/rcore-os/tgoskits/pull/1862))

### Fixed

- *(axdevice)* correct fw_cfg DMA fault handling ([#1918](https://github.com/rcore-os/tgoskits/pull/1918))
- *(riscv-vcpu)* handle virtual interrupt injection for SMP guests ([#1681](https://github.com/rcore-os/tgoskits/pull/1681))
- *(ci)* restore and stabilize QEMU smoke tests ([#1907](https://github.com/rcore-os/tgoskits/pull/1907))
- *(axloader)* tighten HTTP boot kernel URL validation ([#1882](https://github.com/rcore-os/tgoskits/pull/1882))
- *(axbuild)* scope grouped prebuild to selected tests ([#1841](https://github.com/rcore-os/tgoskits/pull/1841))

### Other

- *(axbuild)* reuse ostool OVMF assets and paths ([#1917](https://github.com/rcore-os/tgoskits/pull/1917))
- *(repo)* move filesystem crates to fs/ directory ([#1867](https://github.com/rcore-os/tgoskits/pull/1867))
- *(axvisor)* remove NimbOS guest, legacy CI, and standalone scripts ([#1866](https://github.com/rcore-os/tgoskits/pull/1866))
- *(repo)* unify workspace dependencies ([#1860](https://github.com/rcore-os/tgoskits/pull/1860))
- *(axvm)* unify guest devices and AArch64 timer ownership ([#1717](https://github.com/rcore-os/tgoskits/pull/1717))

## [0.4.22](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.21...axbuild-v0.4.22) - 2026-08-03

### Added

- *(ahci-driver)* add portable multi-disk AHCI support ([#1795](https://github.com/rcore-os/tgoskits/pull/1795))
- *(qperf)* support Starry x86_64 profiling ([#1785](https://github.com/rcore-os/tgoskits/pull/1785))
- *(starry-nix)* activate nixpkgs on StarryOS (with sandboxed nix) ([#1520](https://github.com/rcore-os/tgoskits/pull/1520))
- *(axbuild)* support session-shared board files ([#1701](https://github.com/rcore-os/tgoskits/pull/1701))
- *(axbuild)* run might_sleep tests in std CI ([#1689](https://github.com/rcore-os/tgoskits/pull/1689))
- *(axvisor)* support StarryOS guest on Orange Pi 5 Plus ([#1684](https://github.com/rcore-os/tgoskits/pull/1684))

### Fixed

- *(dma-api)* retire legacy axdma release paths ([#1796](https://github.com/rcore-os/tgoskits/pull/1796))
- *(axvisor)* standalone xtask CLI compatibility ([#1651](https://github.com/rcore-os/tgoskits/pull/1651))
- *(ax-task)* initialize tasks before scheduling ([#1783](https://github.com/rcore-os/tgoskits/pull/1783))
- *(axbuild)* lint Starry aarch64 configurations ([#1778](https://github.com/rcore-os/tgoskits/pull/1778))
- *(axbuild)* guard Starry ktest no_std features ([#1777](https://github.com/rcore-os/tgoskits/pull/1777))
- *(axbuild)* reduce Starry test-suit log noise ([#1779](https://github.com/rcore-os/tgoskits/pull/1779))
- *(axbuild)* enforce QEMU success markers ([#1719](https://github.com/rcore-os/tgoskits/pull/1719))

### Other

- *(block)* adopt IRQ-driven multi-queue runtime ([#1768](https://github.com/rcore-os/tgoskits/pull/1768))
- *(qemu)* migrate block devices to NVMe ([#1784](https://github.com/rcore-os/tgoskits/pull/1784))
- *(axvisor)* implement unified emulated device framework ([#1722](https://github.com/rcore-os/tgoskits/pull/1722))
- enhance axtest coverage for various starry-kernel contracts ([#1674](https://github.com/rcore-os/tgoskits/pull/1674))

### Added

- Allow Starry app board cases with a `rust/` helper to cross-compile the
  static binary into the per-run session upload root and share it through the
  board-visible HTTP endpoint without modifying the persistent rootfs.
- Add `board connect --session-file` and `starry app board --linux-stage` so
  one board session can upload the exact app assets, print their board-visible
  HTTP URLs, and open the board's default Linux console before a Starry run.

## [0.4.21](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.20...axbuild-v0.4.21) - 2026-07-23

### Added

- Add HTML report generation and CI coverage tests ([#1627](https://github.com/rcore-os/tgoskits/pull/1627))
- *(review)* add PR 1631 syscall benchmark guidance ([#1633](https://github.com/rcore-os/tgoskits/pull/1633))
- *(axbuild)* grade review bench cases with same agent ([#1625](https://github.com/rcore-os/tgoskits/pull/1625))
- *(axbuild)* add offline agent review benchmark ([#1615](https://github.com/rcore-os/tgoskits/pull/1615))
- *(arceos)* unify QEMU config layout with StarryOS and Axvisor ([#1613](https://github.com/rcore-os/tgoskits/pull/1613))
- *(starry)* run x86_64 self-build through the Starry app ([#1076](https://github.com/rcore-os/tgoskits/pull/1076))

### Fixed

- *(axbuild)* disable RISC-V global pointer relaxation ([#1617](https://github.com/rcore-os/tgoskits/pull/1617))

### Other

- *(cpu-local)* extract per-CPU register ownership ([#1662](https://github.com/rcore-os/tgoskits/pull/1662))
- *(x86_vcpu)* select VMX/SVM backend at runtime from CPUID, rem… ([#1629](https://github.com/rcore-os/tgoskits/pull/1629))
- *(ci)* update Rust nightly to 2026-07-15 ([#1626](https://github.com/rcore-os/tgoskits/pull/1626))
- *(axbuild)* 将构建与启动能力收敛到显式配置 ([#1620](https://github.com/rcore-os/tgoskits/pull/1620))
- *(repo)* update spin to 0.12.2 ([#1619](https://github.com/rcore-os/tgoskits/pull/1619))
- *(axvmconfig)* introduce configuration errors ([#1597](https://github.com/rcore-os/tgoskits/pull/1597))

## [0.4.20](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.19...axbuild-v0.4.20) - 2026-07-10

### Added

- *(crab-usb)* add SG2002 DWC2 host axtest ([#1496](https://github.com/rcore-os/tgoskits/pull/1496))

### Other

- *(x86_vcpu)* make x86 virtualization OS-neutral ([#1550](https://github.com/rcore-os/tgoskits/pull/1550))

## [0.4.19](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.18...axbuild-v0.4.19) - 2026-07-08

### Other

- *(starry)* unify qemu-smp1 and qemu-smp4 into single qemu test ([#1544](https://github.com/rcore-os/tgoskits/pull/1544))

## [0.4.18](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.17...axbuild-v0.4.18) - 2026-07-08

### Added

- *(loongarch64)* add LS2K1000 physical board support ([#1368](https://github.com/rcore-os/tgoskits/pull/1368))

## [0.4.17](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.16...axbuild-v0.4.17) - 2026-07-07

### Fixed

- *(axbuild)* relativize absolute symlinks in extracted qemu-user staging sysroot ([#1503](https://github.com/rcore-os/tgoskits/pull/1503))

### Other

- Remove `ax-feat` crate and redistribute features across runtime, API, and user library layers ([#1513](https://github.com/rcore-os/tgoskits/pull/1513))
- *(platforms)* move someboot and somehal-macros and add documents ([#1485](https://github.com/rcore-os/tgoskits/pull/1485))
- *(repo)* remove vendored spin crate ([#1421](https://github.com/rcore-os/tgoskits/pull/1421))
- *(axvm)* use generic nested page tables ([#1477](https://github.com/rcore-os/tgoskits/pull/1477))
- remove static platform and axconfig generation, make dynamic platform the only path ([#1478](https://github.com/rcore-os/tgoskits/pull/1478))

## [0.4.16](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.15...axbuild-v0.4.16) - 2026-07-02

### Added

- *(axtest)* simplify kernel test targets ([#1470](https://github.com/rcore-os/tgoskits/pull/1470))
- *(axbuild)* add ArceOS dynamic board flow ([#1466](https://github.com/rcore-os/tgoskits/pull/1466))
- *(axtest)* add ArceOS QEMU smoke coverage ([#1365](https://github.com/rcore-os/tgoskits/pull/1365))
- *(axvisor)* support LoongArch Linux guest on QEMU ([#1207](https://github.com/rcore-os/tgoskits/pull/1207))
- *(kspin)* add lockdep-aware spin rwlock ([#1397](https://github.com/rcore-os/tgoskits/pull/1397))

### Fixed

- *(starry)* stabilize riscv64 qemu ci tests ([#1445](https://github.com/rcore-os/tgoskits/pull/1445))
- *(irq)* separate IRQ domains from trap vectors ([#1346](https://github.com/rcore-os/tgoskits/pull/1346))

### Other

- *(ax-driver)* remove static platform compatibility ([#1463](https://github.com/rcore-os/tgoskits/pull/1463))
- *(clippy)* reduce redundant incremental checks ([#1448](https://github.com/rcore-os/tgoskits/pull/1448))
- *(axbuild)* use typed config serialization ([#1420](https://github.com/rcore-os/tgoskits/pull/1420))
- *(platforms)* remove LoongArch static platform ([#1428](https://github.com/rcore-os/tgoskits/pull/1428))
- *(axbuild)* stabilize grouped runner command labels
- Revert "fix(irq): separate IRQ domains from trap vectors ([#1346](https://github.com/rcore-os/tgoskits/pull/1346))" ([#1424](https://github.com/rcore-os/tgoskits/pull/1424))

## [0.4.15](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.14...axbuild-v0.4.15) - 2026-06-27

### Fixed

- *(locking)* remove spin mutex usage from kernel paths ([#1380](https://github.com/rcore-os/tgoskits/pull/1380))
- *(claw-code)* respect managed rootfs image paths ([#1389](https://github.com/rcore-os/tgoskits/pull/1389))
- *(starryos)* bound signal interrupt qemu test wait ([#1374](https://github.com/rcore-os/tgoskits/pull/1374))

### Other

- *(starry)* cover UV 0.11 and subcommand behavior in functional tests. ([#1211](https://github.com/rcore-os/tgoskits/pull/1211))
- *(platforms)* remove VisionFive2 static platform ([#1371](https://github.com/rcore-os/tgoskits/pull/1371))
- *(serial)* align IRQ model with dev ([#1265](https://github.com/rcore-os/tgoskits/pull/1265))

## [0.4.14](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.13...axbuild-v0.4.14) - 2026-06-23

### Added

- *(axbuild, starry)* add rootfs resize and macOS self-build workflow ([#1333](https://github.com/rcore-os/tgoskits/pull/1333))
- *(axbuild)* use ITS companion files for Starry uImage ([#1349](https://github.com/rcore-os/tgoskits/pull/1349))

### Other

- Enhance archive extraction logic and add legacy file tests ([#1355](https://github.com/rcore-os/tgoskits/pull/1355))
- *(axbuild)* modularize command implementation ([#1347](https://github.com/rcore-os/tgoskits/pull/1347))

## [0.4.13](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.12...axbuild-v0.4.13) - 2026-06-22

### Added

- *(starry)* add Wayland app case ([#1160](https://github.com/rcore-os/tgoskits/pull/1160))
- *(axbuild)* add standalone axloader command ([#1312](https://github.com/rcore-os/tgoskits/pull/1312))
- *(axbuild)* internalize Starry kallsyms flow ([#1309](https://github.com/rcore-os/tgoskits/pull/1309))
- Enhance HTTP bootloader with inspection, publishing, and features ([#1148](https://github.com/rcore-os/tgoskits/pull/1148))
- *(ax-net)* add multi-interface support with per-interface routing, DNS, and SO_BINDTODEVICE ([#1244](https://github.com/rcore-os/tgoskits/pull/1244))
- *(axruntime)* add compiler-backed stack protector support ([#1239](https://github.com/rcore-os/tgoskits/pull/1239))
- AIC8800 Wi-Fi SoftAP for SG2002 (LicheeRV Nano) ([#1185](https://github.com/rcore-os/tgoskits/pull/1185))

### Fixed

- *(starry)* route app qemu through dynamic boot ([#1267](https://github.com/rcore-os/tgoskits/pull/1267))
- *(starry)* align app qemu boot flow and own BPF JIT memory ([#1256](https://github.com/rcore-os/tgoskits/pull/1256))

### Other

- Feat/x86 64 ptrace clean ([#1062](https://github.com/rcore-os/tgoskits/pull/1062))
- *(arceos)* clean up Hermit remnants ([#1300](https://github.com/rcore-os/tgoskits/pull/1300))
- *(ax-runtime)* adapt submit-poll fs block irq registration ([#1228](https://github.com/rcore-os/tgoskits/pull/1228))

## [0.4.12](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.11...axbuild-v0.4.12) - 2026-06-12

### Added

- *(starry)* add axbuild kmod support ([#1232](https://github.com/rcore-os/tgoskits/pull/1232))
- *(axbuild)* extend sync-lint relaxed synchronization checks ([#1236](https://github.com/rcore-os/tgoskits/pull/1236))
- *(axbuild)* enable x86 kvm acceleration ([#1221](https://github.com/rcore-os/tgoskits/pull/1221))

### Fixed

- *(starry)* reprogram timer for short deadlines ([#1250](https://github.com/rcore-os/tgoskits/pull/1250))
- *(ci)* stabilize x86 Starry QEMU timing ([#1245](https://github.com/rcore-os/tgoskits/pull/1245))
- *(axruntime)* ensure aarch64 SMP IPI readiness before app init ([#1196](https://github.com/rcore-os/tgoskits/pull/1196))

### Other

- *(someboot)* share linker script fragments ([#1218](https://github.com/rcore-os/tgoskits/pull/1218))
- *(ax-net)* unify network stack into single net/ax-net crate, r… ([#1203](https://github.com/rcore-os/tgoskits/pull/1203))

## [0.4.11](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.10...axbuild-v0.4.11) - 2026-06-11

### Added

- *(axbuild)* default dynamic platform builds
- *(orangepi-5-plus-uvc-rknn)* add RKNN bench validation ([#1189](https://github.com/rcore-os/tgoskits/pull/1189))
- *(axbuild)* optimize Starry grouped QEMU subcases ([#1201](https://github.com/rcore-os/tgoskits/pull/1201))
- *(axplat-dyn)* add LoongArch64 UEFI dynamic platform ([#1190](https://github.com/rcore-os/tgoskits/pull/1190))

### Fixed

- *(starry)* support eBPF ringbuf mmap on LoongArch DMW ([#1208](https://github.com/rcore-os/tgoskits/pull/1208))
- *(axvisor)* avoid svm guest timer calibration stall ([#1205](https://github.com/rcore-os/tgoskits/pull/1205))
- *(axbuild)* support symlinks in overlay-to-rootfs injection ([#1191](https://github.com/rcore-os/tgoskits/pull/1191))

### Other

- Revert "feat(axplat-dyn): add LoongArch64 UEFI dynamic platform ([#1190](https://github.com/rcore-os/tgoskits/pull/1190))" ([#1202](https://github.com/rcore-os/tgoskits/pull/1202))
- *(axvisor)* remove obsolete x86 q35 static platform ([#1186](https://github.com/rcore-os/tgoskits/pull/1186))

## [0.4.10](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.9...axbuild-v0.4.10) - 2026-06-09

### Added

- *(axvisor)* support dynamic x86_64 QEMU guest boot ([#1166](https://github.com/rcore-os/tgoskits/pull/1166))
- *(std)* unify std-aware ArceOS builds ([#1080](https://github.com/rcore-os/tgoskits/pull/1080))
- *(starry)* wire qperf app runtime into Starry perf ([#1095](https://github.com/rcore-os/tgoskits/pull/1095))
- *(backtrace)* add showcase workflow ([#1094](https://github.com/rcore-os/tgoskits/pull/1094))
- *(starry-kernel)* support waitid P_PIDFD ([#1051](https://github.com/rcore-os/tgoskits/pull/1051))
- *(axbuild)* improve incremental clippy coverage ([#1088](https://github.com/rcore-os/tgoskits/pull/1088))

### Fixed

- *(axbuild)* tighten incremental clippy selection ([#1183](https://github.com/rcore-os/tgoskits/pull/1183))
- *(axbuild)* infer diff base for zero since ref ([#1143](https://github.com/rcore-os/tgoskits/pull/1143))
- *(ci)* switch x86_64 defaults to dynamic platform ([#1024](https://github.com/rcore-os/tgoskits/pull/1024))

### Other

- *(starry)* add apk curl equivalence system case
- *(starry)* flatten test-suit discovery
- *(starry)* move heavy test workloads to apps
- *(axbuild)* promote image management to top-level command and unify rootfs storage ([#1182](https://github.com/rcore-os/tgoskits/pull/1182))
- *(arceos)* reorganize apps ([#1180](https://github.com/rcore-os/tgoskits/pull/1180))
- *(arceos)* consolidate Rust QEMU test suite ([#1174](https://github.com/rcore-os/tgoskits/pull/1174))
- *(axbuild)* pin ostool runtime bin fix ([#1158](https://github.com/rcore-os/tgoskits/pull/1158))
- *(starry)* add grouped step markers ([#1138](https://github.com/rcore-os/tgoskits/pull/1138))
- Refactor Axvisor to unify ArceOS API and improve modularity ([#1019](https://github.com/rcore-os/tgoskits/pull/1019))

## [0.4.9](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.8...axbuild-v0.4.9) - 2026-06-03

### Added

- *(starry-kernel)* port LKM loader + cargo xtask starry kmod build ([#851](https://github.com/rcore-os/tgoskits/pull/851))
- *(axbuild)* support Starry QEMU apps ([#1078](https://github.com/rcore-os/tgoskits/pull/1078))
- *(starry-kernel)* support waitid P_PGID ([#1032](https://github.com/rcore-os/tgoskits/pull/1032))
- *(starryos)* add QEMU K230 boot support ([#1046](https://github.com/rcore-os/tgoskits/pull/1046))
- *(qperf)* TCG hotspot profiling tool for StarryOS ([#940](https://github.com/rcore-os/tgoskits/pull/940))
- *(axtask)* replace PREV_TASK Weak<AxTask> with raw pointer ([#996](https://github.com/rcore-os/tgoskits/pull/996))
- *(riscv64)* support dynamic platform on QEMU and SG2002 ([#961](https://github.com/rcore-os/tgoskits/pull/961))
- *(starry)* add SG2002 board boot support ([#834](https://github.com/rcore-os/tgoskits/pull/834))

### Fixed

- *(axbacktrace)* harden correctness, optimize allocation, and add per-arch IP adjustment ([#1029](https://github.com/rcore-os/tgoskits/pull/1029))
- *(starry)* add loongarch64 to_bin support and rename test case ([#1025](https://github.com/rcore-os/tgoskits/pull/1025))
- *(arceos)* address lockdep test issues ([#1009](https://github.com/rcore-os/tgoskits/pull/1009))
- *(axbuild)* use target spec stem as rustflags config key ([#1023](https://github.com/rcore-os/tgoskits/pull/1023))
- *(starry)* abort test run on first failure ([#983](https://github.com/rcore-os/tgoskits/pull/983))
- *(ci)* stabilize Starry LoongArch apk-curl test ([#959](https://github.com/rcore-os/tgoskits/pull/959))
- *(axbuild)* skip disabled grouped C subcases ([#942](https://github.com/rcore-os/tgoskits/pull/942))
- *(ax-task)* preempt on async wake, guard wait queue against double-enqueue ([#912](https://github.com/rcore-os/tgoskits/pull/912))
- *(starry)* repair SG2002 CI build ([#929](https://github.com/rcore-os/tgoskits/pull/929))
- *(repo)* migrate spin usage to ax-kspin ([#861](https://github.com/rcore-os/tgoskits/pull/861))

### Other

- *(platform)* migrate riscv64 qemu to dynamic platform ([#1085](https://github.com/rcore-os/tgoskits/pull/1085))
- *(platform)* remove static aarch64 platforms ([#1074](https://github.com/rcore-os/tgoskits/pull/1074))
- *(linker)* layer platform runtime and final scripts ([#1075](https://github.com/rcore-os/tgoskits/pull/1075))
- *(axvisor)* reorganize VM configs into platform-first directory structure ([#1063](https://github.com/rcore-os/tgoskits/pull/1063))
- *(ci)* bump Rust toolchain to nightly-2026-05-28 and fix clippy ([#1027](https://github.com/rcore-os/tgoskits/pull/1027))
- [AxVisor] add x86_64 UEFI guest support ([#760](https://github.com/rcore-os/tgoskits/pull/760))
- *(starry-kernel)* add memtrack alloc backtrace e2e ([#1020](https://github.com/rcore-os/tgoskits/pull/1020))
- *(rdif-block)* switch block drivers to submit poll ([#976](https://github.com/rcore-os/tgoskits/pull/976))
- Implement platform-specific IRQ handling and architecture setup ([#979](https://github.com/rcore-os/tgoskits/pull/979))
- Adds support for kernel symbol dumping via kallsyms ([#837](https://github.com/rcore-os/tgoskits/pull/837))
- *(starry)* route HAL access through ax-runtime ([#963](https://github.com/rcore-os/tgoskits/pull/963))
- Revert "fix(ax-task): preempt on async wake, guard wait queue against double-…" ([#939](https://github.com/rcore-os/tgoskits/pull/939))
- *(axbuild)* remove unused feature toggles ([#933](https://github.com/rcore-os/tgoskits/pull/933))
- *(drivers)* split shared driver stack from ArceOS ([#831](https://github.com/rcore-os/tgoskits/pull/831))
- *(axbuild)* use target JSON specs for kernel builds ([#839](https://github.com/rcore-os/tgoskits/pull/839))

## [0.4.8](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.7...axbuild-v0.4.8) - 2026-05-22

### Added

- *(starry)* add PicoClaw gateway smoke ([#775](https://github.com/rcore-os/tgoskits/pull/775))
- *(axplat-aarch64)* GICv3 + CNTV backend for Apple HVF native execution ([#511](https://github.com/rcore-os/tgoskits/pull/511))
- *(axbuild)* auto symbolize backtrace after ArceOS rust QEMU tests ([#749](https://github.com/rcore-os/tgoskits/pull/749))

### Fixed

- *(repo)* improve rsext4 recovery mount and Axvisor board CI ([#830](https://github.com/rcore-os/tgoskits/pull/830))

### Other

- Revert " fix(repo): improve rsext4 recovery mount and Axvisor board CI ([#830](https://github.com/rcore-os/tgoskits/pull/830))" ([#838](https://github.com/rcore-os/tgoskits/pull/838))
- Remove RISC-V QEMU Virt platform files and update references ([#833](https://github.com/rcore-os/tgoskits/pull/833))
- stream host backtrace symbolize when raw block ends ([#793](https://github.com/rcore-os/tgoskits/pull/793))

## [0.4.7](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.6...axbuild-v0.4.7) - 2026-05-19

### Added

- *(git)* enhance global Clippy input handling and fallback logic ([#758](https://github.com/rcore-os/tgoskits/pull/758))

### Other

- Refactor Clippy integration and enhance package handling ([#738](https://github.com/rcore-os/tgoskits/pull/738))

## [0.4.6](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.5...axbuild-v0.4.6) - 2026-05-15

### Added

- *(axvisor)* support x86_64(VMX) QEMU guest boot ([#526](https://github.com/rcore-os/tgoskits/pull/526))
- Rust cross-compilation pipeline for StarryOS QEMU test cases ([#471](https://github.com/rcore-os/tgoskits/pull/471))
- *(starryos/procfs)* implement /proc/stat, /proc/cpuinfo, /proc/uptime; fix /proc/meminfo and sysinfo() ([#452](https://github.com/rcore-os/tgoskits/pull/452))
- *(axbuild)* support Starry board examples
- *(realtek-rtl8125)* complete OrangePi board bringup ([#404](https://github.com/rcore-os/tgoskits/pull/404))
- *(ax-net)* add ICMP raw socket support ([#368](https://github.com/rcore-os/tgoskits/pull/368))
- *(lockdep)* extend lockdep with task-held tracking and qemu regression coverage ([#415](https://github.com/rcore-os/tgoskits/pull/415))
- *(runtime)* extend IRQ, RTC, and tty event support ([#287](https://github.com/rcore-os/tgoskits/pull/287))
- *(rockchip-soc)* migrate RK3588 clocks ([#384](https://github.com/rcore-os/tgoskits/pull/384))
- add python test pipeline and python-hello test case ([#355](https://github.com/rcore-os/tgoskits/pull/355))
- *(axbuild)* support grouped Starry qemu tests ([#369](https://github.com/rcore-os/tgoskits/pull/369))

### Fixed

- *(axbuild)* prepare all managed QEMU drive rootfs images
- *(axbuild)* fix ld resolving wrong libraries while preparing stagin-rootfs ([#413](https://github.com/rcore-os/tgoskits/pull/413))

### Other

- Merge pull request #554 from rcore-os/feat/sg2002-pr383
- Update C build support and streamline QEMU handling for ArceOS ([#576](https://github.com/rcore-os/tgoskits/pull/576))
- *(axbuild)* centralize build-info loading ([#570](https://github.com/rcore-os/tgoskits/pull/570))
- Refactor platform configuration handling and remove cargo-axplat ([#552](https://github.com/rcore-os/tgoskits/pull/552))
- Enhance build system and add support for RISC-V VisionFive2 platform ([#541](https://github.com/rcore-os/tgoskits/pull/541))
- Enhance Git and CI commands with safe.directory support ([#537](https://github.com/rcore-os/tgoskits/pull/537))
- Refactor architecture and enhance commands for incremental checks ([#532](https://github.com/rcore-os/tgoskits/pull/532))
- Refactor QEMU build configuration and test execution flow ([#527](https://github.com/rcore-os/tgoskits/pull/527))
- Refactor Axvisor and Starry rootfs handling and QEMU configurations ([#433](https://github.com/rcore-os/tgoskits/pull/433))
- Refactor build configurations and enhance network and syscall features ([#423](https://github.com/rcore-os/tgoskits/pull/423))
- Implement vfork, getpgrp, and time syscalls with test enhancements ([#409](https://github.com/rcore-os/tgoskits/pull/409))
- Refactor prebuild scripts, enhance test configurations, and improve QEMU discovery ([#414](https://github.com/rcore-os/tgoskits/pull/414))
- Refactor rootfs handling and modularize support functions ([#399](https://github.com/rcore-os/tgoskits/pull/399))
- Implement QEMU test orchestration and refactor Axvisor/Starry tests ([#394](https://github.com/rcore-os/tgoskits/pull/394))
- Merge branch 'rcore-os:dev' into dev
- Merge pull request #366 from rcore-os/fix-deps
- Update rootfs archive format and boot arguments for configurations ([#380](https://github.com/rcore-os/tgoskits/pull/380))
- *(starry)* drop outdated and unmaintained stuffs ([#353](https://github.com/rcore-os/tgoskits/pull/353))

## [0.4.5](https://github.com/rcore-os/tgoskits/compare/axbuild-v0.4.4...axbuild-v0.4.5) - 2026-04-27

### Added

- *(axbuild)* extend sync-lint mixed-ordering checks ([#322](https://github.com/rcore-os/tgoskits/pull/322))
- *(tests)* add busybox test case with sh/ script injection ([#299](https://github.com/rcore-os/tgoskits/pull/299))
- add axconfig.toml for x86-qemu-q35 platform configuration
- *(tests)* enhance QEMU case handling with target-specific build configurations ([#291](https://github.com/rcore-os/tgoskits/pull/291))
- *(axvisor)* add loongarch64 qemu support and CI ([#242](https://github.com/rcore-os/tgoskits/pull/242))
- *(axbuild)* add first-phase sync-lint checks for atomic ordering ([#274](https://github.com/rcore-os/tgoskits/pull/274))
- *(axbuild)* refactor Starry QEMU test-suit flow ([#234](https://github.com/rcore-os/tgoskits/pull/234))

### Fixed

- *(axbuild)* sync qemu rootfs tests with interface changes ([#283](https://github.com/rcore-os/tgoskits/pull/283))
- *(rootfs)* conditionally use unix-specific permissions handling
- report real cpu affinity in proc status ([#267](https://github.com/rcore-os/tgoskits/pull/267))
- *(ci)* restore clippy checks after dev rebase
- update registry dependency resolution to use workspace root and arceos directory

### Other

- *(axvisor)* add Linux guest support to the AxVisor riscv64 QEMU test ([#351](https://github.com/rcore-os/tgoskits/pull/351))
- *(axbuild)* extract shared rootfs helpers into common modules ([#340](https://github.com/rcore-os/tgoskits/pull/340))
- Refactor rootfs handling and update QEMU configurations for Alpine ([#297](https://github.com/rcore-os/tgoskits/pull/297))
- Add RISC-V 64 QEMU Virt platform support ([#293](https://github.com/rcore-os/tgoskits/pull/293))
- Enhance QEMU rootfs handling and architecture feature updates ([#286](https://github.com/rcore-os/tgoskits/pull/286))
- Enhance QEMU rootfs handling and update architecture configurations ([#281](https://github.com/rcore-os/tgoskits/pull/281))
- *(smoltcp)* restore dev version
- *(axbuild)* gate non-host dependencies
- Merge branch 'dev' into debug
- update package versions in Cargo.toml and Cargo.lock to 0.5.9; enhance board directory check in starry_dir function
