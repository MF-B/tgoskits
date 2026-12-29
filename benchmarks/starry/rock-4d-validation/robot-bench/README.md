# robot-bench · ROCK 4D ROS 2 实板测试

`robot-bench` 用真实的 ROS 2 Humble 节点和 Fast DDS 测试本机通信、进程启停和故障恢复。点云、IMU、图像及底盘反馈由程序生成。只需 ROCK 4D、SD 卡和串口调试器，无需外接传感器或底盘。程序使用独立的话题命名空间，不向真实设备发送控制指令。

**首次运行请用 `./smoke.sh`。** 默认短测最多启动 5 个工作进程；`--stress` 会增加 10/20 进程用例，属于高负载场景，请保留主机串口日志。20 进程用例需要 `--stagger-ms 1000`（`smoke.sh --stress` 已配置；默认 150ms 在 20 participant 下可能发现超时）和 `--starry-fast-exit`（仅 StarryOS 生效；`smoke.sh --stress` 只为 split20 显式开启，其余用例正常退出），soak10 使用 `--stop-timeout 60`。若失败后出现串口无响应，先确认没有残留 `robot-worker` 进程，必要时断电复位。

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

### 预热、正常退出与 SHM 归属

`--warmup auto|on|off`（别名 `--warmup-mode`）控制 `best_effort` 的窗口前预热，默认 `auto`。真实 Linux 内核上的
`best_effort` 在发现完成（打印 `ready` 之前）由每个 publisher（源节点及 relay 节点）用独立
buffer 发送一帧 `seq=0` 预热帧；此时尚在 `window.start` 之前（supervisor 在全部 worker 就绪后
至少再等 150 ms 才开始窗口）。接收端忽略 `seq=0`，不计入 `received`/丢包/时延，也不增加
`sent` 或更新 `first_ns`/`last_ns`；预热不会占用窗口时间或速率/丢包计数。`auto` 与 `on` 只在
真实 Linux 内核启用；StarryOS（`uname` release `10.0.0`）始终不预热（显式 `on` 也被 uname
门控关闭）；`on` 用于在 Linux 上显式声明预热（`reliable` 使用 `on` 会报错），`off` 用于冷启动
对照（Linux `best_effort` 可能因此丢首帧，可用 `--max-loss-pct` 记录）。`manifest.json` 的
`warmup_mode`/`warmup_enabled` 记录请求与生效值，控制台 `CONFIG` 行也打印 `warmup_enabled` 与
`starry_fast_exit_enabled`；worker `end` 事件中每个节点记录 `warm_sent`、`warm_ns`，每个输入记录 `warm_received`，顶层记录
`warmup`。冷启动与预热结果应分开保存和比较：

```sh
./robot-bench --mode ipc --size 1K --rate 100 --subscribers 3 --qos best_effort --warmup auto --output warm-run
./robot-bench --mode ipc --size 1K --rate 100 --subscribers 3 --qos best_effort --warmup off --max-loss-pct 100 --output cold-run
```

`--starry-fast-exit` 默认关闭，且只在 StarryOS（release `10.0.0`）生效：worker 写出最终 `end`
后跳过 executor/Fast DDS teardown 直接 `_exit`，用于规避 20 participant 下
`rclcpp::shutdown()` 可能阻塞的 `split20`。`smoke.sh --stress` 只为 `split20` 显式传该选项；
其他用例（包括普通 StarryOS 运行）走正常析构与 `rclcpp::shutdown()`；Linux 即使传了该选项也
保持正常退出。快速退出会跳过 teardown 并可能留下 SHM 对象，因此只应作为明确的诊断/压力开关，
不作为默认退出方式。

正常退出时 supervisor 发送 SIGTERM/SIGINT 并轮询回收，回收前对仍存活的 worker 采样
`mmap`/`futex`（记录在 `processes.json` 的 `shutdown`）。测量期间每个 `resources.jsonl` 样本
额外记录 `shm_maps`（Fast DDS SHM 映射数）、`mmap_regions`（全部映射数）、`futex_waiters`
（当前阻塞在 futex 的线程数）；不可观测的字段为 `null`。当前 StarryOS 内核提供
`/proc/<pid>/maps`，归属证据仍可采集；但 `task/*` 不提供 `wchan`/`syscall`，因此 StarryOS 上
`futex_waiters` 为 `null`。若板的构建缺少 `maps` 或 `/proc` 扫描不完整，则归属证据为空、
相关观测为 `null`，清理会因“无法确认归属”而跳过。

SHM 清理不再按全局文件名差集删除。每轮在启动 worker 前和回收后分别保存 `/dev/shm` 中
`fastrtps_*`、`sem.fastrtps_*` 的名字及 `dev/ino/mtime` 快照；运行期间周期采样本轮 worker 的
`/proc/<pid>/maps`（包含 `(deleted)` 映射）和已打开 fd，建立“对象→本轮 worker PID、inode”
证据。只有同时满足以下条件的新对象才会被删除：pre 与 post 快照都成功；运行前不存在且没有
复用运行前的名字或 inode；至少一个本轮 worker 被观测到映射/打开该 inode；清理时完整 `/proc`
扫描确认没有存活进程仍在使用该对象。unlink 前还会再次 `lstat` 复核 inode。`processes.json` 的
`cleanup.shm` 分别保存 `pre`、`post`、`new`、`reused`、`observed`、`live_scan`、`live_users`、
`owned`、`removed`、`kept` 原因与 `skipped` 全局原因（`live_scan` 含 `processes`/`references`
计数）；控制台 `CLEANED_SHM` 只列实际删除的对象，
`SHM_STATE`/`SHM_UNRESOLVED` 给出前后状态与未清理对象的原因。任何不确定（快照失败、`/proc`
扫描不完整、Starry 缺少 maps、名字/inode 复用、残留被其他存活进程映射）都会跳过删除；此时
请先确认没有其他进程使用 `SHM_UNRESOLVED` 中的对象，再手工清理，不要直接
`rm /dev/shm/fastrtps_*`。
归属判断依赖 ROS 域的隔离：若在同一域（默认 82）并行运行其他 DDS 进程，对象可能被本轮 worker
映射而增加误判风险；请为并行测试配置不同 `--domain` 或串行运行。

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
所有用例（包括 `best_effort`）都要求严格 0 丢包；`best_effort` 的窗口前预热、冷启动和
StarryOS 快速退出选项见上一节。SHM 清理只删除能确认属于本轮的对象（详见上一节及
`processes.json` 的 `cleanup.shm`），无法确认时保留并打印原因。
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

`./smoke.sh --stress stress-results` 会在默认短测后追加 UDP 混合负载、10 进程持续运行、10 进程故障恢复及 20 进程并发。20 进程用例使用 `--depth 32 --stagger-ms 1000 --ready-timeout 180 --stop-timeout 60 --starry-fast-exit`（最后一项仅 StarryOS 生效；其余用例走正常退出）。排查问题时建议分开运行并从主机记录串口输出。

```sh
./robot-bench --mode recovery --processes 10 --target feedback --cycles 2 --duration 3 --ready-timeout 23
./robot-bench --mode concurrent --processes 20 --duration 3 --depth 32 --stagger-ms 1000 --ready-timeout 180 --stop-timeout 60 --starry-fast-exit
```

在早期 ROCK 4D 的 StarryOS `a3f816b16-pr5-18f7ec23f` 构建上，13 组短测中 10 组通过，1 组失败，2 组中断。以下为当时的历史现象（已被后续修复覆盖）。

- 5 进程混合负载运行 3 秒。图像目标为 90 帧，UDP 发出 31 帧、收到 9 帧，SHM 发出并收到 90 帧。两种传输下点云和 IMU 均收齐。
- 20 进程约 22 秒后全部就绪并开始收发，随后失去串口响应。当前修复：20 participant 需要 `--stagger-ms 1000` 才能稳定完成 discovery；仅 `split20` 这类 20 participant 的 StarryOS 压力用例显式传 `--starry-fast-exit`（写出最终 `end` 后跳过会阻塞的 teardown），其他用例（包括普通 StarryOS 运行和 Linux）恢复正常的析构与 `rclcpp::shutdown()`。快速退出可能留下 SHM 对象，归属与清理见“预热、正常退出与 SHM 归属”。
- 10 进程 SHM 短测退出后观察到 Fast DDS 文件残留。`bench.py` 现在只清理能确认属于本轮的 `fastrtps_*` 共享内存段和 `sem.fastrtps_*` 信号量，分别记录清理前后快照与归属证据（`cleanup.shm`），无法确认时保留并打印 `SHM_UNRESOLVED`。

## 复核结果

`./robot-bench verify 结果目录` 只依赖 Python 标准库，可在主机复核实板数据。成功返回 0。默认允许丢包率为 0，超出阈值、缺失必要日志或退出异常都会返回非零。若没有 `summary.json`，请保留已有文件和串口日志，标为未完成。复核失败或中断的历史样本时，预期返回非零。

| 文件 | 用途 |
| --- | --- |
| `manifest.json`、`transport.xml` | 核对参数、模板版本 `template_version`、预热/快速退出生效值（`warmup_mode`/`warmup_enabled`、`starry_fast_exit_enabled`）、节点分组、可执行文件哈希和实际配置的 DDS 传输 |
| `round-*/w*-g*.log` | 查看发现等待、就绪时间、心跳、收发计数、`warm_sent`/`warm_ns`/`warm_received` 和最终统计 |
| `round-*/processes.json`、`round-*/resources.jsonl` | 检查测量窗口、信号、PID、退出状态、`cleanup.shm` 归属与清理、`shutdown` 的 mmap/futex，以及每份资源样本的 `shm_maps`/`mmap_regions`/`futex_waiters` |
| `summary.json` | 逐链路汇总和失败原因 |

请同时报告目标频率、实际发布频率和接收频率。丢失率以发布端实际发送数为分母。延迟从发布端构造帧前计至订阅回调入口，包含填充和传输开销，P95、P99 由固定大小的直方图估算。恢复时各代进程的计数范围不同，不用最终计数推算跨故障丢包率。`restart_ms` 从发出信号计到新窗口起点，业务恢复还需要查看新进程收发记录。

窗口与排空要分开看：3 秒 mixed UDP（camera target 30.05 Hz）实测 89 发 / 89 收，按 3 秒窗口折合 29.667 Hz；其中末帧在窗口结束后约 10.7 ms 才收到（窗口内 88 帧 + 排空 1 帧，summary 的 `last_ns` 与 `processes.json` 的窗口可核对）。30.05 Hz 是为补偿 30 Hz timer 约 0.05% 窗口量化（30.00 Hz 长测为 1799/1800 = 29.983 Hz）的目标值，不是短窗口的测量值。30 分钟 54074/1800 = 30.041 Hz（mixed UDP）和 54089/1800 = 30.049 Hz（mixed SHM）来自 fastpath5 + 旧 worker；pre-review 的 fastpath6 + worker 09fab3d0 只做了 3 秒 strict-zero matrix/qos/stress，未重跑 30 分钟。review-fix 后的内核 8afc22c1 + worker 7bdc8c22 已补同条件 30 分钟长测：**54074/54074 = 30.041 Hz，全链路 0 丢，verify PASS**（证据 `validation/ros2-udp-review-20261229/long30/`）；汇报时仍按实际测试版本标注。

CPU 以一个逻辑核为 100%，RSS 汇总可能重复计算共享页。回环字节数和 `/dev/shm` 文件数是系统级统计。`mmap_regions`/`shm_maps`/`futex_waiters` 来自 `/proc/<pid>/maps` 与 `task/*/wchan|syscall`；当前 StarryOS 不提供 `wchan`/`syscall`，故 `futex_waiters` 为 `null`。若构建缺少 `maps` 或 `/proc` 扫描不完整，则 `shm_maps`/`mmap_regions` 为 `null` 且 SHM 归属无法确认、清理跳过。不可用的指标记为 `null`。提交测试记录时请附板卡、系统版本、运行包校验值、完整命令、结果目录和串口日志。短测用于复现，长期稳定性需另行验证。
