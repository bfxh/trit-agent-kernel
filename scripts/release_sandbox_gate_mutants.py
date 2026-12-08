#!/usr/bin/env python3
"""release 沙箱门的变异复算：把「装了但没门」的每种失效形状写进脚本副本，自测必须判红。

自测只证明「夹具能被判红」，不证明「门坏了自测会红」。本脚本把判据逐条改坏（不再要求
`running` 行、不再要求结论行、不再判失败、不再判通过数不足、不再判没跑到两族、计数不再对账、
族计数把失败用例也算成通过、读不到日志不再判红、判据没接进退出码），每个变异体跑一遍
`python release_sandbox_gate.py --self-test`，要求它**必须**判红；活下来就是自测有盲区。

不碰工作树：变异体只写进临时目录里的副本，跑完即弃；本脚本不改仓库里那份脚本。

用法：
    python scripts/release_sandbox_gate_mutants.py run
    python scripts/release_sandbox_gate_mutants.py list
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT_REL = "scripts/release_sandbox_gate.py"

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


def say(text: str) -> None:
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def run_mutant(root: Path, mutant: dict) -> tuple[bool, str]:
    source = (root / SCRIPT_REL).read_text(encoding="utf-8")
    if mutant["old"] not in source:
        return False, f"变异体没落到源码上：锚点 {mutant['old']!r} 不存在（判据改了，台账要跟着改）"
    mutated = source.replace(mutant["old"], mutant["new"], 1)
    environment = dict(os.environ)
    environment["PYTHONIOENCODING"] = "utf-8"
    with tempfile.TemporaryDirectory() as raw:
        target = Path(raw) / "release_sandbox_gate.py"
        target.write_text(mutated, encoding="utf-8")
        result = subprocess.run(
            [sys.executable, str(target), "--self-test"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=environment,
        )
    output = (result.stdout or "").strip()
    killed = result.returncode == 1 and "判红" in output
    detail = output.splitlines()[0] if output else (result.stderr or "").strip()[:200]
    return killed, detail


def cmd_run(args: argparse.Namespace) -> int:
    root = Path(args.root).resolve()
    if not (root / SCRIPT_REL).is_file():
        say(f"读不到 {root / SCRIPT_REL}（读不到不等于没问题）")
        return 1
    survivors: list[str] = []
    for mutant in MUTANTS:
        killed, detail = run_mutant(root, mutant)
        say(f"  {'杀' if killed else '活'} | {mutant['name']} | {detail}")
        if not killed:
            survivors.append(mutant["name"])
    if survivors:
        say(f"release 沙箱门变异复算：红（{len(survivors)}/{len(MUTANTS)} 个变异体存活）")
        for name in survivors:
            say(f"  存活：{name}")
        return 1
    say(f"release 沙箱门变异复算：绿（{len(MUTANTS)}/{len(MUTANTS)} 个变异体被杀）")
    return 0


def cmd_list(args: argparse.Namespace) -> int:
    say(f"release 沙箱门变异台账（{len(MUTANTS)} 条，全部必须被杀）：")
    for mutant in MUTANTS:
        say(f"  {mutant['name']}")
        say(f"    改：{mutant['old']}  →  {mutant['new']}")
        say(f"    理由：{mutant['why']}")
    say("  登记为等价的盲区：无")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="release 沙箱门的变异复算")
    parser.add_argument("action", nargs="?", default="run", choices=["run", "list"])
    parser.add_argument("--root", default=".")
    args = parser.parse_args(argv)
    if args.action == "list":
        return cmd_list(args)
    return cmd_run(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
