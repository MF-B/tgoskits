# ROCK 4D 回归证据 manifest

`board_regression.py` 是主机侧工具，不访问板卡。它把一次运行的提交号、镜像
SHA-256、控制台日志与所有原始产物绑定起来，补足各任务的数值校验器。

## 使用

把该轮原始控制台日志复制进 trial 输出目录，再在：
`benchmarks/starry/rock-4d-validation/` 目录运行：

```sh
python3 -B board_regression.py seal task8/trial-01/eight --suite task8 \
  --commit <40位完整提交号> --image <内核镜像路径> --console console.txt \
  --environment board="ROCK 4D" --environment kernel=<版本> \
  --command "<完整复跑命令>" --started-utc <开始时间> --finished-utc <结束时间> \
  --result PASS --dtb <dtb路径> --loader <加载器路径> --model <模型路径> \
  --input <输入文件路径> --run-record task8/trial-01/eight/run-record.json
python3 -B board_regression.py verify task8/trial-01/eight
python3 -B board_regression.py check-task8 task8/trial-01/eight \
  --placement task8/trial-01/eight/placement --console console.txt
```

`seal` 把 root 下每个普通文件（除 manifest 自身）的路径、大小和 SHA-256
写入 `manifest.json`（schema v2），并在 `run` 中记录环境、命令、UTC 起止时间、
结果、镜像/DTB/加载器/模型/输入的 SHA-256/大小，以及 `boot_marker` 和 `stages`
记录。阶段记录由 `task8/make_run_record.py` 在原始 console 采集后生成，包含阶段
退出码、结束标记、转换数与内核时间范围；`seal --run-record` 把它纳入 manifest。
`--environment`、`--command`
和摘要路径都可重复。`--console` 是 root 内相对路径，用于标记该次运行的串口
原始日志；`verify` 会拒绝缺失、修改、多出的文件、run 字段缺失或非法记录、
符号链接。manifest 不包含自身哈希，请把 manifest 与日志一起保存或单独发布
manifest 的 SHA-256。

所有 `check-task7/8/9` 都**默认校验 `<ROOT>/manifest.json`**，文件缺失、被改
或 suite 不匹配时不会调用下游验证器。`--console` 一律按 trial root 解析（绝对
路径必须也在 root 内），且必须与清单 `console_logs` 的文件及顺序完全一致；
未传时使用清单顺序。`--repeat`、`--placement`、`--cases` 也必须在 root 内且
目录中每个文件都已被清单封存，不能拿工作目录里的另一轮日志/参考输入。

`check-task8` 先执行 `verify`，再调用现有 `task8/check_board.py` 做逐帧、
窗口、读回、掩码、转换时序等断言。task8 的验收还要求完整成功记录（`result=PASS`，
环境、命令及 DTB/加载器/模型/输入摘要齐全，三个阶段退出码为0），并核对唯一 boot
标记、阶段时间范围、全 console 的全局内核时间排序、参考日志 END 状态和
`inputs.sha256` 中所有封存输入摘要。缺项、失败或 `not-evaluated` 的 manifest
可以封存作诊断，但不能通过 `check-task8`。task7/task9 同样可接入，套件名分别为
`task7`、`task9`：

```sh
# task7：先封存，再用原严格校验器；需要硬件轨迹时加 --require-hardware
python3 -B ../board_regression.py check-task7 <task7-results> \
  --manifest <task7-results>/manifest.json --require-hardware

# task9：cases 是 make_clip.py 生成的参考输入；--require-health 保留原健康断言
python3 -B ../board_regression.py check-task9 <task9-results> \
  --manifest <task9-results>/manifest.json --cases <cases> --require-health
```

这些子命令都只负责先验 manifest 和输入边界，然后原样调用 `task7/verify.py` 或
`rock-4d-vdpu383/replay.py`，不复制或放宽任务的数值断言。`seal --suite task7`
或 `--suite task9` 可封存对应证据目录；若参考输入在另一个目录，请将它放在
被封存的目录下并在后面传入，确保它也被 manifest 覆盖。三个任务共用
`common_checks.py` 的窗口下限、共同窗口、内核时间戳排序和结果检查原语；
task8 的 60 秒下限及全部原有阈值不变。

## 主机自测

在本目录执行：

```sh
python3 -B -m unittest -v test_board_regression
(cd task8 && python3 -B -m unittest -v test_compare test_evidence)
(cd task7 && python3 -B -m unittest -v test_hardware test_windows)
python3 -B -m unittest -v test_smoke
```

`test_board_regression.py` 覆盖正常封存/校验，以及改文件、缺文件、额外文件、
符号链接、路径穿越、非法提交/镜像元数据、缺项/失败记录等反例。
`task8/test_evidence.py` 覆盖跨文件换时间戳、混入另一启动阶段、结束标记/RUN记录；
`task7/test_windows.py` 覆盖实测帧窗口和交集下限；`test_smoke.py` 用假的
`bench`/`opp` 验证空闲档读回卡在 800 MHz/800 mV 时不能输出成功。无需板卡。
