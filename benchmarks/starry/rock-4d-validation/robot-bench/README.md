# robot-bench · ROCK 4D ROS 2 实板测试

`robot-bench` 用真实的 ROS 2 Humble 节点和 Fast DDS 测试本机通信、进程启停和故障恢复。点云、IMU、图像及底盘反馈由程序生成。只需 ROCK 4D、SD 卡和串口调试器，无需外接传感器或底盘。程序使用独立的话题命名空间，不向真实设备发送控制指令。

**首次运行请用 `./smoke.sh`。** 默认短测最多启动 5 个工作进程；`--stress` 会增加 10/20 进程用例，属于高负载场景，请保留主机串口日志。20 进程用例需要 `--stagger-ms 1000`（`smoke.sh --stress` 已配置；默认 150ms 在 20 participant 下可能发现超时），soak10 使用 `--stop-timeout 60`。若失败后出现串口无响应，先确认没有残留 `robot-worker` 进程，必要时断电复位。

## 下载和运行

从 [GitHub Releases](https://github.com/MF-B/tgoskits/releases) 的 **robot-bench** 版本下载对应架构的运行包和 `SHA256SUMS`。ROCK 4D 使用 `arm64`，x86_64 Linux 使用 `amd64`。运行包依赖 Python 3.10、ROS 2 Humble 的 `rclcpp`、`std_msgs`、`rmw_fastrtps_cpp` 及其运行库。默认前缀为 `/opt/ros/humble`，可用 `ROBOT_ROS_PREFIX` 指定其他安装路径。

在下载目录执行以下命令。没有解压工具的开发板可在 Linux 主机解压后将整个目录复制到 SD 卡，保留执行权限。

```sh
pkg=robot-bench-humble-arm64.tar.xz
grep -F "  $pkg" SHA256SUMS | sha256sum -c -
mkdir robot-bench-run
tar -xJf "$pkg" -C robot-bench-run
cd robot-bench-run
sha256sum -c SHA256SUMS
./robot-bench --help
./robot-bench --mode ipc --size 1M --rate 10 --duration 3 --output first-run
./robot-bench verify first-run
./smoke.sh smoke-results
```

`--output` 和短测脚本的目录参数都要求使用新路径。省略时自动创建。保留完整结果目录，并在每次高负载测试前将前一组日志复制到主机。若使用 Docker，建议给混合负载留出充足的 `/dev/shm` 空间，例如 `--shm-size=256m`。

在 ROCK 4D 的 StarryOS + ext4 SD rootfs 上，运行期日志/资源采样直接写盘会间歇造成 350–700 ms 的全局停顿：4 分钟 10 进程 SHM 对照在 ext4 上出现停顿并丢 1/11984，在 tmpfs 上零丢包且无 >320 ms tick；30 分钟 tmpfs soak 也全链路零丢包 PASS。建议高负载测试加 `--spool-dir /tmp`：测量期间所有结果先写 tmpfs，worker 退出和复核结束后再自动复制到 `--output` 指定的持久路径（`--spool-dir` 不能与已有 `--output` 同时创建）。

## 从源码构建

在 Ubuntu 22.04 上安装 CMake、C++17 编译器以及 Humble 的 `ament_cmake`、`rclcpp`、`std_msgs` 和 Fast DDS RMW。进入本目录执行以下命令。安装到独立目录后，启动脚本和 `robot-worker` 会放在一起。

```sh
. /opt/ros/humble/setup.sh
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=ON
cmake --build build -j2
ctest --test-dir build --output-on-failure
cmake --install build --prefix "$PWD/build/run"
./build/run/robot-bench --mode ipc --size 64K --rate 10 --duration 3
```

## 选择测试场景

| 模式 | 运行方式 | 观察重点 |
| --- | --- | --- |
| `ipc` | 1 个发布进程和 1～3 个订阅进程 | 逐订阅者统计吞吐、丢包、延迟和完整性 |
| `concurrent` | 同一节点图分进程或组合运行 | DDS 发现、线程调度、各级收发 |
| `restart` | 每轮重建整个节点图，交替以 SIGINT、SIGTERM 退出 | 启动耗时、退出码、PID 回收、资源变化 |
| `recovery` | 仅替换目标所在进程，其余进程持续运行 | 存活进程心跳、数据源进度、替换后重新收发 |
| `soak` | 在同一时间窗口持续运行并周期采样 | 数据停滞、进程退出、资源增长 |

### 大消息和混合负载

```sh
./robot-bench --mode ipc --size 1M --rate 10 --subscribers 1 --transport udp --duration 3
./robot-bench --mode ipc --size 1M --rate 10 --subscribers 1 --transport shm --duration 3
./robot-bench --mode ipc --size 1K --rate 100 --subscribers 3 --qos best_effort --duration 3
./robot-bench --mode concurrent --workload mixed --processes 5 --transport shm --duration 3
./robot-bench --mode concurrent --workload mixed --processes 5 --transport udp --duration 3
```

`--size` 是 `UInt8MultiArray.data` 的字节数，包含 40 字节测试帧头，范围为 64 B 至 4 MiB。`K`、`M` 分别按 KiB、MiB 换算。序号、单调时钟时间戳和可重算内容用于校验。默认 QoS 为 `reliable`、`volatile`、Keep Last 深度 8；`mixed` 模式默认深度 **32**（camera 2.76 MB 帧的 writer/reader 需要，显式 `--depth` 可覆盖）。每次运行只配置一种传输，UDP 限定在 `127.0.0.1`。默认 ROS 域为 82，避免与其他测试共享域或同时占用回环网络。

UDP profile 当前默认使用 `receiveBufferSize=4194304`、`maxMessageSize=65000`，以覆盖 ROCK 4D 的 1 MiB 单消息和高 BDP 回环场景；与历史结果比较时，旧值分别是 `212992` 和 `16384`。

`light` 是进程测试的默认负载。`mixed` 同时发布 900 KiB 点云（10 Hz）、512 B IMU（200 Hz）和 1280 × 720 × 3 B 图像（timer 目标 30.05 Hz，补偿约 0.05% 的窗口/timer 量化后实际 ≥30 Hz）。模拟处理节点把结果传给决策、控制、底盘和反馈节点。算法只做内容校验和合成计算，数据量及目标频率可复现，不能据此推算真实感知算法耗时。
`mixed` 的 SHM profile 默认 `segment_size=67108864`（64 MiB，原 16 MiB），用于吸收启动首秒 2.76 MB 大帧的冷缓冲；无需更改 UDP 路径。
UDP 的 localhost 数据路径带有 IPv4 loopback 直投 fast path：当源/目的均为 127/8、目标端口只有一个 UDP 绑定时，`sendto` 直接写入目标 smoltcp RX buffer（保留源端口、RX 限制与 wakeup）；目标 RX 满或端口复用不唯一时回退标准 IP/loopback 路径。该优化使 mixed UDP camera 从约 28.5 Hz 提升到 30+ Hz，并把 decision→control 从秒级降到毫秒级。

### 自动参数矩阵

`matrix.py` 把单变量扫描写成可直接重放的命令。每个用例要求一个新的输出目录；
即使用例非零退出或超时，也会保留完整日志并将其记录为失败，默认让矩阵最终非零退出。

```sh
python3 matrix.py --list
python3 matrix.py --output matrix-results             # 全部 14 个去重用例
python3 matrix.py --output matrix-results --sweep size
python3 -m unittest -v test_matrix.py                # 矩阵编排自身的离线测试
```

扫描维度为 `size`、`rate`、`subscribers`、`transport`、`qos` 和 `mixed`，重复参数只运行一次。
所有用例（包括 `best_effort`）都要求严格 0 丢包。真实 Linux 内核上的 `best_effort` publisher 在第一次
真实 `send()` 时，会先用独立消息 buffer 发送一帧 `seq=0` 预热帧，再发送 `seq=1` 的首个测量样本；
接收端忽略 seq0 预热帧、不计入统计。这样 fresh match 后第一次真实写入不再是被丢弃的 `seq=1`。
StarryOS（`uname` release `10.0.0`）的 `best_effort` 不丢首帧且不接受该预热时序，因此仅在 Linux
启用；`reliable` 路径不需要也不发送预热帧。此前临时放宽 best_effort 启动样本上限（3.5%）的口径已删除。
每轮所有 worker 退出后，supervisor 会删除本轮新创建的
`fastrtps_port*` 文件并打印 `CLEANED_SHM`；运行前已存在或非 Fast DDS 的文件不删除。
在 ROCK 4D 上做 Issue #70 的 CPU 隔离复现时，可在启动 `robot-bench` 前设置
`ROBOT_BENCH_WORKER_CPUS=0,1,2,3,4,5,6`：工作进程（以及它们的线程）被限制在
Cortex-A53 0–3 和 Cortex-A72 4–6，把 CPU 7 留给内核网络中唯一的协议执行器。
不设置该变量时保持全部 CPU 可用。

### 并发、启停与故障恢复

```sh
./robot-bench --mode concurrent --processes 5 --executor single --duration 3
./robot-bench --mode concurrent --layout composed --executor multi --duration 3
./robot-bench --mode restart --processes 5 --cycles 2 --duration 3
./robot-bench --mode recovery --processes 5 --target feedback --signal kill --cycles 2 --duration 3
./robot-bench --mode soak --processes 5 --duration 60 --interval 2
```

基础图有 10 个节点。`--processes` 为 1～20，少于 10 时按顺序轮流分配节点，多于 10 时增加底盘反馈订阅者。`--layout composed` 把同一张图放进一个进程。`--executor multi` 使用两个执行线程。故障注入会终止目标节点所在的整个进程。例如 5 进程时 `feedback` 与 `estimate` 同组，10 进程时 `feedback` 独占一个进程。分组见 `manifest.json` 的 `groups`。

`--duration` 的单位为秒。`restart` 每轮运行一个窗口，`recovery` 先运行一个基线窗口，每次注入后再运行一个窗口。`--stagger-ms` 默认为 150，设为 0 可取消启动间隔。`--ready-timeout` 只限制发现等待，无法替代主机对串口的独立监控。

### 压力用例与已知现象

`./smoke.sh --stress stress-results` 会在默认短测后追加 UDP 混合负载、10 进程持续运行、10 进程故障恢复及 20 进程并发。当前构建下 13 项全部通过；20 进程用例使用 `--depth 32 --stagger-ms 1000 --ready-timeout 180 --stop-timeout 60`。排查问题时建议分开运行并从主机记录串口输出。

```sh
./robot-bench --mode recovery --processes 10 --target feedback --cycles 2 --duration 3 --ready-timeout 23
./robot-bench --mode concurrent --processes 20 --duration 3 --depth 32 --stagger-ms 1000 --ready-timeout 180 --stop-timeout 60
```

在早期 ROCK 4D 的 StarryOS `a3f816b16-pr5-18f7ec23f` 构建上，13 组短测中 10 组通过，1 组失败，2 组中断。以下为当时的历史现象（已被后续修复覆盖）。

- 5 进程混合负载运行 3 秒。图像目标为 90 帧，UDP 发出 31 帧、收到 9 帧，SHM 发出并收到 90 帧。两种传输下点云和 IMU 均收齐。
- 20 进程约 22 秒后全部就绪并开始收发，随后失去串口响应。当前修复：20 participant 需要 `--stagger-ms 1000` 才能稳定完成 discovery；StarryOS 上 worker 写出最终 `end` 后在 main 线程直接 `_exit`（跳过 20 participant 下会阻塞的 Fast DDS teardown），`split20` 现已在 3s 窗口内 0 丢并通过 verify。
- 10 进程 SHM 短测退出后观察到 Fast DDS 文件残留。`bench.py` 现在会在所有 worker 回收后清理本轮新创建的 `fastrtps_*` 共享内存段和 `sem.fastrtps_*` 信号量（仅删除本轮新建的文件，保留已有文件）并记录 `CLEANED_SHM`。

## 复核结果

`./robot-bench verify 结果目录` 只依赖 Python 标准库，可在主机复核实板数据。成功返回 0。默认允许丢包率为 0，超出阈值、缺失必要日志或退出异常都会返回非零。若没有 `summary.json`，请保留已有文件和串口日志，标为未完成。复核失败或中断的历史样本时，预期返回非零。

| 文件 | 用途 |
| --- | --- |
| `manifest.json`、`transport.xml` | 核对参数、节点分组、可执行文件哈希和实际配置的 DDS 传输 |
| `round-*/w*-g*.log` | 查看发现等待、就绪时间、心跳、收发计数和最终统计 |
| `round-*/processes.json`、`round-*/resources.jsonl` | 检查测量窗口、信号、PID、退出状态及资源采样 |
| `summary.json` | 逐链路汇总和失败原因 |

请同时报告目标频率、实际发布频率和接收频率。丢失率以发布端实际发送数为分母。延迟从发布端构造帧前计至订阅回调入口，包含填充和传输开销，P95、P99 由固定大小的直方图估算。恢复时各代进程的计数范围不同，不用最终计数推算跨故障丢包率。`restart_ms` 从发出信号计到新窗口起点，业务恢复还需要查看新进程收发记录。

CPU 以一个逻辑核为 100%，RSS 汇总可能重复计算共享页。回环字节数和 `/dev/shm` 文件数是系统级统计。不可用的指标记为 `null`。提交测试记录时请附板卡、系统版本、运行包校验值、完整命令、结果目录和串口日志。短测用于复现，长期稳定性需另行验证。
