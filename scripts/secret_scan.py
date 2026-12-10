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
import contextlib
import io
import re
import subprocess
import sys
import tempfile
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
    # 智谱 / bigmodel.cn：`<32 位小写十六进制>.<16~32 位 base62>`（实测 49 字符）。
    # 没有厂商前缀可锚，只能靠形状；两处边界是控假阳的关键：
    # - 前面的 `(?<![0-9A-Za-z])` 让 64 位校验和的后半截不再冒充 32 位前段；
    # - 后面的长度前瞻 + 非字母数字收尾，让 `<md5>.min.js` 这类文件名不进来。
    # 要求后段含一个大写：挡掉 `<32hex>.<16 位全小写>` 这种校验和拼接，
    # 代价是后段恰好全小写的真 key 会漏（按 base62 均匀分布约 (36/62)^16 ≈ 2e-4）。
    # 该形状此前不在门里：真实 key 能直接提交进主干（反证用例见 --self-test）。
    (
        "zhipu-bigmodel-key",
        re.compile(
            r"(?<![0-9A-Za-z])[0-9a-f]{32}\."
            r"(?=[A-Za-z0-9]{16,32}(?![0-9A-Za-z]))[A-Za-z0-9]*[A-Z][A-Za-z0-9]*"
        ),
    ),
]

# 退回遍历时唯一允许整棵跳过的目录：版本库元数据与构建产物。
SKIP_DIRS = {".git", "target"}

# 整文件读进内存已经不需要了：统一按块读，超大文件也能扫。
SECRET_SCAN_CHUNK_BYTES = 1 << 20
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
                block = handle.read(SECRET_SCAN_CHUNK_BYTES)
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


# --- 反证夹具（`--self-test`）：把「门有没有真的接上」写成断言 ---

ZHIPU_HEAD = "0123456789abcdef" * 2  # 合成值的前段；字面量只出现 16 位，不会被自己的门扫到


def zhipu_key(suffix: str = "Abcdef0123456789", head: str = ZHIPU_HEAD) -> str:
    """运行时拼出智谱 key 的形状。

    不写成整串字面量：那样 `python3 scripts/secret_scan.py --root .` 会先在这条门
    自己的源文件上判红，CI 变成「门拦住了自己」，没人再敢改它。
    """
    return f"{head}.{suffix}"


# (用例名, 行内容, 期望规则)——漏检就判红。
HITS: list[tuple[str, str, str]] = [
    ("Rust 字符串里的裸 key", f'const K: &str = "{zhipu_key()}";', "zhipu-bigmodel-key"),
    ("provider 变量名赋值", f"ZHIPUAI_API_KEY={zhipu_key()}", "zhipu-bigmodel-key"),
    ("YAML 引号包裹", f'api_key: "{zhipu_key()}"', "zhipu-bigmodel-key"),
    ("大写落在后段末尾", zhipu_key("abcdefghijklmnopQ"), "zhipu-bigmodel-key"),
    ("大写落在后段中间", zhipu_key("abcdEfghijklmnop"), "zhipu-bigmodel-key"),
    ("后段 32 位", zhipu_key("Abcdef0123456789Abcdef012345"), "zhipu-bigmodel-key"),
    ("带尾随逗号的赋值", f'key = "{zhipu_key()}",', "zhipu-bigmodel-key"),
    ("sk- 形状仍归 openai 规则", "sk-" + "A1" * 20, "openai-style-key"),
]

# (用例名, 行内容)——必须一条都不命中；这是防「为了补洞把门开成筛子」。
MISSES: list[tuple[str, str]] = [
    ("md5 加短后缀", "d41d8cd98f00b204e9800998ecf8427e.min.js"),
    ("64 位校验和后段接大写", "0123456789abcdef" * 4 + "." + "Abcdef0123456789"),
    ("带连字符的 uuid", "f47ac10b-58cc-4372-a567-0e02b2c3d479"),
    ("32 位十六进制单独出现", ZHIPU_HEAD),
    ("hex32 接文件扩展名", ZHIPU_HEAD + ".json"),
    ("后段全小写（已知取舍，见 RULES 注释）", zhipu_key("abcdef0123456789")),
    ("前段含大写十六进制（已知取舍）", zhipu_key(head="0123456789ABCDEF" * 2)),
    ("后段 40 位（越界）", zhipu_key("A" + "b" * 39)),
    ("后段 15 位（不足）", zhipu_key("Abcdef012345678")),
]


def _findings_of(line: str) -> list[str]:
    return scan_line("fixture.rs", 1, line)


def _rule_of(finding: str) -> str:
    return finding.rsplit(" ", 1)[-1]


def _main_capture(root: Path) -> tuple[int, str]:
    """走 `main()` 的取数口径，而不是只调库函数——库函数绿、门没接上是一类缺陷。

    stdout 与 stderr 都要接住：反证夹具本身就带命中，让"命中 N 处"漏到控制台上，
    读者会以为仓库真泄了密钥。
    """
    out = io.StringIO()
    err = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = main(["--root", str(root)])
    return code, out.getvalue() + err.getvalue()


def run_self_test() -> int:
    problems: list[str] = []
    hit_count = miss_count = exempt_count = wire_count = 0

    for name, line, rule in HITS:
        found = _findings_of(line)
        if not found:
            problems.append(f"[{name}] 期望命中 {rule}，实际什么都没扫到")
        elif any(_rule_of(item) == rule for item in found):
            hit_count += 1
        else:
            problems.append(f"[{name}] 期望 {rule}，实际报成 {found}")

    for name, line in MISSES:
        found = _findings_of(line)
        if found:
            problems.append(f"[{name}] 不该命中任何规则，实际 {found}")
        else:
            miss_count += 1

    # 豁免语义：标记落在注释里才放行，落在字符串字面量里仍要判红。
    if _findings_of(f"ZHIPUAI_API_KEY={zhipu_key()}  # allowlist secret 合成夹具"):
        problems.append("[注释里的豁免标记] 仍被判红")
    else:
        exempt_count += 1
    smuggled = f'let hint = "allowlist secret"; let k = "{zhipu_key()}";'
    if not any(_rule_of(item) == "zhipu-bigmodel-key" for item in _findings_of(smuggled)):
        problems.append("[字符串字面量冒充豁免] 应当仍然判红")
    else:
        exempt_count += 1

    with tempfile.TemporaryDirectory(prefix="trit-secret-selftest-") as tmp:
        root = Path(tmp)
        (root / "clean.txt").write_text("printf hello\\n", encoding="utf-8")
        code, out = _main_capture(root)
        if code != 0:
            problems.append(f"[接线] 干净目录应判 0，实际 rc={code} 输出 {out.strip()!r}")
        else:
            wire_count += 1
        (root / "leak.env").write_text(
            f"ZHIPUAI_API_KEY={zhipu_key()}  # allowlist secret 合成夹具\n", encoding="utf-8"
        )
        code, out = _main_capture(root)
        if code != 0:
            problems.append(f"[接线] 行内豁免应判 0，实际 rc={code} 输出 {out.strip()!r}")
        else:
            wire_count += 1
        (root / "leak.env").write_text(f"ZHIPUAI_API_KEY={zhipu_key()}\n", encoding="utf-8")
        code, out = _main_capture(root)
        named = [item for item in out.splitlines() if "zhipu-bigmodel-key" in item]
        if code != 1 or len(named) != 1:
            problems.append(
                f"[接线] 合成 key 应判 1 且恰好命中 1 处，实际 rc={code} 命中 {len(named)} 处"
            )
        else:
            wire_count += 1

    for problem in problems:
        print(f"FAIL {problem}", file=sys.stderr)
    if problems:
        print(f"secret_scan self-test: 判红（{len(problems)} 例不符）")
        return 1
    print(
        "secret_scan self-test: ok（命中 "
        f"{hit_count}/{len(HITS)}、放行 {miss_count}/{len(MISSES)}、"
        f"豁免 {exempt_count}/2、接线 {wire_count}/3）"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="高置信度密钥扫描")
    parser.add_argument("--root", default=".", help="仓库根目录")
    parser.add_argument(
        "--allow",
        default="scripts/secret_scan_allow.txt",
        help="路径豁免文件（相对仓库根）",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="只跑内置反证夹具（合成形状，不落任何真实凭据），不扫仓库",
    )
    args = parser.parse_args(sys.argv[1:] if argv is None else argv)
    if args.self_test:
        return run_self_test()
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
