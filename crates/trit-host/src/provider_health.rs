//! 模型连接健康状态：纯状态机，不发请求、不读时钟。
//!
//! 自动探测仍由宿主决定；这里只记录成功 / 失败序列，避免把一次 429 或
//! 一次鉴权失败永久当成“可用”。未知状态不等于健康。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    #[default]
    Unknown,
    Healthy,
    Degraded,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionFailureKind {
    Transport,
    RateLimit,
    Auth,
    Quota,
    Server,
    Protocol,
    Unknown,
}

impl ConnectionFailureKind {
    /// 鉴权 / 配额 / 协议错误通常不能靠重试恢复；其余可重试。
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Transport | Self::RateLimit | Self::Server | Self::Unknown
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionFailure {
    pub kind: ConnectionFailureKind,
    pub retryable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionHealthPolicy {
    /// 连续可重试失败达到该次数后进入 Unavailable。
    pub unavailable_after: u32,
}

impl Default for ConnectionHealthPolicy {
    fn default() -> Self {
        Self {
            unavailable_after: 3,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionHealth {
    pub state: ConnectionState,
    pub consecutive_failures: u32,
    pub consecutive_successes: u32,
    pub last_failure: Option<ConnectionFailure>,
}

impl ConnectionHealth {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_success(&mut self) {
        self.state = ConnectionState::Healthy;
        self.consecutive_failures = 0;
        self.consecutive_successes = self.consecutive_successes.saturating_add(1);
        self.last_failure = None;
    }

    pub fn record_failure(&mut self, kind: ConnectionFailureKind, policy: ConnectionHealthPolicy) {
        self.consecutive_successes = 0;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let retryable = kind.is_retryable();
        self.last_failure = Some(ConnectionFailure { kind, retryable });
        self.state = if !retryable || self.consecutive_failures >= policy.unavailable_after.max(1) {
            ConnectionState::Unavailable
        } else {
            ConnectionState::Degraded
        };
    }

    /// 是否还值得发起请求；Unknown 仍然允许探测。
    pub fn is_usable(&self) -> bool {
        !matches!(self.state, ConnectionState::Unavailable)
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetryPolicy {
    /// 总尝试次数（含首次请求）；0/1 表示不重试。
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay_ms: 200,
            max_delay_ms: 5_000,
        }
    }
}

impl RetryPolicy {
    /// 第 `attempt` 次失败后的退避（attempt 从 0 开始，指数退避并封顶）。
    pub fn delay_after(&self, attempt: u32) -> std::time::Duration {
        let capped = self.base_delay_ms.saturating_mul(1u64 << attempt.min(10));
        std::time::Duration::from_millis(capped.min(self.max_delay_ms.max(self.base_delay_ms)))
    }

    pub fn allows_another(&self, attempts_made: u32) -> bool {
        attempts_made < self.max_attempts.max(1)
    }
}

/// 把 HTTP 状态映射成可重试分类；错误体里的 quota 提示归为配额错误。
pub fn classify_http_status(code: u16, body: &str) -> ConnectionFailureKind {
    match code {
        429 => ConnectionFailureKind::RateLimit,
        401 | 403 => ConnectionFailureKind::Auth,
        402 => ConnectionFailureKind::Quota,
        500..=599 => ConnectionFailureKind::Server,
        400..=499 => {
            if body.to_ascii_lowercase().contains("quota") {
                ConnectionFailureKind::Quota
            } else {
                ConnectionFailureKind::Protocol
            }
        }
        _ => ConnectionFailureKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_failures_degrade_then_unavailable() {
        let mut health = ConnectionHealth::new();
        let policy = ConnectionHealthPolicy::default();
        health.record_failure(ConnectionFailureKind::Transport, policy);
        assert_eq!(health.state, ConnectionState::Degraded);
        assert!(health.is_usable());
        health.record_failure(ConnectionFailureKind::RateLimit, policy);
        assert_eq!(health.state, ConnectionState::Degraded);
        health.record_failure(ConnectionFailureKind::Server, policy);
        assert_eq!(health.state, ConnectionState::Unavailable);
        assert!(!health.is_usable());
        assert_eq!(health.consecutive_failures(), 3);
    }

    #[test]
    fn auth_or_quota_failure_is_immediately_unavailable() {
        let mut health = ConnectionHealth::new();
        health.record_failure(
            ConnectionFailureKind::Auth,
            ConnectionHealthPolicy::default(),
        );
        assert_eq!(health.state, ConnectionState::Unavailable);
        assert!(!health.is_usable());
        assert_eq!(
            health.last_failure.unwrap().kind,
            ConnectionFailureKind::Auth
        );
    }

    #[test]
    fn success_clears_failure_streak_and_state() {
        let mut health = ConnectionHealth::new();
        health.record_failure(
            ConnectionFailureKind::Transport,
            ConnectionHealthPolicy::default(),
        );
        health.record_success();
        assert_eq!(health.state, ConnectionState::Healthy);
        assert_eq!(health.consecutive_failures, 0);
        assert_eq!(health.consecutive_successes, 1);
        assert!(health.last_failure.is_none());
        assert!(health.is_usable());
    }

    #[test]
    fn retry_policy_caps_backoff_and_attempts() {
        let policy = RetryPolicy::default();
        assert!(policy.allows_another(0));
        assert!(!policy.allows_another(3));
        assert_eq!(policy.delay_after(0).as_millis(), 200);
        assert_eq!(policy.delay_after(3).as_millis(), 1_600);
        assert_eq!(policy.delay_after(20).as_millis(), 5_000);
        assert_eq!(
            classify_http_status(429, ""),
            ConnectionFailureKind::RateLimit
        );
        assert_eq!(classify_http_status(401, ""), ConnectionFailureKind::Auth);
        assert_eq!(
            classify_http_status(400, "monthly quota exhausted"),
            ConnectionFailureKind::Quota
        );
    }

    #[test]
    fn health_roundtrips_through_json() {
        let mut health = ConnectionHealth::new();
        health.record_failure(
            ConnectionFailureKind::RateLimit,
            ConnectionHealthPolicy::default(),
        );
        let text = serde_json::to_string(&health).unwrap();
        let restored: ConnectionHealth = serde_json::from_str(&text).unwrap();
        assert_eq!(restored, health);
    }
}
