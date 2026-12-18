# ROCK 4D 实板复测 · 上层相机取流与下层 ESP32-C3 重连

2026 年 12 月 15 日，使用[修正后的组合内核](../board-q/README.md#版本与记录)从内存启动一次，依次完成 CDC 连续读取、下层拔插、上层取流中拔出三项检查。**下层重连 3/3，单条 UVC 流严格解码 510/510 帧。上层相机重连取到新画面，随后独立重开成功。** 全程只发 `GET_STATUS`，未发车轮运动指令。

内核 SHA-256 为 `17a532c69138cc4ea77b4110d3ad618d6dafa6e57a720617474efdbbc78a7cf9`。集成基线为 `4cfe86690`，包含 [#11](https://github.com/MF-B/tgoskits/pull/11) 的 `feda77b75`。这是合并前验证，待前置改动合入后仍需核对实际集成版本。

## 下层 Hub 与 CDC 通信

[启动及枚举摘录](usb.txt)和[设备节点快照](topology.txt)显示两路主控。相机 `1e45:8022` 在 `001/002`，板载 Hub `1a40:0101` 在 `002/002`。ESP32-C3 `303a:1001` 经 Hub 端口 1 接入第二条总线，另一个子设备 `a69c:8d80` 保持 `002/004`。不同主控的 xHCI 槽号独立。

[静止查询摘录](stationary.txt)记录同一次打开连续读取 6 次、关闭后独立打开 10 次，16 次均通过校验，查询耗时 4 至 8 ms。初始 ESP32-C3 编号为 `003`。首次手动插回未赶上操作窗口，重新识别到 `005` 后另开完整会话。下表只使用这一条连续的[事件记录](events.txt)和[逐帧记录](frames.txt)。

| 轮次 | 总线 002 上的设备号 | 断开期间有效帧 | Hub 检测连接至 xHCI 识别 | 新节点出现后下一帧 | CDC 收发耗时 |
| --- | --- | ---: | ---: | ---: | ---: |
| 1 | 005 → 006 | 45 | 183.745 ms | 31 ms | 4 ms |
| 2 | 006 → 007 | 45 | 183.765 ms | 41 ms | 7 ms |
| 3 | 007 → 008 | 45 | 184.241 ms | 25 ms | 7 ms |

- 每轮 `REMOVED` 到 `INSERT` 之间相机仍在出帧。`INSERT` 到 `ENUM` 包含人工插线时间，表中的主控耗时单独取自内核 `Port 1 connection changed: true` 到 `xHCI slot 2: 303a:1001 Full`。下一帧按解码完成时间减去 `ENUM` 时间计算。
- 上层相机和 Hub 的编号保持不变。单条流的序号为 1 至 510，无跳号，最长相邻解码间隔 81 ms。严格模式遇到解码错误即退出，程序正常输出 `DUAL_DONE 510`，退出码为 0。
- 首次查询及三次重连后均打开 CDC 数据接口 1，端点为 OUT `01`、IN `81`。四次应答均为 `0x91`，XOR 正确，状态、两路轮速、距离控制标记、结果码均为 0。

## 上层根端口与画面恢复

下层 ESP32-C3 保持 `002/008`。在[上层采集记录](root.txt)中，先用白纸取基准 12 帧，再打开流。拔出时 `live` 共采集 41 帧，程序保存前 12 帧的像素统计。检测到旧节点消失后 31 ms 子进程正常退出，最后一帧与检测断开的时间差为 58 ms。

将镜头前的白纸换为深色书封，插回原上层口。`001/002` 消失，`stale=0`，新节点为 `001/003`。从发现新节点到第一帧为 420 ms，`recover` 和独立重开 `recover_ref` 各得到 12 帧。恢复组首帧与第 12 帧分别有 307,200 和 215,358 个像素发生变化，均超过 307,200 像素的 10%。最后一次下层状态查询用时 9 ms，两轮转速为零。

## 两条路径的差异与清理证据

**最早可见的差异在断开阶段。** 上层在流拔出时，串口先记录中断端点 `dci=7 code=Stopped`，重新插入后直接识别为高速相机，槽位为 1。下层先报告 Hub 端口 1 连接位变为假，然后应用确认旧节点消失。插回时多出去抖、端口复位和事务转换器（TT）父槽设置，三轮均在父槽 1 下重新使用槽位 2。

| 检查项 | 对应证据 |
| --- | --- |
| 拓扑与地址 | [端口状态](../../../../../drivers/usb/usb-host/src/backend/kmod/hub/port.rs)覆盖合并的连接变化和寻址失败重试。[子树清理](../../../../../drivers/usb/usb-host/src/backend/kmod/kcore.rs)先移除旧拓扑，再从叶节点向上清理。三轮旧节点都消失，重新寻址后只看到一个 ESP32-C3。 |
| 端点及未完成传输 | [xHCI 断开路径](../../../../../drivers/usb/usb-host/src/backend/kmod/xhci/device.rs)撤销旧端点，停止端点并禁用槽位，成功后清除路由。终止失败时保留所有权，避免重复提交。实板未见禁用槽位失败，重连后端点均可通信。 |
| 旧描述符 | [USBFS 回归](../usbfs-tests.txt)验证断开会唤醒所有等待者，同号新设备不能重新激活旧描述符。该行为由测试单独验证，本轮物理拔插使用的是新设备号。 |

两个设备都回到各自原口。这一轮没有出现旧号残留、控制请求超时或取流中断后无法恢复的情况。实测未交换相机与 ESP32-C3，不能据此判断同一台相机接到下层时的故障原因，也没有逐个跟踪 DMA 缓冲区的释放。

## 离线复核

在仓库根目录执行。下方使用任务 6 的固定提交，只需本地 Git 中已有该提交，无需在任务 13 分支合入其他任务。`events.txt`、`frames.txt` 和 `root.txt` 分别为原始 `events.log`、`frames.log` 和 `capture.log` 的逐字节副本，SHA-256 见 [usb.txt](usb.txt)。该文件保留启动、拔插、枚举和退出时的相关串口行，已去掉终端颜色码。

```sh
set -eu
B="$PWD/benchmarks/starry/rock-4d-validation/dual-usb"
R="$B/reconnect"
V=$(mktemp -d)
git archive --format=tar --output="$V/src.tar" \
    4f3720a6b13802b3c3963101670e9ba9471d1453:benchmarks/starry/rock-4d-validation/task6
tar -xf "$V/src.tar" -C "$V"
python3 -B "$B/audit.py" "$R/events.txt" "$R/frames.txt"
python3 -B "$V/verify.py" --log "$R/root.txt"
```

上层校验应报告 `PASS live phase only`，只覆盖取流中拔出、重连和重开。

## 复现步骤

在 Linux 主机仓库根目录用 Bash 执行。使用[主说明](../README.md#2-构建程序)中的依赖。两条路径都请求 MJPEG 640 × 480、15 fps，使用 8 个在途传输，每次传输包数上限为 128。修改只作用于临时源码副本，保留原有解码、换景、节点消失和超时判定。

```bash
set -eu
B="$PWD/benchmarks/starry/rock-4d-validation/dual-usb"
D=$(mktemp -d)
mkdir "$D/task6"
git archive --format=tar --output="$D/src.tar" \
    4f3720a6b13802b3c3963101670e9ba9471d1453:benchmarks/starry/rock-4d-validation/task6
tar -xf "$D/src.tar" -C "$D/task6"
export JPEG_DIR="$PWD/benchmarks/starry/orangepi-5-plus-uvc-rknn/rknn-yolov8-image/3rdparty/jpeg_turbo"
uv=$(echo "$HOME"/.cargo/registry/src/*/norm-uvc-src-0.3.0-nc)
cp -r "$uv/source" "$D/"
sed -i -e 's/packets_per_transfer > 32/packets_per_transfer > 128/' \
       -e 's/packets_per_transfer = 32;/packets_per_transfer = 128;/' "$D/source/src/stream.c"
sed 's/flags=(-static/flags=(-DLIBUVC_NUM_TRANSFER_BUFS=8 -static/' "$D/task6/build.sh" >"$D/build.sh"
cp "$D/task6/frame.h" "$D/"
for name in concurrent root-live; do
    src="$B/concurrent.c"
    if [ "$name" = root-live ]; then src="$D/task6/reopen.c"; fi
    sed 's/WIDTH, HEIGHT, 30)/WIDTH, HEIGHT, 15)/' "$src" >"$D/reopen.c"
    grep -F 'WIDTH, HEIGHT, 15)' "$D/reopen.c"
    OUT="$D/$name" UV="$D" bash "$D/build.sh"
done
aarch64-linux-gnu-gcc -Os -static -s -Wall -Wextra -Werror "$B/board-q/probe.c" -o "$D/probe"
aarch64-linux-gnu-gcc -Os -static -s -Wall -Wextra -Werror \
    "$B/../../rock-4d-tennis-follow/esp_status.c" -o "$D/esp_status"
qemu-aarch64 "$D/esp_status" --selftest
sha256sum "$D"/{concurrent,root-live,esp_status,probe}
```

| 本次板端工具 | SHA-256 |
| --- | --- |
| `concurrent` | `780cd1133c76860b6d36860f311653b9e99be3ca446ce48a9e668d7995b847fe` |
| `root-live` | `98bc7394f5dede07e6f0462d5760e0097c4408fe19210b1dc46f1c5b27615d47` |
| `esp_status` | `75aeee4597f3c95707d1124f23ef7f462d0994f6bb9f1444413057191446f7d3` |
| `probe` | `23c88c58e3bb438436c99dbefc4885da23fc8b360cd392a6788cb3d13dc2eb13` |

四轮架空，关闭跟球程序和其他相机、串口使用者。保持上层相机、下层 ESP32-C3 的位置。将四个程序复制到板上新的临时目录，在该目录中运行以下命令并另存调试串口输出。`concurrent` 按[下层拔插提示](../README.md#32-持续取流与下层拔插)执行三轮，镜头前保持白纸。`root-live live` 先拍白纸，提示拔出时只拔上层相机，换深色书封后按回车，看到 `INSERT now` 再插回原上层口。

```sh
set -eu
chmod +x concurrent root-live esp_status probe
./probe dual
./esp_status --sample
i=1
while [ "$i" -le 10 ]; do
    echo "OPEN_TEST $i"
    ./esp_status --get-status
    i=$((i+1))
done
ls -l /dev/bus/usb/*
./concurrent >events.log
./probe dual
ls -l /dev/bus/usb/*
./root-live live >capture.log
./probe dual
ls -l /dev/bus/usb/*
./esp_status --get-status
sha256sum events.log frames.log capture.log
```

保留两次运行的退出码、前后拓扑及三个日志文件。取回主机后，使用上方两条校验命令并替换成新日志路径。
