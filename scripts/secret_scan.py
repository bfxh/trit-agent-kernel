#!/usr/bin/env python3
"""高置信度密钥扫描：只报可验证前缀，不做 "password=" 之类猜测。

用法：
    python3 scripts/secret_scan.py [--root <dir>] [--allow scripts/secret_scan_allow.txt]

退出码：0 干净；1 命中；2 参数或 IO 错误。
输出只给 `路径:行号 规则`，不回显密钥正文。

豁免规则：
- 行内注释含 `allowlist secret` 才豁免该行；理由写在同一条注释里。
- 路径豁免写在 `scripts/secret_scan_allow.txt`，每行 `路径  # 理由`；
  没有理由的条目按错误处理（fail-closed），避免“整目录静音”。
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

RULES: list[tuple[str, re.Pattern[str]]] = [
    ("private-key", re.compile(r"-----BEGIN (?:RSA |EC |OPENSSH |DSA )?PRIVATE KEY-----")),
    ("github-token", re.compile(r"gh[pousr]_[A-Za-z0-9]{36,}")),
    ("github-pat", re.compile(r"github_pat_[A-Za-z0-9_]{60,}")),
    ("aws-access-key", re.compile(r"AKIA[0-9A-Z]{16}")),
    ("slack-token", re.compile(r"xox[abprs]-[A-Za-z0-9-]{10,}")),
    ("google-api-key", re.compile(r"AIza[0-9A-Za-z_-]{35}")),
    ("openai-style-key", re.compile(r"sk-[A-Za-z0-9]{32,}")),
]

SKIP_DIRS = {
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "dist",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
}

MAX_BYTES = 2 * 1024 * 1024
INLINE_ALLOW = "allowlist secret"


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
    for current, dirs, files in os.walk(root):
        dirs[:] = [name for name in dirs if name not in SKIP_DIRS]
        for name in files:
            yield Path(current) / name


def scan_file(path: Path, root: Path, allowed: set[str]) -> list[str]:
    relative = path.relative_to(root).as_posix()
    if relative in allowed:
        return []
    try:
        if path.stat().st_size > MAX_BYTES:
            return []
        data = path.read_bytes()
    except OSError:
        return []
    if b"\x00" in data:
        return []
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        return []
    findings: list[str] = []
    for number, line in enumerate(text.splitlines(), start=1):
        if INLINE_ALLOW in line:
            continue
        for rule, pattern in RULES:
            if pattern.search(line):
                findings.append(f"{relative}:{number} {rule}")
                break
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
