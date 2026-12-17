---
sidebar_position: 2
sidebar_label: "SG2002 部署指南"
title: "AKA-00 SG2002 网球机器人 StarryOS 部署指南"
---

# 在 AKA-00 SG2002 上部署 StarryOS 并测试捡球

第一次拿到车，先让它在不动车轮的情况下认出一颗网球，再试着让它开过去把球夹起来。这样即使最后没有捡到球，也能分清该检查画面、底盘还是机械臂。

本文使用 x86-64 Ubuntu 开发机、SG2002 车板和能启动厂商 Linux 的双分区 SD 卡。编译在 Docker 容器里完成，读卡器和串口交给开发机操作。使用虚拟机时，把读卡器接入 Ubuntu，串口可以留在宿主机。每段命令前都标出了执行位置。遇到报错先查第 8 节，别接着执行下一段。

## 1. 认识硬件

SG2002 从 USB 摄像头取图，用 TPU 识别网球，再通过两路串口分别控制底盘和机械臂。先断电核对接口，特别留意调试串口和底盘串口的区别。

| 接口 | 用途 | 本文采用的接法 |
| --- | --- | --- |
| UART0 | 看启动日志、输入命令 | USB 转 TTL，115200 波特，8 数据位，无校验，1 停止位，无流控 |
| UART1 | ESP32-C3 底盘 | A19 发、A18 收，对应 `/dev/ttyS1` |
| UART2 | 总线舵机 | A28 发、A29 收，对应 `/dev/ttyS2` |
| USB Host | 摄像头 | StarryOS 下检查 `/dev/cvi-usb-camera0` |
| 片上 TPU | 执行模型推理 | 检查 `/dev/cvi-tpu0` |

转接器 TX 接主板 RX，RX 接 TX，GND 接 GND。确认串口电平匹配，小车自行供电时不要接转接器 VCC。打开串口终端，在设备列表中选择插入转接器后新增的端口。上电能读到 U-Boot 日志就说明接收方向通了，能按键打断倒计时才说明发送方向也通了。

本文使用的 `akars` 默认把底盘接在 `/dev/ttyS3`。如果你的接线与表格一致，第 6 节要保留 `--motor /dev/ttyS1`。若载板不同，先按原理图核对串口和引脚复用。

## 2. 准备开发环境

建议把两个仓库放在同一个工作目录。容器退出后，源代码和编译产物会保留在 Ubuntu 上。

### 2.1 获取源码

在 Ubuntu 终端执行下面的命令。已有 Docker 的电脑可以跳过安装，先确认 `sudo docker version` 能同时列出客户端和服务端。

```bash
sudo apt update
sudo apt install -y git docker.io u-boot-tools openssh-client python3 xz-utils
sudo systemctl start docker
sudo docker version
```

接下来在一个空目录中下载源码。TGOSKits 提供系统和固定图片测试，[akars](https://github.com/BattiestStone4/akars/tree/fc15c583849a84126a24660e97e983fbf327ff69) 提供摄像头、遥控和抓取程序。固定后者的版本，便于核对第 6 节的参数和行为。

```bash
mkdir -p "$HOME/aka00-work"
cd "$HOME/aka00-work"
git clone --branch dev https://github.com/rcore-os/tgoskits.git
git clone https://github.com/BattiestStone4/akars.git
git -C akars checkout --detach fc15c583849a84126a24660e97e983fbf327ff69
git -C tgoskits rev-parse HEAD
```

记下最后输出的提交号。如果已在本机修改过代码，请使用另一个空目录，保留原有工作区。

### 2.2 进入容器

在 Ubuntu 运行下列命令。`/work` 对应刚才的工作目录，每次重新进入容器都从 `/work/tgoskits` 开始。

```bash
cd "$HOME/aka00-work"
sudo docker pull ghcr.io/rcore-os/tgoskits-container:latest
sudo docker run --rm -it -v "$PWD:/work" -w /work/tgoskits \
  ghcr.io/rcore-os/tgoskits-container:latest bash
```

在容器里执行 `pwd` 和 `rustc -V`。如果是第一次使用 StarryOS，可以先用 QEMU 检查 RISC-V 编译环境。已有成功构建记录时直接进入第 3 节。

```bash
cargo starry rootfs --arch riscv64
cargo starry qemu --arch riscv64
```

出现模拟系统的 Shell 后，在**模拟系统内**执行 `poweroff` 退出。回到容器后再次确认 `pwd`。QEMU 能启动只说明基础环境可用，摄像头和无线网卡还要上板验证。

## 3. 编译内核和用户程序

这里分三步。先编译启动用的内核，再准备一套带图片和标准答案的推理测试，最后编译控制小车的程序。三步都在同一个容器中完成。

### 3.1 编译车板内核

在容器中使用车板预设，它包含无线网卡和 USB 摄像头所需的驱动。内核文件和设备树的路径分别由构建结果和 `os/StarryOS/configs/board/aka-00-sg2002-board.toml` 确定。

```bash
cd /work/tgoskits
cargo xtask starry build --preset aka-00-sg2002
ls -lh target/riscv64gc-unknown-none-elf/release/starryos.uimg
ls -lh os/StarryOS/configs/board/aka-00-sg2002.dtb
```

两个文件都要存在。第 4 节会在 Ubuntu 用 `mkimage` 检查镜像，设备树要和这次构建一起复制。

### 3.2 准备推理测试

继续在容器内执行。第一次运行 `setup.sh` 会下载并校验交叉编译工具链和 TPU SDK，需要等它执行完再编译。

```bash
cd /work/tgoskits
benchmarks/starry/aka00-tennis-yolo/scripts/setup.sh
benchmarks/starry/aka00-tennis-yolo/build-validator.sh
APP=/work/tgoskits/benchmarks/starry/aka00-tennis-yolo/install/sg2002_riscv64_musl/akars_tennis
ls "$APP"
```

输出中应有 `run.sh`、`akars-tennis-validator`、`model`、`validation` 和 `lib`。重新执行 `build-validator.sh` 会重建这个目录，所以把复制 `akars` 的操作放在最后。

### 3.3 编译小车程序

下面按板端有 `/lib/ld-musl-riscv64.so.1` 的根文件系统编译。这个文件负责启动动态链接程序，第 4 节会核对它。为避免切换仓库后重新下载 Rust，先记下容器当前使用的工具链。

```bash
cd /work/tgoskits
export RUSTUP_TOOLCHAIN="$(rustup show active-toolchain | awk '{print $1}')"
cd /work/akars
scripts/setup.sh
RUSTFLAGS="-C target-feature=-crt-static -C link-arg=-Wl,--dynamic-linker=/lib/ld-musl-riscv64.so.1" \
  AKARS_LINK_SG2002=1 scripts/build.sh --locked --bin akars
install -m 755 target/riscv64gc-unknown-linux-musl/release/akars "$APP/akars"
readelf -l "$APP/akars" | grep interpreter
```

确认输出的路径与上面一致，输入 `exit` 退出容器。后面所有写卡、生成密钥和上传文件的命令都在 Ubuntu 里执行。

## 4. 准备 SD 卡

已能正常启动厂商 Linux 的原卡可以直接用。第一分区是 FAT，存放引导文件。第二分区是 ext4，存放系统和应用。开发机只向 FAT 分区复制文件。

### 4.1 备份和检查底包

断电取卡，插入读卡器。在 Ubuntu 打开“磁盘”，按容量和型号选中整张 SD 卡，卸载其分区，在磁盘菜单选择“创建磁盘映像”，把备份保存在电脑上。确认备份完成后再改卡。

使用空卡时，可从 [AKA-00 发布页](https://github.com/chenlongos/AKA-00/releases) 选择匹配车板的整卡镜像。若下载的是 `.img.xz`，在 Ubuntu 中按提示输入压缩包的完整路径，不要加引号。

```bash
read -r -p '压缩包路径: ' archive
xz -dk -- "$archive" && md5sum "${archive%.xz}"
```

与发布页对应的 `.img.md5` 核对解压后的摘要，再用“磁盘”里的“恢复磁盘映像”写入 `.img`。这一步会覆盖整张目标卡。确认目标是读卡器，恢复后先试一次厂商启动。保留匹配车板的 `fip.bin` 和 `boot.sd`，不要按文件大小猜测引导固件是否通用。

### 4.2 复制启动文件

在 Ubuntu 文件管理器打开卡的 FAT 分区，按 Ctrl+L 复制目录路径。回到终端检查 FIT 镜像，`Load Address` 和 `Entry Point` 应为 `0x80200000`。

```bash
cd "$HOME/aka00-work/tgoskits"
image=target/riscv64gc-unknown-none-elf/release/starryos.uimg
mkimage -l "$image"
read -r -p 'FAT 分区挂载目录: ' fat
findmnt -T "$fat"
ls "$fat"
```

确认文件系统是 `vfat`，能看到 `fip.bin`。下面的命令把旧文件留在卡上，并把配网示例一起带过去，这样首次联网前无需 SSH。

```bash
if mountpoint -q "$fat" && [ -f "$fat/fip.bin" ]; then
  cp --backup=numbered "$image" os/StarryOS/configs/board/aka-00-sg2002.dtb \
    docs/docs/runtime/proj4/assets/starry_wifi.py "$fat/" &&
  sync && ls -lh "$fat"/{starryos.uimg,aka-00-sg2002.dtb,starry_wifi.py}
else
  echo '请重新核对 FAT 分区挂载目录'
fi
```

确认三个文件都在，安全弹出读卡器，断电插回 SD 卡。

### 4.3 首次启动先准备好配网脚本

让小车自动进入厂商 Linux，通过串口登录具有管理权限的账号。先确认它和接下来要启动的 StarryOS 共用第二分区。

```sh
awk '$2 == "/" || $1 == "/dev/mmcblk0p1"' /proc/mounts
ls -l /lib/ld-musl-riscv64.so.1
command -v python3
command -v sshd
```

根目录应对应 `/dev/mmcblk0p2`。下面只在第一分区还没有挂载时临时挂载它。若根分区不同或缺少依赖，先按第 8 节处理。

```sh
bootdir=$(awk '$1 == "/dev/mmcblk0p1" {print $2; exit}' /proc/mounts)
if [ -z "$bootdir" ]; then
  bootdir=/mnt/aka-boot
  mkdir -p "$bootdir" && mount -o ro /dev/mmcblk0p1 "$bootdir"
fi
mkdir -p /root
cp "$bootdir/starry_wifi.py" /root/starry_wifi.py && sync
python3 /root/starry_wifi.py --help
```

看到 `--prompt` 和 `--check` 后执行 `reboot`。盯住串口，在 U-Boot 倒计时期间按空格，停在 `soph#` 或对应的引导提示符。

## 5. 启动 StarryOS 并联网

第一次调试保留串口连接。即使配网失败，也能从串口看到驱动报错、查询地址和检查 SSH 服务。

### 5.1 从 U-Boot 启动

在串口的 **U-Boot 提示符**逐行输入。每行都等提示符重新出现再发下一行。第一条和第三条都应显示读取的字节数，`iminfo` 应显示校验通过。

```text
load mmc 0:1 0x82200000 starryos.uimg
iminfo 0x82200000
load mmc 0:1 0x83000000 aka-00-sg2002.dtb
fdt addr 0x83000000
fdt resize 0x1000
```

接下来给本次启动准备随机数据，供无线认证等操作使用。另开 **Ubuntu 终端**，执行下面一行，让电脑生成完整的 U-Boot 命令。

```bash
python3 -c 'import secrets; print("fdt set /chosen rng-seed [" + secrets.token_bytes(32).hex(" ") + "]")'
```

把输出中从 `fdt set` 到右方括号的整行复制到 U-Boot 执行。每次启动重新生成，不把这行输出贴入公开日志。没有报错就直接引导，重新加载设备树会丢掉刚才的设置。

```text
bootm 0x82200000 - 0x83000000
```

留意 `Boot entropy source: FDT /chosen/rng-seed` 和 StarryOS 启动日志。进入**板端 Shell** 后执行下面的命令，确认能看到单独一行 `SHELL_READY`，再核对系统版本和根分区。

```sh
echo SHELL_READY
cat /proc/sys/kernel/osrelease
cat /proc/mounts
ls -l /root/starry_wifi.py
```

FIT 头里显示 `OS: Linux` 也可能启动了 StarryOS。以实际内核日志为准。本流程没有保存 U-Boot 环境，下次上电仍要重复本节。

### 5.2 连接自己的无线网络

让开发机和小车使用同一个允许设备互访的 2.4 GHz WPA2 个人网络，开启 DHCP 自动分配地址。手机热点可开启兼容模式。先在板端执行 `ip -4 addr show dev wlan0`。如果已经获得当前网络的有效地址，直接去第 5.3 节。

首次接入时，在**板端串口**运行下面的命令。看到 `SSID` 后输入网络名称，按回车。接着输入密码，输入时屏幕不显示字符。脚本只在本次运行中使用这些信息。

```sh
python3 /root/starry_wifi.py --prompt
```

如果厂商系统已经把网络保存在 `/etc/wpa_supplicant.conf`，也可以改用下面这组命令。输入网络名称时保留大小写和空格。`--check` 只检查配置能否读取，成功后才会提交连接请求。

```sh
printf '已保存的网络名称: '
IFS= read -r ssid
python3 /root/starry_wifi.py --ssid "$ssid" --check &&
python3 /root/starry_wifi.py --ssid "$ssid"
```

两种方式选一种即可。`SAVED_WPA2_WEXT_ACCEPTED` 表示内核接受了无线配置。等几秒再在板端查询地址。

```sh
ip -4 addr show dev wlan0
```

记下 `inet` 后、斜杠前的地址，后面称为“主板地址”。在热点的已连接设备列表里核对它。每次重连都重新查询，不要照抄上一次的地址。已有 `wifi_switch` 的系统也可参考仓库的 [无线切换示例](https://github.com/rcore-os/tgoskits/blob/dev/tools/sg2002-wifi/WIFI_SWITCH_DEMO.md)。

### 5.3 配对 SSH 公钥

以下步骤适用于装有 OpenSSH 的根文件系统。先在 **Ubuntu** 生成一对专用密钥。已有同名密钥时直接读取公钥，私钥留在电脑上。

```bash
mkdir -p "$HOME/.ssh"
chmod 700 "$HOME/.ssh"
key="$HOME/.ssh/aka00_ed25519"
test -f "$key" || ssh-keygen -t ed25519 -f "$key" -C aka00
cat "$key.pub"
```

复制输出中从 `ssh-ed25519` 开始的完整一行。在**板端串口**先执行下面两行，看到输入提示后单独粘贴公钥并回车。

```sh
printf '请粘贴开发机公钥: '
IFS= read -r pub
```

继续在板端保存这条公钥。首次启动时如果系统缺少主机密钥，`ssh-keygen -A` 会生成缺少的文件。记下最后输出的主机指纹，用于第一次登录时比对。

```sh
umask 077
mkdir -p /root/.ssh
chmod 700 /root/.ssh
auth=/root/.ssh/authorized_keys
touch "$auth" && chmod 600 "$auth"
case "$pub" in
  ssh-ed25519\ *) grep -qxF "$pub" "$auth" || printf '%s\n' "$pub" >> "$auth" ;;
  *) echo '公钥格式不完整，请重新输入' ;;
esac
sync
ssh-keygen -A
ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
ps | grep '[s]shd'
```

如果已有可登录的 SSH 服务，直接使用它的端口。没有服务时，在**板端**输入刚才查到的主板地址，以下命令临时启动仅接受公钥的 OpenSSH 服务，端口为 `2222`。只在可信局域网使用，重启后需重新启动服务。

```sh
printf '主板地址: '
IFS= read -r board
start_ssh() {
  /sbin/sshd "$@" -f /dev/null -p 2222 -h /etc/ssh/ssh_host_ed25519_key \
    -o ListenAddress="$board" -o PermitRootLogin=prohibit-password \
    -o AuthenticationMethods=publickey -o DisableForwarding=yes \
    -o PidFile=/tmp/aka-sshd.pid
}
start_ssh -t && start_ssh
```

回到 **Ubuntu**，输入主板地址和实际端口。首次连接时，确认显示的 ED25519 指纹与串口一致后再输入 `yes`。保留这个终端，第 5.4 节会继续使用这里的变量。

```bash
read -r -p '主板地址: ' board
read -r -p 'SSH 端口: ' port
remote="root@$board"
opts=(-i "$HOME/.ssh/aka00_ed25519" -o IdentitiesOnly=yes -p "$port")
ssh "${opts[@]}" "$remote" 'cat /proc/sys/kernel/osrelease; df -h /'
```

能看到板端版本和根分区剩余空间，说明登录成功。若 Ubuntu 在虚拟机中，SSH 使用的是运行这条命令的 Ubuntu 里的密钥。

### 5.4 上传应用

在上一步的 **Ubuntu 终端**执行。先看本地目录大小，确认板端空间足够。如果板上已有同名目录，先把原目录备份到其他位置。

```bash
cd "$HOME/aka00-work/tgoskits/benchmarks/starry/aka00-tennis-yolo/install/sg2002_riscv64_musl"
du -sh akars_tennis
ls akars_tennis/akars akars_tennis/run.sh
```

用 `tar` 通过 SSH 传整个目录，保留程序的执行权限。这个方法不需要板端安装 SFTP 服务。

```bash
set -o pipefail
tar -cf - akars_tennis | ssh "${opts[@]}" "$remote" 'cd / && tar -xf - && sync && ls -l /akars_tennis'
```

看到 `akars`、`run.sh` 和第 3.2 节列出的文件后，执行 `ssh "${opts[@]}" "$remote"` 进入板端。下一节的命令都在板端执行。

## 6. 从识别网球到捡球

先保持底盘和机械臂停止，关闭其他占用摄像头或控制串口的程序。前两步只验证图像，后两步会驱动实物。

### 6.1 用三张固定图片检查 TPU

先检查设备，再运行随应用一起上传的脚本。它会用同一个模型处理三张图片，并把结果和预期值比较。

```sh
cd /akars_tennis
ls -l /dev/cvi-tpu0 && ./run.sh
```

依次看到 `AKARS_TENNIS_VALIDATE_PASS images=3` 和 `STARRY_AKA00_TENNIS_DETECT_OK` 就可以测试摄像头。这里用的是随包图片，镜头前还不用放球。

### 6.2 看看摄像头拍到了什么

把一颗网球放到镜头视野内，尽量让球完整出现在画面中。下面先拍一张，再对刚拍的图片运行推理。重新登录后需要再次设置库路径。

```sh
cd /akars_tennis
export LD_LIBRARY_PATH="$PWD/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
ls -l /dev/cvi-usb-camera0
./akars capture capture.jpg &&
./akars detect model/yolov8n_tennis_v2.cvimodel capture.jpg --out detect_out.jpg
```

在刚才的 Ubuntu 终端退出 SSH，执行下列命令取回标注图。确认方框确实落在网球上，再登录板端。若识别数为零，先看原图的亮度和取景。

```bash
ssh "${opts[@]}" "$remote" 'cat /akars_tennis/detect_out.jpg' > detect_out.jpg
xdg-open detect_out.jpg
ssh "${opts[@]}" "$remote"
```

### 6.3 试一下底盘和夹爪

先架空车轮，让夹爪空载，确认关节活动范围内没有障碍。只在可信且隔离的测试网络上运行遥控服务，同一网络中能访问该端口的设备都可能控制小车。

```sh
cd /akars_tennis
export LD_LIBRARY_PATH="$PWD/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
./akars serve --listen 0.0.0.0:8080 --motor /dev/ttyS1 --arm /dev/ttyS2
```

在电脑浏览器的地址栏依次输入 `http://`、主板地址和 `:8080`。短按前进后停车，核对左右轮方向和停止响应。再试夹爪开合和空载回位。若大臂回不来，先停在这里查第 8.4 节。测试结束先停车，再在板端按 Ctrl+C 退出服务。

### 6.4 做一次地面捡球测试

把车放在平整空地上，在正前方约半米处放一颗球，确保画面里能看到完整的球。启动程序时机械臂会先进入准备姿态，丢球时小车可能原地转动。留出转向和后退空间，保持电源开关触手可及。

```sh
cd /akars_tennis
export LD_LIBRARY_PATH="$PWD/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
./akars model/yolov8n_tennis_v2.cvimodel --motor /dev/ttyS1 --arm /dev/ttyS2 --frames 15
```

先观察小车能否向球修正方向、靠近并停稳。`--frames 15` 限制处理帧数，不能限制行驶距离，也不会禁用抓取。若到帧数上限时球还很远，先停车、调整起点，再做下一轮。

如何判断捡球成功？观察球是否从地面被夹住并抬离地面。只看到小车停下、夹爪闭合，或把球事先放进爪内，都不足以判定通过。

本版本的 [抓取逻辑](https://github.com/BattiestStone4/akars/blob/fc15c583849a84126a24660e97e983fbf327ff69/src/robot.rs#L217-L254) 会在抓取后等待并原地松爪。若想单独检查放球，可在停车状态下用遥控页让夹爪在容器上方松开。这个版本尚未实现自动找桶。

## 7. 记录一次测试

复现问题时，先记录两份源码的提交号、车板型号、串口接法和本轮执行的命令。把“固定图片通过、实景框住球、底盘靠近、球离地”分别记下，注明第一次没达到预期的步骤。这样下次更换固件或模型后可以从同一条件开始对照。

画面卡顿时，保留同一轮的 `[FPS]` 和 `[time]` 输出，比较采集与推理各花了多少时间。分享日志前删去网络名称、地址、密钥和启动随机数据。

## 8. 故障速查

先记录完整报错和执行过的命令，再只改一个变量。表中“检查”应在出现该现象的同一端执行。

| 现象 | 检查 | 处理 |
| --- | --- | --- |
| Docker 没有权限或找不到服务 | sudo docker version | 启动 Docker。若当前用户未加入 docker 组，继续使用 sudo docker。 |
| 构建找不到 target 或 Rust 版本不对 | rustup show active-toolchain | 在容器内执行 rustup target add riscv64gc-unknown-none-elf，避免混用主机工具链。 |
| 内核只有 bin，没有 starryos.uimg | 检查 target/riscv64gc-unknown-none-elf/release | 确认使用 cargo xtask starry build --preset aka-00-sg2002，并检查 mkimage -l 输出。 |
| U-Boot 报找不到文件 | 检查 load 返回值 | 确认 mmc 编号和 FAT 分区。设备树必须是 aka-00-sg2002.dtb。 |
| fdt set 提示没有 FDT 地址 | 检查 fdt addr 0x83000000 | 重新加载设备树、设置地址和大小，再设置 rng-seed。 |
| 启动后出现 EntropyUnavailable | 检查启动日志和 rng-seed 步骤 | 重新上电并生成新的 32 字节种子。不要公开种子。 |
| 启动后又回到厂商系统 | 检查是否打断 U-Boot 倒计时 | 重新执行第 5.1 节。本文没有保存 U-Boot 环境变量。 |
| 串口乱码或没有输出 | 检查端口、电平、115200 8N1、TX/RX | 断电后核对线序，GND 共地，转接器 VCC 不接车。 |
| wpa_cli 报控制套接字不存在 | 执行 wpa_cli -i wlan0 ping | 不要继续使用 add_network。使用 starry_wifi.py --prompt，或先保存 WPA2 配置。 |
| 无线已接受但没有 IPv4 | 执行 ip -4 addr show dev wlan0 | 等待 DHCP 后再次查询。确认网络允许设备互访，不要使用旧地址。 |
| SSH 连接超时 | 检查板端地址、端口和 ps | grep '[s]shd' | 在同一网络查询新地址，确认服务端口和热点的客户端隔离设置。 |
| SSH 报主机指纹冲突 | 核对 ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | 确认换卡后再删除本机旧记录，不要跳过指纹核验。 |
| SFTP 不可用 | SSH 可登录但传输失败 | 使用第 5.4 节的 tar 管道，保留执行权限。 |
| /dev/cvi-tpu0 不存在 | ls -l /dev/cvi-tpu0 /dev/cvi-usb-camera0 | 检查摄像头和 SG2002 预设。 |
| 推理程序找不到共享库 | 检查 LD_LIBRARY_PATH 和 /akars_tennis/lib | 在应用目录设置库路径，补齐测试包的库，不要覆盖系统 /lib。 |
| 相机打不开或画面全黑 | 检查 USB Host 和 akars capture 输出 | 关闭占用摄像头的程序，重新插紧 USB，再看单帧。 |
| 底盘或机械臂无响应 | 检查 /dev/ttyS1、/dev/ttyS2 和线序 | 确认没有程序占用串口，并显式传入 --motor、--arm。 |
| 底盘方向错误或不能停车 | 遥控页做短脉冲测试 | 立即停车，核对 ESP32 固件协议和左右轮接线。 |
| 能夹球但球没有离地 | 检查球的位置、夹爪闭合和大臂回位 | 停止自动程序，空载做小幅回位测试。若嗡鸣、发热、下垂或回不来，断开舵机电源。 |
| 自动程序没有进入抓取 | 检查连续检测帧数、画面中心和球面积 | 先做单帧标注，再把球放在镜头可见的中下部。 |
| 找不到桶或没有投球 | 对照第 6.4 节 | 当前 akars 尚未实现找桶和自动投放。只能用遥控页单独验证放球。 |

文档只覆盖 SG2002 车板。遇到版本不同的错误时，保留最小复现命令、源码提交号和日志，再到对应仓库 Issue 反馈。
