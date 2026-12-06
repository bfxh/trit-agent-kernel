#!/usr/bin/env bash
# 安装本地 pre-commit 钩子（复制而非软链，Windows 也能用）。
#
# 三条实测教训，缺一条就会「装了但没门」：
# 1) 不能用 `git rev-parse --git-path hooks` 当安装目录——它**尊重 core.hooksPath**，
#    本机全局护栏把 hooksPath 指到 ~/.githooks，于是它返回的就是那个共享目录，
#    复制过去等于覆盖掉别人的身份护栏（2026-12-06 实测踩过）。
# 2) worktree 里 `.git` 是文件，写死 `$root/.git/hooks` 会装到谁也读不到的地方。
#    要问 git 要 `--git-dir` 与 `--git-common-dir`，两处都装。
# 3) 目标已存在且不是本脚本装的 ⇒ 拒绝覆盖，除非 --force。静默覆盖别人写的钩子，
#    和没装一样危险。
set -euo pipefail
root=$(git rev-parse --show-toplevel)
marker='由 scripts/install-hooks.sh 安装'
force=${1:-}

to_abs() {
  case "$1" in
    /* | [A-Za-z]:[\\/]*) printf '%s\n' "$1" ;;
    *) printf '%s\n' "$root/$1" ;;
  esac
}

gitdir=$(to_abs "$(git rev-parse --absolute-git-dir)")
common=$(to_abs "$(git rev-parse --git-common-dir)")
targets=("$gitdir/hooks")
[[ "$common/hooks" != "$gitdir/hooks" ]] && targets+=("$common/hooks")

src="$root/scripts/pre-commit.sh"

installed=()
for hooks_dir in "${targets[@]}"; do
  case "$hooks_dir" in
    "$root"/*) ;;
    *) echo "拒绝：算出来的钩子目录不在仓库内 —— $hooks_dir" >&2; exit 1 ;;
  esac
  target="$hooks_dir/pre-commit"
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
  echo "已安装 pre-commit：$target"
done

# core.hooksPath 指到仓库之外时，git 只执行那个目录里的钩子，仓库这份要靠护栏串联。
# 「装了但没门」比没装更糟：读数上看着有防护，实际一条都没判。
hooks_path=$(git config --get core.hooksPath || true)
if [[ -n "$hooks_path" ]]; then
  guard_dir=$(to_abs "$hooks_path")
  case "$guard_dir" in
    "$root"/*) echo "core.hooksPath 指在仓库内（$guard_dir）：git 直接执行装好的钩子。" ;;
    *)
      guard_hook="$guard_dir/pre-commit"
      if [[ -f "$guard_hook" ]] && grep -q 'hooks/pre-commit' "$guard_hook"; then
        echo "串联确认：$guard_hook 会接着执行 ${installed[0]}"
      else
        echo "警告：core.hooksPath=$hooks_path，git 不会执行刚装的 ${installed[*]}；"
        echo "      而 $guard_hook 里没找到串联仓库钩子的逻辑 ⇒ 这台机器上等于没装。"
        echo "      要么修好串联，要么 \`git config --unset core.hooksPath\`（会同时关掉身份护栏，慎用）。"
      fi
      ;;
  esac
fi

for target in "${installed[@]}"; do echo "卸载：rm \"$target\""; done
