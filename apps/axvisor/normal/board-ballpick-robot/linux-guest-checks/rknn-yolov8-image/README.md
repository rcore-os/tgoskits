# Linux 客户机 NPU + YOLOv8 图片识别

## 用途

在 RK3588 Ubuntu 客户机中，通过直通 NPU 使用 YOLOv8 模型逐张处理图片，并在串口打印检测结果。完整流程是开发主机构建运行包、在板卡原生 Ubuntu 中部署、通过 AxVisor 启动直通客户机并运行脚本。板卡已有完整运行包时，可直接从 [在客户机中运行](#在客户机中运行) 开始。

## 编译运行包

本目录是独立完整的测试包，可以单独复制到其他位置或机器编译，不依赖TGOSKits其他目录。
工具链与输出目录均由包内脚本管理。

### 选择编译工具链

在开发主机进入 `tgoskits` 根目录，切换到推理包目录并执行构建脚本。

```bash
cd apps/axvisor/normal/board-ballpick-robot/linux-guest-checks/rknn-yolov8-image
./build.sh
```

构建需要 CMake 3.15 或更新版本。x86_64 开发主机默认优先使用已安装的 `aarch64-linux-gnu-gcc-11` 和 `aarch64-linux-gnu-g++-11`，否则使用 `aarch64-linux-gnu-gcc` 和 `aarch64-linux-gnu-g++`。AArch64 Linux 可用本机的 `gcc` 和 `g++`。构建成功后，终端打印 `Runtime package` 和产物路径。

使用自己的交叉编译器和sysroot：

```bash
CC=/path/to/aarch64-linux-gnu-gcc \
CXX=/path/to/aarch64-linux-gnu-g++ \
SYSROOT=/path/to/target-sysroot ./build.sh
```

编译环境应与客户机用户态兼容；例如较新系统编译的程序可能依赖旧客户机没有的GLIBC
版本。出现`GLIBC_x.y not found`时，用匹配客户机的sysroot重新构建，或在同版本板端Linux
原生编译，不应替换客户机系统libc。更换工具链时为CMake选择新的构建目录或清理旧构建缓存。

### 部署完整运行包

`build.sh` 将编译产物整理到包目录下的 `install/rknn-yolov8-image/`。板卡上的安装位置是 `/guest/axvisor/npu/rknn-yolov8-image/`。复制整个目录，保持以下相对布局。

```text
install/rknn-yolov8-image/
├── yolov8_demo.sh
├── rknn_yolov8_images
├── lib/
│   ├── librknnrt.so
│   └── librga.so
├── model/
│   ├── yolov8.rknn
│   └── coco_80_labels_list.txt
├── images/
│   └── picture1.jpg
├── licenses/
└── README.md
```

`yolov8_demo.sh` 按自身位置查找可执行文件、动态库、模型和标签。`images/picture1.jpg` 是仓库自带的测试输入。需要使用自选图片时，可在部署前将图片复制到运行包的 `images/`，或在运行时给脚本传入另一个图片目录。替换输入图片后直接重跑即可。

### 部署到捡球机器人平台

在开发主机另开一个终端，进入 `tgoskits` 根目录，连接板卡原生 Ubuntu 并保持会话。以下命令使用已配置的默认板卡服务。若需指定其他服务，部署和启动 AxVisor 时都使用同一组连接参数。

```bash
cargo xtask board connect --board-type BallPick-Robot
```

在板卡 Shell 执行 `ip -br addr` 查看 IP，保持连接直到部署完成。板卡释放后再启动 AxVisor。

`/guest/` 归 root 所有。先在编译推理包的终端从本包目录打包，再把文件传到板卡的 `/tmp`。将 `<板卡IP>` 和示例用户 `orangepi` 换成板卡原生 Ubuntu 的实际 SSH 地址及账号。

```bash
tar czf /tmp/rknn-yolov8-image.tar.gz -C install rknn-yolov8-image

ssh 'orangepi@<板卡IP>' 'cat > /tmp/rknn-yolov8-image.tar.gz' < /tmp/rknn-yolov8-image.tar.gz
```

在板卡原生 Linux 的串口终端中解包。如果板卡已有推理包，先备份原目录。

```sh
sudo mkdir -p /guest/axvisor/npu
sudo tar xzf /tmp/rknn-yolov8-image.tar.gz -C /guest/axvisor/npu
sudo chmod -R a+rX /guest/axvisor/npu/rknn-yolov8-image
cd /guest/axvisor/npu/rknn-yolov8-image
ls -l yolov8_demo.sh rknn_yolov8_images lib/ model/ images/
sync
```

对照上面的目录布局确认文件齐备后，执行 `rm /tmp/rknn-yolov8-image.tar.gz` 清理板卡上的上传文件。按 `Ctrl+A`，松开后按 `x` 释放板卡。

## 在客户机中运行

编译和部署完成后，按仓库中上一级的 [客户机启动说明](../README.md#启动) 进入 Ubuntu 客户机的 Linux Shell。

### 资源与权限

客户机中的 AxVisor 功能检查资源部署在`/guest/axvisor/`下，每个用例一个子目录。
将编译好的`install/rknn-yolov8-image/`整个目录放到`/guest/axvisor/npu/rknn-yolov8-image/`。
客户机和板卡原生 Ubuntu 共用根分区。部署时用 `sudo` 写入板卡目录，运行推理时所需权限由客户机的 NPU 设备权限决定。

### 推理命令

首次运行可以直接使用自带的 `images/picture1.jpg`。在 Ubuntu 客户机的 Linux Shell 中执行以下命令，运行默认图片并查看返回码。

```bash
cd /guest/axvisor/npu/rknn-yolov8-image
sudo ./yolov8_demo.sh
echo $?
```

将待识别的 JPG、JPEG、PNG 放在客户机可读的目录中，可用目录路径代替默认的 `images/`。路径中有空格时加引号。脚本只处理指定目录下的图片文件。

```bash
sudo ./yolov8_demo.sh /path/to/images
sudo ./yolov8_demo.sh "./my images"
```

默认使用配套YOLOv8n COCO 80类模型、NPU core 0、25%置信度阈值。调整阈值：

```bash
sudo env YOLO_MIN_CONFIDENCE=50 ./yolov8_demo.sh /path/to/images
```

运行需要客户机中的 RKNPU 驱动和 NPU 设备访问权限。RKNN 初始化失败时，按 [驱动检查](../README.md#linux-客户机-npu-驱动与设备信息测试) 核对绑定状态，再检查 `model/yolov8.rknn`、标签文件和 `lib/librknnrt.so` 是否来自同一套运行包。若某张图片解码失败，核对串口中的图片路径、文件权限和实际文件格式。

### 构建和运行入口

`build.sh` 在编译环境中运行，`yolov8_demo.sh` 在已经启动的 Ubuntu 客户机中运行。

| 入口 | 执行位置 | 功能 |
| --- | --- | --- |
| `build.sh` | 工作站或板端编译环境 | 编译并整理运行包 |
| `yolov8_demo.sh` | Linux客户机 | 读取模型和图片，调用 NPU 并输出推理结果 |

## 结果判定

模型初始化一次，图片按文件名顺序处理。输出格式如下（数值为示例）：

```text
========== NPU YOLOv8 Image Inference ==========
Model: .../model/yolov8.rknn
Input directory: .../images
Images: 2
Confidence: 25.0%
NPU core: 0

[1/2] .../images/picture1.jpg
Image size: 640 x 640
Detections: 1
ID  Class ID  Class            Confidence  Box (left, top, right, bottom)
1   0         person            75.00%    (1, 2, 30, 40)
NPU run call: 10.000 ms
Preprocess + inference + postprocess: 15.000 ms
Status: PASS

... remaining images ...

========== Test Summary ==========
Processed: 2
Passed: 2
Failed: 0
YOLO_IMAGE_LIST_SUCCESS
success
```

每张图片打印全部达到阈值且经 NMS 保留的检测，包含类别 ID、名称、置信度、检测框及耗时。`Detections: 0` 表示该图片已完成推理，检测结果按串口文本记录。
`NPU run call`是同步RKNN运行调用耗时，不是独立硬件性能指标。配套库可能额外输出模型
信息、图片解码信息或错误，不会将错误静默隐藏。

空目录、模型初始化失败、图片解码或推理失败均返回非零，不打印 `success`。单张图片失败
后继续处理其他图片，并计入最终失败数量。只有全部图片成功完成才打印 `success`。

## 源码与依赖

本包以仓库 `tests/benchmarks/starry/orangepi-5-plus-uvc-rknn/rknn-yolov8-image/` 中的第三方资源和公共工具代码为基础，按 Linux 客户机图片推理用途裁剪适配，保留独立的构建与部署目录。两份代码已有用途差异；更新通用错误修复、第三方库或模型时，提交者需检查并同步另一副本的适用部分，不能直接覆盖整个目录。来源对照提交、上游版本记录边界与同步责任见源码目录的 `THIRD_PARTY_NOTICES.md`；安装后的文件位于运行包 `licenses/THIRD_PARTY_NOTICES.md`。

| 内容 | 作用 |
| --- | --- |
| `src/main.cc` | 图片遍历、模型生命周期、逐图调用、英文结果和汇总 |
| `src/rknpu2/yolov8.cc`、`src/postprocess.*` | RKNN推理调用与YOLO后处理 |
| `utils/` | 图片读取、解码、缩放与补边等处理 |
| `3rdparty/` | 配套RKNN/RGA头文件和AArch64库、JPEG及STB依赖 |
| `model/` | 配套RK3588 YOLOv8模型及80类标签 |
| `CMakeLists.txt`、`build.sh` | 编译、依赖链接及整理运行包 |
| `yolov8_demo.sh` | 客户机入口，配置运行库路径并启动图片识别 |
| `images/` | 可替换的演示图片 |

上述源码、头文件、库、模型、图片和许可文件均随包提供，构建只使用包内路径。
没有指向其他用例的软链接，也不需要旧example目录。包不包含摄像头、视频流或预设答案
比较程序。独立构建仍需要系统安装编译器、CMake等开发工具；不将编译器和Linux内核打入测试包。
