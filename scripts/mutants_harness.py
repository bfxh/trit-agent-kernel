#!/usr/bin/env python3
"""变异复算骨架：把「按锚点把判据改坏 → 跑自测 → 必须判红」这套流程收在一处。

两个门（`claim_scan`、`release_sandbox_gate`）的变异清单不同，骨架相同：读源码、
确认锚点在、替换一次、写进临时目录里的副本、跑 `--self-test`、要求退出码为 1 且输出里
有「判红」。活下来就是自测有盲区。

为什么抽出来（2026-12-08 实测）：两份各写一遍时，重复实现门判出 2 个新增重复块
（16 行、25 行）加 1 个同名常量 `SCRIPT_REL`，直接把提交拦下——那份重复是真的，
不是误报，所以按门的口径去重而不是登记成已知。

用法（由各门的变异脚本调用，命令行不变）：

    python scripts/claim_scan_mutants.py run
    python scripts/release_sandbox_gate_mutants.py run
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile
from pathlib import Path


def say(text: str) -> None:
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def run_mutant(root: Path, script_rel: str, mutant: dict) -> tuple[bool, str]:
    source = (root / script_rel).read_text(encoding="utf-8")
    if mutant["old"] not in source:
        return False, f"变异体没落到源码上：锚点 {mutant['old']!r} 不存在（判据改了，台账要跟着改）"
    mutated = source.replace(mutant["old"], mutant["new"], 1)
    environment = dict(os.environ)
    environment["PYTHONIOENCODING"] = "utf-8"
    with tempfile.TemporaryDirectory() as raw:
        target = Path(raw) / Path(script_rel).name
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


def cmd_run(root: Path, script_rel: str, mutants: list[dict], label: str) -> int:
    if not (root / script_rel).is_file():
        say(f"读不到 {root / script_rel}（读不到不等于没问题）")
        return 1
    survivors: list[str] = []
    for mutant in mutants:
        killed, detail = run_mutant(root, script_rel, mutant)
        say(f"  {'杀' if killed else '活'} | {mutant['name']} | {detail}")
        if not killed:
            survivors.append(mutant["name"])
    if survivors:
        say(f"{label} 变异复算：红（{len(survivors)}/{len(mutants)} 个变异体存活）")
        for name in survivors:
            say(f"  存活：{name}")
        return 1
    say(f"{label} 变异复算：绿（{len(mutants)}/{len(mutants)} 个变异体被杀）")
    return 0


def cmd_list(mutants: list[dict], label: str) -> int:
    say(f"{label} 变异台账（{len(mutants)} 条，全部必须被杀）：")
    for mutant in mutants:
        say(f"  {mutant['name']}")
        say(f"    改：{mutant['old']}  →  {mutant['new']}")
        say(f"    理由：{mutant['why']}")
    say("  登记为等价的盲区：无")
    return 0


def main_for(
    description: str,
    script_rel: str,
    label: str,
    mutants: list[dict],
    argv: list[str],
) -> int:
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("action", nargs="?", default="run", choices=["run", "list"])
    parser.add_argument("--root", default=".")
    args = parser.parse_args(argv)
    if args.action == "list":
        return cmd_list(mutants, label)
    return cmd_run(Path(args.root).resolve(), script_rel, mutants, label)
