#!/usr/bin/env python3
"""release 沙箱门的变异复算：把「装了但没门」的每种失效形状写进脚本副本，自测必须判红。

自测只证明「夹具能被判红」，不证明「门坏了自测会红」。本脚本把判据逐条改坏（不再要求
`running` 行、不再要求结论行、不再判失败、不再判通过数不足、不再判没跑到两族、计数不再对账、
族计数把失败用例也算成通过、读不到日志不再判红、判据没接进退出码），每个变异体跑一遍
`python release_sandbox_gate.py --self-test`，要求它**必须**判红；活下来就是自测有盲区。

不碰工作树：变异体只写进临时目录里的副本，跑完即弃；本脚本不改仓库里那份脚本。
骨架在 `scripts/mutants_harness.py`，本文件只留变异清单。

用法：
    python scripts/release_sandbox_gate_mutants.py run
    python scripts/release_sandbox_gate_mutants.py list
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from mutants_harness import main_for  # noqa: E402

MUTANTS: list[dict] = [
    {
        "name": "门不再要求 running 行",
        "old": "if not running:",
        "new": "if False:",
        "why": "读不到这次运行跑了什么，就分不清「跑过了」与「根本没跑」",
    },
    {
        "name": "门不再要求结论行",
        "old": '        problems.append("日志里没有 `test result:` 行：读不到结论（读不到不等于没问题）")\n        return problems, stats',
        "new": "        return problems, stats",
        "why": "没有结论行的日志不是「没红」，是「读不到」；放行等于把空转当绿",
    },
    {
        "name": "门不再判失败用例",
        "old": 'if verdict != "ok" or failed:',
        "new": "if False:",
        "why": "「结论行说 ok 但有 FAILED 用例」这种日志必须判红；自测里「有失败但通过数达标」这条就是为它准备的",
    },
    {
        "name": "门不再判通过数不足",
        "old": "if passed < expect:",
        "new": "if False:",
        "why": "过滤串写错或用例被改名时通过数会掉下来；只判族名不够",
    },
    {
        "name": "门不再判没跑到两族",
        "old": 'if stats["families"][family] < 1:',
        "new": "if False:",
        "why": "跑到 6 个不相干的用例也叫「绿」的话，这道门等于不存在",
    },
    {
        "name": "族计数不再按名字匹配",
        "old": "sum(1 for name in passed_names if family in name)",
        "new": "sum(1 for name in passed_names)",
        "why": "不按名字匹配 ⇒ 任何用例都算「跑到这一族」，族判据整体失效",
    },
    {
        "name": "族计数把失败用例也算成通过",
        "old": 'passed_names = [name for name, verdict in cases if verdict == "ok"]',
        "new": 'passed_names = [name for name, verdict in cases if verdict != "ok"]',
        "why": "通过的用例被算成没通过 ⇒ 全绿日志反而判红；自测的正例就是为它准备的",
    },
    {
        "name": "计数不再对账",
        "old": "    if running and running[-1] != passed + failed + sum(\n        1 for _, verdict in cases if verdict == \"ignored\"\n    ):",
        "new": "    if False:",
        "why": "running 与 passed+failed+ignored 对不上说明日志被截断或拼了两次运行",
    },
    {
        "name": "读不到日志不再判红",
        "old": 'problems = [f"读不到日志 {path}：{error}（读不到不等于没问题）"]',
        "new": "problems = []",
        "why": "日志读不到时放行，等于把「门没跑成」写成「门绿了」",
    },
    {
        "name": "判据没接进退出码",
        "old": 'return 0 if report["ok"] else 1',
        "new": "return 0",
        "why": "纯函数测过不等于接上线了：判据还在，但 CI 那一步永远绿",
    },
]


if __name__ == "__main__":
    sys.exit(
        main_for(
            description="release 沙箱门的变异复算",
            script_rel="scripts/release_sandbox_gate.py",
            label="release 沙箱门",
            mutants=MUTANTS,
            argv=sys.argv[1:],
        )
    )
