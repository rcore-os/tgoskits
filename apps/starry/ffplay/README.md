# ffplay Wayland 集成测试！

在 StarryOS 上运行 Weston (DRM backend + GL/llvmpipe 渲染器) 作为 Wayland
compositor，然后通过 ffplay (SDL2 Wayland 输出) 播放测试视频，验证从内核
DRM 到 Mesa 用户态再到 Wayland 协议的全链路连通性。

## 验证范围

`test_ffplay.sh` 验证 Weston DRM/GL 合成、Mesa llvmpipe 和 ffplay 的 SDL Wayland 视频输出。
QEMU 配置不提供音频设备，本用例不验证音频播放。

## 内核需求

- `/dev/dri/card0` — DRM 设备（CREATE_DUMB、MAP_DUMB、ADDFB2、GETCAP）、
  PRIME dma-buf 导出/导入（HANDLE_TO_FD / FD_TO_HANDLE）
- `/dev/fb0` — framebuffer 设备
- `/dev/input/event*` — evdev 输入
- `memfd_create` + seal 支持
- AF_UNIX SCM_RIGHTS 文件描述符传递
- sysfs 设备枚举

## 关于 GL 渲染

Weston compositor 使用 `--renderer=gl` 启动，通过 llvmpipe GL 渲染器运行，
验证 Mesa 库、DRI 驱动、DRM 接口（GETCAP/PRIME/CREATE_DUMB/ADDFB2）在内核
和用户空间均正常工作。

ffplay 的 SDL2 Wayland 后端通过 `LIBGL_ALWAYS_SOFTWARE=1` 强制软件渲染，
`LD_BIND_NOW=1` 修复 musl + SDL2 退出时 PLT 解析失败。

## 测试流程

`test_ffplay.sh` 启动 Weston 并等待 Wayland socket，再用 ffplay 播放短视频。
ffplay 必须解码多帧并在片尾正常退出。Weston 注册扫描输出帧缓冲失败、播放超时或非零退出都判失败。

失败时自动 dump：Weston 日志最后 30 行 + Weston stderr + ffplay stderr。

## 构建与运行

```bash
cargo xtask starry app qemu -t ffplay --arch x86_64
```

这会依次：
- 构建 StarryOS 内核（含 DRM display + PRIME dma-buf 支持）
- 运行 `prebuild.sh`：按 Alpine 包安装结果注入 Weston、Mesa 和 ffplay；需要时扩容本次运行的 rootfs 副本，不修改共享镜像；用宿主 `ffmpeg` 生成 320×180 测试视频
- 启动 QEMU（virtio-gpu-pci 320×180，VNC :0，4 核 2G，UEFI 启动）
- 等待测试结果（Weston socket 等待上限 300 秒，ffplay 播放上限 60 秒）

`qemu-x86_64.toml` 选择 320×180：320 对齐 DRM 的 CVT 水平像素粒度和 GBM 行距，满足当前 virtio-gpu 2D 扫描输出对紧密行距的要求。

## 查看画面

QEMU 使用 VNC 输出，连接查看：

```bash
vncviewer localhost:5900
```

## 依赖的 Alpine 包

`prebuild.sh` 保留基础镜像的 Alpine 版本，默认从 Alpine 官方 CDN 下载，可用 `STARRY_APK_MIRROR` 指定镜像。Mesa 驱动别名保留为符号链接。

| 包 | 用途 |
|---|---|
| weston（含 kiosk-shell）和 weston-backend-drm | Wayland compositor + DRM 后端 |
| mesa-gbm | GBM 缓冲区管理（drm-backend 需要） |
| mesa-egl / mesa-gl / mesa-gles / mesa-dri-gallium | EGL、GL、GLES 和 llvmpipe 驱动 |
| libinput | 输入设备抽象 |
| libxkbcommon + xkeyboard-config | 键盘映射编译 |
| pixman | 软件渲染引擎 |
| ffplay + sdl2 | 带 SDL2 Wayland 后端的媒体播放器 |
