//! USGS Seismic Design Shaking (ASCE 7-22) & ANSS ComCat Recent Earthquakes (`usgs_asce7_seismic`).
//!
//! Shared native extension adapter and helper pipeline used by both `ExtensionHub` (`usgs_asce7_seismic`)
//! and `modules::hazards` so both paths share one deduplicated implementation, geohash5 caching,
//! metering, and strict zero-fabrication error semantics.

use crate::extensions::adapter::{BoxFuture, DataExtensionAdapter};
use crate::extensions::proto::{
    extension_envelope_proto::Payload, AuthSpecProto, CapabilityDomain, DriverKind,
    ExecutionMode, ExtensionEnvelopeProto, ExtensionManifestProto, ExtensionQueryProto,
    ExtensionTier, GeoScopeProto, HazardSummaryProto, LicenseClass, ManifestSourceAttributionProto,
    MeteringSpecProto, ProvenanceTier, RateLimitSpecProto, RecentEarthquakeProto, ShareScope,
    SharingSpecProto, SourceAttributionProto,
};
use crate::extensions::shared_cache::FORCE_REFRESH_PARAM;
use crate::shared::{
    bearing_deg, compass8, haversine_m, haversine_mi, now_iso, round_n, EnvConfig, HttpClient,
};
use anyhow::{anyhow, Result};
use chrono::{SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Instant;
use url::Url;

pub const USGS_SEISMIC_EXT_ID: &str = "usgs_asce7_seismic";
pub const URL_ASCE722: &str = "https://earthquake.usgs.gov/ws/designmaps/asce7-22.json";
pub const URL_COMCAT_QUERY: &str = "https://earthquake.usgs.gov/fdsnws/event/1/query";

pub const USGS_ASCE_SOURCE_NAME: &str = "USGS Seismic Design Web Services (ASCE 7-22)";
pub const USGS_ASCE_DOCS_URL: &str = "https://earthquake.usgs.gov/ws/designmaps/asce7-22.html";
pub const USGS_COMCAT_SOURCE_NAME: &str = "USGS ANSS Comprehensive Earthquake Catalog (ComCat)";
pub const USGS_COMBINED_SOURCE_NAME: &str =
    "USGS Earthquake Hazards Program (ASCE 7-22 & ANSS ComCat)";
pub const USGS_HOMEPAGE_URL: &str = "https://earthquake.usgs.gov/";
pub const USGS_EARTHQUAKES_MAP_URL: &str = "https://earthquake.usgs.gov/earthquakes/map/";

pub const USGS_REQ_TIMEOUT_MS: u64 = 9_500;
pub const ASCE_HTTP_TTL_SECS: i64 = 86_400 * 7;
pub const RECENT_HTTP_TTL_SECS: i64 = 1_800;
pub const EXT_CACHE_TTL_SECS: u64 = 21_600;
pub const EXT_SWR_TTL_SECS: u64 = 86_400;

pub const RECENT_EARTHQUAKES_LIMIT: usize = 10;
pub const RECENT_EARTHQUAKES_MIN_MAG: f64 = 1.0;
pub const RECENT_EARTHQUAKES_MIN_MAG_STR: &str = "1.0";
pub const RECENT_EARTHQUAKES_STARTTIME: &str = "1900-01-01";
pub const RECENT_SEARCH_RADII_KM: &[u32] = &[100, 250, 500];
pub const RECENT_EARTHQUAKES_LAYER_ID: &str = "recent-earthquakes";

/// Parsed USGS ASCE 7-22 probabilistic seismic design shaking parameters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Asce7DesignMaps {
    pub standard: String,
    pub risk_category: String,
    pub site_class: String,
    pub pga: Option<f64>,
    #[serde(rename = "pgaM")]
    pub pga_m: Option<f64>,
    pub ss: Option<f64>,
    pub s1: Option<f64>,
    pub sms: Option<f64>,
    pub sm1: Option<f64>,
    pub sds: Option<f64>,
    pub sd1: Option<f64>,
    pub sdc: Option<String>,
    pub vs30: Option<f64>,
    pub model_version: Option<String>,
}

/// Canonical single earthquake event for the "Last 10 Earthquakes" map & table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecentEarthquake {
    pub rank: u32,
    pub id: String,
    pub mag: f64,
    pub mag_type: Option<String>,
    pub place: String,
    pub time_ms: i64,
    pub time_iso: String,
    pub date: String,
    pub lat: f64,
    pub lon: f64,
    pub depth_km: Option<f64>,
    pub dist_km: f64,
    pub dist_mi: f64,
    pub direction: Option<String>,
    pub url: Option<String>,
    pub felt: Option<i32>,
    pub mmi: Option<f64>,
    pub tsunami: Option<bool>,
}

/// Result of querying USGS ComCat for the last 10 recent earthquakes around `(lat, lon)`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecentEarthquakesResult {
    pub events: Vec<RecentEarthquake>,
    pub radius_km: u32,
    pub min_mag: f64,
}

/// Combined seismic payload emitted as JSON envelope alongside `HazardSummaryProto`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsgsSeismicBundle {
    pub design_maps: Asce7DesignMaps,
    #[serde(rename = "recentLast10")]
    pub recent_last_10: Vec<RecentEarthquake>,
    pub recent_radius_km: Option<u32>,
    pub recent_min_mag: f64,
    pub recent_checked: bool,
    pub fetched_at: String,
}

fn val_num(v: Option<&Value>) -> Option<f64> {
    let x = v?;
    let n = x
        .as_f64()
        .or_else(|| x.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    if !n.is_finite() || n <= -9999.0 {
        None
    } else {
        Some(n)
    }
}

fn val_i64(v: Option<&Value>) -> Option<i64> {
    let x = v?;
    x.as_i64()
        .or_else(|| x.as_f64().filter(|f| f.is_finite()).map(|f| f.round() as i64))
        .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn val_str<'a>(v: Option<&'a Value>) -> Option<&'a str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_us_country_opt(country: &str) -> bool {
    let c = country.trim();
    c.is_empty()
        || c.eq_ignore_ascii_case("US")
        || c.eq_ignore_ascii_case("USA")
        || c.eq_ignore_ascii_case("UNITED STATES")
        || c.eq_ignore_ascii_case("UNITED STATES OF AMERICA")
}

fn is_force_refresh(query: &ExtensionQueryProto) -> bool {
    query
        .extra_params
        .get(FORCE_REFRESH_PARAM)
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

/// Returns true when a USGS ASCE 7-22 JSON payload indicates the location is outside US coverage.
pub fn is_asce7_out_of_bounds_response(raw: &Value) -> bool {
    if raw.pointer("/response/data").and_then(Value::as_object).is_some() {
        return false;
    }
    let resp_txt = raw
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let req_status = raw
        .pointer("/request/status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    resp_txt.contains("out of bounds")
        || resp_txt.contains("outside")
        || req_status == "error"
}

/// Parses an ASCE 7-22 JSON response into `Asce7DesignMaps` when `response.data` is present.
pub fn parse_asce7_design_maps(raw: &Value) -> Option<Asce7DesignMaps> {
    let d = raw.pointer("/response/data").and_then(Value::as_object)?;
    let d_val = Value::Object(d.clone());
    let m = raw.pointer("/response/metadata").unwrap_or(&Value::Null);
    let sc = raw
        .pointer("/request/parameters/siteClass")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("D")
        .to_string();
    let pgam = val_num(d_val.get("pgam")).or_else(|| val_num(d_val.get("pga")));
    let pga = val_num(d_val.get("pga")).or(pgam);
    let ss = val_num(d_val.get("ss"));
    let s1 = val_num(d_val.get("s1"));
    let sdc = val_str(d_val.get("sdc")).map(String::from);
    if pgam.is_none() && pga.is_none() && ss.is_none() && s1.is_none() && sdc.is_none() {
        return None;
    }
    Some(Asce7DesignMaps {
        standard: "ASCE 7-22".to_string(),
        risk_category: "II".to_string(),
        site_class: sc,
        pga,
        pga_m: pgam,
        ss,
        s1,
        sms: val_num(d_val.get("sms")),
        sm1: val_num(d_val.get("sm1")),
        sds: val_num(d_val.get("sds")),
        sd1: val_num(d_val.get("sd1")),
        sdc,
        vs30: val_num(m.get("vs30")),
        model_version: val_str(m.get("modelVersion")).map(String::from),
    })
}

/// Fetches live USGS ASCE 7-22 design shaking for `(lat, lon)`.
///
/// - Returns `Ok(Some(dm))` when USGS returns valid `response.data`.
/// - Returns `Ok(None)` when USGS is reachable and reports the coordinate out of US bounds / no data.
/// - Returns `Err(e)` when the upstream endpoint is unreachable, offline-blocked, or returns HTTP/transport errors.
pub async fn fetch_asce7_design_maps(
    http: &HttpClient,
    lat: f64,
    lon: f64,
    ttl_secs: i64,
) -> Result<Option<Asce7DesignMaps>> {
    let mut last_err: Option<anyhow::Error> = None;
    let mut saw_reachable_empty = false;

    for sc in ["D", "Default"] {
        let u = Url::parse_with_params(
            URL_ASCE722,
            &[
                ("latitude", format!("{lat:.5}")),
                ("longitude", format!("{lon:.5}")),
                ("riskCategory", "II".to_string()),
                ("siteClass", sc.to_string()),
                ("title", "Open Estate".to_string()),
            ],
        )?;
        match Box::pin(http.get_json_opts(u.as_str(), USGS_REQ_TIMEOUT_MS, 1, ttl_secs, None)).await
        {
            Ok(j) => {
                if let Some(dm) = parse_asce7_design_maps(&j) {
                    return Ok(Some(dm));
                }
                saw_reachable_empty = true;
                if is_asce7_out_of_bounds_response(&j) {
                    return Ok(None);
                }
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    if saw_reachable_empty {
        return Ok(None);
    }
    Err(last_err.unwrap_or_else(|| anyhow!("USGS ASCE 7-22 returned no design data")))
}

/// Magnitude-scaled hex color used for map markers and legend consistency.
pub fn magnitude_hex_color(mag: f64) -> &'static str {
    if mag >= 5.0 {
        "#991b1b"
    } else if mag >= 4.0 {
        "#dc2626"
    } else if mag >= 3.0 {
        "#ea580c"
    } else if mag >= 2.0 {
        "#d97706"
    } else {
        "#ca8a04"
    }
}

fn format_utc_timestamps(time_ms: i64) -> Option<(String, String)> {
    let dt = Utc.timestamp_millis_opt(time_ms).single()?;
    let time_iso = dt.to_rfc3339_opts(SecondsFormat::Secs, true);
    let date = dt.format("%Y-%m-%d").to_string();
    Some((time_iso, date))
}

fn format_popup(ev: &RecentEarthquake) -> String {
    let dir_part = ev
        .direction
        .as_deref()
        .map(|d| format!(" {d}"))
        .unwrap_or_default();
    let depth_part = ev
        .depth_km
        .map(|d| format!(" · Depth {d:.1} km"))
        .unwrap_or_default();
    let felt_part = ev
        .felt
        .filter(|&f| f > 0)
        .map(|f| format!(" · {f} felt"))
        .unwrap_or_default();
    format!(
        "{} · {:.1} mi ({:.1} km){} {}{} · {}",
        ev.place,
        ev.dist_mi,
        ev.dist_km,
        dir_part,
        depth_part.trim_start(),
        felt_part,
        ev.time_iso
    )
    .replace("  ·", " ·")
    .replace(" · ·", " ·")
}

/// Deterministically parses USGS ComCat GeoJSON `features` into up to 10 `RecentEarthquake`
/// records ordered newest-first (`time_ms` descending), deduplicated by event `id`.
pub fn parse_recent_earthquakes_geojson(
    features: &[Value],
    lat: f64,
    lon: f64,
) -> Vec<RecentEarthquake> {
    let mut parsed: Vec<RecentEarthquake> = Vec::with_capacity(features.len());
    let mut seen_ids: HashSet<String> = HashSet::new();

    for feat in features {
        let Some(coords) = feat.pointer("/geometry/coordinates").and_then(Value::as_array) else {
            continue;
        };
        let (Some(qlon), Some(qlat)) = (
            coords.first().and_then(Value::as_f64),
            coords.get(1).and_then(Value::as_f64),
        ) else {
            continue;
        };
        if !qlat.is_finite() || !qlon.is_finite() || qlat.abs() > 90.0 || qlon.abs() > 180.0 {
            continue;
        }
        let Some(props) = feat.get("properties") else {
            continue;
        };
        let Some(mag_raw) = val_num(props.get("mag")) else {
            continue;
        };
        let Some(time_ms) = val_i64(props.get("time")) else {
            continue;
        };
        let Some((time_iso, date)) = format_utc_timestamps(time_ms) else {
            continue;
        };

        let id = val_str(feat.get("id"))
            .or_else(|| val_str(props.get("code")))
            .map(String::from)
            .unwrap_or_else(|| format!("eq-{time_ms}-{qlat:.4}-{qlon:.4}"));
        if !seen_ids.insert(id.clone()) {
            continue;
        }

        let depth_km = coords
            .get(2)
            .and_then(Value::as_f64)
            .filter(|d| d.is_finite() && *d >= -10.0 && *d <= 1_000.0)
            .map(|d| round_n(d, 1));
        let dist_m = haversine_m(lat, lon, qlat, qlon);
        let dist_km = round_n(dist_m / 1000.0, 1);
        let dist_mi = round_n(haversine_mi(lat, lon, qlat, qlon), 1);
        let direction = if dist_m > 50.0 {
            Some(compass8(bearing_deg(lat, lon, qlat, qlon)).to_string())
        } else {
            None
        };
        let place = val_str(props.get("place"))
            .or_else(|| val_str(props.get("title")))
            .unwrap_or("Unknown location")
            .to_string();
        let mag_type = val_str(props.get("magType")).map(String::from);
        let url = val_str(props.get("url"))
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
            .map(String::from);
        let felt = val_i64(props.get("felt"))
            .filter(|&v| v >= 0 && v <= i32::MAX as i64)
            .map(|v| v as i32);
        let mmi = val_num(props.get("mmi"))
            .filter(|&v| (0.0..=12.0).contains(&v))
            .map(|v| round_n(v, 1));
        let tsunami = props.get("tsunami").and_then(|v| match v {
            Value::Bool(b) => Some(*b),
            Value::Number(n) => n.as_i64().map(|i| i != 0),
            _ => None,
        });

        parsed.push(RecentEarthquake {
            rank: 0,
            id,
            mag: round_n(mag_raw, 2),
            mag_type,
            place,
            time_ms,
            time_iso,
            date,
            lat: round_n(qlat, 5),
            lon: round_n(qlon, 5),
            depth_km,
            dist_km,
            dist_mi,
            direction,
            url,
            felt,
            mmi,
            tsunami,
        });
    }

    parsed.sort_by(|a, b| {
        b.time_ms
            .cmp(&a.time_ms)
            .then_with(|| b.mag.partial_cmp(&a.mag).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.id.cmp(&b.id))
    });
    parsed.truncate(RECENT_EARTHQUAKES_LIMIT);
    for (idx, ev) in parsed.iter_mut().enumerate() {
        ev.rank = (idx + 1) as u32;
    }
    parsed
}

/// Recomputes `dist_km`, `dist_mi`, `direction`, and `rank` relative to a specific subject
/// `(lat, lon)` so geohash5-shared cached events always show exact distances for the parcel.
pub fn recompute_recent_earthquakes_for_point(
    events: &[RecentEarthquake],
    lat: f64,
    lon: f64,
) -> Vec<RecentEarthquake> {
    let mut out: Vec<RecentEarthquake> = events
        .iter()
        .cloned()
        .map(|mut ev| {
            let dist_m = haversine_m(lat, lon, ev.lat, ev.lon);
            ev.dist_km = round_n(dist_m / 1000.0, 1);
            ev.dist_mi = round_n(haversine_mi(lat, lon, ev.lat, ev.lon), 1);
            ev.direction = if dist_m > 50.0 {
                Some(compass8(bearing_deg(lat, lon, ev.lat, ev.lon)).to_string())
            } else {
                None
            };
            ev
        })
        .collect();
    out.sort_by(|a, b| {
        b.time_ms
            .cmp(&a.time_ms)
            .then_with(|| b.mag.partial_cmp(&a.mag).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.id.cmp(&b.id))
    });
    out.truncate(RECENT_EARTHQUAKES_LIMIT);
    for (idx, ev) in out.iter_mut().enumerate() {
        ev.rank = (idx + 1) as u32;
    }
    out
}

/// Converts `RecentEarthquake` items into typed Protobuf `RecentEarthquakeProto` messages.
pub fn recent_earthquakes_to_proto(events: &[RecentEarthquake]) -> Vec<RecentEarthquakeProto> {
    events
        .iter()
        .map(|ev| RecentEarthquakeProto {
            id: ev.id.clone(),
            mag: ev.mag,
            mag_type: ev.mag_type.clone(),
            place: ev.place.clone(),
            time_ms: ev.time_ms,
            time_iso: ev.time_iso.clone(),
            date: ev.date.clone(),
            lat: ev.lat,
            lon: ev.lon,
            depth_km: ev.depth_km,
            dist_km: ev.dist_km,
            dist_mi: ev.dist_mi,
            direction: ev.direction.clone(),
            url: ev.url.clone(),
            felt: ev.felt,
            mmi: ev.mmi,
            tsunami: ev.tsunami,
        })
        .collect()
}

/// Converts Protobuf `RecentEarthquakeProto` messages into `RecentEarthquake` structs with
/// distances recalculated relative to `(lat, lon)`.
pub fn recent_earthquakes_from_proto(
    protos: &[RecentEarthquakeProto],
    lat: f64,
    lon: f64,
) -> Vec<RecentEarthquake> {
    let raw: Vec<RecentEarthquake> = protos
        .iter()
        .enumerate()
        .map(|(i, p)| RecentEarthquake {
            rank: (i + 1) as u32,
            id: p.id.clone(),
            mag: round_n(p.mag, 2),
            mag_type: p.mag_type.clone(),
            place: p.place.clone(),
            time_ms: p.time_ms,
            time_iso: p.time_iso.clone(),
            date: p.date.clone(),
            lat: round_n(p.lat, 5),
            lon: round_n(p.lon, 5),
            depth_km: p.depth_km.map(|d| round_n(d, 1)),
            dist_km: round_n(p.dist_km, 1),
            dist_mi: round_n(p.dist_mi, 1),
            direction: p.direction.clone(),
            url: p.url.clone(),
            felt: p.felt,
            mmi: p.mmi.map(|v| round_n(v, 1)),
            tsunami: p.tsunami,
        })
        .collect();
    recompute_recent_earthquakes_for_point(&raw, lat, lon)
}

/// Builds the GeoJSON map layer (`id: "recent-earthquakes"`) ready for Leaflet rendering.
/// Returns `None` when `events` is empty.
pub fn build_recent_earthquakes_map_layer(
    events: &[RecentEarthquake],
    radius_km: u32,
) -> Option<Value> {
    if events.is_empty() {
        return None;
    }
    let features: Vec<Value> = events
        .iter()
        .enumerate()
        .map(|(idx, ev)| {
            let rank = if ev.rank > 0 { ev.rank } else { (idx + 1) as u32 };
            let name = format!("#{rank} M{:.1} · {}", ev.mag, ev.date);
            let popup = format_popup(ev);
            let color = magnitude_hex_color(ev.mag);
            json!({
                "type": "Feature",
                "geometry": {
                    "type": "Point",
                    "coordinates": [ev.lon, ev.lat],
                },
                "properties": {
                    "rank": rank,
                    "id": ev.id,
                    "name": name,
                    "mag": ev.mag,
                    "magType": ev.mag_type,
                    "place": ev.place,
                    "timeMs": ev.time_ms,
                    "timeIso": ev.time_iso,
                    "date": ev.date,
                    "lat": ev.lat,
                    "lon": ev.lon,
                    "depthKm": ev.depth_km,
                    "distKm": ev.dist_km,
                    "distMi": ev.dist_mi,
                    "direction": ev.direction,
                    "url": ev.url,
                    "felt": ev.felt,
                    "mmi": ev.mmi,
                    "tsunami": ev.tsunami,
                    "color": color,
                    "popup": popup,
                }
            })
        })
        .collect();

    let count = features.len();
    Some(json!({
        "id": RECENT_EARTHQUAKES_LAYER_ID,
        "title": format!("Last {count} earthquakes within {radius_km} km (USGS)"),
        "kind": "points",
        "color": "#dc2626",
        "searchRadiusKm": radius_km,
        "features": features,
    }))
}

async fn query_comcat_recent_at_radius(
    http: &HttpClient,
    lat: f64,
    lon: f64,
    radius_km: u32,
    ttl_secs: i64,
) -> Result<Vec<RecentEarthquake>> {
    let lat_s = format!("{lat:.5}");
    let lon_s = format!("{lon:.5}");
    let rad_s = radius_km.to_string();
    let lim_s = RECENT_EARTHQUAKES_LIMIT.to_string();
    let u = Url::parse_with_params(
        URL_COMCAT_QUERY,
        &[
            ("format", "geojson"),
            ("latitude", lat_s.as_str()),
            ("longitude", lon_s.as_str()),
            ("starttime", RECENT_EARTHQUAKES_STARTTIME),
            ("eventtype", "earthquake"),
            ("maxradiuskm", rad_s.as_str()),
            ("minmagnitude", RECENT_EARTHQUAKES_MIN_MAG_STR),
            ("orderby", "time"),
            ("limit", lim_s.as_str()),
        ],
    )?;
    let j = Box::pin(http.get_json_opts(u.as_str(), USGS_REQ_TIMEOUT_MS, 1, ttl_secs, None)).await?;
    let feats = j
        .get("features")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(parse_recent_earthquakes_geojson(feats, lat, lon))
}

/// Fetches the last 10 recent earthquakes from USGS ComCat (`orderby=time&limit=10`),
/// starting at 100 km and widening to 250 km -> 500 km only when fewer than 10 events are found.
/// Never fabricates events; records the exact `radius_km` queried.
pub async fn fetch_recent_earthquakes(
    http: &HttpClient,
    lat: f64,
    lon: f64,
    ttl_secs: i64,
) -> Result<RecentEarthquakesResult> {
    let mut best: Option<RecentEarthquakesResult> = None;
    let mut last_err: Option<anyhow::Error> = None;

    for &radius_km in RECENT_SEARCH_RADII_KM {
        match Box::pin(query_comcat_recent_at_radius(
            http, lat, lon, radius_km, ttl_secs,
        ))
        .await
        {
            Ok(events) => {
                let count = events.len();
                let res = RecentEarthquakesResult {
                    events,
                    radius_km,
                    min_mag: RECENT_EARTHQUAKES_MIN_MAG,
                };
                if count >= RECENT_EARTHQUAKES_LIMIT {
                    return Ok(res);
                }
                best = Some(res);
            }
            Err(e) => {
                last_err = Some(e);
                if best.is_some() {
                    break;
                }
            }
        }
    }

    if let Some(res) = best {
        return Ok(res);
    }
    Err(last_err.unwrap_or_else(|| anyhow!("USGS ComCat recent earthquakes query failed")))
}

/// Builds concise human-readable highlights for `HazardSummaryProto.highlights`.
pub fn build_seismic_highlights(
    dm: &Asce7DesignMaps,
    recent: &[RecentEarthquake],
    radius_km: Option<u32>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let (Some(pga), Some(sdc)) = (dm.pga_m.or(dm.pga), dm.sdc.as_deref()) {
        out.push(format!(
            "ASCE 7-22 design shaking: PGA {pga:.2} g, Seismic Design Category {sdc}"
        ));
    }
    if let Some(latest) = recent.first() {
        let rad_txt = radius_km
            .map(|r| format!(" within {r} km"))
            .unwrap_or_default();
        out.push(format!(
            "Last {} recent earthquakes{}: latest M{:.1} on {} ({:.1} mi {})",
            recent.len(),
            rad_txt,
            latest.mag,
            latest.date,
            latest.dist_mi,
            latest.direction.as_deref().unwrap_or("nearby")
        ));
    }
    out
}

/// Fetches both ASCE 7-22 design shaking and last-10 recent earthquakes concurrently.
///
/// - Returns `Ok(None)` when ASCE 7-22 reports the location out of US bounds.
/// - Returns `Err(e)` when ASCE 7-22 fails due to network/offline/HTTP error.
/// - If ASCE 7-22 succeeds and ComCat transiently fails, still returns `Ok(Some(...))` with
///   `recent_checked = false` and empty `recent_last_10`.
pub async fn fetch_usgs_seismic_bundle(
    http: &HttpClient,
    lat: f64,
    lon: f64,
    force_refresh: bool,
) -> Result<Option<UsgsSeismicBundle>> {
    let asce_ttl = if force_refresh { 0 } else { ASCE_HTTP_TTL_SECS };
    let recent_ttl = if force_refresh { 0 } else { RECENT_HTTP_TTL_SECS };

    let (asce_res, recent_res) = tokio::join!(
        Box::pin(fetch_asce7_design_maps(http, lat, lon, asce_ttl)),
        Box::pin(fetch_recent_earthquakes(http, lat, lon, recent_ttl)),
    );

    let Some(design_maps) = asce_res? else {
        return Ok(None);
    };

    let (recent_last_10, recent_radius_km, recent_min_mag, recent_checked) = match recent_res {
        Ok(r) => (r.events, Some(r.radius_km), r.min_mag, true),
        Err(e) => {
            tracing::warn!(error = %e, "usgs_asce7_seismic: USGS ComCat recent-10 query unavailable");
            (Vec::new(), None, RECENT_EARTHQUAKES_MIN_MAG, false)
        }
    };

    Ok(Some(UsgsSeismicBundle {
        design_maps,
        recent_last_10,
        recent_radius_km,
        recent_min_mag,
        recent_checked,
        fetched_at: now_iso(),
    }))
}

/// Native `DataExtensionAdapter` for `usgs_asce7_seismic`:
/// returns Envelope #0 = typed `HazardSummaryProto` (ASCE 7-22 + `recent_earthquakes` + `recent_earthquakes_radius_km`)
/// and Envelope #1 = `RawJson` carrying the full `UsgsSeismicBundle` (`designMaps` + `recentLast10` metadata).
pub struct UsgsAsce7SeismicAdapter;

impl DataExtensionAdapter for UsgsAsce7SeismicAdapter {
    fn manifest(&self) -> ExtensionManifestProto {
        ExtensionManifestProto {
            extension_id: USGS_SEISMIC_EXT_ID.to_string(),
            name: "USGS ASCE 7-22 Seismic Design Shaking & Recent Earthquakes".to_string(),
            version: "1.1.0".to_string(),
            description: "Keyless USGS Earthquake Hazards Program ASCE 7-22 seismic design shaking (PGA, Ss, S1, Seismic Design Category) and ANSS ComCat last 10 recent earthquakes in the property area.".to_string(),
            domain: CapabilityDomain::DomainNaturalHazards as i32,
            additional_domains: vec![CapabilityDomain::DomainNaturalHazards as i32],
            driver: DriverKind::DriverNativeAdapter as i32,
            geo_scope: Some(GeoScopeProto {
                states: Vec::new(),
                counties: Vec::new(),
                zip_prefixes: Vec::new(),
                zip_codes: Vec::new(),
                cities: Vec::new(),
                nationwide: true,
                specificity_override: Some(500),
                country: "US".to_string(),
            }),
            auth: Some(AuthSpecProto {
                auth_type: "none".to_string(),
                env_var: String::new(),
                header_name: String::new(),
                query_param: String::new(),
                header_prefix: None,
                optional_key: false,
            }),
            rate_limit: Some(RateLimitSpecProto {
                requests_per_second: 4,
                burst: 8,
                timeout_ms: USGS_REQ_TIMEOUT_MS as u32,
                max_retries: 1,
            }),
            cache_ttl_secs: EXT_CACHE_TTL_SECS,
            priority: 230,
            enabled: true,
            builtin: true,
            tier: ExtensionTier::Basic as i32,
            license_class: LicenseClass::PublicOpenData as i32,
            execution_mode: ExecutionMode::Eager as i32,
            enabled_by_default: Some(true),
            proto_message_type: "openestate.extension.v1.HazardSummaryProto".to_string(),
            openapi_spec_file: None,
            homepage_url: Some(USGS_HOMEPAGE_URL.to_string()),
            documentation_url: Some(USGS_ASCE_DOCS_URL.to_string()),
            codeowners: vec!["@openestate/core".to_string()],
            default_provenance: ProvenanceTier::ProvenanceLiveVerified as i32,
            metering: Some(MeteringSpecProto {
                dimensions: vec![
                    "invocations".to_string(),
                    "wall_time_ms".to_string(),
                    "external_api_calls".to_string(),
                    "bytes_downloaded".to_string(),
                ],
            }),
            sharing: Some(SharingSpecProto {
                scope: ShareScope::Geohash5 as i32,
                ttl_secs: EXT_CACHE_TTL_SECS,
                stale_while_revalidate_secs: EXT_SWR_TTL_SECS,
                background_refresh: true,
                key_fields: Vec::new(),
            }),
            source_attribution: Some(ManifestSourceAttributionProto {
                name: USGS_COMBINED_SOURCE_NAME.to_string(),
                url: USGS_ASCE_DOCS_URL.to_string(),
                reference_url_template: USGS_EARTHQUAKES_MAP_URL.to_string(),
                schedule_or_version: None,
                notes: Some("Combines ASCE 7-22 probabilistic seismic design shaking (PGA, Ss, S1, SDC) with the last 10 recent earthquakes from USGS ANSS ComCat (orderby=time, limit=10, adaptive 100/250/500 km radius).".to_string()),
            }),
            ..Default::default()
        }
    }

    fn execute_async<'a>(
        &'a self,
        query: &'a ExtensionQueryProto,
        http: &'a HttpClient,
        _env: &'a EnvConfig,
    ) -> BoxFuture<'a, Result<Vec<ExtensionEnvelopeProto>>> {
        Box::pin(async move {
            let country = query
                .extra_params
                .get("country")
                .map(String::as_str)
                .unwrap_or("");
            if !is_us_country_opt(country) {
                return Ok(Vec::new());
            }
            let (Some(lat), Some(lon)) = (query.lat, query.lon) else {
                return Ok(Vec::new());
            };
            if !lat.is_finite() || !lon.is_finite() || lat.abs() > 90.0 || lon.abs() > 180.0 {
                return Ok(Vec::new());
            }

            let started = Instant::now();
            let force_refresh = is_force_refresh(query);
            let Some(bundle) = Box::pin(fetch_usgs_seismic_bundle(
                http,
                lat,
                lon,
                force_refresh,
            ))
            .await?
            else {
                return Ok(Vec::new());
            };
            let latency_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;

            let dm = &bundle.design_maps;
            let highlights = build_seismic_highlights(dm, &bundle.recent_last_10, bundle.recent_radius_km);
            let recent_protos = recent_earthquakes_to_proto(&bundle.recent_last_10);

            let hazard_proto = HazardSummaryProto {
                seismic_pga_g: dm.pga_m.or(dm.pga),
                seismic_ss_g: dm.ss,
                seismic_s1_g: dm.s1,
                seismic_design_category: dm.sdc.clone(),
                highlights,
                recent_earthquakes: recent_protos,
                recent_earthquakes_radius_km: bundle.recent_radius_km.map(f64::from),
                ..Default::default()
            };

            let attribution = SourceAttributionProto {
                extension_id: USGS_SEISMIC_EXT_ID.to_string(),
                source_name: USGS_COMBINED_SOURCE_NAME.to_string(),
                source_url: USGS_ASCE_DOCS_URL.to_string(),
                provenance_tier: ProvenanceTier::ProvenanceLiveVerified as i32,
                fetched_at_rfc3339: bundle.fetched_at.clone(),
                schedule_or_version: Some("1.1.0".to_string()),
                notes: None,
            };

            let primary_env = ExtensionEnvelopeProto {
                extension_id: USGS_SEISMIC_EXT_ID.to_string(),
                domain: CapabilityDomain::DomainNaturalHazards as i32,
                priority: 230,
                geo_specificity: 500,
                attribution: Some(attribution.clone()),
                latency_ms,
                cached: false,
                payload: Some(Payload::HazardSummary(hazard_proto)),
            };

            let detail_env = ExtensionEnvelopeProto {
                extension_id: USGS_SEISMIC_EXT_ID.to_string(),
                domain: CapabilityDomain::DomainNaturalHazards as i32,
                priority: 230,
                geo_specificity: 500,
                attribution: Some(attribution),
                latency_ms,
                cached: false,
                payload: Some(Payload::RawJson(serde_json::to_string(&bundle)?)),
            };

            Ok(vec![primary_env, detail_env])
        })
    }
}
