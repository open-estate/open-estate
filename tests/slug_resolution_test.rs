//! Integration tests for `/r/:slug/` alias resolution, uncached US address slug recovery,
//! and `LiveZipListingProvider` `report_slug` verification.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use open_estate::db::{BuildQueueJobInput, DbStore};
use open_estate::guardrails::HttpDefenseShield;
use open_estate::search::sync::{upsert_listings_batch, ListingInput, LiveZipListingProvider};
use open_estate::shared::{EnvConfig, HttpClient};
use open_estate::web::hooks::{AreaForsaleListing, BoxFuture, ServerExtensionHooks};
use open_estate::web::server::{build_router, AppState};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

fn make_minimal_report(slug: &str, display_address: &str, zip: &str) -> Value {
    json!({
        "meta": {
            "version": "1.0.0-rust",
            "generatedAt": "2026-11-20T00:00:00Z",
            "slug": slug,
            "displayAddress": display_address,
            "input": display_address,
            "aiPending": false
        },
        "geo": {
            "matched": true,
            "displayAddress": display_address,
            "matchedAddress": display_address.to_uppercase(),
            "city": "Campbell",
            "state": "CA",
            "zip": zip,
            "lat": 37.290717,
            "lon": -121.946698
        },
        "facts": {
            "propertyType": "Condominium",
            "beds": 2,
            "baths": 2.0,
            "sqft": 1050,
            "yearBuilt": 1978
        },
        "modules": {},
        "summary": {
            "verdict": "Solid fundamentals",
            "scores": { "overall": 78 }
        },
        "sources": [],
        "warnings": []
    })
}

async fn make_test_state(hooks: Option<Arc<dyn ServerExtensionHooks>>) -> (AppState, PathBuf) {
    let temp_dir = std::env::temp_dir().join(format!("oe-slug-resolve-{}", Uuid::new_v4()));
    let reports_dir = temp_dir.join("reports");
    std::fs::create_dir_all(&reports_dir).expect("create reports_dir");
    let db_path = temp_dir.join("test.sqlite");
    let env = EnvConfig::from_map(std::collections::HashMap::from([
        ("SQLITE_DB_PATH".to_string(), db_path.to_string_lossy().into_owned()),
        ("SQLITE_PATH".to_string(), db_path.to_string_lossy().into_owned()),
        ("REPORTS_DIR".to_string(), reports_dir.to_string_lossy().into_owned()),
        ("OPEN_ESTATE_REQUIRE_INTERNAL_AUTH".to_string(), "false".to_string()),
    ]));
    let http = HttpClient::offline_loopback_only(None);
    let db = DbStore::connect(&env).await.expect("connect sqlite");
    db.ensure_schema().await.expect("ensure schema");
    let shield = HttpDefenseShield::new(&env);
    let mut state = AppState::with_components(env, http, db, shield, reports_dir, None);
    if let Some(h) = hooks {
        state = state.with_extension_hooks(h);
    }
    (state, temp_dir)
}

#[tokio::test]
async fn cached_canonical_report_resolves_directional_suffix_and_unit_aliases() {
    let (state, temp_dir) = make_test_state(None).await;
    let canon_slug = "243-e-synthgrove-ave-4-campbell-ca-95008";
    let report = make_minimal_report(
        canon_slug,
        "243 E Synthgrove Ave #4, Campbell, CA 95008",
        "95008",
    );
    state
        .db
        .put_cached_report(canon_slug, &report, None)
        .await
        .expect("seed cached report");

    let app = build_router(state.clone());

    // 1. Exact canonical slug returns 200 HTML directly (no redirect)
    let resp_exact = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/r/{canon_slug}/"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_exact.status(), StatusCode::OK);

    // 2. Directional + unit + suffix aliases redirect 302 to canonical `/r/<canon_slug>/`
    for (alias_uri, expected_loc) in [
        (
            "/r/243-east-synthgrove-ave-4-campbell-ca-95008/",
            "/r/243-e-synthgrove-ave-4-campbell-ca-95008/",
        ),
        (
            "/r/243-east-synthgrove-ave-4-campbell-ca-95008/?lang=zh",
            "/r/243-e-synthgrove-ave-4-campbell-ca-95008/?lang=zh",
        ),
        (
            "/r/243-e-synthgrove-ave-unit-4-campbell-ca-95008/",
            "/r/243-e-synthgrove-ave-4-campbell-ca-95008/",
        ),
        (
            "/r/243-east-synthgrove-avenue-apt-4-campbell-ca-95008/",
            "/r/243-e-synthgrove-ave-4-campbell-ca-95008/",
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(alias_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FOUND, "expected 302 for {alias_uri}");
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some(expected_loc),
            "unexpected Location header for {alias_uri}"
        );
    }

    // 3. `/r/<alias>/report.json` returns 200 JSON directly with canonical slug
    let resp_json = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/r/243-east-synthgrove-ave-4-campbell-ca-95008/report.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_json.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp_json.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.pointer("/meta/slug").and_then(Value::as_str), Some(canon_slug));

    // 4. `/api/report?slug=<alias>` resolves the canonical cached report
    let resp_api = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/report?slug=243-east-synthgrove-ave-4-campbell-ca-95008")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_api.status(), StatusCode::OK);
    let api_body = axum::body::to_bytes(resp_api.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let api_json: Value = serde_json::from_slice(&api_body).unwrap();
    assert_eq!(api_json["slug"], json!(canon_slug));
    assert_eq!(api_json["cached"], json!(true));

    // 5. Bare unitless building slug MUST NOT match unit #4's report JSON
    let resp_bare_json = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/r/243-e-synthgrove-ave-campbell-ca-95008/report.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_bare_json.status(), StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn uncached_us_address_slug_redirects_to_report_builder_while_garbage_stays_404() {
    let (state, temp_dir) = make_test_state(None).await;
    let app = build_router(state.clone());

    // 1. Uncached valid US address slug (no listing row, no cached report) -> 302 to /report?address=...
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/r/243-east-synthgrove-ave-4-campbell-ca-95008/?lang=es")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        resp.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/report?address=243%20East%20Synthgrove%20Ave%20%234%2C%20Campbell%2C%20CA%2095008&lang=es")
    );

    // 2. `/r/<uncached-slug>/report.json` STILL returns 404 (required by polling clients)
    let resp_json = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/r/243-east-synthgrove-ave-4-campbell-ca-95008/report.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_json.status(), StatusCode::NOT_FOUND);

    // 3. Invalid share_token on uncached slug MUST stay 404 (never redirect to builder)
    let resp_share = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/r/243-east-synthgrove-ave-4-campbell-ca-95008/?share_token=shr_bad")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_share.status(), StatusCode::NOT_FOUND);

    // 4. When a matching listing exists in `listings` with coordinates, redirect preserves exact address + lat/lon
    upsert_listings_batch(
        &state.db,
        None,
        &state.env,
        &[ListingInput {
            address: "243 East Synthgrove Ave #4, Campbell, CA 95008".to_string(),
            street: Some("243 East Synthgrove Ave #4".to_string()),
            city: Some("Campbell".to_string()),
            state: Some("CA".to_string()),
            zip: "95008".to_string(),
            lat: Some(37.290717),
            lon: Some(-121.946698),
            status: Some("for_sale".to_string()),
            price: Some(850_000),
            report_slug: Some("243-east-synthgrove-ave-4-campbell-ca-95008".to_string()),
            ..Default::default()
        }],
        false,
    )
    .await
    .expect("upsert listing");

    let resp_listing = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/r/243-east-synthgrove-ave-4-campbell-ca-95008/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_listing.status(), StatusCode::FOUND);
    assert_eq!(
        resp_listing
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some(
            "/report?address=243%20East%20Synthgrove%20Ave%20%234%2C%20Campbell%2C%20CA%2095008&lat=37.290717&lon=-121.946698"
        )
    );

    // 5. Failed `ADDRESS_NOT_FOUND` queue row returns 404 (prevents redirect loops)
    state
        .db
        .upsert_build_queue_job(&BuildQueueJobInput {
            slug: "999-synthmissing-st-campbell-ca-95008".to_string(),
            address: "999 Synthmissing St, Campbell, CA 95008".to_string(),
            job_id: Some("job_nf_1".to_string()),
            status: "failed".to_string(),
            step: Some("ADDRESS_NOT_FOUND".to_string()),
            ai_requested: false,
            increment_attempts: true,
            last_error: Some("ADDRESS_NOT_FOUND".to_string()),
        })
        .await
        .expect("upsert failed queue job");

    let resp_failed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/r/999-synthmissing-st-campbell-ca-95008/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_failed.status(), StatusCode::NOT_FOUND);

    // 6. Non-address / invalid slugs stay 404
    for bad_uri in [
        "/r/does-not-exist/",
        "/r/campbell-civic/",
        "/r/123-synthmain-st-nowhere-zz-99999/",
    ] {
        let resp_bad = app
            .clone()
            .oneshot(Request::builder().uri(bad_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_bad.status(), StatusCode::NOT_FOUND, "expected 404 for {bad_uri}");
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn build_queue_alias_resolves_arbitrary_raw_slug_to_cached_canonical_slug() {
    let (state, temp_dir) = make_test_state(None).await;
    let canon_slug = "243-e-synthgrove-ave-4-campbell-ca-95008";
    let raw_slug = "243-synthgrove-unit4-campbell";
    let report = make_minimal_report(
        canon_slug,
        "243 E Synthgrove Ave #4, Campbell, CA 95008",
        "95008",
    );
    state
        .db
        .put_cached_report(canon_slug, &report, None)
        .await
        .expect("seed canonical report");
    state
        .db
        .upsert_build_queue_job(&BuildQueueJobInput {
            slug: raw_slug.to_string(),
            address: "243 E Synthgrove Ave #4, Campbell, CA 95008".to_string(),
            job_id: Some("job_alias_1".to_string()),
            status: "complete".to_string(),
            step: Some("complete".to_string()),
            ai_requested: false,
            increment_attempts: false,
            last_error: None,
        })
        .await
        .expect("seed queue alias");

    let app = build_router(state.clone());

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/r/{raw_slug}/"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        resp.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/r/243-e-synthgrove-ave-4-campbell-ca-95008/")
    );

    let resp_json = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/r/{raw_slug}/report.json"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_json.status(), StatusCode::OK);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

struct StaticAreaListingHooks {
    items: Vec<AreaForsaleListing>,
}

impl ServerExtensionHooks for StaticAreaListingHooks {
    fn fetch_area_forsale_listings<'a>(
        &'a self,
        _state: &'a AppState,
        _zip: Option<&'a str>,
        _lat: Option<f64>,
        _lon: Option<f64>,
        limit: usize,
    ) -> BoxFuture<'a, Option<Vec<AreaForsaleListing>>> {
        let out = self.items.iter().take(limit).cloned().collect();
        Box::pin(async move { Some(out) })
    }
}

#[tokio::test]
async fn live_zip_listing_provider_never_sets_report_slug_for_uncached_listings() {
    let hooks = Arc::new(StaticAreaListingHooks {
        items: vec![
            AreaForsaleListing {
                address: "243 East Synthgrove Ave #4, Campbell, CA 95008".to_string(),
                street: "243 East Synthgrove Ave #4".to_string(),
                city: Some("Campbell".to_string()),
                state: Some("CA".to_string()),
                zip: "95008".to_string(),
                price: Some(849_000),
                beds: Some(2.0),
                baths: Some(2.0),
                sqft: Some(1050),
                lot_sqft: None,
                year_built: Some(1978),
                property_type: Some("Condominium".to_string()),
                status: "For Sale".to_string(),
                days_on_market: Some(5),
                lat: Some(37.290717),
                lon: Some(-121.946698),
                source: "Active MLS Listing".to_string(),
                report_url: "/report?address=243%20East%20Synthgrove%20Ave%20%234%2C%20Campbell%2C%20CA%2095008&lat=37.290717&lon=-121.946698".to_string(),
                slug: "243-east-synthgrove-ave-4-campbell-ca-95008".to_string(),
            },
            AreaForsaleListing {
                address: "100 East Synthgrove Ave #2, Campbell, CA 95008".to_string(),
                street: "100 East Synthgrove Ave #2".to_string(),
                city: Some("Campbell".to_string()),
                state: Some("CA".to_string()),
                zip: "95008".to_string(),
                price: Some(899_000),
                beds: Some(2.0),
                baths: Some(2.0),
                sqft: Some(1120),
                lot_sqft: None,
                year_built: Some(1979),
                property_type: Some("Condominium".to_string()),
                status: "For Sale".to_string(),
                days_on_market: Some(3),
                lat: Some(37.290500),
                lon: Some(-121.947000),
                source: "Active MLS Listing".to_string(),
                report_url: "/report?address=100%20East%20Synthgrove%20Ave%20%232%2C%20Campbell%2C%20CA%2095008".to_string(),
                slug: "100-east-synthgrove-ave-2-campbell-ca-95008".to_string(),
            },
        ],
    });
    let (state, temp_dir) = make_test_state(Some(hooks)).await;

    // Seed ONLY the second property under its Census-canonical slug (`e` instead of `east`)
    let cached_canon = "100-e-synthgrove-ave-2-campbell-ca-95008";
    let rep = make_minimal_report(
        cached_canon,
        "100 E Synthgrove Ave #2, Campbell, CA 95008",
        "95008",
    );
    state
        .db
        .put_cached_report(cached_canon, &rep, None)
        .await
        .expect("seed cached report");

    let fetched = state
        .fetch_zip_forsale("95008", 20)
        .await
        .expect("fetch_zip_forsale returns Some");
    assert_eq!(fetched.len(), 2);

    // Uncached listing MUST NOT have `report_slug` set (so UI links go to `/report?address=...`)
    assert_eq!(fetched[0].report_slug, None);
    assert!(
        fetched[0]
            .url
            .as_deref()
            .unwrap_or("")
            .starts_with("/report?address="),
        "uncached listing url must remain /report?address=..., got {:?}",
        fetched[0].url
    );

    // Cached listing resolves its canonical cached slug even when feed used `East`
    assert_eq!(fetched[1].report_slug.as_deref(), Some(cached_canon));

    let _ = std::fs::remove_dir_all(&temp_dir);
}
