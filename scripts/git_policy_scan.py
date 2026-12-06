#!/usr/bin/env python3
"""git 工作流机器门。

契约在 docs/agent-git-policy.json，人类面说明在 docs/GIT-POLICY.md。

本扫描器只判四件机器能判的事：分支命名、提交信息、被跟踪的构建产物、主干合入形态。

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
    python scripts/git_policy_scan.py --check --branch fix/audit-100 --range "$BASE..$HEAD"

CI 上要带 `--branch`：`pull_request` 事件检出的是 detached 的合并 ref，
`git symbolic-ref` 读不出分支名，不带就等于「分支命名」这一项没有判定对象。
"""

from __future__ import annotations

import argparse
import json
import re
import shlex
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


def range_args(rev_range: str) -> list[str]:
    """把提交范围拆成 git 参数。

    CI 传的可能是 `HEAD --not --remotes` 这种多段表达式；整段当一个参数交给 git 会解析不了，
    门就把「判不到」当成「没问题」放过去了。
    """
    return [item for item in shlex.split(rev_range) if item]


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


def merge_stub_rule(policy: dict) -> tuple[re.Pattern[str] | None, int, list[str]]:
    """读出「GitHub 自动生成的合桩提交」豁免规则。

    合桩提交的首行是两条完整 sha，语言与长度都不是人写的：`pull_request` 检出的就是
    `<n>/merge` 这个 ref。判它等于把平台行为算到提交者头上。豁免只免「提交信息」这一项，
    合入形态照判；按钮与本地默认生成的那条（首行写分支名）吻合不了该形态，照判。
    """
    rules = policy.get("commit_message", {}).get("machine_generated_merge_stub")
    if not isinstance(rules, dict):
        return (
            None,
            0,
            [
                "策略没写 commit_message.machine_generated_merge_stub："
                "GitHub 自动生成的合桩提交会被判成违规，要豁免就在策略里写明形态"
            ],
        )
    pattern = str(rules.get("subject_pattern") or "")
    if not pattern:
        return None, 0, ["machine_generated_merge_stub 没有 subject_pattern：本次不合桩豁免"]
    try:
        compiled = re.compile(pattern)
    except re.error as error:
        return None, 0, [f"machine_generated_merge_stub.subject_pattern 编译不了（{error}）：本次不合桩豁免"]
    min_parents = int(rules.get("min_parents", 2) or 0)
    return compiled, max(min_parents, 2), []


def commit_messages(root: Path, rev_range: str) -> list[tuple[str, int, str]]:
    process = git(
        root, "log", f"--format=%H{FIELD}%P{FIELD}%B{RECORD}", *range_args(rev_range)
    )
    if process.returncode != 0:
        detail = process.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(f"git log {rev_range} 失败：{detail}")
    out: list[tuple[str, int, str]] = []
    for chunk in process.stdout.decode("utf-8", "replace").split(RECORD):
        chunk = chunk.strip("\n")
        if not chunk:
            continue
        sha, _, rest = chunk.partition(FIELD)
        parents, _, body = rest.partition(FIELD)
        out.append((sha[:12], len([item for item in parents.split() if item]), body))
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


def judge_merge_shape(
    root: Path, policy: dict, branch: str | None
) -> tuple[list[str], int, list[str]]:
    """主干合入形态：策略声明 merge-commit 时，squash 合进来的 PR 判红。

    squash 在历史里留得下证据——GitHub 给压缩提交的首行加了 `(#N)` 尾巴，而它只有
    一个父提交。rebase 合入没有这个尾巴，机器分不清，只能人工判定（见 manual_rules）。
    生效点之前的历史按当时的口径算，不追溯。
    """
    section = policy.get("merge_method") or {}
    value = section.get("value")
    if value not in ("merge-commit", "squash", "rebase"):
        return [f"merge_method.value 是 {value!r}，期望 merge-commit / squash / rebase"], 0, []
    if value != "merge-commit":
        return [], 0, [f"策略声明的合并形态是 {value}，本门不判合入形态"]

    # 只在主干上判：功能分支与 cherry-pick 的首行也可能带 (#N)，那是抄来的标题而不是合入动作。
    trunk = set((policy.get("branch") or {}).get("protected") or [])
    if branch not in trunk:
        return [], 0, [f"当前不在主干（{branch or 'detached HEAD'}）：合入形态只在主干历史上判"]

    anchor = str(section.get("enforced_from_commit") or "")
    if not re.fullmatch(r"[0-9A-Fa-f]{7,40}", anchor):
        return ["策略缺 merge_method.enforced_from_commit：没有生效点，判不了「之后有没有人破坏」"], 0, []

    if git(root, "rev-parse", "--verify", "--quiet", "HEAD").returncode != 0:
        # 仓库还没有任何提交（首次 pre-commit 就是这个状态）：没有合入形态可判。
        # 这不是「把查不到当没问题」——空仓库是可判出来的确定状态。
        return [], 0, ["本仓还没有任何提交：没有合入形态可判"]

    warnings: list[str] = []
    if git(root, "cat-file", "-e", f"{anchor}^{{commit}}").returncode != 0:
        start = ""
        warnings.append(
            f"生效点 {anchor} 不在本仓（夹具、浅克隆或另一个项目）："
            "改判整条可见首父链，不当作「没问题」"
        )
    else:
        start = anchor

    marker = str(section.get("squash_subject_marker") or r"\(#\d+\)\s*$")
    fmt = f"--format=%H{FIELD}%P{FIELD}%s"
    rev = f"{start}..HEAD" if start else "HEAD"
    result = git(root, "log", "--first-parent", fmt, rev)
    if result.returncode != 0:
        detail = result.stderr.decode("utf-8", "replace").strip()
        return [f"读不了首父链 {rev}：{detail or 'git log 失败'}"], 0, warnings

    problems: list[str] = []
    judged = 0
    for record in result.stdout.decode("utf-8", "replace").splitlines():
        if not record.strip():
            continue
        parts = record.split(FIELD, 2)
        if len(parts) < 3:
            problems.append(f"首父链记录读不出形状：{record[:80]}")
            continue
        sha, parents, subject = parts
        judged += 1
        if len(parents.split()) >= 2 or not re.search(marker, subject):
            continue
        problems.append(
            f"{sha[:7]}「{subject[:60]}」是 squash 合入的 PR（只有 1 个父提交），"
            "策略要求 merge commit：压缩掉的那些提交信息是回滚与评审的依据"
        )
    return problems, judged, []


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="git 工作流机器门")
    parser.add_argument("--root", default=".", help="仓库根")
    parser.add_argument("--check", action="store_true", help="判红/判绿")
    parser.add_argument("--json", action="store_true", help="只输出 ASCII JSON 报告")
    parser.add_argument("--policy", default="", help="策略文件路径，默认取仓库内的")
    parser.add_argument("--range", default="", help="要检查的提交范围，默认 @{u}..HEAD")
    parser.add_argument(
        "--branch",
        default="",
        help="覆盖分支名：CI 的 pull_request 检出是 detached HEAD，读不出分支名",
    )
    parser.add_argument("--message-file", default="", help="只判这一份待提交信息")
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    policy_path = (
        Path(args.policy).resolve() if args.policy else root / POLICY_REL
    )
    problems: list[str] = []
    warnings: list[str] = []
    checked = {"branch": None, "commits": 0, "artifact_paths": 0, "merge_nodes": 0}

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
        branch = args.branch or current_branch(root)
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
            # 探范围要探「整段范围读不读得出来」，不是探起点：CI 传的可能是
            # `<sha> --not --remotes` 这种多段表达式，只 split("..")[0] 会把合法范围误判成解析不了。
            probe = git(root, "rev-list", "--max-count=1", *range_args(rev_range))
            if probe.returncode != 0:
                detail = probe.stderr.decode("utf-8", "replace").strip()
                if args.range:
                    # 调用方点名要判这段范围（CI 就是这么传的）：读不出来不能只警告着放行。
                    problems.append(
                        f"范围 {rev_range} 读不出来（{detail or 'git rev-list 失败'}）："
                        "本次一条提交信息都没判，这不算「没问题」"
                    )
                else:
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
                stub_pattern, stub_min_parents, stub_warnings = merge_stub_rule(policy)
                warnings.extend(stub_warnings)
                stubs = 0
                for sha, parents, body in messages:
                    subject = body.split("\n")[0].strip()
                    if (
                        stub_pattern is not None
                        and parents >= stub_min_parents
                        and stub_pattern.match(subject)
                    ):
                        stubs += 1
                        warnings.append(
                            f"{sha} 是 {parents} 父的合桩提交（首行「{subject}」）："
                            "按策略豁免提交信息判定，合入形态照判"
                        )
                        continue
                    problems.extend(judge_message(policy, sha, body, want_cjk))
                checked["merge_stubs_skipped"] = stubs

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

        shape_problems, shape_judged, shape_warnings = judge_merge_shape(
            root, policy, branch
        )
        problems.extend(shape_problems)
        warnings.extend(shape_warnings)
        checked["merge_nodes"] = shape_judged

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
            f"{checked['artifact_paths']} 个被跟踪的产物路径，"
            f"生效点后 {checked['merge_nodes']} 个主干合入节点"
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
