#!/usr/bin/env python3
"""钩子链变异门：把「装了但没门」的每条防线反过来打一遍，证明测试真判得住。

为什么这个文件得进仓（2026-12-07）：PR #144 的证据当时写成「变异逐条单独跑
（`E:/tmp/hookmut/apply_mut.py`）」——一次性脚本躺在临时目录里，而临时目录会被清。
那条复算路径消失后，「四条变异全部被抓」就只剩一句形容词。门脚本进仓不是整洁问题，
是证据问题。

判定口径：

- 每条变异都是「读数漂亮但判定失效」的形状，不是走不到的守卫分支。等价变异跑了也不会红
  （台账里 `status=equivalent` 那几条就是实测存活的），它们登记成盲区而不是冒充战果。
- 一条变异只有让 `installed_hooks_reach_the_gate_of_each_worktree` 判红才算被抓。
  读不到 `test result:` 行 ⇒ 判「无法判定」并按失败退出：编译炸了不等于门抓住了。
- 施变前把原件按字节存进 TMP 的 pending 目录，`finally` 还原。进程被打死就靠
  `status` / `revert` 续上——仓库不会留在变异态而没人知道。

用法：

    python scripts/hook_chain_mutants.py list          # 只看台账，不碰工作树
    python scripts/hook_chain_mutants.py run           # 跑全部 live 变异
    python scripts/hook_chain_mutants.py run M4 M5     # 只跑点名的
    python scripts/hook_chain_mutants.py status        # 有没有没还原的变异
    python scripts/hook_chain_mutants.py revert        # 手工还原

这条命令会往工作树里写变异再改回来，别和 `git commit` 或另一个会话同时跑。
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
PENDING_MARK = "trit-hook-mutants"
GATE_TEST = "installed_hooks_reach_the_gate_of_each_worktree"
BRACE_TEST = "shell_variables_before_non_ascii_are_braced"
CARGO_BASE = ["cargo", "test", "-p", "trit-host", "--test", "agent_policy", "--"]

# id / 相对路径 / 锚点 / 改成什么 / 这条想骗过什么 / 被哪条断言抓住 / 考哪条测试（默认门链接线）
MUTANTS: list[dict[str, str]] = [
    {
        "id": "M3",
        "status": "live",
        "file": "scripts/pre-commit-entry.sh",
        "old": 'exec "${BASH:-/bin/bash}" "$gate" "$@"',
        "new": '"${BASH:-/bin/bash}" "$gate" "$@" || true\nexit 0',
        "why": "门判红但退出码不传下去 —— 拦不住的门只是多打一行字",
        "caught_by": "两工作树各自提交必须被本树的门桩拦下（ok=false）",
    },
    {
        "id": "M4",
        "status": "live",
        "file": "scripts/install-hooks.sh",
        "old": 'probe=$(TRIT_HOOK_PROBE=1 "${BASH:-/bin/bash}" "$entry" 2>&1 || true)',
        "new": 'probe="pre-commit 入口：$gate"',
        "why": "不真跑 git 会执行的那一份，直接写死一句通过读数",
        "caught_by": "反证三：hooksPath 那份不串联时 --check 必须判红",
    },
    {
        "id": "M5",
        "status": "live",
        "file": "scripts/pre-commit-entry.sh",
        "old": "EOF\n  exit 1\nfi",
        "new": "EOF\n  exit 0\nfi",
        "why": "判定文件没了照样放行 —— 静默敞开就是当初的成因",
        "caught_by": "反证一：删掉 scripts/pre-commit.sh 后提交必须被拒",
    },
    {
        "id": "M7",
        "status": "live",
        "file": "scripts/pre-commit-entry.sh",
        "old": 'if [[ "${TRIT_HOOK_PROBE:-}" == 1 ]]; then',
        "new": "if false; then",
        "why": "跳板不再回应探针 ⇒ 串联与否无从验证，--check 变成读文件名",
        "caught_by": "装完必须打印串联确认",
    },
    {
        "id": "M8",
        "status": "live",
        "file": "scripts/install-hooks.sh",
        "old": 'if grep -q \'cargo clippy\' "$target"; then',
        "new": "if false; then",
        "why": "整份副本的形状不再被认出来 —— 门被冻在安装那一天",
        "caught_by": "反证二：副本形状的 --check 必须点名「是整份副本」",
    },
    {
        "id": "M9",
        "status": "live",
        "file": "scripts/install-hooks.sh",
        "old": "${entry}（${why}）→ $gate",
        "new": "$entry（${why}）→ $gate",
        "why": "把一处花括号退回原样：全角括号紧跟标识符",
        "caught_by": "静态判据 shell_variables_before_non_ascii_are_braced（macos job 实测判红）",
        "test": BRACE_TEST,
    },
    {
        "id": "E1",
        "status": "equivalent",
        "file": "scripts/pre-commit-entry.sh",
        "old": 'exec "${BASH:-/bin/bash}" "$gate" "$@"',
        "new": '"${BASH:-/bin/bash}" "$gate" "$@"',
        "why": "去掉 exec，赌的是「退出码就不再传播」",
        "caught_by": "实测存活：脚本自己 `set -euo pipefail`，门非 0 时 bash 照样停下",
    },
]


def pending_dir() -> Path:
    base = Path(os.environ.get("TMP") or os.environ.get("TEMP") or tempfile.gettempdir())
    return base / PENDING_MARK


def say(text: str) -> None:
    try:
        print(text)
    except UnicodeEncodeError:
        print(text.encode("ascii", "replace").decode("ascii"))


def read_text(rel: str) -> str:
    # newline="" 逐字节读写：Windows 上默认换行会把 LF 脚本整份换成 CRLF，
    # 那样红的是 `\r` 而不是变异。
    with open(REPO_ROOT / rel, encoding="utf-8", newline="") as handle:
        return handle.read()


def write_text(rel: str, text: str) -> None:
    with open(REPO_ROOT / rel, "w", encoding="utf-8", newline="") as handle:
        handle.write(text)


def apply_mutant(mutant: dict[str, str], pending: Path) -> None:
    rel = mutant["file"]
    text = read_text(rel)
    hits = text.count(mutant["old"])
    if hits != 1:
        raise RuntimeError(f"{mutant['id']} 的锚点在 {rel} 里命中 {hits} 次，不是 1 次")
    stem = Path(rel).name
    pending.mkdir(parents=True, exist_ok=True)
    (pending / f"{stem}.orig").write_bytes((REPO_ROOT / rel).read_bytes())
    (pending / f"{stem}.json").write_text(
        json.dumps({"rel": rel, "id": mutant["id"]}, ensure_ascii=False), encoding="utf-8"
    )
    write_text(rel, text.replace(mutant["old"], mutant["new"]))


def restore_one(pending: Path, stem: str) -> str:
    meta = json.loads((pending / f"{stem}.json").read_text(encoding="utf-8"))
    (REPO_ROOT / meta["rel"]).write_bytes((pending / f"{stem}.orig").read_bytes())
    (pending / f"{stem}.orig").unlink()
    (pending / f"{stem}.json").unlink()
    return meta["rel"]


def pending_stems(pending: Path) -> list[str]:
    if not pending.is_dir():
        return []
    return sorted(path.stem for path in pending.glob("*.json"))


def recover(pending: Path) -> None:
    """上一次被打死留下的变异态：先还原，再往下走。"""
    for stem in pending_stems(pending):
        rel = restore_one(pending, stem)
        say(f"还原未完成的变异：{rel}（上次运行没走到还原）")


def run_gate_test(mutant: dict[str, str]) -> str:
    """返回 抓住 / 存活 / 无法判定。读不到结论一律算失败，不当成通过。"""
    mutant_id = mutant["id"]
    args = CARGO_BASE + [mutant.get("test", GATE_TEST), "--exact"]
    try:
        proc = subprocess.run(
            args,
            cwd=REPO_ROOT,
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=1800,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        say(f"  {mutant_id}：测试没跑起来 —— {error}")
        return "无法判定"
    out = f"{proc.stdout}{proc.stderr}"
    if "test result: FAILED." in out:
        return "抓住"
    if "test result: ok." in out:
        return "存活"
    tail = "\n".join(out.strip().splitlines()[-6:])
    say(f"  {mutant_id}：读不到 test result（rc={proc.returncode}），末 6 行：\n{tail}")
    return "无法判定"


def cmd_list() -> int:
    for mutant in MUTANTS:
        say(
            f"{mutant['id']}\t{mutant['status']}\t{mutant['file']}\t{mutant['why']}\n"
            f"{'':4}抓住它的断言：{mutant['caught_by']}"
        )
    live = sum(1 for m in MUTANTS if m["status"] == "live")
    equiv = sum(1 for m in MUTANTS if m["status"] == "equivalent")
    say(f"台账：live {live} 条可跑，equivalent {equiv} 条登记为盲区（跑了也不会红）")
    return 0


def cmd_run(ids: list[str]) -> int:
    pending = pending_dir()
    recover(pending)
    chosen = [m for m in MUTANTS if m["status"] == "live" and (not ids or m["id"] in ids)]
    if not chosen:
        say(f"拒绝：{ids or '全部'} 里没有可跑的 live 变异（equivalent 的不会红，别拿它冒充战果）")
        return 2
    rows: list[tuple[str, str]] = []
    for mutant in chosen:
        say(f"[{mutant['id']}] {mutant['file']}：{mutant['why']}")
        try:
            apply_mutant(mutant, pending)
            verdict = run_gate_test(mutant)
        except RuntimeError as error:
            say(f"  施变失败：{error}")
            verdict = "无法判定"
        finally:
            for stem in pending_stems(pending):
                restore_one(pending, stem)
        say(f"  → {verdict}")
        rows.append((mutant["id"], verdict))
    say("")
    for mutant_id, verdict in rows:
        say(f"{mutant_id}\t{verdict}")
    bad = [m for m, v in rows if v != "抓住"]
    if pending.is_dir() and not any(pending.iterdir()):
        pending.rmdir()
    if bad:
        say(f"变异门：判红（{len(bad)}/{len(rows)} 条没被抓住或读不出结论）")
        return 1
    say(f"变异门：绿（{len(rows)}/{len(rows)} 条 live 变异全部被测试判红）")
    return 0


def cmd_status() -> int:
    pending = pending_dir()
    stems = pending_stems(pending)
    if not stems:
        say(f"没有未还原的变异（{pending}）")
        return 0
    say(f"工作树里有 {len(stems)} 份未还原的变异：")
    for stem in stems:
        meta = json.loads((pending / f"{stem}.json").read_text(encoding="utf-8"))
        say(f"  {meta['id']} → {meta['rel']}（revert 可还原）")
    return 1


def main(argv: list[str] | None = None) -> int:
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except (AttributeError, ValueError):
            pass
    args = list(sys.argv[1:] if argv is None else argv)
    if not args:
        say(__doc__ or "")
        return 2
    action, rest = args[0], args[1:]
    if action == "list":
        return cmd_list()
    if action == "run":
        return cmd_run(rest)
    if action == "status":
        return cmd_status()
    if action == "revert":
        pending = pending_dir()
        recover(pending)
        return cmd_status()
    say(f"未知动作：{action}（只认 list / run / status / revert）")
    return 2


if __name__ == "__main__":
    sys.exit(main())
