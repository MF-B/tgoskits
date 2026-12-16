# ROCK 4D ROS 2 跨机服务发现

此前 RK3588 测试中，IP 可达时仍曾发生 ROS 2 服务发现超时。容器网络、DDS 网卡和初始对端同时变化，难以判断影响因素。需要在同一台主机与 ROCK 4D 上分别对照。前置为任务 10。

## 1. 验证结果

ROCK 4D（RK3576）运行 ChenlongOS。2026-12-15 在同一块板和同一台 PC 上复测了八组配置及断网恢复。各组都完成服务发现，未复现 RK3588 上的超时，无法据此确定此前的根因。冷启动部分沿用 2026-12-13 留存的两轮实板记录。

### 1.1 服务发现

[客户端](probe.py)创建完成后调用 `wait_for_service`，限时 12 秒。初始化期间 DDS 已可交换发现信息，表中等待时间从 `CLIENT_READY` 计起，不含初始化。八组共 [24 次调用](calls.csv)，服务端与客户端的编号和响应内容全部匹配。

| 轮次 | 容器网络 | DDS 配置 | 初始化 ms | 等待 ms | 成功数/请求数 |
| --- | --- | --- | ---: | ---: | ---: |
| A | host | auto | 2166 | 2.24 | 3/3 |
| B | host | bound | 2021 | 2.21 | 3/3 |
| C | host | peers | 2164 | 2.09 | 3/3 |
| D | macvlan | peers | 2321 | 2.31 | 3/3 |
| E | macvlan | bound | 2150 | 2.14 | 3/3 |
| F | macvlan | auto | 2116 | 2.20 | 3/3 |
| G | macvlan | autopeer | 2177 | 2.20 | 3/3 |
| H | host | autopeer | 2172 | 2.14 | 3/3 |

两次冷启动均使用 C 组。第一轮等待 2.12 ms，成功 3/3。第二轮等待 2.19 ms，成功 158/158。[板端记录](server.txt)保留了每次启动从 U-Boot 到进入用户态的标记，以及各次请求的编号和时间。旧版客户端仅在收到唯一的 `ROCK4D/<编号>` 后输出 `RESPONSE_OK`，当时未保存响应原文和发送时刻。离线复核用该成功标记、实测往返时间和板端请求核对这两轮，无法重新读取旧响应的原始字符串。

### 1.2 断网恢复

在 C 组停用 Linux 专用接口 `r4dds`，测的是逻辑断网。[接口和容器记录](link.txt)与[客户端记录](client.txt)的第一列时间均由 PC 记录，单位为 Unix 秒。停用和恢复命令返回时分别为 `1797309573.861`、`1797309584.644`，相隔 10.783 秒。

断网前 3/3 成功。离线期间发出的第 4 至 6 次请求均抵达板端，但客户端未收到有效应答。第 6 次于 `1797309582.374` 发出，恢复后 0.733 秒才超时。恢复后新发的 28 次请求全部成功。首个有效应答对应第 7 次请求，PC 在 `1797309586.587` 记录到应答，距网卡恢复 **1.943 秒**。这段时间包含前一次请求剩余的等待、调用间隔及日志转发时间。

板端服务 PID 为 `296`，容器内客户端 PID 为 `1`。两端分别在启动时生成 `instance`，此后每次板端处理请求、客户端发出请求或确认响应时同时记录 PID 和该标识。两端各自的标识在中断前后均一致。四次 `runc list` 记录也显示宿主 PID 始终为 `8898`，容器创建时间相同。

### 1.3 离线复核

进入本目录执行以下命令。只需要 Python 3 标准库。[核验脚本](verify.py)先读取双方及网卡的逐条记录，再将重算结果与 [CSV](calls.csv) 和[汇总](verify.txt)比对。缺少记录、发现超时、计数不符、响应错误、恢复失败或进程身份变化均会导致非零退出。

```sh
python3 -B verify.py
python3 -B test_verify.py -v
```

`client_log()` 分组核对发现耗时和时间戳，`calls()` 按编号核对发送、板端处理和客户端响应。两端单调时钟起点不同，脚本检查是否存在同一时钟偏移，使每条板端处理记录都落在相应的客户端调用区间。日志只保留毫秒，单端时间差允许 1 ms 舍入误差，跨端区间比较允许 2 ms。PC 采集时间与客户端单调时钟的偏移在每轮内允许波动 100 ms，以容纳输出转发延迟。

`recovery()` 检查断网前至少三次有效调用、断网期间出现实际超时、恢复后在状态复查前收到首个有效响应，并复核至少 28 次恢复后调用。计时使用首个配对成功的应答时间减去恢复时间。对已发出但还没到期的请求，按发送时刻归属并单列 `pending_at_up`。[反例测试](test_verify.py)在临时目录中逐项改坏归档，用独立进程运行同一核验脚本，检查退出状态和错误提示。

## 2. 实板复现

固定域编号、服务名、设备和启动顺序，只在相邻对照中改变一个条件。组合 host 与 macvlan、自动与指定网卡、是否配置初始对端，记录发现时间和请求编号。

### 2.1 环境准备

实验网段使用专用以太网接口。PC 为 `169.254.63.129/16`，板端为 `169.254.63.130/16`。两端装有 ROS 2 Humble 和 Fast DDS。将 [环境文件](../humble/ros-env.sh) 放入板端 `/root/r4check/humble`，核对其库路径。先确保 IP 双向可达。

### 2.2 操作步骤

运行 `python3 make-profiles.py` 生成两端共 8 个 XML。板端把服务端程序、脚本和 XML 放在 `/root/r4check/t3`。分别把下列示例中的 peers 改为 auto、bound、peers、autopeer，Linux 客户端分 host 和 macvlan 两组。auto 使用默认发现，bound 限定网卡，autopeer 指定初始对端，peers 同时限定网卡与初始对端。

```sh
# Board
sh /root/r4check/t3/serve.sh peers

# Linux client with the corresponding DDS interface, after SERVER_READY
export RMW_IMPLEMENTATION=rmw_fastrtps_cpp ROS_DOMAIN_ID=49 ROS_LOCALHOST_ONLY=0
export FASTRTPS_DEFAULT_PROFILES_FILE="$PWD/pc-peers.xml"
export FASTDDS_DEFAULT_PROFILES_FILE="$PWD/pc-peers.xml"
python3 -u probe.py client 0
```

实测使用 WSL2 Linux OCI 容器，经独立虚拟网卡和 UDP 转发连接物理网段。复跑应先确认 Linux 能通过 XML 中的地址双向收包。两次冷启动分别使用 `client 0` 和 `client 150`，后者在连续调用至少 150 秒后结束，归档核对本次记录的 158 次调用。

恢复实验使用 `client 41`。前三次响应通过后，在宿主侧执行 `ip link set r4dds down`，等待约 10 秒再执行 `ip link set r4dds up`，恢复直连静态邻居条目。记录命令返回时刻。断网前、断网时、恢复时和恢复约 5 秒后分别采集 `ip -br link show r4dds` 与 `runc list`，保留同一个服务和客户端直到测试结束。

### 2.3 归档格式

[归档工具](archive.py)用于已有采集文件。它从串口输出中清除穿插的内核日志，核对板端 XML、Linux 网卡模式、双向报文和客户端输出，将逐条记录按实验名加前缀。为保留原件，输出目录必须尚未存在。

```sh
python3 -B archive.py ./captures/matrix-and-recovery ./captures/cold ./new-archive
```

采集文件以 `A` 至 `H`、`cold1`、`cold2` 或 `recovery` 命名。每组需要板端串口的 `.board`、网卡详情 `.nic`、客户端原始输出 `.client` 和 PC 为每行加时间戳的 `.wire`。后者包含 `TRIAL`、两个方向的转发记录和 `RESULT`。冷启动另需两次 `.boot`，恢复实验另需 `recovery.event`。仓库提供已经提取的五份归档文件，复核时无需重新采集。
