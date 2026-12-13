//! End-to-end offline HTTP integration tests for Open Estate's Renter Mode, Renter Intel Recalc,
//! AI Lease Agreement Review (JSON + Multipart PDF), Rental Query Overrides, Renter Summary,
//! Renter Scoring Catalog Presets, and Renter Copilot (`role="renter"`).
//!
//! Boots the real Axum router (`build_router`) + isolated SQLite DB on an ephemeral loopback port
//! with zero external network calls.

#![recursion_limit = "512"]

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use lopdf::{
    content::{Content, Operation},
    dictionary, Document, Object, Stream, StringFormat,
};
use open_estate::db::DbStore;
use open_estate::guardrails::HttpDefenseShield;
use open_estate::shared::{EnvConfig, HttpClient};
use open_estate::web::render::normalize_stored_report;
use open_estate::web::server::{build_router, AppState};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use tokio::net::TcpListener;
use uuid::Uuid;

struct RenterTestServer {
    base_url: String,
    temp_dir: PathBuf,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl RenterTestServer {
    async fn start(entries: &[(&str, Value)]) -> Self {
        let temp_dir =
            std::env::temp_dir().join(format!("openestate-renter-routes-test-{}", Uuid::new_v4()));
        let reports_dir = temp_dir.join("reports");
        std::fs::create_dir_all(&reports_dir).expect("create temp reports dir");

        let db_path = temp_dir.join("renter_routes.sqlite");
        let env = EnvConfig::from_map(HashMap::from([
            (
                "SQLITE_DB_PATH".to_string(),
                db_path.to_string_lossy().into_owned(),
            ),
            (
                "SQLITE_PATH".to_string(),
                db_path.to_string_lossy().into_owned(),
            ),
            (
                "REPORTS_DIR".to_string(),
                reports_dir.to_string_lossy().into_owned(),
            ),
            ("SYNC_INTERVAL_MIN".to_string(), "0".to_string()),
        ]));

        let http = HttpClient::from_env(&env, None);
        let db = DbStore::connect(&env).await.expect("connect test sqlite");
        db.ensure_schema().await.expect("ensure schema");

        for (slug, report) in entries {
            db.put_cached_report(slug, report, None)
                .await
                .expect("seed cached report");
        }

        let shield = HttpDefenseShield::default();
        let state = AppState::with_components(env, http, db, shield, reports_dir, None);
        let router = build_router(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral loopback port");
        let addr = listener.local_addr().expect("local_addr");
        let base_url = format!("http://{addr}");

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });

        Self {
            base_url,
            temp_dir,
            shutdown_tx: Some(shutdown_tx),
        }
    }
}

impl Drop for RenterTestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

fn build_multi_page_pdf(pages: &[&[&str]]) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });

    let mut kids: Vec<Object> = Vec::with_capacity(pages.len());
    for lines in pages {
        let mut ops = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 11.into()]),
            Operation::new("TL", vec![16.into()]),
            Operation::new("Td", vec![48.into(), 740.into()]),
        ];
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                ops.push(Operation::new("T*", vec![]));
            }
            ops.push(Operation::new(
                "Tj",
                vec![Object::String(
                    (*line).as_bytes().to_vec(),
                    StringFormat::Literal,
                )],
            ));
        }
        ops.push(Operation::new("ET", vec![]));

        let raw = Content { operations: ops }.encode().expect("encode PDF page");
        let mut stream = Stream::new(dictionary! {}, raw);
        stream.compress().expect("compress PDF stream");
        let content_id = doc.add_object(stream);
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        });
        kids.push(page_id.into());
    }

    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => pages.len() as i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save PDF bytes");
    out
}

fn synthetic_ca_rental_report(slug: &str) -> Value {
    json!({
        "meta": {
            "slug": slug,
            "displayAddress": "415 Synth Market St Apt 4B, San Jose, CA 95113",
            "address": "415 Synth Market St Apt 4B, San Jose, CA 95113",
            "generatedAt": "2026-11-15T12:00:00Z"
        },
        "geo": {
            "displayAddress": "415 Synth Market St Apt 4B, San Jose, CA 95113",
            "matchedAddress": "415 Synth Market St Apt 4B, San Jose, CA 95113",
            "city": "San Jose",
            "state": "CA",
            "zip": "95113",
            "county": "Santa Clara County",
            "lat": 37.3348,
            "lon": -121.8891
        },
        "facts": {
            "address": "415 Synth Market St Apt 4B, San Jose, CA 95113",
            "propertyType": "Multifamily Apartment Building",
            "units": 48,
            "beds": 2,
            "baths": 2.0,
            "sqft": 42000,
            "yearBuilt": 1972,
            "forSale": false,
            "mlsListing": {
                "daysOnMarket": 26
            }
        },
        "summary": {
            "scores": {
                "overall": 74,
                "safety": 76,
                "environment": 68,
                "livability": 84
            },
            "verdict": "Solid, with specific risks to price in",
            "verdictTone": "watch"
        },
        "buyerDiligence": {
            "ongoingCosts": {
                "monthlyUtilities": {
                    "electricityUsd": 135,
                    "electricCarrier": { "name": "PG&E", "estimatedMonthlyUsd": 135 },
                    "heatingGasUsd": 45,
                    "gasCarrier": { "name": "PG&E", "estimatedMonthlyUsd": 45 },
                    "waterSewerTrash": {
                        "waterMonthlyUsd": 55,
                        "sewerMonthlyUsd": 35,
                        "trashMonthlyUsd": 30,
                        "combinedMonthlyUsd": 120
                    },
                    "waterSewerTrashUsd": 120,
                    "internetMonthlyUsd": 70,
                    "totalMonthlyUsd": 370
                }
            },
            "connectivity": {
                "fiberConfirmedFcc": true,
                "verificationStatus": "confirmed_fcc",
                "fcc": {
                    "status": "live_fcc",
                    "maxDownloadMbps": 1000
                }
            }
        },
        "titleLegalRadar": {
            "overallRadarStatus": "distress_alert",
            "foreclosureAndDistress": {
                "isActivelyDistressed": true,
                "distressStage": "active_nod_or_nts",
                "activeFiling": {
                    "filingType": "Notice of Default (NOD)",
                    "filingDate": "2026-10-12"
                }
            }
        },
        "buyerLivingIntel": {
            "timeOfDayNoise": {
                "daytimeDba": 61.0,
                "nighttimeDba": 56.5,
                "quietVerdict": "Moderate urban corridor traffic"
            },
            "futureChangeRadar": {
                "nearbyProjectsCount": 3,
                "summary": "3 active transit-oriented multifamily construction permits within 0.4 mi"
            },
            "mobile5gCoverage": {
                "carriers": [
                    { "carrierName": "T-Mobile", "outdoor5gNr35x3": true },
                    { "carrierName": "Verizon", "outdoor5gNr35x3": true }
                ]
            }
        },
        "modules": {
            "valuation": {
                "data": {
                    "estimate": { "value": 1250000 },
                    "rentResearch": {
                        "wholeHomeMonthly": 3200,
                        "sourceLabel": "Local Rental Market Index",
                        "comps": [
                            { "address": "401 Synth First St", "monthlyRent": 3000, "beds": 2, "baths": 2, "sqft": 960, "kind": "home" },
                            { "address": "430 Synth Second St", "monthlyRent": 3200, "beds": 2, "baths": 2, "sqft": 1000, "kind": "home" },
                            { "address": "455 Synth Third St", "monthlyRent": 3350, "beds": 2, "baths": 2, "sqft": 1040, "kind": "home" },
                            { "address": "490 Synth Fourth St", "monthlyRent": 3500, "beds": 2, "baths": 2, "sqft": 1080, "kind": "home" }
                        ]
                    }
                }
            },
            "hazards": {
                "data": {
                    "flood": { "zone": "AE", "sfha": true, "checked": true },
                    "earthquake": { "designMaps": { "pgaM": 0.55, "sdc": "E" } },
                    "scores": { "overall": 52, "earthquake": 38 }
                }
            },
            "condition": {
                "data": {
                    "codeEnforcement": {
                        "hasOpenViolation": true,
                        "openViolationsCount": 2,
                        "violations": [
                            { "caseNumber": "CE-2026-101", "status": "Open", "description": "Unrepaired stair handrail & exterior waterproofing" },
                            { "caseNumber": "CE-2026-205", "status": "Open", "description": "HVAC heat pump permit final inspection pending" }
                        ]
                    }
                }
            }
        }
    })
}

fn synthetic_sfr_report(slug: &str) -> Value {
    json!({
        "meta": {
            "slug": slug,
            "displayAddress": "742 Synth Oak Ave, San Jose, CA 95125",
            "address": "742 Synth Oak Ave, San Jose, CA 95125",
            "generatedAt": "2026-11-15T12:00:00Z"
        },
        "geo": {
            "displayAddress": "742 Synth Oak Ave, San Jose, CA 95125",
            "matchedAddress": "742 Synth Oak Ave, San Jose, CA 95125",
            "city": "San Jose",
            "state": "CA",
            "zip": "95125",
            "county": "Santa Clara County",
            "lat": 37.3022,
            "lon": -121.8940
        },
        "facts": {
            "address": "742 Synth Oak Ave, San Jose, CA 95125",
            "propertyType": "Single Family",
            "beds": 3,
            "baths": 2.0,
            "sqft": 1650,
            "yearBuilt": 1998,
            "forSale": false
        },
        "summary": {
            "scores": { "overall": 80 }
        },
        "buyerDiligence": {
            "ongoingCosts": {
                "monthlyUtilities": {
                    "electricityUsd": 160,
                    "electricCarrier": { "name": "PG&E", "estimatedMonthlyUsd": 160 },
                    "heatingGasUsd": 50,
                    "gasCarrier": { "name": "PG&E", "estimatedMonthlyUsd": 50 },
                    "waterSewerTrash": {
                        "waterMonthlyUsd": 65,
                        "sewerMonthlyUsd": 40,
                        "trashMonthlyUsd": 35,
                        "combinedMonthlyUsd": 140
                    },
                    "waterSewerTrashUsd": 140,
                    "internetMonthlyUsd": 75,
                    "totalMonthlyUsd": 425
                }
            }
        },
        "modules": {
            "valuation": {
                "data": {
                    "rentResearch": {
                        "wholeHomeMonthly": 3600,
                        "comps": [
                            { "address": "710 Synth Oak Ave", "monthlyRent": 3400, "beds": 3, "baths": 2, "sqft": 1600, "kind": "home" },
                            { "address": "755 Synth Maple Ave", "monthlyRent": 3600, "beds": 3, "baths": 2, "sqft": 1680, "kind": "home" },
                            { "address": "790 Synth Elm Ave", "monthlyRent": 3800, "beds": 3, "baths": 2, "sqft": 1720, "kind": "home" }
                        ]
                    }
                }
            },
            "hazards": {
                "data": {
                    "flood": { "zone": "X", "sfha": false, "checked": true },
                    "earthquake": { "designMaps": { "pgaM": 0.45, "sdc": "D" } }
                }
            }
        }
    })
}

fn assert_no_forbidden_strings(body: &str, context: &str) {
    let lower = body.to_ascii_lowercase();
    for forbidden in [
        "gpt-4",
        "gpt-5",
        "claude-",
        "fable-",
        "fallbackused",
        "aimodel",
        "deterministic-fallback",
    ] {
        assert!(
            !lower.contains(forbidden),
            "{context}: response must not leak forbidden string `{forbidden}`"
        );
    }
}

#[test]
fn normalize_stored_report_populates_renter_intel_and_summary_idempotently() {
    let mut rep = synthetic_ca_rental_report("415-synth-market-st-apt-4b-san-jose-ca-95113");
    assert!(rep.pointer("/modules/renterIntel/data").is_none());
    assert!(rep.pointer("/summary/renterSummary").is_none());

    // First pass must backfill deterministic modules.renterIntel + renterIntel + summary.renterSummary
    assert!(normalize_stored_report(&mut rep));
    let ri = rep
        .pointer("/modules/renterIntel/data")
        .expect("modules.renterIntel.data must be populated");
    assert_eq!(rep.get("renterIntel"), Some(ri));
    assert_eq!(ri.pointer("/tenantProtections/state"), Some(&json!("CA")));
    assert_eq!(
        ri.pointer("/multiUnitGuard/isMultiUnitBuildingParcel"),
        Some(&json!(true))
    );
    assert_eq!(
        ri.pointer("/habitabilityAndRisk/preForeclosureOrDistressFlag"),
        Some(&json!(true))
    );
    assert_eq!(
        ri.pointer("/habitabilityAndRisk/leadPaintPre1978"),
        Some(&json!(true))
    );
    // Data honesty: no askingRent supplied -> trueAllInMonthly must remain null (never invented!)
    assert!(ri.pointer("/monthlyCost/askingRent").unwrap().is_null());
    assert!(ri.pointer("/monthlyCost/trueAllInMonthly").unwrap().is_null());

    // Summary must carry concise grounded renterSummary
    let rs = rep
        .pointer("/summary/renterSummary")
        .expect("summary.renterSummary must be populated");
    assert_eq!(rs["preForeclosureOrDistressFlag"], json!(true));
    assert_eq!(rs["isMultiUnitBuildingParcel"], json!(true));
    assert!(rs["askingRent"].is_null());

    // Second pass must be a strict idempotent no-op
    assert!(!normalize_stored_report(&mut rep));
}

#[tokio::test]
async fn renter_recalc_query_overrides_and_multi_unit_guard_work_offline() {
    let apt_slug = "415-synth-market-st-apt-4b-san-jose-ca-95113";
    let sfr_slug = "742-synth-oak-ave-san-jose-ca-95125";
    let srv = RenterTestServer::start(&[
        (apt_slug, synthetic_ca_rental_report(apt_slug)),
        (sfr_slug, synthetic_sfr_report(sfr_slug)),
    ])
    .await;
    let client = Client::new();

    // 1. POST /api/renter-intel/recalc on SFR: updates trueAllInMonthly, included utilities savings,
    //    CA AB 12 1-month deposit cap violation, concession amortization, and fair-rent verdict.
    let recalc_resp = client
        .post(format!("{}/api/renter-intel/recalc", srv.base_url))
        .header("Origin", &srv.base_url)
        .header("Content-Type", "application/json")
        .json(&json!({
            "slug": sfr_slug,
            "rentalInputs": {
                "mode": "rental",
                "askingRent": 3800,
                "deposit": 7600,
                "leaseMonths": 12,
                "petRent": 75,
                "parkingFee": 125,
                "otherFees": 25,
                "concessionMonthsFree": 1.0,
                "includedUtilities": ["water", "trash"]
            }
        }))
        .send()
        .await
        .expect("POST /api/renter-intel/recalc");
    assert_eq!(recalc_resp.status(), 200);
    let recalc_text = recalc_resp.text().await.unwrap();
    assert_no_forbidden_strings(&recalc_text, "POST /api/renter-intel/recalc");
    let recalc: Value = serde_json::from_str(&recalc_text).expect("valid JSON");
    assert_eq!(recalc["ok"], json!(true));
    assert_eq!(recalc["slug"], json!(sfr_slug));

    let ri = &recalc["renterIntel"];
    assert_eq!(ri["mode"], json!("rental"));
    assert_eq!(ri["monthlyCost"]["askingRent"], json!(3800.0));
    let net_eff = ri["monthlyCost"]["netEffectiveRent"].as_f64().unwrap();
    assert!(
        (net_eff - (3800.0 * 11.0 / 12.0)).abs() < 1.0,
        "netEffectiveRent should amortize 1 free month over 12 months, got {net_eff}"
    );
    let savings = ri["monthlyCost"]["landlordIncludedUtilitiesSavings"]
        .as_f64()
        .unwrap();
    assert!(
        savings >= 95.0,
        "water ($65) + trash ($35) landlord-included savings should be ~$100, got {savings}"
    );
    let tenant_utils = ri["monthlyCost"]["tenantPaidUtilitiesTotal"]
        .as_f64()
        .unwrap();
    let modeled_utils = ri["monthlyCost"]["modeledUtilitiesTotal"].as_f64().unwrap();
    assert!(tenant_utils < modeled_utils);
    assert_eq!(ri["monthlyCost"]["recurringFeesTotal"], json!(225.0));
    let true_burn = ri["monthlyCost"]["trueAllInMonthly"].as_f64().unwrap();
    assert!(true_burn > net_eff + 225.0);

    // CA AB 12 1-month cap: $7,600 deposit on $3,800 rent must trigger statutory cap warning!
    assert_eq!(ri["moveInCash"]["depositExceedsStateCap"], json!(true));
    assert_eq!(ri["moveInCash"]["depositCapMaxUsd"], json!(3800.0));
    assert_eq!(ri["fairRent"]["verdict"], json!("fair"));
    assert_eq!(recalc["renterSummary"]["depositExceedsStateCap"], json!(true));

    // 2. Reject invalid negative askingRent cleanly with 400
    let bad_resp = client
        .post(format!("{}/api/renter-intel/recalc", srv.base_url))
        .header("Origin", &srv.base_url)
        .header("Content-Type", "application/json")
        .json(&json!({
            "slug": sfr_slug,
            "rentalInputs": { "askingRent": -500 }
        }))
        .send()
        .await
        .expect("POST invalid recalc");
    assert_eq!(bad_resp.status(), 400);

    // 3. GET /r/:slug/report.json with rental query overrides on multi-unit building parcel:
    //    preserves unitSqft/unitBeds/unitBaths in rentalInputs without corrupting whole-building facts.sqft!
    let json_resp = client
        .get(format!(
            "{}/r/{}/report.json?mode=rental&askingRent=3450&deposit=3450&unitSqft=925&unitBeds=2&unitBaths=2&includedUtilities=water,trash",
            srv.base_url, apt_slug
        ))
        .send()
        .await
        .expect("GET report.json with rental overrides");
    assert_eq!(json_resp.status(), 200);
    let cache_ctrl = json_resp
        .headers()
        .get("cache-control")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        cache_ctrl.contains("no-store"),
        "personalized rental query view must not be publicly cached: {cache_ctrl}"
    );
    let rep_json: Value = json_resp.json().await.expect("valid report JSON");
    assert_eq!(rep_json["mode"], json!("rental"));
    assert_eq!(
        rep_json.pointer("/modules/renterIntel/data/multiUnitGuard/isMultiUnitBuildingParcel"),
        Some(&json!(true))
    );
    assert_eq!(rep_json.pointer("/rentalInputs/unitSqft"), Some(&json!(925.0)));
    assert_eq!(rep_json.pointer("/rentalInputs/unitBeds"), Some(&json!(2.0)));
    assert_eq!(rep_json.pointer("/rentalInputs/unitBaths"), Some(&json!(2.0)));
    // Whole-building parcel record must stay completely uncorrupted!
    assert_eq!(rep_json.pointer("/facts/sqft"), Some(&json!(42000)));
    assert_eq!(rep_json.pointer("/facts/units"), Some(&json!(48)));
    assert_eq!(
        rep_json.pointer("/summary/renterSummary/askingRent"),
        Some(&json!(3450.0))
    );

    // 4. GET /api/match/catalog exposes all 4 renterPresets alongside the 10 buyer presets
    let cat_resp = client
        .get(format!("{}/api/match/catalog?lang=en", srv.base_url))
        .send()
        .await
        .expect("GET /api/match/catalog");
    assert_eq!(cat_resp.status(), 200);
    let cat: Value = cat_resp.json().await.unwrap();
    assert_eq!(cat["presets"].as_array().unwrap().len(), 10);
    assert_eq!(cat["renterPresets"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn lease_review_endpoint_handles_json_and_multipart_pdf_with_cross_checks_and_zero_pii() {
    let apt_slug = "415-synth-market-st-apt-4b-san-jose-ca-95113";
    let srv = RenterTestServer::start(&[(apt_slug, synthetic_ca_rental_report(apt_slug))]).await;
    let client = Client::new();
    let cid = "cid-lease-test-001";

    let lease_pages: &[&[&str]] = &[
        &[
            "RESIDENTIAL LEASE AGREEMENT — SAN JOSE, CALIFORNIA",
            "Landlord: Robert Vance LLC   Tenant: John Q. Tenant",
            "Tenant SSN: 123-45-6789  Phone: (408) 555-8675  Email: john.tenant@example.test",
            "Monthly Base Rent: $3,200.00 due on the 1st of each month.",
            "Security Deposit: $6,400.00 (equal to two months rent) due before move-in.",
            "Lease Term: 12 months. This lease automatically renews for an additional 12-month term",
            "unless Tenant gives 60 days advance written notice.",
            "Late Fee: 15% late charge assessed with zero grace period after the 1st.",
        ],
        &[
            "ADDENDUM & PROPERTY DISCLOSURES",
            "Rent Control Exemption Notice: This property is exempt from AB 1482",
            "and is not subject to the rent limits or San Jose rent stabilization ordinances.",
            "Tenant accepts premises AS-IS and waives the implied warranty of habitability.",
            "Landlord may enter the unit at any time without prior notice for routine inspections.",
            "Mandatory RUBS utility admin fee $45/month plus $65/month valet trash and cable package.",
            "Tenant must carry renters insurance with at least $100,000 personal liability coverage.",
        ],
    ];
    let pdf_bytes = build_multi_page_pdf(lease_pages);

    // 1. JSON upload with base64 PDF + slug -> triggers CA AB 12 deposit cap violation,
    //    rent-control mismatch (1972 48-unit building in San Jose!), active NOD pre-foreclosure
    //    cross-check, open code violations, pre-1978 missing lead disclosure, and FEMA AE flood check!
    let json_resp = client
        .post(format!("{}/api/lease-review", srv.base_url))
        .header("Origin", &srv.base_url)
        .header("Content-Type", "application/json")
        .header("X-OpenEstate-Client-Id", cid)
        .json(&json!({
            "slug": apt_slug,
            "documents": [
                {
                    "name": "Sample-Lease-4B.pdf",
                    "base64": B64.encode(&pdf_bytes)
                }
            ]
        }))
        .send()
        .await
        .expect("POST /api/lease-review JSON");
    assert_eq!(json_resp.status(), 200);
    let body_text = json_resp.text().await.unwrap();
    assert_no_forbidden_strings(&body_text, "POST /api/lease-review JSON");

    // Zero natural-person PII in output or citations!
    for pii in [
        "123-45-6789",
        "john.tenant@example.test",
        "555-8675",
        "John Q. Tenant",
    ] {
        assert!(
            !body_text.contains(pii),
            "POST /api/lease-review must scrub PII `{pii}` from response & citations"
        );
    }

    let j: Value = serde_json::from_str(&body_text).expect("valid JSON");
    assert_eq!(j["ok"], json!(true));
    assert_eq!(j["slug"], json!(apt_slug));
    let lr = &j["leaseReview"];
    assert_eq!(j["data"], *lr);

    assert_eq!(lr.pointer("/financialTerms/monthlyRent"), Some(&json!(3200.0)));
    assert_eq!(
        lr.pointer("/financialTerms/securityDeposit"),
        Some(&json!(6400.0))
    );

    let red_flags = lr["redFlags"].as_array().expect("redFlags array");
    assert!(
        red_flags.len() >= 3,
        "expected >=3 red flags (deposit cap, auto-renewal, habitability waiver, etc.), got {}",
        red_flags.len()
    );
    assert!(
        red_flags
            .iter()
            .any(|rf| rf["stateLawConflict"] == json!(true)),
        "expected at least one stateLawConflict red flag (CA AB 12 2x deposit cap)"
    );
    assert!(
        red_flags.iter().any(|rf| {
            rf.pointer("/citation/docName").and_then(Value::as_str) == Some("Sample-Lease-4B.pdf")
                && rf.pointer("/citation/page").and_then(Value::as_u64).unwrap_or(0) >= 1
        }),
        "expected exact docName + page citation on red flags"
    );

    let cross_checks = lr["publicRecordCrossChecks"]
        .as_array()
        .expect("publicRecordCrossChecks array");
    let has_code = |needle: &str| {
        cross_checks.iter().any(|cc| {
            let code = cc["code"].as_str().unwrap_or("").to_ascii_lowercase();
            let title = cc["title"].as_str().unwrap_or("").to_ascii_lowercase();
            code.contains(needle) || title.contains(needle)
        })
    };
    assert!(
        has_code("rent_control") || has_code("rent control"),
        "expected rent-control mismatch cross-check, got: {cross_checks:?}"
    );
    assert!(
        has_code("foreclosure") || has_code("distress"),
        "expected active pre-foreclosure/NOD cross-check, got: {cross_checks:?}"
    );
    assert!(
        has_code("lead"),
        "expected pre-1978 missing lead-paint disclosure cross-check, got: {cross_checks:?}"
    );

    // 2. GET /api/lease-review?slug=... reloads the saved per-client lease review
    let get_resp = client
        .get(format!("{}/api/lease-review?slug={}", srv.base_url, apt_slug))
        .header("X-OpenEstate-Client-Id", cid)
        .send()
        .await
        .expect("GET /api/lease-review");
    assert_eq!(get_resp.status(), 200);
    let get_json: Value = get_resp.json().await.unwrap();
    assert_eq!(get_json["ok"], json!(true));
    assert!(get_json["data"].is_object());
    assert_eq!(
        get_json.pointer("/leaseReview/financialTerms/securityDeposit"),
        Some(&json!(6400.0))
    );

    // 3. Unauthenticated attachToReport=true must NOT overwrite the shared cached report row
    let unauth_attach = client
        .post(format!("{}/api/lease-review", srv.base_url))
        .header("Origin", &srv.base_url)
        .header("Content-Type", "application/json")
        .header("X-OpenEstate-Client-Id", cid)
        .json(&json!({
            "slug": apt_slug,
            "attachToReport": true,
            "documents": [
                {
                    "name": "Private-Lease-Check.pdf",
                    "base64": B64.encode(&pdf_bytes)
                }
            ]
        }))
        .send()
        .await
        .expect("POST /api/lease-review unauth attachToReport");
    assert_eq!(unauth_attach.status(), 200);
    let unauth_attach_json: Value = unauth_attach.json().await.unwrap();
    assert_eq!(unauth_attach_json["attachedToReport"], json!(false));
    let shared_rep: Value = client
        .get(format!("{}/r/{}/report.json", srv.base_url, apt_slug))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        shared_rep.get("leaseReview").is_none(),
        "unauthenticated attachToReport must not mutate shared cached report"
    );

    // 4. Multipart/form-data PDF upload to POST /api/lease-review works cleanly
    let boundary = "----OpenEstateLeaseBoundary7MA4YWxkTrZu0gW";
    let mut mp_body: Vec<u8> = Vec::new();
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"slug\"\r\n\r\n{apt_slug}\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"Multipart-Lease.pdf\"\r\nContent-Type: application/pdf\r\n\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(&pdf_bytes);
    mp_body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mp_resp = client
        .post(format!("{}/api/lease-review", srv.base_url))
        .header("Origin", &srv.base_url)
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .header("X-OpenEstate-Client-Id", cid)
        .body(mp_body)
        .send()
        .await
        .expect("POST /api/lease-review multipart");
    assert_eq!(mp_resp.status(), 200);
    let mp_text = mp_resp.text().await.unwrap();
    assert_no_forbidden_strings(&mp_text, "POST /api/lease-review multipart");
    let mp_json: Value = serde_json::from_str(&mp_text).unwrap();
    assert_eq!(mp_json["ok"], json!(true));
    assert!(
        mp_json["leaseReview"]["redFlags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|rf| rf.pointer("/citation/docName").and_then(Value::as_str)
                == Some("Multipart-Lease.pdf"))
    );
}

#[tokio::test]
async fn renter_copilot_role_dispatches_all_three_renter_workflows_cleanly() {
    let apt_slug = "415-synth-market-st-apt-4b-san-jose-ca-95113";
    let srv = RenterTestServer::start(&[(apt_slug, synthetic_ca_rental_report(apt_slug))]).await;
    let client = Client::new();
    let cid = "cid-renter-copilot-001";

    // 1. Lookup with role="renter" -> activeRole=="renter", needsRoleSelection==false, 3-item renterActionMenu
    let lookup_resp = client
        .post(format!("{}/api/copilot/lookup", srv.base_url))
        .header("Origin", &srv.base_url)
        .header("Content-Type", "application/json")
        .header("X-OpenEstate-Client-Id", cid)
        .json(&json!({ "slug": apt_slug, "role": "renter" }))
        .send()
        .await
        .expect("POST /api/copilot/lookup renter");
    assert_eq!(lookup_resp.status(), 200);
    let lookup: Value = lookup_resp.json().await.unwrap();
    assert_eq!(lookup["ok"], json!(true));
    assert_eq!(lookup["activeRole"], json!("renter"));
    assert_eq!(lookup["needsRoleSelection"], json!(false));
    assert_eq!(lookup["renterActionMenu"].as_array().unwrap().len(), 3);

    // 2. Function 1: Fair-Rent & Comps Check (`POST /api/copilot/comps` with role="renter")
    let comps_resp = client
        .post(format!("{}/api/copilot/comps", srv.base_url))
        .header("Origin", &srv.base_url)
        .header("Content-Type", "application/json")
        .header("X-OpenEstate-Client-Id", cid)
        .json(&json!({
            "slug": apt_slug,
            "role": "renter",
            "askingRent": 3400
        }))
        .send()
        .await
        .expect("POST /api/copilot/comps renter");
    assert_eq!(comps_resp.status(), 200);
    let comps_text = comps_resp.text().await.unwrap();
    assert_no_forbidden_strings(&comps_text, "POST /api/copilot/comps renter");
    let comps: Value = serde_json::from_str(&comps_text).unwrap();
    assert_eq!(comps["ok"], json!(true));
    assert_eq!(comps["role"], json!("renter"));
    assert_eq!(
        comps.pointer("/renterFairRent/function"),
        Some(&json!("renter_fair_rent"))
    );
    assert_eq!(
        comps.pointer("/renterFairRent/monthlyCost/askingRent"),
        Some(&json!(3400.0))
    );
    assert!(comps
        .pointer("/renterFairRent/fairRent/compMedianMonthly")
        .and_then(Value::as_i64)
        .is_some());

    // 3. Function 2: Lease & Habitability Priority Reader (`GET /api/copilot/disclosures?slug=...&role=renter`)
    //    Before lease upload -> explicitly reports hasUploadedLease==false + 6 public-record checks
    let reader_before_resp = client
        .get(format!(
            "{}/api/copilot/disclosures?slug={}&role=renter",
            srv.base_url, apt_slug
        ))
        .header("X-OpenEstate-Client-Id", cid)
        .send()
        .await
        .expect("GET /api/copilot/disclosures renter");
    assert_eq!(reader_before_resp.status(), 200);
    let reader_before: Value = reader_before_resp.json().await.unwrap();
    assert_eq!(reader_before["ok"], json!(true));
    assert_eq!(reader_before["role"], json!("renter"));
    assert_eq!(
        reader_before.pointer("/renterLeaseReader/hasUploadedLease"),
        Some(&json!(false))
    );
    assert_eq!(
        reader_before
            .pointer("/renterLeaseReader/publicRecordChecks")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(6)
    );

    // Upload a lease via POST /api/lease-review with the same cid -> Function 2 now synthesizes uploaded lease!
    let lease_upload = client
        .post(format!("{}/api/lease-review", srv.base_url))
        .header("Origin", &srv.base_url)
        .header("Content-Type", "application/json")
        .header("X-OpenEstate-Client-Id", cid)
        .json(&json!({
            "slug": apt_slug,
            "text": "RESIDENTIAL LEASE AGREEMENT. Monthly Rent: $3,400. Security Deposit: $6,800. Auto-renews for 12 months unless 60 days written notice given. Tenant waives warranty of habitability."
        }))
        .send()
        .await
        .expect("POST /api/lease-review text");
    assert_eq!(lease_upload.status(), 200);

    let reader_after_resp = client
        .get(format!(
            "{}/api/copilot/disclosures?slug={}&role=renter",
            srv.base_url, apt_slug
        ))
        .header("X-OpenEstate-Client-Id", cid)
        .send()
        .await
        .expect("GET /api/copilot/disclosures renter after lease");
    assert_eq!(reader_after_resp.status(), 200);
    let reader_after: Value = reader_after_resp.json().await.unwrap();
    assert_eq!(
        reader_after.pointer("/renterLeaseReader/hasUploadedLease"),
        Some(&json!(true))
    );
    assert!(
        reader_after
            .pointer("/renterLeaseReader/leaseSummary/redFlags")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false)
    );

    // 4. Function 3: Tour Checklist & Editable Negotiation Script (`GET|POST /api/copilot/offer` with role="renter")
    let tour_get_resp = client
        .get(format!(
            "{}/api/copilot/offer?slug={}&role=renter",
            srv.base_url, apt_slug
        ))
        .header("X-OpenEstate-Client-Id", cid)
        .send()
        .await
        .expect("GET /api/copilot/offer renter");
    assert_eq!(tour_get_resp.status(), 200);
    let tour_get: Value = tour_get_resp.json().await.unwrap();
    assert_eq!(tour_get["ok"], json!(true));
    assert_eq!(tour_get["role"], json!("renter"));
    let checklist_items = tour_get
        .pointer("/renterTourAndNegotiation/tourChecklist")
        .and_then(Value::as_array)
        .expect("tourChecklist array");
    assert!(
        checklist_items.len() >= 4,
        "expected property-grounded tour checklist items, got {}",
        checklist_items.len()
    );
    assert_eq!(
        tour_get.pointer("/renterTourAndNegotiation/negotiation/isBindingLease"),
        Some(&json!(false))
    );

    let tour_post_resp = client
        .post(format!("{}/api/copilot/offer", srv.base_url))
        .header("Origin", &srv.base_url)
        .header("Content-Type", "application/json")
        .header("X-OpenEstate-Client-Id", cid)
        .json(&json!({
            "slug": apt_slug,
            "role": "renter",
            "askingRentMonthly": 3450,
            "proposedRentMonthly": 3250,
            "leaseTermMonths": 15,
            "requestFreeMonths": 1.0,
            "requestWaiveParkingFee": true,
            "tone": "data_driven"
        }))
        .send()
        .await
        .expect("POST /api/copilot/offer renter");
    assert_eq!(tour_post_resp.status(), 200);
    let tour_post_text = tour_post_resp.text().await.unwrap();
    assert_no_forbidden_strings(&tour_post_text, "POST /api/copilot/offer renter");
    let tour_post: Value = serde_json::from_str(&tour_post_text).unwrap();
    assert_eq!(tour_post["ok"], json!(true));
    assert_eq!(
        tour_post.pointer("/renterTourAndNegotiation/negotiation/draft/proposedRentMonthly"),
        Some(&json!(3250))
    );
    assert_eq!(
        tour_post.pointer("/renterTourAndNegotiation/negotiation/draft/leaseTermMonths"),
        Some(&json!(15))
    );
    let script = tour_post
        .pointer("/renterTourAndNegotiation/negotiationScript")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        script.contains("$3,250") && script.contains("15 months"),
        "expected customized negotiation script with proposed rent and lease term, got: {script}"
    );
    let disclaimer = tour_post
        .pointer("/renterTourAndNegotiation/disclaimer")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(disclaimer.contains("NOT A SIGNED OR BINDING LEASE"));
}
