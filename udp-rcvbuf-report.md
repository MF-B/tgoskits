# UDP SO_RCVBUF 复现与验收

## 复跑

在仓库根目录使用 `nightly-2026-11-13`。Cargo 从 [MF-B/smoltcp 的固定提交](https://github.com/MF-B/smoltcp/commit/2f4d2a0d5831ce9e98d65776f43c1f552740c195) 获取协议栈。

```sh
python3 scripts/task1_udp_rcvbuf_linux.py
cargo test --locked -p ax-net --features host-test --lib rcvbuf_tests -- --nocapture --test-threads=1
cargo test --locked -p ax-net --features host-test --lib
cargo test --locked -p ax-net --features host-test --test std
cargo check --locked -p ax-net --target aarch64-unknown-none-softfloat
```

要复现原版结果，在 `ee5248cdf` 的干净副本中仅复制新增的 `net/ax-net/src/udp/rcvbuf_tests.rs`，并将 `udp.rs` 末尾声明该测试模块的两行一并复制过去。用上面的专项命令将过滤器换为 `rcvbuf_tests::rcvbuf_`。这两项测试先打印实收统计，再因容量断言失败。

## 实测结果

向两个 IPv4 UDP 接收端各发送 400 个带序号的 1,000 B 报文，均在发送结束后开始读取。Linux 使用 `127.0.0.1`，宿主测试使用独立的 smoltcp 发送端、内存网卡和 `ax-net` 接收套接字。每次读取都校验报文长度、序号和内容。

| 环境 | 请求 8 KiB 时读回 | 实收包数 / 载荷 | 请求 128 KiB 时读回 | 实收包数 / 载荷 |
| --- | ---: | ---: | ---: | ---: |
| Linux 7.3.4，`rmem_max` 为 4 MiB | 16 KiB | 7 / 7,000 B | 256 KiB | 113 / 113,000 B |
| 任务起点 `ee5248cdf` | 64 KiB | 65 / 65,000 B | 64 KiB | 65 / 65,000 B |
| 整合后 | 16 KiB | 16 / 16,000 B | 256 KiB | 262 / 262,000 B |

将大档请求改为 64 KiB 后，宿主读回 128 KiB，小档仍为 16 KiB。Linux 的报文内存记账还包括内核开销，实收数量随主机配置变化。

大档积压 262 包后请求 8 KiB，立即读回 16 KiB。旧包按原序、原内容和原来源读完，重发同一批后收到 16 包。另一次只积压 40 包，缩容后发来的探测包被拒收。读走 36 包后，剩下的 4 个旧包和随后获准入队的 12 个新包依次读出。Linux 对照保留 113 包，重发收到 7 包。任务起点始终收到 65 包。

`ax-net` 宿主库测试 175 项、`std` 集成测试 3 项全部通过。上述协议栈提交的 `cargo +nightly-2026-11-13 test --lib` 通过 665 项。AArch64 裸机目标的 `ax-net`、`starry-kernel` 及 smoltcp 有堆和无堆 UDP 配置均通过编译检查。

## 实现和资源边界

原先 `GeneralOptions::set_option_inner` 接受 `ReceiveBuffer` 后直接返回成功，UDP 读回和实际分配都固定为 64 KiB。现在 UDP 在通用选项处理前设置本套接字的接收上限，设置、读回和入队共用同一把套接字集合锁。TCP、raw 和 Netlink 行为保持原样。

- 默认仍为 64 KiB 和 256 个描述符。设置后生效字节数为 `max(2304, 2 × min(request, 212992))`。每 256 B 向上取整分配一个描述符，单个接收环最多 416 KiB 载荷、1,664 个描述符。空报文也消耗一个描述符。
- 扩容先分配新环，成功后按序迁移数据和元信息。迁移时新旧环短暂共存，分配失败时原设置和队列不变。保留原套接字、发送队列、绑定和唤醒注册。
- 非空队列缩容时立即按新字节数和包数限制入队，环尾填充不计入有效载荷。读空后尝试释放多余空间，回收失败时新限制仍然有效。单个报文仍须能放入载荷环的连续空间。
