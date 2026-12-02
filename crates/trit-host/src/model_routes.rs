//! 子任务级模型路由。
//!
//! `session-fleet-run` 允许每个子任务使用不同模型，甚至不同 provider。
//! 路由表只描述“任务 -> provider/model”，不持有任何 API key；provider 凭据仍由
//! [`OpenAiConfig::from_env_for`] 从环境读取，避免把密钥写进计划文件。
//!
//! 约束：
//! - 任务 id 必须存在于当前 fleet 计划；未知/空白 id 一律 fail closed。
//! - 每条路由至少指定 `provider` 或 `model` 之一。
//! - 没命中的任务回落到 `default`，再回落到调用方传入的 base config。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::AgentError;
use crate::openai::OpenAiConfig;
use crate::protocol::Protocol;

/// 一个任务的模型覆盖。两个字段都可省略：省略 provider 表示沿用 base provider；
/// 省略 model 表示沿用该 provider 的环境模型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskModelRoute {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl TaskModelRoute {
    pub fn is_empty(&self) -> bool {
        self.provider.is_none() && self.model.is_none()
    }

    /// 把路由应用到 base config。不同 provider 会重新读该 provider 的环境凭据；
    /// 同 provider 只改模型名，复用 base 的 base_url / key / 重试与超时设置。
    pub fn resolve(&self, base: &OpenAiConfig) -> Result<OpenAiConfig, AgentError> {
        let provider = self
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let protocol = match provider {
            Some(provider) => protocol_for_provider(provider)?,
            None => base.protocol,
        };
        let mut config = if protocol == base.protocol {
            base.clone()
        } else {
            let mut config = OpenAiConfig::from_env_for_model(protocol, model)?;
            // `from_env_for` 允许 TRIT_PROTOCOL 覆盖；路由声明的 provider 优先，
            // 否则会把 Anthropic 路由悄悄改成 OpenAI 协议。
            config.protocol = protocol;
            config
        };
        if let Some(model) = model {
            config.model = model.to_owned();
        }
        Ok(config)
    }
}

/// 整个 fleet 的模型路由表。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetModelRoutes {
    /// 所有未显式路由任务的默认覆盖；None 表示完全沿用 base config。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<TaskModelRoute>,
    /// 按任务 id 覆盖。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tasks: BTreeMap<String, TaskModelRoute>,
}

impl FleetModelRoutes {
    pub fn is_empty(&self) -> bool {
        let default_empty = match &self.default {
            Some(route) => route.is_empty(),
            None => true,
        };
        default_empty && self.tasks.is_empty()
    }

    /// 解析 provider 别名。支持模型目录里的 `provider.<id>` 形式，以及
    /// `Protocol::parse` 已覆盖的协议名/厂商别名。
    pub fn validate(&self, task_ids: &[String]) -> Result<(), AgentError> {
        let known: BTreeSet<&str> = task_ids.iter().map(String::as_str).collect();
        if let Some(default) = &self.default {
            validate_route("default", default)?;
        }
        for (task_id, route) in &self.tasks {
            let trimmed = task_id.trim();
            if trimmed.is_empty() {
                return Err(AgentError::SessionState(
                    "model routes: task id must not be empty".into(),
                ));
            }
            if trimmed != task_id {
                return Err(AgentError::SessionState(format!(
                    "model routes: task id {task_id:?} has surrounding whitespace"
                )));
            }
            if !known.contains(task_id.as_str()) {
                return Err(AgentError::SessionState(format!(
                    "model routes: unknown task id {task_id:?}"
                )));
            }
            validate_route(task_id, route)?;
        }
        Ok(())
    }

    /// 为给定任务解析出实际 provider 配置；调用前应先 `validate` 全量任务 id。
    pub fn resolve_for_tasks(
        &self,
        base: &OpenAiConfig,
        task_ids: &[String],
    ) -> Result<BTreeMap<String, OpenAiConfig>, AgentError> {
        let mut resolved = BTreeMap::new();
        for task_id in task_ids {
            let route = self.tasks.get(task_id).or(self.default.as_ref());
            let config = match route {
                Some(route) if !route.is_empty() => route.resolve(base)?,
                _ => base.clone(),
            };
            resolved.insert(task_id.clone(), config);
        }
        Ok(resolved)
    }
}

fn validate_route(label: &str, route: &TaskModelRoute) -> Result<(), AgentError> {
    if route.is_empty() {
        return Err(AgentError::SessionState(format!(
            "model routes: {label} must set provider or model"
        )));
    }
    if let Some(provider) = route.provider.as_deref() {
        if provider.trim().is_empty() {
            return Err(AgentError::SessionState(format!(
                "model routes: {label} provider must not be empty"
            )));
        }
        protocol_for_provider(provider)?;
    }
    if let Some(model) = route.model.as_deref() {
        if model.trim().is_empty() {
            return Err(AgentError::SessionState(format!(
                "model routes: {label} model must not be empty"
            )));
        }
    }
    Ok(())
}

/// provider id / 别名 -> 协议。`provider.openai-chat` 这种模型目录 id 也接受。
pub fn protocol_for_provider(provider: &str) -> Result<Protocol, AgentError> {
    let name = provider.trim();
    if name.is_empty() {
        return Err(AgentError::Provider(
            "model route provider must not be empty".into(),
        ));
    }
    let name = name.strip_prefix("provider.").unwrap_or(name);
    Protocol::parse(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_and_aliases_map_to_protocols() {
        assert_eq!(
            protocol_for_provider("provider.deepseek-chat").expect("deepseek id"),
            Protocol::DeepSeekChat
        );
        assert_eq!(
            protocol_for_provider("provider.anthropic-messages").expect("anthropic id"),
            Protocol::AnthropicMessages
        );
        assert_eq!(
            protocol_for_provider("claude").expect("claude alias"),
            Protocol::AnthropicMessages
        );
        assert!(protocol_for_provider("no-such-provider").is_err());
    }

    #[test]
    fn unknown_task_id_fails_closed() {
        let routes = FleetModelRoutes {
            default: Some(TaskModelRoute {
                provider: None,
                model: Some("gpt-4.1-mini".into()),
            }),
            tasks: BTreeMap::from([(
                "missing-task".to_owned(),
                TaskModelRoute {
                    provider: None,
                    model: Some("gpt-4.1-mini".into()),
                },
            )]),
        };
        let error = routes
            .validate(&["task-a".to_owned()])
            .expect_err("unknown id must fail");
        assert!(error.to_string().contains("unknown task id"));
    }

    #[test]
    fn empty_route_fails_closed() {
        let routes = FleetModelRoutes {
            default: Some(TaskModelRoute::default()),
            tasks: BTreeMap::new(),
        };
        let error = routes
            .validate(&["task-a".to_owned()])
            .expect_err("empty route must fail");
        assert!(error.to_string().contains("must set provider or model"));
    }

    #[test]
    fn model_only_route_keeps_base_transport_and_default_falls_through() {
        let base = OpenAiConfig::new("https://api.openai.com/v1", "test-key", "strong-model");
        let routes = FleetModelRoutes {
            default: Some(TaskModelRoute {
                provider: None,
                model: Some("weak-default".into()),
            }),
            tasks: BTreeMap::from([(
                "task-a".to_owned(),
                TaskModelRoute {
                    provider: None,
                    model: Some("weak-a".into()),
                },
            )]),
        };
        let resolved = routes
            .resolve_for_tasks(&base, &["task-a".to_owned(), "task-b".to_owned()])
            .expect("resolve routes");
        assert_eq!(resolved["task-a"].model, "weak-a");
        assert_eq!(resolved["task-b"].model, "weak-default");
        assert_eq!(resolved["task-a"].base_url, base.base_url);
        assert_eq!(resolved["task-a"].protocol, base.protocol);
    }

    #[test]
    fn json_shape_is_stable() {
        let text = r#"{
          "default": {"model": "deepseek-chat"},
          "tasks": {
            "task-a": {"provider": "provider.openai-chat", "model": "gpt-4.1-mini"}
          }
        }"#;
        let routes: FleetModelRoutes = serde_json::from_str(text).expect("parse routes");
        assert_eq!(routes.tasks.len(), 1);
        assert_eq!(
            routes.tasks["task-a"].provider.as_deref(),
            Some("provider.openai-chat")
        );
    }
}
