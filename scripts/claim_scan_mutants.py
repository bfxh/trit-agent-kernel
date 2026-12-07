#!/usr/bin/env python3
"""claim_scan 链接判据的变异复算：把「装了但没门」的每种失效形状写进脚本副本，自测必须判红。

自测只证明「夹具能被判红」，不证明「门坏了自测会红」。本脚本把判据逐条改坏（不再判悬空、
不再判指向仓库外、不再跳围栏、不再剥行内代码、目标一律豁免、判据没接进 --check），
每个变异体跑一遍 `python claim_scan.py --self-test`，要求它**必须**判红；活下来就是自测有盲区。

不碰工作树：变异体只写进临时目录里的副本，跑完即弃；本脚本不改仓库里那份脚本。

用法：
    python scripts/claim_scan_mutants.py run
    python scripts/claim_scan_mutants.py list
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile
from pathlib import Path

SCRIPT_REL = "scripts/claim_scan.py"

MUTANTS: list[dict] = [
    {
        "name": "门不再判悬空链接",
        "old": 'if not item["exists"]:',
        "new": "if False:",
        "why": "存在性声明门最核心的一条：文档说有、实际没有，必须判红",
    },
    {
        "name": "门不再判指向仓库外的链接",
        "old": 'if not item["inside"]:',
        "new": "if False:",
        "why": "指到仓库外的相对链接在本仓永远查不到，等于声明了一个本仓不存在的物件",
    },
    {
        "name": "围栏代码块不再跳过",
        "old": "if fenced:",
        "new": "if False:",
        "why": "示例代码里的假链接不是声明；不跳过会把示例当声明判红，噪音会逼人绕过门",
    },
    {
        "name": "行内代码不再剥掉",
        "old": 'LINK_INLINE_CODE.sub(" ", line)',
        "new": "line",
        "why": "反引号里的写法是引用不是声明",
    },
    {
        "name": "链接目标一律豁免",
        "old": "return urllib.parse.unquote(raw)",
        "new": "return None",
        "why": "全部豁免等于门空转；自测里「应当扫到 7 条」这条计数就是为它准备的",
    },
    {
        "name": "判据没接进 --check",
        "old": "problems.extend(link_issues)",
        "new": "pass",
        "why": "纯函数测过不等于接上线了：helper 还在，但 --check 不再因此判红",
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
        target = Path(raw) / "claim_scan.py"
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
        say(f"claim_scan 变异复算：红（{len(survivors)}/{len(MUTANTS)} 个变异体存活）")
        for name in survivors:
            say(f"  存活：{name}")
        return 1
    say(f"claim_scan 变异复算：绿（{len(MUTANTS)}/{len(MUTANTS)} 个变异体被杀）")
    return 0


def cmd_list(args: argparse.Namespace) -> int:
    say(f"claim_scan 变异台账（{len(MUTANTS)} 条，全部必须被杀）：")
    for mutant in MUTANTS:
        say(f"  {mutant['name']}")
        say(f"    改：{mutant['old']}  →  {mutant['new']}")
        say(f"    理由：{mutant['why']}")
    say("  登记为等价的盲区：无")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="claim_scan 链接判据的变异复算")
    parser.add_argument("action", nargs="?", default="run", choices=["run", "list"])
    parser.add_argument("--root", default=".")
    args = parser.parse_args(argv)
    if args.action == "list":
        return cmd_list(args)
    return cmd_run(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
