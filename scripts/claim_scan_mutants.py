#!/usr/bin/env python3
"""claim_scan 链接判据的变异复算：把「装了但没门」的每种失效形状写进脚本副本，自测必须判红。

自测只证明「夹具能被判红」，不证明「门坏了自测会红」。本脚本把判据逐条改坏（不再判悬空、
不再判指向仓库外、不再跳围栏、不再剥行内代码、目标一律豁免、判据没接进 --check），
每个变异体跑一遍 `python claim_scan.py --self-test`，要求它**必须**判红；活下来就是自测有盲区。

不碰工作树：变异体只写进临时目录里的副本，跑完即弃；本脚本不改仓库里那份脚本。
骨架在 `scripts/mutants_harness.py`，本文件只留变异清单。

用法：
    python scripts/claim_scan_mutants.py run
    python scripts/claim_scan_mutants.py list
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from mutants_harness import main_for  # noqa: E402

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


if __name__ == "__main__":
    sys.exit(
        main_for(
            description="claim_scan 链接判据的变异复算",
            script_rel="scripts/claim_scan.py",
            label="claim_scan",
            mutants=MUTANTS,
            argv=sys.argv[1:],
        )
    )
