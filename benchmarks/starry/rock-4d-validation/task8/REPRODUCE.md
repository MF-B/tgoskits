# ROCK 4D task8 证据复跑与核对

本文给出 #53 要求的主机侧完整流程。真实设备上的采集步骤仍按 [README.md](README.md)
的“实板对照”执行：在刚启动、尚未启用调频的空闲 ROCK 4D 上，将 `bench.c`、`opp.c`、
`guard.c` 按 README 编译，连同 `compare.sh`、`cycle.sh`、`placement.sh`、
模型和所需 RKNN 运行库放在板端目录，然后从同一次启动开始保存完整串口：

```sh
mkdir trial-01
printf 'PR65_REBOOT_NOW\n'  # 本轮启动边界，只能出现一次
sh compare.sh trial-01/eight
compare_rc=$?
printf 'PR65_COMPARE_RC=%s\n' "$compare_rc"
sh cycle.sh trial-01
cycle_rc=$?
printf 'PR65_CYCLE_RC=%s\n' "$cycle_rc"
sh placement.sh trial-01/eight
placement_rc=$?
printf 'PR65_PLACEMENT_RC=%s\n' "$placement_rc"
```

把 `trial-01/eight` 全部文件、其 `placement` 子目录、以及串口原始日志一起复制到
主机同一个 trial 根目录。串口日志必须放在 root 内，例如 `console.txt`；不要再从
工作目录引用另一轮的 `console.txt`。主机不需要板卡也能运行下面的检查。

启动边界和每个阶段的结束标记都必须出现在同一份有序串口日志中。阶段命令后立即
记录退出码，后续再用标准输出补打标记会让码和命令脱节。采集完成、尚未改动任何
日志前，先按本报文生成一次 `run-record.json`：

```sh
python3 -B make_run_record.py trial-01/eight/console.txt \
  --boot-marker PR65_REBOOT_NOW --stage compare=PR65_COMPARE_RC= \
  --stage cycle=PR65_CYCLE_RC= --stage placement=PR65_PLACEMENT_RC= \
  --output trial-01/eight/run-record.json
```

记录包含唯一 boot 标记，以及各阶段的退出码、结束标记、转换数和**本轮实测的**
内核时间戳范围（含首尾转换记录）。请把这份记录和原始日志一起保存。重新封存时
继续使用原始记录；不要从被怀疑修改过的日志重新生成边界，否则等于篡改验收依据。
缺失、重复的 boot 标记，阶段标记不在 boot 后或转换记录落在记录范围之外都会失败。

## 封存与一条命令复核

在 `benchmarks/starry/rock-4d-validation/task8` 目录，先为**实际使用的**内核与运行
输入封存。`--model` / `--input` 可重复，`--dtb` / `--loader` 指向本轮实际使用的文件。
起止时间和 environment 填本轮真实值；命令只作为示例，替换尖括号内容：

```sh
python3 -B ../board_regression.py seal trial-01/eight --suite task8 \
  --commit <本轮40位提交号> --image <本轮内核镜像> --console console.txt \
  --environment board=ROCK4D --environment os=StarryOS \
  --command "sh compare.sh trial-01/eight; sh cycle.sh trial-01; sh placement.sh trial-01/eight" \
  --started-utc <ISO8601> --finished-utc <ISO8601> --result PASS \
  --model trial-01/eight/mobile.rknn --input trial-01/eight/inputs.sha256 \
  --dtb <本轮DTB> --loader <本轮加载器> \
  --run-record trial-01/eight/run-record.json
python3 -B ../board_regression.py check-task8 trial-01/eight \
  --placement trial-01/eight/placement --console console.txt
```

第二条命令只调用已有的 `check_board.py`；它会先无条件校验 `trial-01/eight/manifest.json`，
确认 `--console` 按 trial root 解析后与清单 `console_logs` 的文件和顺序一致，确认
`--placement` 目录内每个文件都已封存，再执行原有逐帧、读回和转换断言。未传
`--manifest` 也默认读取 root 下的 manifest；缺失、篡改或 suite 错误都返回非零。
`--repeat` 若提供，也必须位于 root 且已被封存。

`check-task8` 的验收只看完整的成功记录：`run.result` 必须是 `PASS`，environment、
commands、DTB、加载器、模型和输入摘要都不能为空，boot 标记及三个阶段的记录必须
完整，三个阶段退出码均为 0 且标记与实际采集一致，转换总数必须是 15。缺项、标成
`FAIL`/`not-evaluated` 的记录仍然可以封存用于诊断，但不能通过验收。

转换校验会把清单中声明的全部 console 日志按顺序拼接，再把所有 `rknpu load/opp`
记录按内核单调时间统一排序；不会逐文件排序后拼接。每个阶段还必须在记录的内核
时间范围内，且数量与 `transition_count` 一致。这样把相邻打印的时间戳互换后拆到
两个文件，或把另一启动的高时间戳记录拼进当前启动，都不能借用原来的通过结果。

`check_board.py` 还会检查 `refa.log`/`refb.log` 的 `END 0 0 1` 及完整帧记录，
并把 `inputs.sha256` 中所有相对路径的封存输入（包括 `mobile.rknn`、`A.ref` 和
`B.ref`）重新算摘要。改坏参考输出、让参考生成失败或让模型与摘要不一致都会失败。

本次在 ROCK 4D 上从干净重启开始跑完三条脚本的正式记录（commit
`cf7ea99dd3975c6dd37de63c3d22f7306c11da2d`，镜像 SHA-256
`f345ef80e871578fec0f062608b02b6e7957d69ee5d52db578721380da5459c4`）如下；
一条 `check-task8` 命令退出0：

```text
fixeda window_ns=[12833150141,73884439903] matched=997/997 fps=16.331 p95_ms=59.858
fixedb window_ns=[12833518833,73739697206] matched=21205/21205 fps=348.158 p95_ms=2.984
fixed common_window_ns=[12833518833,73739697206] common_duration_ns=60906178373 min_required_ns=60000000000
dynamica window_ns=[75651322408,136703633557] matched=995/995 fps=16.297 p95_ms=60.003
dynamicb window_ns=[75651695990,136653436968] matched=21073/21073 fps=345.449 p95_ms=2.968
dynamic common_window_ns=[75651695990,136653436968] common_duration_ns=61001740978 min_required_ns=60000000000
PASS fixed and dynamic readbacks, rejected settings and 30 matching recovery frames
PASS three single-core cycles with matching reference and in-run readback
same matched=840/840 start_ns=166298083295 end_ns=169010158494 elapsed_us=[2317340, 0] min_overlap_ns=0
split matched=840/840 start_ns=171313761925 end_ns=173592057183 elapsed_us=[852102, 1691790] min_overlap_ns=265596742
PASS 15 ordered transitions
```

逐进程窗口、共同窗口、逐帧匹配数与 15 次有向转换均由这一条命令打印；任一进程
或共同交集不足 60 秒、读回或转换顺序错误都会以非零退出。请按本轮数字核对，不
要照抄上面的历史数值。

## 故意缩短窗口的失败样例

从已封存、已通过的真实副本生成反例，不要修改原始数据。下面的步骤删掉
`fixeda.log` 最后 20 帧并同步减少 `END` 帧数，使该进程实测窗口低于 60 秒；
`manifest` 必须重新封存（否则会先被哈希校验拒绝，不能证明窗口门槛本身生效）：

```sh
cp -a trial-01/eight trial-short
python3 - <<'PY'
from pathlib import Path
p = Path("trial-short/fixeda.log")
lines = p.read_text().splitlines()
ridx = [i for i, line in enumerate(lines) if line.startswith("R ")]
drop = 20
del lines[ridx[-drop]:ridx[-1] + 1]
for i, line in enumerate(lines):
    if line.startswith("END "):
        fields = line.split()
        fields[3] = str(int(fields[3]) - drop)
        lines[i] = " ".join(fields)
p.write_text("\n".join(lines) + "\n")
PY
# 用同样的 environment/command/input 参数和原始 --run-record 重新 seal trial-short；
# 这是反例样本，--result 仍写 PASS（原记录内容是成功的，但被缩短的帧窗口应被门限拒绝）。
# 然后运行同样的 check-task8 命令，预期非零退出，例如：
#   ValueError: short run fixeda
```

本轮的完整原始串口日志、完整 trial 归档、manifest、正常检查输出和上述短窗口
失败输出保存在证据分支 `evidence/pr65-issue53` 的 `clean-run3/`（不进入本 PR
的代码 diff，链接见 PR 回复）。第一轮实板运行曾出现17次转换（第3轮初始化时短暂
降档再升回），原严格检查按预期拒绝；第二轮串口有一字符丢失也按预期拒绝；第三轮
才是上面的通过记录。失败实例同样保留，不能用历史 `trial-06` 代替本轮数据。

## 板级短时 smoke

`test-suit/starryos/board-rock-4d/regression-smoke/board-rock-4d.toml` 是独立的短测
入口，运行 `cargo xtask starry test board --board rock-4d --test-case regression-smoke`
可选。默认 `smoke_seconds=10`，固定档和动态档各跑一次。它只做短时 smoke，不替代
上面的 60 秒验收，也不包含长时间压力或专项多媒体测试。

板上实测（同一轮干净启动）：固定 `END 0 0 170`，动态 `opp start` 后读回
700 MHz/775 mV，`END 0 0 170`，结束读回仍为700 MHz/775 mV，脚本退出0并打印
`STARRY_ROCK4D_REGRESSION_SMOKE_OK seconds=10 fixed_count=170 dynamic_count=170`。
