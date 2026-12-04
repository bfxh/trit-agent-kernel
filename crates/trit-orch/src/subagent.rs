//! 子 agent 进程与 IPC 契约（B7.6）：帧格式、请求/响应、引用校验与结局映射。
//!
//! 这一层只定义**契约**，不负责 spawn 进程：宿主用任意传输（stdin/stdout 管道、
//! socket、测试替身）承载同一套帧。
//!
//! 帧格式：4 字节大端长度 + UTF-8 JSON，单帧上限 [`MAX_FRAME_BYTES`]。
//! 两条不变量：
//!
//! 1. **响应必须匹配请求**：`task + epoch` 对不上就拒绝——防止旧响应串到新计划，
//!    或两个子 agent 的输出互相顶替；
//! 2. **没有合法响应就没有完成**：进程零退出但没发响应、非零退出、被超时杀掉，
//!    一律不产生 `Completed`（见 [`exit_status`]）。

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{
    ContextCapsule, DelegationResult, DelegationStatus, Error, SubagentProfile, TaskSpec,
    digest_hex,
};

/// 单帧上限：8 MiB。超过即拒绝，避免畸形长度前缀导致的内存放大。
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// 子 agent 的结构化身份；旧节点可以不带这个字段。
///
/// `agent_id` 是 16 位十六进制全局 ID（和 `trit-host` 的 64 位 AgentId 同布局），
/// `parent_id` 是父节点 ID，`depth` 是相对主节点的层数，`tier` 是 `main` /
/// `strong` / `weak` / `interaction`。这层只做格式校验，不解释机器号或权限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentIdentity {
    /// 16 位十六进制全局 AgentId。
    pub agent_id: String,
    /// 父节点 AgentId；根节点可省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// 相对主节点的层数。
    #[serde(default)]
    pub depth: u32,
    /// 模型档位：`main` / `strong` / `weak` / `interaction`。
    #[serde(default = "default_subagent_tier")]
    pub tier: String,
}

fn default_subagent_tier() -> String {
    "strong".into()
}

impl SubagentIdentity {
    /// 校验 ID 格式、父 ID、层数与档位；不通过时返回协议错误。
    pub fn validate(&self) -> Result<(), Error> {
        if !is_hex_id(&self.agent_id) {
            return Err(Error::SubagentProtocol {
                message: format!("agent_id 必须是 16 位十六进制：{}", self.agent_id),
            });
        }
        if let Some(parent) = self.parent_id.as_deref() {
            if !is_hex_id(parent) {
                return Err(Error::SubagentProtocol {
                    message: format!("parent_id 必须是 16 位十六进制：{parent}"),
                });
            }
            // 自指父节点会让任何“沿 parent 向上走”的逻辑变成死循环，也让远端树
            // 把自己登记成自己的祖先。
            if parent == self.agent_id {
                return Err(Error::SubagentProtocol {
                    message: format!("parent_id 不能等于 agent_id：{parent}"),
                });
            }
        }
        // 深度从 1 起算（`RemoteAgentTree::register` 对 0 直接判 ZeroDepth）；契约层
        // 放行 0 会让远端 serve 先收下这一帧、树再拒绝，两边状态对不上。
        if self.depth == 0 || self.depth > 64 {
            return Err(Error::SubagentProtocol {
                message: format!("agent 深度 {} 必须在 1..=64 之间", self.depth),
            });
        }
        if !matches!(
            self.tier.as_str(),
            "main" | "strong" | "weak" | "interaction"
        ) {
            return Err(Error::SubagentProtocol {
                message: format!("未知 agent 档位：{}", self.tier),
            });
        }
        Ok(())
    }
}

fn is_hex_id(value: &str) -> bool {
    value.len() == 16 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// 宿主发给子 agent 的请求帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRequest {
    /// 子任务 ID。
    pub task: String,
    /// 任务定义 epoch；响应必须回显同一个值。
    pub epoch: u64,
    /// 显式继承的上下文胶囊。
    #[serde(default)]
    pub capsule: ContextCapsule,
    /// 子 agent 的权限契约。
    pub profile: SubagentProfile,
    /// 可选的结构化身份；旧节点不带该字段时保持 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<SubagentIdentity>,
}

impl SubagentRequest {
    pub fn new(task: &TaskSpec, capsule: ContextCapsule, profile: SubagentProfile) -> Self {
        Self {
            task: task.task.id.clone(),
            epoch: task.epoch,
            capsule,
            profile,
            identity: None,
        }
    }

    /// 附加结构化身份；调用方应先 [`SubagentIdentity::validate`]。
    pub fn with_identity(mut self, identity: SubagentIdentity) -> Self {
        self.identity = Some(identity);
        self
    }
}

/// 子 agent 自报的 token 用量明细；旧节点不返回时整体为 `None`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentUsage {
    /// 新输入 token（cache miss）。
    #[serde(default)]
    pub fresh: u64,
    /// 缓存命中输入 token。
    #[serde(default)]
    pub cached: u64,
    /// 输出 token。
    #[serde(default)]
    pub output: u64,
    /// 供应商未返回精确用量。
    #[serde(default)]
    pub estimated: bool,
}

/// 项目技术栈约束：现有栈 + 本次显式授权的例外。
///
/// 默认 `allowed_additions` 为空：子智能体不得自行引入新语言/框架/包管理器。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackPolicy {
    #[serde(default)]
    pub existing: Vec<String>,
    #[serde(default)]
    pub allowed_additions: Vec<String>,
}

/// 子智能体自报的技术栈使用情况。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackReport {
    #[serde(default)]
    pub used: Vec<String>,
    #[serde(default)]
    pub added: Vec<String>,
}

/// 校验子智能体自报的技术栈：`added` 必须是授权集合的子集。
///
/// 用于帧协议子智能体与外部 CLI 子智能体；越权新增直接判协议违约。
pub fn validate_stack(report: &StackReport, policy: &StackPolicy) -> Result<(), Error> {
    // 用到的技术必须落在项目现有栈或显式授权里：否则就是"用新语言但不报新增"的绕过。
    for used in &report.used {
        let allowed = policy.existing.iter().any(|item| item == used)
            || policy.allowed_additions.iter().any(|item| item == used);
        if !allowed {
            return Err(Error::SubagentProtocol {
                message: format!("subagent used tech {used} outside the project stack"),
            });
        }
    }
    for added in &report.added {
        if !policy.allowed_additions.iter().any(|item| item == added) {
            return Err(Error::SubagentProtocol {
                message: format!("subagent added tech {added} without authorization"),
            });
        }
    }
    Ok(())
}

/// 子智能体对主智能体决定的异议。
///
/// 只在"按现在的做法对项目不利"时提出；主智能体必须显式处理（采纳或说明驳回理由），
/// 不能静默丢弃。这是运行时字段，不进 settings。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dissent {
    /// 反对的对象：任务 / 决定 / 方案。
    pub target: String,
    /// 理由：为什么按现在的做法对项目不好。
    pub reason: String,
    /// 更好的做法。
    pub suggestion: String,
}

/// 子 agent 返回的响应帧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentResponse {
    /// 回显请求的任务 ID。
    pub task: String,
    /// 回显请求的 epoch。
    pub epoch: u64,
    /// 子 agent 自报的状态；宿主只信这个字段，不因“收到响应”就当成完成。
    pub status: DelegationStatus,
    /// 结果内容；digest 由它计算。
    #[serde(default)]
    pub content: Vec<u8>,
    /// 实际消耗的 token。
    #[serde(default)]
    pub tokens: u64,
    /// 远端自报的模型名；用于成本折算。旧节点不返回时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 远端自报的 token 明细；旧节点不返回时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SubagentUsage>,
    /// 对主智能体决定的异议；不影响响应有效性，但必须被上层显式处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dissent: Option<Dissent>,
}

impl SubagentResponse {
    /// 响应的 `task + epoch` 必须与请求一致，否则视为协议违约。
    pub fn validate_for(&self, request: &SubagentRequest) -> Result<(), Error> {
        if self.task != request.task || self.epoch != request.epoch {
            return Err(Error::SubagentProtocol {
                message: format!(
                    "response {}@{} does not match request {}@{}",
                    self.task, self.epoch, request.task, request.epoch
                ),
            });
        }
        Ok(())
    }

    /// 转成宿主的稳定结果引用。
    pub fn into_delegation_result(self) -> DelegationResult {
        DelegationResult {
            task: self.task,
            epoch: self.epoch,
            digest: digest_hex(&self.content),
            status: self.status,
            tokens: self.tokens,
        }
    }
}

/// 把值编码成一帧（4 字节大端长度 + JSON）。
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    let payload = serde_json::to_vec(value).map_err(|error| Error::SubagentProtocol {
        message: error.to_string(),
    })?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(Error::SubagentProtocol {
            message: format!("帧 {} 超过 {MAX_FRAME_BYTES}", payload.len()),
        });
    }
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// 从缓冲区头部取一帧；不足一帧返回 `Ok(None)`，成功后把该帧从缓冲区移除。
///
/// 支持粘包与半包：调用方可以持续 `read` 进同一个缓冲区再反复调用。
pub fn decode_frame<T: DeserializeOwned>(buffer: &mut Vec<u8>) -> Result<Option<T>, Error> {
    if buffer.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(Error::SubagentProtocol {
            message: format!("帧 {len} 超过 {MAX_FRAME_BYTES}"),
        });
    }
    if buffer.len() < 4 + len {
        return Ok(None);
    }
    let value = match serde_json::from_slice(&buffer[4..4 + len]) {
        Ok(value) => value,
        Err(error) => {
            // 帧边界已知，坏帧必须消费掉：调用方按文档“持续 read 进同一个缓冲区再
            // 反复调用”，不消费就会永远重解同一帧，缓冲区只涨不退。
            buffer.drain(..4 + len);
            return Err(Error::SubagentProtocol {
                message: error.to_string(),
            });
        }
    };
    buffer.drain(..4 + len);
    Ok(Some(value))
}

/// 没有收到合法响应时，用进程结局决定委派状态。
///
/// - 被信号/超时终止（`None`）→ `Aborted`；
/// - 零退出但没发响应 → `Failed`（协议违约）；
/// - 非零退出 → `Failed`（带退出码）。
pub fn exit_status(exit: Option<i32>) -> DelegationStatus {
    match exit {
        None => DelegationStatus::Aborted,
        Some(0) => DelegationStatus::Failed {
            message: "subagent 退出但没有返回响应".into(),
        },
        Some(code) => DelegationStatus::Failed {
            message: format!("subagent 以状态 {code} 退出"),
        },
    }
}

/// 跨机器执行的端点描述。
///
/// 只做**契约校验**，不做真实网络传输：载荷仍是本模块的帧，宿主决定用什么传输
/// （HTTP POST、长连接、消息队列）。校验的目标是保证“认证 token 不会走明文远程”。
///
/// 宿主侧的最小真实传输在 `trit-host`：`remote_subagent::run_remote_subagent`
/// 把一帧 POST 到 `url`，`remote_serve` / `trit-host remote-echo` 是对应的参考
/// 服务端。节点发现、跨机调度与跨机失败恢复不在契约层范围。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteEndpoint {
    /// 端点地址；必须 `https://`，或 loopback 的 `http://`。
    pub url: String,
    /// 可选 bearer token；空白视为错误。
    #[serde(default)]
    pub auth_token: Option<String>,
    /// 请求超时（秒）；必须大于 0。
    #[serde(default = "default_remote_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_remote_timeout_secs() -> u64 {
    30
}

impl RemoteEndpoint {
    /// 校验端点：远程必须 https；明文 http 只允许 loopback。
    pub fn validate(&self) -> Result<(), Error> {
        if self.url.trim().is_empty() {
            return Err(Error::SubagentProtocol {
                message: "远端 endpoint url 为空".into(),
            });
        }
        if self.timeout_secs == 0 {
            return Err(Error::SubagentProtocol {
                message: "远端 endpoint 超时必须为正数".into(),
            });
        }
        let url = self.url.trim();
        if !url.starts_with("https://") && !is_loopback_http(url) {
            return Err(Error::SubagentProtocol {
                message: format!("远端 endpoint 必须用 https（或回环 http）：{url}"),
            });
        }
        if authority_host(url).is_empty() {
            return Err(Error::SubagentProtocol {
                message: "远端 endpoint 没有 host".into(),
            });
        }
        if self
            .auth_token
            .as_deref()
            .is_some_and(|token| token.trim().is_empty())
        {
            return Err(Error::SubagentProtocol {
                message: "远端鉴权 token 为空".into(),
            });
        }
        Ok(())
    }
}

fn is_loopback_http(url: &str) -> bool {
    url.strip_prefix("http://").is_some()
        && matches!(authority_host(url), "127.0.0.1" | "localhost" | "::1")
}

/// 从 `scheme://authority/path` 里取出 host（处理 IPv6 方括号与 userinfo）。
///
/// URL 的 authority 允许 `user:pass@host:port`；必须丢掉最后一个 `@` 之前的
/// userinfo，否则 `http://localhost:80@evil.example/` 会被误判成 loopback。
fn authority_host(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or("");
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
}
