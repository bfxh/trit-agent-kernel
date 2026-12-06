#!/usr/bin/env python3
"""git 工作流机器门。

契约在 docs/agent-git-policy.json，人类面说明在 docs/GIT-POLICY.md。

本扫描器只判三件机器能判的事：分支命名、提交信息、被跟踪的构建产物。

**刻意不判**的三类（判了就是策略分叉）：

- author / committer 身份、AI 厂商标识、远程地址 —— 全局护栏 ~/bin/copyright-guard 负责；
- 推送时机、未推送工作、force-push —— 全局 ~/AGENTS.md 第六条与 check.sh unpushed 负责；
- 密钥 —— scripts/secret_scan.py 负责。

提交信息要什么语言，从 docs/agent-language-policy.json 的 default_locale 读，
不在这里再写一份「必须中文」。

被引用的策略文件先在仓库里找，找不到再回到策略文件自己所在的目录——全局安装时
策略文件不在被检查的仓库里，只认仓库会让每个没装策略的仓库都被判成「缺文件」。

用法：
    python scripts/git_policy_scan.py --check
    python scripts/git_policy_scan.py --check --json
    python scripts/git_policy_scan.py --check --range origin/main..HEAD
    python scripts/git_policy_scan.py --check --message-file .git/COMMIT_EDITMSG
    python scripts/git_policy_scan.py --check --policy ~/bin/agent-policy/policy/agent-git-policy.json
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path

POLICY_REL = "docs/agent-git-policy.json"
POLICY_SCHEMA = "trit.agent-git-policy/v1"
LANGUAGE_POLICY_REL = "docs/agent-language-policy.json"
DISK_POLICY_REL = "docs/agent-disk-policy.json"
FIELD = "\x1f"
RECORD = "\x1e"
CJK = re.compile(r"[\u4e00-\u9fff]")


def say(text: str) -> None:
    """中文 Windows 控制台是 cp936，直接 print 会抛 UnicodeEncodeError。"""
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def git(root: Path, *args: str) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, check=False
    )


def read_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def resolve_referenced(root: Path, policy_dir: Path, relative: str) -> Path | None:
    """被引用的策略文件先在仓库里找，找不到再回到策略文件自己所在的目录。

    全局安装时策略文件不在被检查的仓库里；只认仓库的话，每个没装策略的仓库都会被判成
    「缺文件」，门就退化成噪音。引用路径是相对仓库根写的，而策略文件自己通常躺在
    `docs/` 或 `policy/` 里，所以策略目录和它的上一级都要试。两条路径都没有才算真缺。
    """
    for base in (root, policy_dir, policy_dir.parent):
        candidate = base / relative
        if candidate.is_file():
            return candidate
    return None


# --------------------------------------------------------------------------- 分支


def current_branch(root: Path) -> str | None:
    process = git(root, "symbolic-ref", "--quiet", "--short", "HEAD")
    if process.returncode != 0:
        return None  # detached HEAD：允许
    return process.stdout.decode("utf-8", "replace").strip() or None


def judge_branch(policy: dict, branch: str | None) -> list[str]:
    if branch is None:
        return []
    rules = policy.get("branch", {})
    if branch in rules.get("protected", []):
        return []
    pattern = rules.get("pattern", "")
    if not pattern:
        return ["策略缺 branch.pattern：查不到不等于没问题"]
    if re.match(pattern, branch):
        return []
    return [f"分支名 {branch} 不符合 {pattern}（受保护分支：{rules.get('protected')}）"]


# --------------------------------------------------------------------------- 提交信息


def locale_requires_cjk(
    root: Path, policy_dir: Path, policy: dict
) -> tuple[bool, list[str]]:
    """提交信息要什么语言由语言策略决定；查不到就只警告，不判红。"""
    source = policy.get("commit_message", {}).get("locale_source", "")
    if not source:
        return False, []
    relative = source.split("#", 1)[0]
    path = resolve_referenced(root, policy_dir, relative)
    if path is None:
        return False, [f"找不到 {relative}（仓库与策略目录都没有）：本次不判提交信息语言"]
    try:
        locale = str(read_json(path).get("default_locale") or "")
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        return False, [f"读不了 {relative}（{error}）：本次不判提交信息语言"]
    if not locale:
        return False, [f"{relative} 没有 default_locale：本次不判提交信息语言"]
    return locale.lower().startswith("zh"), []


def judge_message(policy: dict, label: str, message: str, want_cjk: bool) -> list[str]:
    rules = policy.get("commit_message", {})
    problems: list[str] = []
    lines = message.split("\n")
    subject = lines[0] if lines else ""
    if rules.get("subject_must_not_be_empty") and not subject.strip():
        problems.append(f"{label} 提交信息首行是空的")
        return problems
    limit = int(rules.get("subject_max_chars", 0) or 0)
    if limit and len(subject) > limit:
        problems.append(f"{label} 首行 {len(subject)} 字符，超过上限 {limit}")
    for tail in rules.get("subject_must_not_end_with", []):
        if subject.rstrip().endswith(tail):
            problems.append(f"{label} 首行以「{tail}」结尾")
            break
    if rules.get("body_separated_by_blank_line") and len(lines) > 1:
        if lines[1].strip():
            problems.append(f"{label} 首行与正文之间没有空行")
    if rules.get("locale_required") and want_cjk and not CJK.search(message):
        problems.append(f"{label} 提交信息没有任何中文，违反语言策略")
    return problems


def commit_messages(root: Path, rev_range: str) -> list[tuple[str, str]]:
    process = git(root, "log", f"--format=%H{FIELD}%B{RECORD}", rev_range)
    if process.returncode != 0:
        detail = process.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(f"git log {rev_range} 失败：{detail}")
    out: list[tuple[str, str]] = []
    for chunk in process.stdout.decode("utf-8", "replace").split(RECORD):
        chunk = chunk.strip("\n")
        if not chunk:
            continue
        sha, _, body = chunk.partition(FIELD)
        out.append((sha[:12], body))
    return out


# --------------------------------------------------------------------------- 产物


def tracked_artifacts(root: Path, dirs: list[str]) -> list[str]:
    process = git(root, "ls-files", "-z")
    if process.returncode != 0:
        detail = process.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(f"git ls-files 失败：{detail}")
    wanted = set(dirs)
    hits: list[str] = []
    for raw in process.stdout.split(b"\x00"):
        if not raw:
            continue
        path = raw.decode("utf-8", "replace")
        if wanted.intersection(Path(path).parts):
            hits.append(path)
    return hits


def artifact_dirs(root: Path, policy_dir: Path, policy: dict) -> tuple[list[str], list[str]]:
    source = policy.get("tracked_artifacts", {}).get("dir_list_source", "")
    if not source:
        return [], ["策略缺 tracked_artifacts.dir_list_source：查不到不等于没问题"]
    relative = source.split("#", 1)[0]
    path = resolve_referenced(root, policy_dir, relative)
    if path is None:
        return [], [f"找不到 {relative}（仓库与策略目录都没有）：本次不判被跟踪的构建产物"]
    try:
        dirs = read_json(path).get("worktree_artifact_dirs", [])
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        return [], [f"读不了 {relative}（{error}）：本次不判被跟踪的构建产物"]
    if not isinstance(dirs, list) or not dirs:
        return [], [f"{relative} 里没有 worktree_artifact_dirs：查不到不等于没问题"]
    return [str(item) for item in dirs], []


# --------------------------------------------------------------------------- 主流程


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="git 工作流机器门")
    parser.add_argument("--root", default=".", help="仓库根")
    parser.add_argument("--check", action="store_true", help="判红/判绿")
    parser.add_argument("--json", action="store_true", help="只输出 ASCII JSON 报告")
    parser.add_argument("--policy", default="", help="策略文件路径，默认取仓库内的")
    parser.add_argument("--range", default="", help="要检查的提交范围，默认 @{u}..HEAD")
    parser.add_argument("--message-file", default="", help="只判这一份待提交信息")
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    policy_path = (
        Path(args.policy).resolve() if args.policy else root / POLICY_REL
    )
    problems: list[str] = []
    warnings: list[str] = []
    checked = {"branch": None, "commits": 0, "artifact_paths": 0}

    try:
        policy = read_json(policy_path)
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        report = {"ok": False, "problems": [f"读不了策略 {policy_path}：{error}"]}
        if args.json:
            print(json.dumps(report, ensure_ascii=True))
        else:
            say(f"git 规范门：红 —— {report['problems'][0]}")
        return 1
    if policy.get("schema") != POLICY_SCHEMA:
        problems.append(f"策略 schema 是 {policy.get('schema')}，期望 {POLICY_SCHEMA}")

    if not git(root, "rev-parse", "--git-dir").returncode == 0:
        problems.append(f"{root} 不是 git 仓库：查不到不等于没问题")

    if not problems:
        branch = current_branch(root)
        checked["branch"] = branch
        problems.extend(judge_branch(policy, branch))

        want_cjk, locale_warnings = locale_requires_cjk(root, policy_path.parent, policy)
        warnings.extend(locale_warnings)

        if args.message_file:
            path = Path(args.message_file)
            try:
                message = path.read_text(encoding="utf-8")
            except (OSError, UnicodeDecodeError) as error:
                problems.append(f"读不了 {path}：{error}")
                message = ""
            else:
                problems.extend(judge_message(policy, path.name, message, want_cjk))
                checked["commits"] = 1
        else:
            rev_range = args.range or "@{u}..HEAD"
            probe = git(root, "rev-parse", "--verify", "--quiet", rev_range.split("..")[0])
            if probe.returncode != 0:
                warnings.append(
                    f"范围 {rev_range} 解析不了（多半没有上游）：本次不判已有提交，"
                    "要判就传 --range"
                )
            else:
                try:
                    messages = commit_messages(root, rev_range)
                except RuntimeError as error:
                    problems.append(str(error))
                    messages = []
                checked["commits"] = len(messages)
                for sha, body in messages:
                    problems.extend(judge_message(policy, sha, body, want_cjk))

        dirs, dir_problems = artifact_dirs(root, policy_path.parent, policy)
        problems.extend(dir_problems)
        if dirs:
            try:
                hits = tracked_artifacts(root, dirs)
            except RuntimeError as error:
                problems.append(str(error))
                hits = []
            checked["artifact_paths"] = len(hits)
            for path in hits[:20]:
                problems.append(f"构建产物被 git 跟踪：{path}")
            if len(hits) > 20:
                problems.append(f"……另有 {len(hits) - 20} 个被跟踪的构建产物")

    report = {
        "ok": not problems,
        "policy": str(policy_path),
        "checked": checked,
        "problems": problems,
        "warnings": warnings,
    }
    if args.json:
        print(json.dumps(report, ensure_ascii=True))
    else:
        say(f"git 规范门：{'绿' if report['ok'] else '红'}")
        say(
            f"  分支 {checked['branch']}，判了 {checked['commits']} 条提交信息，"
            f"{checked['artifact_paths']} 个被跟踪的产物路径"
        )
        for item in warnings:
            say(f"  警告：{item}")
        for item in problems:
            say(f"  问题：{item}")
    if not args.check:
        return 0
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
