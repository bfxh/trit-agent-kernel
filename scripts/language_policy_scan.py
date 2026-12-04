#!/usr/bin/env python3
"""语言策略机器门：量出各产物面的中英文分布，并按基线判"是否恶化"。

口径（与 `docs/LANGUAGE-POLICY.md` 一致，但只做**机器可判**的部分）：

- 文档面（`docs/**/*.md` 与仓库根 `*.md`）**硬门**：每篇必须含中文。
  JSON 夹具是机器契约，不参与；代码块（``` 围栏内）不计入统计。
- 代码面（`crates/**/*.rs` 的注释与字符串字面量）**棘轮**：中文数不得减少、
  英文数不得增加。main 的代码字符串以英文为主（2597 条英文 / 1236 条中文），
  按策略逐条硬拦会立刻红；棘轮把现状钉住，批量翻译时用 `--update` 收紧。
  `--update` 默认拒绝放宽，要放宽必须同时给 `--allow-regress --reason`，理由会写进基线。

扫描是 **token 级**的：尾随注释、`/* */` 块注释、跨行字符串、`\\` 续行、
原始字符串（`r"…"` / `r#"…"#`）都算进来——按行扫会漏掉一大片英文。
整段是代码 / 数据的字面量（SQL、shell、JSON、协议帧、命令行开关清单）按中性计：
策略明说标识符、路径、命令、协议名不翻译，把它们算成英文只会把棘轮逼红在不该翻译的东西上。

`--compare-ref <ref>`（一般给 `origin/main`）额外做两件事，都 fail closed：
- 基线自己只能收紧：与 `<ref>` 上的基线比，任何 en 调大 / zh 调小 / 文件数调大都判红
  （基线是同 PR 里的文件，只跟它自己比永远绿）；
- 逐文件棘轮：一个文件英文变多、中文变少就点名，总数对冲盖不住。

分类器（改它就会让基线对不上，从而逼人复核 —— 这是有意的）：
- `zh`：含 CJK 字符（U+4E00..U+9FFF）。
- `en`：不含 CJK、含空白、至少 3 个 ASCII 单词且其中一个长度 ≥ 4（近似"英文句子"）。
- `neutral`：其余。标识符 / 路径 / 命令行开关（没有空白）与以 `cargo`、`git`、
  `python3` 等开头的命令串都算中性——策略明说这些不翻译。
  HTTP 状态短语（`Internal Server Error` 等）、响应头行（`Content-Range: bytes 6-11/12`）
  与 MIME 类型（`text/plain; charset=utf-8`）也是协议名，同样算中性：翻了就把线上格式改了。
  已知局限：单个英文词的字面量（如 `"exceeds"`）落进 `neutral`，棘轮抓不到。

用法：
    python3 scripts/language_policy_scan.py --root .            # 只报告
    python3 scripts/language_policy_scan.py --root . --check    # 判红/判绿
    python3 scripts/language_policy_scan.py --root . --check --compare-ref origin/main
    python3 scripts/language_policy_scan.py --root . --update   # 收紧基线
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

BASELINE_REL = "docs/language-policy-baseline.json"
CJK = re.compile(r"[\u4e00-\u9fff]")
WORD = re.compile(r"[A-Za-z]{2,}")
SEPARATOR_CHARS = set("=-*/# \t")
SURFACES = ("docs", "code_comments", "code_strings")
RATCHET_SURFACES = ("code_comments", "code_strings")
FENCE = "```"
# 行尾的转义序列（`\` 续行、`\n` / `\t` / `\r`）不是内容，判类别前先剥掉。
ESCAPE_TAIL = re.compile(r"(?:\\[\\nrt])+$")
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
# 协议名不翻译：HTTP 状态短语、响应头与 MIME 类型是线上格式，翻了就把接口改了。
HTTP_REASON_PHRASES = frozenset(
    {
        "OK",
        "Created",
        "Accepted",
        "No Content",
        "Bad Request",
        "Unauthorized",
        "Forbidden",
        "Not Found",
        "Method Not Allowed",
        "Request Timeout",
        "Conflict",
        "Length Required",
        "Payload Too Large",
        "Too Many Requests",
        "Request Header Fields Too Large",
        "Internal Server Error",
        "Service Unavailable",
    }
)
# `Content-Range: bytes 6-11/12` 这类头行：名字在前，值里带数字 / 斜杠 / 分号。
HEADER_LINE = re.compile(r"^[A-Za-z][A-Za-z0-9-]*:\s")
# `text/plain; charset=utf-8` 这类类型串。
MIME_LINE = re.compile(r"^[\w.+-]+/[\w.+-]+(?:\s*;\s*[\w-]+=[\w-]+)*$")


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
    stripped = text.strip()
    if stripped in HTTP_REASON_PHRASES or MIME_LINE.match(stripped):
        return "neutral"
    if HEADER_LINE.match(stripped) and any(
        character.isdigit() or character in "/;" for character in stripped
    ):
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


def char_literal_end(text: str, start: int) -> int | None:
    """`'x'` / `'\\n'` / `'\\u{1F600}'` 返回闭引号之后的位置；生命周期 `&'a` 返回 None。"""
    length = len(text)
    cursor = start + 1
    if cursor < length and text[cursor] == "\\":
        cursor += 2
        while cursor < length and text[cursor] not in "'\n":
            cursor += 1
    else:
        cursor += 1
    if cursor < length and text[cursor] == "'":
        return cursor + 1
    return None


def raw_string_hashes(text: str, quote_index: int) -> int | None:
    """`r"…"` / `r#"…"#` / `br"…"` / `cr#"…"#` 返回 # 的个数；普通字符串返回 None。

    原始串不做转义：`r"\\\\?\\"` 的内容以反斜杠结尾，按普通串解析会把结尾的 `\\"`
    当成转义引号，一路吞到文件尾。
    """
    back = quote_index - 1
    hashes = 0
    while back >= 0 and text[back] == "#":
        hashes += 1
        back -= 1
    if back < 0 or text[back] != "r":
        return None
    before = back - 1
    if before >= 0 and text[before] in "bc":
        before -= 1
    if before >= 0 and (text[before].isalnum() or text[before] == "_"):
        return None
    return hashes


def rust_segments(text: str) -> tuple[list[str], list[str]]:
    """把 Rust 源码切成（注释行, 字符串字面量正文）。

    token 级而不是行级：尾随注释、`/* */`（可嵌套）、跨行字符串、`\\` 续行、
    原始字符串（`r"…"` / `r#"…"#`）以前都看不见，现在都算进来。行首 `//` 只是
    其中最简单的一种。
    """
    comments: list[str] = []
    strings: list[str] = []
    index = 0
    length = len(text)
    while index < length:
        character = text[index]
        if character == "/" and index + 1 < length:
            following = text[index + 1]
            if following == "/":
                end = text.find("\n", index)
                if end < 0:
                    end = length
                raw = text[index + 2 : end]
                if raw.startswith(("/", "!")):
                    raw = raw[1:]
                if raw.startswith(" "):
                    raw = raw[1:]
                comments.append(raw)
                index = end + 1
                continue
            if following == "*":
                depth = 1
                cursor = index + 2
                while cursor < length and depth:
                    if text.startswith("/*", cursor):
                        depth += 1
                        cursor += 2
                    elif text.startswith("*/", cursor):
                        depth -= 1
                        cursor += 2
                    else:
                        cursor += 1
                body = text[index + 2 : max(index + 2, cursor - 2)]
                if body.startswith(("*", "!")):
                    body = body[1:]
                comments.extend(body.split("\n"))
                index = cursor
                continue
        if character == '"':
            hashes = raw_string_hashes(text, index)
            if hashes is not None:
                terminator = '"' + "#" * hashes
                end = text.find(terminator, index + 1)
                if end < 0:
                    strings.append(text[index + 1 :])
                    index = length
                else:
                    strings.append(text[index + 1 : end])
                    index = end + len(terminator)
                continue
            cursor = index + 1
            while cursor < length:
                if text[cursor] == "\\":
                    cursor += 2
                    continue
                if text[cursor] == '"':
                    break
                cursor += 1
            strings.append(text[index + 1 : min(cursor, length)])
            index = cursor + 1
            continue
        if character == "'":
            closing = char_literal_end(text, index)
            index = closing if closing is not None else index + 1
            continue
        index += 1
    return comments, strings


def is_switch_token(token: str) -> bool:
    """开关（`--root`）、占位符（`<dir>`）、候选表（`a|b|c`）与纯括号算开关类。"""
    bare = token.strip("[](){},\\\"'`|")
    if not bare:
        return True
    if bare.startswith("-"):
        return True
    if bare.startswith("<") and bare.endswith(">"):
        return True
    return "|" in bare


def line_is_switch_list(text: str) -> bool:
    """一行里开关类 token 过半就算命令行开关清单，按中性计。"""
    tokens = text.split()
    if not tokens:
        return False
    return sum(1 for token in tokens if is_switch_token(token)) * 2 >= len(tokens)


def literal_is_code(body: str) -> bool:
    """整段字面量是代码 / 数据（SQL、shell、JSON、协议帧、开关清单）而非英文散文。

    这类内容按策略本来就不翻译（标识符、路径、命令、协议名），算成英文会把
    棘轮逼红在根本不该翻译的东西上。
    """
    stripped = body.strip()
    if not stripped:
        return False
    if stripped.startswith(("{", "[")) and ":" in stripped:
        return True  # JSON / 结构体字面量
    if "HTTP/" in stripped or "\\r\\n" in stripped:
        return True  # 协议帧
    if re.search(r"\b(CREATE\s+TABLE|INSERT\s+INTO|PRIMARY\s+KEY|NOT\s+NULL)\b", stripped):
        return True  # SQL
    if re.search(
        r"\$\w|Write-Output|printf|^\s*(?:if|while|elif|else|do|done|then|fi)\b",
        stripped,
        re.MULTILINE,
    ):
        return True  # shell / PowerShell
    tokens = stripped.split()
    if tokens and sum(1 for token in tokens if is_switch_token(token)) * 2 >= len(tokens):
        return True  # 命令行开关清单
    return False


def comment_items(lines: list[str]) -> list[str]:
    """注释逐行计；注释里的 ``` 围栏（doctest 示例代码）不计入。"""
    items: list[str] = []
    in_fence = False
    for raw in lines:
        stripped = raw.strip()
        if stripped.startswith(FENCE):
            in_fence = not in_fence
            continue
        if in_fence or not stripped or set(stripped) <= SEPARATOR_CHARS:
            continue
        items.append(stripped)
    return items


def string_items(literals: list[str]) -> list[tuple[str, bool]]:
    """字符串逐行计；`\\` 续行留下的尾反斜杠不算内容。

    第二项为真表示整段字面量是代码 / 数据，这一行按中性计。
    """
    items: list[tuple[str, bool]] = []
    for body in literals:
        code = literal_is_code(body)
        for raw in body.split("\n"):
            stripped = ESCAPE_TAIL.sub("", raw.strip()).strip()
            if stripped:
                items.append((stripped, code or line_is_switch_list(stripped)))
    return items


def count_items(relative: str, text: str, counts: dict) -> None:
    if relative.endswith(".md"):
        in_fence = False
        for line in text.splitlines():
            stripped = line.strip()
            if stripped.startswith(FENCE):
                in_fence = not in_fence
                continue
            if in_fence or not stripped:
                continue
            counts["docs"][classify(stripped)] += 1
        return
    comments, strings = rust_segments(text)
    for item in comment_items(comments):
        counts["code_comments"][classify(item)] += 1
    for item, code in string_items(strings):
        label = classify(item)
        # 代码 / 数据字面量里的英文行按中性计；含中文的行照旧算中文。
        counts["code_strings"]["neutral" if code and label == "en" else label] += 1


def file_counts(relative: str, text: str) -> dict:
    counts = {surface: {"zh": 0, "en": 0, "neutral": 0} for surface in SURFACES}
    count_items(relative, text, counts)
    return counts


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
        if path.suffix == ".md" and not CJK.search(text):
            english_docs.append(relative)
        count_items(relative, text, counts)
    return {"files": files, "counts": counts, "english_docs": sorted(english_docs)}


def load_baseline(root: Path) -> dict | None:
    path = root / BASELINE_REL
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (json.JSONDecodeError, OSError) as error:
        raise SystemExit(f"基线读不了 {path}: {error}") from error


def load_ref_baseline(root: Path, ref: str) -> dict:
    """取 <ref> 上的基线；取不到就判红——查不到不等于没问题。"""
    try:
        process = subprocess.run(
            ["git", "-C", str(root), "show", f"{ref}:{BASELINE_REL}"],
            capture_output=True,
            check=False,
        )
    except OSError as error:
        raise SystemExit(f"跑不了 git，取不到 {ref} 的基线：{error}") from error
    if process.returncode != 0:
        detail = process.stderr.decode("utf-8", "replace").strip()
        raise SystemExit(f"取不到 {ref}:{BASELINE_REL}（{detail}）：查不到不等于没问题")
    try:
        return json.loads(process.stdout.decode("utf-8"))
    except json.JSONDecodeError as error:
        raise SystemExit(f"{ref}:{BASELINE_REL} 不是 JSON：{error}") from error


def baseline_loosening(current: dict, reference: dict) -> list[str]:
    """基线自己只能收紧：任何 en 调大 / zh 调小 / 文件数调大都是手工放宽。"""
    problems: list[str] = []
    if current.get("schema") != reference.get("schema"):
        problems.append(
            f"基线 schema {reference.get('schema')} → {current.get('schema')}：口径变了要同步改两侧"
        )
    now_files = current.get("files")
    was_files = reference.get("files")
    if isinstance(now_files, int) and isinstance(was_files, int) and now_files > was_files:
        problems.append(f"基线 files {was_files} → {now_files}：只许减少")
    for surface in RATCHET_SURFACES:
        now = current.get("counts", {}).get(surface)
        was = reference.get("counts", {}).get(surface)
        if not isinstance(now, dict) or not isinstance(was, dict):
            problems.append(f"基线 {surface} 计数缺失或形状不对")
            continue
        if now.get("en", 0) > was.get("en", 0):
            problems.append(
                f"基线 {surface} 英文 {was.get('en', 0)} → {now.get('en', 0)}：基线只许收紧"
            )
        if now.get("zh", 0) < was.get("zh", 0):
            problems.append(
                f"基线 {surface} 中文 {was.get('zh', 0)} → {now.get('zh', 0)}：基线只许收紧"
            )
    return problems


def ref_blobs(root: Path, ref: str, names: list[str]) -> dict[str, bytes]:
    """一次 `cat-file --batch` 取回 <ref> 上这些文件的正文。"""
    if not names:
        return {}
    query = "".join(f"{ref}:{name}\n" for name in names).encode("utf-8")
    try:
        process = subprocess.run(
            ["git", "-C", str(root), "cat-file", "--batch"],
            input=query,
            capture_output=True,
            check=False,
        )
    except OSError as error:
        raise SystemExit(f"跑不了 git，取不到 {ref} 的文件：{error}") from error
    if process.returncode != 0:
        detail = process.stderr.decode("utf-8", "replace").strip()
        raise SystemExit(f"取 {ref} 的文件失败（{detail}）：查不到不等于没问题")
    data = process.stdout
    blobs: dict[str, bytes] = {}
    index = 0
    for name in names:
        end = data.find(b"\n", index)
        if end < 0:
            raise SystemExit(f"cat-file 输出在 {name} 处截断：查不到不等于没问题")
        header = data[index:end].decode("utf-8", "replace")
        index = end + 1
        if header.endswith(" missing"):
            continue
        fields = header.split()
        if len(fields) < 3 or fields[1] != "blob":
            raise SystemExit(f"cat-file 对 {name} 的回包认不出来：{header}")
        size = int(fields[2])
        blobs[name] = data[index : index + size]
        index += size + 1
    return blobs


def per_file_regressions(root: Path, ref: str) -> list[str]:
    """逐文件棘轮：一个文件英文变多、中文变少就要点名，总数对冲盖不住。"""
    paths = list(iter_files(root))
    names = [path.relative_to(root).as_posix() for path in paths]
    blobs = ref_blobs(root, ref, names)
    problems: list[str] = []
    for path, relative in zip(paths, names):
        try:
            text = path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError) as error:
            raise SystemExit(f"读不了 {path}: {error}") from error
        now = file_counts(relative, text)
        blob = blobs.get(relative)
        if blob is None:
            was = {surface: {"zh": 0, "en": 0, "neutral": 0} for surface in SURFACES}
        else:
            try:
                was = file_counts(relative, blob.decode("utf-8"))
            except UnicodeDecodeError as error:
                raise SystemExit(f"{ref}:{relative} 不是 UTF-8：{error}") from error
        for surface in RATCHET_SURFACES:
            if now[surface]["en"] > was[surface]["en"]:
                problems.append(
                    f"{relative} {surface} 英文 {was[surface]['en']} → {now[surface]['en']}"
                )
            if now[surface]["zh"] < was[surface]["zh"]:
                problems.append(
                    f"{relative} {surface} 中文 {was[surface]['zh']} → {now[surface]['zh']}"
                )
    return problems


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
        "--compare-ref",
        default="",
        help="跟某个 ref（一般是 origin/main）比：基线只许收紧，且逐文件点名恶化文件",
    )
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
    if args.compare_ref:
        reference = load_ref_baseline(root, args.compare_ref)
        current = load_baseline(root)
        if current is not None:
            problems.extend(baseline_loosening(current, reference))
        problems.extend(per_file_regressions(root, args.compare_ref))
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
