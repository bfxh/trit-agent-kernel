#!/usr/bin/env python3
"""TMP 残留门：一次测试运行不许在临时目录里留下垃圾。

背景（2026-12-07 实测）：这台机器的临时目录里堆着 20837 个 `trit*` 条目（14748 个目录 +
6089 个文件），其中 7373 个已超过 7 天。来源不是有人忘了删，而是三类静默失败叠在一起：

1. 夹具自己 `create_dir` + 只在入口删同名旧目录，退出时不删；
2. `TempDir::Drop` 里写的是 `let _ = fs::remove_dir_all(...)`，删失败连一声都不吭；
3. 被 `tools.rs` 的进程级 `Dir` 句柄缓存钉住——Windows 上工作区根带着打开的句柄，
   `remove_dir_all` 直接报 os error 32。`session-tool-turn-*` 一族就攒了 1193 个，
   而那些夹具本来就用着 `TempDir`：守卫在，删除被句柄挡住了。

判定口径：

- 只数**本次运行期间新建、结束时仍存在**、且名字带 `trit` 标记的条目。别的程序与系统
  自身的临时文件不管；跑前就在的存量也不管（清理走 `--inventory`）。
- 总量超过 `budget.max_new_entries` ⇒ 判红。这是棘轮：只许调小；调大要在策略里写明原因。
  棘轮拦的是增长，不拦「修好一族又漏一族」——那条靠 `--emit-policy` 的读数没降下来发现。
- `known_leaks` 里的族按 `max` 豁免，超出部分照样计入总量。豁免必须带 `reason`。
- 临时目录取不到、快照读不出、策略文件缺失或形状不认识 ⇒ 一律判红。判定依据自己失效时，
  敞开比误报危险。

本机同时跑两套测试会互相记账（实测撞到过别的会话造的 112 个条目），所以本地推荐
`--isolate`：给被包裹的命令换一个全新的私有 TMP，判定只看那个目录，天然没有歧义。

用法：
    python scripts/tmp_residue_scan.py --isolate -- cargo test --workspace --no-fail-fast
    python scripts/tmp_residue_scan.py --check                      # CI：runner 全新，基线为空
    python scripts/tmp_residue_scan.py --check --baseline 快照.json  # 两段式（pre-commit 用）
    python scripts/tmp_residue_scan.py --inventory                  # 只看存量，不判红
    python scripts/tmp_residue_scan.py --emit-policy                # 当前读数打成策略片段
    python scripts/tmp_residue_scan.py --self-test
契约在 docs/agent-tmp-policy.json，人类面说明在 docs/TMP-POLICY.md。
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TMP_POLICY_REL = "docs/agent-tmp-policy.json"
TMP_POLICY_SCHEMA = "trit.agent-tmp-policy/v1"

# 只认这些前缀开头的条目：本仓夹具的命名契约就是 `trit-` 打头。
DEFAULT_MARKERS = ("trit-", "trit_")


def say(text: str) -> None:
    """中文 Windows 控制台是 cp936，直接 print 会抛 UnicodeEncodeError。"""
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def resolve_tmp(explicit: str) -> Path | None:
    """定住本次要审的临时目录。空串表示按系统默认。

    Git Bash 传进来的 `/e/tmp` 这类 MSYS 路径要翻成原生写法，否则门自己扫错目录——
    扫不到东西就判绿，是最坏的一种绿。
    """
    raw = explicit or os.environ.get("TEMP") or os.environ.get("TMP") or ""
    if not raw:
        raw = tempfile.gettempdir()
    raw = raw.replace("\\", "/")
    msys = None
    import re

    msys = re.fullmatch(r"/([a-zA-Z])/(.*)", raw)
    if msys:
        raw = f"{msys.group(1).upper()}:/{msys.group(2)}"
    return Path(raw)


def family_of(name: str) -> str:
    """把条目名归一成"族"，让同一夹具的多次运行合并计数。

    规则是纯字面的，可复算：连续 12 位以上的十六进制串（纳秒、哈希）→ `ID`，
    其余连续数字（pid、序号）→ `N`。宁可归粗（不同用例并进同一族、配额合算），
    也不要细到每次运行都是新族——那样豁免名单永远命中不了。
    """
    import re

    text = re.sub(r"[0-9a-fA-F]{12,}", "ID", name)
    text = re.sub(r"0x[0-9a-fA-F]+", "ID", text)
    text = re.sub(r"\d+", "N", text)
    return text


def is_marker(name: str, markers: list[str]) -> bool:
    return any(name.startswith(marker) or marker in name for marker in markers)


def snapshot(tmp: Path) -> dict[str, bool]:
    """列出临时目录顶层条目：`{名字: 是否目录}`。"""
    entries: dict[str, bool] = {}
    with os.scandir(tmp) as handle:
        for item in handle:
            entries[item.name] = item.is_dir(follow_symlinks=False)
    return entries


def load_policy(path: Path) -> tuple[dict | None, str | None]:
    """读策略；读不出就返回错误，让调用方判红——不许把"没策略"当成"全放行"。"""
    if not path.is_file():
        return None, f"策略文件不存在：{path}"
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        return None, f"策略文件读不出来：{path}（{error}）"
    if not isinstance(raw, dict):
        return None, f"策略文件形状不认识（应为对象）：{path}"
    schema = raw.get("schema")
    if schema != TMP_POLICY_SCHEMA:
        return None, f"策略 schema 不匹配：期望 {TMP_POLICY_SCHEMA}，实际 {schema!r}"
    budget = raw.get("budget")
    if not isinstance(budget, dict) or not isinstance(budget.get("max_new_entries"), int):
        return None, f"策略缺少 budget.max_new_entries（整数）：{path}"
    if budget["max_new_entries"] < 0:
        return None, "策略 budget.max_new_entries 不许为负"
    leaks = raw.get("known_leaks")
    if not isinstance(leaks, list):
        return None, f"策略缺少 known_leaks 列表：{path}"
    allowed: dict[str, int] = {}
    for index, item in enumerate(leaks):
        if not isinstance(item, dict) or "family" not in item or "max" not in item:
            return None, f"策略 known_leaks[{index}] 缺 family/max 字段"
        if not isinstance(item["max"], int) or item["max"] < 0:
            return None, f"策略 known_leaks[{index}].max 应为非负整数"
        if not item.get("reason"):
            return None, f"策略 known_leaks[{index}] 没有 reason（豁免要交代为什么）"
        family = str(item["family"])
        if family in allowed:
            return None, f"策略里 {family} 重复登记"
        allowed[family] = int(item["max"])
    markers = raw.get("markers") or list(DEFAULT_MARKERS)
    if not isinstance(markers, list) or not markers:
        return None, f"策略 markers 应为非空列表：{path}"
    return {
        "allowed": allowed,
        "markers": [str(marker) for marker in markers],
        "max_new_entries": int(budget["max_new_entries"]),
    }, None


def judge(
    before: dict[str, bool], after: dict[str, bool], allowed: dict[str, int], markers: list[str]
) -> tuple[int, list[dict]]:
    """比较前后快照：返回（计入棘轮的条目数, 按族点名的清单）。"""
    grouped: dict[str, list[str]] = {}
    for name in sorted(after):
        if name in before:
            continue  # 跑前就在，不是本次的账
        if is_marker(name, markers):
            grouped.setdefault(family_of(name), []).append(name)

    counted = 0
    families: list[dict] = []
    for family, names in sorted(grouped.items()):
        cap = allowed.get(family)
        over = 0 if cap is None else max(0, len(names) - cap)
        counted += len(names) if cap is None else over
        families.append(
            {"family": family, "count": len(names), "cap": cap, "samples": names[:3]}
        )
    return counted, families


def report(counted: int, families: list[dict], limit: int, scanned: Path) -> None:
    say(f"临时目录：{scanned}")
    say(f"本次新增 trit* 条目：{len(families)} 个族、计入棘轮 {counted} 个（上限 {limit}）")
    if counted <= limit:
        say("TMP 残留：通过")
        return
    say(f"TMP 残留：判红（超出 {counted - limit} 个）")
    ranked = sorted(families, key=lambda row: (-row["count"], row["family"]))
    for item in ranked[:12]:
        cap = "未豁免" if item["cap"] is None else f"豁免 {item['cap']}"
        say(f"  {item['count']:>5} 个  {item['family']}  （{cap}）")
        for sample in item["samples"]:
            say(f"          例：{sample}")
    if len(ranked) > 12:
        say(f"  …… 其余 {len(ranked) - 12} 个族省略")
    say("  修法是让夹具走 RAII（`trit_test_support::TempDir`），不是抬高上限。")
    say("  确实要长期留档的族，往 docs/agent-tmp-policy.json 写 family/max/reason。")


def emit_policy(counted: int, families: list[dict], limit: int) -> str:
    """把当前读数打成策略片段（照 `dedupe_scan.py --emit-baseline` 的规矩）。"""
    entries = [
        {
            "family": item["family"],
            "max": item["count"],
            "reason": "TODO：写清为什么允许留这么多、什么时候迁走",
            "owner": "TODO",
        }
        for item in sorted(families, key=lambda row: (-row["count"], row["family"]))
    ]
    doc = {
        "observed": {"counted_entries": counted, "families": len(families)},
        "current_budget": limit,
        "suggested_budget": {
            "max_new_entries": counted,
            "note": "别照抄当前读数当上限：那是存量债；迁完一族就往下压",
        },
        "known_leaks": entries,
    }
    return json.dumps(doc, ensure_ascii=False, indent=2) + "\n"


# --------------------------------------------------------------------------- 自测


def run_self_test() -> int:
    problems: list[str] = []
    green = red = collapse = wire = 0
    markers = list(DEFAULT_MARKERS)
    base = {"old-a": True, "old-b": False}

    def check(title, before, after, allowed, expect_counted, expect_families):
        nonlocal green, red
        counted, families = judge(before, after, allowed, markers)
        got = sorted(item["family"] for item in families)
        if counted == expect_counted and got == sorted(expect_families):
            green += 1
        else:
            red += 1
            problems.append(
                f"[{title}] 期望计入 {expect_counted} / 族 {sorted(expect_families)}，"
                f"实际计入 {counted} / {got}"
            )

    # 1) 什么都没新增 ⇒ 0。
    check("干净一轮", base, dict(base), {}, 0, [])
    # 2) 跑前就存在的条目不许算到本次头上。
    check("存量不计", {"trit-legacy-N": True}, {"trit-legacy-N": True}, {}, 0, [])
    # 3) 没有 trit 标记的东西一律不管（别的程序和系统自己的临时文件）。
    check("外来条目", {}, {"pip-XYZ": False, "systemd-private-1": True}, {}, 0, [])
    # 4) 未豁免的族按条数计入。
    check("新增目录", base, {**base, "trit-newfixture-12-3-456": True}, {}, 1,
          ["trit-newfixture-N-N-N"])
    # 5) 豁免且没超 ⇒ 不计入，但仍然点名（否则人不知道门看见了什么）。
    check("豁免内放行", base, {**base, "trit-newfixture-12-3-456": True},
          {"trit-newfixture-N-N-N": 2}, 0, ["trit-newfixture-N-N-N"])
    # 6) 豁免但超出 ⇒ 只计超出的部分。
    check("豁免外照计", base,
          {**base, "trit-newfixture-1-2": True, "trit-newfixture-3-4": True,
           "trit-newfixture-5-6": True},
          {"trit-newfixture-N-N": 1}, 2, ["trit-newfixture-N-N"])
    # 7) 文件类产物（.lock/.journal）与目录同账。
    check("文件残留", base, {**base, "trit-ledger-state-9-1-pending.jsonl.lock": False},
          {}, 1, ["trit-ledger-state-N-N-pending.jsonl.lock"])
    # 8) 同族多次运行必须并进一族，否则豁免永远命中不了。
    fam_a = family_of("trit-host-fleet-runner-ws-39116-8-1796623128428746200")
    fam_b = family_of("trit-host-fleet-runner-ws-40001-2-1899999999999999999")
    if fam_a == fam_b == "trit-host-fleet-runner-ws-N-N-ID":
        collapse += 1
    else:
        problems.append(f"[归一化] 同族没并上：{fam_a} / {fam_b}")
    # 9) 棘轮比较式不许反过来：0 上限时 1 个条目必须算超。
    counted, _ = judge(base, {**base, "trit-x-1": True}, {}, markers)
    if counted > 0:
        green += 1
    else:
        problems.append("[棘轮] 1 个新增条目在零上限下计入数为 0，判定式退化了")

    # 10+) 接线：一律走 main()，只测纯函数不等于接上线了。
    with tempfile.TemporaryDirectory(prefix="trit-tmpgate-selftest-") as scratch:
        root = Path(scratch)
        tmp = root / "tmp"
        tmp.mkdir()
        tmp2 = root / "tmp2"
        tmp2.mkdir()
        policy = root / "policy.json"
        policy.write_text(
            json.dumps(
                {"schema": TMP_POLICY_SCHEMA, "budget": {"max_new_entries": 0}, "known_leaks": []},
                ensure_ascii=False,
            ),
            encoding="utf-8",
        )
        snap = root / "snap.json"
        snap.write_text(json.dumps({"names": []}), encoding="utf-8")
        argv = ["--check", "--tmp-dir", str(tmp), "--policy", str(policy),
                "--baseline", str(snap)]

        code, out = _capture(argv)
        if code != 0:
            problems.append(f"[接线] 空临时目录应判 0，实际 rc={code} 输出 {out.strip()!r}")
        else:
            wire += 1
        (tmp / "trit-stray-1-2-333").mkdir()
        code, out = _capture(argv)
        named = [line for line in out.splitlines() if "trit-stray-N-N-N" in line]
        if code != 1 or len(named) != 1:
            problems.append(f"[接线] 残留应判 1 且点名族名，实际 rc={code} 点名 {len(named)} 处")
        else:
            wire += 1
        # 上限抬到 5 以后同样的残留就该放行：证明上限真在起作用，而不是硬编码拦一切。
        loose = root / "loose.json"
        loose.write_text(
            json.dumps(
                {"schema": TMP_POLICY_SCHEMA, "budget": {"max_new_entries": 5}, "known_leaks": []},
                ensure_ascii=False,
            ),
            encoding="utf-8",
        )
        code, _ = _capture(["--check", "--tmp-dir", str(tmp), "--policy", str(loose),
                           "--baseline", str(snap)])
        if code != 0:
            problems.append(f"[接线] 上限 5 时 1 个残留应放行，实际 rc={code}")
        else:
            wire += 1
        # 策略缺失 / 快照读不出 / 临时目录取不到 ⇒ 都判红：读不到不等于没有。
        # 一律用空的 tmp2，免得「目录里本来就有残留」把三条红混成一个成因。
        broken = root / "坏快照.json"
        broken.write_text("{这不是 JSON", encoding="utf-8")
        for title, argv in [
            ("策略缺失", ["--check", "--tmp-dir", str(tmp2), "--policy", str(root / "无此文件.json"),
                        "--baseline", str(snap)]),
            ("快照读不出", ["--check", "--tmp-dir", str(tmp2), "--policy", str(policy),
                         "--baseline", str(broken)]),
            ("临时目录取不到", ["--check", "--tmp-dir", str(root / "无此目录"),
                           "--policy", str(policy), "--baseline", str(snap)]),
        ]:
            code, _ = _capture(argv)
            if code != 1:
                problems.append(f"[接线] {title} 应判 1，实际 rc={code}")
            else:
                wire += 1
        # 被包裹命令自己的退出码不许被门盖掉：测试红而门绿，等于把失败藏起来。
        sleeper = [sys.executable, "-c", "raise SystemExit(3)"]
        code, _ = _capture(
            ["--check", "--tmp-dir", str(tmp2), "--policy", str(policy), "--baseline", str(snap),
             "--"] + sleeper
        )
        if code != 3:
            problems.append(f"[接线] 被包裹命令 rc=3 应原样透传，实际 rc={code}")
        else:
            wire += 1
        # 私有 TMP 的回收：git 对象是只读文件，Windows 上直接 rmtree 报 WinError 5——
        # 这条漏过一次（门自己把 trit-gate-isolated-* 留在盘上）。
        stale = root / "隔离TMP残留"
        obj = stale / "objects" / "4b"
        obj.mkdir(parents=True)
        blob = obj / "825dc642cb6eb9a060e54bf8d69288fbee4904"
        blob.write_bytes(b"x")
        blob.chmod(0o444)
        reason = _remove_tree(stale)
        if reason or stale.exists():
            problems.append(f"[接线] 只读文件的私有 TMP 没删干净：{reason!r}")
        else:
            wire += 1
        # 反证：删不掉时必须报原因，不许把失败咽成"已清理"。
        if _remove_tree(root / "根本没有这个目录") == "":
            problems.append("[接线] 路径不存在时 _remove_tree 返回了空原因，等于永远报成功")
        else:
            wire += 1
        # 打印不许在 cp1252 流上丢字：另起一个子进程，逼它的 stdout 用 cp1252（GitHub 的
        # windows runner 就是这个默认），读回来必须还是原字。缺这条重配，这里就是 `?????`。
        child = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).resolve()),
                "--check",
                "--tmp-dir",
                str(tmp2),
                "--policy",
                str(policy),
                "--baseline",
                str(snap),
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env={**os.environ, "PYTHONIOENCODING": "cp1252"},
            check=False,
        )
        if "临时目录" not in child.stdout or "?" in child.stdout:
            problems.append(f"[接线] cp1252 下中文打印丢了字：{child.stdout.strip()[:120]!r}")
        else:
            wire += 1

    for problem in problems:
        print(f"FAIL {problem}", file=sys.stderr)
    if problems:
        say(f"tmp_residue_scan self-test: 判红（{len(problems)} 例不符）")
        return 1
    say(
        "tmp_residue_scan self-test: ok（判定 "
        f"{green}/8、归一化 {collapse}/1、接线 {wire}/10）"
    )
    return 0


def _capture(argv: list[str]) -> tuple[int, str]:
    """跑 `main(argv)` 并把输出接回来——判定不许被打印格式绑架。"""
    import io
    from contextlib import redirect_stdout

    buffer = io.StringIO()
    with redirect_stdout(buffer):
        code = main(argv)
    return code, buffer.getvalue()


# --------------------------------------------------------------------------- 入口


def main(argv: list[str] | None = None) -> int:
    # 打印落点先钉死：Windows runner 的 stdout 是 cp1252，`say()` 的降级只能把中文换成
    # `?????`（实测 PR #143 的 windows job：`????? trit* ???152 ??????? 155`）——判定走退出码
    # 不受影响，但红了就查不到文案说的到底是哪条。重配成 UTF-8 后 CI 日志与本机重定向都是原字。
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except (AttributeError, ValueError):
            pass
    argv = list(sys.argv[1:] if argv is None else argv)
    # `--` 之后的东西整段当成被包裹的命令：argparse 对 `--` 的处理在不同小版本上不一致，
    # 宁可在解析前手动切一刀，也不把判定挂在一个不确定的分隔符语义上。
    if "--" in argv:
        cut = argv.index("--")
        wrapped, argv = argv[cut + 1 :], argv[:cut]
    else:
        wrapped = []
    parser = argparse.ArgumentParser(description="TMP 残留门")
    parser.add_argument("--root", default=".", help="仓库根（定位策略文件）")
    parser.add_argument("--tmp-dir", default="", help="要审的临时目录，默认取系统 TEMP")
    parser.add_argument("--policy", default="", help=f"策略文件，默认 {TMP_POLICY_REL}")
    parser.add_argument("--check", action="store_true", help="判定模式（默认只体检）")
    parser.add_argument("--inventory", action="store_true", help="只看存量，不判红")
    parser.add_argument("--isolate", action="store_true", help="给被包裹的命令换一个私有 TMP")
    parser.add_argument("--baseline", default="", help="跑前快照 JSON；不给就当空集")
    parser.add_argument("--snapshot-out", default="", help="把当前快照写到这里（两段式用法）")
    parser.add_argument("--emit-policy", action="store_true", help="输出可直接粘贴的策略片段")
    parser.add_argument("--json", action="store_true", help="只输出 ASCII JSON 报告")
    parser.add_argument("--self-test", action="store_true", help="跑门自身的反证用例")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    policy_path = Path(args.policy) if args.policy else Path(args.root) / TMP_POLICY_REL
    policy, error = load_policy(policy_path)
    if policy is None:
        say(f"TMP 残留：判红（{error}）")
        return 1
    limit = policy["max_new_entries"]

    isolate_dir: Path | None = None
    if args.isolate:
        parent = resolve_tmp(args.tmp_dir)
        if not wrapped:
            say("提示：--isolate 只在包住命令（`-- <cmd>`）时才有意义")
        if parent is None or not parent.is_dir():
            say(f"TMP 残留：判红（私有 TMP 的落点不可用：{parent}）")
            return 1
        try:
            isolate_dir = Path(tempfile.mkdtemp(prefix="trit-gate-isolated-", dir=str(parent)))
        except OSError as error:
            say(f"TMP 残留：判红（私有 TMP 建不出来：{error}）")
            return 1
        target = isolate_dir
    else:
        target = resolve_tmp(args.tmp_dir)
        if target is None:
            say("TMP 残留：判红（定不住临时目录）")
            return 1

    try:
        return run_with_gate(args, policy, target, wrapped, limit)
    finally:
        if isolate_dir is not None:
            reason = _remove_tree(isolate_dir)
            if reason:
                say(f"  私有 TMP 没删干净：{isolate_dir}（{reason}）")


def _force_writable(path: Path) -> None:
    """去掉整棵树的只读位。

    git 的对象文件写的是 0444，测试夹具里一旦建过 `objects/`，Windows 上 `rmtree`
    就直接 WinError 5——门自己造垃圾，这条实测漏过一次（私有 TMP 留在盘上）。
    """
    for item in path.rglob("*"):
        try:
            item.chmod(0o700 if item.is_dir() else 0o600)
        except OSError:
            pass  # 改不动就交给下面的 rmtree 报真原因
    try:
        path.chmod(0o700)
    except OSError:
        pass


def _remove_tree(path: Path) -> str:
    """删掉私有 TMP；删不掉就给出原因——门自己不许造垃圾。"""
    last = ""
    for attempt in range(3):
        _force_writable(path)
        try:
            shutil.rmtree(path)
            return ""
        except OSError as error:
            last = str(error)
            time.sleep(0.2 * (attempt + 1))
    return last


def run_with_gate(
    args: argparse.Namespace, policy: dict, target: Path, wrapped: list[str], limit: int
) -> int:
    if not target.is_dir():
        say(f"TMP 残留：判红（临时目录不存在：{target}）")
        return 1

    before: dict[str, bool] = {}
    if args.baseline and not wrapped:
        # 包住命令时以「开跑前现拍」为准，比一个可能过期的快照文件更准。
        try:
            raw = json.loads(Path(args.baseline).read_text(encoding="utf-8"))
            names = raw["names"]
            # `names` 允许是 dict（名字→是否目录）或纯列表：判定只看存在性。
            if isinstance(names, dict):
                before = {str(key): bool(value) for key, value in names.items()}
            else:
                before = {str(name): False for name in names}
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
            say(f"TMP 残留：判红（跑前快照读不出来：{args.baseline}（{error}））")
            return 1

    child_rc = 0
    if wrapped:
        try:
            before = snapshot(target)
        except OSError as error:
            say(f"TMP 残留：判红（跑前快照扫不出来：{error}）")
            return 1
        env = dict(os.environ)
        if "trit-gate-isolated-" in target.name:
            for key in ("TMP", "TEMP", "TMPDIR"):
                env[key] = str(target)
        try:
            child_rc = subprocess.call(wrapped, env=env)
        except OSError as error:
            say(f"TMP 残留：判红（命令起不来：{error}）")
            return 1

    try:
        after = snapshot(target)
    except OSError as error:
        say(f"TMP 残留：判红（跑后快照扫不出来：{error}）")
        return 1

    if args.snapshot_out:
        try:
            Path(args.snapshot_out).write_text(
                json.dumps({"dir": str(target), "names": after}, ensure_ascii=False),
                encoding="utf-8",
            )
        except OSError as error:
            say(f"TMP 残留：判红（快照写不进去：{error}）")
            return 1
        if not (args.check or args.inventory or args.emit_policy or args.json):
            say(f"快照已写入 {args.snapshot_out}（{len(after)} 个条目）")
            return child_rc

    counted, families = judge(before, after, policy["allowed"], policy["markers"])

    if args.json:
        print(json.dumps({
            "tmp": str(target),
            "counted_entries": counted,
            "limit": limit,
            "families": len(families),
            "findings": families,
            "ok": counted <= limit,
        }, ensure_ascii=True))
    elif args.inventory:
        standing = [name for name in after if is_marker(name, policy["markers"])]
        grouped: dict[str, int] = {}
        for name in standing:
            grouped[family_of(name)] = grouped.get(family_of(name), 0) + 1
        say(f"临时目录：{target}")
        say(f"存量 trit* 条目：{len(standing)} 个，{len(grouped)} 个族")
        for family, count in sorted(grouped.items(), key=lambda kv: (-kv[1], kv[0]))[:20]:
            say(f"  {count:>6}  {family}")
        if len(grouped) > 20:
            say(f"  …… 其余 {len(grouped) - 20} 个族省略")
        say("（存量不判红；本次运行的账走 --check，或 --isolate 包住命令）")
    elif args.emit_policy:
        say(emit_policy(counted, families, limit))
    else:
        report(counted, families, limit, target)

    if child_rc:
        return int(child_rc)
    return 1 if counted > limit else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
