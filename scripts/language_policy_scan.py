#!/usr/bin/env python3
"""语言策略机器门：量出各产物面的中英文分布，并按基线判"是否恶化"。

口径（与 `docs/LANGUAGE-POLICY.md` 一致，但只做**机器可判**的部分）：

- 文档面（`docs/**/*.md` 与仓库根 `*.md`）**硬门**：每篇必须含中文。
  JSON 夹具是机器契约，不参与；代码块（``` 围栏内）不计入统计。
- 代码面（`crates/**/*.rs` 的注释行与字符串字面量）**棘轮**：中文数不得减少、
  英文数不得增加。main 的代码字符串以英文为主（2597 条英文 / 1236 条中文），
  按策略逐条硬拦会立刻红；棘轮把现状钉住，批量翻译时用 `--update` 收紧。
  `--update` 默认拒绝放宽，要放宽必须同时给 `--allow-regress --reason`，理由会写进基线。

分类器（改它就会让基线对不上，从而逼人复核 —— 这是有意的）：
- `zh`：含 CJK 字符（U+4E00..U+9FFF）。
- `en`：不含 CJK、含空白、至少 3 个 ASCII 单词且其中一个长度 ≥ 4（近似"英文句子"）。
- `neutral`：其余。标识符 / 路径 / 命令行开关（没有空白）与以 `cargo`、`git`、
  `python3` 等开头的命令串都算中性——策略明说这些不翻译。
  已知局限：单个英文词的字面量（如 `"exceeds"`）落进 `neutral`，棘轮抓不到。

用法：
    python3 scripts/language_policy_scan.py --root .            # 只报告
    python3 scripts/language_policy_scan.py --root . --check    # 判红/判绿
    python3 scripts/language_policy_scan.py --root . --update   # 收紧基线
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

BASELINE_REL = "docs/language-policy-baseline.json"
CJK = re.compile(r"[\u4e00-\u9fff]")
WORD = re.compile(r"[A-Za-z]{2,}")
COMMENT = re.compile(r"^//[/!]?\s?(.*)$")
STRING = re.compile(r'"([^"\\]*(?:\\.[^"\\]*)*)"')
SEPARATOR_CHARS = set("=-*/# \t")
SURFACES = ("docs", "code_comments", "code_strings")
RATCHET_SURFACES = ("code_comments", "code_strings")
# shell 命令按策略不翻译；这些前缀开头的串一律算中性。
COMMAND_PREFIXES = (
    "cargo ",
    "rustc ",
    "python ",
    "python3 ",
    "git ",
    "gh ",
    "bash ",
    "sh ",
    "cmd ",
    "powershell ",
    "npm ",
    "node ",
)


def say(text: str) -> None:
    """中文 Windows 控制台是 cp936，直接 print 会抛 UnicodeEncodeError。"""
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def classify(text: str) -> str:
    if CJK.search(text):
        return "zh"
    # 没有空白 ⇒ 标识符 / 路径 / 命令行开关：策略明说这些不翻译，不算英文。
    if not any(character.isspace() for character in text):
        return "neutral"
    if text.lstrip().startswith(COMMAND_PREFIXES):
        return "neutral"
    words = WORD.findall(text)
    if len(words) >= 3 and any(len(word) >= 4 for word in words):
        return "en"
    return "neutral"


def iter_files(root: Path):
    for path in sorted(root.glob("crates/**/*.rs")):
        if "target" in path.parts:
            continue
        yield path
    for path in sorted(root.glob("docs/**/*.md")):
        yield path
    for path in sorted(root.glob("*.md")):
        yield path


def scan(root: Path) -> dict:
    counts = {surface: {"zh": 0, "en": 0, "neutral": 0} for surface in SURFACES}
    english_docs: list[str] = []
    files = 0
    for path in iter_files(root):
        files += 1
        try:
            text = path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError) as error:
            raise SystemExit(f"读不了 {path}: {error}") from error
        relative = path.relative_to(root).as_posix()
        if path.suffix == ".md":
            if not CJK.search(text):
                english_docs.append(relative)
            in_fence = False
            for line in text.splitlines():
                stripped = line.strip()
                if stripped.startswith("```"):
                    in_fence = not in_fence
                    continue
                if in_fence or not stripped:
                    continue
                counts["docs"][classify(stripped)] += 1
            continue
        for line in text.splitlines():
            stripped = line.strip()
            match = COMMENT.match(stripped)
            if match:
                body = match.group(1).strip()
                if not body or set(body) <= SEPARATOR_CHARS:
                    continue
                counts["code_comments"][classify(body)] += 1
                continue
            for literal in STRING.findall(line):
                if literal.strip():
                    counts["code_strings"][classify(literal)] += 1
    return {"files": files, "counts": counts, "english_docs": sorted(english_docs)}


def load_baseline(root: Path) -> dict | None:
    path = root / BASELINE_REL
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (json.JSONDecodeError, OSError) as error:
        raise SystemExit(f"基线读不了 {path}: {error}") from error


def regressions(result: dict, baseline: dict | None) -> list[dict]:
    """棘轮上的反向变化：英文变多或中文变少。"""
    if baseline is None:
        return []
    found: list[dict] = []
    for surface in RATCHET_SURFACES:
        now = result["counts"][surface]
        was = baseline.get("counts", {}).get(surface)
        if not isinstance(was, dict):
            found.append({"surface": surface, "kind": "基线缺该面计数", "from": None, "to": None})
            continue
        if now["en"] > was.get("en", 0):
            found.append(
                {"surface": surface, "kind": "en", "from": was.get("en", 0), "to": now["en"]}
            )
        if now["zh"] < was.get("zh", 0):
            found.append(
                {"surface": surface, "kind": "zh", "from": was.get("zh", 0), "to": now["zh"]}
            )
    return found


def judge(result: dict, baseline: dict | None) -> list[str]:
    problems: list[str] = []
    if result["files"] == 0:
        problems.append("一个文件都没扫到：扫描口径坏了，不能当绿")
    total = sum(sum(surface.values()) for surface in result["counts"].values())
    if total == 0:
        problems.append("一条文本都没扫到：扫描口径坏了，不能当绿")
    if result["english_docs"]:
        problems.append(
            "以下文档没有任何中文，违反 docs 面硬门：" + "、".join(result["english_docs"])
        )
    if baseline is None:
        problems.append(f"缺基线 {BASELINE_REL}：查不到不等于没问题")
        return problems
    for item in regressions(result, baseline):
        if item["kind"] == "en":
            problems.append(f"{item['surface']} 英文条目 {item['from']} → {item['to']}：只许减少")
        elif item["kind"] == "zh":
            problems.append(
                f"{item['surface']} 中文条目 {item['from']} → {item['to']}：不许把中文改写成英文"
            )
        else:
            problems.append(f"{item['surface']}：{item['kind']}")
    return problems


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="语言策略机器门")
    parser.add_argument("--root", default=".", help="仓库根")
    parser.add_argument("--check", action="store_true", help="按基线判红/判绿")
    parser.add_argument("--update", action="store_true", help="重写基线")
    parser.add_argument("--allow-regress", action="store_true", help="允许放宽棘轮（需 --reason）")
    parser.add_argument("--reason", default="", help="放宽棘轮的理由，写进基线")
    parser.add_argument(
        "--json",
        action="store_true",
        help="只输出 ASCII JSON，供机器读（避开 cp936 控制台的编码坑）",
    )
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    result = scan(root)

    if args.update:
        baseline = load_baseline(root)
        found = regressions(result, baseline)
        if found and not (args.allow_regress and args.reason.strip()):
            say("基线更新被拒：棘轮只许收紧。放宽要同时给 --allow-regress --reason。")
            for item in found:
                say(f"  - {item}")
            return 1
        path = root / BASELINE_REL
        path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "schema": "trit.language-policy-baseline/v1",
            "note": (
                "棘轮基线：code_comments / code_strings 的英文数只许减少、中文数不许减少。"
                "main 的代码字符串以英文为主，批量翻译时用 --update 收紧。"
            ),
            "files": result["files"],
            "counts": result["counts"],
        }
        if found:
            payload["regressions"] = [
                {**item, "reason": args.reason.strip()} for item in found
            ]
        path.write_text(
            json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
        )
        say(f"已重写基线 {BASELINE_REL}：{json.dumps(result['counts'], ensure_ascii=False)}")
        return 0

    if not args.json:
        say(f"扫描文件 {result['files']} 个")
        for surface in SURFACES:
            counts = result["counts"][surface]
            say(
                f"  {surface}: 中文 {counts['zh']} / 英文 {counts['en']} / 中性 {counts['neutral']}"
            )
        say(f"  零中文文档 {len(result['english_docs'])} 篇")

    if not args.check:
        return 0

    problems = judge(result, load_baseline(root))
    if args.json:
        # ensure_ascii：输出纯 ASCII，调用方按 UTF-8 解码也不会被 cp936 咬。
        print(
            json.dumps(
                {
                    "ok": not problems,
                    "files": result["files"],
                    "counts": result["counts"],
                    "english_docs": result["english_docs"],
                    "problems": problems,
                },
                ensure_ascii=True,
            )
        )
    if problems:
        if not args.json:
            say("语言策略门：红")
            for problem in problems:
                say(f"  - {problem}")
        return 1
    if not args.json:
        say("语言策略门：绿")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
