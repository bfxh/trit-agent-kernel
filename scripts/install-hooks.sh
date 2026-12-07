#!/usr/bin/env bash
# 安装本地 pre-commit 钩子（复制而非软链，Windows 也能用）。
#
# 装的是 `scripts/pre-commit-entry.sh`（跳板），不是判定本体：整份副本会把门冻在安装那一天，
# 以后新加的步骤在这台机器上永远不会跑（2026-12-07 实测：主工作树那份副本里没有 TMP 残留门，
# 而本分支的门里有）。跳板在提交时才去找当前 checkout 的 scripts/pre-commit.sh。
#
# 四条实测教训，缺一条就会「装了但没门」：
# 1) 不能拿 `--git-path hooks` 当安装目录——它**尊重 core.hooksPath**，
#    本机全局护栏把 hooksPath 指到 ~/.githooks，于是它返回的就是那个共享目录，
#    复制过去等于覆盖掉别人的身份护栏（2026-12-06 实测踩过）。
# 2) worktree 下 `.git` 是文件，写死 `$root/.git/hooks` 会装到谁也读不到的地方。
#    要问 git 要 `--git-dir` 与 `--git-common-dir`，两处都装。
# 3) 目标已存在且不是本脚本装的 ⇒ 拒绝覆盖，除非 --force。静默覆盖别人写的钩子，
#    和没装一样危险。
# 4) 装完必须**证明提交真能走到判定文件**，否则「装了」只是文件名存在。护栏把
#    hooksPath 指到仓库外时，本仓这份只能靠护栏串联；串不上就是「读数上有门、实际没门」。
#
# 用法：bash scripts/install-hooks.sh [--force] [--check]
#   --check 不写任何东西，只回答「这台机器这个工作树的门接通了没有」，判红即退出码非 0。
set -euo pipefail
root=$(git rev-parse --show-toplevel)
marker='由 scripts/install-hooks.sh 安装'
force=''
mode=install
for arg in "$@"; do
  case "$arg" in
    --force) force=--force ;;
    --check | --verify) mode=check ;;
    *) echo "未知参数：${arg}（只认 --force / --check）" >&2; exit 2 ;;
  esac
done

to_abs() {
  case "$1" in
    /* | [A-Za-z]:[\\/]*) printf '%s\n' "$1" ;;
    *) printf '%s\n' "$root/$1" ;;
  esac
}

src="$root/scripts/pre-commit-entry.sh"
gate="$root/scripts/pre-commit.sh"
[[ -f "$src" ]] || { echo "拒绝：找不到跳板源文件 $src" >&2; exit 1; }
if [[ ! -f "$gate" ]]; then
  echo "拒绝：$gate 不存在 ⇒ 这条分支没有本地提交门，装跳板只会让每次提交都 fail-closed。" >&2
  exit 1
fi

gitdir=$(to_abs "$(git rev-parse --absolute-git-dir)")
common=$(to_abs "$(git rev-parse --git-common-dir)")
targets=("$gitdir/hooks")
[[ "$common/hooks" != "$gitdir/hooks" ]] && targets+=("$common/hooks")

# 判定一个已装的钩子是不是「能接到本分支判定文件的跳板」。整份副本一律判过期：
# 它不会跟着分支走，正是它让新增步骤静默消失。
verify_target() {
  local target=$1 probe
  if [[ ! -f "$target" ]]; then
    echo "  未安装：$target"
    return 1
  fi
  if ! grep -q "$marker" "$target"; then
    echo "  坏：$target 不是本脚本装的（没找到标记）——不猜它是什么，先自己挪走"
    return 1
  fi
  if grep -q 'cargo clippy' "$target"; then
    echo "  过期：$target 是整份副本，门会被冻在安装那天（重跑本脚本升级为跳板即可）"
    return 1
  fi
  probe=$(TRIT_HOOK_PROBE=1 "${BASH:-/bin/bash}" "$target" 2>&1 || true)
  if [[ "$probe" != *"pre-commit 入口：$gate"* ]]; then
    echo "  坏：$target 的探针没解析到判定文件，实际输出：${probe:-（无输出）}"
    return 1
  fi
  echo "  跳板可用：$target → $gate"
  return 0
}

installed=()
for hooks_dir in "${targets[@]}"; do
  case "$hooks_dir" in
    "$root"/* | "$common"/*) ;;
    *)
      echo "拒绝：算出来的钩子目录既不在这个工作树、也不在仓库自己的 .git 里 —— $hooks_dir" >&2
      echo "       这条边界是为了不覆盖共享的全局护栏目录（见第 1 条教训）。" >&2
      exit 1
      ;;
  esac
  target="$hooks_dir/pre-commit"
  if [[ "$mode" == check ]]; then
    verify_target "$target" && installed+=("$target")
    continue
  fi
  if [[ -e "$target" ]] && ! grep -q "$marker" "$target"; then
    echo "拒绝覆盖非本脚本安装的钩子：$target" >&2
    echo "       确认要替换就先自己挪走，或传 --force。" >&2
    [[ "$force" == --force ]] || exit 1
    cp "$target" "$target.bak-$(date +%Y%m%d%H%M%S)"
    echo "       已备份到 $target.bak-*，然后覆盖。"
  fi
  mkdir -p "$hooks_dir"
  # 逐字节复制，不改内容：标记注释写在源文件第 2 行，所以「目标是不是本脚本装的」
  # 这一判据在源文件和副本里都成立，也不会有把注释压到 shebang 前面、让 git 用
  # /bin/sh 跑整份 bash 钩子的风险（实测过）。
  cp "$src" "$target"
  chmod +x "$target"
  installed+=("$target")
  echo "已安装 pre-commit 跳板：$target"
done

[[ ${#installed[@]} -gt 0 ]] || { echo "钩子链：判红 —— 两处安装点都没有可用的跳板。" >&2; exit 1; }

# git 到底执行哪一份钩子：`core.hooksPath` 优先，没设才按 worktree git-dir、公共 .git/hooks 的次序。
# 「装了但没门」比没装更糟，所以这里不猜那目录里写了什么，而是带探针真跑一遍 git 会跑的那一份：
# 打印得出 `pre-commit 入口：<本工作树>/scripts/pre-commit.sh` 才算接通。
# 探针统一用 bash 起：钩子可能是 POSIX 护栏（bash 是超集），也可能是本跳板（bash 独占语法）。
hooks_path=$(git config --get core.hooksPath || true)
if [[ -n "$hooks_path" ]]; then
  entry="$(to_abs "$hooks_path")/pre-commit"
  why="core.hooksPath=$hooks_path"
else
  entry=""
  why="core.hooksPath 未设置"
  for hooks_dir in "${targets[@]}"; do
    if [[ -f "$hooks_dir/pre-commit" ]]; then
      entry="$hooks_dir/pre-commit"
      break
    fi
  done
fi

if [[ -z "$entry" || ! -f "$entry" ]]; then
  echo "警告：${why}，而 git 会看的钩子不存在（${entry:-两处安装点都没有}）⇒ 这台机器上等于没装。" >&2
  echo "      要么把它装上（本脚本不带 --check 就是安装），要么 \`git config --unset core.hooksPath\`" >&2
  echo "      （后者会同时关掉身份护栏，慎用）。" >&2
  exit 1
fi
probe=$(TRIT_HOOK_PROBE=1 "${BASH:-/bin/bash}" "$entry" 2>&1 || true)
if [[ "$probe" == *"pre-commit 入口：$gate"* ]]; then
  echo "串联确认：git 执行 ${entry}（${why}）→ $gate"
else
  echo "警告：$why ⇒ git 执行的是 ${entry}，而它没把提交接到 $gate ⇒ 等于没装。" >&2
  echo "      探针输出：${probe:-（无输出，多半是护栏没串联仓库钩子，或这份钩子是另一条分支装的整份副本）}" >&2
  exit 1
fi

if [[ "$mode" == check ]]; then
  echo "钩子链：通过（提交会跑到 ${gate}）"
else
  for target in "${installed[@]}"; do echo "卸载：rm \"$target\""; done
fi
