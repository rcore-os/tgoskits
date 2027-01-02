# 推理链路 · 张量契约（宿主侧已实测）

> 建立时间：2026-11-30
> 作用：StarryOS 侧接入推理引擎时的**唯一接口依据**。只要遵守本文件，宿主侧验证过的预处理、后处理与坐标还原逻辑可以在自研系统上一比一复刻，模型可以随意替换。
> 实测环境：Windows 11 / Python 3.11.16 / onnxruntime 1.27.0 / ultralytics 8.4.115 / CPU（i5-12600KF）。

## 一、两个模型，同一条链路

链路验证不看单个模型的精度，看的是「换模型只换文件」是否成立。同一套脚本 `工作/scripts/onnx_infer.py` 对两个模型跑出结果，验证了这一点。

| 模型 | ONNX 文件 | 大小 | md5 | 输出形状 | 实测结果 |
|---|---|---|---:|---|---|
| yolo11n（COCO 80 类，作为链路验证与演示模型） | `工作/模型/yolo11n_320.onnx` | 10.6 MB | `c4b2e26f8e0d996672f0e292c17b449f` | `[1, 84, 2100]` | bus.jpg 检出 1 辆 bus + 4 个 person（最高 conf 0.846） |
| best（老项目单类 block 权重，**已作废**，仅作对照） | `工作/模型/best_320.onnx` | 10.4 MB | `b9d7710862fe25a73f8d66a169a43ce7` | `[1, 5, 2100]` | 10 帧测试集全部 0 检测，最大分数 0.0136 —— 见 §五 |

导出方式（两次导出命令相同，只有权重不同）：

```bash
python 工作/scripts/export_onnx.py yolo11n.pt    # → yolo11n_320.onnx
python 工作/scripts/export_onnx.py best.pt       # → best_320.onnx
# 参数固定：format=onnx, imgsz=320, opset=12, dynamic=False, batch=1, half=False, device=cpu
```

## 二、输入契约

| 项 | 值 |
|---|---|
| 名称 / 形状 / 类型 | `images` / `[1, 3, 320, 320]` / `tensor(float)` |
| 布局 | NCHW，静态 batch=1、静态 320×320（导出时关了 dynamic，尺寸不可变） |
| 通道顺序 | **RGB**（OpenCV 读进来是 BGR，必须先转） |
| 数值范围 | float32 ∈ [0, 1]，即 `uint8 / 255`；**不做** ImageNet 均值方差归一化 |
| 几何变换 | letterbox：等比缩放到 320 以内 → 居中填充到 320×320，填充值 **114** |

letterbox 的实现必须两端一致，否则坐标会整体偏移：

```text
scale = min(320/w, 320/h)
nw, nh = round(w*scale), round(h*scale)
canvas = full((320,320,3), 114)
pad_x = (320-nw)//2 ;  pad_y = (320-nh)//2
canvas[pad_y:pad_y+nh, pad_x:pad_x+nw] = resize(img, (nw, nh), INTER_LINEAR)
x = (canvas[:, :, ::-1].transpose(2,0,1).astype(float32)) / 255.0
```

640×480 输入时 scale=0.5 → 缩放为 320×240、上下各 pad 40。

## 三、输出契约

| 项 | 值 |
|---|---|
| 名称 / 形状 / 类型 | `output0` / `[1, 4+nc, 2100]` / `tensor(float)` |
| nc | yolo11n = 80（总 84 行）；best = 1（总 5 行） |
| 2100 的来历 | 三个 stride 的网格和：40² + 20² + 10² = 1600 + 400 + 100 = **2100** |
| 前 4 行 | `cx, cy, w, h`，单位是**模型空间像素**（320×320、含 pad 的坐标系） |
| 第 4 行以后 | 每个类别一个分数，**已含 sigmoid**（YOLOv11 分类分支无 objectness，导出后直接是概率） |

实测分数范围：yolo11n 在 bus.jpg 上 `[0.0, 0.8461]`；best 在测试集上 `[0.0, 0.0136]`。

## 四、后处理规格（StarryOS 侧用 C 复刻这一段）

1. `score_i = max(score[i, 4:])`、`class_i = argmax(score[i, 4:])`；
2. 阈值 `score >= 0.25`（本项目默认；实际场景可调）；
3. 中心点格式转角点：`x1=cx-w/2, y1=cy-h/2, x2=cx+w/2, y2=cy+h/2`；
4. NMS，IoU 阈值 `0.45`；
5. 去 letterbox：`X = (x - pad_x) / scale`，得到原图像素坐标。

参考实现：`工作/scripts/onnx_infer.py` 的 `nms_numpy()` 与 `postprocess()`，纯 numpy、无框架依赖，可直接照抄结构写 C。

**已知简化**：当前 NMS 是全局的（不按类别分组）。单类模型无影响；多类模型在目标重叠且类别不同时可能互相压制。上 StarryOS 前按类别分组处理，或对最终 Demo 场景（人/车）实测确认无影响。

## 五、宿主基线时延（问题清单第 1 条的直接证据）

| 模型 | 输入 | 预处理 | 推理 | 后处理 | 端到端 |
|---|---|---:|---:|---:|---:|
| yolo11n（80 类） | 810×1080 | 2.46 ms | 12.00 ms | 1.01 ms | **15.46 ms** |
| best（单类，作废） | 640×480 | 1.89 ms | 9.96 ms | 0.18 ms | **12.02 ms** |

（30 次均值，排除首次加载开销。这份数字是宿主 x86 基线，供 StarryOS 侧同口径对照时作参照，不是性能承诺。）

值得提前记住的比例：**后处理在多类下占端到端约 6.5%**，而项目详解文档提醒"推理占一半、前后处理占另一半"的场景是更大的输入与更弱的 CPU —— StarryOS 侧要单独测这三段，不能只看推理时间。

## 六、交付物挂钩

| 里程碑 | 本契约支撑的部分 |
|---|---|
| M1 | 无需 ROS2 即可验证的推理侧前置（本文件 + 基线脚本） |
| M3 | 「检测结果可观测、可重复」：同参数重跑输出一致（确定性来自静态形状 + 固定阈值 + 固定 NMS 顺序） |
| M4 | 与 1D 相机话题对接后，本契约的输入段由话题消息填充、输出段发布为检测话题 |

## 七、复现命令

```bash
cd 项目三-StarryOS应用生态/工作
python scripts/export_onnx.py yolo11n.pt
python scripts/onnx_infer.py --model 模型/yolo11n_320.onnx --image 输出/bus.jpg \
       --names "$(python -c 'import json;from ultralytics import YOLO;print(json.dumps(YOLO("模型/yolo11n.pt").names))')" \
       --save 输出/bus_det.jpg
```

产出：`工作/输出/bus_det.jpg`（标注图）、`工作/输出/baseline_report.json`（10 帧真值对照报告）。

## 八、StarryOS 侧落地：换引擎后契约是否还成立（2026-12-01 补充）

本文件前七节是**宿主 + onnxruntime** 的实测契约。StarryOS 侧最终没有用 ORT，而是用 ncnn（Debian 的 ORT riscv64 包要求 GLIBC_2.38 与十几个 SO 的闭包，见兼容清单第 22 条；ncnn 能静态编成 1.42 MB 单文件）。需要确认的是：**契约的语义有没有变**。

| 契约项 | 宿主（ORT） | StarryOS（ncnn） | 是否仍成立 |
|---|---|---|---|
| 输入 | `images [1,3,320,320]` float RGB，uint8/255 | 同（手写 letterbox + `/255`） | ✅ |
| letterbox | scale + pad 114 + INTER_LINEAR | 手写同公式（半像素中心 + round-half-up） | ✅ 差异 ≤1/255 |
| 输出 | `output0 [1,84,2100]`，`cx,cy,w,h` + 80 类分数 | ncnn blob `w=2100 h=84`（同一组数，差一个转置） | ✅ |
| 阈值与 NMS | conf 0.25，全局 NMS IoU 0.45 | 同 | ✅ |
| 去 letterbox | `(x-pad)/scale` | 同 | ✅ |
| 检测结果 | 1 bus + 4 person，最高 0.8461 | 1 bus + 4 person，最高 0.8451 | ✅ 集合同构 |

**数值容差口径**（替代原「同版本 ORT 逐位一致」）：检测集合同构 + 同目标 IoU ≥ 0.83；score 只要求量级一致（实测最大差 0.0033）。逐框 IoU 为 0.9998 / 0.9696 / 0.9993 / 0.9991 / 0.9978。**2026-12-25 修正 P6 头解析后重测**（兼容问题清单第 39 条）：修正前 cpp 侧读到的像素错位一字节，旧表（ncnn 0.8352、IoU 0.9587/0.8350/…）作废。消融（`工作/scripts/ablate_resize.py`）证明 resize 只贡献 ≤0.003 的分数差与 ≥0.9696 的 IoU，主因是引擎内部浮点累加顺序。同引擎重跑仍要求逐位一致（`validate-yolo.sh` 的 `repeatable` 检查）。

**StarryOS 上的三段时延**（`yolo-detect` app，QEMU `-cpu rv64`、768 MB、单线程标量）：

| 段 | 实测 | 说明 |
|---|---:|---|
| 预处理 | 30.3 ms | 810×1080 PPM 读取 + letterbox |
| 模型加载 | 2483 ms | 5.3 MB 权重 + ncnn 内存池 + ruapu 探测（35 次故意 SIGILL，清单 24） |
| 推理 | 5660 ms | 1.66 GFLOPs 纯标量单线程 |
| 后处理 | 9.4 ms | 2100×84 解码 + NMS（42 个候选 → 5 个） |

宿主 x86 同源程序是 1.17 / 20.5 / 44.6 / 0.16 ms，比例说明**推理占了 69%**，与详解文档「推理占一半」的提醒一致；真板子有 RVV 后这个比例会更接近后处理之外的开销。三段必须分开测，不能只报端到端。
