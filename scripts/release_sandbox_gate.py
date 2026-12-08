#!/usr/bin/env python3
"""release 档沙箱门：判定一次 `cargo test --release` 的日志是不是「真跑到了沙箱两族且全绿」。

`--release` 下才现形的那类红（见 BUILD-ISSUES.md §7：UpdateProcThreadAttribute 只记指针、
优化器回收存储，debug 档看不见）只有 release 跑一遍才看得见。本门不跑测试，只判日志：

- 日志里必须**有**结论行：读不到 `test result:` 一律判红（「读不到」不等于「没问题」）；
- 必须真跑到那两族：`appcontainer::tests::captured_run` 与
  `peer_link::tests::approved_control` 各自至少 1 例，且总通过数不少于 `--expect`；
  过滤串写错、libtest 把两个过滤串当成「与」而不是「或」、用例被改名——都会让门变成空转，
  空转必须判红，而不是绿；
- 有失败用例、或 `test result:` 不是 ok，判红。

用法：
    python scripts/release_sandbox_gate.py --log release-sandbox.log --expect 6
    python scripts/release_sandbox_gate.py --self-test
"""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import re
import sys
import tempfile
from pathlib import Path

# 两族用例名：门要证明「跑的就是它们」，不是「跑了 6 个不相干的用例」。
SANDBOX_FAMILIES = (
    "appcontainer::tests::captured_run",
    "peer_link::tests::approved_control",
)
RUNNING_PATTERN = re.compile(r"^running (\d+) tests?\b", re.MULTILINE)
RESULT_PATTERN = re.compile(
    r"^test result: (\w+)\. (\d+) passed; (\d+) failed;", re.MULTILINE
)
CASE_PATTERN = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)\b", re.MULTILINE)


def say(text: str) -> None:
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def judge(text: str, expect: int) -> tuple[list[str], dict]:
    problems: list[str] = []
    running = [int(item) for item in RUNNING_PATTERN.findall(text)]
    results = RESULT_PATTERN.findall(text)
    cases = CASE_PATTERN.findall(text)
    passed_names = [name for name, verdict in cases if verdict == "ok"]
    stats = {
        "running": running[-1] if running else None,
        "results": len(results),
        "cases": len(cases),
        "families": {
            family: sum(1 for name in passed_names if family in name)
            for family in SANDBOX_FAMILIES
        },
    }
    if not running:
        problems.append("日志里没有 `running N tests` 行：读不到这次运行跑了什么（读不到不等于没问题）")
    if not results:
        problems.append("日志里没有 `test result:` 行：读不到结论（读不到不等于没问题）")
        return problems, stats
    if len(results) > 1:
        problems.append(f"日志里有 {len(results)} 条 `test result:`：门只该判一个测试二进制的结论")
    verdict, passed, failed = results[-1][0], int(results[-1][1]), int(results[-1][2])
    stats["passed"] = passed
    stats["failed"] = failed
    if verdict != "ok" or failed:
        problems.append(f"测试结论不是全绿：result={verdict}，passed={passed}，failed={failed}")
    if passed < expect:
        problems.append(f"只通过了 {passed} 例，少于要求的 {expect} 例：过滤串可能写错或用例被改名")
    for family in SANDBOX_FAMILIES:
        if stats["families"][family] < 1:
            problems.append(f"没有跑到 {family} 族的任何用例：门会变成空转")
    if running and running[-1] != passed + failed + sum(
        1 for _, verdict in cases if verdict == "ignored"
    ):
        problems.append(
            f"计数对不上：running={running[-1]}，passed={passed}，failed={failed}，"
            f"ignored={sum(1 for _, verdict in cases if verdict == 'ignored')}"
        )
    return problems, stats


def cmd_check(args: argparse.Namespace) -> int:
    path = Path(args.log)
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        problems = [f"读不到日志 {path}：{error}（读不到不等于没问题）"]
        stats: dict = {}
    else:
        problems, stats = judge(text, args.expect)
    report = {"ok": not problems, "log": str(path), "expect": args.expect, **stats, "problems": problems}
    if args.json:
        print(json.dumps(report, ensure_ascii=True))
    else:
        say(f"release 沙箱门：{'绿' if report['ok'] else '红'}")
        say(f"  通过 {stats.get('passed', '?')} 例 / 失败 {stats.get('failed', '?')} 例（要求至少 {args.expect} 例）")
        for family in SANDBOX_FAMILIES:
            say(f"  {family}：{stats.get('families', {}).get(family, '?')} 例通过")
        for item in problems:
            say(f"  问题：{item}")
    return 0 if report["ok"] else 1


def _log(passed: int, failed: int, families: tuple[str, ...], verdict: str = "ok") -> str:
    lines = ["   Compiling trit-host v0.1.0", f"running {passed + failed} tests"]
    for index in range(passed):
        family = families[index % len(families)] if families else "other::tests::unrelated"
        lines.append(f"test {family}::case_{index} ... ok")
    for index in range(failed):
        family = families[index % len(families)] if families else "other::tests::unrelated"
        lines.append(f"test {family}::case_{index} ... FAILED")
    lines.append(f"test result: {verdict}. {passed} passed; {failed} failed; 0 ignored; 0 measured; 0 filtered out")
    return "\n".join(lines) + "\n"


def _without_running(text: str) -> str:
    return "".join(f"{line}\n" for line in text.splitlines() if not line.startswith("running"))


def _with_running(text: str, count: int) -> str:
    return "".join(
        f"running {count} tests\n" if line.startswith("running ") else f"{line}\n"
        for line in text.splitlines()
    )


def run_self_test() -> int:
    """反证：全绿且跑到两族才放行；红、空转、跑错族、读不到日志都必须判红。"""
    problems: list[str] = []
    cases = [
        ("全绿且跑到两族", _log(6, 0, SANDBOX_FAMILIES), 0),
        ("有失败用例", _log(5, 1, SANDBOX_FAMILIES), 1),
        # 下面三条各只由一条判据负责：少一条判据，自测就少一条反证。
        ("通过数不足但两族都跑到", _log(2, 0, SANDBOX_FAMILIES), 1),
        ("有失败但通过数达标", _log(6, 1, SANDBOX_FAMILIES), 1),
        ("结论行不是 ok", _log(6, 0, SANDBOX_FAMILIES, verdict="FAILED"), 1),
        ("空转：只跑到 0 例", _log(0, 0, ()), 1),
        ("跑的是不相干的用例", _log(6, 0, ("other::tests::unrelated",)), 1),
        ("只跑到一族", _log(6, 0, ("appcontainer::tests::captured_run",)), 1),
        ("结论行缺失", "running 6 tests\n", 1),
        ("running 行缺失", "test result: ok. 6 passed; 0 failed; 0 ignored\n", 1),
        ("计数对不上", "running 9 tests\ntest result: ok. 6 passed; 0 failed; 0 ignored\n", 1),
        # 下面两条各只由一条判据负责：前面的夹具会被别的判据顺手判红，隔离不出来。
        ("running 行缺失但用例与结论齐全", _without_running(_log(6, 0, SANDBOX_FAMILIES)), 1),
        ("running 与通过数对不上", _with_running(_log(6, 0, SANDBOX_FAMILIES), 9), 1),
    ]
    with tempfile.TemporaryDirectory() as raw:
        root = Path(raw)
        for name, text, expected in cases:
            path = root / "log.txt"
            path.write_text(text, encoding="utf-8")
            buffer = io.StringIO()
            with contextlib.redirect_stdout(buffer):
                code = main(["--log", str(path), "--expect", "6"])
            if code != expected:
                problems.append(f"{name}：应当返回 {expected}，实际 {code}（{buffer.getvalue().strip()[:120]}）")
        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer):
            code = main(["--log", str(root / "不存在.log"), "--expect", "6"])
        if code != 1:
            problems.append(f"读不到日志：应当返回 1，实际 {code}")
    if problems:
        for item in problems:
            say(f"release_sandbox_gate self-test: 判红（{item}）")
        return 1
    say("release_sandbox_gate self-test: ok（全绿放行；失败、空转、跑错族、缺结论行、读不到日志全部判红）")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="release 档沙箱门")
    parser.add_argument("--log", default=None, help="cargo test 的输出日志")
    parser.add_argument("--expect", type=int, default=6, help="至少要通过多少例")
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--self-test", action="store_true", help="跑门自身的反证用例")
    args = parser.parse_args(argv)
    if args.self_test:
        return run_self_test()
    if not args.log:
        say("要 --log <日志> 或 --self-test")
        return 2
    return cmd_check(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
