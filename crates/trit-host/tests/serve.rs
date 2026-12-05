//! Serve 准入与路由：loopback 绑定、Host/Origin 检查、bearer 认证与 golden 路由。

use std::net::SocketAddr;

use trit_host::{Route, ServeConfig, ServeError, ServeHeaders, authorize, route};

fn config() -> ServeConfig {
    ServeConfig {
        bind: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        auth_token: None,
        allowed_origins: Vec::new(),
        allow_unauthenticated: true,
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
fn serve_config_requires_a_token_unless_unauthenticated_is_explicit() {
    let mut guarded = config();
    guarded.allow_unauthenticated = false;
    let error = guarded.validate().unwrap_err();
    assert_eq!(error.status, 403);
    assert!(error.message.contains("token"), "{error:?}");
    // 请求层同样拒绝：没有 token 又没有显式放弃鉴权时，一个请求都进不来。
    assert_eq!(
        authorize(&guarded, &headers("127.0.0.1:8080"))
            .unwrap_err()
            .status,
        403
    );

    guarded.auth_token = Some("secret".into());
    assert!(guarded.validate().is_ok());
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

#[test]
fn loopback_variants_are_accepted_but_routable_addresses_are_not() {
    for bind in ["127.0.0.1:0", "127.0.0.2:8080", "[::1]:0"] {
        let mut config = config();
        config.bind = bind.parse::<SocketAddr>().unwrap();
        assert!(config.validate().is_ok(), "{bind}");
    }
    for bind in ["192.168.1.10:0", "10.0.0.1:80", "[2001:db8::1]:0"] {
        let mut config = config();
        config.bind = bind.parse::<SocketAddr>().unwrap();
        assert_eq!(config.validate().unwrap_err().status, 403, "{bind}");
    }
}

#[test]
fn missing_or_blank_host_is_rejected() {
    let config = config();
    let error = authorize(&config, &ServeHeaders::default()).unwrap_err();
    assert_eq!(error.status, 400);
    assert_eq!(error.code, "bad_request");

    let mut blank = headers("");
    assert_eq!(authorize(&config, &blank).unwrap_err().status, 403);
    blank.host = Some("   ".into());
    assert_eq!(authorize(&config, &blank).unwrap_err().status, 403);
}

#[test]
fn host_names_are_compared_case_insensitively() {
    let config = config();
    assert!(authorize(&config, &headers("LOCALHOST:8080")).is_ok());
    assert!(authorize(&config, &headers("LocalHost")).is_ok());
    assert!(authorize(&config, &headers("127.0.0.1")).is_ok());
    assert!(authorize(&config, &headers("127.0.0.1:0")).is_ok());
}

#[test]
fn allowed_origin_hosts_also_allow_the_host_header() {
    let mut config = config();
    config
        .allowed_origins
        .push("http://dev.example:5173".into());
    // 只看 host 名，不看端口。
    assert!(authorize(&config, &headers("dev.example:8080")).is_ok());
    assert!(authorize(&config, &headers("dev.example")).is_ok());
    // 名字不同仍然拒绝。
    assert_eq!(
        authorize(&config, &headers("dev.example.evil:8080"))
            .unwrap_err()
            .status,
        403
    );
}

#[test]
fn trailing_dot_host_is_not_loopback() {
    let config = config();
    assert_eq!(
        authorize(&config, &headers("localhost.:8080"))
            .unwrap_err()
            .status,
        403
    );
}

#[test]
fn null_empty_and_oversized_origins_are_rejected() {
    let config = config();
    for origin in [
        "null",
        "NULL",
        "",
        "   ",
        "http://127.0.0.1:8080\r\nX-Injected: 1",
        "http://127.0.0.1:8080\\evil",
        "ftp://127.0.0.1:8080",
        "http://",
    ] {
        let mut with_origin = headers("127.0.0.1:8080");
        with_origin.origin = Some(origin.into());
        let result = authorize(&config, &with_origin);
        assert!(result.is_err(), "{origin:?} must be rejected");
        assert_eq!(result.unwrap_err().status, 403, "{origin:?}");
    }

    let long = format!("http://127.0.0.1:8080/{}", "a".repeat(300));
    let mut big = headers("127.0.0.1:8080");
    big.origin = Some(long);
    assert_eq!(authorize(&config, &big).unwrap_err().status, 403);
}

#[test]
fn same_origin_tolerates_a_trailing_slash_and_path() {
    let config = config();
    for origin in [
        "http://127.0.0.1:8080/",
        "http://127.0.0.1:8080/app",
        "HTTP://127.0.0.1:8080",
    ] {
        let mut request = headers("127.0.0.1:8080");
        request.origin = Some(origin.into());
        assert!(
            authorize(&config, &request).is_ok(),
            "{origin:?} is same-origin"
        );
    }
}

#[test]
fn default_ports_are_compared_by_protocol_default() {
    let config = config();
    // Host 没写端口按 80 算，与 `http://...:80` 同源。
    let mut default_port = headers("127.0.0.1");
    default_port.origin = Some("http://127.0.0.1:80".into());
    assert!(authorize(&config, &default_port).is_ok());

    // 显式 8080 与隐式 80 不同源。
    let mut mismatch = headers("127.0.0.1:8080");
    mismatch.origin = Some("http://127.0.0.1:80".into());
    assert_eq!(authorize(&config, &mismatch).unwrap_err().status, 403);

    // 反向也一样。
    let mut implicit = headers("127.0.0.1");
    implicit.origin = Some("http://127.0.0.1:8080".into());
    assert_eq!(authorize(&config, &implicit).unwrap_err().status, 403);
}

#[test]
fn allowlist_entries_match_case_and_optional_trailing_slash() {
    let mut config = config();
    config.allowed_origins.push("HTTP://LOCALHOST:5173/".into());
    let mut request = headers("127.0.0.1:8080");
    request.origin = Some("http://localhost:5173".into());
    assert!(authorize(&config, &request).is_ok());

    // 请求侧 origin 不做斜杠归一化：浏览器不会发这种值。
    request.origin = Some("http://localhost:5173/".into());
    assert_eq!(authorize(&config, &request).unwrap_err().status, 403);

    request.origin = Some("http://localhost:5174".into());
    assert_eq!(authorize(&config, &request).unwrap_err().status, 403);
}

#[test]
fn authorization_header_is_ignored_when_no_token_is_configured() {
    let config = config();
    let mut request = headers("127.0.0.1:8080");
    request.authorization = Some("Bearer junk".into());
    assert!(authorize(&config, &request).is_ok());
}

#[test]
fn malformed_authorization_headers_fail_with_401() {
    let mut config = config();
    config.auth_token = Some("secret".into());

    for header in [
        "secret",
        "Bearer",
        "Bearer ",
        "Bearer secreT",
        "Bearer  Secret",
        "Basic secret",
        "Bearer  secret extra",
        "bearer",
    ] {
        let mut request = headers("127.0.0.1:8080");
        request.authorization = Some(header.into());
        assert_eq!(
            authorize(&config, &request).unwrap_err().status,
            401,
            "{header:?} must be rejected"
        );
    }

    // 值里的制表符会被 trim 掉边界，仍然按精确值比较。
    let mut tabbed = headers("127.0.0.1:8080");
    tabbed.authorization = Some("Bearer\tsecret".into());
    assert_eq!(authorize(&config, &tabbed).unwrap_err().status, 401);
}

#[test]
fn route_normalizes_method_case_and_query_strings() {
    assert_eq!(route("get", "/health").unwrap(), Route::Health);
    assert_eq!(route("Post", "/v1/turn").unwrap(), Route::Turn);
    assert_eq!(
        route("GET", "/v1/session/status?verbose=1").unwrap(),
        Route::SessionStatus
    );
    assert_eq!(
        route("GET", "/api/session/s1/stream?from=0&limit=10").unwrap(),
        Route::ApiStream("s1".into())
    );
}

#[test]
fn route_rejects_empty_trailing_slash_and_head_methods() {
    for (method, path) in [
        ("GET", ""),
        ("GET", "/"),
        ("GET", "/api/chat/"),
        ("GET", "/api/session/s1/"),
        ("HEAD", "/health"),
        ("OPTIONS", "/health"),
        ("DELETE", "/api/session"),
    ] {
        let error = route(method, path).unwrap_err();
        assert!(
            matches!(error.status, 404 | 405),
            "{method} {path} -> {}",
            error.status
        );
    }
}

#[test]
fn session_ids_are_preserved_verbatim() {
    let parsed = route("GET", "/api/session/Sess-1.2_x").unwrap();
    assert_eq!(parsed, Route::ApiSession("Sess-1.2_x".into()));
    assert_eq!(parsed.session_id(), Some("Sess-1.2_x"));
    // 查询串不属于 ID。
    let parsed = route("GET", "/api/session/Sess-1?x=1").unwrap();
    assert_eq!(parsed, Route::ApiSession("Sess-1".into()));
}

#[test]
fn serve_error_codes_pair_with_statuses() {
    assert_eq!(ServeError::bad_request("x").status, 400);
    assert_eq!(ServeError::bad_request("x").code, "bad_request");
    assert_eq!(ServeError::unauthorized("x").status, 401);
    assert_eq!(ServeError::unauthorized("x").code, "unauthorized");
    assert_eq!(ServeError::forbidden("x").status, 403);
    assert_eq!(ServeError::forbidden("x").code, "forbidden");
    assert_eq!(ServeError::not_found("x").status, 404);
    assert_eq!(ServeError::not_found("x").code, "not_found");
    let method = ServeError::method_not_allowed("PUT", "/health");
    assert_eq!(method.status, 405);
    assert_eq!(method.code, "method_not_allowed");
    assert!(method.message.contains("PUT"), "{method:?}");
    assert!(method.message.contains("/health"), "{method:?}");
}
