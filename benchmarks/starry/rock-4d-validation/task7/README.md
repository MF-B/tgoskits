# ROCK 4D 双模型并发基准

本目录提供双模型基准和验证工具。RK3576 的调度与监控由 #43 提供。[独立观测补丁与回放说明](trace/README.md)用于验证在途区间和 GEM 回收，构建默认内核不会应用该补丁。当前实测使用合并前的临时组合镜像。待 #43 合入后还须同步 `rk3576/integration`，核对 ABI 并复测。旧提交 `f93ab07d2` 的记录来自串行调度版本，不能用于本次验收。

实测记录包括[一小时双模型基准](premerge/README.md)、[逐组数据和设备事件摘录](premerge/observations.txt)及[保留共享映射的回收附测](trace/README.md#4-保留共享映射的回收附测)。附测单独计时，未计入基准吞吐。

## 1. 板端采集

脚本在同一次启动中依次生成单跑参考输出、完成性能对比、长测与资源回收探测。请独占 NPU，以具有 `CAP_SYS_RAWIO` 的身份运行。设备出现故障时保留失败目录和内核日志。

### 1.1 模型与构建

A 使用板卡 `/opt/rk3576-npu-demo/` 中的 `tennis-rk3576-heads-fp16.rknn`、`input.ppm` 和 `librknnrt.so`。B 使用 [RK3576 MobileNet V1](https://github.com/airockchip/rknn-toolkit2/blob/42aa1d426c0a9e0869b6374edba009f7208a1926/rknpu2/examples/rknn_api_demo/model/RK3576/mobilenet_v1.rknn)，在板端工作目录保存为 `mobile.rknn`。两个模型共用同一张 640×640 P6 图像，B 用最近邻采样至 224×224。主机在本目录使用匹配板端 RKNN 2.3.2 的头文件编译。

```sh
aarch64-linux-gnu-gcc -O2 -Wall -Wextra -Werror -std=gnu11 -rdynamic \
  -I"$RKNN_INCLUDE" bench.c -ldl -pthread -o bench
aarch64-linux-gnu-gcc -O2 -Wall -Wextra -Werror -std=gnu11 lifetime.c -o lifetime
aarch64-linux-gnu-readelf --version-info bench lifetime | grep GLIBC_
```

原板运行库可加载依赖 GLIBC_2.34 的程序，但不提供 GLIBC_2.38。保持上述 GNU C11 构建选项及源码中的 `_DEFAULT_SOURCE`，核对 `bench` 使用 `strtol@GLIBC_2.17`，避免交叉编译器引入 `__isoc23_strtol@GLIBC_2.38`。

将 `bench`、`lifetime`、`run.sh` 与 `mobile.rknn` 放在同一目录。板端需提供 `sh`、`sha256sum`、`cp`、`mkdir` 和可写空间。若有原板的 `/opt/ros2-loopback/lib/ld-linux-aarch64.so.1`，脚本会显式加载它。记录内核提交、板卡、运行库和采集设置，保留运行目录。输出目录须为新路径。脚本用 `cp -L` 把真实模型复制到输出目录，不再创建 `mobile.rknn` 软链，因为封存器会拒绝符号链接。

普通基准运行 `sh run.sh trial-01 3600`。若要执行第 2 节的严格复核，按[观测步骤](trace/README.md)构建临时镜像并运行 `sh run-traced.sh trial-02 3600`，每组独占新目录。

脚本对模型、图像、运行库、两个可执行文件和 `A.ref`、`B.ref` 记录 SHA-256，并在运行结束时重新校验。任一进程失败或文件变动都会中止整批，只有成功才会生成 `complete`。模型、参考输出和逐帧日志留在测试环境。

### 1.2 负载与判定

`bench.c` 使用 `rknn_set_core_mask` 固定核心。先分别单跑 A 和 B 建立一份参考输出，再对每帧按输出索引逐字节比较，包括两帧预热。A、B 的总长度分别应为 3,588,000 和 2,002 字节。并发进程在预热后通过本轮独有的 `.ready` 文件会合。

| 场景 | 日志前缀 | A 的掩码与帧数 | B 的掩码与帧数 |
| --- | --- | --- | --- |
| 单模型独立运行 | `soloa`、`solob1`、`solob2` | 1，40 帧 | 分别用 1 和 2，各 800 帧 |
| 双模型同核 | `same` | 1，40 帧 | 1，800 帧 |
| 双模型异核 | `split` | 1，40 帧 | 2，800 帧 |
| 持续异核并发 | `soak` | 1，默认 3,600 秒 | 2，默认 3,600 秒 |

最后一个参数是 soak 的验收目标秒数；采集脚本给两个进程各请求“目标 + 5 秒”，以吸收 A/B 启动偏斜，`complete` 仍记录目标值。短测只用于检查采集路径，正式长测至少保留一小时。复核严格按实测帧窗口判定：每个进程从第 0 帧开始到末帧结束都须达到目标，A/B 两个实测窗口的共同交集也须达到目标；同时报告两个窗口与交集。`MEM` 只用于内存统计，不能用首尾 MEM 采样延长窗口或代替共同交集。每个进程持续使用同一个上下文。每 10 秒及首尾的 `MEM` 行记录单调时钟、`/proc/self/status` 的 `VmRSS`、`/proc/meminfo` 的 `MemAvailable`，单位为 ns 和 KiB。复核持续增长时应结合整条曲线、驱动资源记录和空闲背景内存，系统内存变化本身无法定位 GEM 泄漏。

## 2. 离线复核

把运行目录的日志、轨迹和 `complete` 复制回主机。在本目录执行以下命令。普通基准仅验证用户态结果和驱动计数。严格检查要求独立的设备与回收证据，缺失时返回非零。

```sh
python3 -B verify.py trial-01
python3 -B trace/convert.py trial-02
python3 -B verify.py trial-02 --require-hardware
```

### 2.1 性能统计

每条 `R` 记录帧号、输入开始、`rknn_run` 开始与结束、取回输出结束、总字节数、比较标志、成功提交数和执行时间之和。四个用户态时间戳来自 `CLOCK_MONOTONIC`，单位为 ns。负帧号只用于预热。按模型分别计算首帧开始到末帧结束的吞吐量，以及输入开始到取回输出的单帧延迟，P95 取升序第 `ceil(0.95 × N)` 项。

按 #43 的 `ab7240a71` 版本，每个进程独立打开 `/dev/dri/card1` 的监控描述符，通过 `READ_NPU_STATS` 读取 29 个 u64。脚本用 `STATS begin/end` 的差值统计驱动返回的 Busy 次数，依次列出布局、查找、提交、GEM 和清理五类计数（下标 1、3、5、7、9）。下标 12、13 给出排队次数与累计等待 ns。成功提交数用下标 10 和 17 与逐帧采集交叉检查。下标 11 是成功掩码的按位或，不能做减法。

`bench.c` 通过 `-rdynamic` 拦截 RKNN 的同步提交，读取 `RknpuSubmit.hw_elapse_time`（偏移 48，µs）和 `core_mask`（偏移 56）。执行时间是驱动从清中断、下发到轮询完成的计时，包含软件开销。未重新提交 Busy 请求。缺帧、字节不一致、错误掩码、统计不全、超时或隔离都会使复核失败。

### 2.2 硬件并行

`rknn_run_overlap_ms` 只计算用户态调用区间的交集。累计执行时长或用户态重叠都无法证明硬件并行。#43 的运行统计没有导出每次提交的设备时间戳。严格复核需要用同一单调时钟记录独立的设备事件，按提交顺序导出 `hardware.csv`，表头为 `tag,frame,mask,start_ns,end_ns,done_ns`。记录 `samea`、`sameb`、`splita`、`splitb`、`busy` 的测量段，每个成功提交保留一行。

| 字段 | 采样点 |
| --- | --- |
| `start_ns` | 驱动写入启动寄存器并返回后 |
| `end_ns` | 最后一次读到未完成状态之前。首次轮询即完成时保留原始零值，计入 `first_poll_complete` |
| `done_ns` | 驱动确认预期完成中断后 |

脚本核对每帧的参考提交数、核心掩码、记录顺序和帧边界。同核要求两路所有 `[start_ns, done_ns)` 均无交集，包括首次轮询已完成的提交。异核只取 `end_ns` 非零的 `[start_ns, end_ns)`，要求至少有一次交集。前者给出从下发返回到观测完成的交叠上界，后者给出已确认的在途交叠下界。二者都不能确定计算单元在同一时钟周期执行了多少运算。严禁用用户态时间补全设备事件。运行 `python3 -B test_hardware.py` 可离线核验这些判据。

## 3. 资源回收

普通退出和最后关闭用可重新分配的设备配额验证。忙时关闭另设独立试验，防止后续请求触发清理后掩盖问题。

### 3.1 正常设备

`lifetime.c` 按当前 `GemPool` 每个打开实例 1,024 个、设备 4,096 个对象的上限，用四个实例占据 4,095 个 4 KiB 页面。子进程拿走最后一个名额时，独立探针必须得到 `ENOMEM`。分别让子进程正常退出、由父进程发送 `SIGKILL`、关闭 `dup` 后的最后一个描述符。每次均要求恰好能重新申请一个对象。最后一种在子进程仍存活时检查，避免进程退出掩盖错误。

`busy` 在独立打开实例上持有一个未导出、未映射的 8 MiB GEM。首次测量提交唤醒另一线程，该线程等待至少 0.5 ms 再关闭它。拦截器在提交返回后暂缓下一次请求约一秒，仅读取已有监控描述符和内存信息。按当前 #43 实现，读取监控不会重试清理。只有关闭操作全过程落入首个提交已确认的在途区间，且期间无额外普通 DRM 请求，本轮才有效。等待时长、清理调用次数和空闲内存都不能证明这一点。

将该 GEM 的最后外部引用释放时刻、实际 DMA 释放时刻、关闭到采样结束间后续普通设备请求数和字节数导出为单行 `reclaim.csv`，表头为 `state,refs_end_ns,freed_ns,later_requests,dma_bytes`。正常状态记为 `Operational`。要求后续请求为零，在途任务和相关引用均结束后，观测窗口内已释放该 GEM。如果没有对应的生命周期记录，不填写推测值。独立 GEM 与执行中的任务没有引用关系，可能在任务完成前就已释放。此项不能验证任务仍引用该 GEM 时的延期清理分支。

### 3.2 隔离状态

若 `STATS` 下标 15 增加或内核记录 `Quarantined`，停止本轮，保留驱动日志。按 #43 策略，无法确认安全停机时允许保留 DMA。将驱动证实的保留量单列到 `quarantine.csv`，表头为 `tag,dma_bytes`。脚本会单独报告并拒绝把该轮当作正常回收验收。当前统计接口不提供隔离字节数，缺失时记为未知，不能推定为零或泄漏。
