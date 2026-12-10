//! 仓库身份与任务作用域门：先证明“这是哪个仓”，再谈能不能派活。
//!
//! 三进制主库 `bfxh/trit` 与智能体内核 `bfxh/trit-agent-kernel` 是两类仓。
//! 串仓的根因不是模型不聪明，而是任务开始前没有把 repo identity 变成
//! 可拒绝的门。这里把 identity 写成仓内 `.agent/repo.json`，由
//! `trit-orch repo-gate` 在派发前做一次 fail-closed 判定。

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{Error, Ternary};

/// identity 文件 schema。
pub const REPO_IDENTITY_SCHEMA: &str = "repo-identity/1";
/// identity 文件默认路径。
pub const DEFAULT_PATH: &str = ".agent/repo.json";
/// identity 文件读取上限；它只是小 JSON，超大文件按坏身份处理。
const MAX_REPO_BYTES: u64 = 1024 * 1024;

/// 仓库在智能体体系里的角色。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepoRole {
    /// 三进制 / 训练 / 其它工具链主库，不承载智能体运行时。
    TernaryMain,
    /// 智能体内核与编排。
    AgentKernel,
    /// 具体宿主（例如 Minecraft 托管）。
    Host,
    /// 未知角色；不能用于智能体任务。
    Unknown,
}

/// 仓内自报的身份清单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoIdentity {
    pub schema: String,
    pub repo: String,
    pub role: RepoRole,
    pub owns_agent_runtime: bool,
    #[serde(default)]
    pub agent_runtime_repo: String,
    #[serde(default)]
    pub notes: String,
}

/// 元数据是否指向 reparse point（符号链接或 Windows junction）。
///
/// `FileType::is_symlink()` 在 Windows 上只认 `IO_REPARSE_TAG_SYMLINK`；
/// junction 的 tag 是 `IO_REPARSE_TAG_MOUNT_POINT`，会被当成普通目录放行。
pub(crate) fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT
        metadata.file_attributes() & 0x0400 != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

impl RepoIdentity {
    /// 从 `<root>/.agent/repo.json` 读取；文件缺失或坏 JSON 都返回错误。
    pub fn load(root: &Path) -> Result<Self, Error> {
        let path = root.join(DEFAULT_PATH);
        // 身份文件在 workspace 内；符号链接会把读取引到别处，超大文件会吃内存。
        if fs::symlink_metadata(&path)
            .map(|metadata| is_reparse_point(&metadata))
            .unwrap_or(false)
        {
            return Err(Error::InputParse {
                message: format!("repo identity {} is a symlink or junction", path.display()),
            });
        }
        if fs::metadata(&path).is_ok_and(|metadata| metadata.len() > MAX_REPO_BYTES) {
            return Err(Error::InputParse {
                message: format!(
                    "repo identity {} exceeds {MAX_REPO_BYTES} bytes",
                    path.display()
                ),
            });
        }
        let bytes = fs::read(&path).map_err(|error| Error::InputParse {
            message: format!("read {}: {error}", path.display()),
        })?;
        serde_json::from_slice(&bytes).map_err(|error| Error::InputParse {
            message: format!("parse {}: {error}", path.display()),
        })
    }

    /// schema、repo、role 三者都必须是可判定的，不能拿空字段冒充身份。
    pub fn is_valid(&self) -> bool {
        self.schema == REPO_IDENTITY_SCHEMA
            && !self.repo.trim().is_empty()
            && !matches!(self.role, RepoRole::Unknown)
    }
}

/// 一次作用域判定；`identity` 为 `None` 表示身份文件读不出。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScopeDecision {
    pub gate: Ternary,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<RepoIdentity>,
}

impl ScopeDecision {
    fn deny(reason: impl Into<String>) -> Self {
        Self {
            gate: Ternary::False,
            reason: reason.into(),
            identity: None,
        }
    }
}

/// 任务类型是否要求“能承载智能体运行时”。
fn is_agent_task(task_kind: &str) -> bool {
    matches!(
        task_kind.trim().to_ascii_lowercase().as_str(),
        "agent" | "agent-runtime" | "智能体"
    )
}

/// 仓库身份门。
///
/// - 身份文件缺失/坏 JSON：`False`，不赌“大概是这个仓”。
/// - `expected_repo` 非空且与 identity 不一致：`False`。
/// - 智能体任务 + `owns_agent_runtime=false`：`False`。
/// - 其余：`True`。
pub fn gate(root: &Path, expected_repo: &str, task_kind: &str) -> ScopeDecision {
    let identity = match RepoIdentity::load(root) {
        Ok(identity) => identity,
        Err(error) => return ScopeDecision::deny(error.to_string()),
    };
    if !identity.is_valid() {
        return ScopeDecision {
            gate: Ternary::False,
            reason: "repo identity is invalid (schema/repo/role)".to_owned(),
            identity: Some(identity),
        };
    }
    if is_agent_task(task_kind) && !identity.owns_agent_runtime {
        return ScopeDecision {
            gate: Ternary::False,
            reason: format!(
                "repo {} does not own agent runtime; agent runtime is {}",
                identity.repo,
                if identity.agent_runtime_repo.trim().is_empty() {
                    "<unspecified>"
                } else {
                    identity.agent_runtime_repo.trim()
                }
            ),
            identity: Some(identity),
        };
    }
    let expected = expected_repo.trim();
    if !expected.is_empty() && identity.repo != expected {
        return ScopeDecision {
            gate: Ternary::False,
            reason: format!("repo mismatch: expected {expected}, got {}", identity.repo),
            identity: Some(identity),
        };
    }
    ScopeDecision {
        gate: Ternary::True,
        reason: String::new(),
        identity: Some(identity),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_kernel_identity_gate() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let decision = gate(&root, "bfxh/trit-agent-kernel", "agent");
        assert_eq!(decision.gate, Ternary::True, "{decision:?}");
    }

    #[test]
    fn wrong_repo_and_non_agent_repo_are_refused() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let decision = gate(&root, "bfxh/trit", "agent");
        assert_eq!(decision.gate, Ternary::False);
        assert!(decision.reason.contains("repo mismatch"));
    }

    #[test]
    fn oversized_identity_is_rejected() {
        let root = trit_test_support::TempDir::new("repo-big").unwrap();
        fs::create_dir_all(root.join(".agent")).unwrap();
        let path = root.join(DEFAULT_PATH);
        fs::write(&path, "{}").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_REPO_BYTES + 1).unwrap();
        drop(file);
        assert!(RepoIdentity::load(&root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_identity_is_rejected() {
        use std::os::unix::fs::symlink;
        let root = trit_test_support::TempDir::new("repo-link").unwrap();
        fs::create_dir_all(root.join(".agent")).unwrap();
        let target = root.join("target.json");
        fs::write(&target, "{}").unwrap();
        symlink(&target, root.join(DEFAULT_PATH)).unwrap();
        assert!(RepoIdentity::load(&root).is_err());
    }

    #[test]
    fn missing_identity_is_false() {
        let root = trit_test_support::TempDir::new("repo-gate").unwrap();
        let decision = gate(&root, "", "agent");
        assert_eq!(decision.gate, Ternary::False);
    }
}
