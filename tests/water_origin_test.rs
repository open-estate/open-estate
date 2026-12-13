//! Integration, schema-conformance, widget, and live federal-API tests for the
//! `water_origin` extension (`public/extensions/water_origin/manifest.yaml`,
//! `public/src/modules/water_origin.rs`, `public/assets/water_origin_widget.js`).
//!
//! Zero-mock policy: uses deterministic parser tests, real closed loopback sockets
//! (`ConnectionRefused`), offline guards, and real live EPA SDWIS / CA SWRCB / USGS APIs.

use open_estate::extensions::manifest::{
    parse_and_validate_package_with_origin, ManifestValidationOrigin,
};
use open_estate::extensions::proto::{
    decode_proto_bytes, encode_proto_bytes, proto_from_canonical_json, proto_to_canonical_json,
    CapabilityDomain, DriverKind, ExecutionMode, ExtensionManifestProto, ExtensionQueryProto,
    ExtensionTier, LicenseClass,
};
use open_estate::extensions::{DataExtensionAdapter, ExtensionHub};
use open_estate::modules::water_origin::{
    echo_sdwis_url, epa_how_is_my_waterway_url, fetch_water_origin,
    fetch_water_origin_with_endpoints, map_availability_code, map_facility_type_code,
    map_owner_type_code, map_primary_source_code, parse_usgs_aquifer, parse_usgs_watershed,
    resolve_boundary_systems, summarize_source_facilities, WaterOriginAdapter,
    WaterOriginEndpoints, WATER_ORIGIN_EXT_ID,
};
use open_estate::shared::{EnvConfig, HttpClient};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

fn closed_loopback_base() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);
    format!("http://{addr}")
}

#[test]
fn water_origin_manifest_conforms_to_oss_schema_and_matches_native_adapter() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest_path = root.join("extensions/water_origin/manifest.yaml");
    let yaml = fs::read_to_string(&manifest_path).expect("read water_origin manifest.yaml");

    let pkg = parse_and_validate_package_with_origin(
        &yaml,
        None,
        Some(true),
        ManifestValidationOrigin::PublicOss,
    )
    .expect("water_origin manifest must pass strict PublicOss validation");

    assert_eq!(pkg.extension_id, WATER_ORIGIN_EXT_ID);
    assert_eq!(pkg.tier_enum, ExtensionTier::Basic);
    assert_eq!(pkg.license_class_enum, LicenseClass::PublicOpenData);
    assert!(!pkg.requires_manual_approval);
    assert_eq!(pkg.manifest.execution_mode, ExecutionMode::Eager as i32);
    assert_eq!(pkg.manifest.domain, CapabilityDomain::DomainNaturalHazards as i32);
    assert_eq!(pkg.manifest.driver, DriverKind::DriverNativeAdapter as i32);

    // Proto binary wire + canonical JSON roundtrip
    let wire = encode_proto_bytes(&pkg.manifest);
    let decoded_wire: ExtensionManifestProto =
        decode_proto_bytes(&wire).expect("proto wire decode");
    assert_eq!(decoded_wire, pkg.manifest);
    let json_val = proto_to_canonical_json(&pkg.manifest).expect("to canonical json");
    let decoded_json: ExtensionManifestProto =
        proto_from_canonical_json(&json_val).expect("from canonical json");
    assert_eq!(decoded_json, pkg.manifest);

    // Native adapter manifest must stay in sync with manifest.yaml
    let adapter = WaterOriginAdapter;
    let native_m = adapter.manifest();
    assert_eq!(native_m.extension_id, pkg.manifest.extension_id);
    assert_eq!(native_m.domain, pkg.manifest.domain);
    assert_eq!(native_m.driver, pkg.manifest.driver);
    assert_eq!(native_m.priority, pkg.manifest.priority);
    assert_eq!(native_m.tier, pkg.manifest.tier);
    assert_eq!(native_m.license_class, pkg.manifest.license_class);
    assert_eq!(native_m.execution_mode, pkg.manifest.execution_mode);
    assert_eq!(native_m.proto_message_type, pkg.manifest.proto_message_type);
}

#[tokio::test]
async fn water_origin_adapter_registers_in_hub_and_enforces_offline_and_geo_guards() {
    let hub = ExtensionHub::new_default();
    hub.register_native_adapter(Arc::new(WaterOriginAdapter));
    assert!(hub.is_enabled(WATER_ORIGIN_EXT_ID));

    let http = HttpClient::offline_loopback_only(None);
    let env = EnvConfig::from_map(HashMap::new());

    let us_query = ExtensionQueryProto {
        city: "San Jose".to_string(),
        state: "CA".to_string(),
        zip: "95125".to_string(),
        lat: Some(37.2912),
        lon: Some(-121.8942),
        ..Default::default()
    };
    let offline_envs = hub
        .execute_enabled_extension(WATER_ORIGIN_EXT_ID, &us_query, &http, &env)
        .await
        .expect("offline execution succeeds cleanly");
    assert!(
        offline_envs.is_empty(),
        "offline mode must return empty envelopes and never fabricate water origin"
    );

    let mut non_us_query = us_query.clone();
    non_us_query
        .extra_params
        .insert("country".to_string(), "CA".to_string());
    let non_us_envs = hub
        .execute_enabled_extension(WATER_ORIGIN_EXT_ID, &non_us_query, &http, &env)
        .await
        .expect("non-US query succeeds cleanly");
    assert!(non_us_envs.is_empty());

    // Admin runtime toggle disables extension cleanly
    hub.enable(WATER_ORIGIN_EXT_ID, false)
        .expect("disable water_origin");
    assert!(!hub.is_enabled(WATER_ORIGIN_EXT_ID));
    let disabled_envs = hub
        .execute_enabled_extension(WATER_ORIGIN_EXT_ID, &us_query, &http, &env)
        .await
        .expect("disabled extension returns empty");
    assert!(disabled_envs.is_empty());
}

#[tokio::test]
async fn water_origin_unreachable_endpoints_return_none_without_fabricating() {
    let base = closed_loopback_base();
    let eps = WaterOriginEndpoints {
        epa_sab_url: format!("{base}/epa_sab"),
        ca_sabl_url: format!("{base}/ca_sabl"),
        envirofacts_base_url: format!("{base}/efservice"),
        usgs_wbd_huc12_url: format!("{base}/wbd/6"),
        usgs_wbd_huc8_url: format!("{base}/wbd/4"),
        usgs_wbd_huc6_url: format!("{base}/wbd/3"),
        usgs_aquifers_url: format!("{base}/aquifers/10"),
    };
    let http = HttpClient::new(None);
    let out = fetch_water_origin_with_endpoints(&http, &eps, 37.2912, -121.8942, "CA")
        .await
        .expect("unreachable endpoints should not panic or fabricate");
    assert!(
        out.is_none(),
        "when all upstream services are unreachable, fetch_water_origin must return None"
    );
}

#[test]
fn water_origin_boundary_facility_watershed_and_aquifer_parsers_enforce_strict_provenance() {
    // 1. Code maps
    assert_eq!(
        map_primary_source_code(Some("SWP")),
        Some("Purchased Surface Water")
    );
    assert_eq!(map_primary_source_code(Some("GW")), Some("Groundwater"));
    assert_eq!(map_primary_source_code(None), None);
    assert_eq!(
        map_owner_type_code(Some("L ")),
        Some("Local Government / Municipal")
    );
    assert_eq!(map_facility_type_code(Some("RS")), Some("Reservoir"));
    assert_eq!(map_availability_code(Some("S")), Some("Seasonal"));
    assert_eq!(
        echo_sdwis_url("CA4310009"),
        "https://echo.epa.gov/detailed-facility-report?fid=CA4310009&sys=SDWIS"
    );
    assert_eq!(
        epa_how_is_my_waterway_url("180500030401").as_deref(),
        Some("https://mywaterway.epa.gov/community/180500030401/overview")
    );
    assert_eq!(epa_how_is_my_waterway_url("not-a-huc"), None);

    // 2. Palo Alto boundary + SFPUC consecutive connections + standby wells
    let epa_pa = vec![
        json!({
            "PWSID": "CA4310027",
            "PWS_Name": "SANTA CLARA VALLEY WATER DISTRICT",
            "Population_Served_Count": 0,
            "Service_Connections_Count": 25,
            "Service_Area_Type": "Wholesaler of Water"
        }),
        json!({
            "PWSID": "CA4310009",
            "PWS_Name": "CITY OF PALO ALTO",
            "Population_Served_Count": 67231,
            "Service_Connections_Count": 19949,
            "Service_Area_Type": "Residential Area"
        }),
    ];
    let resolved = resolve_boundary_systems(None, Some(&epa_pa));
    assert_eq!(
        resolved.primary_retail.as_ref().map(|r| r.pwsid.as_str()),
        Some("CA4310009")
    );
    assert_eq!(resolved.overlapping_wholesalers.len(), 1);
    assert_eq!(resolved.overlapping_wholesalers[0].pwsid, "CA4310027");

    let pa_facs = vec![
        json!({
            "facility_name": "SFPUC - SAND HILL",
            "facility_type_code": "CC",
            "water_type_code": "SW",
            "availability_code": "P",
            "facility_activity_code": "A",
            "is_source_ind": "Y",
            "seller_pwsid": "CA3810001",
            "seller_pws_name": "SAN FRANCISCO REGIONAL WATER SYSTEM",
            "seller_treatment_code": "T",
            "filtration_status_code": "SAF"
        }),
        json!({
            "facility_name": "MATADERO - STANDBY",
            "facility_type_code": "WL",
            "water_type_code": "GW",
            "availability_code": "E",
            "facility_activity_code": "A",
            "is_source_ind": "Y"
        }),
    ];
    let fac_sum = summarize_source_facilities(&pa_facs, "CA4310009");
    assert_eq!(fac_sum.permanent_wholesale_connections_count, 1);
    assert_eq!(fac_sum.standby_wells_count, 1);
    assert_eq!(fac_sum.wholesale_connections[0].seller_pwsid, "CA3810001");
    assert_eq!(
        fac_sum.wholesale_connections[0].seller_name,
        "SAN FRANCISCO REGIONAL WATER SYSTEM"
    );

    // 3. Empty boundary must never fabricate a retail supplier
    let empty_res = resolve_boundary_systems(None, Some(&[]));
    assert!(empty_res.primary_retail.is_none());
    assert!(empty_res.overlapping_wholesalers.is_empty());

    // 4. USGS Principal Aquifers: real aquifer vs "Other rocks" (AQ_CODE 999)
    let biscayne = parse_usgs_aquifer(&[json!({
        "AQ_NAME": "Biscayne aquifer",
        "AQ_CODE": 414,
        "ROCK_NAME": "Carbonate-rock aquifers"
    })]);
    assert_eq!(biscayne.get("mapped").and_then(Value::as_bool), Some(true));
    assert_eq!(
        biscayne.get("name").and_then(Value::as_str),
        Some("Biscayne aquifer")
    );

    let unmapped = parse_usgs_aquifer(&[json!({
        "AQ_NAME": "Other rocks",
        "AQ_CODE": 999,
        "ROCK_NAME": " "
    })]);
    assert_eq!(unmapped.get("mapped").and_then(Value::as_bool), Some(false));
    assert!(unmapped.get("name").unwrap().is_null());

    // 5. Watershed empty rows returns None
    assert!(parse_usgs_watershed(Some(&[]), Some(&[]), Some(&[])).is_none());
}

#[test]
fn water_origin_widget_js_syntax_and_strict_unknown_rendering_contract() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let widget_path = root.join("assets/water_origin_widget.js");
    let src = fs::read_to_string(&widget_path).expect("read assets/water_origin_widget.js");

    assert!(src.contains("window.OpenEstateWaterOrigin"));
    assert!(src.contains("oeWaterOriginPanel"));
    assert!(src.contains("waterOriginDisabled"));
    assert!(src.contains("Unknown"));
    assert!(src.contains("escH"));
    assert!(src.contains("areRefLinksVisible"));

    // If `node` is installed in the environment, run a full syntax & renderHtml behavioral check.
    if let Ok(ver) = Command::new("node").arg("--version").output() {
        if ver.status.success() {
            let syntax = Command::new("node")
                .arg("--check")
                .arg(&widget_path)
                .output()
                .expect("run node --check");
            assert!(
                syntax.status.success(),
                "water_origin_widget.js syntax error: {}",
                String::from_utf8_lossy(&syntax.stderr)
            );

            let harness = r#"
const fs = require('fs');
const vm = require('vm');
const code = fs.readFileSync(process.argv[1], 'utf8');
const docEl = { lang: 'en', dataset: { displayLinks: '0' } };
const ctx = {
  window: {},
  document: {
    readyState: 'complete',
    documentElement: docEl,
    head: { appendChild() {} },
    getElementById() { return null; },
    createElement() { return { style: {}, setAttribute() {}, addEventListener() {} }; }
  },
  console
};
ctx.window = ctx;
vm.runInNewContext(code, ctx);
const api = ctx.window.OpenEstateWaterOrigin;
if (!api || typeof api.renderHtml !== 'function' || typeof api.mount !== 'function') {
  throw new Error('Missing OpenEstateWaterOrigin API');
}

// 1. Null payload must honestly render Unknown (zero fabrication)
const nullHtml = api.renderHtml(null);
if (!nullHtml.includes('Unknown') || !nullHtml.includes('Origin Unknown')) {
  throw new Error('Null payload must render Unknown clearly: ' + nullHtml);
}

// 2. Concrete verified payload with XSS attempt in supplier name must escape HTML & hide links when displayLinks=0
const verifiedHtml = api.renderHtml({
  originStatus: 'verified',
  supplierStatus: 'matched',
  primarySourceCode: 'SWP',
  primarySourceLabel: 'Purchased Surface Water',
  sourceMixSummary: 'Purchased wholesale water',
  supplier: {
    pwsid: 'CA4310009',
    name: 'CITY OF PALO ALTO <img src=x onerror=alert(1)>',
    ownerType: 'Local Government / Municipal',
    populationServed: 67658,
    echoUrl: 'https://echo.epa.gov/detailed-facility-report?fid=CA4310009&sys=SDWIS'
  },
  directSources: {
    totalActiveSources: 20,
    wellsCount: 8,
    permanentWellsCount: 1,
    standbyWellsCount: 7,
    wholesaleConnectionsCount: 12,
    permanentWholesaleConnectionsCount: 5,
    namedSurfaceSources: [],
    sampleWellNames: ['MATADERO - STANDBY'],
    wholesaleConnections: [{ sellerPwsid: 'CA3810001', sellerName: 'SAN FRANCISCO REGIONAL WATER SYSTEM', availabilityCode: 'P' }]
  },
  upstreamWholesalers: [{
    pwsid: 'CA3810001',
    name: 'SAN FRANCISCO REGIONAL WATER SYSTEM',
    primarySourceLabel: 'Surface Water',
    relationship: 'Permanent Wholesale Supplier',
    echoUrl: 'https://echo.epa.gov/detailed-facility-report?fid=CA3810001&sys=SDWIS',
    namedSources: [{ name: 'HETCH HETCHY RESERVOIR', facilityType: 'Surface Water Intake', availability: 'Permanent' }],
    secondaryWholesalers: []
  }],
  watershed: {
    huc12: '180500030301',
    subwatershedName: 'San Francisquito Creek',
    subbasinName: 'Coyote',
    basinName: 'San Francisco Bay',
    howIsMyWaterwayUrl: 'https://mywaterway.epa.gov/community/180500030301/overview'
  },
  aquifer: {
    checked: true,
    mapped: true,
    name: 'California Coastal Basin aquifers',
    rockType: 'Unconsolidated sand and gravel aquifers'
  },
  provenanceNotes: ['Sourced from US EPA SDWIS and USGS WBD.']
});
if (verifiedHtml.includes('<img src=x')) throw new Error('XSS not escaped!');
if (!verifiedHtml.includes('HETCH HETCHY RESERVOIR')) throw new Error('Missing upstream reservoir!');
if (!verifiedHtml.includes('Purchased Surface Water (SWP)')) throw new Error('Missing SWP label!');
if (!verifiedHtml.includes('San Francisquito Creek')) throw new Error('Missing watershed!');
if (!verifiedHtml.includes('California Coastal Basin aquifers')) throw new Error('Missing aquifer!');
if (verifiedHtml.includes('SDWIS ↗')) throw new Error('Ref links must stay hidden when displayLinks=0!');

// 3. Unmapped aquifer + no public boundary must show Unknown for supplier, source, and aquifer
const ruralHtml = api.renderHtml({
  originStatus: 'partial',
  supplierStatus: 'no_public_boundary',
  primarySourceCode: null,
  primarySourceLabel: 'Unknown',
  supplier: null,
  directSources: null,
  upstreamWholesalers: [],
  watershed: { huc12: '100301020504', subwatershedName: 'Belt Creek' },
  aquifer: { checked: true, mapped: false, name: null, aqCode: 999 },
  provenanceNotes: ['No mapped public water system boundary covers this parcel.']
});
if (!ruralHtml.includes('Belt Creek')) throw new Error('Rural watershed missing');
if ((ruralHtml.match(/is-unk/g) || []).length < 3) throw new Error('Expected Unknown styling on source, supplier, and aquifer');
console.log('WIDGET_CONTRACT_OK');
"#;

            let run = Command::new("node")
                .arg("-e")
                .arg(harness)
                .arg(&widget_path)
                .output()
                .expect("run node widget harness");
            assert!(
                run.status.success(),
                "widget harness failed: stdout={} stderr={}",
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr)
            );
            assert!(String::from_utf8_lossy(&run.stdout).contains("WIDGET_CONTRACT_OK"));
        }
    }
}

#[tokio::test]
#[ignore = "live federal EPA SDWIS / CA SWRCB / USGS WBD & Principal Aquifers network test"]
async fn live_water_origin_resolves_san_jose_palo_alto_seattle_and_unknown_rural_mt() {
    let http = HttpClient::new(None);

    // 1. Synthetic Santa Clara Valley coordinate in San Jose, CA 95125 (San Jose Water + Valley Water reservoirs + Coastal Basin aquifer)
    let sj = fetch_water_origin(&http, 37.2912, -121.8942, "CA")
        .await
        .expect("San Jose live fetch")
        .expect("San Jose water origin present");
    assert_eq!(sj.get("originStatus").and_then(Value::as_str), Some("verified"));
    assert_eq!(
        sj.pointer("/supplier/pwsid").and_then(Value::as_str),
        Some("CA4310011")
    );
    assert_eq!(
        sj.get("primarySourceCode").and_then(Value::as_str),
        Some("SW")
    );
    assert!(
        sj.pointer("/watershed/huc12")
            .and_then(Value::as_str)
            .map(|h| h.len() == 12)
            .unwrap_or(false),
        "San Jose should resolve USGS HUC-12 watershed: {sj}"
    );
    assert_eq!(
        sj.pointer("/aquifer/mapped").and_then(Value::as_bool),
        Some(true)
    );
    let sj_ups = sj
        .get("upstreamWholesalers")
        .and_then(Value::as_array)
        .expect("San Jose upstream wholesalers");
    assert!(
        sj_ups
            .iter()
            .any(|u| u.get("pwsid").and_then(Value::as_str) == Some("CA4310027")),
        "San Jose Water should trace upstream to Santa Clara Valley Water District (CA4310027): {sj}"
    );

    // 2. Palo Alto, CA (Purchased Surface Water -> SFPUC Hetch Hetchy Reservoir)
    let pa = fetch_water_origin(&http, 37.4419, -122.1430, "CA")
        .await
        .expect("Palo Alto live fetch")
        .expect("Palo Alto water origin present");
    assert_eq!(
        pa.pointer("/supplier/pwsid").and_then(Value::as_str),
        Some("CA4310009")
    );
    assert_eq!(
        pa.get("primarySourceCode").and_then(Value::as_str),
        Some("SWP")
    );
    assert_eq!(
        pa.get("primarySourceLabel").and_then(Value::as_str),
        Some("Purchased Surface Water")
    );
    let pa_str = pa.to_string().to_ascii_uppercase();
    assert!(
        pa_str.contains("HETCH HETCHY"),
        "Palo Alto upstream wholesale trace should surface Hetch Hetchy Reservoir: {pa}"
    );

    // 3. Seattle, WA (Cedar River & Tolt River + Puget Sound aquifer system)
    let sea = fetch_water_origin(&http, 47.6062, -122.3321, "WA")
        .await
        .expect("Seattle live fetch")
        .expect("Seattle water origin present");
    assert_eq!(
        sea.pointer("/supplier/pwsid").and_then(Value::as_str),
        Some("WA5377050")
    );
    let sea_str = sea.to_string().to_ascii_uppercase();
    assert!(
        sea_str.contains("CEDAR RIVER") && sea_str.contains("TOLT RIVER"),
        "Seattle should resolve Cedar River and Tolt River intakes: {sea}"
    );

    // 4. Rural Montana (no mapped public water boundary -> Unknown supplier & source, real watershed)
    let mt = fetch_water_origin(&http, 47.5000, -110.5000, "MT")
        .await
        .expect("Rural MT live fetch")
        .expect("Rural MT partial watershed payload");
    assert_eq!(
        mt.get("supplierStatus").and_then(Value::as_str),
        Some("no_public_boundary")
    );
    assert!(mt.get("supplier").unwrap().is_null());
    assert_eq!(
        mt.get("primarySourceLabel").and_then(Value::as_str),
        Some("Unknown")
    );
    assert!(
        mt.pointer("/watershed/huc12").and_then(Value::as_str).is_some(),
        "Rural MT should still resolve real USGS HUC-12 watershed"
    );
    assert_eq!(
        mt.pointer("/aquifer/mapped").and_then(Value::as_bool),
        Some(false)
    );
}
