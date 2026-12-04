#!/usr/bin/env python3
"""cfg 双编译门：把"CI 从来不编译"的 cfg 分支翻出来，在本机编一遍。

为什么不是"把所有平台分支都翻一遍"：
本仓 CI 的 test job 跑 ubuntu / windows / macos，cross-check 跑 aarch64 / loongarch
linux —— `cfg(windows)` 与 `cfg(unix)` 的每一条分支都已经被某个 job 编过。全量翻转
要额外两遍 `cargo check`，而 20+ 个文件用了 `std::os::windows` / `libc::` 这类平台专属
API，翻过来必然假红。

真正没人编的是**第三个平台**的分支。本脚本做两件事：

1. 覆盖判据：每条 `#[cfg(...)]` 必须至少被一个 CI 平台或一个合成平台满足；
   谁都不满足 ⇒ 判红（这条分支永远不会被编到）。
2. 双编译：对每个合成平台（`foreign` = 既非 unix 也非 windows；`wasm32`），
   把仓拷到临时目录，按该平台重写 cfg 谓词，再跑 `cargo check --workspace --all-targets`。
   编不过 ⇒ 判红，除非在 `docs/cfg-flip-ledger.json` 的 `known_failures` 里登记了
   理由 / owner / 到期日。

判定用三值逻辑：平台原子给真/假，`test` / `feature` 这类与平台无关的原子给"未知"，
整体结果是"未知"也算"可能被满足"（`#[cfg(test)]` 在任何平台都可能成立）。

用法：
    python3 scripts/cfg_flip_check.py --root . --report          # 只报覆盖情况
    python3 scripts/cfg_flip_check.py --root . --check           # 覆盖 + 双编译
    python3 scripts/cfg_flip_check.py --root . --check --target-dir <dir>
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

LEDGER_REL = "docs/cfg-flip-ledger.json"
CFG = re.compile(r"#\[cfg\((?P<body>[^\]]*)\)\]")
TOKEN = re.compile(r'\s*(?:(?P<ident>[A-Za-z_][A-Za-z0-9_]*)|(?P<str>"[^"]*")|(?P<punct>[(),=]))')

PLATFORM_ATOMS = {
    "windows": ("os", "windows"),
    "unix": ("family", "unix"),
    "target_os": "os",
    "target_family": "family",
    "target_arch": "arch",
    "target_env": "env",
    "target_vendor": "vendor",
    "target_pointer_width": "pointer_width",
}

# 合成平台：CI 从不编译的两类"第三平台"。
SYNTHETIC = {
    "foreign": {
        "os": "none",
        "family": "none",
        "arch": "x86_64",
        "env": "",
        "vendor": "unknown",
        "pointer_width": "64",
    },
    "wasm32": {
        "os": "unknown",
        "family": "wasm",
        "arch": "wasm32",
        "env": "",
        "vendor": "unknown",
        "pointer_width": "32",
    },
}


def say(text: str) -> None:
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def tokenize(body: str) -> list[tuple[str, str]]:
    tokens: list[tuple[str, str]] = []
    position = 0
    while position < len(body):
        match = TOKEN.match(body, position)
        if not match or match.end() == position:
            if body[position].isspace():
                position += 1
                continue
            raise ValueError(f"认不出的 cfg 片段：{body[position:]!r}")
        position = match.end()
        if match.group("ident"):
            tokens.append(("ident", match.group("ident")))
        elif match.group("str"):
            tokens.append(("str", match.group("str").strip('"')))
        else:
            tokens.append(("punct", match.group("punct")))
    return tokens


class Parser:
    def __init__(self, tokens: list[tuple[str, str]]):
        self.tokens = tokens
        self.index = 0

    def peek(self) -> tuple[str, str] | None:
        return self.tokens[self.index] if self.index < len(self.tokens) else None

    def take(self) -> tuple[str, str]:
        token = self.tokens[self.index]
        self.index += 1
        return token

    def expect(self, kind: str, value: str) -> None:
        token = self.take()
        if token != (kind, value):
            raise ValueError(f"期望 {kind}:{value}，得到 {token}")

    def parse(self):
        node = self.parse_expr()
        if self.peek() is not None:
            raise ValueError(f"尾部多余：{self.tokens[self.index:]}")
        return node

    def parse_expr(self):
        token = self.take()
        if token[0] != "ident":
            raise ValueError(f"期望标识符，得到 {token}")
        name = token[1]
        if name in {"not", "all", "any"}:
            self.expect("punct", "(")
            children = []
            if self.peek() != ("punct", ")"):
                children.append(self.parse_expr())
                while self.peek() == ("punct", ","):
                    self.take()
                    children.append(self.parse_expr())
            self.expect("punct", ")")
            return (name, children)
        if self.peek() == ("punct", "="):
            self.take()
            value = self.take()
            if value[0] != "str":
                raise ValueError(f"{name} 的值必须是字符串，得到 {value}")
            return ("atom", name, value[1])
        return ("atom", name, None)


def atom_truth(node, platform: dict) -> str:
    _, name, value = node
    key = PLATFORM_ATOMS.get(name)
    if key is None:
        return "U"  # test / feature / doc 之类：与平台无关
    if isinstance(key, tuple):
        field, expected = key
        return "T" if platform.get(field) == expected else "F"
    return "T" if platform.get(key) == value else "F"


def evaluate(node, platform: dict) -> str:
    kind = node[0]
    if kind == "atom":
        return atom_truth(node, platform)
    if kind == "not":
        child = evaluate(node[1][0], platform)
        return {"T": "F", "F": "T", "U": "U"}[child]
    values = [evaluate(child, platform) for child in node[1]]
    if kind == "all":
        if "F" in values:
            return "F"
        return "T" if all(value == "T" for value in values) else "U"
    if "T" in values:
        return "T"
    return "F" if all(value == "F" for value in values) else "U"


def render(node, platform: dict) -> str:
    """按平台重写：平台原子换成 all() / any()，其余原样保留。"""
    kind = node[0]
    if kind == "atom":
        truth = atom_truth(node, platform)
        if truth == "U":
            _, name, value = node
            return name if value is None else f'{name} = "{value}"'
        return "all()" if truth == "T" else "any()"
    if kind == "not":
        return f"not({render(node[1][0], platform)})"
    inner = ", ".join(render(child, platform) for child in node[1])
    return f"{kind}({inner})"


def scan_predicates(root: Path) -> list[tuple[str, int, str, tuple]]:
    found = []
    for path in sorted(root.glob("crates/**/*.rs")):
        if "target" in path.parts:
            continue
        text = path.read_text(encoding="utf-8")
        for number, line in enumerate(text.splitlines(), 1):
            for match in CFG.finditer(line):
                body = match.group("body")
                try:
                    node = Parser(tokenize(body)).parse()
                except ValueError as error:
                    raise SystemExit(f"{path}:{number} cfg 解析失败：{error}") from error
                found.append((path.relative_to(root).as_posix(), number, body, node))
    return found


def load_ledger(root: Path) -> dict:
    path = root / LEDGER_REL
    if not path.is_file():
        raise SystemExit(f"缺台账 {LEDGER_REL}：查不到不等于没问题")
    return json.loads(path.read_text(encoding="utf-8"))


def ci_platforms(root: Path, ledger: dict) -> dict:
    workflow = (root / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    platforms = {}
    for entry in ledger["ci_platforms"]:
        evidence = entry["evidence"]
        if evidence not in workflow:
            raise SystemExit(f"ci.yml 里找不到 {evidence}：台账与 workflow 漂移了")
        platforms[entry["triple"]] = entry["attrs"]
    if not platforms:
        raise SystemExit("台账里一个 CI 平台都没有")
    return platforms


def coverage(predicates, platforms: dict, synthetic: dict) -> tuple[list, list]:
    uncovered = []
    synthetic_only = []
    for relative, number, body, node in predicates:
        by_ci = any(evaluate(node, attrs) != "F" for attrs in platforms.values())
        by_synthetic = [
            name for name, attrs in synthetic.items() if evaluate(node, attrs) != "F"
        ]
        if not by_ci and not by_synthetic:
            uncovered.append((relative, number, body))
        elif not by_ci:
            synthetic_only.append((relative, number, body, by_synthetic))
    return uncovered, synthetic_only


def flip_pass(root: Path, name: str, attrs: dict, target_dir: str | None) -> tuple[bool, str]:
    scratch = Path(tempfile.mkdtemp(prefix=f"cfg-flip-{name}-"))
    try:
        shutil.copytree(
            root,
            scratch / "repo",
            ignore=shutil.ignore_patterns(".git", "target", "node_modules"),
        )
        repo = scratch / "repo"
        rewritten = 0
        enabled = 0
        for path in sorted(repo.glob("crates/**/*.rs")):
            text = path.read_text(encoding="utf-8")
            lines = text.splitlines(keepends=True)
            for index, line in enumerate(lines):
                replacements = []
                for match in CFG.finditer(line):
                    node = Parser(tokenize(match.group("body"))).parse()
                    replacement = render(node, attrs)
                    if replacement == match.group("body"):
                        continue  # 与平台无关的谓词（test / feature）原样保留
                    rewritten += 1
                    if evaluate(node, attrs) == "T":
                        enabled += 1
                    replacements.append(
                        (match.start("body"), match.end("body"), replacement)
                    )
                for start, end, replacement in reversed(replacements):
                    line = line[:start] + replacement + line[end:]
                lines[index] = line
            path.write_text("".join(lines), encoding="utf-8")
        if rewritten == 0 or enabled == 0:
            return False, f"合成平台 {name} 一条分支都没翻出来：口径坏了，不能当绿"
        env = dict(os.environ)
        if target_dir:
            env["CARGO_TARGET_DIR"] = target_dir
        process = subprocess.run(
            ["cargo", "check", "--workspace", "--all-targets", "--keep-going"],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        if process.returncode == 0:
            return True, f"{name}：翻出 {rewritten} 条、点亮 {enabled} 条，编译通过"
        combined = (process.stdout + process.stderr).splitlines()
        picked: list[str] = []
        for index, line in enumerate(combined):
            if line.startswith(("error", "warning")) or line.lstrip().startswith("-->"):
                picked.extend(combined[index : index + 3])
        seen: set[str] = set()
        errors = [line for line in picked if not (line in seen or seen.add(line))]
        return False, f"{name}：编译失败\n" + "\n".join(errors[:80])
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


def main(argv: list[str]) -> int:
    # 中文 Windows 默认 cp936，重定向到文件时中文会变成乱码；判定本身不能因此读不出来。
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    except (AttributeError, ValueError):
        pass
    parser = argparse.ArgumentParser(description="cfg 双编译门")
    parser.add_argument("--root", default=".")
    parser.add_argument("--check", action="store_true", help="覆盖 + 双编译")
    parser.add_argument("--report", action="store_true", help="只报覆盖情况")
    parser.add_argument("--target-dir", default=None, help="复用已有 cargo 目标目录")
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    ledger = load_ledger(root)
    platforms = ci_platforms(root, ledger)
    predicates = scan_predicates(root)
    if not predicates:
        raise SystemExit("一条 cfg 都没扫到：口径坏了，不能当绿")

    uncovered, synthetic_only = coverage(predicates, platforms, SYNTHETIC)
    say(f"扫描 cfg 谓词 {len(predicates)} 条；CI 平台 {len(platforms)} 个")
    say(f"只有合成平台会编到的分支 {len(synthetic_only)} 条：")
    for relative, number, body, names in synthetic_only:
        say(f"  {relative}:{number}  cfg({body})  ← {'/'.join(names)}")
    if uncovered:
        say(f"没有任何平台会编到的分支 {len(uncovered)} 条：")
        for relative, number, body in uncovered:
            say(f"  {relative}:{number}  cfg({body})")

    if args.report or not args.check:
        return 1 if uncovered else 0

    problems: list[str] = []
    if uncovered:
        problems.append(f"{len(uncovered)} 条 cfg 分支没有任何平台会编到")
    known = {entry["pass"]: entry for entry in ledger.get("known_failures", [])}
    for name, attrs in SYNTHETIC.items():
        ok, detail = flip_pass(root, name, attrs, args.target_dir)
        say(detail)
        if not ok:
            entry = known.get(name)
            if entry and entry.get("reason") and entry.get("owner") and entry.get("expires"):
                say(f"  已登记豁免（owner={entry['owner']}，到期 {entry['expires']}）")
                continue
            problems.append(f"合成平台 {name} 编不过")
    if problems:
        say("cfg 双编译门：红")
        for problem in problems:
            say(f"  - {problem}")
        return 1
    say("cfg 双编译门：绿")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
