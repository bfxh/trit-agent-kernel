#!/usr/bin/env python3
"""高置信度密钥扫描：只报可验证前缀，不做 "password=" 之类猜测。

用法：
    python3 scripts/secret_scan.py [--root <dir>] [--allow scripts/secret_scan_allow.txt]

退出码：0 干净；1 命中；2 参数或 IO 错误。
输出只给 `路径:行号 规则`，不回显密钥正文。

扫描范围：
- 文件清单优先用 `git ls-files --cached --others --exclude-standard`：
  跟踪中的文件与未忽略的未跟踪文件都要扫，`dist/`、`node_modules/`、`venv/`
  这类目录**不按名字整棵剪掉**（`.gitignore` 不忽略它们时，密钥会直接进 main）。
- 拿不到 git（非仓库 / 没装 git）时退回目录遍历，只跳 `.git` 与 `target`。

fail closed：
- 读不了、含 NUL、不是 UTF-8 的文件一律**判红**，不静默放行；
- 超过扫描上限的文件扫前缀后仍判红，要求人工确认或登记豁免。

豁免规则：
- 行内注释含 `allowlist secret` 才豁免该行；理由写在同一条注释里。
  标记必须出现在**注释**里——写在字符串字面量里的标记不生效。
- 路径豁免写在 `scripts/secret_scan_allow.txt`，每行 `路径  # 理由`；
  没有理由的条目按错误处理（fail-closed），避免“整目录静音”。
"""

from __future__ import annotations

import argparse
import codecs
import re
import subprocess
import sys
from pathlib import Path

RULES: list[tuple[str, re.Pattern[str]]] = [
    # 通用私钥头：覆盖 RSA/EC/OPENSSH/DSA、PKCS#8 加密私钥与 PGP 私钥块。
    ("private-key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY[A-Z ]*-----")),
    ("github-token", re.compile(r"gh[pousr]_[A-Za-z0-9]{36,}")),
    ("github-pat", re.compile(r"github_pat_[A-Za-z0-9_]{60,}")),
    ("aws-access-key", re.compile(r"AKIA[0-9A-Z]{16}")),
    ("aws-temp-access-key", re.compile(r"ASIA[0-9A-Z]{16}")),
    ("slack-token", re.compile(r"xox[abprs]-[A-Za-z0-9-]{10,}")),
    ("google-api-key", re.compile(r"AIza[0-9A-Za-z_-]{35}")),
    # `sk-` 后允许连字符与下划线：sk-proj-… / sk-ant-api03-… 这类形态才不会被漏掉。
    ("openai-style-key", re.compile(r"sk-[A-Za-z0-9_-]{32,}")),
]

# 退回遍历时唯一允许整棵跳过的目录：版本库元数据与构建产物。
SKIP_DIRS = {".git", "target"}

# 整文件读进内存已经不需要了：统一按块读，超大文件也能扫。
CHUNK_BYTES = 1 << 20
# 扫描上限：超过只扫前缀，并且**判红**要求人工确认（不静默放行）。
SCAN_LIMIT_BYTES = 256 * 1024 * 1024
INLINE_ALLOW = "allowlist secret"
COMMENT_STARTS = ("//", "/*", "#", "--", ";", "%")


def load_allowlist(path: Path) -> set[str]:
    """读取路径豁免；每条必须带 `# 理由`，否则报错退出。"""
    if not path.exists():
        return set()
    allowed: set[str] = set()
    for number, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        entry, sep, reason = line.partition("#")
        entry = entry.strip()
        reason = reason.strip()
        if not sep or not reason:
            print(f"{path}:{number}: 豁免条目缺少理由（格式：路径  # 理由）", file=sys.stderr)
            raise SystemExit(2)
        allowed.add(entry)
    return allowed


def iter_files(root: Path):
    """优先按 git 的跟踪/忽略口径列文件；拿不到 git 才退回遍历。"""
    try:
        process = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
            capture_output=True,
            check=False,
        )
    except (OSError, ValueError):
        process = None
    if process is not None and process.returncode == 0:
        for name in process.stdout.decode("utf-8", "replace").split("\0"):
            if name:
                yield root / name
        return
    for path in sorted(root.rglob("*")):
        if any(part in SKIP_DIRS for part in path.relative_to(root).parts):
            continue
        if path.is_file():
            yield path


def marker_in_comment(line: str) -> bool:
    """`allowlist secret` 只有落在注释里才算豁免；字符串字面量里的标记不生效。"""
    index = 0
    while index < len(line):
        character = line[index]
        if character == '"':
            index += 1
            while index < len(line):
                if line[index] == "\\":
                    index += 2
                    continue
                if line[index] == '"':
                    index += 1
                    break
                index += 1
            continue
        if character == "'":
            # 短的单引号串按字面量处理；Rust 生命周期（`&'a`）后面没有配对引号，
            # 不当字面量，否则会吞掉行尾注释里的豁免标记。
            closing = line.find("'", index + 1)
            if closing != -1 and closing - index <= 200:
                index = closing + 1
                continue
            index += 1
            continue
        for start in COMMENT_STARTS:
            if line.startswith(start, index):
                return INLINE_ALLOW in line[index:]
        index += 1
    return False


def scan_line(relative: str, number: int, line: str) -> list[str]:
    if INLINE_ALLOW in line and marker_in_comment(line):
        return []
    for rule, pattern in RULES:
        if pattern.search(line):
            return [f"{relative}:{number} {rule}"]
    return []


def scan_file(path: Path, root: Path, allowed: set[str]) -> list[str]:
    relative = path.relative_to(root).as_posix()
    if relative in allowed:
        return []
    findings: list[str] = []
    try:
        handle = path.open("rb")
    except OSError as error:
        return [f"{relative}:0 读不了（{error}）：放行等于不扫"]
    with handle:
        decoder = codecs.getincrementaldecoder("utf-8")(errors="strict")
        number = 0
        buffer = ""
        scanned = 0
        truncated = False
        try:
            while True:
                block = handle.read(CHUNK_BYTES)
                if not block:
                    break
                if b"\x00" in block:
                    return [
                        f"{relative}:0 含 NUL 字节（疑似二进制）：不扫等于放行，需登记豁免"
                    ]
                scanned += len(block)
                buffer += decoder.decode(block)
                while True:
                    index = buffer.find("\n")
                    if index < 0:
                        break
                    number += 1
                    findings.extend(scan_line(relative, number, buffer[:index]))
                    buffer = buffer[index + 1 :]
                if scanned >= SCAN_LIMIT_BYTES:
                    truncated = True
                    break
            buffer += decoder.decode(b"", final=True)
            if buffer:
                number += 1
                findings.extend(scan_line(relative, number, buffer))
        except UnicodeDecodeError as error:
            return [f"{relative}:0 不是 UTF-8 文本（{error}）：不扫等于放行，需登记豁免"]
        except OSError as error:
            return [f"{relative}:0 读取中断（{error}）：放行等于不扫"]
    if truncated:
        findings.append(
            f"{relative}:0 超过 {SCAN_LIMIT_BYTES} 字节扫描上限，只扫了前缀：需人工确认或登记豁免"
        )
    return findings


def main() -> int:
    parser = argparse.ArgumentParser(description="高置信度密钥扫描")
    parser.add_argument("--root", default=".", help="仓库根目录")
    parser.add_argument(
        "--allow",
        default="scripts/secret_scan_allow.txt",
        help="路径豁免文件（相对仓库根）",
    )
    args = parser.parse_args()
    root = Path(args.root).resolve()
    if not root.is_dir():
        print(f"根目录不存在：{root}", file=sys.stderr)
        return 2
    allow_path = Path(args.allow)
    if not allow_path.is_absolute():
        allow_path = root / allow_path
    allowed = load_allowlist(allow_path)

    findings: list[str] = []
    for path in iter_files(root):
        findings.extend(scan_file(path, root, allowed))

    for finding in findings:
        print(finding)
    if findings:
        print(f"命中 {len(findings)} 处高置信度密钥；确认后按豁免规则登记", file=sys.stderr)
        return 1
    print("secret scan: clean")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
