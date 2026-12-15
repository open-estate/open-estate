//! Canonical `async-openai` Responses API SDK transport for Open Estate (`POST {base_url}/responses`).
//!
//! All production LLM calls route through this single module so redirects, timeouts,
//! loopback-only test isolation, and secret/URL error scrubbing apply uniformly.

use crate::guardrails::scrub_sensitive_text;
use crate::shared::HttpClient;
use async_openai::config::Config;
use async_openai::error::OpenAIError;
use async_openai::middleware::HttpRequestFactory;
use async_openai::Client as OpenAiClient;
use futures::future::BoxFuture;
use once_cell::sync::Lazy;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use std::fmt;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use url::Url;

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_SUCCESS_BODY_BYTES: usize = 32 * 1024 * 1024;

const SDK_USER_AGENT: &str =
    "OpenEstate-Property-Research/2.0 (US Residential & Commercial Due-Diligence; +https://openestate.org)";

static SDK_DIRECT_CLIENT: Lazy<reqwest_013::Client> = Lazy::new(|| build_sdk_reqwest_client(false));
static SDK_OFFLINE_CLIENT: Lazy<reqwest_013::Client> = Lazy::new(|| build_sdk_reqwest_client(true));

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

impl fmt::Display for SdkResponsesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SdkResponsesError {}

struct SdkConfig {
    api_base: String,
    api_key: SecretString,
}

impl Config for SdkConfig {
    fn headers(&self) -> reqwest_013::header::HeaderMap {
        let mut headers = reqwest_013::header::HeaderMap::new();
        if let Ok(mut auth) = reqwest_013::header::HeaderValue::from_str(&format!(
            "Bearer {}",
            self.api_key.expose_secret()
        )) {
            auth.set_sensitive(true);
            headers.insert(reqwest_013::header::AUTHORIZATION, auth);
        }
        headers
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.api_base, path)
    }

    fn query(&self) -> Vec<(&str, &str)> {
        Vec::new()
    }

    fn api_base(&self) -> &str {
        &self.api_base
    }

    fn api_key(&self) -> &SecretString {
        &self.api_key
    }
}

#[derive(Clone)]
struct ScrubCtx {
    api_key: String,
    base_url: String,
    host: String,
}

#[derive(Clone)]
struct SdkResponsesService {
    client: reqwest_013::Client,
    timeout: Duration,
    last_status: Arc<AtomicU16>,
    scrub: ScrubCtx,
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
        let scrub = self.scrub.clone();
        Box::pin(async move {
            let mut req = factory.build().await?;
            *req.timeout_mut() = Some(timeout);
            req.headers_mut()
                .entry(reqwest_013::header::ACCEPT)
                .or_insert(reqwest_013::header::HeaderValue::from_static(
                    "application/json",
                ));
            let mut resp = client.execute(req).await.map_err(|e| {
                let code = if e.is_timeout() { "timeout" } else { "network" };
                let status = e.status().map(|s| s.as_u16());
                OpenAIError::Boxed(Box::new(SdkResponsesError {
                    code,
                    status,
                    message: scrub_sdk_message(
                        &format!("upstream {code} error: {}", e.without_url()),
                        &scrub,
                    ),
                    retryable: true,
                }))
            })?;
            let status = resp.status();
            let status_u16 = status.as_u16();
            last_status.store(status_u16, Ordering::SeqCst);

            // Buffer & inspect before returning to `async-openai` so non-2xx / non-JSON
            // bodies never hit `async-openai`'s raw `tracing::warn!` / `tracing::error!` logs
            // or unbounded `response.bytes().await`.
            if !status.is_success() {
                let mut err_buf = Vec::new();
                while let Ok(Some(chunk)) = resp.chunk().await {
                    let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(err_buf.len());
                    if remaining == 0 {
                        break;
                    }
                    let take = chunk.len().min(remaining);
                    err_buf.extend_from_slice(&chunk[..take]);
                    if err_buf.len() >= MAX_ERROR_BODY_BYTES {
                        break;
                    }
                }
                let raw_text = String::from_utf8_lossy(&err_buf);
                let parsed = extract_error_message_from_body(&raw_text);
                return Err(OpenAIError::Boxed(Box::new(SdkResponsesError {
                    code: "http",
                    status: Some(status_u16),
                    message: scrub_sdk_message(&format!("HTTP {status_u16}: {parsed}"), &scrub),
                    retryable: status_u16 == 429 || status_u16 >= 500,
                })));
            }

            if resp
                .content_length()
                .is_some_and(|len| len > MAX_SUCCESS_BODY_BYTES as u64)
            {
                return Err(OpenAIError::Boxed(Box::new(SdkResponsesError {
                    code: "bad_response",
                    status: Some(status_u16),
                    message: "upstream response exceeded 32 MiB limit".to_string(),
                    retryable: true,
                })));
            }

            let headers = resp.headers().clone();
            let mut body_buf = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(|e| {
                let code = if e.is_timeout() { "timeout" } else { "network" };
                OpenAIError::Boxed(Box::new(SdkResponsesError {
                    code,
                    status: Some(status_u16),
                    message: scrub_sdk_message(
                        &format!("upstream {code} error: {}", e.without_url()),
                        &scrub,
                    ),
                    retryable: true,
                }))
            })? {
                if body_buf.len().saturating_add(chunk.len()) > MAX_SUCCESS_BODY_BYTES {
                    return Err(OpenAIError::Boxed(Box::new(SdkResponsesError {
                        code: "bad_response",
                        status: Some(status_u16),
                        message: "upstream response exceeded 32 MiB limit".to_string(),
                        retryable: true,
                    })));
                }
                body_buf.extend_from_slice(&chunk);
            }

            if serde_json::from_slice::<Value>(&body_buf).is_err() {
                return Err(OpenAIError::Boxed(Box::new(SdkResponsesError {
                    code: "bad_response",
                    status: Some(status_u16),
                    message: format!("non-JSON upstream response ({} bytes)", body_buf.len()),
                    retryable: true,
                })));
            }

            let mut builder = http::Response::builder().status(status);
            if let Some(hdrs) = builder.headers_mut() {
                hdrs.extend(headers);
            }
            let http_resp = builder.body(body_buf).map_err(|e| {
                OpenAIError::Boxed(Box::new(SdkResponsesError {
                    code: "network",
                    status: Some(status_u16),
                    message: scrub_sdk_message(
                        &format!("failed to reconstruct upstream HTTP response: {e}"),
                        &scrub,
                    ),
                    retryable: true,
                }))
            })?;
            Ok(reqwest_013::Response::from(http_resp))
        })
    }
}

fn scrub_sdk_message(raw: &str, scrub: &ScrubCtx) -> String {
    let mut s = raw.to_string();
    if !scrub.api_key.is_empty() {
        s = s.replace(&scrub.api_key, "[REDACTED]");
    }
    if !scrub.base_url.is_empty() {
        s = s.replace(&scrub.base_url, "[REDACTED_ENDPOINT]");
    }
    if !scrub.host.is_empty() && !HttpClient::is_loopback_host(&scrub.host) {
        s = s.replace(&scrub.host, "[REDACTED_HOST]");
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
                .map(|s| s.chars().take(240).collect())
        })
        .unwrap_or_else(|| raw_text.chars().take(240).collect())
}

fn map_openai_error(
    err: OpenAIError,
    last_status: Option<u16>,
    scrub: &ScrubCtx,
) -> SdkResponsesError {
    match err {
        OpenAIError::Reqwest(e) => {
            let code = if e.is_timeout() { "timeout" } else { "network" };
            let status = e.status().map(|s| s.as_u16()).or(last_status);
            SdkResponsesError {
                code,
                status,
                message: scrub_sdk_message(
                    &format!("upstream {code} error: {}", e.without_url()),
                    scrub,
                ),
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
                message: scrub_sdk_message(&format!("HTTP {status_u16}: {parsed}"), scrub),
                retryable: status_u16 == 429 || status_u16 >= 500,
            }
        }
        OpenAIError::JSONDeserialize(_, raw_text) => {
            if let Some(status_u16) = last_status.filter(|&s| s >= 300) {
                let parsed = extract_error_message_from_body(&raw_text);
                SdkResponsesError {
                    code: "http",
                    status: Some(status_u16),
                    message: scrub_sdk_message(&format!("HTTP {status_u16}: {parsed}"), scrub),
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
            if let Some(sdk_err) = boxed.downcast_ref::<SdkResponsesError>() {
                sdk_err.clone()
            } else {
                match boxed.downcast::<reqwest_013::Error>() {
                    Ok(re) => {
                        let code = if re.is_timeout() {
                            "timeout"
                        } else {
                            "network"
                        };
                        let status = re.status().map(|s| s.as_u16()).or(last_status);
                        SdkResponsesError {
                            code,
                            status,
                            message: scrub_sdk_message(
                                &format!("upstream {code} error: {}", re.without_url()),
                                scrub,
                            ),
                            retryable: true,
                        }
                    }
                    Err(boxed) => SdkResponsesError {
                        code: "network",
                        status: last_status,
                        message: scrub_sdk_message(&format!("upstream error: {boxed}"), scrub),
                        retryable: true,
                    },
                }
            }
        }
        OpenAIError::InvalidArgument(msg) => SdkResponsesError {
            code: "bad_config",
            status: last_status,
            message: scrub_sdk_message(&msg, scrub),
            retryable: false,
        },
        other => SdkResponsesError {
            code: "network",
            status: last_status,
            message: scrub_sdk_message(&other.to_string(), scrub),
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
    if base_url.bytes().any(|b| b <= 0x20 || b >= 0x7f)
        || base_url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(SdkResponsesError {
            code: "bad_config",
            status: None,
            message: "invalid LLM base URL".to_string(),
            retryable: false,
        });
    }
    let clean_base = base_url.trim_end_matches('/');
    let after_scheme = clean_base
        .get(..7)
        .filter(|s| s.eq_ignore_ascii_case("http://"))
        .map(|_| &clean_base[7..])
        .or_else(|| {
            clean_base
                .get(..8)
                .filter(|s| s.eq_ignore_ascii_case("https://"))
                .map(|_| &clean_base[8..])
        })
        .ok_or_else(|| SdkResponsesError {
            code: "bad_config",
            status: None,
            message: "LLM base URL must start with http:// or https://".to_string(),
            retryable: false,
        })?;
    let authority_part = after_scheme.split('/').next().unwrap_or("");
    if authority_part.is_empty()
        || clean_base.contains(['?', '#', '\\'])
        || authority_part.contains('@')
    {
        return Err(SdkResponsesError {
            code: "bad_config",
            status: None,
            message: "LLM base URL must not contain credentials, query, or fragment".to_string(),
            retryable: false,
        });
    }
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
        || parsed_url.query().is_some()
        || parsed_url.fragment().is_some()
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

    if api_key.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return Err(SdkResponsesError {
            code: "bad_config",
            status: None,
            message: "invalid LLM API key".to_string(),
            retryable: false,
        });
    }
    let clean_key = api_key;
    if clean_key.is_empty()
        || reqwest_013::header::HeaderValue::from_str(&format!("Bearer {clean_key}")).is_err()
    {
        return Err(SdkResponsesError {
            code: "bad_config",
            status: None,
            message: "invalid LLM API key".to_string(),
            retryable: false,
        });
    }

    let scrub = ScrubCtx {
        api_key: clean_key.to_string(),
        base_url: clean_base.to_string(),
        host,
    };
    let config = SdkConfig {
        api_base: clean_base.to_string(),
        api_key: SecretString::from(clean_key.to_string()),
    };
    let last_status = Arc::new(AtomicU16::new(0));
    let reqwest_client = if http.is_offline_external_blocked() {
        SDK_OFFLINE_CLIENT.clone()
    } else {
        SDK_DIRECT_CLIENT.clone()
    };
    let service = SdkResponsesService {
        client: reqwest_client.clone(),
        timeout: Duration::from_millis(timeout_ms.max(1)),
        last_status: Arc::clone(&last_status),
        scrub: scrub.clone(),
    };
    let client = OpenAiClient::build(reqwest_client, config).with_http_service(service);

    client
        .responses()
        .create_byot::<&Value, Value>(body)
        .await
        .map_err(|err| {
            let status = match last_status.load(Ordering::SeqCst) {
                0 => None,
                s => Some(s),
            };
            map_openai_error(err, status, &scrub)
        })
}

#[cfg(test)]
#[path = "responses_sdk_tests.rs"]
mod tests;
