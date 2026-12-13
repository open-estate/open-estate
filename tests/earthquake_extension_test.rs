//! Unit and live integration tests for the expanded `usgs_asce7_seismic` extension
//! and `hazards` Last-10 Recent Earthquakes pipeline.
//!
//! Strict zero-mock policy: deterministic pure-logic tests use structured GeoJSON/JSON inputs,
//! offline checks use `HttpClient::offline_loopback_only`, and live tests query real USGS
//! ASCE 7-22 & ANSS ComCat endpoints.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use open_estate::db::{DbStore, PropertyLazyArtifactRow};
use open_estate::extensions::aggregator::aggregate_envelopes;
use open_estate::extensions::manifest::{
    parse_and_validate_package_with_origin, ManifestValidationOrigin,
};
use open_estate::extensions::proto::{
    decode_proto_bytes, encode_proto_bytes, extension_envelope_proto::Payload,
    proto_from_canonical_json, proto_to_canonical_json, CapabilityDomain, DriverKind,
    ExtensionEnvelopeProto, ExtensionQueryProto, ExtensionTier, HazardSummaryProto, LicenseClass,
    ProvenanceTier, RecentEarthquakeProto, ShareScope, SourceAttributionProto,
};
use open_estate::extensions::ExtensionHub;
use open_estate::guardrails::HttpDefenseShield;
use open_estate::lazy::apply_artifact_payload_to_report;
use open_estate::modules::earthquake::{
    build_recent_earthquakes_map_layer, fetch_recent_earthquakes, is_asce7_out_of_bounds_response,
    magnitude_hex_color, parse_asce7_design_maps, parse_recent_earthquakes_geojson,
    recent_earthquakes_to_proto, recompute_recent_earthquakes_for_point,
    RECENT_EARTHQUAKES_LAYER_ID, RECENT_EARTHQUAKES_LIMIT, RECENT_EARTHQUAKES_MIN_MAG,
    USGS_SEISMIC_EXT_ID,
};
use open_estate::modules::hazards::run_hazards;
use open_estate::shared::{EnvConfig, HttpClient};
use open_estate::web::render::apply_runtime_module_filter;
use open_estate::web::server::{build_router, AppState};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use tower::ServiceExt;
use uuid::Uuid;

fn empty_env() -> EnvConfig {
    EnvConfig::from_map(HashMap::new())
}

fn sample_comcat_feature(
    id: &str,
    mag: f64,
    place: &str,
    time_ms: i64,
    lon: f64,
    lat: f64,
    depth_km: f64,
    felt: Option<i64>,
    mmi: Option<f64>,
    tsunami: i64,
) -> Value {
    json!({
        "type": "Feature",
        "id": id,
        "properties": {
            "mag": mag,
            "magType": "md",
            "place": place,
            "time": time_ms,
            "url": format!("https://earthquake.usgs.gov/earthquakes/eventpage/{id}"),
            "felt": felt,
            "mmi": mmi,
            "tsunami": tsunami,
            "type": "earthquake"
        },
        "geometry": {
            "type": "Point",
            "coordinates": [lon, lat, depth_km]
        }
    })
}

#[test]
fn manifest_and_hub_registration_conform_to_oss_public_open_data_contract() {
    let ext_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("extensions")
        .join(USGS_SEISMIC_EXT_ID);
    let yaml = fs::read_to_string(ext_dir.join("manifest.yaml")).expect("read manifest.yaml");
    let pkg = parse_and_validate_package_with_origin(
        &yaml,
        None,
        Some(true),
        ManifestValidationOrigin::PublicOss,
    )
    .expect("strict OSS manifest validation");

    assert_eq!(pkg.extension_id, USGS_SEISMIC_EXT_ID);
    assert_eq!(pkg.driver, DriverKind::DriverNativeAdapter);
    assert_eq!(pkg.tier_enum, ExtensionTier::Basic);
    assert_eq!(pkg.license_class_enum, LicenseClass::PublicOpenData);
    assert_eq!(
        pkg.manifest.proto_message_type,
        "openestate.extension.v1.HazardSummaryProto"
    );
    let sharing = pkg.manifest.sharing.expect("sharing spec");
    assert_eq!(sharing.scope, ShareScope::Geohash5 as i32);
    assert!(sharing.background_refresh);

    let hub = ExtensionHub::new_default();
    assert!(hub.is_enabled(USGS_SEISMIC_EXT_ID));
    let manifest = hub
        .list_manifests()
        .into_iter()
        .find(|m| m.extension_id == USGS_SEISMIC_EXT_ID)
        .expect("usgs_asce7_seismic registered in ExtensionHub");
    assert_eq!(manifest.driver, DriverKind::DriverNativeAdapter as i32);
}

#[test]
fn parse_asce7_design_maps_and_out_of_bounds_detection() {
    let valid = json!({
        "request": {
            "status": "success",
            "parameters": { "siteClass": "D" }
        },
        "response": {
            "data": {
                "pgam": 0.70,
                "ss": 1.98,
                "s1": 0.82,
                "sms": 1.99,
                "sm1": 2.00,
                "sds": 1.33,
                "sd1": 1.33,
                "sdc": "E"
            },
            "metadata": {
                "vs30": 259.0,
                "modelVersion": "v2018"
            }
        }
    });
    assert!(!is_asce7_out_of_bounds_response(&valid));
    let dm = parse_asce7_design_maps(&valid).expect("parsed ASCE 7-22 design maps");
    assert_eq!(dm.standard, "ASCE 7-22");
    assert_eq!(dm.site_class, "D");
    assert_eq!(dm.pga_m, Some(0.70));
    assert_eq!(dm.pga, Some(0.70));
    assert_eq!(dm.ss, Some(1.98));
    assert_eq!(dm.s1, Some(0.82));
    assert_eq!(dm.sdc.as_deref(), Some("E"));
    assert_eq!(dm.vs30, Some(259.0));
    let dm_json = serde_json::to_value(&dm).unwrap();
    assert_eq!(dm_json["pgaM"], json!(0.70));
    assert_eq!(dm_json["siteClass"], json!("D"));

    let oob = json!({
        "request": { "status": "error" },
        "response": "Location [-0.1278, 51.5074] out of bounds"
    });
    assert!(is_asce7_out_of_bounds_response(&oob));
    assert!(parse_asce7_design_maps(&oob).is_none());
}

#[test]
fn recent_earthquakes_parsing_ordering_dedup_and_distance_recompute() {
    let home_lat = 37.2871;
    let home_lon = -121.9500;
    let base_ms: i64 = 1_763_500_000_000;

    // 12 valid events out of order + 1 duplicate ID + 1 malformed feature without magnitude
    let mut feats = Vec::new();
    for idx in [5_i64, 11, 0, 8, 3, 10, 1, 7, 4, 9, 2, 6] {
        feats.push(sample_comcat_feature(
            &format!("nc750000{idx:02}"),
            1.2 + (idx as f64) * 0.25,
            &format!("{} km E of Morgan Hill, CA", 5 + idx),
            base_ms + idx * 3_600_000,
            -121.65 - (idx as f64) * 0.01,
            37.13 + (idx as f64) * 0.01,
            6.5 + (idx as f64) * 0.3,
            if idx == 11 { Some(42) } else { None },
            if idx == 11 { Some(3.4) } else { None },
            if idx == 11 { 1 } else { 0 },
        ));
    }
    // Duplicate of newest event
    feats.push(sample_comcat_feature(
        "nc75000011",
        3.95,
        "Duplicate newest event",
        base_ms + 11 * 3_600_000,
        -121.76,
        37.24,
        9.8,
        Some(42),
        Some(3.4),
        1,
    ));
    // Malformed feature (missing mag)
    feats.push(json!({
        "type": "Feature",
        "id": "malformed",
        "properties": { "place": "No mag", "time": base_ms + 99_000_000 },
        "geometry": { "type": "Point", "coordinates": [-121.9, 37.3, 5.0] }
    }));

    let parsed = parse_recent_earthquakes_geojson(&feats, home_lat, home_lon);
    assert_eq!(parsed.len(), RECENT_EARTHQUAKES_LIMIT);
    assert_eq!(parsed[0].id, "nc75000011");
    assert_eq!(parsed[0].rank, 1);
    assert_eq!(parsed[0].felt, Some(42));
    assert_eq!(parsed[0].mmi, Some(3.4));
    assert_eq!(parsed[0].tsunami, Some(true));
    assert_eq!(parsed[9].rank, 10);

    for w in parsed.windows(2) {
        assert!(
            w[0].time_ms >= w[1].time_ms,
            "events must be sorted newest-first: {} vs {}",
            w[0].time_ms,
            w[1].time_ms
        );
        assert_ne!(w[0].id, w[1].id, "duplicate IDs must be removed");
    }

    // Recomputing distances for another parcel inside same geohash5 updates distances accurately
    let neighbor_lat = 37.3382;
    let neighbor_lon = -121.8863;
    let recomputed = recompute_recent_earthquakes_for_point(&parsed, neighbor_lat, neighbor_lon);
    assert_eq!(recomputed.len(), 10);
    assert_eq!(recomputed[0].id, parsed[0].id);
    assert_ne!(
        recomputed[0].dist_km, parsed[0].dist_km,
        "distance should update for distinct subject coordinate"
    );
    assert!(recomputed[0].direction.is_some());
}

#[test]
fn recent_earthquakes_map_layer_proto_roundtrip_and_aggregation() {
    assert!(build_recent_earthquakes_map_layer(&[], 100).is_none());

    let feats = vec![
        sample_comcat_feature(
            "nc-a",
            4.6,
            "5 km NE of Alum Rock, CA",
            1_763_600_000_000,
            -121.80,
            37.38,
            8.2,
            Some(120),
            Some(4.5),
            0,
        ),
        sample_comcat_feature(
            "nc-b",
            1.8,
            "2 km S of Cupertino, CA",
            1_763_550_000_000,
            -122.03,
            37.30,
            5.1,
            None,
            None,
            0,
        ),
    ];
    let events = parse_recent_earthquakes_geojson(&feats, 37.2871, -121.9500);
    let layer = build_recent_earthquakes_map_layer(&events, 100).expect("map layer");
    assert_eq!(layer["id"], json!(RECENT_EARTHQUAKES_LAYER_ID));
    assert_eq!(layer["kind"], json!("points"));
    assert_eq!(layer["searchRadiusKm"], json!(100));
    let gj_feats = layer["features"].as_array().expect("features array");
    assert_eq!(gj_feats.len(), 2);
    assert_eq!(gj_feats[0]["geometry"]["type"], json!("Point"));
    assert_eq!(
        gj_feats[0]["geometry"]["coordinates"],
        json!([events[0].lon, events[0].lat])
    );
    assert_eq!(gj_feats[0]["properties"]["rank"], json!(1));
    assert_eq!(
        gj_feats[0]["properties"]["color"],
        json!(magnitude_hex_color(4.6))
    );
    assert!(gj_feats[0]["properties"]["popup"]
        .as_str()
        .unwrap()
        .contains("Alum Rock"));

    // Protobuf binary wire + canonical JSON roundtrip
    let hz_proto = HazardSummaryProto {
        seismic_pga_g: Some(0.70),
        seismic_ss_g: Some(1.98),
        seismic_s1_g: Some(0.82),
        seismic_design_category: Some("E".to_string()),
        recent_earthquakes: recent_earthquakes_to_proto(&events),
        recent_earthquakes_radius_km: Some(100.0),
        ..Default::default()
    };
    let wire = encode_proto_bytes(&hz_proto);
    let decoded_wire: HazardSummaryProto = decode_proto_bytes(&wire).expect("wire decode");
    assert_eq!(decoded_wire, hz_proto);
    let json_val = proto_to_canonical_json(&hz_proto).expect("to canonical json");
    let decoded_json: HazardSummaryProto =
        proto_from_canonical_json(&json_val).expect("from canonical json");
    assert_eq!(decoded_json, hz_proto);

    // Aggregator merges recent_earthquakes across envelopes, deduplicating and sorting newest-first
    let env_a = ExtensionEnvelopeProto {
        extension_id: USGS_SEISMIC_EXT_ID.to_string(),
        domain: CapabilityDomain::DomainNaturalHazards as i32,
        priority: 230,
        geo_specificity: 500,
        attribution: Some(SourceAttributionProto {
            extension_id: USGS_SEISMIC_EXT_ID.to_string(),
            source_name: "USGS".to_string(),
            source_url: "https://earthquake.usgs.gov/".to_string(),
            provenance_tier: ProvenanceTier::ProvenanceLiveVerified as i32,
            fetched_at_rfc3339: "2026-11-20T00:00:00Z".to_string(),
            schedule_or_version: None,
            notes: None,
        }),
        payload: Some(Payload::HazardSummary(hz_proto.clone())),
        ..Default::default()
    };
    let extra_eq = RecentEarthquakeProto {
        id: "nc-c".to_string(),
        mag: 2.9,
        place: "3 km W of Gilroy, CA".to_string(),
        time_ms: 1_763_700_000_000,
        time_iso: "2025-11-20T22:26:40Z".to_string(),
        date: "2025-11-20".to_string(),
        lat: 37.01,
        lon: -121.60,
        dist_km: 43.2,
        dist_mi: 26.8,
        ..Default::default()
    };
    let env_b = ExtensionEnvelopeProto {
        extension_id: "secondary_seismic".to_string(),
        domain: CapabilityDomain::DomainNaturalHazards as i32,
        priority: 100,
        geo_specificity: 500,
        attribution: env_a.attribution.clone(),
        payload: Some(Payload::HazardSummary(HazardSummaryProto {
            recent_earthquakes: vec![
                extra_eq,
                hz_proto.recent_earthquakes[0].clone(), // duplicate nc-a
            ],
            ..Default::default()
        })),
        ..Default::default()
    };
    let bundle = aggregate_envelopes(&ExtensionQueryProto::default(), &[env_a, env_b], None);
    let merged = bundle.hazard_summary.expect("merged hazard_summary");
    assert_eq!(merged.recent_earthquakes.len(), 3);
    assert_eq!(merged.recent_earthquakes[0].id, "nc-c");
    assert_eq!(merged.recent_earthquakes[1].id, "nc-a");
    assert_eq!(merged.recent_earthquakes[2].id, "nc-b");
    assert_eq!(merged.recent_earthquakes_radius_km, Some(100.0));
}

#[test]
fn lazy_patch_and_runtime_module_filter_handle_recent_earthquakes() {
    let feats = vec![sample_comcat_feature(
        "nc-patch-1",
        3.1,
        "4 km E of Campbell, CA",
        1_763_650_000_000,
        -121.90,
        37.29,
        7.4,
        Some(15),
        Some(2.8),
        0,
    )];
    let events = parse_recent_earthquakes_geojson(&feats, 37.2871, -121.9500);
    let hz_proto = HazardSummaryProto {
        seismic_pga_g: Some(0.68),
        seismic_ss_g: Some(1.92),
        seismic_s1_g: Some(0.80),
        seismic_design_category: Some("E".to_string()),
        recent_earthquakes: recent_earthquakes_to_proto(&events),
        recent_earthquakes_radius_km: Some(100.0),
        ..Default::default()
    };
    let artifact_payload = json!({
        "reportPatch": {
            "hazardSummary": proto_to_canonical_json(&hz_proto).unwrap()
        }
    });
    let artifact = PropertyLazyArtifactRow {
        id: "art-eq-1".to_string(),
        slug: "test-eq-slug".to_string(),
        extension_id: USGS_SEISMIC_EXT_ID.to_string(),
        section_id: "hazards".to_string(),
        status: "ready".to_string(),
        payload_json: serde_json::to_string(&artifact_payload).unwrap(),
        required_tier: None,
        source_fingerprint: "fp-eq".to_string(),
        fetched_at: "2026-11-20T00:00:00Z".to_string(),
        expires_at: None,
        created_at: "2026-11-20T00:00:00Z".to_string(),
        updated_at: "2026-11-20T00:00:00Z".to_string(),
    };

    let mut report = json!({
        "meta": { "slug": "test-eq-slug" },
        "modules": {
            "hazards": {
                "data": {
                    "earthquake": {
                        "designMaps": { "pgaM": 0.68, "sdc": "E" }
                    },
                    "mapLayers": [
                        { "id": "fema-sfha", "features": [] }
                    ],
                    "layers": {
                        "flood": { "id": "fema-sfha", "features": [] }
                    }
                }
            }
        }
    });
    apply_artifact_payload_to_report(&mut report, &artifact);

    assert_eq!(
        report.pointer("/modules/hazards/data/seismic/sdc"),
        Some(&json!("E"))
    );
    assert_eq!(
        report.pointer("/modules/hazards/data/earthquake/recentLast10/0/id"),
        Some(&json!("nc-patch-1"))
    );
    assert_eq!(
        report.pointer("/modules/hazards/data/earthquake/recentRadiusKm"),
        Some(&json!(100))
    );
    assert_eq!(
        report.pointer("/modules/hazards/data/earthquake/recentMinMag"),
        Some(&json!(RECENT_EARTHQUAKES_MIN_MAG))
    );
    assert_eq!(
        report.pointer("/modules/hazards/data/earthquake/history/recentLast10/0/id"),
        Some(&json!("nc-patch-1"))
    );
    assert_eq!(
        report.pointer("/modules/hazards/data/layers/recentQuakes/id"),
        Some(&json!(RECENT_EARTHQUAKES_LAYER_ID))
    );
    let map_layers = report
        .pointer("/modules/hazards/data/mapLayers")
        .and_then(Value::as_array)
        .expect("mapLayers");
    assert!(map_layers
        .iter()
        .any(|l| l["id"] == json!(RECENT_EARTHQUAKES_LAYER_ID)));

    // Runtime filter keeps data when enabled, strips seismic fields & recent-earthquakes layer when disabled
    let hub = ExtensionHub::new_default();
    let mut enabled_rep = report.clone();
    apply_runtime_module_filter(&mut enabled_rep, &hub.snapshot());
    assert!(enabled_rep
        .pointer("/modules/hazards/data/earthquake/recentLast10")
        .is_some());
    assert!(enabled_rep.get("usgsAsce7SeismicDisabled").is_none());

    hub.enable(USGS_SEISMIC_EXT_ID, false).unwrap();
    let mut disabled_rep = report;
    apply_runtime_module_filter(&mut disabled_rep, &hub.snapshot());
    assert_eq!(
        disabled_rep.get("usgsAsce7SeismicDisabled"),
        Some(&json!(true))
    );
    assert!(disabled_rep
        .pointer("/modules/hazards/data/earthquake/designMaps")
        .is_none());
    assert!(disabled_rep
        .pointer("/modules/hazards/data/earthquake/recentLast10")
        .is_none());
    assert!(disabled_rep
        .pointer("/modules/hazards/data/earthquake/history/recentLast10")
        .is_none());
    assert!(disabled_rep
        .pointer("/modules/hazards/data/layers/recentQuakes")
        .is_none());
    let filtered_layers = disabled_rep
        .pointer("/modules/hazards/data/mapLayers")
        .and_then(Value::as_array)
        .expect("filtered mapLayers");
    assert!(
        !filtered_layers
            .iter()
            .any(|l| l["id"] == json!(RECENT_EARTHQUAKES_LAYER_ID)),
        "recent-earthquakes layer must be stripped when usgs_asce7_seismic is disabled"
    );
    assert!(
        filtered_layers
            .iter()
            .any(|l| l["id"] == json!("fema-sfha")),
        "unrelated hazard layers must remain intact"
    );
}

#[tokio::test]
async fn offline_usgs_seismic_fails_honestly_and_hazards_degrades_gracefully() {
    let hub = ExtensionHub::new_default();
    let offline = HttpClient::offline_loopback_only(None);
    let env = empty_env();

    let q = ExtensionQueryProto {
        lat: Some(37.2871),
        lon: Some(-121.9500),
        state: "CA".to_string(),
        ..Default::default()
    };
    let res = hub
        .test_fetch(USGS_SEISMIC_EXT_ID, &q, &offline, &env)
        .await
        .expect("offline test_fetch call");
    assert!(!res.ok, "offline test_fetch must report ok=false");
    assert_eq!(res.health_status, "error");
    assert_eq!(res.envelope_count, 0);

    let geo = json!({ "state": "CA", "stateFips": "06", "countyFips": "06085" });
    let out = run_hazards(&offline, &env, 37.2871, -121.9500, &geo)
        .await
        .expect("offline run_hazards degrades gracefully");
    assert_eq!(out.data["checks"]["asce"], json!(false));
    assert_eq!(out.data["checks"]["recentQuakes"], json!(false));
    assert_eq!(out.data["earthquake"]["recentChecked"], json!(false));
    assert_eq!(out.data["earthquake"]["recentLast10"], json!([]));
    assert!(out.data["earthquake"]["recentRadiusKm"].is_null());
}

#[tokio::test]
async fn live_usgs_asce7_seismic_and_hazards_expose_last_10_earthquakes() {
    let hub = ExtensionHub::new_default();
    let http = HttpClient::new(None);
    let env = empty_env();

    // 1. Live extension fetch for Campbell / Silicon Valley (high seismicity -> 10 events within 100 km)
    let q = ExtensionQueryProto {
        lat: Some(37.2871),
        lon: Some(-121.9500),
        state: "CA".to_string(),
        ..Default::default()
    };
    let res = hub
        .test_fetch(USGS_SEISMIC_EXT_ID, &q, &http, &env)
        .await
        .expect("live usgs_asce7_seismic test_fetch");
    assert!(res.ok, "live fetch failed: {:?}", res.error);
    assert_eq!(res.health_status, "healthy");
    assert!(res.envelope_count >= 1);

    let env_proto: ExtensionEnvelopeProto =
        decode_proto_bytes(&res.protobuf_wire_bytes).expect("decode first envelope");
    let Some(Payload::HazardSummary(hz)) = env_proto.payload else {
        panic!("first envelope must be HazardSummaryProto");
    };
    assert!(hz.seismic_pga_g.unwrap_or(0.0) > 0.30);
    assert!(matches!(
        hz.seismic_design_category.as_deref(),
        Some("D" | "E" | "F")
    ));
    assert_eq!(
        hz.recent_earthquakes.len(),
        RECENT_EARTHQUAKES_LIMIT,
        "Campbell should return 10 real recent earthquakes from USGS ComCat"
    );
    assert_eq!(hz.recent_earthquakes_radius_km, Some(100.0));
    for w in hz.recent_earthquakes.windows(2) {
        assert!(w[0].time_ms >= w[1].time_ms, "must be newest-first");
    }
    for eq in &hz.recent_earthquakes {
        assert!(!eq.id.is_empty());
        assert!(!eq.place.is_empty());
        assert!(!eq.date.is_empty());
        assert!(!eq.time_iso.is_empty());
        assert!(eq.mag >= RECENT_EARTHQUAKES_MIN_MAG - 1e-6);
        assert!(eq.lat.is_finite() && eq.lon.is_finite());
        assert!(eq.dist_km >= 0.0 && eq.dist_km <= 105.0);
    }

    // 2. Adaptive radius widening in low-seismicity coastal Florida (Miami Beach: 0 within 100 km -> widens to 500 km)
    let miami_recent = fetch_recent_earthquakes(&http, 25.7907, -80.1300, 0)
        .await
        .expect("live Miami ComCat recent earthquakes");
    assert!(
        miami_recent.radius_km >= 250,
        "Miami Beach should widen beyond 100 km, got {} km",
        miami_recent.radius_km
    );
    assert!(
        !miami_recent.events.is_empty(),
        "Miami Beach widened regional query should find real earthquakes"
    );
    assert!(miami_recent.events.len() <= RECENT_EARTHQUAKES_LIMIT);

    // 3. Full `run_hazards` pipeline exposes structured recentLast10 + `recent-earthquakes` GeoJSON layer
    let geo = json!({
        "state": "CA",
        "stateFips": "06",
        "countyFips": "06085",
        "county": "Santa Clara County",
        "city": "Campbell",
        "zip": "95008",
        "country": "US"
    });
    let out = run_hazards(&http, &env, 37.2871, -121.9500, &geo)
        .await
        .expect("live run_hazards");
    let recent_arr = out
        .data
        .pointer("/earthquake/recentLast10")
        .and_then(Value::as_array)
        .expect("earthquake.recentLast10 array");
    assert_eq!(recent_arr.len(), RECENT_EARTHQUAKES_LIMIT);
    assert_eq!(
        out.data
            .pointer("/earthquake/history/recentLast10")
            .and_then(Value::as_array)
            .map(|a| a.len()),
        Some(RECENT_EARTHQUAKES_LIMIT)
    );
    assert_eq!(
        out.data.pointer("/earthquake/recentChecked"),
        Some(&json!(true))
    );
    assert_eq!(out.data.pointer("/checks/recentQuakes"), Some(&json!(true)));
    assert_eq!(
        out.data.pointer("/earthquake/recentRadiusKm"),
        Some(&json!(100))
    );
    assert!(
        out.data
            .pointer("/earthquake/designMaps/pgaM")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            > 0.30
    );

    let map_layers = out
        .data
        .pointer("/mapLayers")
        .and_then(Value::as_array)
        .expect("mapLayers array");
    let recent_layer = map_layers
        .iter()
        .find(|l| l["id"] == json!(RECENT_EARTHQUAKES_LAYER_ID))
        .expect("recent-earthquakes map layer present");
    let layer_feats = recent_layer["features"].as_array().expect("layer features");
    assert_eq!(layer_feats.len(), RECENT_EARTHQUAKES_LIMIT);
    assert_eq!(layer_feats[0]["properties"]["rank"], json!(1));
    assert!(layer_feats[0]["properties"]["popup"].as_str().is_some());
    assert!(out
        .data
        .pointer("/layers/recentQuakes/features")
        .and_then(Value::as_array)
        .map(|a| a.len() == RECENT_EARTHQUAKES_LIMIT)
        .unwrap_or(false));
}

#[tokio::test]
async fn reference_redirect_preserves_deep_usgs_urls_for_usgs_asce7_seismic() {
    let temp_dir = std::env::temp_dir().join(format!("openestate-eq-redir-{}", Uuid::new_v4()));
    let reports_dir = temp_dir.join("reports");
    fs::create_dir_all(&reports_dir).expect("create temp reports dir");
    let db_path = temp_dir.join("eq_redirect.sqlite");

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
    let http = HttpClient::offline_loopback_only(None);
    let db = DbStore::connect(&env).await.expect("connect sqlite");
    db.ensure_schema().await.expect("ensure schema");

    let state = AppState::with_components_and_hub(
        env,
        http,
        db,
        HttpDefenseShield::default(),
        reports_dir,
        None,
        ExtensionHub::new_default(),
    );
    let router = build_router(state);

    let cases = [
        // 1. Deep ASCE 7-22 docs URL preserved
        (
            format!(
                "/redirect?type=extension_reference&data_id=usgs_asce7_seismic&section=hazards&ref={}",
                urlencoding::encode("https://earthquake.usgs.gov/ws/designmaps/asce7-22.html")
            ),
            "https://earthquake.usgs.gov/ws/designmaps/asce7-22.html",
        ),
        // 2. Deep per-earthquake ComCat eventpage URL preserved (both canonical id and alias)
        (
            format!(
                "/redirect?type=extension_reference&data_id=usgs_asce7_seismic&section=hazards&ref={}",
                urlencoding::encode("https://earthquake.usgs.gov/earthquakes/eventpage/nc75468647")
            ),
            "https://earthquake.usgs.gov/earthquakes/eventpage/nc75468647",
        ),
        (
            format!(
                "/redirect?type=extension_reference&data_id=usgs_asce7&section=hazards&ref={}",
                urlencoding::encode("https://earthquake.usgs.gov/earthquakes/eventpage/nc75468647")
            ),
            "https://earthquake.usgs.gov/earthquakes/eventpage/nc75468647",
        ),
        // 3. No &ref= falls back to manifest reference_url_template
        (
            "/redirect?type=extension_reference&data_id=usgs_asce7_seismic&section=hazards".to_string(),
            "https://earthquake.usgs.gov/earthquakes/map/",
        ),
        // 4. Untrusted &ref= domain is ignored and safely falls back to manifest URL
        (
            format!(
                "/redirect?type=extension_reference&data_id=usgs_asce7_seismic&section=hazards&ref={}",
                urlencoding::encode("https://attacker-evil-phish.xyz/earthquakes/eventpage/fake")
            ),
            "https://earthquake.usgs.gov/earthquakes/map/",
        ),
    ];

    for (uri, expected_location) in cases {
        let req = Request::builder()
            .uri(&uri)
            .body(Body::empty())
            .expect("build redirect request");
        let resp = router
            .clone()
            .oneshot(req)
            .await
            .expect("dispatch /redirect");
        assert_eq!(
            resp.status(),
            StatusCode::FOUND,
            "expected 302 for {uri}"
        );
        assert_eq!(
            resp.headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some(expected_location),
            "unexpected Location header for {uri}"
        );
    }

    let _ = fs::remove_dir_all(&temp_dir);
}
