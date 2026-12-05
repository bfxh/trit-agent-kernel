#!/usr/bin/env python3
"""磁盘落点机器门。

智能体为项目产生的负载（构建产物、依赖缓存、工具链、临时目录、worktree）不得落在
系统卷或机械盘上。契约在 docs/agent-disk-policy.json，人类面说明在 docs/DISK-POLICY.md。

判定口径：

- 环境变量**已设置** → 判它的落点，红了就是红。
- 环境变量**未设置** → 判它的默认落点，红了只算警告：还没真的写下去，
  但下一次构建就会写到那里。
- 仓库里显式声明的重定向（`.cargo/config.toml` 的 `build.target-dir`）→ 判红。
- 主仓库与每个 worktree 里**已经存在**的产物目录 → 判红。

探测不出盘型一律判红。保护措施自身失效导致敞开，比漏检更危险。

用法：
    python scripts/disk_policy_scan.py --check
    python scripts/disk_policy_scan.py --check --json
    python scripts/disk_policy_scan.py --check --disk-map 盘图.json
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

POLICY_REL = "docs/agent-disk-policy.json"
POLICY_SCHEMA = "trit.agent-disk-policy/v1"

# 盘型 → 是否机械盘。None 表示认不出来，按红处理。
ROTATIONAL = {
    "HDD": True,
    "SSD": False,
    "SCM": False,
    "UNSPECIFIED": None,
    "VIRTUAL": None,
}


def say(text: str) -> None:
    """中文 Windows 控制台是 cp936，直接 print 会抛 UnicodeEncodeError。"""
    try:
        print(text)
    except UnicodeEncodeError:
        encoding = sys.stdout.encoding or "ascii"
        print(text.encode(encoding, "replace").decode(encoding, "replace"))


def run(command: list[str]) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(command, capture_output=True, check=False)


# --------------------------------------------------------------------------- 盘图


def probe_windows() -> dict[str, dict]:
    script = (
        "$ErrorActionPreference='Stop';"
        "$media=@{};"
        "Get-PhysicalDisk | ForEach-Object { $media[[string]$_.DeviceId]=[string]$_.MediaType };"
        "$rows=@();"
        "Get-Partition | Where-Object { $_.DriveLetter } | ForEach-Object {"
        "  $rows += [pscustomobject]@{"
        "    letter=[string]$_.DriveLetter;"
        "    media=$media[[string]$_.DiskNumber]"
        "  }"
        "};"
        "if ($rows.Count -eq 0) { '[]' } else { $rows | ConvertTo-Json -Compress }"
    )
    shell = shutil.which("powershell") or shutil.which("pwsh")
    if shell is None:
        raise RuntimeError("找不到 powershell / pwsh，探不出盘型")
    process = run([shell, "-NoProfile", "-NonInteractive", "-Command", script])
    if process.returncode != 0:
        detail = process.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(f"盘图探测失败（退出码 {process.returncode}）：{detail}")
    text = process.stdout.decode("utf-8", "replace").strip()
    if not text:
        raise RuntimeError("盘图探测返回空：查不到不等于没问题")
    rows = json.loads(text)
    if isinstance(rows, dict):
        rows = [rows]
    system_drive = (os.environ.get("SystemDrive") or "C:").rstrip(":").upper()
    volumes: dict[str, dict] = {}
    for row in rows:
        letter = str(row.get("letter", "")).strip().upper()
        if not letter:
            continue
        media = str(row.get("media") or "Unspecified").strip().upper()
        volumes[letter] = {
            "media": media,
            "rotational": ROTATIONAL.get(media),
            "is_system": letter == system_drive,
        }
    if not volumes:
        raise RuntimeError("盘图里一个卷都没有：查不到不等于没问题")
    return volumes


def probe_linux() -> dict[str, dict]:
    """按挂载点建盘图：findmnt 取来源设备，再读 queue/rotational。"""
    process = run(["findmnt", "-J", "-o", "TARGET,SOURCE"])
    if process.returncode != 0:
        detail = process.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(f"findmnt 失败：{detail}")
    payload = json.loads(process.stdout.decode("utf-8", "replace") or "{}")
    volumes: dict[str, dict] = {}
    stack = list(payload.get("filesystems", []))
    while stack:
        entry = stack.pop()
        stack.extend(entry.get("children", []) or [])
        target = str(entry.get("target") or "")
        source = str(entry.get("source") or "")
        if not target or not source.startswith("/dev/"):
            continue
        name = Path(source).name
        # 分区名去掉数字尾巴：nvme0n1p1 → nvme0n1，sda1 → sda。
        base = re.sub(r"p?\d+$", "", name)
        rotational_file = Path("/sys/block") / base / "queue" / "rotational"
        try:
            rotational = rotational_file.read_text(encoding="ascii").strip() == "1"
        except OSError:
            continue
        volumes[target] = {
            "media": "HDD" if rotational else "SSD",
            "rotational": rotational,
            "is_system": target == "/",
        }
    if not volumes:
        raise RuntimeError("盘图里一个卷都没有：查不到不等于没问题")
    return volumes


def load_disk_map(path: str | None) -> dict[str, dict]:
    if path:
        payload = json.loads(Path(path).read_text(encoding="utf-8"))
        volumes = payload.get("volumes")
        if not isinstance(volumes, dict) or not volumes:
            raise RuntimeError(f"{path} 里没有 volumes：盘图格式不对")
        normalized: dict[str, dict] = {}
        for key, value in volumes.items():
            media = str(value.get("media", "Unspecified")).strip().upper()
            rotational = value.get("rotational")
            if rotational is None:
                rotational = ROTATIONAL.get(media)
            normalized[str(key)] = {
                "media": media,
                "rotational": rotational,
                "is_system": bool(value.get("is_system", False)),
            }
        return normalized
    if sys.platform == "win32":
        return probe_windows()
    return probe_linux()


def volume_of(path: Path, volumes: dict[str, dict]) -> str | None:
    """把路径归到盘图里的某个卷键。认不出来返回 None。"""
    resolved = path
    # 路径可能还不存在：往上找到第一个存在的祖先再判卷。
    while not resolved.exists() and resolved != resolved.parent:
        resolved = resolved.parent
    text = str(resolved)
    if sys.platform == "win32" or re.match(r"^[A-Za-z]:", text):
        match = re.match(r"^([A-Za-z]):", text)
        if not match:
            return None
        return match.group(1).upper()
    best = None
    for target in volumes:
        if text == target or text.startswith(target.rstrip("/") + "/"):
            if best is None or len(target) > len(best):
                best = target
    return best


# --------------------------------------------------------------------------- 落点


def expand(raw: str, root: Path) -> Path:
    if raw == "<system-temp>":
        return Path(tempfile.gettempdir())
    text = raw.replace("<root>", str(root))
    return Path(os.path.expanduser(text)).absolute()


def expand_declared(raw: str, root: Path) -> Path:
    """仓库声明的落点：相对路径按仓库根算，不按进程 cwd 算。

    cargo 把 `.cargo/config.toml` 里的相对路径按仓库根解析；按 cwd 解析会让同一个仓库
    在不同目录下跑门时得出不同的结论。
    """
    if raw == "<system-temp>":
        return Path(tempfile.gettempdir())
    text = raw.replace("<root>", str(root))
    path = Path(os.path.expanduser(text))
    if path.is_absolute():
        return path
    return (root / path).absolute()


def read_cargo_target_dir(root: Path) -> str | None:
    path = root / ".cargo" / "config.toml"
    if not path.is_file():
        return None
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return None
    try:
        import tomllib

        data = tomllib.loads(text)
    except Exception:
        # 没有 tomllib 或文件不是合法 TOML：退化成只认 [build] 段里的 target-dir。
        section = re.search(
            r"^\s*\[build\]\s*$(.*?)(?=^\s*\[|\Z)", text, re.S | re.M
        )
        if not section:
            return None
        found = re.search(r"""target-dir\s*=\s*["']([^"']+)["']""", section.group(1))
        return found.group(1) if found else None
    value = data.get("build", {}).get("target-dir")
    return value if isinstance(value, str) and value.strip() else None


def worktree_roots(root: Path) -> list[Path]:
    process = run(["git", "-C", str(root), "worktree", "list", "--porcelain"])
    if process.returncode != 0:
        return []
    roots: list[Path] = []
    for line in process.stdout.decode("utf-8", "replace").splitlines():
        if line.startswith("worktree "):
            roots.append(Path(line[len("worktree ") :].strip()))
    return roots


def judge(path: Path, volumes: dict[str, dict]) -> tuple[dict, list[str]]:
    key = volume_of(path, volumes)
    if key is None or key not in volumes:
        return (
            {"path": str(path), "volume": key, "media": None, "rotational": None,
             "is_system": None},
            [f"{path} 认不出所在卷：无法证明它不在系统卷或机械盘上"],
        )
    info = volumes[key]
    problems: list[str] = []
    if info["is_system"]:
        problems.append(f"{path} 落在系统卷 {key}")
    if info["rotational"] is True:
        problems.append(f"{path} 落在机械盘 {key}（{info['media']}）")
    elif info["rotational"] is None:
        problems.append(
            f"{path} 所在卷 {key} 盘型是 {info['media']}，无法证明它不是机械盘"
        )
    return (
        {
            "path": str(path),
            "volume": key,
            "media": info["media"],
            "rotational": info["rotational"],
            "is_system": info["is_system"],
        },
        problems,
    )


def collect(root: Path, policy: dict, volumes: dict[str, dict]) -> dict:
    placements: list[dict] = []
    problems: list[str] = []
    warnings: list[str] = []

    def record(source: str, kind: str, path: Path, declared: bool) -> None:
        detail, found = judge(path, volumes)
        entry = {"source": source, "kind": kind, "declared": declared, **detail}
        entry["problems"] = found
        placements.append(entry)
        if declared:
            problems.extend(f"{source}：{item}" for item in found)
        else:
            warnings.extend(f"{source}（未设置，按默认落点）{item}" for item in found)

    for item in policy.get("env_placements", []):
        name = item["name"]
        raw = (os.environ.get(name) or "").strip()
        if raw:
            record(f"env:{name}", item["kind"], expand(raw, root), True)
        else:
            default = item.get("default_when_unset")
            if default:
                record(f"env:{name}", item["kind"], expand(default, root), False)

    for item in policy.get("repo_declared_placements", []):
        if item.get("file") == ".cargo/config.toml" and item.get("key") == "build.target-dir":
            value = read_cargo_target_dir(root)
            if value:
                record(
                    ".cargo/config.toml:build.target-dir",
                    item["kind"],
                    expand_declared(value, root),
                    True,
                )

    artifact_dirs = policy.get("worktree_artifact_dirs", [])
    roots = [root]
    if policy.get("worktrees", {}).get("scan"):
        for candidate in worktree_roots(root):
            if candidate not in roots:
                roots.append(candidate)
    for base in roots:
        for name in artifact_dirs:
            target = base / name
            if target.is_dir():
                record(f"artifact:{base.name}/{name}", "worktree-artifact", base, True)

    return {
        "placements": placements,
        "problems": problems,
        "warnings": warnings,
    }


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="磁盘落点机器门")
    parser.add_argument("--root", default=".", help="仓库根")
    parser.add_argument("--check", action="store_true", help="判红/判绿")
    parser.add_argument("--json", action="store_true", help="只输出 ASCII JSON 报告")
    parser.add_argument("--policy", default="", help="策略文件路径，默认取仓库内的")
    parser.add_argument("--disk-map", default="", help="外部盘图 JSON，测试与离线用")
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    policy_path = Path(args.policy) if args.policy else root / POLICY_REL
    problems: list[str] = []
    try:
        policy = json.loads(policy_path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        report = {"ok": False, "problems": [f"读不了策略 {policy_path}：{error}"]}
        if args.json:
            print(json.dumps(report, ensure_ascii=True))
        else:
            say(f"磁盘落点门：红 —— {report['problems'][0]}")
        return 1
    if policy.get("schema") != POLICY_SCHEMA:
        problems.append(f"策略 schema 是 {policy.get('schema')}，期望 {POLICY_SCHEMA}")

    volumes: dict[str, dict] = {}
    try:
        volumes = load_disk_map(args.disk_map or None)
    except Exception as error:  # 探测失败一律判红，不静默放行。
        problems.append(f"盘图不可用：{error}")

    collected = {"placements": [], "problems": [], "warnings": []}
    if volumes:
        collected = collect(root, policy, volumes)
        problems.extend(collected["problems"])
        if not collected["placements"]:
            warnings = collected["warnings"]
            warnings.append("一个落点都没判到：没有可判定的负载，不代表口径坏了")
            collected["warnings"] = warnings

    report = {
        "ok": not problems,
        "policy": str(policy_path),
        "volumes": volumes,
        "placements": collected["placements"],
        "problems": problems,
        "warnings": collected["warnings"],
    }
    if args.json:
        # 纯 ASCII：中文 Windows 控制台是 cp936，直接吐中文会把管道搞坏。
        print(json.dumps(report, ensure_ascii=True))
    else:
        say(f"磁盘落点门：{'绿' if report['ok'] else '红'}")
        for entry in report["placements"]:
            state = "红" if entry["problems"] else ("声明" if entry["declared"] else "默认")
            say(f"  [{state}] {entry['source']} → {entry['path']}（卷 {entry['volume']}，{entry['media']}）")
        for item in report["warnings"]:
            say(f"  警告：{item}")
        for item in report["problems"]:
            say(f"  问题：{item}")
    if not args.check:
        return 0
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
