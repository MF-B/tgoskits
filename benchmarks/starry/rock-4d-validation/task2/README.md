# ROCK 4D 上的 ROS 2 daemon 停止与重启验证

`ros2 daemon stop` 需要收到完整的 XML-RPC 应答。daemon 退出时，已经排入监听队列的连接也需要及时结束，否则客户端可能一直等待。套接字选项 `SO_LINGER` 的基础实现采用 [#41](https://github.com/MF-B/tgoskits/pull/41)，本项检查 TCP 关闭路径和 daemon 连续重启。

## 1. TCP 关闭行为

监听端关闭、应答发送和双方正常交换 FIN 有不同的可观察结果。[TCP 回归用例](../../../../test-suit/starryos/qemu/system/bugfix-tcp-half-close-shutdown/src/main.c)分别检查这三种情形。完整运行应输出 `TEST PASSED` 并以 0 退出。

### 1.1 监听队列与应答

[监听表](../../../../net/ax-net/src/listen_table.rs)的 `unlisten()` 取出队列中尚未 `accept` 的子连接。对已建立或进入 `CloseWait` 的连接，协议栈需要发出复位并回收句柄。用例先确认监听端已可读，再关闭监听端，检查仍在队列中的客户端能收到 `ECONNRESET`。

[TCP 写端关闭路径](../../../../net/ax-net/src/tcp.rs)在 `SHUT_WR` 时检查发送队列。若仍有数据，释放套接字锁后调用 [`flush_egress()`](../../../../net/ax-net/src/lib.rs)，等待协议执行器完成本地发送处理。这个等待不代表对端已经确认收到数据。`check_shutdown_reply()` 另从客户端核对两段写入的 `headerbody` 是否完整，覆盖零等待关闭紧跟在 `SHUT_WR` 之后的情况。

### 1.2 正常关闭时的未读数据

`check_fin_with_unread_data()` 先用 `MSG_PEEK` 确认接收端仍有 4 字节未读，再让双方交换 FIN。此时 `poll()` 应返回 `POLLIN` 且不含 `POLLERR`，`SO_ERROR` 应为 0。客户端应先读到完整的 `body`，再次读取才返回 EOF。该检查可发现将正常关闭误报为 `ECONNRESET`（104）的问题。

## 2. ROCK 4D 实板验证

正式验收需要在 #41 合入后同步 `rk3576/integration`，记录实际构建内核的完整提交号，并在同一次启动中保留一份连续四轮的实板日志。**合入后的正式验证尚待执行。** `rev12.bin` 和 `live15.bin` 分别在合入前试启动，每份日志独立覆盖四轮。

### 2.1 板端采集

在 ROCK 4D 上准备 Python 3.10、ROS 2 Humble 和 Fast DDS，将[环境文件](../humble/ros-env.sh)放在 `/root/r4check/humble/ros-env.sh`。使用仅供测试的 ROS 域 49，确认没有旧 daemon。把 [daemon-check.sh](daemon-check.sh) 放到板端独立目录，开启串口日志记录，在该目录执行一次以下命令并保留全部输出。

```sh
sh daemon-check.sh
```

脚本先确认 daemon 未运行，再创建一个持续运行的 `/rock4d_check` 节点，输出 `READY` 和节点 PID。四轮共用该节点，每轮依次运行 `ros2 daemon start`、`ros2 node list`、`ros2 daemon stop`。启动后要确认 daemon 处于运行状态，列表中必须出现完整的节点名。停止命令限时 20 秒，必须输出停止成功消息和 `stop_rc=0`，随后再次确认 daemon 已停止。下一轮的成功启动同时验证了上轮停止后可以重启。

### 2.2 单次四轮日志复核

在本目录运行[核验脚本](verify.py)，将参数替换为实际保存的原始串口日志或保留全部脚本输出的文本文件。该模式只检查指定文件，不读取旧归档。

```sh
python3 -B verify.py --daemon daemon.log
```

`daemon()` 按轮次顺序逐行核对命令、节点名、退出码和状态。缺少任何一轮的证据、重复轮次、命令超时、停止失败或缺少唯一的 `R4_DAEMON_FOUR_ROUNDS_PASSED` 总标记均会非零退出。串口封装提供 `CMD_DONE` 时还会核对其成功退出码。日志通过只能证明该次运行满足上述检查，内核版本需与实际构建和启动记录一同核对。

### 2.3 历史记录

不带参数执行 `python3 -B verify.py` 只核对[旧记录](receipts.txt)。其中 `before-probes` 记录了早期的 `Errno 92`，`final-probes` 是旧版套接字探针结果。`final-daemon` 和 `final-repeat` 是两次各两轮的独立运行，没有逐轮的停止退出码。它们不能拼成一份连续四轮的验收记录。

### 2.4 合并前的临时组合验证

2026-12-15 在同一块 ROCK 4D 进行内存试启动。组合包括上游 #41 的 `6b26e834b` 候选实现、此分支的监听队列及写端关闭改动，以及同时复测的文件系统修正。内核和 AArch64 回归程序的 SHA-256 见 [TCP 三组对照](review.txt)。记录保留用例输出，省略无关的内核调度日志。执行 `python3 -B verify.py --tcp review.txt` 可复核三组记录。

| 环境 | FIN 后 poll 掩码 | SO_ERROR | 读完 4 字节再读 |
| --- | --- | --- | --- |
| Linux x86_64 | 0x2011 | 0 | EOF |
| 原卡默认系统 | 0x2019 | 104 | EOF |
| 临时组合系统 | 0x0001 | 0 | EOF |

临时组合消除了此用例中的错误复位。Linux 同时返回的挂断位在板上没有出现，仍有事件位差异。用例要求可读且无错误，核对内容和最终 EOF，并单独检查未接收的连接复位以及两段应答完整性。

同一次启动下，Python 3.10.4 运行[连续四轮日志](preview-daemon.txt)中的节点，PID 33。四次启动成功，四次均列出 `/rock4d_check`，停止均返回 0 并确认 daemon 未运行。在本目录执行 `python3 -B verify.py --daemon preview-daemon.txt` 可复核。待 #41 合并后仍需按 2.1 节重新采集。

### 2.5 组合内核复测

2026-12-15 在同一块 ROCK 4D 上用 `live15.bin` 再次试启动。TCP 修正来自 `b69a64f20`，`SO_LINGER` 采用 #41 的 `6b26e834b`。本地测试快照为 `bf69c9c04d816bcbca5acb6dece8cde38bb12788`，源码树为 `19a5302ef23d701827d9319345922b98763c6025`，还包含文件系统修正及 #9、#11、#43、#45 的候选代码。试启动时远端集成分支尚未合入 #41。

[TCP 对照与启动记录](live15.txt)列出候选提交、构建参数、镜像和日志摘要。用 `cargo xtask starry build --preset rock-4d` 构建 AArch64 八核镜像，release 优化级别为 1，关闭 LTO。U-Boot 从 `mmc 1:3` 加载 12,619,776 字节，内存 CRC32 为 `5d031b11`，与构建产物一致。记录中的时间取各段串口内核消息的首尾时间，不作为用时统计。

Linux 和默认内核沿用第 2.4 节的对照数据。此次 `fin2` 在回环地址上测得 `revents=0x1 SO_ERROR=0`，读出全部 4 字节后才收到 EOF。挂断位仍与 Linux 的 `0x2011` 有差异。监听队列中的未接收连接按预期复位，客户端完整读到分两段写入的应答。

同一次启动下的[四轮日志](live15-daemon.txt)来自一次 `sh daemon-check.sh` 调用，保留从 Python 3.10.4 版本到 `CMD_DONE0` 的程序输出，剔除串口颜色控制和穿插的内核日志。ROS 2 Humble 使用 Fast DDS、本机回环和域 49。PID 69 的 `/rock4d_check` 在四轮中均可见，每次 `ros2 daemon stop` 均在 20 秒限时内返回 0，随后状态均为已停止。在本目录分别核对 TCP 对照和本次连续四轮记录。

```sh
python3 -B verify.py --tcp live15.txt
python3 -B verify.py --daemon live15-daemon.txt
```
