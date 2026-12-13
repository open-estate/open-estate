//! Axum HTTP handlers for interactive AI report endpoints (`POST /api/report/:slug/slides`
//! and `POST /api/report/:slug/artifact`), keeping web/HTTP concerns in `crate::web` rather
//! than inside domain modules under `crate::ai`.

use crate::ai::artifact_canvas::{
    detect_lang, generate_llm_artifact_with_prompt, validate_artifact_prompt,
};
use crate::ai::lease_review::{run_lease_review, LeaseReviewRequest};
use crate::ai::pdf::UploadedDocInput;
use crate::ai::slides::{
    generate_llm_walkthrough_slides_with_prompt, is_valid_walkthrough_deck,
    scrub_walkthrough_deck_value,
};
use crate::db::{
    extract_section_json, make_report_section_envelope, CachedReportRecord, ReportHeaderProto,
    ReportSectionKind,
};
use crate::guardrails::{
    clean_untrusted_text, enforce_allowed_body_keys, validate_slug_param, verify_same_origin,
    verify_same_origin_no_ct, GuardrailError,
};
use crate::modules::renter_intel::RenterInputOverrides;
use crate::shared::{is_truthy_flag, now_unix_secs, sanitize_user_warnings};
use crate::web::cdn_cache::raw_query_has_share_or_api_key;
use crate::web::hooks::{authorize_cached_report, authorize_narrow_report};
use crate::web::http_util::{
    anyhow_error_to_response, guardrail_error_to_response, json_response, parse_json_body,
    req_host_str,
};
use crate::web::internal_auth::{has_valid_configured_key_auth, resolve_trusted_client_id};
use crate::web::orchestrator::DbLlmCache;
use crate::web::render::{
    apply_renter_overrides_to_report, extract_renter_overrides_from_value,
    localize_report_value_for_brand,
};
use crate::web::server::{parse_uploaded_docs, resolve_client_ip_from_req, AppState};
use axum::{
    body::Bytes,
    extract::{
        rejection::BytesRejection, FromRequest, Multipart, Path as AxumPath, Query, RawQuery,
        Request, State,
    },
    http::{header, Extensions, HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Deserialize;
use serde_json::{json, Value};

/// Validates same-origin, JSON body bounds, allowed keys, and slug parameter for
/// `POST /api/report/:slug/*` AI endpoints without decompressing the 409 KB report up front.
fn validate_report_json_post_preamble(
    state: &AppState,
    headers: &HeaderMap,
    slug: &str,
    raw_body: std::result::Result<Bytes, BytesRejection>,
    allowed_keys: &[&str],
) -> std::result::Result<(String, Value), Response> {
    if let Err(ge) = verify_same_origin(headers, req_host_str(headers), &state.env) {
        return Err(guardrail_error_to_response(ge));
    }
    let body = parse_json_body(raw_body, 8, 200)?;
    if let Err(ge) = enforce_allowed_body_keys(&body, allowed_keys) {
        return Err(guardrail_error_to_response(ge));
    }
    let clean_slug = match validate_slug_param(slug) {
        Ok(s) => s,
        Err(ge) => return Err(guardrail_error_to_response(ge)),
    };
    Ok((clean_slug, body))
}

fn extract_walkthrough_slides_from_section(sec_val: &Value) -> Option<&Value> {
    sec_val
        .pointer("/root/walkthroughSlides")
        .or_else(|| sec_val.get("walkthroughSlides"))
        .or_else(|| sec_val.get("slides").map(|_| sec_val))
}

/// Production Axum route handler for `POST /api/report/:slug/slides`.
///
/// Uses narrow `get_report_header` (~240 B) + `get_report_section(WalkthroughSlides)` (~2.5 KB)
/// on cached hits and persists generated decks via `put_report_section` (~2.5 KB write instead of
/// 904 KB full-report RMW), falling back to full `authorize_cached_report` only when private or
/// generating slides from report modules.
pub async fn handle_report_slides_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    RawQuery(raw_query): RawQuery,
    AxumPath(slug): AxumPath<String>,
    raw_body: std::result::Result<Bytes, BytesRejection>,
) -> Response {
    let raw_q_str = raw_query.as_deref().unwrap_or("");
    let (clean_slug, body) = match validate_report_json_post_preamble(
        &state,
        &headers,
        &slug,
        raw_body,
        &["refresh"],
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let private_reports = state
        .env
        .get("PRIVATE_REPORTS_REQUIRED")
        .map(is_truthy_flag)
        .unwrap_or(false);
    let mut hdr_opt: Option<ReportHeaderProto> =
        if !private_reports && !raw_query_has_share_or_api_key(raw_q_str) {
            state.db.get_report_header(&clean_slug).await.ok().flatten()
        } else {
            None
        };
    let mut preloaded_rec: Option<CachedReportRecord> = None;
    if let Some(ref hdr) = hdr_opt {
        if let Err(resp) = authorize_narrow_report(
            &state,
            &hdr.slug,
            Some(hdr),
            json!({ "meta": { "displayAddress": hdr.display_address } }),
            &headers,
            raw_q_str,
            false,
        )
        .await
        {
            return resp;
        }
    } else {
        match authorize_cached_report(&state, &clean_slug, &headers, raw_q_str, false).await {
            Ok(auth) => {
                let rec = auth.record;
                hdr_opt = state.db.get_report_header(&rec.slug).await.ok().flatten();
                preloaded_rec = Some(rec);
            }
            Err(resp) => return resp,
        }
    }

    let ip = resolve_client_ip_from_req(&state, &headers, &extensions);
    let _ai_permit = match state.shield.acquire_ai(&ip, "slides") {
        Ok(p) => p,
        Err(ge) => return guardrail_error_to_response(ge),
    };

    let refresh = body
        .get("refresh")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if !refresh {
        if let Some(ref hdr) = hdr_opt {
            let slides_bit = 1_i32 << (ReportSectionKind::ReportSectionWalkthroughSlides as u32);
            if (hdr.section_mask & slides_bit) != 0 {
                if let Ok(Some(sec_env)) = state
                    .db
                    .get_report_section(&hdr.slug, ReportSectionKind::ReportSectionWalkthroughSlides)
                    .await
                {
                    if let Ok(sec_val) = extract_section_json(&sec_env) {
                        if let Some(existing) = extract_walkthrough_slides_from_section(&sec_val) {
                            let is_ai = existing.get("synthesisMode").and_then(|v| v.as_str())
                                == Some("ai_enhanced");
                            if is_ai && is_valid_walkthrough_deck(existing) {
                                let mut deck = existing.clone();
                                scrub_walkthrough_deck_value(&mut deck);
                                return json_response(
                                    StatusCode::OK,
                                    json!({
                                        "ok": true,
                                        "slug": hdr.slug,
                                        "walkthroughSlides": deck
                                    }),
                                );
                            }
                        }
                    }
                }
            }
        } else if let Some(ref rec) = preloaded_rec {
            if let Some(existing) = rec.report.get("walkthroughSlides") {
                let is_ai =
                    existing.get("synthesisMode").and_then(|v| v.as_str()) == Some("ai_enhanced");
                if is_ai && is_valid_walkthrough_deck(existing) {
                    let mut deck = existing.clone();
                    scrub_walkthrough_deck_value(&mut deck);
                    return json_response(
                        StatusCode::OK,
                        json!({
                            "ok": true,
                            "slug": rec.slug,
                            "walkthroughSlides": deck
                        }),
                    );
                }
            }
        }
    }

    let lookup_slug = hdr_opt
        .as_ref()
        .map(|h| h.slug.as_str())
        .unwrap_or(&clean_slug);
    let rec = match preloaded_rec {
        Some(r) => r,
        None => match authorize_cached_report(&state, lookup_slug, &headers, raw_q_str, false).await {
            Ok(auth) => auth.record,
            Err(resp) => return resp,
        },
    };
    let ai_prompts = state.db.load_ai_prompt_settings().await;
    let llm_cache = DbLlmCache(state.db.clone());
    let mut deck = generate_llm_walkthrough_slides_with_prompt(
        &state.http,
        &state.env,
        &rec.report,
        Some(&llm_cache),
        refresh,
        ai_prompts.slides_system_prompt.as_deref(),
    )
    .await;
    scrub_walkthrough_deck_value(&mut deck);

    let target_hdr = match hdr_opt {
        Some(h) if h.report_id > 0 => Some(h),
        _ => state.db.get_report_header(&rec.slug).await.ok().flatten(),
    };
    if let Some(hdr) = target_hdr.filter(|h| h.report_id > 0) {
        if let Ok(sec_env) = make_report_section_envelope(
            ReportSectionKind::ReportSectionWalkthroughSlides,
            &[("walkthroughSlides", &deck)],
            &[],
            now_unix_secs(),
        ) {
            let _ = state
                .db
                .put_report_section(
                    hdr.report_id,
                    ReportSectionKind::ReportSectionWalkthroughSlides,
                    &sec_env,
                )
                .await;
        }
    } else {
        let mut updated = rec.report.clone();
        if let Some(obj) = updated.as_object_mut() {
            obj.insert("walkthroughSlides".to_string(), deck.clone());
        }
        let _ = state.db.put_cached_report(&rec.slug, &updated, None).await;
    }

    json_response(
        StatusCode::OK,
        json!({
            "ok": true,
            "slug": rec.slug,
            "walkthroughSlides": deck
        }),
    )
}

/// Production Axum route handler for `POST /api/report/:slug/artifact`.
pub async fn handle_report_artifact_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    RawQuery(raw_query): RawQuery,
    AxumPath(slug): AxumPath<String>,
    raw_body: std::result::Result<Bytes, BytesRejection>,
) -> Response {
    let raw_q_str = raw_query.as_deref().unwrap_or("");
    let (clean_slug, body) = match validate_report_json_post_preamble(
        &state,
        &headers,
        &slug,
        raw_body,
        &["prompt", "lang"],
    ) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    let private_reports = state
        .env
        .get("PRIVATE_REPORTS_REQUIRED")
        .map(is_truthy_flag)
        .unwrap_or(false);
    let hdr_opt = if !private_reports && !raw_query_has_share_or_api_key(raw_q_str) {
        state.db.get_report_header(&clean_slug).await.ok().flatten()
    } else {
        None
    };
    let mut preloaded_rec: Option<CachedReportRecord> = None;
    let address_for_guard = if let Some(ref hdr) = hdr_opt {
        if let Err(resp) = authorize_narrow_report(
            &state,
            &hdr.slug,
            Some(hdr),
            json!({ "meta": { "displayAddress": hdr.display_address } }),
            &headers,
            raw_q_str,
            false,
        )
        .await
        {
            return resp;
        }
        hdr.display_address.clone()
    } else {
        match authorize_cached_report(&state, &clean_slug, &headers, raw_q_str, false).await {
            Ok(auth) => {
                let rec = auth.record;
                let addr = rec
                    .report
                    .pointer("/meta/displayAddress")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&rec.display_address)
                    .to_string();
                preloaded_rec = Some(rec);
                addr
            }
            Err(resp) => return resp,
        }
    };

    let raw_prompt = body
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let explicit_lang = body.get("lang").and_then(|v| v.as_str());
    let lang = detect_lang(explicit_lang, raw_prompt);

    let clean_prompt = match validate_artifact_prompt(raw_prompt, &address_for_guard, lang) {
        Ok(p) => p,
        Err(ge) => return guardrail_error_to_response(ge),
    };

    let ip = resolve_client_ip_from_req(&state, &headers, &extensions);
    let _permit = match state.shield.acquire_ai(&ip, "artifact") {
        Ok(p) => p,
        Err(ge) => return guardrail_error_to_response(ge),
    };

    let rec = match preloaded_rec {
        Some(r) => r,
        None => match authorize_cached_report(&state, &clean_slug, &headers, raw_q_str, false).await {
            Ok(auth) => auth.record,
            Err(resp) => return resp,
        },
    };
    let ai_prompts = state.db.load_ai_prompt_settings().await;
    let cache = DbLlmCache(state.db.clone());
    let artifact = generate_llm_artifact_with_prompt(
        &state.http,
        &state.env,
        &rec.report,
        &clean_prompt,
        lang.code(),
        Some(&cache),
        ai_prompts.artifact_system_prompt.as_deref(),
    )
    .await;

    json_response(
        StatusCode::OK,
        json!({
            "ok": true,
            "slug": clean_slug,
            "artifact": artifact,
        }),
    )
}

const ALLOWED_RENTER_INPUT_KEYS: &[&str] = &[
    "mode",
    "askingRent",
    "asking_rent",
    "deposit",
    "securityDeposit",
    "security_deposit",
    "leaseMonths",
    "lease_months",
    "petRent",
    "pet_rent",
    "parkingFee",
    "parking_fee",
    "otherFees",
    "other_fees",
    "petDeposit",
    "pet_deposit",
    "adminAppFees",
    "admin_app_fees",
    "lastMonthRequired",
    "last_month_required",
    "concessionMonthsFree",
    "concession_months_free",
    "includedUtilities",
    "included_utilities",
    "unitSqft",
    "unit_sqft",
    "unitBeds",
    "unit_beds",
    "unitBaths",
    "unit_baths",
];

const ALLOWED_RENTER_RECALC_KEYS: &[&str] = &[
    "slug",
    "report",
    "rentalInputs",
    "rental_inputs",
    "overrides",
    "mode",
    "askingRent",
    "asking_rent",
    "deposit",
    "securityDeposit",
    "security_deposit",
    "leaseMonths",
    "lease_months",
    "petRent",
    "pet_rent",
    "parkingFee",
    "parking_fee",
    "otherFees",
    "other_fees",
    "petDeposit",
    "pet_deposit",
    "adminAppFees",
    "admin_app_fees",
    "lastMonthRequired",
    "last_month_required",
    "concessionMonthsFree",
    "concession_months_free",
    "includedUtilities",
    "included_utilities",
    "unitSqft",
    "unit_sqft",
    "unitBeds",
    "unit_beds",
    "unitBaths",
    "unit_baths",
];

fn validate_strict_renter_input_obj(obj: &serde_json::Map<String, Value>) -> Result<(), GuardrailError> {
    let check_num = |keys: &[&str], label: &str, min_v: f64, max_v: f64| -> Result<Option<f64>, GuardrailError> {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                if v.is_null() {
                    return Ok(None);
                }
                let parsed = if let Some(n) = v.as_f64() {
                    Some(n)
                } else if let Some(i) = v.as_i64() {
                    Some(i as f64)
                } else if let Some(s) = v.as_str() {
                    let t = s.trim();
                    if t.is_empty() {
                        return Ok(None);
                    }
                    t.parse::<f64>().ok()
                } else {
                    None
                };
                let Some(n) = parsed.filter(|x| x.is_finite()) else {
                    return Err(GuardrailError::new(
                        "INVALID_RENTAL_INPUT",
                        format!("`{label}` must be a finite number."),
                        400,
                    ));
                };
                if n < min_v || n > max_v {
                    return Err(GuardrailError::new(
                        "INVALID_RENTAL_INPUT",
                        format!("`{label}` must be between {min_v} and {max_v}."),
                        400,
                    ));
                }
                return Ok(Some(n));
            }
        }
        Ok(None)
    };

    check_num(&["askingRent", "asking_rent"], "askingRent", 1.0, 250_000.0)?;
    check_num(
        &["deposit", "securityDeposit", "security_deposit"],
        "deposit",
        0.0,
        1_000_000.0,
    )?;
    let lease_months = check_num(&["leaseMonths", "lease_months"], "leaseMonths", 1.0, 120.0)?;
    check_num(&["petRent", "pet_rent"], "petRent", 0.0, 10_000.0)?;
    check_num(&["parkingFee", "parking_fee"], "parkingFee", 0.0, 10_000.0)?;
    check_num(&["otherFees", "other_fees"], "otherFees", 0.0, 50_000.0)?;
    check_num(&["petDeposit", "pet_deposit"], "petDeposit", 0.0, 50_000.0)?;
    check_num(
        &["adminAppFees", "admin_app_fees"],
        "adminAppFees",
        0.0,
        50_000.0,
    )?;
    let max_free = lease_months.unwrap_or(12.0).min(12.0);
    check_num(
        &["concessionMonthsFree", "concession_months_free"],
        "concessionMonthsFree",
        0.0,
        max_free,
    )?;
    check_num(&["unitSqft", "unit_sqft"], "unitSqft", 50.0, 50_000.0)?;
    check_num(&["unitBeds", "unit_beds"], "unitBeds", 0.0, 20.0)?;
    check_num(&["unitBaths", "unit_baths"], "unitBaths", 0.0, 20.0)?;

    if let Some(m) = obj.get("mode").filter(|v| !v.is_null()) {
        let Some(ms) = m.as_str() else {
            return Err(GuardrailError::new(
                "INVALID_RENTAL_INPUT",
                "`mode` must be a string ('rental' or 'standard').",
                400,
            ));
        };
        let lc = ms.trim().to_ascii_lowercase();
        if !matches!(lc.as_str(), "" | "rental" | "renter" | "rent" | "standard" | "buyer" | "buy") {
            return Err(GuardrailError::new(
                "INVALID_RENTAL_INPUT",
                "`mode` must be 'rental' or 'standard'.",
                400,
            ));
        }
    }

    if let Some(inc) = obj
        .get("includedUtilities")
        .or_else(|| obj.get("included_utilities"))
        .filter(|v| !v.is_null())
    {
        if let Some(arr) = inc.as_array() {
            if arr.len() > 24 || !arr.iter().all(|x| x.is_string()) {
                return Err(GuardrailError::new(
                    "INVALID_RENTAL_INPUT",
                    "`includedUtilities` must be an array of up to 24 utility names or a CSV string.",
                    400,
                ));
            }
        } else if !inc.is_string() {
            return Err(GuardrailError::new(
                "INVALID_RENTAL_INPUT",
                "`includedUtilities` must be an array of strings or a CSV string.",
                400,
            ));
        }
    }

    Ok(())
}

/// Interactive deterministic renter-cost recalculation endpoint:
/// `POST /api/renter-intel/recalc`
/// Accepts `{ slug?: String, report?: Value, rentalInputs: RenterInputOverrides }` (or flat keys),
/// runs `build_renter_intel_deterministic` with ZERO external calls, and returns sanitized JSON.
pub async fn handle_renter_intel_recalc_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    raw_body: std::result::Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(ge) = verify_same_origin(&headers, req_host_str(&headers), &state.env) {
        return guardrail_error_to_response(ge);
    }
    let body = match parse_json_body(raw_body, 20, 40_000) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(ge) = enforce_allowed_body_keys(&body, ALLOWED_RENTER_RECALC_KEYS) {
        return guardrail_error_to_response(ge);
    }

    if let Some(nested) = body
        .get("rentalInputs")
        .or_else(|| body.get("rental_inputs"))
        .or_else(|| body.get("overrides"))
        .filter(|v| !v.is_null())
    {
        if !nested.is_object() {
            return guardrail_error_to_response(GuardrailError::new(
                "INVALID_RENTAL_INPUT",
                "`rentalInputs` must be a JSON object.",
                400,
            ));
        }
        if let Err(ge) = enforce_allowed_body_keys(nested, ALLOWED_RENTER_INPUT_KEYS) {
            return guardrail_error_to_response(ge);
        }
        if let Some(nobj) = nested.as_object() {
            if let Err(ge) = validate_strict_renter_input_obj(nobj) {
                return guardrail_error_to_response(ge);
            }
        }
    }
    if let Some(top_obj) = body.as_object() {
        if let Err(ge) = validate_strict_renter_input_obj(top_obj) {
            return guardrail_error_to_response(ge);
        }
    }

    let raw_q_str = raw_query.as_deref().unwrap_or("");
    let raw_slug = body
        .get("slug")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let inline_report = body.get("report").filter(|v| v.is_object()).cloned();

    let (mut target_report, resolved_slug) = if let Some(sr) = raw_slug {
        let clean_slug = match validate_slug_param(sr) {
            Ok(s) => s,
            Err(ge) => return guardrail_error_to_response(ge),
        };
        match authorize_cached_report(&state, &clean_slug, &headers, raw_q_str, false).await {
            Ok(auth) => (auth.record.report, Some(auth.record.slug)),
            Err(err_resp) if err_resp.status() == StatusCode::NOT_FOUND => {
                if let Some(rep) = inline_report {
                    (rep, Some(clean_slug))
                } else {
                    return err_resp;
                }
            }
            Err(err_resp) => return err_resp,
        }
    } else if let Some(rep) = inline_report {
        let sl = rep
            .pointer("/meta/slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        (rep, sl)
    } else {
        return guardrail_error_to_response(GuardrailError::new(
            "MISSING_REPORT_CONTEXT",
            "Provide `slug` or an inline `report` object to recalculate renter intelligence.",
            400,
        ));
    };

    let overrides = extract_renter_overrides_from_value(&body).unwrap_or_else(|| RenterInputOverrides {
        mode: Some("rental".to_string()),
        ..Default::default()
    });
    let ri_out = apply_renter_overrides_to_report(&mut target_report, &overrides);
    let mut renter_intel_data = ri_out.data;
    localize_report_value_for_brand(
        &mut renter_intel_data,
        &state.env.brand_name(),
        &state.env.brand_domain(),
    );
    let renter_summary = crate::web::summary::build_renter_summary(&target_report);
    let clean_warnings = sanitize_user_warnings(&ri_out.warnings);

    let mut resp = json_response(
        StatusCode::OK,
        json!({
            "ok": true,
            "slug": resolved_slug,
            "rentalInputs": target_report.get("rentalInputs").cloned().unwrap_or(Value::Null),
            "renterIntel": renter_intel_data,
            "renterSummary": renter_summary,
            "warnings": clean_warnings,
        }),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store, max-age=0"),
    );
    resp
}

#[derive(Deserialize, Default)]
pub struct LeaseReviewGetQuery {
    pub slug: Option<String>,
}

/// `GET /api/lease-review?slug=...` — reloads the caller's saved per-client lease review.
pub async fn handle_lease_review_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LeaseReviewGetQuery>,
) -> Response {
    let clean_slug: String = q
        .slug
        .as_deref()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase();
    let cid = resolve_trusted_client_id(&state, &headers).await;
    let data = match (clean_slug.is_empty(), cid) {
        (false, Some(c)) => state
            .db
            .get_client_doc_review("lease", &clean_slug, &c)
            .await
            .ok()
            .flatten(),
        _ => None,
    };
    let mut resp = json_response(
        StatusCode::OK,
        json!({
            "ok": true,
            "slug": (!clean_slug.is_empty()).then_some(clean_slug),
            "data": data,
            "leaseReview": data,
        }),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store, max-age=0"),
    );
    resp
}

const MAX_LEASE_UPLOAD_FILES: usize = 6;
const MAX_LEASE_SINGLE_FILE_BYTES: usize = 15 * 1024 * 1024;
const MAX_LEASE_TOTAL_UPLOAD_BYTES: usize = 32 * 1024 * 1024;

struct ParsedLeasePayload {
    slug: Option<String>,
    documents: Vec<UploadedDocInput>,
    state_override: Option<String>,
    city_override: Option<String>,
    asking_rent_override: Option<f64>,
    attach_to_report: bool,
}

fn sanitize_upload_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("uploaded-lease.pdf")
        .trim();
    let clean: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '<' && *c != '>')
        .take(160)
        .collect();
    if clean.is_empty() {
        "uploaded-lease.pdf".to_string()
    } else {
        clean
    }
}

static LEASE_FORBIDDEN_MODEL_RE: once_cell::sync::Lazy<regex::Regex> =
    once_cell::sync::Lazy::new(|| {
        regex::Regex::new(
            r"(?i)\b(?:llm:)?(?:gpt-[a-z0-9._@-]+|claude-[a-z0-9._@-]+|gemini-[a-z0-9._@-]+|fable-[a-z0-9._@-]+|deterministic-fallback)\b",
        )
        .expect("valid LEASE_FORBIDDEN_MODEL_RE")
    });

fn scrub_lease_response_value(val: &mut Value) {
    match val {
        Value::Object(map) => {
            map.remove("fallbackUsed");
            map.remove("aiModel");
            if let Some(m) = map.get("model").and_then(Value::as_str) {
                if LEASE_FORBIDDEN_MODEL_RE.is_match(m) {
                    map.remove("model");
                }
            }
            for v in map.values_mut() {
                scrub_lease_response_value(v);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                scrub_lease_response_value(v);
            }
        }
        Value::String(s) => {
            if LEASE_FORBIDDEN_MODEL_RE.is_match(s) {
                *s = LEASE_FORBIDDEN_MODEL_RE
                    .replace_all(s, "automated-analysis")
                    .into_owned();
            }
        }
        _ => {}
    }
}

async fn parse_lease_multipart(
    mut multipart: Multipart,
) -> std::result::Result<ParsedLeasePayload, Response> {
    let mut slug: Option<String> = None;
    let mut state_override: Option<String> = None;
    let mut city_override: Option<String> = None;
    let mut asking_rent_override: Option<f64> = None;
    let mut attach_to_report = false;
    let mut doc_name_hint: Option<String> = None;
    let mut inline_text: Option<String> = None;
    let mut documents: Vec<UploadedDocInput> = Vec::new();
    let mut total_bytes: usize = 0;

    while let Some(field) = multipart.next_field().await.map_err(|e| {
        guardrail_error_to_response(GuardrailError::new(
            "INVALID_MULTIPART",
            format!("Malformed multipart lease upload: {e}"),
            400,
        ))
    })? {
        let field_name = field.name().unwrap_or("").trim().to_ascii_lowercase();
        let file_name_opt = field.file_name().map(sanitize_upload_filename);
        let content_type = field
            .content_type()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        let is_file_field = file_name_opt.is_some()
            || matches!(
                field_name.as_str(),
                "file" | "files" | "document" | "documents" | "lease" | "pdf"
            );

        let bytes = field.bytes().await.map_err(|e| {
            guardrail_error_to_response(GuardrailError::new(
                "UPLOAD_TOO_LARGE",
                format!("Failed to read uploaded field: {e}"),
                413,
            ))
        })?;

        if is_file_field {
            if documents.len() >= MAX_LEASE_UPLOAD_FILES {
                return Err(guardrail_error_to_response(GuardrailError::new(
                    "TOO_MANY_DOCUMENTS",
                    format!("At most {MAX_LEASE_UPLOAD_FILES} lease documents may be uploaded at once."),
                    400,
                )));
            }
            if bytes.is_empty() {
                continue;
            }
            if bytes.len() > MAX_LEASE_SINGLE_FILE_BYTES {
                return Err(guardrail_error_to_response(GuardrailError::new(
                    "UPLOAD_TOO_LARGE",
                    "Uploaded lease document exceeds the 15 MB per-file limit.",
                    413,
                )));
            }
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > MAX_LEASE_TOTAL_UPLOAD_BYTES {
                return Err(guardrail_error_to_response(GuardrailError::new(
                    "UPLOAD_TOO_LARGE",
                    "Total uploaded lease size exceeds the 32 MB limit.",
                    413,
                )));
            }
            let name = file_name_opt.unwrap_or_else(|| "uploaded-lease.pdf".to_string());
            let looks_pdf = bytes.starts_with(b"%PDF-");
            let looks_text = !looks_pdf
                && (name.to_ascii_lowercase().ends_with(".txt")
                    || name.to_ascii_lowercase().ends_with(".md")
                    || content_type.starts_with("text/"));
            if looks_text {
                if let Ok(txt) = std::str::from_utf8(&bytes) {
                    documents.push(UploadedDocInput {
                        name,
                        text: Some(txt.to_string()),
                        base64: None,
                    });
                    continue;
                }
            }
            documents.push(UploadedDocInput {
                name,
                text: None,
                base64: Some(B64.encode(&bytes)),
            });
        } else {
            if bytes.len() > 2 * 1024 * 1024 {
                return Err(guardrail_error_to_response(GuardrailError::new(
                    "UPLOAD_TOO_LARGE",
                    "Lease text field exceeds maximum allowed length.",
                    413,
                )));
            }
            let text_val = String::from_utf8_lossy(&bytes).trim().to_string();
            if text_val.is_empty() {
                continue;
            }
            match field_name.as_str() {
                "slug" => slug = Some(text_val),
                "state" => state_override = Some(clean_untrusted_text(&text_val, 40)),
                "city" => city_override = Some(clean_untrusted_text(&text_val, 80)),
                "askingrent" | "asking_rent" => {
                    let parsed = text_val.parse::<f64>().map_err(|_| {
                        guardrail_error_to_response(GuardrailError::new(
                            "INVALID_RENTAL_INPUT",
                            "`askingRent` must be a valid positive number.",
                            400,
                        ))
                    })?;
                    asking_rent_override = Some(parsed);
                }
                "attachtoreport" | "attach_to_report" => {
                    attach_to_report = is_truthy_flag(&text_val);
                }
                "filename" | "docname" | "name" => {
                    doc_name_hint = Some(sanitize_upload_filename(&text_val));
                }
                "text" | "leasetext" | "lease_text" => {
                    inline_text = Some(text_val);
                }
                _ => {}
            }
        }
    }

    if let Some(txt) = inline_text.filter(|t| !t.is_empty()) {
        if documents.len() < MAX_LEASE_UPLOAD_FILES {
            documents.push(UploadedDocInput {
                name: doc_name_hint.unwrap_or_else(|| "pasted-lease.txt".to_string()),
                text: Some(txt),
                base64: None,
            });
        }
    }

    Ok(ParsedLeasePayload {
        slug,
        documents,
        state_override,
        city_override,
        asking_rent_override,
        attach_to_report,
    })
}

fn parse_lease_json(body: &Value) -> std::result::Result<ParsedLeasePayload, Response> {
    if let Err(ge) = enforce_allowed_body_keys(
        body,
        &[
            "slug",
            "documents",
            "text",
            "leaseText",
            "lease_text",
            "fileName",
            "docName",
            "state",
            "city",
            "askingRent",
            "asking_rent",
            "attachToReport",
            "attach_to_report",
        ],
    ) {
        return Err(guardrail_error_to_response(ge));
    }

    let mut documents = if body.get("documents").is_some() {
        parse_uploaded_docs(body).map_err(guardrail_error_to_response)?
    } else {
        Vec::new()
    };

    if let Some(raw_text) = body
        .get("text")
        .or_else(|| body.get("leaseText"))
        .or_else(|| body.get("lease_text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let doc_name = body
            .get("fileName")
            .or_else(|| body.get("docName"))
            .and_then(Value::as_str)
            .map(sanitize_upload_filename)
            .unwrap_or_else(|| "pasted-lease.txt".to_string());
        documents.push(UploadedDocInput {
            name: doc_name,
            text: Some(raw_text.to_string()),
            base64: None,
        });
    }

    let slug = body
        .get("slug")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let state_override = body
        .get("state")
        .and_then(Value::as_str)
        .map(|s| clean_untrusted_text(s, 40))
        .filter(|s| !s.is_empty());
    let city_override = body
        .get("city")
        .and_then(Value::as_str)
        .map(|s| clean_untrusted_text(s, 80))
        .filter(|s| !s.is_empty());
    let asking_rent_override = body
        .get("askingRent")
        .or_else(|| body.get("asking_rent"))
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_f64()
                .or_else(|| v.as_i64().map(|i| i as f64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                .ok_or_else(|| {
                    guardrail_error_to_response(GuardrailError::new(
                        "INVALID_RENTAL_INPUT",
                        "`askingRent` must be a valid positive number.",
                        400,
                    ))
                })
        })
        .transpose()?;
    let attach_to_report = body
        .get("attachToReport")
        .or_else(|| body.get("attach_to_report"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(ParsedLeasePayload {
        slug,
        documents,
        state_override,
        city_override,
        asking_rent_override,
        attach_to_report,
    })
}

/// AI Residential Lease Agreement Review endpoint: `POST /api/lease-review`.
/// Mirrors `POST /api/hoa-review` with BOTH `multipart/form-data` (PDF/text upload) AND
/// `application/json` (`{ slug?, documents, text?, state?, city?, askingRent?, attachToReport? }`),
/// enforcing same-origin, upload size/count limits, paywall/entitlement checks, defense-shield
/// rate limiting (`"lease"` bucket), PII redaction, and public-record cross-checks.
pub async fn handle_lease_review_post(
    State(state): State<AppState>,
    extensions: Extensions,
    RawQuery(raw_query): RawQuery,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    let req_host = req_host_str(&headers);
    if let Err(ge) = verify_same_origin_no_ct(&headers, req_host, &state.env) {
        return guardrail_error_to_response(ge);
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let parsed = if content_type.contains("multipart/form-data") {
        let mp = match Multipart::from_request(req, &state).await {
            Ok(m) => m,
            Err(err) => {
                return guardrail_error_to_response(GuardrailError::new(
                    "INVALID_MULTIPART",
                    format!("Could not read multipart upload: {err}"),
                    400,
                ));
            }
        };
        match parse_lease_multipart(mp).await {
            Ok(p) => p,
            Err(resp) => return resp,
        }
    } else if content_type.contains("application/json") {
        let raw_bytes = Bytes::from_request(req, &state).await;
        let body = match parse_json_body(raw_bytes, 16, 10_000) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        match parse_lease_json(&body) {
            Ok(p) => p,
            Err(resp) => return resp,
        }
    } else {
        return guardrail_error_to_response(GuardrailError::new(
            "INVALID_CONTENT_TYPE",
            "Content-Type must be application/json or multipart/form-data.",
            415,
        ));
    };

    if parsed.documents.is_empty() {
        return guardrail_error_to_response(GuardrailError::new(
            "INVALID_DOCUMENTS",
            "Upload at least one lease PDF/text file or paste lease text in `documents` / `text`.",
            400,
        ));
    }
    if parsed.documents.len() > MAX_LEASE_UPLOAD_FILES {
        return guardrail_error_to_response(GuardrailError::new(
            "TOO_MANY_DOCUMENTS",
            format!("At most {MAX_LEASE_UPLOAD_FILES} lease documents may be uploaded per request."),
            400,
        ));
    }
    if let Some(rent) = parsed.asking_rent_override {
        if !rent.is_finite() || rent <= 0.0 || rent > 250_000.0 {
            return guardrail_error_to_response(GuardrailError::new(
                "INVALID_RENTAL_INPUT",
                "`askingRent` must be between $1 and $250,000.",
                400,
            ));
        }
    }

    let clean_slug = match parsed.slug.as_deref() {
        Some(raw) if !raw.trim().is_empty() => match validate_slug_param(raw) {
            Ok(s) => Some(s),
            Err(ge) => return guardrail_error_to_response(ge),
        },
        _ => None,
    };

    let raw_q_str = raw_query.as_deref().unwrap_or("");
    if let Err(resp) = state
        .hooks
        .authorize_paid_action(
            &state,
            &headers,
            raw_q_str,
            clean_slug.as_deref(),
            "lease_review",
        )
        .await
    {
        return resp;
    }

    let cached_rec = if let Some(ref sl) = clean_slug {
        match authorize_cached_report(&state, sl, &headers, raw_q_str, false).await {
            Ok(auth) => Some(auth.record),
            Err(resp) => return resp,
        }
    } else {
        None
    };

    let ip = resolve_client_ip_from_req(&state, &headers, &extensions);
    let _ai_permit = match state.shield.acquire_ai(&ip, "lease") {
        Ok(p) => p,
        Err(ge) => return guardrail_error_to_response(ge),
    };

    let lease_req = LeaseReviewRequest {
        documents: parsed.documents,
        report: cached_rec.as_ref().map(|r| r.report.clone()),
        state_override: parsed.state_override,
        city_override: parsed.city_override,
        asking_rent_override: parsed.asking_rent_override,
    };

    let llm_cache = DbLlmCache(state.db.clone());
    let out = match run_lease_review(&state.http, &state.env, Some(&llm_cache), lease_req).await {
        Ok(o) => o,
        Err(e) => {
            if let Some(ge) = e.downcast_ref::<GuardrailError>() {
                return guardrail_error_to_response(ge.clone());
            }
            return anyhow_error_to_response(e);
        }
    };

    let mut clean_data = out.data;
    scrub_lease_response_value(&mut clean_data);
    localize_report_value_for_brand(
        &mut clean_data,
        &state.env.brand_name(),
        &state.env.brand_domain(),
    );
    let clean_warnings = sanitize_user_warnings(&out.warnings);

    let eff_slug = cached_rec
        .as_ref()
        .map(|r| r.slug.clone())
        .or(clean_slug);

    let mut attached_to_report = false;
    if let Some(ref sl) = eff_slug {
        if let Some(cid) = resolve_trusted_client_id(&state, &headers).await {
            let _ = state
                .db
                .put_client_doc_review("lease", sl, &cid, &clean_data, 86_400 * 14)
                .await;
        }
        if parsed.attach_to_report {
            // Security: never allow unauthenticated callers or arbitrary non-owner users to
            // overwrite the global shared `cached_reports` row with a private lease review.
            // Restrict shared-report mutation strictly to server-configured admin/internal keys
            // or a verified authenticated actor matching the report's recorded owner ID.
            let has_admin_or_internal_key = has_valid_configured_key_auth(&headers, &state.env);
            let is_verified_owner = if has_admin_or_internal_key {
                false
            } else if let Some(ref rec) = cached_rec {
                let recorded_owner = rec
                    .report
                    .pointer("/meta/ownerUserId")
                    .or_else(|| rec.report.pointer("/ownerUserId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(owner_id) = recorded_owner {
                    state
                        .hooks
                        .resolve_authenticated_actor(&state, &headers)
                        .await
                        .as_deref()
                        == Some(owner_id)
                } else {
                    false
                }
            } else {
                false
            };
            if has_admin_or_internal_key || is_verified_owner {
                if let Some(rec) = cached_rec {
                    let mut updated = rec.report;
                    if let Some(obj) = updated.as_object_mut() {
                        obj.insert("leaseReview".to_string(), clean_data.clone());
                    }
                    if state.db.put_cached_report(&rec.slug, &updated, None).await.is_ok() {
                        attached_to_report = true;
                    }
                }
            }
        }
    }

    let mut resp = json_response(
        StatusCode::OK,
        json!({
            "ok": true,
            "slug": eff_slug,
            "attachedToReport": attached_to_report,
            "data": clean_data,
            "leaseReview": clean_data,
            "warnings": clean_warnings,
        }),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store, max-age=0"),
    );
    resp
}
