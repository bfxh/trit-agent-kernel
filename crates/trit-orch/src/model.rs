use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use trit_belnap::B4;

use crate::error::add_tokens;
use crate::{
    AdmissionObligation, Effect, EffectSpec, Error, EvidenceRails, EvidenceSpec, Resources, Task,
    Ternary,
};

/// 任务未声明工作区时使用的逻辑标识。
pub const DEFAULT_WORKSPACE: &str = "default";

fn default_workspace() -> String {
    DEFAULT_WORKSPACE.to_string()
}

fn is_default_workspace(value: &str) -> bool {
    value == DEFAULT_WORKSPACE
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// 一个任务的完整定义。`epoch` 是该定义自己的版本号：补丁替换定义时递增，
/// 旧 epoch 的执行与验收结果因此自动失效，与全局计划 revision 解耦。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub task: Task,
    /// 这个任务所属的逻辑工作区；默认 `default`。
    ///
    /// `writes` 里的相对路径只在同一个 workspace 内比较：不同 workspace 的
    /// 同名路径互不冲突。`Plan::new` 会去掉标签首尾空白，空标签归一到默认。
    /// 内置 `HeadlessFleetRunner` 只绑定一个 workspace root，遇到不同标签会
    /// fail closed；多 workspace 需要自定义 `FleetJob` 按标签路由 root。
    #[serde(
        default = "default_workspace",
        skip_serializing_if = "is_default_workspace"
    )]
    pub workspace: String,
    /// 这个任务为哪些判定生产证据；当前按目标任务 ID 引用。
    #[serde(default)]
    pub resolves: Vec<String>,
    /// 生成的任务至少要交付的断言数；默认 0 表示未声明规格。
    #[serde(default)]
    pub produces: EvidenceSpec,
    /// 这个任务会产生的副作用；空表示沿用任务 ID 作为唯一操作。
    #[serde(default)]
    pub effects: Vec<EffectSpec>,
    /// 这个任务会写的工作区相对路径；空表示**不写任何文件**。
    ///
    /// 构造 `Plan` 时会把路径归一化，并拒绝绝对路径、`..`、空段和 glob
    /// （`*` / `?` / `[`）：计划层只比较字面路径/子树，不能把 `**` 当成写集。
    /// 同时拒绝两个**同一 workspace 内可并发**任务
    /// 写同一路径或重叠子树（`out` 与 `out/file`）的组合；有依赖先后关系的任务
    /// 可以写重叠范围，不同 workspace 的同名路径不互相比较。非空写集在宿主
    /// `HeadlessFleetRunner` 里还会转成工具层 `WriteClaim`：任务只能写声明过的
    /// 路径/子树，`bash` 与 `move_path` 同样受检；空写集默认收紧为只读，不再
    /// 沿用 workspace 级写权限。确实需要写整个 workspace 的任务必须显式设置
    /// [`TaskSpec::allow_workspace_writes`]。自定义 `FleetJob` 需要自行执行同等
    /// 约束。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<String>,
    /// 显式允许该任务写整个 workspace。
    ///
    /// 这是对“空写集 = 只读”的唯一逃生门，仅用于无法预先枚举产物的构建/生成
    /// 任务；设置后该任务与同一 workspace 内任何其他可写任务都判写冲突，除非
    /// 两者有真实先后依赖。默认 `false`，不能让空写集静默退回 workspace 级权限。
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_workspace_writes: bool,
    /// 这个任务承诺交付的输出格式与大小；`None` 表示未声明。
    ///
    /// 计划层只声明契约，宿主在任务完成后、写入 handoff 前校验；校验失败按
    /// `Semantic` 失败处理，产出不会交给下游。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputContract>,
    /// 面向执行智能体的引导；不参与准入判定。
    #[serde(default)]
    pub guidance: TaskGuidance,
    pub requirements: Resources,
    pub max_tokens: u64,
    #[serde(default)]
    pub epoch: u64,
}

/// 任务输出格式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    /// 任意非空文本；大小仍受 `max_bytes` 限制。
    #[default]
    Text,
    /// 必须是单个合法 JSON 值；不接受前后缀说明文字。
    Json,
}

/// 任务声明的输出契约：描述宿主能机械核验的结构与存在性边界。
///
/// 它不是完整的语义验收：JSON 合法只证明可解析，必填字段只证明存在；内容是否
/// 正确仍由断言和完成闸门负责。但“字段/章节缺失”属于可机械否决的硬缺口，不能
/// 只看 JSON 语法。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputContract {
    #[serde(default)]
    pub format: OutputFormat,
    /// 字节上限；0 表示不限制大小。
    #[serde(default)]
    pub max_bytes: usize,
    /// `Json` 格式必填的顶层字段；空表示不检查。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_json_keys: Vec<String>,
    /// `Text` 格式必含的 Markdown 标题（`#` 后的文字，逐行精确匹配）；空表示不检查。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_text_sections: Vec<String>,
}

impl OutputContract {
    /// 按声明的格式、大小与必填清单校验产出；错误文本会进入 `Semantic` 失败记录。
    pub fn validate(&self, content: &[u8]) -> Result<(), String> {
        if content.is_empty() {
            return Err("输出为空".into());
        }
        if self.max_bytes > 0 && content.len() > self.max_bytes {
            return Err(format!(
                "输出 {} 字节，超过上限 {} 字节",
                content.len(),
                self.max_bytes
            ));
        }
        match self.format {
            OutputFormat::Json => {
                let value = serde_json::from_slice::<serde_json::Value>(content)
                    .map_err(|error| format!("输出不是合法 JSON: {error}"))?;
                if !self.required_json_keys.is_empty() {
                    let object = value
                        .as_object()
                        .ok_or_else(|| "输出 JSON 不是对象，无法检查必填字段".to_string())?;
                    for raw in &self.required_json_keys {
                        let key = raw.trim();
                        if key.is_empty() {
                            return Err("输出契约包含空 JSON 字段名".into());
                        }
                        if !object.contains_key(key) {
                            return Err(format!("输出缺少必填 JSON 字段: {key}"));
                        }
                    }
                }
            }
            OutputFormat::Text => {
                if !self.required_text_sections.is_empty() {
                    let text = std::str::from_utf8(content)
                        .map_err(|_| "输出不是 UTF-8 文本".to_string())?;
                    for raw in &self.required_text_sections {
                        let section = raw.trim();
                        if section.is_empty() {
                            return Err("输出契约包含空文本章节名".into());
                        }
                        if !text_has_section(text, section) {
                            return Err(format!("输出缺少必含章节: {section}"));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// 只认 Markdown ATX 标题：去掉行首 `#` 与空白后，与声明章节逐字相等。
///
/// 代码围栏（``` / ~~~）内的 `# 结论` 只是代码内容，不是章节；缩进 4 空格
/// 或 tab 的 Markdown 代码块同样跳过。否则模型可以把不存在的章节写进围栏
/// 来通过输出契约。
fn text_has_section(content: &str, section: &str) -> bool {
    let mut fence: Option<char> = None;
    for line in content.lines() {
        let trimmed = line.trim();
        match fence {
            Some(marker) => {
                // 只有同一种围栏字符才能关闭；``` 里的 ~~~ 仍是代码内容。
                if trimmed.starts_with(marker) {
                    fence = None;
                }
                continue;
            }
            None if trimmed.starts_with("```") => {
                fence = Some('`');
                continue;
            }
            None if trimmed.starts_with("~~~") => {
                fence = Some('~');
                continue;
            }
            None => {}
        }
        if line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        if trimmed.starts_with('#') && trimmed.trim_start_matches('#').trim() == section {
            return true;
        }
    }
    false
}

/// 任务引导契约：给执行智能体的目标、硬约束与停止条件。
///
/// 只描述意图与边界，不是新的准入条件；准入仍由依赖、授权、资源、新鲜度、
/// claim、效果门决定。空字段表示由宿主自行解释。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskGuidance {
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub stop_when: Vec<String>,
}

impl TaskSpec {
    /// 归一化后的 workspace 标签：去首尾空白，空值落到 [`DEFAULT_WORKSPACE`]。
    pub fn workspace_label(&self) -> &str {
        let trimmed = self.workspace.trim();
        if trimmed.is_empty() {
            DEFAULT_WORKSPACE
        } else {
            trimmed
        }
    }
}

impl Default for TaskSpec {
    fn default() -> Self {
        Self {
            task: Task {
                id: String::new(),
                duration: 0,
                priority: 0,
                deps: Vec::new(),
            },
            workspace: DEFAULT_WORKSPACE.to_string(),
            resolves: Vec::new(),
            produces: EvidenceSpec::default(),
            effects: Vec::new(),
            writes: Vec::new(),
            allow_workspace_writes: false,
            output: None,
            guidance: TaskGuidance::default(),
            requirements: Resources::default(),
            max_tokens: 0,
            epoch: 0,
        }
    }
}

/// 一次有限资源的准入上限。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub workers: usize,
    pub capacity: Resources,
    pub tokens: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionPressure {
    #[default]
    Normal,
    /// 低 cache 命中：同一优先级内优先选择 token 成本更低的任务。
    LowCacheHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Pending,
    InFlight,
    Settled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckResult {
    Passed,
    Refuted,
    Inconclusive,
    /// 多个来源对同一命题给出相反结论；这是冲突，不是“证据不足”。
    Conflicted,
}

/// 单条证据折算出的四值判定（Belnap 形状）。
///
/// `Neither` 对应“没有可用证据”，`Conflicted` 对应“支持和反对都有”。
/// 两者都不能解锁下游，但出口不同：前者补证，后者裁决。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceVerdict {
    Neither,
    Proved,
    Refuted,
    Conflicted,
}

impl EvidenceVerdict {
    pub const fn value(self) -> Ternary {
        match self {
            Self::Proved => Ternary::True,
            Self::Refuted => Ternary::False,
            Self::Neither | Self::Conflicted => Ternary::Unknown,
        }
    }

    pub const fn is_conflicted(self) -> bool {
        matches!(self, Self::Conflicted)
    }

    /// 映射到 Belnap 四值：`Proved→T`、`Refuted→F`、`Neither→N`、`Conflicted→B`。
    ///
    /// `B` 与 `N` 在 [`Self::value`] 下都会折成 `Unknown`；需要区分
    /// “证据不足”和“证据冲突”的调用方必须走这里，不能只看三值。
    pub const fn to_b4(self) -> B4 {
        match self {
            Self::Proved => B4::T,
            Self::Refuted => B4::F,
            Self::Neither => B4::N,
            Self::Conflicted => B4::B,
        }
    }

    /// 从 Belnap 四值还原证据判定；`B` 保持为 `Conflicted`，不会降成 `Neither`。
    pub const fn from_b4(value: B4) -> Self {
        match value {
            B4::T => Self::Proved,
            B4::F => Self::Refuted,
            B4::N => Self::Neither,
            B4::B => Self::Conflicted,
        }
    }
}

impl From<B4> for EvidenceVerdict {
    fn from(value: B4) -> Self {
        Self::from_b4(value)
    }
}

/// 验收报告。`epoch` 是验收针对的任务定义版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    pub epoch: u64,
    pub checks: u32,
    pub result: CheckResult,
}

impl CheckReport {
    /// 把报告折算成四值判定；冲突必须保持为 `Conflicted`，不能压成 `Neither`。
    pub fn judgment(&self, expected_epoch: u64) -> EvidenceVerdict {
        if self.checks == 0 || self.epoch != expected_epoch {
            return EvidenceVerdict::Neither;
        }
        match self.result {
            CheckResult::Passed => EvidenceVerdict::Proved,
            CheckResult::Refuted => EvidenceVerdict::Refuted,
            CheckResult::Inconclusive => EvidenceVerdict::Neither,
            CheckResult::Conflicted => EvidenceVerdict::Conflicted,
        }
    }

    /// 只有「报告针对当前 epoch、至少跑过一条断言、结果确定」才算数。
    /// 冲突按 `Unknown` 返回，保留给需要三值口径的旧调用。
    pub fn verdict(&self, expected_epoch: u64) -> Ternary {
        self.judgment(expected_epoch).value()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub fresh: u64,
    pub cached: u64,
    pub output: u64,
    /// 供应商未返回精确用量时为 true；预算与指标不得把它当精确值。
    #[serde(default)]
    pub estimated: bool,
}

impl TokenUsage {
    pub const fn is_exact(&self) -> bool {
        !self.estimated
    }

    pub fn total(&self) -> Result<u64, Error> {
        self.total_for(None)
    }

    pub(crate) fn total_for(&self, task: Option<&str>) -> Result<u64, Error> {
        add_tokens(
            add_tokens(self.fresh, self.cached, task)?,
            self.output,
            task,
        )
    }

    pub(crate) fn checked_add(self, other: Self, task: &str) -> Result<Self, Error> {
        Ok(Self {
            fresh: add_tokens(self.fresh, other.fresh, Some(task))?,
            cached: add_tokens(self.cached, other.cached, Some(task))?,
            output: add_tokens(self.output, other.output, Some(task))?,
            estimated: self.estimated || other.estimated,
        })
    }
}

/// 某个任务在快照中的状态。`epoch` 是这次执行所依据的任务定义版本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub phase: Phase,
    #[serde(default)]
    pub epoch: u64,
    pub authorization: Ternary,
    pub freshness: Ternary,
    pub evidence: Option<CheckReport>,
    /// 多源双轨证据；非空时优先于单条 `evidence`。
    #[serde(default)]
    pub evidence_rails: EvidenceRails,
    pub usage: TokenUsage,
}

impl Default for Observation {
    fn default() -> Self {
        Self {
            phase: Phase::Pending,
            epoch: 0,
            authorization: Ternary::Unknown,
            freshness: Ternary::Unknown,
            evidence: None,
            evidence_rails: EvidenceRails::default(),
            usage: TokenUsage::default(),
        }
    }
}

impl Observation {
    /// 多源双轨优先；没有 rails 时回退到单条 `evidence`。
    pub fn judgment(&self, expected_epoch: u64) -> EvidenceVerdict {
        if !self.evidence_rails.is_empty() {
            return self.evidence_rails.judgment(expected_epoch);
        }
        self.evidence
            .as_ref()
            .map_or(EvidenceVerdict::Neither, |report| {
                report.judgment(expected_epoch)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: u64,
    pub observations: BTreeMap<String, Observation>,
}

/// 一次计划补丁：以某个 revision 为基线，增删改任务定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanPatch {
    pub base_revision: u64,
    #[serde(default)]
    pub add: Vec<TaskSpec>,
    #[serde(default)]
    pub remove: Vec<String>,
    #[serde(default)]
    pub replace: Vec<TaskSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockReason {
    Dependency {
        task: String,
        required: Ternary,
        verdict: Ternary,
    },
    Authorization {
        verdict: Ternary,
    },
    Freshness {
        verdict: Ternary,
    },
    /// 路径认领门的结果。
    Claim {
        verdict: Ternary,
    },
    /// 效果台账里这个任务的操作可能已发生，或已经发生。
    Effect {
        state: Effect,
    },
    /// 某份证据同时包含支持与反对（Belnap B），需要裁决。
    ///
    /// `task` 指向证据冲突的那个任务：既可能是本任务依赖的前置任务，
    /// 也可能是已结算任务自己的证据。
    Conflict {
        task: String,
    },
    ResourceCapacity {
        requirements: Resources,
        capacity: Resources,
    },
    Resources {
        requirements: Resources,
        available: Resources,
    },
    Workers {
        occupied: usize,
        limit: usize,
    },
    TokenCapacity {
        required: u64,
        limit: u64,
    },
    Tokens {
        required: u64,
        available: u64,
    },
    InFlight,
    Settled,
    /// 已完成，但结果属于旧 epoch；定义已换，可重新派发。
    Superseded {
        run_epoch: u64,
        task_epoch: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub task: String,
    pub admission: Ternary,
    pub reasons: Vec<BlockReason>,
    /// `Unknown` 准入的最小补证动作；`False`/`True` 与状态类决定为空。
    #[serde(default)]
    pub obligations: Vec<AdmissionObligation>,
    /// 这次选批为该任务预留的执行 token；未选中为 0。
    #[serde(default)]
    pub granted_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub revision: u64,
    pub selected: Vec<String>,
    pub decisions: Vec<Decision>,
    pub observed_tokens: TokenUsage,
    pub reserved_tokens: u64,
    pub reserved_resources: Resources,
    pub occupied_workers: usize,
}
