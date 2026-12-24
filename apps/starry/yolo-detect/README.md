# yolo-detect —— StarryOS 上的 YOLO11n 检测节点（ncnn，单文件静态）

> 适配记录（兼容问题清单 39 条、张量契约）在同一 PR 的 [`../ros2-yolo-notes/`](../ros2-yolo-notes/)（文中 `清单 N` 指其中 `compat-issues.md` 第 N 条）；项目总结、端到端演示与实验日志在交付文档仓，链接见 PR 说明与进度 Issue。

方向二（AI 推理模型移植）M3 的第一条证据：**检测结果在 StarryOS 上可观测、可重复**。
一张 810×1080 的 `bus.jpg` 在 QEMU 里跑出与宿主逐位一致的 5 个目标（1 bus + 4 person）。

## 为什么是 ncnn，而不是 §3.3 原计划的 onnxruntime

先按原计划取了 Debian 的 `libonnxruntime1.27_1.27.0+dfsg-1_riscv64.deb`，解析结果如下（清单第 22 条）：

| 项 | 实测 |
|---|---|
| `NEEDED` | `libonnx.so.1` / `libprotobuf.so.32` / `libre2.so.11` / 4 × `libabsl_*.so.20260107` / `libstdc++` / `libm` / `libgcc_s` / `libc` / `ld-linux-riscv64-lp64d.so.1` |
| 最低 glibc | **GLIBC_2.38**（宿主交叉 sysroot 只有 2.35） |
| 最低 libstdc++ | **GLIBCXX_3.4.34** |

要在 StarryOS 上用它，就得把 Debian trixie 的 glibc 2.38 loader 与十几个 SO 一起塞进 bundle —— 与 `ros2-minimal` / `ros2-crossproc` 已验证的「单文件静态」形态相反，多出 `ld.so.cache`、`/proc/self`、`ifunc` 解析一串新的不确定项。

ncnn 用 zig c++ 直接编成 **1.42 MB 静态 riscv64-musl 单文件**（`readelf -d` 无 `NEEDED`），形态与 ROS2 节点一致，于是改走这条。

## 链路（与同仓 `../ros2-yolo-notes/tensor-contract.md` 一一对应）

```text
PPM(810x1080) → letterbox(scale 0.2963, pad 40,0, 填充 114) → RGB /255 → NCHW
  → ncnn yolo11n_320 → out0 [2100, 84] → conf 0.25 → 全局 NMS IoU 0.45
  → 去 letterbox → 原图像素坐标
```

* 输入是 **P6 PPM**，不是 JPEG：目标侧没有 JPEG 解码器，验帧由 `工作/scripts/gen_ppm.py` 在宿主侧生成。
* `letterbox` 与 `resize_bilinear` 是手写的（C 版 cv2.INTER_LINEAR：半像素中心 + round-half-up），与 `onnx_infer.py` 的 cv2 实现对照见清单第 25 条的消融。
* 输出轴序两种都处理（`w==2100 && h>4` 走行主序，`h==2100 && w>4` 走列主序），pnnx 转换后实际是前者。
* NMS 是**全局**的，不按类别分组 —— 与 numpy 基线一致，多类重叠时可能互相压制（契约里已登记为已知简化）。

## 构建

模型转换（宿主，一次）：

```bash
pip install pnnx
pnnx yolo11n_320.onnx "inputshape=[1,3,320,320]"    # → yolo11n_320.ncnn.param / .bin
```

ncnn 静态库（riscv64，zig 0.15.1 + cmake + ninja，约 6 分钟）：

```bash
cmake -G Ninja ../ncnn-master -DCMAKE_TOOLCHAIN_FILE=../tools/riscv64-zig.toolchain.cmake \
  -DCMAKE_BUILD_TYPE=Release -DNCNN_VULKAN=OFF -DNCNN_OPENMP=OFF -DNCNN_BUILD_TOOLS=OFF \
  -DNCNN_BUILD_EXAMPLES=OFF -DNCNN_BUILD_BENCHMARK=OFF -DNCNN_BUILD_TESTS=OFF \
  -DNCNN_PIXEL=OFF -DNCNN_STRING=ON -DNCNN_RVV=OFF
ninja -j10          # → src/libncnn.a (51 MB)
```

节点（同一份 `main.cpp` 编两次）：

```bash
# 宿主 x86：数值对照
g++ -O2 -std=c++11 -o yolo_x86 main.cpp -I<ncnn>/src -I<build-x86>/src <build-x86>/src/libncnn.a -lpthread -lm

# 目标 riscv64：交付二进制
zig c++ -target riscv64-linux-musl -O2 -std=c++17 -o yolo main.cpp \
  -I<ncnn>/src -I<build-riscv64>/src <build-riscv64>/src/libncnn.a -lpthread -lm
riscv64-linux-gnu-strip -o yolo yolo   # 26 MB → 1.42 MB
```

`prebuild.sh` 会先 `readelf -d | grep NEEDED` 拦住动态链接版本（动态版在目标上的失败方式比这条断言难看得多）。

## 判据

`validate-yolo.sh` 用 `grep -c` 数，不看人眼，只有 POSIX sh + grep + cmp（rootfs 是 busybox ash，没有进程替换、不用 awk 浮点）：

| 检查 | 期望 |
|---|---|
| `DET` 行数 | 5 |
| `DET cls=5` 行数 | 1（bus） |
| 两次同图运行的 `DET` 行 | `cmp` 完全一致（可重复性） |

交付级判据仍是 xtask 收尾：`done (NN s)` + `docker run` 退出码 0（清单第 21 条的教训）。

## 实测（2026-12-01）

| 平台 | 预处理 | 模型加载 | 推理 | 后处理 | 端到端 | 结论 |
|---|---:|---:|---:|---:|---:|---|
| 宿主 x86_64（同一份 main.cpp，单线程） | 1.17 ms | 20.5 ms | 44.6 ms | 0.16 ms | 66 ms | 5 个目标，与 riscv 逐位一致 |
| 宿主 `qemu-riscv64`（user mode） | 14.5 ms | 105.5 ms | 3548.5 ms | 3.4 ms | 3672 ms | 同上 |
| **StarryOS QEMU（`-cpu rv64`, 768M）** | 30.3 ms | **2483 ms** | **5660 ms** | 9.4 ms | **8182 ms** | `YOLO_TEST_PASSED`，两次结果一致 |

* StarryOS 侧 `load=2483 ms` 包含 ncnn 的 ruapu 探测（35 次故意 SIGILL，清单第 24 条）与 5.3 MB 权重读取。
* 推理 5.7 s 是**纯标量单线程**的结果：QEMU 无 V 扩展，`NCNN_RVV=OFF`。这个数字是「链路成立」的证据，不是性能承诺；真板子上（RVV 或多线程）会差一到两个数量级。
* 数值：StarryOS 与宿主 `qemu-riscv64`、x86 三处的 `DET` 行**逐字节相同**（同一编译产物、同一浮点路径）。

## 运行

```bash
cd ~/tgoskits
docker run --rm --cpus=10 \
  -v "$HOME/tgoskits:/workspace" -v "$HOME/tgosimages-cache:/tgosimages" \
  -v "$HOME/tgoskits/apps/starry/yolo-detect/container-run.sh:/run-app.sh" -w /workspace \
  ghcr.io/rcore-os/tgoskits-container:latest sh /run-app.sh
```

容器侧三件事与 `ros2-crossproc` 相同（`CARGO_HOME=/opt/cargo`、USTC 稀疏镜像、`TGOS_IMAGE_DOWNLOAD_DIR` 持久目录，清单 19/20）。

## 已知限制

1. **单线程标量**：`net.opt.num_threads = 1`，`NCNN_RVV=OFF`。多线程要等 StarryOS 上的对称多核与 RVV 支持。
2. **PPM 输入**：还没接相机话题；M4 需要把 `1D` 的图像话题转成同样的 RGB 缓冲。
3. **全局 NMS**：多类重叠时会互相压制，等有真实多类场景再按类分组。
4. **ruapu 日志噪声**：35 行 `user exception`，功能无影响（清单 24）。
