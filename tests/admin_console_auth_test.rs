//! Integration tests for `/admin` generic reverse-proxy authentication
//! (`ADMIN_PROXY_AUTH_*` + `ADMIN_LOGOUT_URL`), `ADMIN_HOST` routing/isolation,
//! GCP-style Light/Dark UI + Sign out flow, User Management CRUD + inspection + CSV export,
//! and Subscription Management + frequency + criteria retranslation + delivery logs + CSV export.

use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
    Router,
};
use open_estate::db::SqlParam;
use open_estate::search::CURRENT_FILTER_SCHEMA_VERSION;
use open_estate::shared::{now_iso, EnvConfig};
use open_estate::web::server::{build_router, AppState};
use serde_json::{json, Value};
use std::collections::HashMap;
use tower::ServiceExt;
use uuid::Uuid;

async fn setup_admin_test_app(
    mut extra_env: HashMap<String, String>,
) -> (std::path::PathBuf, AppState, Router) {
    let dir = std::env::temp_dir().join(format!("oe-admin-auth-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("test.sqlite");
    extra_env.insert(
        "SQLITE_DB_PATH".into(),
        db_path.to_string_lossy().into_owned(),
    );
    extra_env.insert("SQLITE_PATH".into(), db_path.to_string_lossy().into_owned());
    let env = EnvConfig::from_map(extra_env);
    let state = AppState::from_env(env).await.expect("AppState::from_env");
    state.db.ensure_schema().await.expect("ensure_schema");

    let app = build_router(state.clone());

    (dir, state, app)
}

async fn send_json_req(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body_opt: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let body = match body_opt {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 2 * 1024 * 1024).await.unwrap();
    let json_val = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    (status, resp_headers, json_val)
}

async fn send_raw_req(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let resp = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 2 * 1024 * 1024).await.unwrap();
    (
        status,
        resp_headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn reverse_proxy_auth_secret_headers_allowlist_only_mode_and_logout() {
    let proxy_secret = "proxy-shared-secret-2026";
    let ops_token = "fallback-ops-secret-123";

    let mut env = HashMap::new();
    env.insert("ADMIN_PROXY_AUTH_ENABLED".into(), "true".into());
    env.insert("ADMIN_PROXY_AUTH_SECRET".into(), proxy_secret.into());
    env.insert(
        "ADMIN_ALLOWED_EMAILS".into(),
        "op@example.org,@trusted-ops.example".into(),
    );
    env.insert("ADMIN_LOGOUT_URL".into(), "/sso/logout".into());
    env.insert("OPEN_ESTATE_OPS_TOKEN".into(), ops_token.into());

    let (dir, state, app) = setup_admin_test_app(env).await;

    // 1. Missing proxy headers & Bearer token rejects with 401 PROXY_AUTH_REQUIRED (no loopback bypass)
    let (st_unauth, _, body_unauth) =
        send_json_req(&app, "GET", "/api/admin/overview", &[], None).await;
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);
    assert_eq!(body_unauth["code"], "PROXY_AUTH_REQUIRED");
    assert_eq!(body_unauth["tokenConfigured"], true);

    // 2. Forged X-Auth-Request-Email header WITHOUT X-Proxy-Auth-Secret MUST be rejected!
    let (st_forged_no_sec, _, body_forged_no_sec) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[("X-Auth-Request-Email", "op@example.org")],
        None,
    )
    .await;
    assert_eq!(st_forged_no_sec, StatusCode::UNAUTHORIZED);
    assert_eq!(body_forged_no_sec["code"], "PROXY_AUTH_INVALID_SECRET");

    // 3. Forged X-Auth-Request-Email with WRONG X-Proxy-Auth-Secret MUST be rejected!
    let (st_forged_bad_sec, _, body_forged_bad_sec) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Auth-Request-Email", "op@example.org"),
            ("X-Proxy-Auth-Secret", "wrong-secret"),
        ],
        None,
    )
    .await;
    assert_eq!(st_forged_bad_sec, StatusCode::UNAUTHORIZED);
    assert_eq!(body_forged_bad_sec["code"], "PROXY_AUTH_INVALID_SECRET");

    // 4. Forged X-Auth-Request-Email even alongside Bearer token MUST NOT silently pass with forged email
    let bearer_hdr = format!("Bearer {ops_token}");
    let (st_forged_with_bearer, _, body_forged_with_bearer) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[
            ("Authorization", &bearer_hdr),
            ("X-Auth-Request-Email", "op@example.org"),
        ],
        None,
    )
    .await;
    assert_eq!(st_forged_with_bearer, StatusCode::UNAUTHORIZED);
    assert_eq!(body_forged_with_bearer["code"], "PROXY_AUTH_INVALID_SECRET");

    // 5. Valid secret WITHOUT user header MUST be rejected
    let (st_no_user, _, body_no_user) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[("X-Proxy-Auth-Secret", proxy_secret)],
        None,
    )
    .await;
    assert_eq!(st_no_user, StatusCode::UNAUTHORIZED);
    assert_eq!(body_no_user["code"], "PROXY_AUTH_MISSING_USER");

    // 6. Duplicate or comma-smuggled user header MUST be rejected
    let (st_dup, _, body_dup) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Auth-Request-Email", "op@example.org"),
            ("X-Auth-Request-Email", "attacker@evil.org"),
        ],
        None,
    )
    .await;
    assert_eq!(st_dup, StatusCode::UNAUTHORIZED);
    assert_eq!(body_dup["code"], "PROXY_AUTH_MISSING_USER");

    let (st_comma, _, body_comma) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Auth-Request-Email", "op@example.org,attacker@evil.org"),
        ],
        None,
    )
    .await;
    assert_eq!(st_comma, StatusCode::FORBIDDEN);
    assert_eq!(body_comma["code"], "PROXY_AUTH_MISSING_USER");

    // 7. Valid X-Proxy-Auth-Secret + exact allowlisted email (case-insensitive) succeeds
    let (st_ok, _, body_ok) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Auth-Request-Email", "Op@Example.ORG"),
        ],
        None,
    )
    .await;
    assert_eq!(
        st_ok,
        StatusCode::OK,
        "expected valid proxy auth to pass: {body_ok}"
    );
    assert_eq!(body_ok["operator"]["actor"], "proxy:op@example.org");
    assert_eq!(body_ok["operator"]["viaProxyAuth"], true);
    assert_eq!(body_ok["operator"]["viaToken"], false);
    assert_eq!(body_ok["operator"]["proxyAuthEnabled"], true);
    assert_eq!(body_ok["operator"]["logoutUrl"], "/sso/logout");

    // 8. Domain suffix allowlist match succeeds
    let (st_dom, _, body_dom) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Auth-Request-Email", "Alice@Trusted-Ops.EXAMPLE"),
        ],
        None,
    )
    .await;
    assert_eq!(st_dom, StatusCode::OK);
    assert_eq!(
        body_dom["operator"]["actor"],
        "proxy:alice@trusted-ops.example"
    );

    // 9. Verified proxy auth entries are recorded in admin_audit_log
    let audits = state.db.list_admin_audit_logs(25).await.unwrap();
    assert!(audits
        .iter()
        .any(|a| a.action == "admin.proxy.auth" && a.actor == "proxy:op@example.org"));
    assert!(audits
        .iter()
        .any(|a| a.action == "admin.proxy.auth" && a.actor == "proxy:alice@trusted-ops.example"));

    // 10. Valid secret but email outside ADMIN_ALLOWED_EMAILS rejected with 403
    let (st_denied, _, body_denied) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Auth-Request-Email", "stranger@other.org"),
        ],
        None,
    )
    .await;
    assert_eq!(st_denied, StatusCode::FORBIDDEN);
    assert_eq!(body_denied["code"], "PROXY_AUTH_EMAIL_DENIED");

    // 11. OPEN_ESTATE_OPS_TOKEN coexists cleanly when ADMIN_PROXY_AUTH_ONLY != true
    let (st_bearer, _, body_bearer) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[("Authorization", &bearer_hdr)],
        None,
    )
    .await;
    assert_eq!(st_bearer, StatusCode::OK);
    assert_eq!(body_bearer["operator"]["viaToken"], true);
    assert_eq!(body_bearer["operator"]["viaProxyAuth"], false);

    let (st_login, login_hdrs, body_login) = send_json_req(
        &app,
        "POST",
        "/api/admin/session",
        &[("Host", "localhost"), ("Origin", "http://localhost")],
        Some(json!({ "token": ops_token })),
    )
    .await;
    assert_eq!(st_login, StatusCode::OK);
    assert_eq!(body_login["ok"], true);
    let session_cookie = login_hdrs
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .expect("session cookie")
        .to_string();
    let (st_cookie_ok, _, body_cookie_ok) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[("Cookie", &session_cookie)],
        None,
    )
    .await;
    assert_eq!(st_cookie_ok, StatusCode::OK);
    assert_eq!(body_cookie_ok["operator"]["viaToken"], true);

    // Gate HTML when token login coexists shows token form
    let (st_gate_tok, _, gate_tok_html) = send_raw_req(&app, "GET", "/admin", &[]).await;
    assert_eq!(st_gate_tok, StatusCode::UNAUTHORIZED);
    assert!(gate_tok_html.contains("style=\"display:block\""));

    // 12. Custom ADMIN_PROXY_USER_HEADER + ADMIN_PROXY_AUTH_ONLY=true (auto-enabled via secret)
    let mut env_only = HashMap::new();
    // Omit ADMIN_PROXY_AUTH_ENABLED to verify auto-enable when ADMIN_PROXY_AUTH_SECRET is configured
    env_only.insert("ADMIN_PROXY_AUTH_ONLY".into(), "true".into());
    env_only.insert("ADMIN_PROXY_USER_HEADER".into(), "X-Forwarded-User".into());
    env_only.insert("ADMIN_PROXY_AUTH_SECRET".into(), proxy_secret.into());
    env_only.insert("ADMIN_LOGOUT_URL".into(), "/sso/logout".into());
    env_only.insert("OPEN_ESTATE_OPS_TOKEN".into(), ops_token.into());
    let (dir_only, _, app_only) = setup_admin_test_app(env_only).await;

    let (st_login_only, _, body_login_only) = send_json_req(
        &app_only,
        "POST",
        "/api/admin/session",
        &[("Host", "localhost"), ("Origin", "http://localhost")],
        Some(json!({ "token": ops_token })),
    )
    .await;
    assert_eq!(st_login_only, StatusCode::FORBIDDEN);
    assert_eq!(body_login_only["code"], "PROXY_AUTH_ONLY");

    let (st_bearer_denied, _, body_bearer_denied) = send_json_req(
        &app_only,
        "GET",
        "/api/admin/overview",
        &[("Authorization", &bearer_hdr)],
        None,
    )
    .await;
    assert_eq!(st_bearer_denied, StatusCode::UNAUTHORIZED);
    assert_eq!(body_bearer_denied["code"], "PROXY_AUTH_REQUIRED");
    assert_eq!(body_bearer_denied["tokenConfigured"], false);

    // Default header x-auth-request-email must NOT satisfy custom X-Forwarded-User config
    let (st_wrong_hdr, _, body_wrong_hdr) = send_json_req(
        &app_only,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Auth-Request-Email", "op@example.org"),
        ],
        None,
    )
    .await;
    assert_eq!(st_wrong_hdr, StatusCode::UNAUTHORIZED);
    assert_eq!(body_wrong_hdr["code"], "PROXY_AUTH_MISSING_USER");

    // Custom header + secret passes
    let (st_custom_ok, _, body_custom_ok) = send_json_req(
        &app_only,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Forwarded-User", "ops-lead"),
        ],
        None,
    )
    .await;
    assert_eq!(st_custom_ok, StatusCode::OK);
    assert_eq!(body_custom_ok["operator"]["actor"], "proxy:ops-lead");
    assert_eq!(body_custom_ok["operator"]["proxyAuthOnly"], true);

    // 13. /admin HTML renders GCP-style rail, Light & Dark themes, generic badges, #signOutBtn & ADMIN_LOGOUT_URL
    let (st_gate_only, _, gate_only_html) = send_raw_req(&app_only, "GET", "/admin", &[]).await;
    assert_eq!(st_gate_only, StatusCode::UNAUTHORIZED);
    assert!(gate_only_html.contains("gate-card"));
    assert!(gate_only_html.contains("#1a73e8"));
    assert!(gate_only_html.contains("prefers-color-scheme: dark"));
    assert!(gate_only_html.contains("<form id=\"loginForm\" style=\"display:none\">"));

    let (st_html, _, admin_html) = send_raw_req(
        &app_only,
        "GET",
        "/admin",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Forwarded-User", "ops-lead"),
        ],
    )
    .await;
    assert_eq!(st_html, StatusCode::OK);
    assert!(
        admin_html.contains("id=\"signOutBtn\""),
        "Sign out button missing"
    );
    assert!(admin_html.contains("Sign out"));
    assert!(admin_html.contains("console-shell") && admin_html.contains("nav-rail"));
    assert!(admin_html.contains("id=\"navRailToggleBtn\""));
    assert!(admin_html.contains("prefers-color-scheme: dark"));
    assert!(
        admin_html.contains("data-theme=\"light\"") && admin_html.contains("data-theme=\"dark\"")
    );
    assert!(admin_html.contains("id=\"themeSelect\""));
    assert!(admin_html.contains("Proxy Auth:"));
    assert!(admin_html.contains("SSO Proxy") && admin_html.contains("Operator Token"));
    assert!(admin_html.contains("/sso/logout"));
    let html_lc = admin_html.to_ascii_lowercase();
    assert!(!html_lc.contains(concat!("cloud", "flare access")));
    assert!(!html_lc.contains(concat!("cf-", "access")));
    assert!(!html_lc.contains(concat!("cf_", "access")));
    assert!(!html_lc.contains(concat!("cdn-", "cgi")));

    // 14. DELETE /api/admin/session clears ops cookie, obeys CSRF, and returns ADMIN_LOGOUT_URL
    let (st_csrf, _, body_csrf) = send_json_req(
        &app_only,
        "DELETE",
        "/api/admin/session",
        &[
            ("Host", "admin.example.com"),
            ("Origin", "https://evil.example"),
        ],
        None,
    )
    .await;
    assert_eq!(st_csrf, StatusCode::FORBIDDEN);
    assert_eq!(body_csrf["code"], "CSRF_ORIGIN_MISMATCH");

    let (st_logout, logout_hdrs, body_logout) = send_json_req(
        &app_only,
        "DELETE",
        "/api/admin/session",
        &[
            ("Host", "localhost"),
            ("Origin", "http://localhost"),
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Forwarded-User", "ops-lead"),
            ("X-Forwarded-Proto", "https"),
        ],
        None,
    )
    .await;
    assert_eq!(st_logout, StatusCode::OK);
    assert_eq!(body_logout["ok"], true);
    assert_eq!(body_logout["proxyAuthEnabled"], true);
    assert_eq!(body_logout["logoutUrl"], "/sso/logout");
    let set_cookies: Vec<&str> = logout_hdrs
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert!(set_cookies
        .iter()
        .any(|c| c.contains("open_estate_ops_token=;") && c.contains("Secure")));

    // 15. Misconfigured ADMIN_PROXY_AUTH_ENABLED=true without ADMIN_PROXY_AUTH_SECRET fails closed
    let mut env_misconf = HashMap::new();
    env_misconf.insert("ADMIN_PROXY_AUTH_ENABLED".into(), "true".into());
    let (dir_misconf, _, app_misconf) = setup_admin_test_app(env_misconf).await;

    let (st_misconf_forged, _, body_misconf_forged) = send_json_req(
        &app_misconf,
        "GET",
        "/api/admin/overview",
        &[("X-Auth-Request-Email", "op@example.org")],
        None,
    )
    .await;
    assert_eq!(st_misconf_forged, StatusCode::UNAUTHORIZED);
    assert_eq!(body_misconf_forged["code"], "PROXY_AUTH_MISCONFIGURED");

    let (st_misconf_empty, _, body_misconf_empty) =
        send_json_req(&app_misconf, "GET", "/api/admin/overview", &[], None).await;
    assert_eq!(st_misconf_empty, StatusCode::UNAUTHORIZED);
    assert_eq!(body_misconf_empty["code"], "PROXY_AUTH_MISCONFIGURED");

    // 16. Explicit ADMIN_PROXY_AUTH_ENABLED=false disables proxy headers even if secret is set,
    //     and unset ADMIN_LOGOUT_URL returns empty logoutUrl on DELETE /api/admin/session
    let mut env_disabled = HashMap::new();
    env_disabled.insert("ADMIN_PROXY_AUTH_ENABLED".into(), "false".into());
    env_disabled.insert("ADMIN_PROXY_AUTH_SECRET".into(), proxy_secret.into());
    env_disabled.insert("ADMIN_TOKEN".into(), ops_token.into());
    let (dir_dis, _, app_dis) = setup_admin_test_app(env_disabled).await;

    let (st_dis_proxy, _, body_dis_proxy) = send_json_req(
        &app_dis,
        "GET",
        "/api/admin/overview",
        &[
            ("X-Proxy-Auth-Secret", proxy_secret),
            ("X-Auth-Request-Email", "op@example.org"),
        ],
        None,
    )
    .await;
    assert_eq!(st_dis_proxy, StatusCode::UNAUTHORIZED);
    assert_eq!(body_dis_proxy["code"], "ADMIN_AUTH_REQUIRED");

    let (st_dis_logout, _, body_dis_logout) = send_json_req(
        &app_dis,
        "DELETE",
        "/api/admin/session",
        &[("Host", "localhost"), ("Origin", "http://localhost")],
        None,
    )
    .await;
    assert_eq!(st_dis_logout, StatusCode::OK);
    assert_eq!(body_dis_logout["proxyAuthEnabled"], false);
    assert_eq!(body_dis_logout["logoutUrl"], "");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_only);
    let _ = std::fs::remove_dir_all(&dir_misconf);
    let _ = std::fs::remove_dir_all(&dir_dis);
}

#[tokio::test]
async fn admin_host_routing_and_strict_isolation() {
    let token = "host-test-admin-secret";
    let mut env = HashMap::new();
    env.insert("OPEN_ESTATE_OPS_TOKEN".into(), token.into());
    env.insert("ADMIN_HOST".into(), "admin.example.com".into());
    env.insert("ADMIN_REQUIRE_ADMIN_HOST".into(), "false".into());

    let (dir, _, app) = setup_admin_test_app(env).await;
    let auth_hdr = format!("Bearer {token}");

    // On ADMIN_HOST, `/` redirects to `/admin` (preserving query string)
    let (st_root, hdrs_root, _) =
        send_raw_req(&app, "GET", "/?tab=users", &[("Host", "admin.example.com")]).await;
    assert_eq!(st_root, StatusCode::FOUND);
    assert_eq!(
        hdrs_root
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/admin?tab=users")
    );

    // On public host when ADMIN_REQUIRE_ADMIN_HOST=false, `/` and `/admin` serve normally
    let (st_pub_home, _, pub_body) =
        send_raw_req(&app, "GET", "/", &[("Host", "app.example.com")]).await;
    assert_eq!(st_pub_home, StatusCode::OK);
    assert!(
        pub_body.to_ascii_lowercase().contains("<!doctype html>"),
        "expected real public home HTML"
    );

    let (st_pub_adm, _, _) = send_json_req(
        &app,
        "GET",
        "/api/admin/overview",
        &[("Host", "app.example.com"), ("Authorization", &auth_hdr)],
        None,
    )
    .await;
    assert_eq!(st_pub_adm, StatusCode::OK);

    // With ADMIN_REQUIRE_ADMIN_HOST=true + TRUST_PROXY_HEADERS=true:
    // public `/admin` -> 302 to admin host, `/api/admin/*` -> 404, while X-Forwarded-Host: admin.example.com succeeds
    let mut env_strict = HashMap::new();
    env_strict.insert("OPEN_ESTATE_OPS_TOKEN".into(), token.into());
    env_strict.insert("ADMIN_HOST".into(), "admin.example.com".into());
    env_strict.insert("ADMIN_REQUIRE_ADMIN_HOST".into(), "true".into());
    env_strict.insert("TRUST_PROXY_HEADERS".into(), "true".into());
    let (dir_strict, _, app_strict) = setup_admin_test_app(env_strict).await;

    let (st_redir, hdrs_redir, _) = send_raw_req(
        &app_strict,
        "GET",
        "/admin?view=subs",
        &[("Host", "app.example.com")],
    )
    .await;
    assert_eq!(st_redir, StatusCode::FOUND);
    assert_eq!(
        hdrs_redir
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("https://admin.example.com/admin?view=subs")
    );

    let (st_api_404, _, body_404) = send_json_req(
        &app_strict,
        "GET",
        "/api/admin/overview",
        &[("Host", "app.example.com"), ("Authorization", &auth_hdr)],
        None,
    )
    .await;
    assert_eq!(st_api_404, StatusCode::NOT_FOUND);
    assert_eq!(body_404["code"], "ADMIN_HOST_REQUIRED");

    let (st_health, _, health_body) = send_raw_req(
        &app_strict,
        "GET",
        "/healthz",
        &[("Host", "app.example.com")],
    )
    .await;
    assert_eq!(st_health, StatusCode::OK);
    let health_json: Value = serde_json::from_str(&health_body).expect("valid /healthz json");
    assert_eq!(health_json["ok"], true);

    // Admin host works cleanly (both Host and TRUST_PROXY_HEADERS X-Forwarded-Host)
    let (st_admin_ok, _, _) = send_json_req(
        &app_strict,
        "GET",
        "/api/admin/overview",
        &[("Host", "admin.example.com"), ("Authorization", &auth_hdr)],
        None,
    )
    .await;
    assert_eq!(st_admin_ok, StatusCode::OK);

    let (st_xfh_root, hdrs_xfh, _) = send_raw_req(
        &app_strict,
        "GET",
        "/",
        &[
            ("Host", "internal.svc.local:8080"),
            ("X-Forwarded-Host", "admin.example.com"),
        ],
    )
    .await;
    assert_eq!(st_xfh_root, StatusCode::FOUND);
    assert_eq!(
        hdrs_xfh.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/admin")
    );

    // OPEN_ESTATE_TRUST_PROXY=false overrides TRUST_PROXY_HEADERS=true so spoofed X-Forwarded-Host is ignored
    let mut env_override = HashMap::new();
    env_override.insert("OPEN_ESTATE_OPS_TOKEN".into(), token.into());
    env_override.insert("ADMIN_HOST".into(), "admin.example.com".into());
    env_override.insert("ADMIN_REQUIRE_ADMIN_HOST".into(), "true".into());
    env_override.insert("TRUST_PROXY_HEADERS".into(), "true".into());
    env_override.insert("OPEN_ESTATE_TRUST_PROXY".into(), "false".into());
    let (dir_override, _, app_override) = setup_admin_test_app(env_override).await;

    let (st_spoof_xfh, _, body_spoof_xfh) = send_json_req(
        &app_override,
        "GET",
        "/api/admin/overview",
        &[
            ("Host", "app.example.com"),
            ("X-Forwarded-Host", "admin.example.com"),
            ("Authorization", &auth_hdr),
        ],
        None,
    )
    .await;
    assert_eq!(st_spoof_xfh, StatusCode::NOT_FOUND);
    assert_eq!(body_spoof_xfh["code"], "ADMIN_HOST_REQUIRED");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_strict);
    let _ = std::fs::remove_dir_all(&dir_override);
}

#[tokio::test]
async fn admin_users_crud_filtering_inspection_deactivate_and_csv() {
    let token = "users-admin-secret";
    let mut env = HashMap::new();
    env.insert("OPEN_ESTATE_OPS_TOKEN".into(), token.into());
    let (dir, state, app) = setup_admin_test_app(env).await;
    let auth_hdr = format!("Bearer {token}");
    let hdrs = [("Authorization", auth_hdr.as_str())];

    // 1. Create two users (one with custom maxActiveNlAlerts override, one blocked)
    let (st1, _, u1_res) = send_json_req(
        &app,
        "POST",
        "/api/admin/users",
        &hdrs,
        Some(json!({
            "email": "vip-buyer@example.com",
            "displayName": "VIP Buyer",
            "role": "buyer",
            "planTier": "team_cre",
            "maxActiveNlAlerts": 99,
            "status": "active",
            "notes": "Enterprise buyer override"
        })),
    )
    .await;
    assert_eq!(st1, StatusCode::CREATED, "user1 create: {u1_res}");
    let u1_id = u1_res["user"]["userId"].as_str().unwrap().to_string();
    assert_eq!(u1_res["user"]["planTier"], "team_cre");
    assert_eq!(u1_res["user"]["maxActiveNlAlerts"], 99);
    assert_eq!(u1_res["user"]["effectiveMaxActiveNlAlerts"], 99);

    let (st2, _, u2_res) = send_json_req(
        &app,
        "POST",
        "/api/admin/users",
        &hdrs,
        Some(json!({
            "email": "blocked-spam@example.com",
            "displayName": "Abuse Account",
            "role": "member",
            "planTier": "explorer",
            "status": "blocked",
            "notes": "Policy hold"
        })),
    )
    .await;
    assert_eq!(st2, StatusCode::CREATED, "user2 create: {u2_res}");
    let u2_id = u2_res["user"]["userId"].as_str().unwrap().to_string();
    assert_eq!(u2_res["user"]["status"], "blocked");

    // 2. Seed subscription + notification + report search history + agent match request for u1
    let (_, _, sub_created) = send_json_req(
        &app,
        "POST",
        "/api/admin/subscriptions",
        &hdrs,
        Some(json!({
            "email": "vip-buyer@example.com",
            "zips": ["95014"],
            "requirements": "4+ bed under $2.8M",
            "frequency": "daily",
            "active": true
        })),
    )
    .await;
    let sub_id = sub_created["subscription"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let now = now_iso();
    let now_ts = open_estate::shared::now_unix_secs();
    state
        .db
        .execute_params(
            "INSERT INTO user_search_history (actor_key, slug, raw_slug, display_address, updated_ts) VALUES (?, ?, ?, ?, ?)",
            &[
                SqlParam::from(format!("user:{u1_id}").as_str()),
                SqlParam::from("100-synthadminalpha-ln-san-jose-ca-95118"),
                SqlParam::from("100 Synthadminalpha Ln, San Jose, CA 95118"),
                SqlParam::from("100 Synthadminalpha Ln, San Jose, CA 95118"),
                SqlParam::from(now_ts),
            ],
        )
        .await
        .unwrap();

    state
        .db
        .upsert_agent_match_request(&open_estate::db::AgentMatchRequestRow {
            id: "amr-1".to_string(),
            slug: "100-synthadminalpha-ln-san-jose-ca-95118".to_string(),
            display_address: "100 Synthadminalpha Ln, San Jose, CA 95118".to_string(),
            city: Some("San Jose".to_string()),
            state: Some("CA".to_string()),
            zip: Some("95118".to_string()),
            need_type: "tour".to_string(),
            doc_needed: Some("disclosures".to_string()),
            buyer_name: Some("VIP Buyer".to_string()),
            buyer_email: "vip-buyer@example.com".to_string(),
            buyer_phone: None,
            preferred_partner_id: None,
            notes: None,
            client_id: None,
            smtp_status: "sent".to_string(),
            created_at: now.clone(),
        })
        .await
        .unwrap();

    state
        .db
        .insert_subscription_notifications_batch(&[
            open_estate::db::proto::SubscriptionNotificationProto {
                notification_sk: open_estate::db::schema::deterministic_sk("notif-u1"),
                public_id: "notif-u1".to_string(),
                subscription_sk: open_estate::db::schema::deterministic_sk(&sub_id),
                subscription_public_id: sub_id.clone(),
                listing_sk: open_estate::db::schema::deterministic_sk("lst-100"),
                listing_external_id: "lst-100".to_string(),
                email_to: "vip-buyer@example.com".to_string(),
                subject: "Daily Cupertino Match".to_string(),
                event_kind: 1,
                event_key: "ev-notif-u1".to_string(),
                match_score: Some(94),
                match_reason: None,
                delivery_status: open_estate::db::proto::delivery_status_to_code("sent"),
                delivery_error: None,
                sent_ts: now_ts,
            },
        ])
        .await
        .unwrap();

    // 3. List & filter users by plan_tier, role, status, search
    let (st_f1, _, f1) = send_json_req(
        &app,
        "GET",
        "/api/admin/users?plan_tier=team_cre&role=buyer&status=active&search=vip",
        &hdrs,
        None,
    )
    .await;
    assert_eq!(st_f1, StatusCode::OK);
    assert_eq!(f1["total"], 1);
    assert_eq!(f1["items"][0]["activeSubscriptions"], 1);
    assert_eq!(f1["items"][0]["pausedSubscriptions"], 0);

    let (_, _, f_blocked) =
        send_json_req(&app, "GET", "/api/admin/users?status=blocked", &hdrs, None).await;
    assert_eq!(f_blocked["total"], 1);
    assert_eq!(f_blocked["items"][0]["userId"], u2_id);

    // 4. Inspect user detail (subscriptions, reportActivity, notificationsRecent)
    let (st_insp, _, insp) = send_json_req(
        &app,
        "GET",
        &format!("/api/admin/users/{u1_id}"),
        &hdrs,
        None,
    )
    .await;
    assert_eq!(st_insp, StatusCode::OK, "inspect response: {insp}");
    assert_eq!(insp["subscriptionCounts"]["active"], 1);
    assert_eq!(insp["reportActivity"]["viewedReportsCount"], 1);
    assert_eq!(
        insp["reportActivity"]["agentMatchRequests"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(insp["notificationsRecent"].as_array().unwrap().len(), 1);

    // 5. Patch user: clear maxActiveNlAlerts override -> falls back to plan tier cap (pro_monthly=25)
    let (st_patch, _, patched) = send_json_req(
        &app,
        "PATCH",
        &format!("/api/admin/users/{u1_id}"),
        &hdrs,
        Some(json!({
            "planTier": "pro_monthly",
            "maxActiveNlAlerts": null,
            "role": "agent"
        })),
    )
    .await;
    assert_eq!(st_patch, StatusCode::OK);
    assert_eq!(patched["user"]["planTier"], "pro_monthly");
    assert_eq!(patched["user"]["maxActiveNlAlerts"], Value::Null);
    assert_eq!(patched["user"]["effectiveMaxActiveNlAlerts"], 25);

    // 6. Export CSV before deactivation
    let (st_csv, csv_hdrs, csv_body) = send_raw_req(
        &app,
        "GET",
        "/api/admin/users/export.csv?plan_tier=pro_monthly",
        &hdrs,
    )
    .await;
    assert_eq!(st_csv, StatusCode::OK);
    assert!(csv_hdrs
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .contains("text/csv"));
    assert!(csv_body.contains("user_id,email,display_name"));
    assert!(csv_body.contains("vip-buyer@example.com"));
    assert!(!csv_body.contains("blocked-spam@example.com"));

    // 7. Deactivate user & pause their subscriptions
    let (st_deact, _, deact_res) = send_json_req(
        &app,
        "POST",
        &format!("/api/admin/users/{u1_id}/deactivate"),
        &hdrs,
        Some(json!({ "status": "suspended", "pauseSubscriptions": true })),
    )
    .await;
    assert_eq!(st_deact, StatusCode::OK);
    assert_eq!(deact_res["pausedSubscriptions"], 1);

    let sub_after = state
        .db
        .fetch_subscription_by_id(&sub_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sub_after.active, 0,
        "deactivation should pause user's active alert"
    );

    // 8. Hard delete u2 and confirm 404 on subsequent GET
    let (st_del, _, del_res) = send_json_req(
        &app,
        "DELETE",
        &format!("/api/admin/users/{u2_id}"),
        &hdrs,
        None,
    )
    .await;
    assert_eq!(st_del, StatusCode::OK);
    assert_eq!(del_res["mode"], "deleted");

    let (st_gone, _, _) = send_json_req(
        &app,
        "GET",
        &format!("/api/admin/users/{u2_id}"),
        &hdrs,
        None,
    )
    .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admin_subscriptions_crud_frequency_retranslate_delivery_logs_and_csv() {
    let token = "subs-admin-secret";
    let mut env = HashMap::new();
    env.insert("OPEN_ESTATE_OPS_TOKEN".into(), token.into());
    let (dir, state, app) = setup_admin_test_app(env).await;
    let auth_hdr = format!("Bearer {token}");
    let hdrs = [("Authorization", auth_hdr.as_str())];

    // 1. Create two subscriptions with distinct frequencies & ZIPs
    let (st_c1, _, c1) = send_json_req(
        &app,
        "POST",
        "/api/admin/subscriptions",
        &hdrs,
        Some(json!({
            "email": "daily-hunter@example.com",
            "name": "Cupertino Digest",
            "zips": ["95014"],
            "requirements": "Single family home 4+ beds under $3M",
            "frequency": "daily",
            "notifyOnNew": true,
            "notifyOnSold": false,
            "active": true
        })),
    )
    .await;
    assert_eq!(st_c1, StatusCode::CREATED, "sub1 create: {c1}");
    let sub1_id = c1["subscription"]["id"].as_str().unwrap().to_string();
    assert_eq!(c1["subscription"]["frequency"], "daily");

    let (st_c2, _, c2) = send_json_req(
        &app,
        "POST",
        "/api/admin/subscriptions",
        &hdrs,
        Some(json!({
            "email": "weekly-watch@example.com",
            "name": "Sunnyvale Weekly",
            "zips": ["94087"],
            "requirements": "Townhouse 3+ beds with garage under $1.9M",
            "frequency": "weekly",
            "notifyOnNew": true,
            "notifyOnSold": true,
            "active": false
        })),
    )
    .await;
    assert_eq!(st_c2, StatusCode::CREATED, "sub2 create: {c2}");
    let sub2_id = c2["subscription"]["id"].as_str().unwrap().to_string();
    assert_eq!(c2["subscription"]["active"], false);
    assert_eq!(c2["subscription"]["frequency"], "weekly");

    // 2. Seed delivery notifications for sub1 (one sent, one failed)
    let now_ts = open_estate::shared::now_unix_secs();
    let sub1_sk = open_estate::db::schema::deterministic_sk(&sub1_id);
    state
        .db
        .insert_subscription_notifications_batch(&[
            open_estate::db::proto::SubscriptionNotificationProto {
                notification_sk: open_estate::db::schema::deterministic_sk("dn-1"),
                public_id: "dn-1".to_string(),
                subscription_sk: sub1_sk,
                subscription_public_id: sub1_id.clone(),
                listing_sk: open_estate::db::schema::deterministic_sk("lst-1"),
                listing_external_id: "lst-1".to_string(),
                email_to: "daily-hunter@example.com".to_string(),
                subject: "New Match: SynthListing-01".to_string(),
                event_kind: 1,
                event_key: "ev-dn-1".to_string(),
                match_score: Some(92),
                match_reason: None,
                delivery_status: open_estate::db::proto::delivery_status_to_code("sent"),
                delivery_error: None,
                sent_ts: now_ts - 86_400,
            },
            open_estate::db::proto::SubscriptionNotificationProto {
                notification_sk: open_estate::db::schema::deterministic_sk("dn-2"),
                public_id: "dn-2".to_string(),
                subscription_sk: sub1_sk,
                subscription_public_id: sub1_id.clone(),
                listing_sk: open_estate::db::schema::deterministic_sk("lst-2"),
                listing_external_id: "lst-2".to_string(),
                email_to: "daily-hunter@example.com".to_string(),
                subject: "New Match: SynthListing-02".to_string(),
                event_kind: 1,
                event_key: "ev-dn-2".to_string(),
                match_score: Some(88),
                match_reason: None,
                delivery_status: open_estate::db::proto::delivery_status_to_code("failed"),
                delivery_error: Some("SMTP relay 421 temporary deferral".to_string()),
                sent_ts: now_ts,
            },
        ])
        .await
        .unwrap();

    // 3. Filter subscriptions by frequency, status, zip, and email
    let (st_l1, _, l1) = send_json_req(
        &app,
        "GET",
        "/api/admin/subscriptions?frequency=daily&zip=95014&status=active&email=daily-hunter@example.com",
        &hdrs,
        None,
    )
    .await;
    assert_eq!(st_l1, StatusCode::OK);
    assert_eq!(l1["total"], 1);
    assert_eq!(l1["items"][0]["id"], sub1_id);
    assert_eq!(l1["items"][0]["notificationsCount"], 2);
    assert_eq!(l1["items"][0]["lastDeliveryStatus"], "failed");

    let (_, _, l_paused) = send_json_req(
        &app,
        "GET",
        "/api/admin/subscriptions?status=paused&frequency=weekly",
        &hdrs,
        None,
    )
    .await;
    assert_eq!(l_paused["total"], 1);
    assert_eq!(l_paused["items"][0]["id"], sub2_id);

    // 4. Delivery Log endpoint (`/api/admin/subscriptions/:id/notifications`)
    let (st_logs, _, logs_res) = send_json_req(
        &app,
        "GET",
        &format!("/api/admin/subscriptions/{sub1_id}/notifications"),
        &hdrs,
        None,
    )
    .await;
    assert_eq!(st_logs, StatusCode::OK);
    assert_eq!(logs_res["total"], 2);
    let items = logs_res["items"].as_array().unwrap();
    assert!(items.iter().any(|n| n["deliveryStatus"] == "failed"
        && n["deliveryError"] == "SMTP relay 421 temporary deferral"));

    // 5. Edit sub2: change ZIPs, requirements, frequency, notify flags, resume active
    let (st_ed, _, ed_res) = send_json_req(
        &app,
        "PATCH",
        &format!("/api/admin/subscriptions/{sub2_id}"),
        &hdrs,
        Some(json!({
            "zips": ["94087", "95051"],
            "requirements": "Detached 4+ bed under $2.4M with big yard",
            "frequency": "instant",
            "notifyOnNew": false,
            "notifyOnSold": true,
            "active": true
        })),
    )
    .await;
    assert_eq!(st_ed, StatusCode::OK, "sub2 patch: {ed_res}");
    assert_eq!(ed_res["subscription"]["frequency"], "instant");
    assert_eq!(ed_res["subscription"]["active"], true);
    assert_eq!(ed_res["subscription"]["notifyOnNew"], false);
    assert_eq!(ed_res["subscription"]["notifyOnSold"], true);

    // 6. Force both subscriptions to stale filter_schema_version = 0, verify retranslate routes return 404 in Personal Edition,
    //    and invoke `retranslate_stale_subscriptions` helper directly.
    state
        .db
        .execute_params("UPDATE subscriptions SET filter_schema_version = 0", &[])
        .await
        .unwrap();

    let (st_rt1, _, _) = send_json_req(
        &app,
        "POST",
        &format!("/api/admin/subscriptions/{sub1_id}/retranslate"),
        &hdrs,
        Some(json!({})),
    )
    .await;
    assert_eq!(st_rt1, StatusCode::NOT_FOUND, "single retranslate route must be unmounted in Personal Edition");

    let rtb_res = open_estate::search::retranslate_stale_subscriptions(
        &state.db,
        &state.http,
        &state.env,
        50,
    )
    .await
    .expect("retranslate_stale_subscriptions");
    assert!(rtb_res["retranslated"].as_u64().unwrap_or(0) >= 2);

    let sub2_after = state
        .db
        .fetch_subscription_by_id(&sub2_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sub2_after.filter_schema_version,
        CURRENT_FILTER_SCHEMA_VERSION as i64
    );

    // 7. Export subscriptions CSV
    let (st_csv, _, csv_body) = send_raw_req(
        &app,
        "GET",
        "/api/admin/subscriptions/export.csv?zip=95014",
        &hdrs,
    )
    .await;
    assert_eq!(st_csv, StatusCode::OK);
    assert!(csv_body.contains("id,email,name,zips,requirements_text"));
    assert!(csv_body.contains("daily-hunter@example.com"));
    assert!(!csv_body.contains("weekly-watch@example.com"));

    // 8. Delete sub2 and verify watched_zips count updates cleanly
    let (st_del, _, del_res) = send_json_req(
        &app,
        "DELETE",
        &format!("/api/admin/subscriptions/{sub2_id}"),
        &hdrs,
        None,
    )
    .await;
    assert_eq!(st_del, StatusCode::OK);
    assert_eq!(del_res["deleted"], true);

    let wz = state.db.list_admin_watched_zips(50).await.unwrap();
    let wz_95051 = wz.iter().find(|z| z.zip == "95051");
    if let Some(row) = wz_95051 {
        assert_eq!(row.subscriber_count, 0);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admin_errors_and_persisted_last_errors_scrub_secrets_and_urls() {
    let token = "sec-audit-admin-secret";
    let mut env = HashMap::new();
    env.insert("OPEN_ESTATE_OPS_TOKEN".into(), token.into());
    let (dir, state, app) = setup_admin_test_app(env).await;
    let auth_hdr = format!("Bearer {token}");
    let hdrs = [("Authorization", auth_hdr.as_str())];

    let canary_dbk = format!("{}{}", "dbk_", "canarySecretToken11223344");
    let canary_dsn = format!("{}svc:canaryPass!@internal.db.local:5432/app", "postgres://");

    // 1. Extension install failure must never reflect raw secrets/DSNs in HTTP JSON error
    let (st_ext, _, ext_body) = send_json_req(
        &app,
        "POST",
        "/api/admin/extensions/install",
        &hdrs,
        Some(json!({
            "manifest": {
                "id": format!("bad id with {canary_dbk} and {canary_dsn}"),
                "name": "Bad Extension",
                "version": "1.0.0"
            }
        })),
    )
    .await;
    assert_eq!(st_ext, StatusCode::BAD_REQUEST, "ext resp: {ext_body}");
    let ext_err = ext_body["error"].as_str().unwrap_or("");
    assert!(!ext_err.contains(&canary_dbk), "leaked dbk token: {ext_body}");
    assert!(!ext_err.contains("canaryPass!"), "leaked DSN pass: {ext_body}");

    // 2. Unknown extension test with canary token in ID must return sanitized 502/error
    let (st_test, _, test_body) = send_json_req(
        &app,
        "POST",
        &format!("/api/admin/extensions/{canary_dbk}/test"),
        &hdrs,
        Some(json!({ "zip": "95014" })),
    )
    .await;
    assert_eq!(st_test, StatusCode::BAD_GATEWAY, "test ext resp: {test_body}");
    let test_err = test_body["error"].as_str().unwrap_or("");
    assert!(
        !test_err.contains(&canary_dbk),
        "extension test error leaked dbk token: {test_body}"
    );

    // 3. LazyStore persisted `last_error` must scrub DSNs & tokens before SQLite write
    let raw_reason = format!(
        "Failed calling https://secret-upstream.example.org/hook?api_key={canary_dbk} via {canary_dsn}"
    );
    let job = state
        .db
        .record_lazy_job_policy_state(
            "synth-slug-sec",
            "hoa_packet",
            "hoa",
            "awaiting_approval",
            None,
            "manual",
            Some(raw_reason.as_str()),
        )
        .await
        .expect("record_lazy_job_policy_state");
    let stored_policy_err = job.last_error.as_deref().unwrap_or("");
    assert!(
        !stored_policy_err.contains(&canary_dbk),
        "policy last_error leaked dbk: {stored_policy_err}"
    );
    assert!(
        !stored_policy_err.contains("canaryPass!"),
        "policy last_error leaked dsn: {stored_policy_err}"
    );
    assert!(
        !stored_policy_err.contains("secret-upstream.example.org"),
        "policy last_error leaked upstream url: {stored_policy_err}"
    );

    let failed = state
        .db
        .fail_lazy_job(&job.id, &raw_reason, 10, 60)
        .await
        .expect("fail_lazy_job")
        .expect("updated lazy job");
    let stored_fail_err = failed.last_error.as_deref().unwrap_or("");
    assert!(
        !stored_fail_err.contains(&canary_dbk),
        "failed last_error leaked dbk: {stored_fail_err}"
    );
    assert!(
        !stored_fail_err.contains("canaryPass!"),
        "failed last_error leaked dsn: {stored_fail_err}"
    );

    let key_err = open_estate::guardrails::enforce_allowed_body_keys(
        &json!({ format!("bad_field_{canary_dbk}"): "x" }),
        &["allowed"],
    )
    .unwrap_err();
    assert_eq!(key_err.code, "FORBIDDEN_PARAMETER");
    assert!(
        !key_err.message.contains(&canary_dbk) && !key_err.message.contains("bad_field_"),
        "enforce_allowed_body_keys echoed untrusted key name: {}",
        key_err.message
    );

    let _ = std::fs::remove_dir_all(&dir);
}
