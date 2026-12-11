#!/usr/bin/env python3
"""重复实现机器门。

同一个问题被写第二遍，比漏检更难查：两处实现会各自漂移，谁也不知道哪份是准的。
本门扫四类重复：整文件相同、跨文件/同文件的连续代码块重复、同名常量重复定义。
契约在 docs/agent-dedupe-policy.json，人类面说明在 docs/DEDUPE-POLICY.md。

判定口径：

- 只拦**新增**重复：策略里的 `known_duplicates` 按「种类 + 文件集合 + 内容指纹」精确匹配，
  匹配上才算已知；指纹对不上（例如同一对文件里又复制了另一段）照样判红。
- 读不到文件、读不到策略一律判红：查不到不等于没问题。
- 基线条目若再也扫不到，只报警告：说明基线过期，该清掉，别让它变成免死金牌。

用法：
    python scripts/dedupe_scan.py --check
    python scripts/dedupe_scan.py --check --json
    python scripts/dedupe_scan.py --emit-baseline
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
from pathlib import Path

DEDUPE_POLICY_REL = "docs/agent-dedupe-policy.json"
DEDUPE_POLICY_SCHEMA = "trit.agent-dedupe-policy/v1"

# 行太短（`}`、`return None`）不参与种子，避免把语法骨架当成重复。
MIN_SEED_CHARS = 20
# 一行出现在太多文件里就是样板（许可证头、通用 import），不作为种子。
MAX_SEED_FILES = 20


def say(text: str) -> None:
    """中文 Windows 控制台是 cp936，直接 print 会抛 UnicodeEncodeError。"""
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def digest(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def load_policy(root: Path, override: str | None) -> tuple[Path, dict]:
    path = Path(override) if override else root / DEDUPE_POLICY_REL
    text = path.read_text(encoding="utf-8")
    policy = json.loads(text)
    if policy.get("schema") != DEDUPE_POLICY_SCHEMA:
        raise ValueError(f"{path} 的 schema 不是 {DEDUPE_POLICY_SCHEMA}")
    return path, policy


def iter_files(root: Path, policy: dict) -> list[Path]:
    scan = policy.get("scan", {})
    extensions = set(scan.get("extensions", []))
    skip_dirs = set(scan.get("skip_dirs", []))
    skip_globs = scan.get("skip_globs", [])
    found: list[Path] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(name for name in dirnames if name not in skip_dirs)
        for name in sorted(filenames):
            path = Path(dirpath) / name
            if extensions and path.suffix not in extensions:
                continue
            relative = path.relative_to(root).as_posix()
            if any(_glob_match(relative, pattern) for pattern in skip_globs):
                continue
            found.append(path)
    return found


def _glob_match(relative: str, pattern: str) -> bool:
    import fnmatch

    return fnmatch.fnmatch(relative, pattern)


def normalize_lines(text: str, scan: dict) -> list[tuple[int, str]]:
    """返回 (原始行号, 规范化文本)；空行与纯注释行不参与比对。"""
    normalize = scan.get("normalize", {})
    strip_comments = normalize.get("strip_comments", True)
    collapse = normalize.get("collapse_whitespace", True)
    out: list[tuple[int, str]] = []
    for number, raw in enumerate(text.splitlines(), start=1):
        line = raw.strip()
        if not line:
            continue
        if strip_comments and (line.startswith("#") or line.startswith("//")):
            continue
        if collapse:
            line = re.sub(r"\s+", " ", line)
        out.append((number, line))
    return out


def find_exact_files(files: list[Path], root: Path) -> tuple[list[dict], list[str]]:
    problems: list[str] = []
    by_hash: dict[str, list[str]] = {}
    for path in files:
        try:
            content = path.read_bytes()
        except OSError as error:
            problems.append(f"读不到 {path}：{error}（读不到不等于没问题）")
            continue
        by_hash.setdefault(hashlib.sha256(content).hexdigest(), []).append(
            path.relative_to(root).as_posix()
        )
    findings = []
    for fingerprint, members in sorted(by_hash.items()):
        if len(members) < 2:
            continue
        findings.append(
            {
                "kind": "exact_file",
                "fingerprint": fingerprint,
                "files": sorted(members),
                "detail": {"bytes": None},
            }
        )
    return findings, problems


def find_blocks(files: list[Path], root: Path, scan: dict) -> tuple[list[dict], list[str]]:
    problems: list[str] = []
    min_lines = int(scan.get("min_block_lines", 12))
    min_chars = int(scan.get("min_block_chars", 200))

    lines_by_file: dict[str, list[tuple[int, str]]] = {}
    for path in files:
        relative = path.relative_to(root).as_posix()
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as error:
            problems.append(f"读不到 {relative}：{error}（读不到不等于没问题）")
            continue
        lines_by_file[relative] = normalize_lines(text, scan)

    # 种复行的种字到文件的映射：只用够长、且不是到处都有的样板行。
    seeds: dict[str, set[str]] = {}
    for relative, lines in lines_by_file.items():
        for _, line in lines:
            if len(line) < MIN_SEED_CHARS:
                continue
            seeds.setdefault(digest(line), set()).add(relative)

    pairs: set[tuple[str, str]] = set()
    for members in seeds.values():
        if len(members) < 2 or len(members) > MAX_SEED_FILES:
            continue
        ordered = sorted(members)
        for first in range(len(ordered)):
            for second in range(first + 1, len(ordered)):
                pairs.add((ordered[first], ordered[second]))

    findings: list[dict] = []
    for left, right in sorted(pairs):
        left_lines = lines_by_file[left]
        right_lines = lines_by_file[right]
        left_index: dict[str, list[int]] = {}
        for index, (_, line) in enumerate(left_lines):
            if len(line) >= MIN_SEED_CHARS:
                left_index.setdefault(digest(line), []).append(index)
        covered: list[tuple[int, int, int, int]] = []
        for right_index, (_, line) in enumerate(right_lines):
            if len(line) < MIN_SEED_CHARS:
                continue
            for left_index_at in left_index.get(digest(line), []):
                if left == right and abs(left_index_at - right_index) < min_lines:
                    continue
                run = _extend_run(left_lines, right_lines, left_index_at, right_index)
                left_start, left_end, right_start, right_end = run
                if left_end - left_start + 1 < min_lines:
                    continue
                if any(
                    start_left <= left_start
                    and left_end <= end_left
                    and start_right <= right_start
                    and right_end <= end_right
                    for start_left, end_left, start_right, end_right in covered
                ):
                    continue
                body = chr(10).join(line for _, line in left_lines[left_start : left_end + 1])
                if len(body) < min_chars:
                    continue
                covered.append(run)
                findings.append(
                    {
                        "kind": "block",
                        "fingerprint": digest(body),
                        "files": sorted({left, right}),
                        "detail": {
                            "lines": len(body.splitlines()),
                            "chars": len(body),
                            "left": {
                                "file": left,
                                "start": left_lines[left_start][0],
                                "end": left_lines[left_end][0],
                            },
                            "right": {
                                "file": right,
                                "start": right_lines[right_start][0],
                                "end": right_lines[right_end][0],
                            },
                        },
                    }
                )
    findings.sort(key=lambda item: (item["files"], item["fingerprint"]))
    return findings, problems


def _extend_run(
    left: list[tuple[int, str]], right: list[tuple[int, str]], left_index: int, right_index: int
) -> tuple[int, int, int, int]:
    """从一对相同行出发，向前后各扩到不相等为止，返回最大公共段。"""
    start_left, start_right = left_index, right_index
    while (
        start_left > 0
        and start_right > 0
        and left[start_left - 1][1] == right[start_right - 1][1]
    ):
        start_left -= 1
        start_right -= 1
    end_left, end_right = left_index, right_index
    while (
        end_left + 1 < len(left)
        and end_right + 1 < len(right)
        and left[end_left + 1][1] == right[end_right + 1][1]
    ):
        end_left += 1
        end_right += 1
    return start_left, end_left, start_right, end_right


def find_constants(files: list[Path], root: Path, policy: dict) -> tuple[list[dict], list[str]]:
    problems: list[str] = []
    patterns = policy.get("constant_patterns", {})
    compiled = {suffix: re.compile(pattern) for suffix, pattern in patterns.items()}
    groups: dict[str, dict[str, str]] = {}
    for path in files:
        pattern = compiled.get(path.suffix)
        if pattern is None:
            continue
        relative = path.relative_to(root).as_posix()
        try:
            text = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as error:
            problems.append(f"读不到 {relative}：{error}（读不到不等于没问题）")
            continue
        for raw in text.splitlines():
            match = pattern.match(raw)
            if not match:
                continue
            name, value = match.group(1), match.group(2).strip()
            groups.setdefault(name, {})[relative] = value

    findings = []
    for name, members in sorted(groups.items()):
        if len(members) < 2:
            continue
        values = sorted(set(members.values()))
        payload = name + "|" + "|".join(f"{file}={value}" for file, value in sorted(members.items()))
        findings.append(
            {
                "kind": "constant",
                "fingerprint": digest(payload),
                "files": sorted(members),
                "detail": {
                    "name": name,
                    "values": {file: value for file, value in sorted(members.items())},
                    "diverging": len(values) > 1,
                },
            }
        )
    return findings, problems


def baseline_index(policy: dict) -> tuple[dict[tuple[str, str, tuple[str, ...]], dict], list[str], list[str]]:
    """返回（指纹 → 条目，策略错误，未审核分组）。

    每个条目必须引用一个存在的分组；分组里写清理由与判定人。
    `judged_by` 为 `unreviewed` 时只警告：基线里的债还没人签字，不能当成已批准。
    """
    groups = policy.get("baseline_groups", {})
    problems: list[str] = []
    unreviewed: list[str] = []
    index: dict[tuple[str, str, tuple[str, ...]], dict] = {}
    for entry in policy.get("known_duplicates", []):
        group = entry.get("group", "")
        if group not in groups:
            problems.append(
                f"基线条目 {entry.get('id', '?')} 引用了不存在的分组 {group!r}"
            )
            continue
        if not groups[group].get("reason") or not groups[group].get("judged_by"):
            problems.append(f"分组 {group} 必须同时写明 reason 与 judged_by")
            continue
        if groups[group]["judged_by"] == "unreviewed" and group not in unreviewed:
            unreviewed.append(group)
        key = (
            entry.get("kind", ""),
            entry.get("fingerprint", ""),
            tuple(sorted(entry.get("files", []))),
        )
        index[key] = entry
    return index, problems, unreviewed


def entry_id(kind: str, fingerprint: str, files: list[str]) -> str:
    """基线条目的 id：内容指纹 + 文件集合摘要，保证同一处重复只有一个 id。"""
    scope = digest("|".join(sorted(files)))
    return f"{kind}-{fingerprint[:12]}-{scope[:6]}"


def describe(finding: dict) -> str:
    kind = finding["kind"]
    files = ", ".join(finding["files"])
    if kind == "exact_file":
        return f"整文件内容相同：{files}"
    if kind == "constant":
        detail = finding["detail"]
        state = "取值不一致" if detail["diverging"] else "取值相同"
        return f"常量 {detail['name']} 在 {len(finding['files'])} 处定义（{state}）：{files}"
    detail = finding["detail"]
    left, right = detail["left"], detail["right"]
    return (
        f"{detail['lines']} 行重复块：{left['file']}:{left['start']}-{left['end']} "
        f"↔ {right['file']}:{right['start']}-{right['end']}"
    )


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="重复实现机器门")
    parser.add_argument("--root", default=".")
    parser.add_argument("--policy", default=None)
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--json", action="store_true")
    parser.add_argument(
        "--emit-baseline",
        action="store_true",
        help="把当前全部发现打印成 known_duplicates 候选，供人工判定后写入策略",
    )
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    try:
        policy_path, policy = load_policy(root, args.policy)
    except (OSError, ValueError, json.JSONDecodeError) as error:
        message = f"读不到策略：{error}（读不到不等于没问题）"
        if args.json:
            print(json.dumps({"ok": False, "problems": [message], "warnings": []}, ensure_ascii=True))
        else:
            say(message)
        return 1

    scan = policy.get("scan", {})
    files = iter_files(root, policy)
    problems: list[str] = []
    warnings: list[str] = []
    findings: list[dict] = []

    exact, exact_problems = find_exact_files(files, root)
    blocks, block_problems = find_blocks(files, root, scan)
    constants, constant_problems = find_constants(files, root, policy)
    findings.extend(exact)
    findings.extend(blocks)
    findings.extend(constants)
    problems.extend(exact_problems)
    problems.extend(block_problems)
    problems.extend(constant_problems)

    known, baseline_problems, unreviewed = baseline_index(policy)
    problems.extend(baseline_problems)
    for group in unreviewed:
        warnings.append(
            f"分组 {group} 的基纹还没人审核（judged_by=unreviewed）：先修或签字，别把它当成已批准"
        )

    # 同一对文件里同一段内容出现多次时，位置不同但种类、指纹、文件集合都相同：
    # 合成一条，否则基线会登记出重复条目，门也会把同一处重复报两遍。
    unique: dict[tuple[str, str, tuple[str, ...]], dict] = {}
    for finding in findings:
        key = (finding["kind"], finding["fingerprint"], tuple(sorted(finding["files"])))
        unique.setdefault(key, finding)
    findings = list(unique.values())

    matched: set[tuple[str, str, tuple[str, ...]]] = set()
    new_findings: list[dict] = []
    for finding in findings:
        key = (finding["kind"], finding["fingerprint"], tuple(sorted(finding["files"])))
        if key in known:
            matched.add(key)
            continue
        new_findings.append(finding)
        problems.append(f"新增重复（{finding['kind']}）：{describe(finding)}")

    for key, entry in sorted(known.items()):
        if key not in matched:
            warnings.append(
                f"基线条目已扫不到（{entry.get('id', '?')}）：{', '.join(entry.get('files', []))}"
            )

    report = {
        "ok": not problems,
        "policy": str(policy_path),
        "checked": len(files),
        "findings": findings,
        "new_findings": new_findings,
        "known_matched": len(matched),
        "problems": problems,
        "warnings": warnings,
    }

    if args.emit_baseline:
        candidates = [
            {
                # 指纹只覆盖内容；同一段内容落在不同文件对上时前缀会撞，所以再拼上文件集合的摘要。
                "id": entry_id(finding["kind"], finding["fingerprint"], finding["files"]),
                "group": "TODO：归到 baseline_groups 里的哪个分组",
                "kind": finding["kind"],
                "fingerprint": finding["fingerprint"],
                "files": finding["files"],
                "detail": finding["detail"],
            }
            for finding in findings
        ]
        print(json.dumps(candidates, ensure_ascii=True, indent=2))
        return 0

    if args.json:
        print(json.dumps(report, ensure_ascii=True))
    else:
        say(f"重复实现门：{'绿' if report['ok'] else '红'}")
        say(f"  扫描文件：{report['checked']}")
        say(f"  发现重复：{len(findings)}（已知 {report['known_matched']}，新增 {len(new_findings)}）")
        for item in warnings:
            say(f"  警告：{item}")
        for item in problems:
            say(f"  问题：{item}")
    if not args.check:
        return 0
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
