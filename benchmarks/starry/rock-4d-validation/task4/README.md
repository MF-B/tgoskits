# ROCK 4D 普通用户共享内存传图

ROCK 4D 启动后 `/dev/shm` 原为 0755。UID 65534 在 UDP 对照中可以传图，在纯 SHM 配置下创建共享段时返回 `EACCES`。每次开机手动修改权限不便复现。

## 1. 验证结果

实测使用 RK3576 上的 ChenlongOS。以下记录采自当时的板端环境，离线程序只读取归档文件。

### 1.1 实测记录

启动后目录为 1777，两种传输均通过 8/8 帧。纯 SHM 的回环字节增量为 0，UDP 对照每向增加 1,908,388 字节。跨用户删除限制验证通过。

### 1.2 离线复核

进入本目录执行 `python3 -B verify.py`，可核对[实测数据](receipts.txt)。脚本核对普通用户 UID、八帧序号与长度、回环计数及 sticky 保护的实板记录。实板的 image-run 工具和 ROS 环境需另行提供。

## 2. 实板复现

将共享 tmpfs 根目录默认权限设为 1777，保留显式挂载模式覆盖。利用 sticky bit 限制普通用户删除其他用户的文件，补充创建、删除和重命名回归用例。

### 2.1 环境准备

主机在本目录交叉编译 `aarch64-linux-gnu-gcc -O2 -Wall -Wextra -Werror probe.c -o probe`，将产物传到独立的板端测试目录。在隔离的测试系统以具备挂载权限的用户运行 `./probe`，检查传统挂载和文件系统上下文接口在未指定或显式指定 mode 时的行为。

### 2.2 操作步骤

共享内存实验使用原卡 `/opt/ros2-loopback` 的 image-run 和 XML，在角色入口加印 UID。以 nobody 运行 `image-run /opt/ros2-loopback/shm-image.xml 52`，再换成 `udp-loopback.xml` 和域 53。两次各传 8 帧，每帧 230400 字节。对照 `/proc/net/dev` 中 lo 的收发字节增量，纯 SHM 为 0，UDP 每向 1,908,388。`/proc/net/snmp` 的 UDP 行未变化，不能单凭该行区分。
