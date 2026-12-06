//! 工具执行策略：把显式技能声明的 `tools` / `read_only` 与 hook 求值叠在工具外层。
//!
//! 包装顺序（从外到内）：`PolicyTools` → `HookTools` → `ToolWhitelist` → `ReadOnlyTools` → 内层工具。
//! 运行时策略先看到原始请求；hook 其次；技能白名单与只读限制只影响实际执行。

use std::sync::Arc;

use trit_policy::Policy;

use crate::extensions::HookRegistry;
use crate::hook_tools::HookTools;
use crate::permissions::{
    PermissionGate, PermissionPolicy, TerminalApprover, ToolWhitelist, WriteClaim,
};
use crate::separation::ReadOnlyTools;
use crate::{ToolExecutor, ToolSpec};

/// 一次运行的工具策略；默认值表示不包装、不过滤。
#[derive(Debug, Clone)]
pub struct ToolPolicy {
    /// `pre_tool` / `post_tool` / turn 边界求值；`None` 表示不启用 hook。
    pub hooks: Option<HookRegistry>,
    /// 非空时只允许这些工具执行。
    pub allowed_tools: Vec<String>,
    /// 有技能显式声明 `tools: ["*"]`，白名单层因此不生效。
    ///
    /// 只用于把「技能主动要了完整工具面」与「没有加载任何技能」区分开：
    /// 两者 `allowed_tools` 都是空，但前者在 `is_unrestricted()` 里算受限路径。
    pub skills_unrestricted: bool,
    /// 只允许只读工具执行；即使外层给了写权限也会被拒绝。
    pub read_only: bool,
    /// 三值运行时策略；`None` 表示不启用，保持旧路径逐字节不变。
    pub runtime_policy: Option<Arc<Policy>>,
    /// 逐调用审批策略；默认 auto，保持既有 allow-write 行为。
    pub permission: PermissionPolicy,
}

impl Default for ToolPolicy {
    fn default() -> Self {
        Self {
            hooks: None,
            allowed_tools: Vec::new(),
            skills_unrestricted: false,
            read_only: false,
            runtime_policy: None,
            permission: PermissionPolicy::new(crate::permissions::PermissionMode::Auto),
        }
    }
}

impl ToolPolicy {
    /// 是否有任何限制；没有时调用方可以省掉一层装箱。
    pub fn is_unrestricted(&self) -> bool {
        self.hooks.is_none()
            && self.allowed_tools.is_empty()
            && !self.skills_unrestricted
            && !self.read_only
            && self.runtime_policy.is_none()
            && self.permission.mode == crate::permissions::PermissionMode::Auto
            && self.permission.rules.is_empty()
    }

    /// 把策略包到工具执行器外层。
    pub fn apply(&self, tools: Box<dyn ToolExecutor>) -> Box<dyn ToolExecutor> {
        self.apply_with_context(tools, "*", None)
    }

    /// 带 turn task 与 write claim 的包装；策略事实需要它们。
    pub fn apply_with_context(
        &self,
        tools: Box<dyn ToolExecutor>,
        task: &str,
        claim: Option<WriteClaim>,
    ) -> Box<dyn ToolExecutor> {
        let mut tools = tools;
        let mut gate = PermissionGate::new(tools, self.permission.clone());
        if self.permission.mode == crate::permissions::PermissionMode::Ask {
            gate = gate.with_approver(TerminalApprover);
        }
        tools = Box::new(gate);
        if self.read_only {
            tools = Box::new(ReadOnlyTools::new(tools));
        }
        if !self.allowed_tools.is_empty() {
            tools = Box::new(ToolWhitelist::new(tools, self.allowed_tools.clone()));
        }
        if let Some(registry) = self.hooks.as_ref() {
            tools = Box::new(HookTools::new(tools, registry.clone()));
        }
        // 策略必须是最外层：它要看到未经白名单/只读层改写的原始请求，
        // 并且这样宿主才能通过 `drain_session_events` 拿到证书。
        if let Some(policy) = self.runtime_policy.as_ref() {
            tools = Box::new(
                crate::runtime_policy::PolicyTools::new(tools, Arc::clone(policy))
                    .with_task(task)
                    .with_claim(claim),
            );
        }
        tools
    }

    /// 按技能白名单过滤模型看到的工具目录；空白名单表示不过滤。
    pub fn filter_catalog(&self, catalog: Vec<ToolSpec>) -> Vec<ToolSpec> {
        if self.allowed_tools.is_empty() {
            return catalog;
        }
        catalog
            .into_iter()
            .filter(|spec| self.allowed_tools.iter().any(|name| name == &spec.name))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::HookSpec;
    use crate::{AgentError, ToolOutcome, ToolRequest};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct Probe {
        calls: Arc<AtomicUsize>,
    }

    impl ToolExecutor for Probe {
        fn execute(&mut self, request: &ToolRequest) -> Result<ToolOutcome, AgentError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutcome {
                call_id: request.call_id.clone(),
                tool: request.tool.clone(),
                passed: true,
                output: "ok".into(),
                ..ToolOutcome::default()
            })
        }
    }

    fn request(tool: &str, read_only: bool) -> ToolRequest {
        ToolRequest {
            call_id: "c1".into(),
            tool: tool.into(),
            read_only,
            ..ToolRequest::default()
        }
    }

    #[test]
    fn whitelist_blocks_calls_and_filters_catalog() {
        let calls = Arc::new(AtomicUsize::new(0));
        let policy = ToolPolicy {
            allowed_tools: vec!["read_file".into()],
            ..ToolPolicy::default()
        };
        let mut tools = policy.apply(Box::new(Probe {
            calls: Arc::clone(&calls),
        }));
        let outcome = tools.execute(&request("write_file", false)).unwrap();
        assert!(!outcome.passed);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        tools.execute(&request("read_file", true)).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let catalog = policy.filter_catalog(crate::default_tools());
        assert!(
            catalog.iter().all(|spec| spec.name == "read_file"),
            "{:?}",
            catalog.iter().map(|spec| &spec.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn read_only_blocks_writes_even_when_inner_allows_them() {
        let calls = Arc::new(AtomicUsize::new(0));
        let policy = ToolPolicy {
            read_only: true,
            ..ToolPolicy::default()
        };
        let mut tools = policy.apply(Box::new(Probe {
            calls: Arc::clone(&calls),
        }));
        let error = tools.execute(&request("write_file", false)).unwrap_err();
        assert!(matches!(error, AgentError::ToolDenied { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        tools.execute(&request("read_file", true)).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn hooks_are_outermost_and_can_deny_before_whitelist() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut registry = HookRegistry::new();
        registry
            .register(HookSpec {
                name: "guard".into(),
                event: crate::HookEvent::PreTool,
                matcher: "write_*".into(),
                invalidate_on: Vec::new(),
                action: "deny: locked".into(),
            })
            .unwrap();
        let policy = ToolPolicy {
            hooks: Some(registry),
            allowed_tools: vec!["write_file".into()],
            ..ToolPolicy::default()
        };
        let mut tools = policy.apply(Box::new(Probe {
            calls: Arc::clone(&calls),
        }));
        let error = tools.execute(&request("write_file", false)).unwrap_err();
        assert!(matches!(error, AgentError::ToolDenied { .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
