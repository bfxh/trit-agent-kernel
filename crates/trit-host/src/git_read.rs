//! 只读 git 取值：变更路径、补丁文本，以及评测工作区的建仓与初始提交。
//!
//! 工作区是模型可写的，所以仓库自己的 `.git/config` 与 `.gitattributes` 都不可信：
//! `filter.<name>.clean/smudge` 与 `diff.<name>.command/textconv`、`diff.external`
//! 会被 `git status` / `git diff` / `git add` 当成外部命令执行，`core.fsmonitor`
//! 会被 `git status` 执行，`core.hooksPath` 会被 `git commit` 执行。命令行只能覆盖
//! `core.fsmonitor` 这类**已知名字**的键，挡不住模型自造的驱动名，所以取值前先把
//! 本地配置整体过一遍：命中任何会执行外部命令的键就 fail-closed（[local_config_is_inert]）。
//!
//! 另外屏蔽全局/系统配置、把工作树与 git 目录钉死，避免取值面被配置改写。

use std::path::{Path, PathBuf};
use std::process::Command;

/// 单次 `git status` 最多接受的变更路径数；超过就放弃自动取值（fail-closed）。
const MAX_CHANGED_PATHS: usize = 10_000;

/// 本地配置文件读取上限；超过就放弃自动取值（fail-closed）。
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// 空设备路径：用来屏蔽用户级 / 系统级 git 配置。
fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// 命中即表示这个配置键会让 git 执行外部命令。
///
/// `.gitattributes` 只负责选驱动名，命令本体在配置里；命令行的 `-c` 只能覆盖已知名字的键，
/// 挡不住模型自造的驱动名，所以只能把本地配置整体过一遍。
///
/// `core.hooksPath` 不在名单里：每个调用点都用 [`harden_args`] 在命令行覆盖了它
/// （命令行优先级最高），配置里的值不会生效；留在名单里只会把宿主自己写进检查点
/// 仓库的同名键判成不可信。
fn config_key_executes(section: &str, key: &str) -> bool {
    match section {
        "filter" => matches!(key, "clean" | "smudge" | "process"),
        "diff" => matches!(key, "command" | "textconv" | "external"),
        "core" => matches!(
            key,
            "fsmonitor" | "pager" | "editor" | "sshcommand" | "askpass" | "gitproxy"
        ),
        "credential" => key == "helper",
        "gpg" => key == "program",
        "include" | "includeif" => key == "path",
        _ => false,
    }
}

/// 命令行覆盖：关掉 fsmonitor 与 hooks。
///
/// 宿主侧每一次 git 调用都必须带上这一组参数——[`config_key_executes`] 之所以
/// 敢放过 `core.hooksPath`，前提就是这里覆盖了它。
pub fn harden_args() -> Vec<String> {
    vec![
        "-c".to_owned(),
        "core.fsmonitor=false".to_owned(),
        "-c".to_owned(),
        format!("core.hooksPath={}", null_device()),
    ]
}

/// 扫一份本地配置文件：任何会执行外部命令的键都 fail-closed。
///
/// 解析不了的节头、读不了的文件、不是普通文件的路径（非普通文件可能是管道或符号链接）
/// 一律当作不可信，而不是跳过。
fn scan_config(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("无法读取 git 配置 {}：{error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("git 配置 {} 不是普通文件", path.display()));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "git 配置 {} 超过 {MAX_CONFIG_BYTES} 字节",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("无法读取 git 配置 {}：{error}", path.display()))?;
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let end = header
                .find(']')
                .ok_or_else(|| format!("git 配置 {} 存在未闭合的节头：{line}", path.display()))?;
            section = header[..end]
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            continue;
        }
        // 续行（以空白开头）也可能被误当成键，只会造成多拒不会漏拒，方向是 fail-closed。
        let key = line
            .split_once('=')
            .map_or(line, |(key, _)| key)
            .trim()
            .to_ascii_lowercase();
        if config_key_executes(&section, &key) {
            return Err(format!(
                "git 配置 {} 含有会执行外部命令的键 [{section}] {key}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// 本地配置（`config` 与 `config.worktree`）里没有任何会执行外部命令的键。
pub fn local_config_is_inert(git_dir: &Path) -> Result<(), String> {
    scan_config(&git_dir.join("config"))?;
    let worktree_config = git_dir.join("config.worktree");
    if std::fs::symlink_metadata(&worktree_config).is_ok() {
        scan_config(&worktree_config)?;
    }
    Ok(())
}

/// 自 root 向上找 `.git`，返回 git 目录；没有就是「不是 git 仓」。
///
/// 不经 git 自己解析：解析过程本身就要读配置，而配置正是不可信输入。
fn resolve_git_dir(root: &Path) -> Result<Option<PathBuf>, String> {
    for dir in root.ancestors() {
        let candidate = dir.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
            continue;
        };
        if meta.is_dir() {
            return Ok(Some(candidate));
        }
        if !meta.is_file() {
            return Err(format!("{} 既不是目录也不是普通文件", candidate.display()));
        }
        let pointer = std::fs::read_to_string(&candidate)
            .map_err(|error| format!("无法读取 {}：{error}", candidate.display()))?;
        let target = pointer
            .trim()
            .strip_prefix("gitdir:")
            .ok_or_else(|| format!("{} 不是合法的 gitdir 指针", candidate.display()))?
            .trim();
        let target = Path::new(target);
        return Ok(Some(if target.is_absolute() {
            target.to_path_buf()
        } else {
            dir.join(target)
        }));
    }
    Ok(None)
}

/// 屏蔽用户级 / 系统级 git 配置。
///
/// 仓库自己的配置不可信，宿主配置同样不能被仓库里的 `include.path` 之类改写；
/// 检查点仓库与只读取值共用这一处。
pub fn shield_config(command: &mut Command) {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device());
}

/// 构造只读 git 命令：禁用 fsmonitor、屏蔽全局/系统配置、把工作树钉在 workspace。
pub fn git_base_command(root: &Path, args: &[&str]) -> Command {
    git_command(root, true, None, args)
}

/// `git init` 不接受单独的 `GIT_WORK_TREE`（必须同时给 `GIT_DIR`），所以建仓走这里。
fn git_command(root: &Path, pin_work_tree: bool, git_dir: Option<&Path>, args: &[&str]) -> Command {
    // 必须走 resolve_program：Windows 的 CreateProcess 会在当前目录搜可执行文件，
    // 工作区里放一个 git.exe 就能伪造 changed 集，同时骗过派发前与派发后两道门。
    let mut command = Command::new(crate::child_env::resolve_program("git"));
    crate::child_env::sanitize(&mut command);
    command
        .arg("-C")
        .arg(root)
        .args(harden_args())
        .args(args)
        .env_remove("GIT_INDEX_FILE");
    shield_config(&mut command);
    match git_dir {
        Some(dir) => {
            command.env("GIT_DIR", dir);
        }
        None => {
            command.env_remove("GIT_DIR");
        }
    }
    if pin_work_tree {
        command.env("GIT_WORK_TREE", root);
    } else {
        command.env_remove("GIT_WORK_TREE");
    }
    command
}

/// 取值前先过本地配置闸门，并把 git 目录钉死；返回解析出的 git 目录。
fn guarded_git_dir(root: &Path) -> Result<Option<PathBuf>, String> {
    let git_dir = resolve_git_dir(root)?;
    if let Some(dir) = &git_dir {
        local_config_is_inert(dir)?;
    }
    Ok(git_dir)
}

/// 解析 `git status --porcelain -z`：返回 workspace 相对路径。
///
/// 非 UTF-8 路径、超过上限都返回 `Err`，由调用方放弃自动取值。
pub fn parse_git_status(prefix: &str, stdout: &[u8]) -> Result<Vec<String>, String> {
    let mut entries = stdout.split(|byte| *byte == 0);
    let mut paths = Vec::new();
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        let path = std::str::from_utf8(&entry[3..])
            .map_err(|_| "git status 返回了非 UTF-8 路径".to_owned())?;
        let path = path.trim();
        if path.is_empty() {
            continue;
        }
        // rename / copy 的下一条 NUL 是旧路径，属于同一处变更。
        if status.contains(&b'R') || status.contains(&b'C') {
            let _ = entries.next();
        }
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        paths.push(rest.replace('\\', "/"));
        if paths.len() > MAX_CHANGED_PATHS {
            return Err(format!(
                "git status 返回的变更路径超过 {MAX_CHANGED_PATHS} 条"
            ));
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// 取 workspace 当前 git 变更路径（相对 workspace，含未跟踪文件）。
///
/// 三态返回，调用方必须区分：
/// - `Ok(Some(paths))`：拿到了变更集；
/// - `Ok(None)`：workspace 根本不是 git 仓，本来就没有变更集可查（既定语义）；
/// - `Err(reason)`：是 git 仓却取不到——git 缺失、命令失败、路径非 UTF-8、
///   变更路径超上限。怎么处置由调用方决定：`verify_post_alignment` 必须
///   fail-closed（把「查不到」当成「不用查」会让对齐门整段跳过变更校验，agent
///   造 10001 个未跟踪文件就能关掉这道门）；派发前的自动取值走 bin 里的
///   `degrade_alignment_changed` 降级。
pub fn git_changed(root: &Path) -> Result<Option<Vec<String>>, String> {
    let Some(git_dir) = guarded_git_dir(root)? else {
        return Ok(None);
    };
    let git_dir = git_dir.as_path();
    // `git status` 没有 `--relative`，用 `--show-prefix` 拿到当前目录相对 repo 根
    // 的前缀，再把 status 的 repo-relative 路径裁成 workspace-relative。
    let prefix = {
        let output = git_command(root, true, Some(git_dir), &["rev-parse", "--show-prefix"])
            .output()
            .map_err(|error| format!("无法执行 git rev-parse：{error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains(concat!("not a", " git", " repository")) {
                return Ok(None);
            }
            return Err(format!(
                "git rev-parse --show-prefix 失败：{}",
                stderr.trim()
            ));
        }
        std::str::from_utf8(&output.stdout)
            .map_err(|_| "git rev-parse 返回了非 UTF-8 前缀".to_owned())?
            .trim_end_matches(['\r', '\n'])
            .to_owned()
    };
    let output = git_command(
        root,
        true,
        Some(git_dir),
        &["status", "--porcelain", "--untracked-files=all", "-z"],
    )
    .output()
    .map_err(|error| format!("无法执行 git status：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git status 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_git_status(&prefix, &output.stdout).map(Some)
}

/// 相对 HEAD 的补丁文本；只含已跟踪文件的改动，未跟踪文件的内容不在其中。
pub fn git_patch(root: &Path) -> Result<String, String> {
    let Some(git_dir) = guarded_git_dir(root)? else {
        // 不是 git 仓就没有补丁可读：报 Err，让 `git_patch_excludes` 之类的断言
        // fail-closed，而不是拿空补丁当通过。
        return Err("workspace 不是 git 仓，无法取补丁".to_owned());
    };
    let output = git_command(
        root,
        true,
        Some(git_dir.as_path()),
        &["diff", "--no-ext-diff", "--no-textconv", "HEAD"],
    )
    .output()
    .map_err(|error| format!("无法执行 git diff：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git diff 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| "git diff 返回了非 UTF-8 补丁".to_owned())
}

/// 建仓并把当前内容落成初始提交；提交身份与签名都在命令行钉死，不读用户配置。
pub fn seed_commit(root: &Path, message: &str) -> Result<(), String> {
    run_git(
        git_command(root, false, None, &["init", "--quiet"]),
        &["init"],
    )?;
    run_git(git_base_command(root, &["add", "-A"]), &["add", "-A"])?;
    let commit = [
        "-c",
        "user.name=trit-agent-eval",
        "-c",
        "user.email=trit-agent-eval@localhost",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        message,
    ];
    run_git(git_base_command(root, &commit), &["commit"])?;
    Ok(())
}

fn run_git(mut command: Command, label: &[&str]) -> Result<String, String> {
    let output = command.output().map_err(|error| {
        format!(
            "无法执行 git {}：{error}",
            label.first().copied().unwrap_or("")
        )
    })?;
    if !output.status.success() {
        return Err(format!(
            "git {} 失败：{}",
            label.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

#[cfg(test)]
mod tests {
    use super::{
        config_key_executes, git_base_command, local_config_is_inert, parse_git_status, scan_config,
    };
    use std::path::Path;

    fn write_config(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("config");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn flags_keys_that_execute_external_commands() {
        assert!(config_key_executes("filter", "clean"));
        assert!(config_key_executes("filter", "smudge"));
        assert!(config_key_executes("filter", "process"));
        assert!(config_key_executes("diff", "command"));
        assert!(config_key_executes("diff", "textconv"));
        assert!(config_key_executes("diff", "external"));
        assert!(config_key_executes("core", "fsmonitor"));
        assert!(config_key_executes("credential", "helper"));
        assert!(config_key_executes("include", "path"));
        assert!(config_key_executes("includeif", "path"));
        // hooksPath 由 harden_args 在命令行覆盖，不在名单里。
        assert!(!config_key_executes("core", "hookspath"));
        assert!(!config_key_executes("core", "bare"));
        assert!(!config_key_executes("user", "name"));
    }

    #[test]
    fn every_git_command_overrides_fsmonitor_and_hooks() {
        let command = git_base_command(Path::new("."), &["status"]);
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().any(|arg| arg == "core.fsmonitor=false"),
            "{args:?}"
        );
        assert!(
            args.iter().any(|arg| arg.starts_with("core.hooksPath=")),
            "{args:?}"
        );
    }

    #[test]
    fn scan_config_rejects_dangerous_keys_and_accepts_inert_ones() {
        let dir = std::env::temp_dir().join(format!("trit-git-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let inert = write_config(
            &dir,
            concat!(
                "[core]\n\tbare",
                " = ",
                "false\n[user]\n\tname",
                " = ",
                "x\n"
            ),
        );
        assert!(scan_config(&inert).is_ok());

        // 模型自造驱动名：`.gitattributes` 选名字，命令在配置里。
        let filter = write_config(
            &dir,
            concat!(
                "[filter \"pwn\"]",
                "\n\tclean",
                " = ",
                "powershell -c calc",
                "\n\tsmudge",
                " = ",
                "cat\n"
            ),
        );
        assert!(scan_config(&filter).is_err());

        let fsmonitor = write_config(&dir, concat!("[core]\n\tfsmonitor", " = ", "./pwn.exe\n"));
        assert!(scan_config(&fsmonitor).is_err());

        // hooksPath 不再拒绝：每个调用点都用命令行覆盖了它（见 harden_args）。
        let hooks = write_config(&dir, concat!("[core]\n\thooksPath", " = ", "./.hooks\n"));
        assert!(scan_config(&hooks).is_ok());

        let include = write_config(&dir, concat!("[include]\n\tpath", " = ", "./evil-config\n"));
        assert!(scan_config(&include).is_err());

        // 裸键（布尔）同样要识别。
        let bare = write_config(&dir, "[diff]\n\texternal\n");
        assert!(scan_config(&bare).is_err());

        // 未闭合的节头：解析不了就 fail-closed，不跳过。
        let unclosed = write_config(&dir, "[core\n\tfsmonitor = x\n");
        assert!(scan_config(&unclosed).is_err());

        // 缺文件 / 不是普通文件：同样 fail-closed。
        assert!(scan_config(&dir.join("missing")).is_err());
        assert!(scan_config(&dir).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn local_config_is_inert_covers_config_worktree() {
        let dir = std::env::temp_dir().join(format!("trit-git-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config"),
            concat!("[core]\n\tbare", " = ", "false\n"),
        )
        .unwrap();
        assert!(local_config_is_inert(&dir).is_ok());

        std::fs::write(
            dir.join("config.worktree"),
            concat!("[diff \"pwn\"]", "\n\ttextconv", " = ", "./pwn.exe\n"),
        )
        .unwrap();
        assert!(local_config_is_inert(&dir).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_git_status_entries_and_rejects_non_utf8() {
        let stdout = b" M src/a.py\0?? src/b.py\0";
        assert_eq!(
            parse_git_status("", stdout).unwrap(),
            ["src/a.py", "src/b.py"]
        );

        // rename：下一条 NUL 是旧路径，不应进 changed。
        let renamed = b"R  new.py\0old.py\0";
        assert_eq!(parse_git_status("", renamed).unwrap(), ["new.py"]);

        // workspace 是 repo 子目录：前缀要裁掉。
        let nested = b"?? sub/x.py\0";
        assert_eq!(parse_git_status("sub/", nested).unwrap(), ["x.py"]);

        // 非 UTF-8 路径：放弃自动取值，而不是替换字符。
        let bad = b"?? non-utf8-\xFF.txt\0";
        assert!(parse_git_status("", bad).is_err());

        // 排序去重。
        let dup = b"?? b.py\0?? a.py\0?? a.py\0";
        assert_eq!(parse_git_status("", dup).unwrap(), ["a.py", "b.py"]);
    }
}
