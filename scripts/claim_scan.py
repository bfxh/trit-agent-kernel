#!/usr/bin/env python3
"""存在性声明机器门：杜绝「模型说我没写这个」。

智能体最容易犯的认知错误是「断言不存在」——它只看了当前仓库、当前文件、当前上下文，
就宣称某个能力没有，而实现其实在主库或另一个 crate 里。本门把这类声明变成可判事实：

- 声明「不存在」必须先登记到声明台账（docs/agent-claims.json）；
- 登记时本门会**跨全部注册仓库**真检索一遍：检索到就不许登记（退出码 1 并列出位置）；
- `--check` 不信任台账里的结论，对每条声明重新检索一遍，检索到即判红。

检索不到不等于不存在：任何一个注册仓库不可检索（路径不存在、不是 git 仓库、git 跑不起来）
一律判红，因为「查不到」和「没有」不是一回事。

同一口径还覆盖文档里的相对链接：`[文字](路径)` 指向的文件不存在，或者指到仓库外面去，
都是「文档说这里有东西」而实际没有，`--check` 一并判红。URL、纯锚点、围栏代码块与行内代码
里的写法不算声明，不参与判定。

用法：
    python scripts/claim_scan.py --verify "compaction_gate" --kind symbol
    python scripts/claim_scan.py --assert-absent "compaction_gate" --kind symbol \
        --claim "本仓没有上下文自动压缩" --by <agent>
    python scripts/claim_scan.py --check
    python scripts/claim_scan.py --check --json
    python scripts/claim_scan.py --self-test
"""

from __future__ import annotations

import argparse
import contextlib
import datetime
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import urllib.parse
from pathlib import Path

CLAIM_POLICY_REL = "docs/agent-claim-policy.json"
CLAIM_POLICY_SCHEMA = "trit.agent-claim-policy/v1"
INVENTORY_SCHEMA = "trit.agent-inventory/v1"
LEDGER_SCHEMA = "trit.agent-claims/v1"
RECEIPT_SCHEMA = "trit.claim-receipt/1"

KINDS = ("symbol", "path", "text")


def say(text: str) -> None:
    """中文 Windows 控制台是 cp936，直接 print 会抛 UnicodeEncodeError。"""
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def load_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def resolve_root(raw: str) -> Path:
    return Path(os.path.expanduser(raw)).resolve()


def git(root: Path, args: list[str]) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, check=False
    )


def repo_head(root: Path) -> str | None:
    result = git(root, ["rev-parse", "HEAD"])
    if result.returncode != 0:
        return None
    return result.stdout.decode("utf-8", "replace").strip() or None


def whole_word(subject: str) -> "re.Pattern[str]":
    """整词判定只能在 Python 侧做。

    `git grep -E` 吃的是各平台自带的正则方言：GNU 的 `\\b` 在 BSD（macOS）上不是词边界，
    会被当成一个字面量去匹配 → 检索返回「没有命中」而不是报错 → 门以为「确实不存在」
    → 假声明被放行登记。「查不到」和「没有」不是一回事，判定不许外包给正则方言。
    """
    return re.compile(r"(?<![0-9A-Za-z_])" + re.escape(subject) + r"(?![0-9A-Za-z_])")


def search_repo(
    root: Path, subject: str, kind: str, search: dict, exclude_paths: list[str]
) -> dict:
    """在一个仓库里检索；任何一步失败都返回 searched=False（fail-closed）。"""
    entry: dict = {"root": str(root), "searched": False, "matches": [], "error": None}
    if not root.is_dir():
        entry["error"] = "路径不存在"
        return entry
    if repo_head(root) is None:
        entry["error"] = "不是 git 仓库或读不到 HEAD"
        return entry

    if kind == "path":
        candidate = root / subject
        if candidate.exists():
            entry["matches"].append({"file": subject, "line": 0})
        entry["searched"] = True
        entry["head"] = repo_head(root)
        return entry

    # 检索只用 `-F`（纯字面量），任何正则方言都无从参与；词边界在 Python 侧判。
    args = ["grep", "-n", "-I", "--untracked", "-F", "-e", subject]
    pathspecs = [f":(exclude){name}" for name in search.get("skip_dirs", [])]
    pathspecs.extend(f":(exclude){name}" for name in exclude_paths)
    if pathspecs:
        args.append("--")
        args.extend(pathspecs)
    result = git(root, args)
    if result.returncode not in (0, 1):
        entry["error"] = result.stderr.decode("utf-8", "replace").strip() or "git grep 失败"
        return entry
    limit = int(search.get("max_matches_per_repo", 20))
    word = whole_word(subject) if kind == "symbol" else None
    for line in result.stdout.decode("utf-8", "replace").splitlines():
        parts = line.split(":", 2)
        if len(parts) < 3:
            continue
        if word is not None and not word.search(parts[2]):
            continue
        entry["matches"].append({"file": parts[0], "line": int(parts[1]) if parts[1].isdigit() else 0})
        if len(entry["matches"]) >= limit:
            break
    entry["searched"] = True
    entry["head"] = repo_head(root)
    return entry


def verdict_of(repos: list[dict]) -> str:
    if any(not repo["searched"] for repo in repos):
        return "unverified"
    if any(repo["matches"] for repo in repos):
        return "exists"
    return "absent"


def receipt(subject: str, kind: str, repos: list[dict], search: dict) -> dict:
    payload = json.dumps(
        {
            "subject": subject,
            "kind": kind,
            "repos": [
                {"id": repo["id"], "head": repo.get("head"), "searched": repo["searched"]}
                for repo in repos
            ],
        },
        ensure_ascii=True,
        sort_keys=True,
    )
    return {
        "schema": RECEIPT_SCHEMA,
        "receipt_id": hashlib.sha256(payload.encode("utf-8")).hexdigest(),
        "subject": subject,
        "kind": kind,
        "searched_at": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "verdict": verdict_of(repos),
        "repos": repos,
        "max_matches_per_repo": int(search.get("max_matches_per_repo", 20)),
    }


def load_all(root: Path, policy_override: str | None, inventory_override: str | None):
    policy_path = Path(policy_override) if policy_override else root / CLAIM_POLICY_REL
    policy = load_json(policy_path)
    if policy.get("schema") != CLAIM_POLICY_SCHEMA:
        raise ValueError(f"{policy_path} 的 schema 不是 {CLAIM_POLICY_SCHEMA}")
    inventory_path = (
        Path(inventory_override)
        if inventory_override
        else (policy_path.parent / policy["inventory"]).resolve()
    )
    inventory = load_json(inventory_path)
    if inventory.get("schema") != INVENTORY_SCHEMA:
        raise ValueError(f"{inventory_path} 的 schema 不是 {INVENTORY_SCHEMA}")
    ledger_path = (policy_path.parent / policy["ledger"]).resolve()
    return policy_path, policy, inventory_path, inventory, ledger_path


def search_all(
    inventory: dict,
    subject: str,
    kind: str,
    search: dict,
    exclude_paths: list[str] | None = None,
) -> list[dict]:
    excludes = list(exclude_paths or [])
    repos = []
    for repo in inventory.get("repos", []):
        root = resolve_root(repo["root"])
        # 台账与策略自己就写着主体名，不排险会把自己当成命中。
        entry = search_repo(root, subject, kind, search, excludes + ["*agent-claims.json"])
        entry["id"] = repo["id"]
        entry["role"] = repo.get("role", "")
        repos.append(entry)
    return repos


def describe_matches(repos: list[dict]) -> str:
    parts = []
    for repo in repos:
        for match in repo["matches"][:5]:
            parts.append(f"{repo['id']}:{match['file']}:{match['line']}")
    return "; ".join(parts)


def emit(args: argparse.Namespace, problems: list[str], **extra) -> int:
    """失败路径也要机器可读：`--json` 吐 ASCII JSON，否则按人话打印。"""
    if getattr(args, "json", False):
        print(
            json.dumps(
                {"ok": not problems, "problems": problems, "warnings": [], **extra},
                ensure_ascii=True,
            )
        )
    else:
        for item in problems:
            say(item)
    return 1 if problems else 0


def cmd_verify(args: argparse.Namespace) -> int:
    root = Path(args.root).resolve()
    try:
        _, policy, _, inventory, _ = load_all(root, args.policy, args.inventory)
    except (OSError, ValueError, json.JSONDecodeError) as error:
        return emit(args, [f"读不到策略或清单：{error}（读不到不等于没问题）"])
    if args.kind not in KINDS:
        return emit(args, [f"--kind 必须是 {KINDS} 之一"])
    repos = search_all(inventory, args.subject, args.kind, policy.get("search", {}))
    result = receipt(args.subject, args.kind, repos, policy.get("search", {}))
    print(json.dumps(result, ensure_ascii=True, indent=2 if not args.json else None))
    return 0 if result["verdict"] != "unverified" else 1


def cmd_assert_absent(args: argparse.Namespace) -> int:
    root = Path(args.root).resolve()
    try:
        _, policy, _, inventory, ledger_path = load_all(root, args.policy, args.inventory)
    except (OSError, ValueError, json.JSONDecodeError) as error:
        return emit(args, [f"读不到策略或清单：{error}（读不到不等于没问题）"])
    if args.kind not in KINDS:
        return emit(args, [f"--kind 必须是 {KINDS} 之一"])
    search = policy.get("search", {})
    repos = search_all(inventory, args.subject, args.kind, search)
    result = receipt(args.subject, args.kind, repos, search)
    if result["verdict"] == "exists":
        return emit(
            args,
            [f"拒绝登记：{args.subject} 检索到 {describe_matches(repos)}"],
            receipt=result,
        )
    if result["verdict"] == "unverified":
        unreachable = [repo["id"] for repo in repos if not repo["searched"]]
        return emit(
            args,
            [f"拒绝登记：仓库 {unreachable} 不可检索，查不到不等于不存在"],
            receipt=result,
        )

    ledger = {"schema": LEDGER_SCHEMA, "claims": []}
    if ledger_path.exists():
        ledger = load_json(ledger_path)
        if ledger.get("schema") != LEDGER_SCHEMA:
            return emit(args, [f"{ledger_path} 的 schema 不是 {LEDGER_SCHEMA}"])
    entry = {
        "id": result["receipt_id"][:16],
        "claim": args.claim,
        "subject": args.subject,
        "kind": args.kind,
        "asserted_by": args.by,
        "asserted_at": result["searched_at"],
        "receipt": result,
    }
    ledger["claims"] = [
        claim for claim in ledger.get("claims", []) if claim.get("id") != entry["id"]
    ]
    ledger["claims"].append(entry)
    ledger_path.write_text(
        json.dumps(ledger, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    if args.json:
        print(json.dumps({"ok": True, "problems": [], "warnings": [], "claim": entry}, ensure_ascii=True))
    else:
        say(f"已登记：{args.claim}（检索 {len(repos)} 个仓库，全部无命中）")
    return 0


def iter_text_claims(root: Path, policy: dict) -> list[dict]:
    """扫文档里的「缺席声明」：含缺席词且带反引号标识符的行。"""
    import fnmatch

    search = policy.get("text_claims", {})
    markers = search.get("absence_markers", [])
    sources = search.get("sources", [])
    if not markers or not sources:
        return []
    identifier = re.compile(r"`([A-Za-z_][A-Za-z0-9_./-]{2,})`")
    claims: list[dict] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(
            name for name in dirnames if name not in {".git", "target", "node_modules", "__pycache__"}
        )
        for name in sorted(filenames):
            path = Path(dirpath) / name
            relative = path.relative_to(root).as_posix()
            if not any(fnmatch.fnmatch(relative, pattern) for pattern in sources):
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except (OSError, UnicodeDecodeError) as error:
                claims.append({"file": relative, "line": 0, "subject": None, "error": str(error)})
                continue
            for number, line in enumerate(text.splitlines(), start=1):
                if not any(marker in line for marker in markers):
                    continue
                for subject in identifier.findall(line):
                    claims.append(
                        {
                            "file": relative,
                            "line": number,
                            "subject": subject,
                            "text": line.strip()[:200],
                        }
                    )
    return claims


LINK_SKIP_DIRS = {".git", "target", "node_modules", "__pycache__"}
LINK_PATTERN = re.compile(r"!?\[[^\]\n]*\]\(\s*(<[^>\n]*>|[^)\s]+)(?:\s+[^)]*)?\)")
LINK_INLINE_CODE = re.compile(r"`[^`\n]*`")
LINK_FENCE = re.compile(r"^\s{0,3}(```|~~~)")
LINK_SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")


def link_target(target: str) -> str | None:
    """把链接目标归一成「必须存在的路径」；不是路径（URL / 纯锚点 / 空）返回 None。"""
    raw = target.strip()
    if raw.startswith("<") and raw.endswith(">"):
        raw = raw[1:-1].strip()
    if not raw or raw.startswith("#") or raw.startswith("//") or LINK_SCHEME.match(raw):
        return None
    raw = raw.split("#", 1)[0].split("?", 1)[0]
    if not raw:
        return None
    return urllib.parse.unquote(raw)


def iter_relative_links(root: Path) -> list[dict]:
    """扫全部 Markdown 里的相对链接，记下目标、解析后的路径、是否存在、是否落在仓库内。"""
    links: list[dict] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(name for name in dirnames if name not in LINK_SKIP_DIRS)
        for name in sorted(filenames):
            if not name.endswith(".md"):
                continue
            path = Path(dirpath) / name
            relative = path.relative_to(root).as_posix()
            try:
                text = path.read_text(encoding="utf-8")
            except (OSError, UnicodeDecodeError) as error:
                links.append({"file": relative, "line": 0, "target": None, "error": str(error)})
                continue
            fenced = False
            for number, line in enumerate(text.splitlines(), start=1):
                if LINK_FENCE.match(line):
                    fenced = not fenced
                    continue
                if fenced:
                    continue
                for match in LINK_PATTERN.finditer(LINK_INLINE_CODE.sub(" ", line)):
                    target = link_target(match.group(1))
                    if target is None:
                        continue
                    base = root if target.startswith("/") else path.parent
                    resolved = Path(os.path.normpath(base / target.lstrip("/")))
                    links.append(
                        {
                            "file": relative,
                            "line": number,
                            "target": target,
                            "resolved": str(resolved),
                            "inside": resolved == root or root in resolved.parents,
                            "exists": resolved.exists(),
                        }
                    )
    return links


def link_problems(root: Path) -> tuple[list[str], dict]:
    links = iter_relative_links(root)
    problems: list[str] = []
    dangling = 0
    outside = 0
    for item in links:
        if item.get("error"):
            problems.append(f"读不到 {item['file']}：{item['error']}（读不到不等于没问题）")
            continue
        if not item["inside"]:
            outside += 1
            problems.append(f"相对链接指向仓库外：{item['file']}:{item['line']} → {item['target']}")
        elif not item["exists"]:
            dangling += 1
            problems.append(f"悬空相对链接：{item['file']}:{item['line']} → {item['target']}")
    return problems, {"links": len(links), "dangling": dangling, "outside": outside}


def cmd_check(args: argparse.Namespace) -> int:
    root = Path(args.root).resolve()
    problems: list[str] = []
    warnings: list[str] = []
    try:
        policy_path, policy, inventory_path, inventory, ledger_path = load_all(
            root, args.policy, args.inventory
        )
    except (OSError, ValueError, json.JSONDecodeError) as error:
        return emit(args, [f"读不到策略或清单：{error}（读不到不等于没问题）"])

    search = policy.get("search", {})
    repos = inventory.get("repos", [])
    if not repos:
        problems.append("清单里一个仓库都没有：没有可检索范围，就不能判「不存在」")
    for repo in repos:
        resolved = resolve_root(repo["root"])
        if not resolved.is_dir():
            problems.append(f"注册仓库 {repo['id']} 的路径不存在：{repo['root']}")
            continue
        if repo_head(resolved) is None:
            problems.append(f"注册仓库 {repo['id']} 不是 git 仓库或读不到 HEAD：{resolved}")

    claims: list[dict] = []
    if not ledger_path.exists():
        warnings.append(f"没有声明台账 {ledger_path}：本轮没有任何「不存在」声明需要背书")
    else:
        ledger = load_json(ledger_path)
        if ledger.get("schema") != LEDGER_SCHEMA:
            problems.append(f"{ledger_path} 的 schema 不是 {LEDGER_SCHEMA}")
        claims = ledger.get("claims", [])

    # 文档扫描只做提醒：「缺席」的语义不是机器可判的（一行词可能只是在说明某个变体不参与），
    # 所以它只能警告。真正判红的是台账里登记的声明：那是智能体明确断言「不存在」。
    ledger_subjects = {claim.get("subject") for claim in claims}
    text_claims = iter_text_claims(root, policy) if args.scan_text else []
    limit = int(policy.get("text_claims", {}).get("max_subjects", 200))
    distinct = sorted({item["subject"] for item in text_claims if item.get("subject")})
    if len(distinct) > limit:
        warnings.append(
            f"文档缺席声明涉及 {len(distinct)} 个主体，超过上限 {limit}：本轮只核对前 {limit} 个"
        )
    locations: dict[str, list[str]] = {}
    for item in text_claims:
        if item.get("error"):
            problems.append(
                f"读不到 {item['file']}：{item['error']}（读不到不等于没问题）"
            )
            continue
        subject = item["subject"]
        if subject is None or subject not in distinct[:limit]:
            continue
        locations.setdefault(subject, []).append(f"{item['file']}:{item['line']}")
    for subject in distinct[:limit]:
        where = locations.get(subject, [])
        if subject in ledger_subjects:
            continue
        warnings.append(
            f"未登记的缺席声明：{subject}（{', '.join(where[:3])}）——先 --verify 核实，确实没有再 --assert-absent 登记"
        )

    rechecked = 0
    for claim in claims:
        subject = claim.get("subject", "")
        kind = claim.get("kind", "")
        if not subject or kind not in KINDS:
            problems.append(f"台账条目 {claim.get('id', '?')} 缺 subject 或 kind 非法")
            continue
        if not claim.get("asserted_by") or not claim.get("claim"):
            problems.append(f"台账条目 {claim.get('id', '?')} 缺 claim 或 asserted_by")
            continue
        found = search_all(inventory, subject, kind, search)
        rechecked += 1
        if any(not repo["searched"] for repo in found):
            unreachable = [repo["id"] for repo in found if not repo["searched"]]
            problems.append(
                f"台账条目 {claim.get('id', '?')}（{subject}）无法复核：仓库 {unreachable} 不可检索"
            )
            continue
        if any(repo["matches"] for repo in found):
            problems.append(
                f"认知错误：声明「{claim.get('claim')}」，但 {subject} 检索到 {describe_matches(found)}"
            )

    link_issues, link_stats = link_problems(root)
    problems.extend(link_issues)

    report = {
        "ok": not problems,
        "policy": str(policy_path),
        "inventory": str(inventory_path),
        "ledger": str(ledger_path),
        "repos": [repo.get("id") for repo in repos],
        "claims": len(claims),
        "rechecked": rechecked,
        "text_claims": len(text_claims),
        "text_subjects": len(distinct),
        "links": link_stats["links"],
        "links_dangling": link_stats["dangling"],
        "links_outside": link_stats["outside"],
        "problems": problems,
        "warnings": warnings,
    }
    if args.json:
        print(json.dumps(report, ensure_ascii=True))
    else:
        say(f"存在性声明门：{'绿' if report['ok'] else '红'}")
        say(f"  注册仓库：{', '.join(report['repos']) or '无'}")
        say(f"  台账声明：{report['claims']}（已复核 {rechecked}）")
        say(f"  文档缺席声明：{report['text_claims']} 行 / {report['text_subjects']} 个主体")
        say(
            f"  文档相对链接：{link_stats['links']} 条"
            f"（悬空 {link_stats['dangling']}，指向仓库外 {link_stats['outside']}）"
        )
        for item in warnings:
            say(f"  警告：{item}")
        for item in problems:
            say(f"  问题：{item}")
    if not args.check:
        return 0
    return 0 if report["ok"] else 1


def run_self_test() -> int:
    """门的反证：夹具里造悬空链接与指向仓库外的链接，门必须判红并逐条点名；修好后必须转绿。"""
    import tempfile

    problems: list[str] = []
    with tempfile.TemporaryDirectory() as raw:
        root = Path(raw).resolve()
        docs = root / "docs"
        docs.mkdir()
        (docs / "target.md").write_text("# 目标\n", encoding="utf-8")
        (docs / "good.md").write_text(
            "# 夹具\n"
            "- 正例：[目标](target.md)\n"
            "- 仓库根相对：[目标](/docs/target.md)\n"
            "- 带锚点：[目标](target.md#小节)\n"
            "- 带查询：[目标](target.md?v=1)\n"
            "- 尖括号：[目标](<target.md>)\n"
            "- 外链：[站点](https://example.invalid/x)\n"
            "- 邮件：[邮](mailto:a@example.invalid)\n"
            "- 纯锚点：[顶部](#夹具)\n"
            "- 行内代码：`[假](nope-inline.md)`\n",
            encoding="utf-8",
        )
        bad = docs / "bad.md"
        bad.write_text(
            "# 坏例\n- 悬空：[缺](missing-file.md)\n- 仓库外：[外](../../outside.md)\n",
            encoding="utf-8",
        )
        (docs / "fenced.md").write_text(
            "# 围栏\n```\n[围栏里的假链接](fenced-missing.md)\n```\n", encoding="utf-8"
        )
        (docs / "agent-claim-policy.json").write_text(
            json.dumps(
                {
                    "schema": CLAIM_POLICY_SCHEMA,
                    "inventory": "agent-inventory.json",
                    "ledger": "agent-claims.json",
                    "search": {},
                },
                ensure_ascii=False,
            ),
            encoding="utf-8",
        )
        (docs / "agent-inventory.json").write_text(
            json.dumps(
                {
                    "schema": INVENTORY_SCHEMA,
                    "repos": [{"id": "夹具", "root": str(root), "role": "self-test"}],
                },
                ensure_ascii=False,
            ),
            encoding="utf-8",
        )
        (docs / "agent-claims.json").write_text(
            json.dumps({"schema": LEDGER_SCHEMA, "claims": []}, ensure_ascii=False),
            encoding="utf-8",
        )
        # 夹具自己钉死钩子与身份：不钉的话会跑进本机全局钩子，门的自测结果就不由门决定了。
        for command in (
            ["git", "init", "-q"],
            ["git", "config", "core.hooksPath", ".no-hooks"],
            ["git", "config", "user.name", "夹具"],
            ["git", "config", "user.email", "fixture@example.invalid"],
            ["git", "commit", "-q", "--allow-empty", "-m", "夹具"],
        ):
            result = subprocess.run(command, cwd=root, capture_output=True)
            if result.returncode != 0:
                say(
                    "claim_scan self-test: 夹具仓库建不起来："
                    + result.stderr.decode("utf-8", "replace").strip()
                )
                return 1

        def run_check() -> tuple[int, dict]:
            buffer = io.StringIO()
            with contextlib.redirect_stdout(buffer):
                code = main(["--root", str(root), "--check", "--json"])
            return code, json.loads(buffer.getvalue())

        code, report = run_check()
        if code != 1:
            problems.append(f"夹具里有悬空链接，门却返回 {code}（应当判红）")
        if report.get("links") != 7:
            problems.append(f"应当扫到 7 条相对链接，实际 {report.get('links')} 条（空转也是绿）")
        if report.get("links_dangling") != 1 or report.get("links_outside") != 1:
            problems.append(
                f"悬空 / 仓库外计数应为 1 / 1，实际 {report.get('links_dangling')} / {report.get('links_outside')}"
            )
        joined = "\n".join(report.get("problems", []))
        for expected in ("docs/bad.md:2", "missing-file.md", "docs/bad.md:3", "../../outside.md"):
            if expected not in joined:
                problems.append(f"判红没有点名 {expected}")
        for unexpected in ("nope-inline.md", "fenced-missing.md", "example.invalid", "target.md"):
            if unexpected in joined:
                problems.append(f"不该判红的链接被点名：{unexpected}")

        bad.write_text("# 坏例\n- 已修：[目标](target.md)\n", encoding="utf-8")
        code, report = run_check()
        if code != 0:
            problems.append(f"修好之后门仍返回 {code}：{report.get('problems')}")
        if report.get("links") != 6:
            problems.append(f"修好后应当扫到 6 条相对链接，实际 {report.get('links')} 条")

    if problems:
        for item in problems:
            say(f"claim_scan self-test: 判红（{item}）")
        return 1
    say("claim_scan self-test: ok（悬空 1 / 仓库外 1 判红并点名；URL、锚点、行内代码、围栏豁免；修好转绿）")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="存在性声明机器门")
    parser.add_argument("--root", default=".")
    parser.add_argument("--policy", default=None)
    parser.add_argument("--inventory", default=None)
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--self-test", action="store_true", help="跑门自身的反证用例")
    parser.add_argument(
        "--scan-text",
        action="store_true",
        help="额外扫文档里的缺席声明行（只提醒，不判红；噪声大，按需开）",
    )
    parser.add_argument("--verify", default=None, help="跨全部注册仓库检索一个主体并出回执")
    parser.add_argument("--assert-absent", default=None, help="登记一条「不存在」声明（先真检索）")
    parser.add_argument("--subject", default=None)
    parser.add_argument("--kind", default="symbol", choices=list(KINDS))
    parser.add_argument("--claim", default=None)
    parser.add_argument("--by", default=None)
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()
    if args.verify:
        args.subject = args.verify
        return cmd_verify(args)
    if args.assert_absent:
        args.subject = args.assert_absent
        if not args.claim or not args.by:
            say("--assert-absent 需要 --claim <声明原文> 与 --by <谁声明的>")
            return 2
        return cmd_assert_absent(args)
    return cmd_check(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
