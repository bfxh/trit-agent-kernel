//! 模型/协议目录：把内核支持的 9 种协议变成可列出的机器契约。
//!
//! 这里只描述“协议支持面”，不猜测用户实际配置了哪个模型。凭据是否存在由
//! `OpenAiConfig::from_env_for` 在调用时校验；本目录用于 CLI、适配层和前端
//! 展示稳定的 id、显示名、协议、环境变量与必备条件，避免“有协议但界面没有”。

use serde::Serialize;

use crate::AgentError;
use crate::protocol::Protocol;

/// 一条可展示的模型/协议条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    /// CLI/前端可用的稳定别名，大小写不敏感。
    pub aliases: &'static [&'static str],
    pub provider: &'static str,
    pub protocol: &'static str,
    pub model_env: &'static str,
    pub api_key_env: &'static str,
    pub base_url_env: &'static str,
    pub requires: &'static [&'static str],
    pub modalities: &'static [&'static str],
    pub capabilities: &'static [&'static str],
}

const TEXT: &[&str] = &["text"];
const CHAT_TOOLS: &[&str] = &["chat", "tools", "streaming"];

const SPECS: &[ModelSpec] = &[
    ModelSpec {
        id: "provider.openai-chat",
        display_name: "OpenAI Chat",
        aliases: &["openai", "gpt", "openai-chat"],
        provider: "openai",
        protocol: "openai-chat",
        model_env: "OPENAI_MODEL",
        api_key_env: "OPENAI_API_KEY",
        base_url_env: "OPENAI_BASE_URL",
        requires: &["OPENAI_API_KEY"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
    ModelSpec {
        id: "provider.deepseek-chat",
        display_name: "DeepSeek Chat",
        aliases: &["deepseek", "deepseek-chat"],
        provider: "deepseek",
        protocol: "deepseek-chat",
        model_env: "DEEPSEEK_MODEL",
        api_key_env: "DEEPSEEK_API_KEY",
        base_url_env: "DEEPSEEK_BASE_URL",
        requires: &["DEEPSEEK_API_KEY"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
    ModelSpec {
        id: "provider.dashscope-chat",
        display_name: "阿里百炼 DashScope",
        aliases: &["dashscope", "bailian", "qwen"],
        provider: "dashscope",
        protocol: "dashscope-chat",
        model_env: "DASHSCOPE_MODEL",
        api_key_env: "DASHSCOPE_API_KEY",
        base_url_env: "DASHSCOPE_BASE_URL",
        requires: &["DASHSCOPE_API_KEY"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
    ModelSpec {
        id: "provider.openai-responses",
        display_name: "OpenAI Responses",
        aliases: &["responses", "openai-responses"],
        provider: "openai-responses",
        protocol: "openai-responses",
        model_env: "OPENAI_MODEL",
        api_key_env: "OPENAI_API_KEY",
        base_url_env: "OPENAI_BASE_URL",
        requires: &["OPENAI_API_KEY"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
    ModelSpec {
        id: "provider.azure-openai",
        display_name: "Azure OpenAI",
        aliases: &["azure", "azure-openai"],
        provider: "azure",
        protocol: "azure-openai",
        model_env: "AZURE_OPENAI_MODEL",
        api_key_env: "AZURE_OPENAI_API_KEY",
        base_url_env: "AZURE_OPENAI_BASE_URL",
        requires: &["AZURE_OPENAI_API_KEY", "AZURE_OPENAI_BASE_URL"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
    ModelSpec {
        id: "provider.bedrock-converse",
        display_name: "AWS Bedrock Converse",
        aliases: &["bedrock", "aws-bedrock", "converse"],
        provider: "bedrock",
        protocol: "bedrock-converse",
        model_env: "BEDROCK_MODEL",
        api_key_env: "AWS_BEARER_TOKEN_BEDROCK",
        base_url_env: "BEDROCK_BASE_URL",
        requires: &["BEDROCK_REGION", "BEDROCK_MODEL"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
    ModelSpec {
        id: "provider.vertex-generate-content",
        display_name: "Google Vertex AI",
        aliases: &["vertex", "vertex-ai", "google-vertex"],
        provider: "vertex",
        protocol: "vertex-generate-content",
        model_env: "VERTEX_MODEL",
        api_key_env: "VERTEX_ACCESS_TOKEN",
        base_url_env: "VERTEX_BASE_URL",
        requires: &["VERTEX_PROJECT", "VERTEX_ACCESS_TOKEN"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
    ModelSpec {
        id: "provider.anthropic-messages",
        display_name: "Anthropic Messages",
        aliases: &["anthropic", "claude", "anthropic-messages"],
        provider: "anthropic",
        protocol: "anthropic-messages",
        model_env: "ANTHROPIC_MODEL",
        api_key_env: "ANTHROPIC_API_KEY",
        base_url_env: "ANTHROPIC_BASE_URL",
        requires: &["ANTHROPIC_API_KEY"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
    ModelSpec {
        id: "provider.gemini-generate-content",
        display_name: "Google Gemini",
        aliases: &["gemini", "google-gemini", "gemini-generate-content"],
        provider: "gemini",
        protocol: "gemini-generate-content",
        model_env: "GEMINI_MODEL",
        api_key_env: "GEMINI_API_KEY",
        base_url_env: "GEMINI_BASE_URL",
        requires: &["GEMINI_API_KEY"],
        modalities: TEXT,
        capabilities: CHAT_TOOLS,
    },
];

/// 内置目录：顺序与 `Protocol::ALL` 一致。
pub fn builtin() -> &'static [ModelSpec] {
    SPECS
}

/// 按 id、provider、protocol 或显示名查一条；未知名字 fail-closed。
pub fn find(query: &str) -> Result<&'static ModelSpec, AgentError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(AgentError::Provider("empty model query".into()));
    }
    if let Ok(protocol) = Protocol::parse(query)
        && let Some(spec) = SPECS.iter().find(|spec| spec.protocol == protocol.as_str())
    {
        return Ok(spec);
    }
    SPECS
        .iter()
        .find(|spec| {
            spec.id.eq_ignore_ascii_case(query)
                || spec.provider.eq_ignore_ascii_case(query)
                || spec.protocol.eq_ignore_ascii_case(query)
                || spec.display_name.eq_ignore_ascii_case(query)
                || spec
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(query))
        })
        .ok_or_else(|| {
            AgentError::Provider(format!(
                "unknown model {query:?}; supported ids: {}",
                SPECS
                    .iter()
                    .map(|spec| spec.id)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
}

/// 对每个协议做一次一致性检查：目录里的 protocol 必须能解析成同一个变体。
pub fn protocol_matches_catalog() -> Result<(), AgentError> {
    for spec in SPECS {
        let parsed = Protocol::parse(spec.protocol)?;
        if parsed.as_str() != spec.protocol {
            return Err(AgentError::Provider(format!(
                "catalog protocol {} resolved to {}",
                spec.protocol,
                parsed.as_str()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nine_protocols_are_listed_once() {
        assert_eq!(builtin().len(), 9);
        let mut protocols: Vec<_> = builtin().iter().map(|spec| spec.protocol).collect();
        protocols.sort_unstable();
        protocols.dedup();
        assert_eq!(protocols.len(), 9);
        assert!(protocol_matches_catalog().is_ok());
    }

    #[test]
    fn aliases_resolve() {
        assert_eq!(find("bedrock").unwrap().protocol, "bedrock-converse");
        assert_eq!(
            find("vertex-ai").unwrap().protocol,
            "vertex-generate-content"
        );
        assert_eq!(find("responses").unwrap().protocol, "openai-responses");
        assert_eq!(find("Azure OpenAI").unwrap().provider, "azure");
        assert_eq!(find("gpt").unwrap().id, "provider.openai-chat");
        assert_eq!(find("claude").unwrap().protocol, "anthropic-messages");
        assert!(find("bogus").is_err());
    }
}
