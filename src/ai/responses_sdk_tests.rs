use super::*;
use crate::ai::llm::{responses_json, LlmCallOptions, LlmInput};
use crate::ai::pdf::ocr_pdf_via_llm_responses;
use crate::metering::{InvocationContext, InvocationTrigger, MeterScope};
use crate::property::floorplan::{augment_floorplan_via_llm, FloorPlanParseResult};
use crate::property::house_profile::{analyze_buyer_photos, BuyerPhotoInput};
use crate::shared::EnvConfig;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use tokio::net::TcpListener;

const MIN_1X1_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

async fn spawn_test_router(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn sdk_routes_all_four_callers_with_metering_on_loopback() {
    #[derive(Clone)]
    struct ServerState {
        expected_auth: String,
        calls: Arc<AtomicUsize>,
    }

    async fn handle_responses(
        State(st): State<ServerState>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(auth, st.expected_auth);
        let accept = headers
            .get("accept")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(accept.contains("application/json"));
        st.calls.fetch_add(1, Ordering::SeqCst);

        let schema_name = body
            .pointer("/text/format/name")
            .and_then(Value::as_str)
            .unwrap_or("plain_text");
        let text = match schema_name {
            "sdk_smoke_schema" => json!({ "verdict": "loopback_ok" }).to_string(),
            "floorplan_room_labeling" => json!({
                "rooms": [{
                    "id": "room-1",
                    "label": "Kitchen",
                    "roomType": "kitchen",
                    "centroidUv": [0.4, 0.5],
                    "polygonUv": [[0.2, 0.2], [0.6, 0.2], [0.6, 0.8], [0.2, 0.8]],
                    "dimensionsText": "12' x 14'"
                }]
            })
            .to_string(),
            "buyer_photo_building_analysis" => json!({
                "inferredStyles": ["modern"],
                "characterFeatures": ["high_ceilings"],
                "finishLevel": "updated_modern",
                "conditionNotes": ["Clean engineered hardwood floors"]
            })
            .to_string(),
            _ => "[Page 1] Seller disclosure states roof was replaced in 2022.".to_string(),
        };

        Json(json!({
            "id": "resp_sdk_test",
            "status": "completed",
            "model": body["model"].as_str().unwrap_or("gpt-4.1"),
            "reasoning": body.get("reasoning").cloned().unwrap_or(Value::Null),
            "output_text": text,
            "usage": {
                "input_tokens": 42,
                "output_tokens": 13,
                "total_tokens": 55
            }
        }))
    }

    let token = "test-sdk-canary-key";
    let calls = Arc::new(AtomicUsize::new(0));
    let state = ServerState {
        expected_auth: format!("Bearer {token}"),
        calls: Arc::clone(&calls),
    };
    let app = Router::new()
        .route("/v1/responses", post(handle_responses))
        .with_state(state);
    let base_url = format!("{}/v1", spawn_test_router(app).await);

    let env = EnvConfig::from_map(HashMap::from([
        ("OPENAI_BASE_URL".into(), base_url),
        ("OPENAI_API_KEY".into(), token.into()),
        ("LLM_MODEL".into(), "gpt-4.1".into()),
        ("LLM_EFFORT".into(), "low".into()),
        ("LLM_FALLBACK_MODEL".into(), "none".into()),
    ]));
    let http = HttpClient::offline_loopback_only(None);

    // 1. `llm::responses_json`
    let mut opts = LlmCallOptions::new(
        "report_synthesis",
        "sdk_smoke_schema",
        "Return concise verdict.",
        LlmInput::Text("Evaluate 100 Synth Ave.".into()),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["verdict"],
            "properties": { "verdict": { "type": "string" } }
        }),
    );
    opts.use_cache = false;
    opts.refresh = true;
    let (res, ev1) = MeterScope::run_result(
        InvocationContext::new("sdk_smoke").with_trigger(InvocationTrigger::AdminTest),
        responses_json(&http, &env, opts),
    )
    .await;
    let out = res.expect("llm::responses_json must succeed via async-openai");
    assert_eq!(out.data["verdict"], "loopback_ok");
    assert_eq!(out.effort.as_deref(), Some("low"));
    assert_eq!(ev1.dims.llm_input_tokens, 42);
    assert_eq!(ev1.dims.llm_output_tokens, 13);

    // 2. `pdf::ocr_pdf_via_llm_responses`
    let (ocr_res, ev2) = MeterScope::run_result(
        InvocationContext::new("sdk_ocr").with_trigger(InvocationTrigger::AdminTest),
        ocr_pdf_via_llm_responses(&http, &env, "disclosure.pdf", b"%PDF-1.4\n%%EOF\n"),
    )
    .await;
    let pages = ocr_res.expect("ocr_pdf_via_llm_responses must succeed via async-openai");
    assert_eq!(pages.len(), 1);
    assert!(pages[0].text.contains("roof was replaced in 2022"));
    assert_eq!(ev2.dims.llm_input_tokens, 42);

    // 3. `floorplan::augment_floorplan_via_llm`
    let mut fp = FloorPlanParseResult {
        width_px: 1,
        height_px: 1,
        meters_per_uv_x: None,
        meters_per_uv_y: None,
        scale_confidence: "unknown".into(),
        analysis_method: "test".into(),
        heuristic: None,
        rooms: Vec::new(),
        walls: Vec::new(),
        doorways: Vec::new(),
        ocr_words_count: 0,
        labeled_rooms_count: 0,
    };
    let (fp_res, ev3) = MeterScope::run_result(
        InvocationContext::new("sdk_fp").with_trigger(InvocationTrigger::AdminTest),
        augment_floorplan_via_llm(
            &http,
            &env,
            None,
            MIN_1X1_PNG,
            Some("image/png"),
            &mut fp,
            None,
        ),
    )
    .await;
    assert!(fp_res.expect("augment_floorplan_via_llm via async-openai"));
    assert_eq!(fp.labeled_rooms_count, 1);
    assert_eq!(ev3.dims.llm_input_tokens, 42);

    // 4. `house_profile::analyze_buyer_photos`
    let photos = vec![BuyerPhotoInput {
        filename: "kitchen.png".into(),
        mime_type: "image/png".into(),
        data_base64: B64_STD.encode(MIN_1X1_PNG),
        caption: Some("Main kitchen".into()),
    }];
    let (hp_res, ev4) = MeterScope::run_result(
        InvocationContext::new("sdk_hp").with_trigger(InvocationTrigger::AdminTest),
        analyze_buyer_photos(&http, &env, &photos),
    )
    .await;
    let analysis = hp_res.expect("analyze_buyer_photos via async-openai");
    assert_eq!(analysis.finish_level.as_deref(), Some("updated_modern"));
    assert!(analysis.inferred_styles.iter().any(|s| s == "modern"));
    assert_eq!(ev4.dims.llm_input_tokens, 42);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn sdk_blocks_redirects_scrubs_secrets_and_falls_back_on_unsupported_effort() {
    let redirect_hits = Arc::new(AtomicUsize::new(0));
    let rh = Arc::clone(&redirect_hits);
    let sink_app = Router::new().route(
        "/sink",
        post(move || {
            let rh = Arc::clone(&rh);
            async move {
                rh.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        }),
    );
    let sink_base = spawn_test_router(sink_app).await;
    let sink_target = format!("{sink_base}/sink");

    let api_key = "sk-local-canary-secret-token-9999";
    let attempt_num = Arc::new(AtomicUsize::new(0));
    let an = Arc::clone(&attempt_num);
    let app = Router::new()
        .route(
            "/redirect/responses",
            post(move || {
                let target = sink_target.clone();
                async move { (StatusCode::TEMPORARY_REDIRECT, [("location", target)], "redirecting") }
            }),
        )
        .route(
            "/leak/responses",
            post({
                let secret = api_key.to_string();
                move || {
                    let s = secret.clone();
                    async move {
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            format!("rate limit detail for Bearer {s} at https://secret.example.invalid/v1"),
                        )
                    }
                }
            }),
        )
        .route(
            "/fallback/responses",
            post(move |Json(body): Json<Value>| {
                let an = Arc::clone(&an);
                async move {
                    let idx = an.fetch_add(1, Ordering::SeqCst);
                    if idx == 0 {
                        assert!(body.get("reasoning").is_some());
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": { "message": "Unknown parameter: reasoning.effort" } })),
                        )
                            .into_response()
                    } else {
                        assert!(body.get("reasoning").is_none());
                        (
                            StatusCode::OK,
                            Json(json!({
                                "id": "resp_fb",
                                "status": "completed",
                                "model": "gpt-4.1",
                                "output_text": "{\"verdict\":\"ok\"}",
                                "usage": { "input_tokens": 10, "output_tokens": 5, "total_tokens": 15 }
                            })),
                        )
                            .into_response()
                    }
                }
            }),
        );

    let base = spawn_test_router(app).await;
    let http = HttpClient::offline_loopback_only(None);
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["verdict"],
        "properties": { "verdict": { "type": "string" } }
    });

    // 1. Redirect must NOT be followed
    let redir_err = execute_responses_via_sdk(
        &http,
        &format!("{base}/redirect"),
        api_key,
        &json!({"model": "gpt-4.1", "input": "hi"}),
        3_000,
    )
    .await
    .unwrap_err();
    assert_eq!(redir_err.status, Some(307));
    assert_eq!(redirect_hits.load(Ordering::SeqCst), 0);
    assert!(!redir_err.message.contains(api_key));

    // 2. Non-JSON 429 must keep HTTP 429 status and scrub API key & base URL
    let leak_base = format!("{base}/leak");
    let leak_err = execute_responses_via_sdk(
        &http,
        &leak_base,
        api_key,
        &json!({"model": "gpt-4.1", "input": "hi"}),
        3_000,
    )
    .await
    .unwrap_err();
    assert_eq!(leak_err.status, Some(429));
    assert!(leak_err.retryable);
    assert!(!leak_err.message.contains(api_key));
    assert!(!leak_err.message.contains(&leak_base));

    // 3. Offline loopback client must block external URL
    let ext_err = execute_responses_via_sdk(
        &http,
        "https://example.com/v1",
        api_key,
        &json!({"model": "gpt-4.1", "input": "hi"}),
        3_000,
    )
    .await
    .unwrap_err();
    assert_eq!(ext_err.code, "network");
    assert!(!ext_err.message.contains(api_key));

    // 4. Effort fallback retries without `reasoning` when server rejects reasoning.effort
    let fb_env = EnvConfig::from_map(HashMap::from([
        ("OPENAI_BASE_URL".into(), format!("{base}/fallback")),
        ("OPENAI_API_KEY".into(), api_key.into()),
        ("LLM_MODEL".into(), "gpt-4.1".into()),
        ("LLM_EFFORT".into(), "high".into()),
        ("LLM_FALLBACK_MODEL".into(), "none".into()),
    ]));
    let mut opts = LlmCallOptions::new(
        "report_synthesis",
        "fb_schema",
        "Return concise verdict.",
        LlmInput::Text("Test fallback".into()),
        schema,
    );
    opts.use_cache = false;
    opts.refresh = true;
    let out = responses_json(&http, &fb_env, opts)
        .await
        .expect("effort fallback should succeed");
    assert_eq!(out.data["verdict"], "ok");
    assert_eq!(attempt_num.load(Ordering::SeqCst), 2);
}

#[test]
fn sdk_never_logs_secrets_in_tracing_and_validates_urls_and_error_caps() {
    use std::io::Write;
    use std::sync::Mutex;

    #[derive(Clone)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);
    struct Guard<'a>(&'a Mutex<Vec<u8>>);
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufWriter {
        type Writer = Guard<'a>;
        fn make_writer(&'a self) -> Self::Writer {
            Guard(&self.0)
        }
    }
    impl Write for Guard<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let log_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(BufWriter(Arc::clone(&log_buf)))
        .finish();

    let secret = "sk-tracing-canary-secret-token-778899";
    let secret_url = "https://secret-upstream.example.invalid/v1";

    tracing::subscriber::with_default(subscriber, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let oversized_body = format!("{}{}", "x".repeat(MAX_ERROR_BODY_BYTES + 4096), secret);
            let app = Router::new()
                .route(
                    "/err500/responses",
                    post({
                        let body = format!(
                            r#"{{"error":{{"message":"boom Bearer {secret} at {secret_url}"}}}}"#
                        );
                        move || {
                            let b = body.clone();
                            async move { (StatusCode::INTERNAL_SERVER_ERROR, b) }
                        }
                    }),
                )
                .route(
                    "/err429/responses",
                    post({
                        let body = format!("plain 429 Bearer {secret} at {secret_url}");
                        move || {
                            let b = body.clone();
                            async move { (StatusCode::TOO_MANY_REQUESTS, b) }
                        }
                    }),
                )
                .route(
                    "/html200/responses",
                    post({
                        let body = format!("<html>bad proxy {secret} at {secret_url}</html>");
                        move || {
                            let b = body.clone();
                            async move { (StatusCode::OK, b) }
                        }
                    }),
                )
                .route(
                    "/big400/responses",
                    post(move || {
                        let b = oversized_body.clone();
                        async move { (StatusCode::BAD_REQUEST, b) }
                    }),
                )
                .route(
                    "/num200/responses",
                    post({
                        let body = format!(r#"{{"n":1e9999,"secret":"{secret}"}}"#);
                        move || {
                            let b = body.clone();
                            async move { (StatusCode::OK, b) }
                        }
                    }),
                )
                .route(
                    "/deep200/responses",
                    post({
                        let open = r#"{"a":"#.repeat(130);
                        let close = "}".repeat(130);
                        let body = format!(r#"{open}"{secret}"{close}"#);
                        move || {
                            let b = body.clone();
                            async move { (StatusCode::OK, b) }
                        }
                    }),
                );

            let base = spawn_test_router(app).await;
            let http = HttpClient::offline_loopback_only(None);
            let payload = json!({"model": "gpt-4.1", "input": "hi"});

            // Reject malformed base_urls and API keys
            for bad_url in [
                "https://example.com\t/v1",
                "https://example.com\n/v1",
                "https://example.com/v1?x=1",
                "https://example.com/v1#frag",
                "https://example.com\\v1",
                "https://example.com\u{00a0}/v1",
                "https://example.com\u{0085}/v1",
                "https://@example.com/v1",
                "https:@example.com/v1",
                "https:/@example.com/v1",
                "https:///example.com/v1",
                " https://example.com/v1",
            ] {
                let err = execute_responses_via_sdk(&http, bad_url, secret, &payload, 3_000)
                    .await
                    .unwrap_err();
                assert_eq!(
                    err.code, "bad_config",
                    "expected bad_config for {bad_url:?}"
                );
            }
            for bad_key in [
                "sk bad space",
                " sk-key ",
                "\u{00a0}sk-key",
                "\u{0085}sk-key",
            ] {
                let key_err = execute_responses_via_sdk(
                    &http,
                    &format!("{base}/err500"),
                    bad_key,
                    &payload,
                    3_000,
                )
                .await
                .unwrap_err();
                assert_eq!(key_err.code, "bad_config", "expected bad_config for {bad_key:?}");
            }

            // Trigger 500, plain 429, non-JSON 200, >64KiB 400, 1e9999 200, and 130-nested 200
            for (path, expect_status, expect_code) in [
                ("/err500", Some(500), "http"),
                ("/err429", Some(429), "http"),
                ("/html200", Some(200), "bad_response"),
                ("/big400", Some(400), "http"),
                ("/num200", Some(200), "bad_response"),
                ("/deep200", Some(200), "bad_response"),
            ] {
                let endpoint = format!("{base}{path}");
                let err = execute_responses_via_sdk(&http, &endpoint, secret, &payload, 3_000)
                    .await
                    .unwrap_err();
                assert_eq!(err.status, expect_status);
                assert_eq!(err.code, expect_code);
                assert!(
                    !err.message.contains(secret),
                    "secret leaked in {path}: {}",
                    err.message
                );
                assert!(
                    !err.message.contains(&endpoint),
                    "endpoint leaked in {path}"
                );
            }
        });
    });

    let captured = String::from_utf8_lossy(&log_buf.lock().unwrap()).into_owned();
    assert!(
        !captured.contains(secret),
        "API key leaked into tracing logs: {captured}"
    );
    assert!(
        !captured.contains(secret_url),
        "base URL leaked into tracing logs: {captured}"
    );
}
