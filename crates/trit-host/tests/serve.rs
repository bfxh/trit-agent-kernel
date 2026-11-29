//! Serve 准入与路由：loopback 绑定、Host/Origin 检查、bearer 认证与 golden 路由。

use std::net::SocketAddr;

use trit_host::{Route, ServeConfig, ServeHeaders, authorize, route};

fn config() -> ServeConfig {
    ServeConfig {
        bind: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        auth_token: None,
        allowed_origins: Vec::new(),
    }
}

fn headers(host: &str) -> ServeHeaders {
    ServeHeaders {
        host: Some(host.into()),
        origin: None,
        authorization: None,
    }
}

#[test]
fn serve_config_rejects_non_loopback_and_blank_token() {
    let config = config();
    assert!(config.validate().is_ok());

    let mut non_loopback = config.clone();
    non_loopback.bind = "0.0.0.0:8080".parse().unwrap();
    assert_eq!(non_loopback.validate().unwrap_err().status, 403);

    let mut blank = config;
    blank.auth_token = Some("  ".into());
    assert_eq!(blank.validate().unwrap_err().status, 403);
}

#[test]
fn authorize_rejects_foreign_host_and_cross_site_origin() {
    let config = config();
    assert!(authorize(&config, &headers("127.0.0.1:8080")).is_ok());
    assert!(authorize(&config, &headers("localhost:8080")).is_ok());

    let error = authorize(&config, &headers("evil.example.com")).unwrap_err();
    assert_eq!(error.status, 403);

    let mut cross = headers("127.0.0.1:8080");
    cross.origin = Some("https://evil.example.com".into());
    assert_eq!(authorize(&config, &cross).unwrap_err().status, 403);

    let mut same_origin = headers("127.0.0.1:8080");
    same_origin.origin = Some("http://127.0.0.1:8080".into());
    assert!(authorize(&config, &same_origin).is_ok());

    // 白名单里的 origin 允许跨源。
    let mut allowed = config.clone();
    allowed.allowed_origins.push("http://localhost:5173".into());
    let mut from_ui = headers("127.0.0.1:8080");
    from_ui.origin = Some("http://localhost:5173".into());
    assert!(authorize(&allowed, &from_ui).is_ok());
}

#[test]
fn authorize_requires_bearer_token_when_configured() {
    let mut config = config();
    config.auth_token = Some("secret".into());

    assert_eq!(
        authorize(&config, &headers("127.0.0.1:8080"))
            .unwrap_err()
            .status,
        401
    );

    let mut wrong = headers("127.0.0.1:8080");
    wrong.authorization = Some("Bearer nope".into());
    assert_eq!(authorize(&config, &wrong).unwrap_err().status, 401);

    let mut ok = headers("127.0.0.1:8080");
    ok.authorization = Some("Bearer secret".into());
    assert!(authorize(&config, &ok).is_ok());
}

#[test]
fn route_matches_golden_table() {
    assert_eq!(route("GET", "/health").unwrap(), Route::Health);
    assert_eq!(
        route("GET", "/v1/session/status").unwrap(),
        Route::SessionStatus
    );
    assert_eq!(route("POST", "/v1/turn").unwrap(), Route::Turn);
    assert_eq!(route("GET", "/v1/events").unwrap(), Route::Events);

    // 查询串被忽略。
    assert_eq!(route("GET", "/health?probe=1").unwrap(), Route::Health);

    // 已知路径配错方法 → 405。
    assert_eq!(route("GET", "/v1/turn").unwrap_err().status, 405);
    assert_eq!(route("POST", "/health").unwrap_err().status, 405);

    // 未知路径 → 404。
    assert_eq!(route("GET", "/nope").unwrap_err().status, 404);
}

#[test]
fn route_matches_session_api_table() {
    assert_eq!(
        route("GET", "/api/session/s1").unwrap(),
        Route::ApiSession("s1".into())
    );
    assert_eq!(
        route("POST", "/api/session/s1/switch-library").unwrap(),
        Route::ApiSwitchLibrary("s1".into())
    );
    assert_eq!(
        route("POST", "/api/session/s1/review-setting").unwrap(),
        Route::ApiReviewSetting("s1".into())
    );
    assert_eq!(
        route("GET", "/api/session/s1/status-full").unwrap(),
        Route::ApiStatusFull("s1".into())
    );
    assert_eq!(
        route("GET", "/api/session/s1/stream").unwrap(),
        Route::ApiStream("s1".into())
    );
    assert_eq!(route("POST", "/api/chat").unwrap(), Route::ApiChat);

    // 查询串被忽略；会话 ID 原样保留。
    assert_eq!(
        route("GET", "/api/session/Sess-1/status-full?from=0").unwrap(),
        Route::ApiStatusFull("Sess-1".into())
    );
}

#[test]
fn route_binds_session_id_for_frontend_calls() {
    let route = route("GET", "/api/session/s1/stream").unwrap();
    assert_eq!(route.session_id(), Some("s1"));
    assert_eq!(Route::ApiChat.session_id(), None);
    assert_eq!(Route::Health.session_id(), None);
}

#[test]
fn session_api_method_mismatch_is_405() {
    assert_eq!(
        route("GET", "/api/session/s1/switch-library")
            .unwrap_err()
            .status,
        405
    );
    assert_eq!(
        route("POST", "/api/session/s1/status-full")
            .unwrap_err()
            .status,
        405
    );
    assert_eq!(
        route("POST", "/api/session/s1/stream").unwrap_err().status,
        405
    );
    assert_eq!(route("POST", "/api/session/s1").unwrap_err().status, 405);
    assert_eq!(route("GET", "/api/chat").unwrap_err().status, 405);
}

#[test]
fn session_api_unknown_shapes_are_404() {
    // 动作段不认识。
    assert_eq!(
        route("GET", "/api/session/s1/nope").unwrap_err().status,
        404
    );
    // 动作段后面还有多余段。
    assert_eq!(
        route("POST", "/api/session/s1/switch-library/extra")
            .unwrap_err()
            .status,
        404
    );
    // 会话 ID 为空。
    assert_eq!(
        route("POST", "/api/session//switch-library")
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(route("GET", "/api/session/").unwrap_err().status, 404);
}
