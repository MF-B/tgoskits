# robot-bench · ROCK 4D ROS 2 实板测试

`robot-bench` 用真实的 ROS 2 Humble 节点和 Fast DDS 测试本机通信、进程启停和故障恢复。点云、IMU、图像及底盘反馈由程序生成。只需 ROCK 4D、SD 卡和串口调试器，无需外接传感器或底盘。程序使用独立的话题命名空间，不向真实设备发送控制指令。

**首次运行请用 `./smoke.sh`。** 默认短测最多启动 5 个工作进程。实板上曾在 20 进程并发和 10 进程故障恢复期间失去串口响应，需现场复位才能继续。仅在能够保存串口日志并现场复位的开发板上使用 `--stress` 或单独复现这些场景。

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

`--size` 是 `UInt8MultiArray.data` 的字节数，包含 40 字节测试帧头，范围为 64 B 至 4 MiB。`K`、`M` 分别按 KiB、MiB 换算。序号、单调时钟时间戳和可重算内容用于校验。默认 QoS 为 `reliable`、`volatile`、Keep Last 深度 8。每次运行只配置一种传输，UDP 限定在 `127.0.0.1`。默认 ROS 域为 82，避免与其他测试共享域或同时占用回环网络。

`light` 是进程测试的默认负载。`mixed` 同时发布 900 KiB 点云（10 Hz）、512 B IMU（200 Hz）和 1280 × 720 × 3 B 图像（30 Hz）。模拟处理节点把结果传给决策、控制、底盘和反馈节点。算法只做内容校验和合成计算，数据量及目标频率可复现，不能据此推算真实感知算法耗时。

### 并发、启停与故障恢复

```sh
./robot-bench --mode concurrent --processes 5 --executor single --duration 3
./robot-bench --mode concurrent --layout composed --executor multi --duration 3
./robot-bench --mode restart --processes 5 --cycles 2 --duration 3
./robot-bench --mode recovery --processes 5 --target feedback --signal kill --cycles 2 --duration 3
./robot-bench --mode soak --processes 5 --duration 60 --interval 2
```

基础图有 10 个节点。`--processes` 为 1～20，少于 10 时按顺序轮流分配节点，多于 10 时增加底盘反馈订阅者。`--layout composed` 把同一张图放进一个进程。`--executor multi` 使用两个执行线程。故障注入会终止目标节点所在的整个进程。例如 5 进程时 `feedback` 与 `estimate` 同组，10 进程时 `feedback` 独占一个进程。分组见 `manifest.json` 的 `groups`。

`--duration` 的单位为秒。`restart` 每轮运行一个窗口，`recovery` 先运行一个基线窗口，每次注入后再运行一个窗口。20 个独立工作进程的默认启动间隔为 500 ms，其他配置为 150 ms。`--stagger-ms` 可显式覆盖，设为 0 可取消间隔。20 进程的 19 次间隔合计比旧默认值多 6.65 秒。`--ready-timeout` 限制最后一个工作进程启动后的发现等待，无法替代主机对串口的独立监控。

`Round.run()` 在测量结束后逐个发送停止信号，等 `Worker.reap()` 收到退出状态再停止下一个进程。整组共用 `--stop-timeout` 的时间预算，默认 12 秒。工作进程的 `end` 事件出现在执行器停止后，此时 ROS 2 对象析构和进程退出仍可能阻塞。排查时将串口的 `MEASURED`、`STOP`、`REAP` 与同一 PID 对应的工作进程日志一起核对。失败后的强制清理会记录 `cleanup_kill_ns`，不能计入正常退出。

### 压力用例与已知现象

`./smoke.sh --stress stress-results` 会在默认短测后追加 UDP 混合负载、10 进程持续运行、10 进程故障恢复及 20 进程并发。排查失联时建议分开运行并从主机记录串口输出。

```sh
./robot-bench --mode recovery --processes 10 --target feedback --cycles 2 --duration 3 --ready-timeout 23
./robot-bench --mode concurrent --processes 20 --duration 3 --ready-timeout 30
```

在 ROCK 4D 的 StarryOS `a3f816b16-pr5-18f7ec23f` 上，13 组短测中 10 组通过，1 组失败，2 组中断。以下现象供定位问题，尚未确定根因。

- 5 进程混合负载运行 3 秒。图像目标为 90 帧，UDP 发出 31 帧、收到 9 帧，SHM 发出并收到 90 帧。两种传输下点云和 IMU 均收齐。
- 20 进程约 22 秒后全部就绪并开始收发，随后失去串口响应。10 进程恢复用例中，两次新建的反馈进程各收到 35 帧，末次测量与退出记录缺失。两项均未完成。
- 10 进程 SHM 短测退出后观察到两个 Fast DDS 端口文件。需要分开检查进程回收与共享内存对象的生命周期。

### 多轮验证

在同一块板上运行 Linux 和 StarryOS 时，两边使用相同的 `robot-worker`、ROS 2 运行库、传输和负载，分别保存结果。先固定 10 个节点对照 1、5、10 个进程，再对照 20 个节点的 `--layout composed` 和 `--layout processes`。保持其他参数不变，分别改变 `--stagger-ms` 或 `--executor`。复现 `v0.1.0` 的 20 进程启动条件需显式指定 `--stagger-ms 150`，该条件曾在进入测量窗口前失联，务必先保存已有结果。

```sh
./robot-bench --mode concurrent --processes 20 --stagger-ms 500 --duration 3 --ready-timeout 30 --output stagger20
./robot-bench --mode restart --processes 5 --cycles 100 --duration 3 --ready-timeout 23 --output restart100
./robot-bench --mode recovery --processes 10 --target feedback --signal kill --cycles 100 --duration 3 --ready-timeout 23 --output recovery100
./robot-bench --mode soak --processes 10 --duration 7200 --interval 10 --ready-timeout 23 --output soak2h
```

每条命令单独运行，完成后先复制结果并离线复核。长测期间检查各进程心跳中的收发计数、`running` 阶段资源采样和 PID 集合。多轮启停需比较相同阶段的资源水平，并检查 `reaped_ns` 和退出码。退出后的 `after` 样本按空进程组统计，不能单凭其中的零值判断系统资源已全部释放。

在 [#71](https://github.com/MF-B/tgoskits/issues/71) 的同板对照中，用 `v0.1.0` 的启动器在 StarryOS 上运行 10 个进程，即使不注入故障，也出现全部工作进程写出 `end`、父进程等待首个 PID 超时的情况。只改为逐个退出后，10 进程通信、故障恢复和 2 小时长测均通过。完整修复版在 StarryOS 上通过了 100 轮启停和 100 次恢复。

20 进程在 StarryOS 上以 150 ms 间隔启动时仍出现过发现超时。间隔改为 500 ms 后，19 条链路收齐，20 个进程均正常退出。Linux 6.1.84 在两种间隔下均通过，150 ms 间隔下整组退出耗时从约 0.28 秒增至 3.51 秒。以上结果只说明本次实测中错峰启动和逐个退出各自的影响，尚未定位内核或 DDS 内部的具体阻塞点。

## 复核结果

`./robot-bench verify 结果目录` 只依赖 Python 标准库，可在主机复核实板数据。成功返回 0。默认允许丢包率为 0，超出阈值、缺失必要日志或退出异常都会返回非零。若没有 `summary.json`，请保留已有文件和串口日志，标为未完成。复核失败或中断的历史样本时，预期返回非零。

| 文件 | 用途 |
| --- | --- |
| `manifest.json`、`transport.xml` | 核对参数、节点分组、可执行文件哈希和实际配置的 DDS 传输 |
| `round-*/w*-g*.log` | 查看发现等待、就绪时间、心跳、收发计数和最终统计 |
| `round-*/processes.json`、`round-*/resources.jsonl` | 检查测量窗口、信号、PID、退出状态及资源采样 |
| `summary.json` | 逐链路汇总和失败原因 |

请同时报告目标频率、实际发布频率和接收频率。丢失率以发布端实际发送数为分母。延迟从发布端构造帧前计至订阅回调入口，包含填充和传输开销，P95、P99 由固定大小的直方图估算。恢复时各代进程的计数范围不同，不用最终计数推算跨故障丢包率。

新版 `manifest.json` 的 `version` 为 2。`processes.json` 按进程代次增加 `spawn_ns`、`ready_ns` 和 `first_progress_ns`。恢复记录从故障信号发出时刻起算，`ready_ms` 计到新进程端点匹配，`restart_ms` 计到新窗口起点，`progress_ms` 计到首次观察到该进程中各节点都已发送或接收有效消息的心跳。心跳给出首条消息时间的上界。替换进程在窗口开始前就可能收到存活进程发布的消息。

`verify.py` 对恢复和长测的每个窗口检查各节点应有的发送、接收计数是否增长。第 2 版还核对退出是否重叠，在旧进程回收后、替换进程启动前检查全部存活进程的心跳。`progress_counters()` 按节点依赖选择故障期间仍应收发的节点。例如 10 进程配置终止 `feedback` 后，其余 9 个节点都应继续推进。5 进程配置会同时失去 `estimate`，依赖它的下游可以暂停。第 1 版历史结果没有启动时间戳，也允许同时停止多个进程，复核时无法追加这两项判定。缺少 `summary.json` 时输出 `INCOMPLETE` 并返回非零。

CPU 以一个逻辑核为 100%，RSS 汇总可能重复计算共享页。回环字节数和 `/dev/shm` 文件数是系统级统计。不可用的指标记为 `null`。提交测试记录时请附板卡、系统版本、运行包校验值、完整命令、结果目录和串口日志。短测用于复现，长期稳定性需另行验证。
