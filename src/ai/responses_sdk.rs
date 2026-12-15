//! Canonical `async-openai` Responses API SDK transport for Open Estate (`POST {base_url}/responses`).
//!
//! All production LLM calls route through this single module so redirects, timeouts,
//! loopback-only test isolation, and secret/URL error scrubbing apply uniformly.

use crate::guardrails::scrub_sensitive_text;
use crate::shared::HttpClient;
use async_openai::config::OpenAIConfig;
use async_openai::error::OpenAIError;
use async_openai::middleware::HttpRequestFactory;
use async_openai::Client as OpenAiClient;
use futures::future::BoxFuture;
use once_cell::sync::Lazy;
use serde_json::Value;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use url::Url;

const SDK_USER_AGENT: &str =
    "OpenEstate-Property-Research/2.0 (US Residential & Commercial Due-Diligence; +https://openestate.org)";

static SDK_DIRECT_CLIENT: Lazy<reqwest_013::Client> =
    Lazy::new(|| build_sdk_reqwest_client(false));
static SDK_OFFLINE_CLIENT: Lazy<reqwest_013::Client> =
    Lazy::new(|| build_sdk_reqwest_client(true));

fn build_sdk_reqwest_client(offline_loopback_only: bool) -> reqwest_013::Client {
    let connect_ms = if offline_loopback_only { 500 } else { 4_500 };
    reqwest_013::Client::builder()
        .user_agent(SDK_USER_AGENT)
        .pool_max_idle_per_host(64)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_millis(connect_ms))
        .timeout(Duration::from_millis(crate::ai::llm::DEFAULT_TIMEOUT_MS))
        .redirect(reqwest_013::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("build async-openai reqwest client")
}

#[derive(Debug, Clone)]
pub(crate) struct SdkResponsesError {
    pub code: &'static str,
    pub status: Option<u16>,
    pub message: String,
    pub retryable: bool,
}

#[derive(Clone)]
struct SdkResponsesService {
    client: reqwest_013::Client,
    timeout: Duration,
    last_status: Arc<AtomicU16>,
}

impl tower::Service<HttpRequestFactory> for SdkResponsesService {
    type Response = reqwest_013::Response;
    type Error = OpenAIError;
    type Future = BoxFuture<'static, std::result::Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, factory: HttpRequestFactory) -> Self::Future {
        let client = self.client.clone();
        let timeout = self.timeout;
        let last_status = Arc::clone(&self.last_status);
        Box::pin(async move {
            let mut req = factory.build().await?;
            *req.timeout_mut() = Some(timeout);
            req.headers_mut().entry(reqwest_013::header::ACCEPT).or_insert(
                reqwest_013::header::HeaderValue::from_static("application/json"),
            );
            let resp = client.execute(req).await.map_err(OpenAIError::Reqwest)?;
            last_status.store(resp.status().as_u16(), Ordering::SeqCst);
            Ok(resp)
        })
    }
}

fn scrub_sdk_message(raw: &str, api_key: &str, base_url: &str) -> String {
    let mut s = raw.to_string();
    if !api_key.is_empty() {
        s = s.replace(api_key, "[REDACTED]");
    }
    if !base_url.is_empty() {
        s = s.replace(base_url, "[REDACTED_ENDPOINT]");
    }
    scrub_sensitive_text(&s)
}

fn extract_error_message_from_body(raw_text: &str) -> String {
    serde_json::from_str::<Value>(raw_text)
        .ok()
        .and_then(|j| {
            j.get("error")
                .and_then(|er| {
                    er.get("message")
                        .or_else(|| er.get("type"))
                        .and_then(Value::as_str)
                })
                .or_else(|| j.get("detail").and_then(Value::as_str))
                .map(str::to_string)
        })
        .unwrap_or_else(|| raw_text.chars().take(240).collect())
}

fn map_openai_error(
    err: OpenAIError,
    last_status: Option<u16>,
    api_key: &str,
    base_url: &str,
) -> SdkResponsesError {
    match err {
        OpenAIError::Reqwest(e) => {
            let code = if e.is_timeout() { "timeout" } else { "network" };
            let status = e.status().map(|s| s.as_u16()).or(last_status);
            SdkResponsesError {
                code,
                status,
                message: scrub_sdk_message(&format!("upstream {code} error: {e}"), api_key, base_url),
                retryable: true,
            }
        }
        OpenAIError::ApiError(api_err) => {
            let status_u16 = api_err.status_code.as_u16();
            let parsed = if status_u16 >= 500 {
                extract_error_message_from_body(&api_err.api_error.message)
            } else if !api_err.api_error.message.trim().is_empty() {
                api_err.api_error.message.trim().to_string()
            } else if let Some(ref ty) = api_err.api_error.r#type {
                ty.trim().to_string()
            } else {
                api_err.api_error.to_string()
            };
            SdkResponsesError {
                code: "http",
                status: Some(status_u16),
                message: scrub_sdk_message(&format!("HTTP {status_u16}: {parsed}"), api_key, base_url),
                retryable: status_u16 == 429 || status_u16 >= 500,
            }
        }
        OpenAIError::JSONDeserialize(_, raw_text) => {
            if let Some(status_u16) = last_status.filter(|&s| s >= 300) {
                let parsed = extract_error_message_from_body(&raw_text);
                SdkResponsesError {
                    code: "http",
                    status: Some(status_u16),
                    message: scrub_sdk_message(
                        &format!("HTTP {status_u16}: {parsed}"),
                        api_key,
                        base_url,
                    ),
                    retryable: status_u16 == 429 || status_u16 >= 500,
                }
            } else {
                SdkResponsesError {
                    code: "bad_response",
                    status: last_status,
                    message: format!("non-JSON upstream response ({} bytes)", raw_text.len()),
                    retryable: true,
                }
            }
        }
        OpenAIError::Boxed(boxed) => {
            if let Some(re) = boxed.downcast_ref::<reqwest_013::Error>() {
                let code = if re.is_timeout() { "timeout" } else { "network" };
                let status = re.status().map(|s| s.as_u16()).or(last_status);
                SdkResponsesError {
                    code,
                    status,
                    message: scrub_sdk_message(
                        &format!("upstream {code} error: {re}"),
                        api_key,
                        base_url,
                    ),
                    retryable: true,
                }
            } else {
                SdkResponsesError {
                    code: "network",
                    status: last_status,
                    message: scrub_sdk_message(
                        &format!("upstream error: {boxed}"),
                        api_key,
                        base_url,
                    ),
                    retryable: true,
                }
            }
        }
        OpenAIError::InvalidArgument(msg) => SdkResponsesError {
            code: "bad_config",
            status: last_status,
            message: scrub_sdk_message(&msg, api_key, base_url),
            retryable: false,
        },
        other => SdkResponsesError {
            code: "network",
            status: last_status,
            message: scrub_sdk_message(&other.to_string(), api_key, base_url),
            retryable: true,
        },
    }
}

/// Executes a single OpenAI Responses API JSON request via `async_openai::Client`.
pub(crate) async fn execute_responses_via_sdk(
    http: &HttpClient,
    base_url: &str,
    api_key: &str,
    body: &Value,
    timeout_ms: u64,
) -> std::result::Result<Value, SdkResponsesError> {
    let clean_base = base_url.trim().trim_end_matches('/');
    let parsed_url = Url::parse(clean_base).map_err(|_| SdkResponsesError {
        code: "bad_config",
        status: None,
        message: "invalid LLM base URL".to_string(),
        retryable: false,
    })?;
    if !matches!(parsed_url.scheme(), "http" | "https")
        || parsed_url.host_str().is_none()
        || !parsed_url.username().is_empty()
        || parsed_url.password().is_some()
    {
        return Err(SdkResponsesError {
            code: "bad_config",
            status: None,
            message: "LLM base URL must be http(s) without embedded credentials".to_string(),
            retryable: false,
        });
    }
    let host = parsed_url
        .host_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if http.is_offline_external_blocked() && !HttpClient::is_loopback_host(&host) {
        return Err(SdkResponsesError {
            code: "network",
            status: None,
            message: format!("offline test mode: external HTTP blocked for {host}"),
            retryable: false,
        });
    }

    let clean_key = api_key.trim();
    if clean_key.is_empty()
        || clean_key.bytes().any(|b| b < 0x20 || b == 0x7f)
        || reqwest_013::header::HeaderValue::from_str(&format!("Bearer {clean_key}")).is_err()
    {
        return Err(SdkResponsesError {
            code: "bad_config",
            status: None,
            message: "invalid LLM API key".to_string(),
            retryable: false,
        });
    }

    let config = OpenAIConfig::new()
        .with_org_id("")
        .with_project_id("")
        .with_api_base(clean_base)
        .with_api_key(clean_key);
    let last_status = Arc::new(AtomicU16::new(0));
    let reqwest_client = if http.is_offline_external_blocked() {
        SDK_OFFLINE_CLIENT.clone()
    } else {
        SDK_DIRECT_CLIENT.clone()
    };
    let service = SdkResponsesService {
        client: reqwest_client,
        timeout: Duration::from_millis(timeout_ms.max(1)),
        last_status: Arc::clone(&last_status),
    };
    let client = OpenAiClient::with_config(config).with_http_service(service);

    client
        .responses()
        .create_byot::<&Value, Value>(body)
        .await
        .map_err(|err| {
            let status = match last_status.load(Ordering::SeqCst) {
                0 => None,
                s => Some(s),
            };
            map_openai_error(err, status, clean_key, clean_base)
        })
}

#[cfg(test)]
mod tests {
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
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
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
            augment_floorplan_via_llm(&http, &env, None, MIN_1X1_PNG, Some("image/png"), &mut fp, None),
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
}
