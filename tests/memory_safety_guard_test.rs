//! Comprehensive memory-safety, OOM-regression, and architectural guardrail test suite.
//!
//! Guards both:
//! 1. **Runtime regressions** for every memory/OOM/role-isolation bug we fixed:
//!    - Streaming narrow-section ZIP listing sync (no `ReportSectionMarket` rehydration,
//!      no `l1_reports` pollution, lossless `extract_listings_from_report` parity).
//!    - Batch readers (`list_cached_reports_by_zip`, `list_osrm_degraded_reports`) never
//!      polluting `l1_reports`.
//!    - Byte-weighted eviction on `DbStore::l1_reports`, `DbStore::l1_market_snapshots`,
//!      `SpatialTileCache`, and `HttpClient::l1_cache`.
//!    - `KeyedMutexPool` strict mutual exclusion + zero retained entries across thousands of keys
//!      and cancelled waiters.
//!    - `RunMode::Web` and Cloud external-scheduler isolation (zero legacy duplicate sync/OSRM loops).
//!    - Bounded `light_scan` cold-report hydration.
//! 2. **Static codebase architectural guardrails** scanning `public/src` and `cloud/src` so
//!    future PRs cannot re-introduce unweighted payload caches, caches without TTL/TTI,
//!    unbounded static `DashMap`s, per-key `DashMap<_, Arc<Mutex<_>>>` leaks, classic
//!    `mem::forget`/`Box::leak`/`Arc::new_cyclic` leaks, or unbounded batch report hydration.

use open_estate::db::DbStore;
use open_estate::memory_guard::{estimate_json_value_bytes, weigh_bytes, KeyedMutexPool};
use open_estate::scanner::SpatialTileCache;
use open_estate::search::light_scan::{light_scan_listings, LightScanOptions};
use open_estate::search::sync::{
    extract_listings_from_report, sync_zip_listings, LISTING_HARVEST_REPORT_SECTIONS,
};
use open_estate::shared::{EnvConfig, HttpClient};
use open_estate::web::server::{
    should_spawn_legacy_osrm_loop, should_spawn_legacy_sync_loop, RunMode, StartupBackgroundOptions,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

fn make_temp_db_env(prefix: &str) -> (EnvConfig, PathBuf) {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("mem_guard.sqlite");
    let db_str = db_path.to_string_lossy().into_owned();
    let env = EnvConfig::from_map(HashMap::from([
        ("DATABASE_PROVIDER".to_string(), "sqlite".to_string()),
        ("SQLITE_DB_PATH".to_string(), db_str.clone()),
        ("SQLITE_PATH".to_string(), db_str),
    ]));
    (env, dir)
}

/// Builds a realistic cached report containing EVERY field consumed by `extract_listings_from_report`
/// (including safety/noise/seismic facets, `merge_report_shopping_json`, nearby active listings,
/// and sold comps) PLUS multi-hundred-KB heavy sections (`market`, `house3d`, `walkthroughSlides`,
/// `translations`) that ZIP listing harvest MUST skip.
fn build_heavy_fixture_report(idx: usize, zip: &str) -> (String, Value) {
    let slug = format!("10{idx}-synthgrove-ave-san-jose-ca-{zip}");
    let display_addr = format!("10{idx} Synthgrove Ave, San Jose, CA {zip}");
    let huge_market_series: Vec<Value> = (0..180)
        .map(|m| {
            json!({
                "month": format!("2015-{:02}", (m % 12) + 1),
                "zhvi": 1_200_000 + m * 2500,
                "zori": 3_800 + m * 12,
                "inventory": 45 + (m % 20),
                "padding": "M".repeat(512),
            })
        })
        .collect();
    let huge_house3d_blob = "3".repeat(128 * 1024);
    let huge_slides_blob = "S".repeat(64 * 1024);
    let huge_i18n_blob = "T".repeat(64 * 1024);

    let report = json!({
        "meta": {
            "slug": slug,
            "displayAddress": display_addr,
            "generatedAt": "2026-11-28T00:00:00Z",
        },
        "summary": {
            "verdict": "Strong Buy",
            "scores": { "overall": 84.5 },
        },
        "geo": {
            "displayAddress": display_addr,
            "city": "San Jose",
            "state": "CA",
            "zip": zip,
            "lat": 37.25 + (idx as f64) * 0.0005,
            "lon": -121.89 - (idx as f64) * 0.0005,
            "fips": { "county": "06085" },
            "schoolDistricts": { "unified": "San Jose Unified School District" },
        },
        "decisionFactors": {
            "safety": { "agencySafetyScore": 78.0 }
        },
        "facts": {
            "beds": 4,
            "baths": 2.5,
            "sqft": 2150,
            "lotSqft": 6500,
            "yearBuilt": 1978,
            "stories": 2,
            "hoaMonthly": 0,
            "propertyType": "Single Family Residence",
            "architecturalStyle": "Ranch",
            "garageSpaces": 2,
            "hasPool": true,
            "features": ["Hardwood floors", "Updated kitchen", "Cul-de-sac", "Solar"],
            "neighborhood": "Almaden Valley",
            "mlsListing": {
                "status": "Active",
                "listPrice": 1_650_000 + (idx as i64) * 10_000,
                "daysOnMarket": 12,
                "listDate": "2026-11-15",
                "mlsNumber": format!("ML8199{idx:04}"),
            },
            "nearbyListings": [
                {
                    "address": format!("20{idx} Synthmaple Ct, San Jose, CA {zip}"),
                    "price": 1_590_000,
                    "beds": 3,
                    "baths": 2,
                    "sqft": 1850,
                    "status": "Active",
                    "lat": 37.251,
                    "lon": -121.891,
                }
            ],
            "comps": [
                {
                    "address": format!("30{idx} Synthcedar Ln, San Jose, CA {zip}"),
                    "price": 1_540_000,
                    "beds": 4,
                    "baths": 2,
                    "sqft": 2050,
                    "soldDate": "2026-09-20",
                    "note": "1-story remodeled",
                }
            ],
        },
        "modules": {
            "valuation": {
                "data": {
                    "estimate": { "value": 1_680_000 },
                    "ownership": {
                        "monthly": { "total": 9850 },
                        "assumptions": { "propertyTaxRate": 0.0125 },
                    },
                }
            },
            "civic": {
                "data": {
                    "scores": { "walkability": 64.0, "safety": 78.0 },
                    "crime": { "safetyScore": 78.0 },
                }
            },
            "hazards": {
                "data": {
                    "flood": { "zone": "X" },
                    "wildfire": { "california": { "inFhsz": false, "fhszClass": 0 } },
                    "earthquake": { "designMaps": { "pgaM": 0.42 } },
                }
            },
            "environment": {
                "data": {
                    "noise": { "estLdnDb": 48.0 },
                    "water": { "primary": { "name": "San Jose Water Company" } },
                }
            },
            "buyerDiligence": {
                "data": {
                    "ongoingCosts": {
                        "monthlyUtilities": {
                            "electricCarrier": {
                                "shortName": "PG&E",
                                "utilityType": "IOU",
                                "ratePerKwhUsd": 0.38,
                            },
                            "gasCarrier": {
                                "carrierName": "PG&E",
                                "ratePerThermUsd": 2.45,
                            },
                            "waterSewerTrash": {
                                "waterCarrierName": "San Jose Water",
                                "waterSourceType": "municipal",
                                "sewerType": "municipal",
                            },
                            "totalMonthlyUtilitiesUsd": 340,
                        },
                        "allInMonthlyBurn": { "allInMonthlyBurnUsd": 10_200 },
                        "specialTaxDistricts": { "hasConfirmedOrSuspectedDistrict": false },
                    },
                    "connectivity": {
                        "broadbandCatalog": {
                            "verificationStatus": "fcc_location_verified",
                            "fiberConfirmedFcc": true,
                            "internetTier": "Fiber Gigabit",
                            "fiberAvailable": true,
                            "highSpeedAvailable": true,
                            "maxDownloadMbps": 1000,
                            "maxUploadMbps": 1000,
                            "fiberCarriers": [{ "carrierName": "AT&T Fiber" }],
                        }
                    },
                }
            },
            "propertyFeatures": {
                "data": {
                    "tags": [
                        { "id": "solar_rooftop", "status": "confirmed" },
                        { "id": "ev_charger", "status": "confirmed" },
                        { "id": "heat_pump", "status": "confirmed" },
                    ]
                }
            },
            "aiAnalyst": {
                "data": {
                    "aboutHome": "Quiet cul-de-sac home with remodeled kitchen and hardwood floors."
                }
            },
            "remodelAndRebuild": {
                "data": {
                    "adu": { "eligible": true }
                }
            },
            "market": {
                "data": {
                    "zip": zip,
                    "series": huge_market_series,
                    "historicalMonthlySeries": [
                        { "month": "2026-10", "medianPrice": 1_620_000, "blob": "H".repeat(64 * 1024) }
                    ],
                }
            },
            "house3d": {
                "data": {
                    "meshBlob": huge_house3d_blob,
                }
            },
        },
        "house3d": { "scene": "X".repeat(64 * 1024) },
        "walkthroughSlides": { "slides": [huge_slides_blob] },
        "translations": { "zh": huge_i18n_blob },
    });
    (slug, report)
}

#[tokio::test]
async fn zip_sync_streams_narrow_sections_without_l1_pollution_or_market_rehydration() {
    let (env, dir) = make_temp_db_env("open-estate-mem-zipsync");
    let db = DbStore::connect(&env).await.unwrap();
    db.ensure_schema().await.unwrap();

    let mut fixtures = Vec::new();
    for i in 0..12 {
        let (slug, rep) = build_heavy_fixture_report(i, "95118");
        db.put_cached_report_v3(&slug, &rep).await.unwrap();
        fixtures.push((slug, rep));
    }

    // Clear L1 caches so we can prove ZIP sync leaves them at ZERO entries!
    db.l1_reports.invalidate_all();
    db.l1_market_snapshots.invalidate_all();
    db.l1_reports.run_pending_tasks().await;
    db.l1_market_snapshots.run_pending_tasks().await;
    assert_eq!(db.l1_reports.entry_count(), 0);
    assert_eq!(db.l1_market_snapshots.entry_count(), 0);

    // 1. Parity check: narrow-section report MUST produce 100% identical ListingInputs as full report.
    let (sample_slug, full_rep) = &fixtures[0];
    let narrow_rep = db
        .get_cached_report_sections_value(sample_slug, LISTING_HARVEST_REPORT_SECTIONS)
        .await
        .unwrap()
        .expect("narrow report must load");

    // Heavy excluded sections must NOT be loaded at all.
    assert!(narrow_rep.get("market").is_none());
    assert!(narrow_rep.pointer("/modules/market").is_none());
    assert!(narrow_rep.get("house3d").is_none());
    assert!(narrow_rep.pointer("/modules/house3d").is_none());
    assert!(narrow_rep.get("walkthroughSlides").is_none());
    assert!(narrow_rep.get("translations").is_none());

    // Narrow report heap footprint must be dramatically smaller than full report.
    let full_bytes = estimate_json_value_bytes(full_rep);
    let narrow_bytes = estimate_json_value_bytes(&narrow_rep);
    assert!(
        narrow_bytes * 5 < full_bytes,
        "narrow report ({narrow_bytes} B) should be <20% of full report ({full_bytes} B)"
    );

    let full_listings = extract_listings_from_report(full_rep);
    let narrow_listings = extract_listings_from_report(&narrow_rep);
    assert_eq!(
        serde_json::to_value(&full_listings).unwrap(),
        serde_json::to_value(&narrow_listings).unwrap(),
        "narrow section harvest must have 100% parity with full report listing extraction"
    );
    assert_eq!(narrow_listings.len(), 3, "subject + 1 nearby active + 1 sold comp");

    // 2. End-to-end sync_zip_listings must harvest all 12 reports while leaving L1 caches EMPTY.
    let http = HttpClient::offline_loopback_only(None);
    let res = sync_zip_listings(&db, &http, &env, "95118", false)
        .await
        .unwrap();
    assert!(
        res.upserted >= 36,
        "expected >= 36 upserted listings (12 reports x 3), got {}",
        res.upserted
    );

    db.l1_reports.run_pending_tasks().await;
    db.l1_market_snapshots.run_pending_tasks().await;
    assert_eq!(
        db.l1_reports.entry_count(),
        0,
        "sync_zip_listings must NEVER pollute db.l1_reports"
    );
    assert_eq!(
        db.l1_market_snapshots.entry_count(),
        0,
        "sync_zip_listings must NEVER trigger zip_market_snapshots rehydration"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn batch_readers_never_pollute_l1_reports_and_l1_caches_enforce_byte_weights() {
    let (env, dir) = make_temp_db_env("open-estate-mem-batch-l1");
    let db = DbStore::connect(&env).await.unwrap();
    db.ensure_schema().await.unwrap();

    for i in 0..4 {
        let (slug, mut rep) = build_heavy_fixture_report(i, "95124");
        // Mark degraded OSRM so list_osrm_degraded_reports returns it too.
        rep["modules"]["access"] = json!({
            "data": { "destinations": [{ "estimateReason": "router_down" }] }
        });
        db.put_cached_report_v3(&slug, &rep).await.unwrap();
    }

    db.l1_reports.invalidate_all();
    db.l1_reports.run_pending_tasks().await;
    assert_eq!(db.l1_reports.entry_count(), 0);

    let by_zip = db.list_cached_reports_by_zip("95124").await.unwrap();
    assert_eq!(by_zip.len(), 4);
    db.l1_reports.run_pending_tasks().await;
    assert_eq!(
        db.l1_reports.entry_count(),
        0,
        "list_cached_reports_by_zip must NOT populate l1_reports"
    );

    let degraded = db.list_osrm_degraded_reports(50).await.unwrap();
    assert_eq!(degraded.len(), 4);
    db.l1_reports.run_pending_tasks().await;
    assert_eq!(
        db.l1_reports.entry_count(),
        0,
        "list_osrm_degraded_reports must NOT populate l1_reports"
    );

    // Single-report interactive read DOES populate l1_reports with real byte weight (>> 1).
    let (slug0, _) = build_heavy_fixture_report(0, "95124");
    let single = db.get_cached_report(&slug0).await.unwrap();
    assert!(single.is_some());
    db.l1_reports.run_pending_tasks().await;
    assert_eq!(db.l1_reports.entry_count(), 1);
    assert!(
        db.l1_reports.weighted_size() > 100_000,
        "l1_reports must weigh entries by actual heap bytes, got {}",
        db.l1_reports.weighted_size()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn spatial_tile_cache_enforces_byte_budget_and_caps_namespaces() {
    let budget = 256 * 1024;
    let cache = SpatialTileCache::new_with_max_bytes(budget, Duration::from_secs(60));
    let payload = json!({ "data": "A".repeat(32 * 1024) });

    // Insert 30 tiles x ~32 KiB (~960 KiB total) into a 256 KiB budget.
    for i in 0..30 {
        let key = format!("tile:ns{i}:500m:{i}:0");
        let p = payload.clone();
        let _ = cache.get_or_fetch(key, move || async move { Ok(p) }).await.unwrap();
    }
    cache.run_pending_tasks().await;
    assert!(
        cache.weighted_size() <= budget,
        "SpatialTileCache weighted_size ({}) must stay <= byte budget ({budget})",
        cache.weighted_size()
    );

    // Namespace counters map must cap at 256 distinct namespaces even under arbitrary keys.
    for i in 0..400 {
        let key = format!("tile:arbitrary_ns_{i}:500m:1:1");
        let _ = cache
            .get_or_fetch(key, || async { Ok(json!({"ok": true})) })
            .await
            .unwrap();
    }
    assert!(
        cache.namespace_count() <= 256,
        "by_namespace must be bounded <= 256, got {}",
        cache.namespace_count()
    );
}

#[tokio::test]
async fn keyed_mutex_pool_prevents_unbounded_growth_and_serializes_access() {
    let pool = Arc::new(KeyedMutexPool::new());
    let in_cs = Arc::new(AtomicUsize::new(0));
    let max_in_cs = Arc::new(AtomicUsize::new(0));

    let mut tasks = Vec::new();
    for _ in 0..48 {
        let p = Arc::clone(&pool);
        let cur = Arc::clone(&in_cs);
        let max = Arc::clone(&max_in_cs);
        tasks.push(tokio::spawn(async move {
            let _g = p.lock("shared-slug").await;
            let now = cur.fetch_add(1, Ordering::SeqCst) + 1;
            max.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(1)).await;
            cur.fetch_sub(1, Ordering::SeqCst);
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(max_in_cs.load(Ordering::SeqCst), 1);
    assert_eq!(pool.len(), 0);

    for i in 0..10_000 {
        let _g = pool.lock(format!("slug-{i}")).await;
    }
    assert_eq!(
        pool.len(),
        0,
        "KeyedMutexPool must retain 0 entries after 10,000 unique locks release"
    );
}

#[test]
fn run_mode_web_and_cloud_scheduler_never_spawn_duplicate_legacy_loops() {
    let sync_and_osrm_env = EnvConfig::from_map(HashMap::from([
        ("AUTO_SYNC_ENABLED".to_string(), "true".to_string()),
        ("SYNC_INTERVAL_MIN".to_string(), "15".to_string()),
        (
            "OSRM_BASE_URL".to_string(),
            "http://osrm.internal:5000".to_string(),
        ),
    ]));
    let oss_opts = StartupBackgroundOptions {
        external_scheduler_owns_periodic_jobs: false,
    };
    let cloud_opts = StartupBackgroundOptions {
        external_scheduler_owns_periodic_jobs: true,
    };

    // Web mode NEVER spawns legacy ZIP sync loop; Cloud web mode also skips legacy OSRM loop
    // (external scheduler owns periodic jobs), while standalone OSS keeps lightweight OSRM watcher.
    assert!(!should_spawn_legacy_sync_loop(
        &sync_and_osrm_env,
        RunMode::Web,
        oss_opts
    ));
    assert!(should_spawn_legacy_osrm_loop(
        &sync_and_osrm_env,
        RunMode::Web,
        oss_opts
    ));
    assert!(!should_spawn_legacy_sync_loop(
        &sync_and_osrm_env,
        RunMode::Web,
        cloud_opts
    ));
    assert!(!should_spawn_legacy_osrm_loop(
        &sync_and_osrm_env,
        RunMode::Web,
        cloud_opts
    ));

    // Cloud (external scheduler owns periodic jobs) NEVER duplicates legacy sync or OSRM loops.
    assert!(!should_spawn_legacy_sync_loop(
        &sync_and_osrm_env,
        RunMode::Scanner,
        cloud_opts
    ));
    assert!(!should_spawn_legacy_osrm_loop(
        &sync_and_osrm_env,
        RunMode::Scanner,
        cloud_opts
    ));
    assert!(!should_spawn_legacy_sync_loop(
        &sync_and_osrm_env,
        RunMode::All,
        cloud_opts
    ));
    assert!(!should_spawn_legacy_osrm_loop(
        &sync_and_osrm_env,
        RunMode::All,
        cloud_opts
    ));

    // Standalone OSS (no external scheduler) still spawns both loops in All and Scanner modes.
    assert!(should_spawn_legacy_sync_loop(
        &sync_and_osrm_env,
        RunMode::Scanner,
        oss_opts
    ));
    assert!(should_spawn_legacy_osrm_loop(
        &sync_and_osrm_env,
        RunMode::Scanner,
        oss_opts
    ));
    assert!(should_spawn_legacy_sync_loop(
        &sync_and_osrm_env,
        RunMode::All,
        oss_opts
    ));
    assert!(should_spawn_legacy_osrm_loop(
        &sync_and_osrm_env,
        RunMode::All,
        oss_opts
    ));
}

#[tokio::test]
async fn light_scan_cold_report_hydration_succeeds_under_bounded_concurrency() {
    let (env, dir) = make_temp_db_env("open-estate-mem-lightscan");
    let db = DbStore::connect(&env).await.unwrap();
    db.ensure_schema().await.unwrap();
    let http = HttpClient::offline_loopback_only(None);

    for i in 0..10 {
        let (slug, rep) = build_heavy_fixture_report(i, "95125");
        db.put_cached_report_v3(&slug, &rep).await.unwrap();
    }
    let synced = sync_zip_listings(&db, &http, &env, "95125", false)
        .await
        .unwrap();
    assert!(synced.upserted >= 10);

    let all_rows = db
        .query_listings_in_areas(&["95125".to_string()], &[], None, 100)
        .await
        .unwrap();
    let rows: Vec<_> = all_rows
        .into_iter()
        .filter(|r| r.report_slug.is_some())
        .collect();
    assert_eq!(rows.len(), 10);

    db.l1_reports.invalidate_all();
    db.l1_reports.run_pending_tasks().await;

    let mut opts = LightScanOptions::default();
    opts.force_refresh = true;
    let res = light_scan_listings(&db, &http, &env, &rows, &opts)
        .await
        .unwrap();
    assert_eq!(res.hydrated_full_report, 10);
    assert_eq!(res.factors.len(), 10);
    assert_eq!(
        db.l1_reports.entry_count(),
        0,
        "light_scan cold report hydration must read narrow sections without polluting l1_reports"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn weigh_bytes_never_returns_zero_or_overflows() {
    assert!(weigh_bytes(0) >= 64);
    assert_eq!(weigh_bytes(usize::MAX), u32::MAX);
}

// =================================================================================================
// Static Architectural Memory-Guard Meta-Tests (scan every .rs file in public/src & cloud/src)
// =================================================================================================

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("public/ sits directly under workspace root")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_rs_files(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(p);
        }
    }
}

fn all_workspace_src_files() -> Vec<(String, PathBuf)> {
    let root = repo_root();
    let mut files = Vec::new();
    for sub in ["public/src", "cloud/src"] {
        let d = root.join(sub);
        if d.is_dir() {
            collect_rs_files(&d, &mut files);
        }
    }
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            (rel, p)
        })
        .collect()
}

/// Strips `#[cfg(test)]` tail sections and single-line `//` comments so static guards audit
/// production source code cleanly.
fn prod_lines(content: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let lines: Vec<&str> = content.lines().collect();
    for (idx, raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed == "#[cfg(test)]" {
            // Stop at trailing inline unit-test module if `mod tests` follows.
            if lines
                .get(idx + 1)
                .map(|l| l.trim().starts_with("mod "))
                .unwrap_or(false)
            {
                break;
            }
        }
        let code = raw.split("//").next().unwrap_or("");
        out.push((idx + 1, code.to_string()));
    }
    out
}

#[test]
fn guard_no_classic_rust_memory_leaks_in_src() {
    let forbidden = ["mem::forget(", "Box::leak(", "Arc::new_cyclic("];
    let mut violations = Vec::new();

    for (rel, path) in all_workspace_src_files() {
        let content = std::fs::read_to_string(&path).unwrap();
        for (line_no, code) in prod_lines(&content) {
            for pat in forbidden {
                if code.contains(pat) {
                    violations.push(format!("{rel}:{line_no}: forbidden `{pat}` -> {}", code.trim()));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Classic Rust memory leak primitive detected in production source:\n{}",
        violations.join("\n")
    );
}

#[test]
fn guard_every_moka_cache_has_bounds_ttl_and_payload_weigher() {
    // Small fixed-size struct/token/AppState-singleton caches explicitly audited as safe with
    // item-count capacity only (no variable-size JSON/String/Bytes payloads).
    let small_unweighted_allowlist: HashSet<(&str, &str)> = HashSet::from([
        ("public/src/extensions/shared_cache.rs", "singleflight:"),
        ("public/src/extensions/shared_cache.rs", "query_hints:"),
        ("public/src/modules/commute.rs", "CELL_CACHE"),
        ("public/src/modules/ev_electrification.rs", "CLIMATE_5YR_CACHE"),
        ("public/src/modules/live_tariffs.rs", "CLIMATE_CACHE"),
        ("public/src/modules/solar.rs", "CLIMATE_CACHE"),
        ("public/src/modules/solar.rs", "HORIZON_CACHE"),
        ("public/src/web/admin_console.rs", "PROXY_AUDIT_SEEN_CACHE"),
        ("public/src/web/ip_geo.rs", "IP_GEO_CACHE"),
        ("public/src/web/media_api.rs", "GOOGLE_TILE_SESSION_CACHE"),
        ("public/src/shared.rs", "host_semaphores"),
        ("cloud/src/batch/mod.rs", "SCHEDULER_HANDLES"),
        ("cloud/src/batch/routes.rs", "SCAN_ENGINES"),
        ("cloud/src/marketplace/routes.rs", "MARKETPLACE_CLICK_STORES"),
        ("cloud/src/disclosures/gmail.rs", "OAUTH_TOKEN_CACHE"),
        ("cloud/src/disclosures/mls_bbo.rs", "RESO_OAUTH_TOKEN_CACHE"),
        ("cloud/src/rental_market/refresh.rs", "SOURCE_GATES"),
    ]);

    // Tiny process-lifetime AppState-pointer singleton maps (max 64-128 entries) that do not expire.
    let no_ttl_singleton_allowlist: HashSet<(&str, &str)> = HashSet::from([
        ("cloud/src/batch/mod.rs", "SCHEDULER_HANDLES"),
        ("cloud/src/batch/routes.rs", "SCAN_ENGINES"),
        ("cloud/src/marketplace/routes.rs", "MARKETPLACE_CLICK_STORES"),
    ]);

    let mut violations = Vec::new();
    let mut audited_caches = 0usize;

    for (rel, path) in all_workspace_src_files() {
        let content = std::fs::read_to_string(&path).unwrap();
        let lines = prod_lines(&content);

        for i in 0..lines.len() {
            let (line_no, ref code) = lines[i];
            if !code.contains("Cache::builder(") {
                continue;
            }
            audited_caches += 1;

            // Gather header context (up to 6 lines before) and builder chain (until `.build()`).
            let ctx_start = i.saturating_sub(6);
            let header_ctx: String = lines[ctx_start..=i]
                .iter()
                .map(|(_, l)| l.as_str())
                .collect::<Vec<_>>()
                .join("\n");

            let mut chain = String::new();
            for (_, l) in lines.iter().skip(i).take(30) {
                chain.push_str(l);
                chain.push('\n');
                if l.contains(".build()") {
                    break;
                }
            }

            if !chain.contains(".max_capacity(") {
                violations.push(format!(
                    "{rel}:{line_no}: Cache::builder() is missing `.max_capacity(...)`"
                ));
            }

            let is_singleton_no_ttl = no_ttl_singleton_allowlist
                .iter()
                .any(|(f, tok)| *f == rel.as_str() && header_ctx.contains(tok));
            if !is_singleton_no_ttl
                && !chain.contains(".time_to_live(")
                && !chain.contains(".time_to_idle(")
            {
                violations.push(format!(
                    "{rel}:{line_no}: Cache::builder() is missing `.time_to_live(...)` or `.time_to_idle(...)`"
                ));
            }

            let is_allowlisted_small = small_unweighted_allowlist
                .iter()
                .any(|(f, tok)| *f == rel.as_str() && header_ctx.contains(tok));
            if !is_allowlisted_small && !chain.contains(".weigher(") {
                violations.push(format!(
                    "{rel}:{line_no}: variable-payload Cache::builder() is missing `.weigher(...)` byte budget! \
                     Add a `.weigher(...)` with `memory_guard::weigh_bytes(...)` (or, if strictly a tiny \
                     fixed-size struct cache, add to `small_unweighted_allowlist` with justification)."
                ));
            }
        }
    }

    assert!(
        audited_caches >= 35,
        "Expected to audit >= 35 moka caches across public/src + cloud/src, found only {audited_caches}"
    );
    assert!(
        violations.is_empty(),
        "Memory-safety guardrail failed for moka caches:\n{}",
        violations.join("\n")
    );
}

#[test]
fn guard_no_unbounded_static_mutable_maps_in_src() {
    // Audited mutable static maps with verified bounding/eviction in their owning module.
    let bounded_static_maps: HashMap<(&str, &str), &str> = HashMap::from([
        (("public/src/modules/commute.rs", "DATA_VERSIONS"), "DATA_VERSIONS.clear()"),
        (("public/src/modules/commute.rs", "ROUTER_COOLDOWNS"), "ROUTER_COOLDOWNS.retain("),
        (("public/src/modules/routing_providers.rs", "POOL_RR_COUNTERS"), "POOL_RR_COUNTERS.clear()"),
        (("public/src/modules/broadband_live.rs", "BROADBAND_DB_CACHE"), "guard.clear()"),
        (("public/src/modules/school_metrics.rs", "STORE_POOL_CACHE"), "guard.clear()"),
        (("public/src/web/server.rs", "LAST_ATTEMPT"), "LAST_ATTEMPT.retain("),
        (("cloud/src/tier_config.rs", "SYNCED_DB_SEEDS"), "SYNCED_DB_SEEDS.clear()"),
        (("cloud/src/commercial/mod.rs", "API_KEY_RPM_BUCKETS"), "API_KEY_RPM_BUCKETS.retain("),
        (("cloud/src/commercial/mod.rs", "AUTH_IP_RATE_BUCKETS"), "AUTH_IP_RATE_BUCKETS.retain("),
        (("cloud/src/commercial/mod.rs", "AUTH_EMAIL_RATE_BUCKETS"), "AUTH_EMAIL_RATE_BUCKETS.retain("),
        (("cloud/src/commercial/mod.rs", "OTP_SEND_BUCKETS"), "OTP_SEND_BUCKETS.retain("),
        (("cloud/src/commercial/mod.rs", "OTP_VERIFY_FAILURES"), "OTP_VERIFY_FAILURES.retain("),
        (("cloud/src/commercial/mod.rs", "REQUEST_CHARGED_API_KEYS"), "task_local!"),
        (("cloud/src/scheduler/runner.rs", "GLOBAL_HANDLER_MAP"), "register_job_kind"),
    ]);

    let mut violations = Vec::new();

    for (rel, path) in all_workspace_src_files() {
        let content = std::fs::read_to_string(&path).unwrap();
        let lines = prod_lines(&content);

        for (i, (line_no, code)) in lines.iter().enumerate() {
            let trimmed = code.trim();
            if !(trimmed.starts_with("static ") || trimmed.starts_with("pub static ") || trimmed.starts_with("pub(crate) static ")) {
                continue;
            }
            // Combine with next line only if the declaration wraps across lines.
            let decl = if !trimmed.ends_with(';') {
                if let Some((_, next)) = lines.get(i + 1) {
                    format!("{trimmed} {}", next.trim())
                } else {
                    trimmed.to_string()
                }
            } else {
                trimmed.to_string()
            };

            let is_map_type = decl.contains("DashMap<")
                || decl.contains("HashMap<")
                || decl.contains("BTreeMap<")
                || decl.contains("HashSet<")
                || decl.contains("BTreeSet<")
                || decl.contains("VecDeque<");
            if !is_map_type {
                continue;
            }

            // Read-only static lookup tables (`Lazy<HashSet<&'static str>>`, `Lazy<HashMap<&'static str, ...>>`)
            // have no interior mutability and cannot leak.
            let is_mutable = decl.contains("DashMap<")
                || decl.contains("Mutex<")
                || decl.contains("RwLock<");
            if !is_mutable {
                continue;
            }

            // Strictly forbid per-key `DashMap<_, Arc<Mutex<_>>>` (must use `KeyedMutexPool`).
            if decl.contains("DashMap<") && decl.contains("Mutex<()>") {
                violations.push(format!(
                    "{rel}:{line_no}: unbounded per-key lock DashMap detected (`{trimmed}`). Use `open_estate::memory_guard::KeyedMutexPool` instead!"
                ));
                continue;
            }

            // Extract static identifier name.
            let name = trimmed
                .split_whitespace()
                .skip_while(|t| *t != "static")
                .nth(1)
                .unwrap_or("")
                .trim_end_matches(':');

            match bounded_static_maps.get(&(rel.as_str(), name)) {
                Some(required_guard) => {
                    if !content.contains(required_guard) {
                        violations.push(format!(
                            "{rel}:{line_no}: allowlisted static map `{name}` is missing required eviction guard `{required_guard}`!"
                        ));
                    }
                }
                None => {
                    violations.push(format!(
                        "{rel}:{line_no}: unaudited mutable static map `{name}` (`{trimmed}`). \
                         Prefer a byte-weighted `moka::Cache` with TTL/TTI or `KeyedMutexPool`; \
                         if a bounded DashMap is strictly required, add eviction + register in `bounded_static_maps`."
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Unbounded mutable static map guardrail failed:\n{}",
        violations.join("\n")
    );
}

#[test]
fn guard_no_oom_batch_report_hydration_or_unbounded_try_join_all() {
    let root = repo_root();

    // 1. sync.rs must never call `list_cached_reports_by_zip` (must stream narrow sections).
    let sync_src = std::fs::read_to_string(root.join("public/src/search/sync.rs")).unwrap();
    let sync_prod: String = prod_lines(&sync_src)
        .into_iter()
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !sync_prod.contains("list_cached_reports_by_zip("),
        "public/src/search/sync.rs must NOT call list_cached_reports_by_zip (causes OOMKilled); \
         use streaming list_cached_report_slugs_by_zip + get_cached_report_sections_value"
    );

    // 2. light_scan.rs must never use unbounded `try_join_all`.
    let ls_src = std::fs::read_to_string(root.join("public/src/search/light_scan.rs")).unwrap();
    let ls_prod: String = prod_lines(&ls_src)
        .into_iter()
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !ls_prod.contains("try_join_all("),
        "public/src/search/light_scan.rs must NOT use unbounded try_join_all; use stream::iter(...).buffer_unordered(...)"
    );

    // 3. db/mod.rs must not use unbounded `try_join_all` and must bypass L1 in batch readers.
    let db_src = std::fs::read_to_string(root.join("public/src/db/mod.rs")).unwrap();
    let db_prod: String = prod_lines(&db_src)
        .into_iter()
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !db_prod.contains("try_join_all("),
        "public/src/db/mod.rs must NOT use unbounded try_join_all; use bounded buffer_unordered"
    );
    assert!(
        db_prod.contains("get_cached_report_inner(&sl, false)")
            && db_prod.contains("get_cached_report_inner(&h.slug, false)"),
        "list_cached_reports_by_zip and list_osrm_degraded_reports must bypass l1_reports population"
    );

    // 4. cloud/src/batch/mod.rs must gate SchedulerRunner startup behind `should_spawn_scheduler_runner`.
    let batch_src = std::fs::read_to_string(root.join("cloud/src/batch/mod.rs")).unwrap();
    assert!(
        batch_src.contains("should_spawn_scheduler_runner("),
        "cloud/src/batch/mod.rs must gate SchedulerRunner behind should_spawn_scheduler_runner so RUN_MODE=web stays HTTP-only"
    );

    // 5. cloud/src/disclosures/backup.rs must stream SQLite snapshots instead of fs::read(&sqlite_path).
    let backup_src = std::fs::read_to_string(root.join("cloud/src/disclosures/backup.rs")).unwrap();
    let backup_prod: String = prod_lines(&backup_src)
        .into_iter()
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !backup_prod.contains("fs::read(&sqlite_path)"),
        "cloud/src/disclosures/backup.rs must stream SQLite snapshot compression rather than fs::read(&sqlite_path)"
    );
}

#[test]
fn guard_every_keyed_rate_limiter_prunes_stale_keys() {
    let mut violations = Vec::new();
    for (rel, path) in all_workspace_src_files() {
        let content = std::fs::read_to_string(&path).unwrap();
        let prod: String = prod_lines(&content)
            .into_iter()
            .map(|(_, l)| l)
            .collect::<Vec<_>>()
            .join("\n");
        // Ignore pure factory helper `yaml_runner.rs::build_default_keyed_limiter` (currently unused constructor).
        if rel == "public/src/extensions/yaml_runner.rs" {
            continue;
        }
        if prod.contains("DefaultKeyedRateLimiter<") && !prod.contains(".retain_recent()") {
            violations.push(format!(
                "{rel}: uses `DefaultKeyedRateLimiter` without calling `.retain_recent()` to bound key growth"
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "Keyed rate limiter memory guardrail failed:\n{}",
        violations.join("\n")
    );
}
