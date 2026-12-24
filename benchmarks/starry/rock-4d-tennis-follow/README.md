# ROCK 4D 网球跟随实测

ROCK 4D 在本机完成相机采集、RKNN 推理、ROS 2 传递检测框和 USB 底盘控制。电脑只负责启动与读取记录。程序默认仅预览，限时运行，无开机自动驾驶。车上没有避障传感器，使用时需有人在场并能随时切断整车电源。

## 1. 车上数据流

相机接 USB 3.0 上层口，ESP32-C3 原生 USB 数据线接同组下层口。使用支持双 USB 总线的 ROCK 4D 内核，实测提交 `e49ee2bb8`。已有 AKA-00 板测覆盖 SG2002 的识别，ROCK 4D 这条路径复用现有 UVC、USBFS 和 RKNPU 接口，增加从相机到轮端的实车验证。

### 1.1 视觉与控制

[检测器](aim/detect.c) 从 Suyin `1e45:8022` 读取 640×480 MJPEG，转 RGB，上下各补 80 行，交给 NPU 0。单类模型有三组 65 通道 FP16 输出，`decode()` 选最高分候选，解码距离分布，还原归一化框。时间来自板端单调时钟，`capture_ms` 在 UVC 取帧返回时记录，`detect_ms` 在推理、解码后记录。

| ROS 2 本机域 66 | 消息类型 | 数据用途 |
| --- | --- | --- |
| `/task5_follow/<tag>/detections` | `std_msgs/msg/String` | `ball_vision` 发出 JSON，含 id、seq、采集和检测毫秒、score、box。框顺序为左、上、右、下。 |
| `/task5_follow/<tag>/requested_velocity` | `geometry_msgs/msg/Twist` | `ball_control` 发布名义线速度 linear.x 与角速度 angular.z。正角速度表示左转。 |

[控制节点](aim/track.py) 只接受唯一视觉源，直接调用 [USB 驱动](aim/drive.c)。Twist 用于观察，外部发布速度不会直接驱动车轮。对前进幅值 L、R，按固件参考轮径 62 mm、轮距 160 mm 和每档 1.5 RPM 换算。令 k = π × 0.062 × 1.5 / 60，则 v = (L + R) × k / 2，ω = (R − L) × k / 0.16。两值均为请求量。

### 1.2 底盘与保护

实车采用 ESP32-C3 SuperMini、DRV8833 和左右两路带编码器的 TT 电机。板上有 7.5 V 输入和 5 V 输出标记，沿用整车原供电。商品型号未核实。0 路左、1 路右，两侧负值向车头。USBFS 只声明 `303a:1001` 的 CDC 数据接口，不需要 ttyACM 设备。遵循[辰龙协议](https://github.com/chenlongos/esp32_base_control/blob/af71268c708b4554951579f20078ed1a637397d3/PROTOCOL.md)，帧为 `AA 55 CMD LEN PAYLOAD XOR`，校验从命令字至载荷末尾。

| 帧 | 条件与后置状态 |
| --- | --- |
| 0x21 / 0x22 | 读状态与编码器。启动前需确认状态 0 和静止。 |
| 0x01 / 0x02 | 初始化，配置 4680 PPR、200 Hz，核对状态 1、2。 |
| 0x13 | 同一帧发送两路大端有符号 16 位目标，运行状态 3。 |
| 0x11 | 载荷 2，释放两路驱动，核对状态 0。 |

[USB 固件差异](esp32-usb.patch) 针对上述上游提交，原始草图 SHA-256 为 `b06d2db6b1de0adf4b131f6fdfc96c4e32fc5f0801ae30d53ad2a61adbd1bfaf`。仅在单独的原版源码副本根目录用 `patch --fuzz=0 -p1 < /path/to/esp32-usb.patch` 应用，草图哈希应为 `162a92fccb31207b91684682b00e2d7a0c10b8e483debe79fa75c88ab3c2026f`。实测原生 USB CDC 版关闭 UART、单轮、调参等入口。配置完成或最近有效速度帧后满 400 ms，`task5CheckTimeout()` 独立撤销驱动，读状态不会续期。上游原版没有这项保护，必须先核实固件。主控查询无法鉴定固件版本，固件自身卡死或复位时不能依赖这个计时器。现场按住 RST 曾引起轮子转动，异常时直接断整车电源。

## 2. 视觉伺服

[Tracker](aim/policy.py) 以球心和车身中线投影的横向差决定左右轮速。没有有效目标时等待，保留 36% 的近停阈值。启用后从首帧计时 300 秒，摆球次数由现场决定。

### 2.1 直行偏差

原控制器在 640 像素宽的画面中偏离约 63 像素才给左右轮不同的指令。实车正前方起步后球心持续向左漂。单纯修改停车距离无法消除行驶中的横向偏差。三点标定后，实车正对静止球行驶正常。随后发现大偏角时轮速差持续卡在 4 档，球心仍从画面宽度的 7.7% 移到 2.9%，随后丢球。

[三点测量](aim/center_cal.py) 取同一地面、同一车身中线、三种距离的静止球框。按框宽分段线性插值获取目标横坐标，超出标定范围时使用端点。固定相机后采集，移动相机就应复测。三点数据只适用于本车的相机姿态和模型。

| 样本 | 帧数 | 框宽占比 | 球心横坐标 |
| --- | ---: | ---: | ---: |
| 远 | 113 | 8.69% | 53.99% |
| 中 | 126 | 10.24% | 49.58% |
| 近 | 184 | 16.65% | 46.14% |

`correction()` 在偏差达 2.4% 时介入，回到 1.2% 时撤销。起步两侧同给 24。续行时先看原始偏差与滤波偏差中较小的绝对值，再按接近中线的趋势提前收小转向。偏差小于 16.4% 时保留原来最多 4 档的修正，每帧最多加 1 档。偏差达到 16.4%、30% 后，每帧最多分别加 2、3 档。超过 4 档差时把外轮保持在 22，内轮最低 12。过中线时先撤掉旧方向，反向修正从 1 档以内开始。这些是协议值，未按 RPM 标定。

方案参考 [ROS 2 ball_tracker](https://github.com/joshnewans/ball_tracker/blob/main/ball_tracker/follow_ball.py) 的位置滤波和 [JetBot](https://github.com/NVIDIA-AI-IOT/jetbot/blob/master/notebooks/object_following/live_demo.ipynb) 的差速转向。本车没有采用盲搜。

### 2.2 弯道跟随

下表以固定大小、远处静止目标为例。偏差按画面总宽度计算，左右指令写前进幅值，固件接收负数。偏右时左右两栏互换。表中不含起步和滤波过渡帧。

| 相对标定中线偏左 | 左轮 | 右轮 | 指令差 |
| ---: | ---: | ---: | ---: |
| 0% | 20 | 20 | 0 |
| 6% | 19 | 21 | 2 |
| 12% | 19 | 22 | 3 |
| 20% | 16 | 22 | 6 |
| 30% | 14 | 22 | 8 |
| 40% | 12 | 22 | 10 |

[边缘目标回归](aim/turns.py) 使用同一轮落地日志的 57 帧。第 1 段的 21 条前进指令应逐条不变。第 4 段和第 11 段应在起步后的四帧将轮速差增加到 10，并在原来的丢球帧发停。换回 4 档上限会触发 `insufficient steering near frame edge`。用 `python3 -B aim/turns.py turns.csv` 导出逐帧对比。

### 2.3 丢球与断流

连续三帧可信且位置稳定后才起步，起步置信度至少 0.60，续行至少 0.55。单帧漏检不续发速度，持续丢失或距最后可见已达 242 ms 时发停。框宽或高达到 36% 停车，持续可见时低于 31% 才恢复。相机显式报错立即撤销运动，运动中 290 ms 未更新帧即停车退出。帧号错误、过期、来源冲突或 USB 异常也会中止本次运动。停止指令、设备确认与机械停稳是三个不同时间点。

## 3. 复现环境

本目录为独立用户态应用，不改启动项、内核及系统调用。使用已经具备双 USB、RKNN runtime、ROS 2 Humble 和消息包的 ROCK 4D 原卡。构建产物不分发权重、原始照片、固件备份或系统镜像。

### 3.1 主机构建

在 Linux 下从本目录执行，使用 Python 3、AArch64 GNU 交叉工具链和 RKNN 2.3.2 的 [C 头文件](https://github.com/airockchip/rknn-toolkit2/blob/v2.3.2/rknpu2/runtime/Linux/librknn_api/include/rknn_api.h)。`build.sh` 使用同仓库 Orange Pi 示例的 libturbojpeg，可用绝对路径 `JPEG_DIR` 指定其 jpeg_turbo 目录。设置 `UV` 与 `US` 到已展开的 norm-uvc-src 0.3.0-nc 和 libusb1-sys 0.7.0 目录，默认查找 Cargo 源码缓存。

```sh
python3 -B aim/check.py
export RKNN_INCLUDE=/path/to/rknn/include
bash build.sh
```

[离线测试](aim/check.py) 覆盖连续控制、过近锁定、单帧漏检和持续丢失、过期与异常数据。[第 5 段回放](aim/approach.py) 使用实车 242 至 270 帧，按相同检测时刻运行新算法，检查是否提前修正、保持双轮前进并在同一帧近停。将旧算法替回时，首次左修仍在第 260 帧，测试会报 `late correction`。重放原画面只能验证输出变化。

### 3.2 离线验收入口

在没有摄像头、ROS 2 或电机接口的情况下，`offline_acceptance.py` 统一运行现有的控制器规则、实车检测回放和转向边界检查。它只调用目录内已有的三个检查脚本，不复制控制逻辑。任一步骤退出非零时，入口会停止并返回相同的失败状态。通过时输出 `TASK5_OFFLINE_PASSED steps=3 usb=0 wheels=0`，这个标记只表示离线回放通过，不代表车轮已经运动。

```sh
python3 -B benchmarks/starry/rock-4d-tennis-follow/offline_acceptance.py
```

本入口覆盖控制器启动和停车、目标丢失、相机断流、过近停车、中心线回归、实车回放和边缘转向曲线。实车运行仍需单独保存相机、速度、底盘回执和视频证据。

### 3.3 板端部署

`aim.tar` 包含可执行文件、脚本、校验表和回放样本。将其传到板上独立路径 `/tmp/aim.tar`，先比对构建时的 SHA-256。原卡依赖 `/root/r4check/humble/ros-env.sh`、`/tmp/r4t5/msgs` 下的 Humble 消息包、`/opt/ros2-loopback/lib`、`/opt/rk3576-npu-demo` 下的 librknnrt.so 与 `tennis-rk3576-heads-fp16.rknn`。同板已有 `task5-static-v4.tar` 时，可从里面展开 `messages.tgz`。确认控制器已退出，先保存旧包和日志。各轮运行名必须唯一。

```sh
mkdir -p /tmp/r4t5/msgs && cd /tmp/r4t5 &&
test ! -e bench.lock &&
tar -xf /root/r4check/task5-static-v4.tar preview-kit.tar &&
tar -xf preview-kit.tar messages.tgz &&
tar -xzf messages.tgz -C msgs &&
tar -xf /tmp/aim.tar &&
chmod 755 guard_ready aim/detect &&
sha256sum -c aim/aim.sha256
```

以下两条命令均不接通电机。首条以域 67 的两个独立进程回放，并用订阅端核对速度和停车。第二条读取真实相机 12 秒，验证模型与 ROS 节点。退出码非零时先查同名日志。

```sh
cd /tmp/r4t5 && sh aim/replay.sh replay1 &&
sh aim/run.sh preview1 probe
```

### 3.3 受控运行

`sh aim/run.sh trial1` 仅预览 300 秒。`sh aim/run.sh trial1 --follow` 在预检结束、有球时会实际转轮。只在确认底盘固件、左右方向、镜头固定、场地空旷且随时可断电后运行。电脑线牵引时禁止行驶。需要先断电脑线时，可使用下方与实测相同的延迟启动方法。只执行一次，收到等待标志才拔电脑线，车上的相机和短线保持连接，球先移开。若无法及时放稳，切断整车电源。

```sh
cd /tmp/r4t5 && test ! -e bench.lock && test ! -e trial1-run.log &&
test ! -e trial1.cancel && sha256sum -c aim/aim.sha256 &&
( (echo WAIT_68; cat /proc/uptime; sleep 68 &&
   test ! -e trial1.cancel && sh aim/run.sh trial1 --follow
   echo FINISH_RC=$?; cat /proc/uptime) >trial1-run.log 2>&1 </dev/null & )
```

在电脑仍连接的倒计时阶段可用 `touch /tmp/r4t5/trial1.cancel` 取消。车上有异常时应断整车电源。正常结束后移开球，确认停稳，再接回电脑。检查 `trial1-run.log` 中两进程返回码和最后的 `usb_final`。保留供电直到取回日志，重启会清空临时目录。要回滚时，在确认无运行进程后重新展开先前校验的同一套应用包。不要在使用中热拔 ESP32 或按 RST。

## 4. 验收证据

每次运行以同一板端单调时钟串起检测、USB 发送与接收、Twist 和原始编码器。分段按确认的开始与停止配对，短时丢球再捕获可能使同一次摆球有多段命令。考核的持续时长按相机首帧至控制节点结束计算，现场完整循环计数应另行核对。

### 4.1 时间核对

最终实车测试对应 [video14take2 的记录](RESULTS.md)。[5 分 13.4 秒实车录像](https://raw.githubusercontent.com/DOUSHABAOLIDHONGDOU/tgoskits/7bd623169a9881696041204c16de7081781b0b26/car_follow.mp4) · [同轮日志及交互时间轴](https://raw.githubusercontent.com/DOUSHABAOLIDHONGDOU/tgoskits/7bd623169a9881696041204c16de7081781b0b26/video14take2.zip) · [文件校验值](https://github.com/DOUSHABAOLIDHONGDOU/tgoskits/tree/7bd623169a9881696041204c16de7081781b0b26)

从板端取回 `<tag>-vision.log`、`<tag>-control.log`、`<tag>-cam.log`、`<tag>-pre.log` 与启动日志。先查看摄像头异常和 `RESULT <tag> 0 0`，然后按实际日志目录替换命令中的 `./logs`。分析工具不连接设备。

```sh
python3 -B aim/review.py trial1 --root ./logs
python3 -B aim/timeline.py trial1 --root ./logs
```

`review.py` 核对每条速度、停车和状态回读，生成 commands、segments 和 feedback 三份 CSV。有运动指令的完整实测可生成 HTML。页面可在本机选择录像，暂停在选定段的第一次轮动，再点击对齐。视频不会上传。时间轴对齐含手动选择误差和电机响应时间。

### 4.2 记录边界

实车独立保护已单独验证。发一次速度后仅查询，404 ms 时仍为运行，440 ms 时已自行解除。另一次主控在 151 ms 时退出，880 ms 时另一个进程读到状态 0。现场均看到左轮自行停下。编码器存在小幅变化与回跳，RPM 长期报零，不能据此计算绝对车速、航向或机械停稳耗时。

大偏角版在板端 ROS 2 的隔离回放中，订阅端在最后非零速度后的 216 ms、213 ms、110 ms、292 ms 分别收到左侧丢球、右侧丢球、过近、断流的零速度。复用同次开机，没有驱动车轮。[运行结果](RESULTS.md) 区分实车验证与离线回放。
