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
fn authorize_rejects_host_with_smuggled_port_suffix() {
    let config = config();
    // 端口后面夹带域名，不能被当成 loopback。
    assert_eq!(
        authorize(&config, &headers("127.0.0.1:8787.evil.com"))
            .unwrap_err()
            .status,
        403
    );
    assert_eq!(
        authorize(&config, &headers("127.0.0.1:abc"))
            .unwrap_err()
            .status,
        403
    );
    // IPv6 loopback 正常放行。
    assert!(authorize(&config, &headers("[::1]:8080")).is_ok());
    assert!(authorize(&config, &headers("[::1]")).is_ok());
}

#[test]
fn authorize_rejects_cross_port_scheme_and_dirty_origins() {
    let config = config();

    // 同 host 不同端口不是同源。
    let mut cross_port = headers("127.0.0.1:8080");
    cross_port.origin = Some("http://127.0.0.1:5173".into());
    assert_eq!(authorize(&config, &cross_port).unwrap_err().status, 403);

    // 本服务只跑明文 HTTP，https 来源必须进白名单。
    let mut https_origin = headers("127.0.0.1:8080");
    https_origin.origin = Some("https://127.0.0.1:8080".into());
    assert_eq!(authorize(&config, &https_origin).unwrap_err().status, 403);

    // 裸 CR 混进 Origin 会被拒绝，避免回显进响应头。
    let mut control = headers("127.0.0.1:8080");
    control.origin = Some("http://127.0.0.1:8080\rX-Injected: 1".into());
    assert_eq!(authorize(&config, &control).unwrap_err().status, 403);

    // userinfo 伪装成 loopback。
    let mut userinfo = headers("127.0.0.1:8080");
    userinfo.origin = Some("http://evil@127.0.0.1:8080".into());
    assert_eq!(authorize(&config, &userinfo).unwrap_err().status, 403);

    // 非 http(s) scheme。
    let mut file_origin = headers("127.0.0.1:8080");
    file_origin.origin = Some("file://127.0.0.1".into());
    assert_eq!(authorize(&config, &file_origin).unwrap_err().status, 403);
}

#[test]
fn bearer_scheme_is_case_insensitive_and_value_exact() {
    let mut config = config();
    config.auth_token = Some("secret".into());

    let mut lower = headers("127.0.0.1:8080");
    lower.authorization = Some("bearer secret".into());
    assert!(authorize(&config, &lower).is_ok());

    let mut padded = headers("127.0.0.1:8080");
    padded.authorization = Some("Bearer  secret  ".into());
    assert!(authorize(&config, &padded).is_ok());

    let mut extra = headers("127.0.0.1:8080");
    extra.authorization = Some("Bearer secret extra".into());
    assert_eq!(authorize(&config, &extra).unwrap_err().status, 401);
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
    assert_eq!(route("POST", "/api/session").unwrap(), Route::CreateSession);
    assert_eq!(route("GET", "/api/session").unwrap_err().status, 405);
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
