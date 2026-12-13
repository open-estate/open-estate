//! Drinking Water Origin, Supply Sources, Watershed & Principal Aquifer adapter.
//!
//! Combines keyless federal & state open-data hydrology and drinking-water registries for a US parcel:
//! - US EPA SDWIS Community Water System Service Area Boundaries (ArcGIS FeatureServer)
//! - CA State Water Resources Control Board (SWRCB) SABL boundaries (for CA parcels)
//! - US EPA Envirofacts SDWIS `WATER_SYSTEM` (primary source type, governance, population served)
//! - US EPA Envirofacts SDWIS `WATER_SYSTEM_FACILITY` (`IS_SOURCE_IND=Y`, active surface-water
//!   intakes, reservoirs, groundwater wells, natural springs, and wholesale consecutive connections)
//! - 1-hop upstream wholesale supplier tracing (`seller_pwsid` → upstream `WATER_SYSTEM` &
//!   `WATER_SYSTEM_FACILITY`) so purchased-water parcels trace back to actual source reservoirs,
//!   rivers, aqueducts, or wellfields (e.g., Hetch Hetchy, South Bay Aqueduct, San Luis Reservoir)
//! - USGS National Map Watershed Boundary Dataset (WBD HUC-12 / HUC-8 / HUC-6) + EPA How's My Waterway
//! - USGS Ground Water Atlas Principal Aquifers of the United States
//!
//! Strict data-honesty invariant: NEVER fabricates water suppliers, source types, reservoirs, or
//! aquifers. Whenever concrete public-source provenance is absent, explicitly reports `Unknown`.

use anyhow::Result;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use crate::extensions::adapter::DataExtensionAdapter;
use crate::extensions::proto::{
    extension_envelope_proto::Payload, AuthSpecProto, CapabilityDomain, DriverKind,
    ExecutionMode, ExtensionEnvelopeProto, ExtensionManifestProto, ExtensionQueryProto,
    ExtensionTier, GeoScopeProto, LicenseClass, ManifestSourceAttributionProto,
    MeteringSpecProto, ProvenanceTier, RateLimitSpecProto, ShareScope, SharingSpecProto,
    SourceAttributionProto,
};
use crate::shared::{now_iso, round_n, EnvConfig, HttpClient};

pub const WATER_ORIGIN_EXT_ID: &str = "water_origin";
pub const WATER_ORIGIN_SOURCE_NAME: &str =
    "US EPA SDWIS / CA SWRCB / USGS WBD & Principal Aquifers";
pub const WATER_ORIGIN_HOMEPAGE_URL: &str =
    "https://www.epa.gov/ground-water-and-drinking-water/safe-drinking-water-information-system-sdwis-federal-reporting";
pub const WATER_ORIGIN_DOCS_URL: &str = "https://www.epa.gov/enviro/sdwis-model";
pub const WATER_ORIGIN_CACHE_TTL_SECS: u64 = 604_800;

pub const URL_EPA_SAB_LAYER: &str =
    "https://services.arcgis.com/cJ9YHowT8TU7DUyn/ArcGIS/rest/services/Water_System_Boundaries/FeatureServer/0";
pub const URL_CA_SABL_LAYER: &str =
    "https://gispublic.waterboards.ca.gov/portalserver/rest/services/Drinking_Water/California_Drinking_Water_System_Area_Boundaries/FeatureServer/0";
pub const URL_EPA_ENVIROFACTS_BASE: &str = "https://data.epa.gov/efservice";
pub const URL_USGS_WBD_HUC12_LAYER: &str =
    "https://hydro.nationalmap.gov/arcgis/rest/services/wbd/MapServer/6";
pub const URL_USGS_WBD_HUC8_LAYER: &str =
    "https://hydro.nationalmap.gov/arcgis/rest/services/wbd/MapServer/4";
pub const URL_USGS_WBD_HUC6_LAYER: &str =
    "https://hydro.nationalmap.gov/arcgis/rest/services/wbd/MapServer/3";
pub const URL_USGS_PRINCIPAL_AQUIFERS_LAYER: &str =
    "https://mapservices.pasda.psu.edu/server/rest/services/pasda/USGeologicalSurvey/MapServer/10";

const REQ_TIMEOUT_MS: u64 = 9_500;
const TTL_7D_SECS: i64 = 7 * 86_400;
const MAX_UPSTREAM_WHOLESALERS: usize = 2;
const MAX_NAMED_SURFACE_SOURCES: usize = 12;
const MAX_SAMPLE_WELL_NAMES: usize = 8;

/// Exact `outFields` matching `environment.rs` so concurrent report fetches coalesce in
/// `HttpClient`'s L1 singleflight cache with zero duplicate upstream requests.
const CA_SABL_OUT_FIELDS: &str = "SABL_PWSID,WATER_SYSTEM_NAME,BOUNDARY_TYPE,POPULATION,SERVICE_CONNECTIONS,FEDERAL_CLASSIFICATION,REGULATING_AGENCY,OWNER_TYPE_CODE,VERIFIED_STATUS";
const EPA_SAB_OUT_FIELDS: &str = "PWSID,PWS_Name,Population_Served_Count,Service_Connections_Count,Service_Area_Type,Verification_Status";

#[derive(Debug, Clone)]
pub struct WaterOriginEndpoints {
    pub epa_sab_url: String,
    pub ca_sabl_url: String,
    pub envirofacts_base_url: String,
    pub usgs_wbd_huc12_url: String,
    pub usgs_wbd_huc8_url: String,
    pub usgs_wbd_huc6_url: String,
    pub usgs_aquifers_url: String,
}

impl Default for WaterOriginEndpoints {
    fn default() -> Self {
        Self {
            epa_sab_url: URL_EPA_SAB_LAYER.to_string(),
            ca_sabl_url: URL_CA_SABL_LAYER.to_string(),
            envirofacts_base_url: URL_EPA_ENVIROFACTS_BASE.to_string(),
            usgs_wbd_huc12_url: URL_USGS_WBD_HUC12_LAYER.to_string(),
            usgs_wbd_huc8_url: URL_USGS_WBD_HUC8_LAYER.to_string(),
            usgs_wbd_huc6_url: URL_USGS_WBD_HUC6_LAYER.to_string(),
            usgs_aquifers_url: URL_USGS_PRINCIPAL_AQUIFERS_LAYER.to_string(),
        }
    }
}

fn is_us_country_opt(country: &str) -> bool {
    let trimmed = country.trim();
    if trimmed.is_empty() {
        return true;
    }
    matches!(
        trimmed.to_ascii_uppercase().as_str(),
        "US" | "USA" | "UNITED STATES" | "UNITED STATES OF AMERICA"
    )
}

fn clean_opt_str(val: Option<&Value>) -> Option<String> {
    let s = match val? {
        Value::String(s) => s.trim(),
        Value::Number(n) => return Some(n.to_string()),
        _ => return None,
    };
    if s.is_empty()
        || s.eq_ignore_ascii_case("null")
        || s.eq_ignore_ascii_case("n/a")
        || s.eq_ignore_ascii_case("none")
    {
        None
    } else {
        Some(s.to_string())
    }
}

fn val_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

fn get_ci<'a>(obj: &'a Value, key: &str) -> Option<&'a Value> {
    let map = obj.as_object()?;
    if let Some(v) = map.get(key) {
        return Some(v);
    }
    for (k, v) in map {
        if k.eq_ignore_ascii_case(key) {
            return Some(v);
        }
    }
    None
}

pub fn echo_sdwis_url(pwsid: &str) -> String {
    format!(
        "https://echo.epa.gov/detailed-facility-report?fid={}&sys=SDWIS",
        urlencoding::encode(pwsid.trim())
    )
}

pub fn epa_how_is_my_waterway_url(huc12: &str) -> Option<String> {
    let clean = huc12.trim();
    if clean.len() == 12 && clean.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("https://mywaterway.epa.gov/community/{clean}/overview"))
    } else {
        None
    }
}

/// Maps EPA SDWIS `primary_source_code` / `gw_sw_code` / `water_type_code` to human-readable labels.
pub fn map_primary_source_code(code: Option<&str>) -> Option<&'static str> {
    match code?.trim().to_ascii_uppercase().as_str() {
        "SW" => Some("Surface Water"),
        "SWP" => Some("Purchased Surface Water"),
        "GW" => Some("Groundwater"),
        "GWP" => Some("Purchased Groundwater"),
        "GU" => Some("Groundwater Under Direct Influence of Surface Water (GUDI)"),
        "GUP" => Some("Purchased Groundwater Under Direct Influence of Surface Water"),
        _ => None,
    }
}

/// Maps EPA SDWIS `owner_type_code` (trimming trailing whitespace such as CA SABL's `"P "`).
pub fn map_owner_type_code(code: Option<&str>) -> Option<&'static str> {
    match code?.trim().to_ascii_uppercase().as_str() {
        "L" => Some("Local Government / Municipal"),
        "P" => Some("Private / Investor-Owned"),
        "S" => Some("State Government"),
        "F" => Some("Federal Government"),
        "M" => Some("Public / Private"),
        "N" => Some("Native American / Tribal"),
        _ => None,
    }
}

/// Maps EPA SDWIS `facility_type_code` for source facilities.
pub fn map_facility_type_code(code: Option<&str>) -> Option<&'static str> {
    match code?.trim().to_ascii_uppercase().as_str() {
        "IN" => Some("Surface Water Intake"),
        "RS" => Some("Reservoir"),
        "WL" => Some("Groundwater Well"),
        "SP" => Some("Natural Spring"),
        "IG" => Some("Infiltration Gallery"),
        "CC" => Some("Wholesale Consecutive Connection"),
        "NP" => Some("Non-Piped Purchased Source"),
        "OT" => Some("Other Source"),
        _ => None,
    }
}

/// Maps EPA SDWIS `availability_code` (`P`, `S`, `I`, `E`, `O`).
pub fn map_availability_code(code: Option<&str>) -> Option<&'static str> {
    match code?.trim().to_ascii_uppercase().as_str() {
        "P" => Some("Permanent"),
        "S" => Some("Seasonal"),
        "I" => Some("Interim"),
        "E" => Some("Emergency / Standby"),
        "O" => Some("Other"),
        _ => None,
    }
}

/// Maps EPA SDWIS `filtration_status_code` / `seller_treatment_code`.
pub fn map_treatment_or_filtration_code(code: Option<&str>) -> Option<&'static str> {
    match code?.trim().to_ascii_uppercase().as_str() {
        "FIL" | "F" => Some("Filtered"),
        "UNF" => Some("Unfiltered"),
        "SAF" => Some("Filtered / Surface Water Avoidance"),
        "T" => Some("Treated by Seller"),
        "N" => Some("Untreated"),
        "P" => Some("Partially Treated"),
        _ => None,
    }
}

fn availability_rank(code: Option<&str>) -> u8 {
    match code.unwrap_or("").trim().to_ascii_uppercase().as_str() {
        "P" => 0,
        "S" => 1,
        "I" => 2,
        "E" => 3,
        _ => 4,
    }
}

/// Filters obviously decommissioned facility names that occasionally remain marked active (`A`) in SDWIS.
pub fn is_retired_or_destroyed_facility_name(name: &str) -> bool {
    let up = name.trim().to_ascii_uppercase();
    if up.is_empty() {
        return true;
    }
    up.contains("DESTROYED")
        || up.contains("ABANDONED")
        || up.contains("PLUGGED")
        || up.contains("INACTIVE")
        || up.contains("DECOMMISSIONED")
}

#[derive(Debug, Clone)]
pub struct BoundarySystemRecord {
    pub pwsid: String,
    pub name: Option<String>,
    pub service_area_type: Option<String>,
    pub boundary_type: Option<String>,
    pub classification: Option<String>,
    pub owner: Option<String>,
    pub population: Option<i64>,
    pub service_connections: Option<i64>,
    pub boundary_verified: Option<String>,
    pub boundary_source: String,
    pub is_wholesaler: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedBoundarySystems {
    pub primary_retail: Option<BoundarySystemRecord>,
    pub overlapping_wholesalers: Vec<BoundarySystemRecord>,
    pub all_systems_count: usize,
}

fn is_wholesale_boundary_record(rec: &BoundarySystemRecord) -> bool {
    let sat = rec
        .service_area_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let btype = rec
        .boundary_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let cls = rec
        .classification
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let nm = rec.name.as_deref().unwrap_or("").to_ascii_lowercase();
    sat.contains("wholesal")
        || btype.contains("wholesal")
        || cls.contains("wholesal")
        || nm.contains("wholesal")
}

fn score_boundary_record(rec: &BoundarySystemRecord) -> f64 {
    let mut sc = 0.0;
    let sat = rec
        .service_area_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let btype = rec
        .boundary_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let cls = rec
        .classification
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let pop = rec.population.unwrap_or(0) as f64;
    if rec.is_wholesaler || pop == 0.0 {
        sc -= 100.0;
    }
    if cls.contains("community") && !cls.contains("non") {
        sc += 20.0;
    }
    if rec.boundary_source.contains("CA SWRCB") {
        sc += 5.0;
    }
    if btype.contains("water service area")
        || sat.contains("residential")
        || sat.contains("municipality")
        || sat.contains("water service area")
    {
        sc += 10.0;
    }
    sc + (pop + 1.0).log10()
}

/// Merges CA SWRCB SABL and US EPA SDWIS spatial boundary hits, separating the retail community
/// water system serving the parcel from overlapping wholesale districts.
pub fn resolve_boundary_systems(
    ca_rows: Option<&[Value]>,
    epa_rows: Option<&[Value]>,
) -> ResolvedBoundarySystems {
    let mut sys_map: BTreeMap<String, BoundarySystemRecord> = BTreeMap::new();

    if let Some(rows) = ca_rows {
        for a in rows {
            let Some(pwsid) = clean_opt_str(get_ci(a, "SABL_PWSID")) else {
                continue;
            };
            let own_raw = clean_opt_str(get_ci(a, "OWNER_TYPE_CODE"));
            let owner = map_owner_type_code(own_raw.as_deref())
                .map(String::from)
                .or(own_raw);
            let mut rec = BoundarySystemRecord {
                pwsid: pwsid.clone(),
                name: clean_opt_str(get_ci(a, "WATER_SYSTEM_NAME")),
                service_area_type: None,
                boundary_type: clean_opt_str(get_ci(a, "BOUNDARY_TYPE")),
                classification: clean_opt_str(get_ci(a, "FEDERAL_CLASSIFICATION")),
                owner,
                population: val_f64(get_ci(a, "POPULATION")).map(|v| v.round() as i64),
                service_connections: val_f64(get_ci(a, "SERVICE_CONNECTIONS"))
                    .map(|v| v.round() as i64),
                boundary_verified: clean_opt_str(get_ci(a, "VERIFIED_STATUS")),
                boundary_source: "CA SWRCB".to_string(),
                is_wholesaler: false,
            };
            rec.is_wholesaler = is_wholesale_boundary_record(&rec);
            sys_map.insert(pwsid, rec);
        }
    }

    if let Some(rows) = epa_rows {
        for a in rows {
            let Some(pwsid) = clean_opt_str(get_ci(a, "PWSID")) else {
                continue;
            };
            let sat = clean_opt_str(get_ci(a, "Service_Area_Type"));
            if let Some(existing) = sys_map.get_mut(&pwsid) {
                if sat.is_some() {
                    existing.service_area_type = sat;
                }
                if existing.name.is_none() {
                    existing.name = clean_opt_str(get_ci(a, "PWS_Name"));
                }
                if existing.population.is_none() {
                    existing.population =
                        val_f64(get_ci(a, "Population_Served_Count")).map(|v| v.round() as i64);
                }
                if existing.service_connections.is_none() {
                    existing.service_connections =
                        val_f64(get_ci(a, "Service_Connections_Count")).map(|v| v.round() as i64);
                }
                if !existing.boundary_source.contains("US EPA SDWIS") {
                    existing.boundary_source = format!("{} / US EPA SDWIS", existing.boundary_source);
                }
                existing.is_wholesaler = is_wholesale_boundary_record(existing);
            } else {
                let mut rec = BoundarySystemRecord {
                    pwsid: pwsid.clone(),
                    name: clean_opt_str(get_ci(a, "PWS_Name")),
                    service_area_type: sat,
                    boundary_type: None,
                    classification: None,
                    owner: None,
                    population: val_f64(get_ci(a, "Population_Served_Count"))
                        .map(|v| v.round() as i64),
                    service_connections: val_f64(get_ci(a, "Service_Connections_Count"))
                        .map(|v| v.round() as i64),
                    boundary_verified: clean_opt_str(get_ci(a, "Verification_Status")),
                    boundary_source: "US EPA SDWIS".to_string(),
                    is_wholesaler: false,
                };
                rec.is_wholesaler = is_wholesale_boundary_record(&rec);
                sys_map.insert(pwsid, rec);
            }
        }
    }

    let mut all: Vec<BoundarySystemRecord> = sys_map.into_values().collect();
    let total = all.len();
    all.sort_by(|a, b| {
        score_boundary_record(b)
            .partial_cmp(&score_boundary_record(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.pwsid.cmp(&b.pwsid))
    });

    let primary_retail = all
        .iter()
        .find(|rec| !rec.is_wholesaler && score_boundary_record(rec) > -50.0)
        .cloned();
    let primary_id = primary_retail.as_ref().map(|r| r.pwsid.as_str());
    let overlapping_wholesalers: Vec<BoundarySystemRecord> = all
        .into_iter()
        .filter(|rec| rec.is_wholesaler && Some(rec.pwsid.as_str()) != primary_id)
        .collect();

    ResolvedBoundarySystems {
        primary_retail,
        overlapping_wholesalers,
        all_systems_count: total,
    }
}

#[derive(Debug, Clone)]
pub struct NamedSourceFacility {
    pub name: String,
    pub facility_type_code: String,
    pub facility_type: String,
    pub water_type_code: Option<String>,
    pub water_type: Option<String>,
    pub availability_code: Option<String>,
    pub availability: Option<String>,
    pub treated: Option<bool>,
    pub filtration: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WholesaleConnectionSummary {
    pub seller_pwsid: String,
    pub seller_name: String,
    pub availability_code: String,
    pub availability: String,
    pub connection_count: usize,
    pub seller_treatment: Option<String>,
    pub water_type: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SourceFacilitySummary {
    pub total_active_sources: usize,
    pub surface_intakes_count: usize,
    pub permanent_surface_intakes_count: usize,
    pub seasonal_surface_intakes_count: usize,
    pub reservoirs_count: usize,
    pub wells_count: usize,
    pub permanent_wells_count: usize,
    pub seasonal_wells_count: usize,
    pub standby_wells_count: usize,
    pub springs_count: usize,
    pub wholesale_connections_count: usize,
    pub permanent_wholesale_connections_count: usize,
    pub seasonal_wholesale_connections_count: usize,
    pub named_surface_sources: Vec<NamedSourceFacility>,
    pub sample_well_names: Vec<String>,
    pub wholesale_connections: Vec<WholesaleConnectionSummary>,
}

impl SourceFacilitySummary {
    pub fn to_json(&self) -> Value {
        let named_surface: Vec<Value> = self
            .named_surface_sources
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "facilityTypeCode": s.facility_type_code,
                    "facilityType": s.facility_type,
                    "waterTypeCode": s.water_type_code,
                    "waterType": s.water_type,
                    "availabilityCode": s.availability_code,
                    "availability": s.availability,
                    "treated": s.treated,
                    "filtration": s.filtration,
                })
            })
            .collect();
        let wholesale: Vec<Value> = self
            .wholesale_connections
            .iter()
            .map(|c| {
                json!({
                    "sellerPwsid": c.seller_pwsid,
                    "sellerName": c.seller_name,
                    "availabilityCode": c.availability_code,
                    "availability": c.availability,
                    "connectionCount": c.connection_count,
                    "sellerTreatment": c.seller_treatment,
                    "waterType": c.water_type,
                })
            })
            .collect();
        json!({
            "checked": true,
            "totalActiveSources": self.total_active_sources,
            "surfaceIntakesCount": self.surface_intakes_count,
            "permanentSurfaceIntakesCount": self.permanent_surface_intakes_count,
            "seasonalSurfaceIntakesCount": self.seasonal_surface_intakes_count,
            "reservoirsCount": self.reservoirs_count,
            "wellsCount": self.wells_count,
            "permanentWellsCount": self.permanent_wells_count,
            "seasonalWellsCount": self.seasonal_wells_count,
            "standbyWellsCount": self.standby_wells_count,
            "springsCount": self.springs_count,
            "wholesaleConnectionsCount": self.wholesale_connections_count,
            "permanentWholesaleConnectionsCount": self.permanent_wholesale_connections_count,
            "seasonalWholesaleConnectionsCount": self.seasonal_wholesale_connections_count,
            "namedSurfaceSources": named_surface,
            "sampleWellNames": self.sample_well_names,
            "wholesaleConnections": wholesale,
        })
    }

    pub fn derive_source_mix_summary(&self) -> Option<String> {
        if self.total_active_sources == 0 {
            return None;
        }
        let has_direct_sw =
            self.permanent_surface_intakes_count > 0 || self.seasonal_surface_intakes_count > 0 || self.reservoirs_count > 0;
        let has_direct_gw = self.permanent_wells_count > 0 || self.seasonal_wells_count > 0;
        let has_standby_gw = self.standby_wells_count > 0;
        let has_wholesale = self.permanent_wholesale_connections_count > 0
            || self.seasonal_wholesale_connections_count > 0;
        let has_springs = self.springs_count > 0;

        let mut parts: Vec<&'static str> = Vec::new();
        if has_direct_sw {
            parts.push("direct surface water (intakes/reservoirs)");
        }
        if has_wholesale {
            parts.push("purchased wholesale water");
        }
        if has_direct_gw {
            parts.push("active groundwater wells");
        } else if has_standby_gw && parts.is_empty() {
            parts.push("standby groundwater wells");
        }
        if has_springs {
            parts.push("natural springs");
        }

        if parts.is_empty() {
            return None;
        }
        if parts.len() == 1 {
            let mut s = parts[0].to_string();
            if let Some(first) = s.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            if has_standby_gw && !has_direct_gw && !s.contains("well") {
                s.push_str(" (with emergency/standby groundwater wells)");
            }
            return Some(s);
        }
        let last = parts.pop().unwrap();
        let mut s = format!("Blended {} and {}", parts.join(", "), last);
        if has_standby_gw && !has_direct_gw {
            s.push_str(" (plus emergency/standby wells)");
        }
        Some(s)
    }
}

/// Summarizes EPA SDWIS `WATER_SYSTEM_FACILITY` rows (`IS_SOURCE_IND=Y`, `FACILITY_ACTIVITY_CODE=A`)
/// into counts, named surface sources/reservoirs, sample wells, and grouped wholesale sellers.
pub fn summarize_source_facilities(rows: &[Value], self_pwsid: &str) -> SourceFacilitySummary {
    let self_id_up = self_pwsid.trim().to_ascii_uppercase();
    let mut total_active_sources = 0usize;
    let mut surface_intakes_count = 0usize;
    let mut permanent_surface_intakes_count = 0usize;
    let mut seasonal_surface_intakes_count = 0usize;
    let mut reservoirs_count = 0usize;
    let mut wells_count = 0usize;
    let mut permanent_wells_count = 0usize;
    let mut seasonal_wells_count = 0usize;
    let mut standby_wells_count = 0usize;
    let mut springs_count = 0usize;
    let mut wholesale_connections_count = 0usize;
    let mut permanent_wholesale_connections_count = 0usize;
    let mut seasonal_wholesale_connections_count = 0usize;

    let mut named_surface_raw: Vec<(u8, u8, NamedSourceFacility)> = Vec::new();
    let mut well_names_raw: Vec<(u8, String)> = Vec::new();

    #[derive(Default)]
    struct SellerAgg {
        seller_name: String,
        best_avail_rank: u8,
        best_avail_code: String,
        count: usize,
        treatment: Option<String>,
        water_type: Option<String>,
    }
    let mut sellers: HashMap<String, SellerAgg> = HashMap::new();

    for r in rows {
        let act = clean_opt_str(get_ci(r, "facility_activity_code"))
            .unwrap_or_else(|| "A".to_string())
            .to_ascii_uppercase();
        if act != "A" {
            continue;
        }
        if let Some(src_ind) = clean_opt_str(get_ci(r, "is_source_ind")) {
            if src_ind.eq_ignore_ascii_case("N") {
                continue;
            }
        }
        total_active_sources += 1;

        let ftype_code = clean_opt_str(get_ci(r, "facility_type_code"))
            .unwrap_or_default()
            .to_ascii_uppercase();
        let wtype_code = clean_opt_str(get_ci(r, "water_type_code")).map(|s| s.to_ascii_uppercase());
        let avail_code =
            clean_opt_str(get_ci(r, "availability_code")).map(|s| s.to_ascii_uppercase());
        let avail_r = availability_rank(avail_code.as_deref());
        let fname = clean_opt_str(get_ci(r, "facility_name")).unwrap_or_default();
        let treated = clean_opt_str(get_ci(r, "is_source_treated_ind")).and_then(|v| {
            if v.eq_ignore_ascii_case("Y") {
                Some(true)
            } else if v.eq_ignore_ascii_case("N") {
                Some(false)
            } else {
                None
            }
        });
        let filtration = map_treatment_or_filtration_code(
            clean_opt_str(get_ci(r, "filtration_status_code")).as_deref(),
        )
        .map(String::from);

        match ftype_code.as_str() {
            "IN" | "RS" | "SP" | "IG" => {
                if ftype_code == "IN" {
                    surface_intakes_count += 1;
                    if avail_code.as_deref() == Some("P") {
                        permanent_surface_intakes_count += 1;
                    } else if avail_code.as_deref() == Some("S") {
                        seasonal_surface_intakes_count += 1;
                    }
                } else if ftype_code == "RS" {
                    reservoirs_count += 1;
                } else if ftype_code == "SP" {
                    springs_count += 1;
                }
                if !is_retired_or_destroyed_facility_name(&fname) {
                    let type_prio = match ftype_code.as_str() {
                        "IN" => 0,
                        "RS" => 1,
                        "SP" => 2,
                        _ => 3,
                    };
                    named_surface_raw.push((
                        avail_r,
                        type_prio,
                        NamedSourceFacility {
                            name: fname,
                            facility_type_code: ftype_code.clone(),
                            facility_type: map_facility_type_code(Some(&ftype_code))
                                .unwrap_or("Water Source")
                                .to_string(),
                            water_type: map_primary_source_code(wtype_code.as_deref())
                                .map(String::from),
                            water_type_code: wtype_code,
                            availability: map_availability_code(avail_code.as_deref())
                                .map(String::from),
                            availability_code: avail_code,
                            treated,
                            filtration,
                        },
                    ));
                }
            }
            "WL" => {
                wells_count += 1;
                match avail_code.as_deref() {
                    Some("P") => permanent_wells_count += 1,
                    Some("S") => seasonal_wells_count += 1,
                    Some("E") | Some("I") => standby_wells_count += 1,
                    _ => {}
                }
                if !is_retired_or_destroyed_facility_name(&fname) {
                    well_names_raw.push((avail_r, fname));
                }
            }
            "CC" | "NP" => {
                wholesale_connections_count += 1;
                if avail_code.as_deref() == Some("P") {
                    permanent_wholesale_connections_count += 1;
                } else if avail_code.as_deref() == Some("S") {
                    seasonal_wholesale_connections_count += 1;
                }
                let seller_id = clean_opt_str(get_ci(r, "seller_pwsid"))
                    .map(|s| s.to_ascii_uppercase())
                    .filter(|id| !id.is_empty() && id != &self_id_up);
                let seller_name = clean_opt_str(get_ci(r, "seller_pws_name"));
                if let Some(sid) = seller_id {
                    let entry = sellers.entry(sid.clone()).or_default();
                    if entry.seller_name.is_empty() {
                        entry.seller_name = seller_name.unwrap_or_else(|| sid.clone());
                    }
                    if entry.count == 0 || avail_r < entry.best_avail_rank {
                        entry.best_avail_rank = avail_r;
                        entry.best_avail_code = avail_code.clone().unwrap_or_else(|| "O".into());
                    }
                    entry.count += 1;
                    if entry.treatment.is_none() {
                        entry.treatment = map_treatment_or_filtration_code(
                            clean_opt_str(get_ci(r, "seller_treatment_code")).as_deref(),
                        )
                        .or_else(|| {
                            map_treatment_or_filtration_code(
                                clean_opt_str(get_ci(r, "filtration_status_code")).as_deref(),
                            )
                        })
                        .map(String::from);
                    }
                    if entry.water_type.is_none() {
                        entry.water_type =
                            map_primary_source_code(wtype_code.as_deref()).map(String::from);
                    }
                }
            }
            _ => {}
        }
    }

    named_surface_raw.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.name.cmp(&b.2.name))
    });
    let mut seen_surface: HashSet<String> = HashSet::new();
    let mut named_surface_sources = Vec::new();
    for (_, _, item) in named_surface_raw {
        let key = item.name.to_ascii_uppercase();
        if seen_surface.insert(key) {
            named_surface_sources.push(item);
            if named_surface_sources.len() >= MAX_NAMED_SURFACE_SOURCES {
                break;
            }
        }
    }

    well_names_raw.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen_wells: HashSet<String> = HashSet::new();
    let mut sample_well_names = Vec::new();
    for (_, nm) in well_names_raw {
        let key = nm.to_ascii_uppercase();
        if seen_wells.insert(key) {
            sample_well_names.push(nm);
            if sample_well_names.len() >= MAX_SAMPLE_WELL_NAMES {
                break;
            }
        }
    }

    let mut wholesale_connections: Vec<WholesaleConnectionSummary> = sellers
        .into_iter()
        .map(|(sid, agg)| WholesaleConnectionSummary {
            seller_pwsid: sid,
            seller_name: agg.seller_name,
            availability: map_availability_code(Some(&agg.best_avail_code))
                .unwrap_or("Other")
                .to_string(),
            availability_code: agg.best_avail_code,
            connection_count: agg.count,
            seller_treatment: agg.treatment,
            water_type: agg.water_type,
        })
        .collect();
    wholesale_connections.sort_by(|a, b| {
        availability_rank(Some(&a.availability_code))
            .cmp(&availability_rank(Some(&b.availability_code)))
            .then_with(|| b.connection_count.cmp(&a.connection_count))
            .then_with(|| a.seller_pwsid.cmp(&b.seller_pwsid))
    });

    SourceFacilitySummary {
        total_active_sources,
        surface_intakes_count,
        permanent_surface_intakes_count,
        seasonal_surface_intakes_count,
        reservoirs_count,
        wells_count,
        permanent_wells_count,
        seasonal_wells_count,
        standby_wells_count,
        springs_count,
        wholesale_connections_count,
        permanent_wholesale_connections_count,
        seasonal_wholesale_connections_count,
        named_surface_sources,
        sample_well_names,
        wholesale_connections,
    }
}

/// Parses USGS WBD HUC-12, HUC-8, and HUC-6 ArcGIS attribute rows into a structured watershed block.
pub fn parse_usgs_watershed(
    huc12_rows: Option<&[Value]>,
    huc8_rows: Option<&[Value]>,
    huc6_rows: Option<&[Value]>,
) -> Option<Value> {
    let r12 = huc12_rows.and_then(|rows| rows.first());
    let r8 = huc8_rows.and_then(|rows| rows.first());
    let r6 = huc6_rows.and_then(|rows| rows.first());

    let huc12 = r12.and_then(|r| clean_opt_str(get_ci(r, "huc12")));
    let subwatershed_name = r12.and_then(|r| clean_opt_str(get_ci(r, "name")));
    let subwatershed_area = r12
        .and_then(|r| val_f64(get_ci(r, "areasqkm")))
        .map(|v| round_n(v, 2));
    let states = r12
        .and_then(|r| clean_opt_str(get_ci(r, "states")))
        .or_else(|| r8.and_then(|r| clean_opt_str(get_ci(r, "states"))));

    let huc8 = r8.and_then(|r| clean_opt_str(get_ci(r, "huc8")));
    let subbasin_name = r8.and_then(|r| clean_opt_str(get_ci(r, "name")));
    let subbasin_area = r8
        .and_then(|r| val_f64(get_ci(r, "areasqkm")))
        .map(|v| round_n(v, 2));

    let huc6 = r6.and_then(|r| clean_opt_str(get_ci(r, "huc6")));
    let basin_name = r6.and_then(|r| clean_opt_str(get_ci(r, "name")));

    if huc12.is_none()
        && subwatershed_name.is_none()
        && huc8.is_none()
        && subbasin_name.is_none()
        && huc6.is_none()
        && basin_name.is_none()
    {
        return None;
    }

    let hmw_url = huc12.as_deref().and_then(epa_how_is_my_waterway_url);

    Some(json!({
        "checked": true,
        "huc12": huc12,
        "subwatershedName": subwatershed_name,
        "subwatershedAreaSqKm": subwatershed_area,
        "huc8": huc8,
        "subbasinName": subbasin_name,
        "subbasinAreaSqKm": subbasin_area,
        "huc6": huc6,
        "basinName": basin_name,
        "states": states,
        "howIsMyWaterwayUrl": hmw_url,
    }))
}

/// Parses USGS Ground Water Atlas Principal Aquifers polygon attributes.
///
/// Strictly treats `AQ_CODE == 999` or `"Other rocks"` as `mapped: false` (never presents
/// `"Other rocks"` as a real principal aquifer name).
pub fn parse_usgs_aquifer(rows: &[Value]) -> Value {
    for row in rows {
        let aq_code = val_f64(get_ci(row, "AQ_CODE")).map(|v| v.round() as i64);
        let aq_name = clean_opt_str(get_ci(row, "AQ_NAME"));
        let rock_name = clean_opt_str(get_ci(row, "ROCK_NAME"));
        let is_unmapped_code = aq_code == Some(999);
        let is_unmapped_name = aq_name
            .as_deref()
            .map(|n| {
                let low = n.to_ascii_lowercase();
                low == "other rocks" || low == "none" || low == "unclassified"
            })
            .unwrap_or(true);
        if !is_unmapped_code && !is_unmapped_name {
            return json!({
                "checked": true,
                "mapped": true,
                "name": aq_name,
                "rockType": rock_name,
                "aqCode": aq_code,
                "statusLabel": "Mapped USGS Principal Aquifer",
            });
        }
    }
    let aq_code = rows
        .first()
        .and_then(|r| val_f64(get_ci(r, "AQ_CODE")))
        .map(|v| v.round() as i64);
    json!({
        "checked": true,
        "mapped": false,
        "name": Value::Null,
        "rockType": Value::Null,
        "aqCode": aq_code,
        "statusLabel": "Unknown (outside mapped USGS principal aquifers)",
    })
}

async fn fetch_upstream_wholesaler_detail(
    http: &HttpClient,
    envirofacts_base_url: &str,
    seller_pwsid: &str,
    fallback_name: &str,
    relationship: &str,
) -> Option<Value> {
    let clean_id = seller_pwsid.trim();
    if clean_id.is_empty() {
        return None;
    }
    let enc_id = urlencoding::encode(clean_id);
    let ws_url = format!("{envirofacts_base_url}/WATER_SYSTEM/PWSID/{enc_id}/JSON");
    let fac_url = format!(
        "{envirofacts_base_url}/WATER_SYSTEM_FACILITY/PWSID/{enc_id}/IS_SOURCE_IND/Y/FACILITY_ACTIVITY_CODE/A/ROWS/0:119/JSON"
    );
    let (ws_res, fac_res) = tokio::join!(
        http.get_json_opts(&ws_url, REQ_TIMEOUT_MS, 1, TTL_7D_SECS, None),
        http.get_json_opts(&fac_url, REQ_TIMEOUT_MS, 1, TTL_7D_SECS, None),
    );

    let ws_row = ws_res
        .ok()
        .and_then(|v| v.as_array().and_then(|a| a.first()).cloned());
    let fac_rows = fac_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    let name = ws_row
        .as_ref()
        .and_then(|w| clean_opt_str(get_ci(w, "pws_name")))
        .unwrap_or_else(|| fallback_name.to_string());
    let psrc_code = ws_row
        .as_ref()
        .and_then(|w| clean_opt_str(get_ci(w, "primary_source_code")))
        .or_else(|| {
            ws_row
                .as_ref()
                .and_then(|w| clean_opt_str(get_ci(w, "gw_sw_code")))
        });
    let psrc_label = map_primary_source_code(psrc_code.as_deref()).unwrap_or("Unknown");
    let fac_summary = summarize_source_facilities(&fac_rows, clean_id);

    let named_sources: Vec<Value> = fac_summary
        .named_surface_sources
        .iter()
        .take(10)
        .map(|s| {
            json!({
                "name": s.name,
                "facilityType": s.facility_type,
                "facilityTypeCode": s.facility_type_code,
                "waterType": s.water_type,
                "availability": s.availability,
            })
        })
        .collect();

    let secondary_wholesalers: Vec<Value> = fac_summary
        .wholesale_connections
        .iter()
        .take(4)
        .map(|c| {
            json!({
                "sellerPwsid": c.seller_pwsid,
                "sellerName": c.seller_name,
                "availability": c.availability,
                "connectionCount": c.connection_count,
            })
        })
        .collect();

    Some(json!({
        "pwsid": clean_id,
        "name": name,
        "primarySourceCode": psrc_code,
        "primarySourceLabel": psrc_label,
        "relationship": relationship,
        "echoUrl": echo_sdwis_url(clean_id),
        "wellsCount": fac_summary.wells_count,
        "namedSources": named_sources,
        "secondaryWholesalers": secondary_wholesalers,
    }))
}

pub async fn fetch_water_origin(
    http: &HttpClient,
    lat: f64,
    lon: f64,
    state: &str,
) -> Result<Option<Value>> {
    fetch_water_origin_with_endpoints(http, &WaterOriginEndpoints::default(), lat, lon, state).await
}

pub async fn fetch_water_origin_with_endpoints(
    http: &HttpClient,
    eps: &WaterOriginEndpoints,
    lat: f64,
    lon: f64,
    state: &str,
) -> Result<Option<Value>> {
    if !lat.is_finite() || !lon.is_finite() || lat.abs() > 90.0 || lon.abs() > 180.0 {
        return Ok(None);
    }
    let is_ca = state.trim().eq_ignore_ascii_case("CA");

    // Wave 1: Spatial boundary lookups (CA SABL + EPA SAB), USGS WBD (HUC-12/8/6), and USGS Principal Aquifers in parallel.
    let ca_fut = async {
        if !is_ca {
            return None;
        }
        Some(
            http.arcgis_point_query(
                &eps.ca_sabl_url,
                lat,
                lon,
                CA_SABL_OUT_FIELDS,
                &[],
                REQ_TIMEOUT_MS,
            )
            .await,
        )
    };
    let epa_fut = http.arcgis_point_query(
        &eps.epa_sab_url,
        lat,
        lon,
        EPA_SAB_OUT_FIELDS,
        &[],
        REQ_TIMEOUT_MS,
    );
    let huc12_fut = http.arcgis_point_query(
        &eps.usgs_wbd_huc12_url,
        lat,
        lon,
        "huc12,name,areasqkm,hutype,states",
        &[],
        REQ_TIMEOUT_MS,
    );
    let huc8_fut = http.arcgis_point_query(
        &eps.usgs_wbd_huc8_url,
        lat,
        lon,
        "huc8,name,areasqkm,states",
        &[],
        REQ_TIMEOUT_MS,
    );
    let huc6_fut = http.arcgis_point_query(
        &eps.usgs_wbd_huc6_url,
        lat,
        lon,
        "huc6,name",
        &[],
        REQ_TIMEOUT_MS,
    );
    let aq_fut = http.arcgis_point_query(
        &eps.usgs_aquifers_url,
        lat,
        lon,
        "AQ_NAME,AQ_CODE,ROCK_NAME,ROCK_TYPE",
        &[],
        REQ_TIMEOUT_MS,
    );

    let (ca_res, epa_res, huc12_res, huc8_res, huc6_res, aq_res) =
        tokio::join!(ca_fut, epa_fut, huc12_fut, huc8_fut, huc6_fut, aq_fut);

    let ca_ok = ca_res.as_ref().map(|r| r.is_ok()).unwrap_or(false);
    let epa_ok = epa_res.is_ok();
    let boundary_checked = if is_ca { ca_ok || epa_ok } else { epa_ok };

    let ca_rows = ca_res.as_ref().and_then(|r| r.as_ref().ok()).map(Vec::as_slice);
    let epa_rows = epa_res.as_ref().ok().map(Vec::as_slice);
    let huc12_rows = huc12_res.as_ref().ok().map(Vec::as_slice);
    let huc8_rows = huc8_res.as_ref().ok().map(Vec::as_slice);
    let huc6_rows = huc6_res.as_ref().ok().map(Vec::as_slice);
    let aq_rows = aq_res.as_ref().ok().map(Vec::as_slice);

    let watershed_opt = parse_usgs_watershed(huc12_rows, huc8_rows, huc6_rows);
    let aquifer_opt = aq_rows.map(parse_usgs_aquifer);

    // If every single upstream service failed to respond, return None (never fabricate!).
    if !boundary_checked && watershed_opt.is_none() && aquifer_opt.is_none() {
        return Ok(None);
    }

    let mut sources: Vec<Value> = Vec::new();
    let mut push_source = |name: &str, url: &str| {
        if !sources
            .iter()
            .any(|s| s.get("url").and_then(Value::as_str) == Some(url))
        {
            sources.push(json!({ "name": name, "url": url }));
        }
    };

    if ca_ok {
        push_source(
            "CA State Water Resources Control Board — Drinking Water System Area Boundaries",
            &eps.ca_sabl_url,
        );
    }
    if epa_ok {
        push_source(
            "US EPA SDWIS — Community Water System Service Area Boundaries",
            &eps.epa_sab_url,
        );
    }
    if let Some(ref ws) = watershed_opt {
        let w_url = ws
            .get("howIsMyWaterwayUrl")
            .and_then(Value::as_str)
            .unwrap_or("https://www.usgs.gov/national-hydrography/watershed-boundary-dataset");
        push_source(
            "USGS National Map — Watershed Boundary Dataset (WBD)",
            w_url,
        );
    }
    if aquifer_opt.is_some() {
        push_source(
            "USGS Ground Water Atlas — Principal Aquifers of the United States",
            "https://www.usgs.gov/mission-areas/water-resources/science/principal-aquifers-united-states",
        );
    }

    let resolved = resolve_boundary_systems(ca_rows, epa_rows);
    let mut provenance_notes: Vec<String> = Vec::new();

    // Wave 2: If a retail community water system matched, fetch its EPA Envirofacts WATER_SYSTEM
    // and active WATER_SYSTEM_FACILITY inventory concurrently.
    let mut supplier_json = Value::Null;
    let mut direct_sources_json = Value::Null;
    let mut upstream_wholesalers: Vec<Value> = Vec::new();
    let mut primary_source_code: Option<String> = None;
    let mut primary_source_label: String = "Unknown".to_string();
    let mut source_mix_summary: Option<String> = None;
    let mut supply_chain_summary: Option<String> = None;
    let mut reference_url: String = watershed_opt
        .as_ref()
        .and_then(|w| w.get("howIsMyWaterwayUrl").and_then(Value::as_str))
        .map(String::from)
        .unwrap_or_else(|| WATER_ORIGIN_HOMEPAGE_URL.to_string());

    let supplier_status: &'static str;

    if let Some(retail) = resolved.primary_retail {
        supplier_status = "matched";
        let pwsid = retail.pwsid.clone();
        let enc_id = urlencoding::encode(&pwsid);
        let ws_url = format!("{}/WATER_SYSTEM/PWSID/{enc_id}/JSON", eps.envirofacts_base_url);
        let fac_url = format!(
            "{}/WATER_SYSTEM_FACILITY/PWSID/{enc_id}/IS_SOURCE_IND/Y/FACILITY_ACTIVITY_CODE/A/ROWS/0:299/JSON",
            eps.envirofacts_base_url
        );
        let echo_url = echo_sdwis_url(&pwsid);
        reference_url = echo_url.clone();

        let (ws_res, fac_res) = tokio::join!(
            http.get_json_opts(&ws_url, REQ_TIMEOUT_MS, 1, TTL_7D_SECS, None),
            http.get_json_opts(&fac_url, REQ_TIMEOUT_MS, 1, TTL_7D_SECS, None),
        );

        let ws_row = ws_res
            .ok()
            .and_then(|v| v.as_array().and_then(|a| a.first()).cloned());
        if ws_row.is_some() {
            push_source(
                "US EPA Envirofacts — SDWIS Water System Profile",
                &echo_url,
            );
        }

        let fac_rows_opt = fac_res.ok().and_then(|v| v.as_array().cloned());
        if fac_rows_opt.is_some() {
            push_source(
                "US EPA Envirofacts — SDWIS Active Source Facilities",
                &fac_url,
            );
        }

        let pws_name = retail
            .name
            .clone()
            .or_else(|| {
                ws_row
                    .as_ref()
                    .and_then(|w| clean_opt_str(get_ci(w, "pws_name")))
            })
            .unwrap_or_else(|| pwsid.clone());

        // Prefer `primary_source_code` over `gw_sw_code` so purchased water (`SWP`, `GWP`, `GUP`) is preserved!
        let raw_psrc = ws_row
            .as_ref()
            .and_then(|w| clean_opt_str(get_ci(w, "primary_source_code")))
            .or_else(|| {
                ws_row
                    .as_ref()
                    .and_then(|w| clean_opt_str(get_ci(w, "gw_sw_code")))
            });
        if let Some(code) = raw_psrc {
            let up_code = code.to_ascii_uppercase();
            if let Some(lbl) = map_primary_source_code(Some(&up_code)) {
                primary_source_code = Some(up_code);
                primary_source_label = lbl.to_string();
            } else {
                primary_source_code = Some(up_code);
            }
        }

        let owner_type = ws_row
            .as_ref()
            .and_then(|w| clean_opt_str(get_ci(w, "owner_type_code")))
            .and_then(|c| map_owner_type_code(Some(&c)).map(String::from))
            .or_else(|| retail.owner.clone());

        let system_type = ws_row
            .as_ref()
            .and_then(|w| clean_opt_str(get_ci(w, "pws_type_code")))
            .map(|c| match c.to_ascii_uppercase().as_str() {
                "CWS" => "Community Water System".to_string(),
                "NTNCWS" => "Non-Transient Non-Community Water System".to_string(),
                "TNCWS" => "Transient Non-Community Water System".to_string(),
                other => other.to_string(),
            })
            .or_else(|| retail.classification.clone());

        let pop_served = retail.population.or_else(|| {
            ws_row
                .as_ref()
                .and_then(|w| val_f64(get_ci(w, "population_served_count")))
                .map(|v| v.round() as i64)
        });
        let connections = retail.service_connections.or_else(|| {
            ws_row
                .as_ref()
                .and_then(|w| val_f64(get_ci(w, "service_connections_count")))
                .map(|v| v.round() as i64)
        });
        let primacy_agency = ws_row
            .as_ref()
            .and_then(|w| clean_opt_str(get_ci(w, "primacy_agency_code")));
        let city_name = ws_row
            .as_ref()
            .and_then(|w| clean_opt_str(get_ci(w, "city_name")));
        let state_code = ws_row
            .as_ref()
            .and_then(|w| clean_opt_str(get_ci(w, "state_code")));
        let swp_code = ws_row
            .as_ref()
            .and_then(|w| clean_opt_str(get_ci(w, "source_water_protection_code")));

        supplier_json = json!({
            "pwsid": pwsid,
            "name": pws_name,
            "systemType": system_type,
            "ownerType": owner_type,
            "populationServed": pop_served,
            "serviceConnections": connections,
            "primacyAgency": primacy_agency,
            "city": city_name,
            "state": state_code,
            "boundarySource": retail.boundary_source,
            "boundaryVerified": retail.boundary_verified,
            "sourceWaterProtection": swp_code,
            "echoUrl": echo_url,
        });

        // Wave 3: Summarize active source facilities & trace up to 2 permanent/seasonal upstream wholesalers.
        let mut upstream_targets: Vec<(String, String, String)> = Vec::new();
        let mut seen_upstream: HashSet<String> = HashSet::new();
        seen_upstream.insert(pwsid.to_ascii_uppercase());

        if let Some(fac_rows) = fac_rows_opt {
            let fac_summary = summarize_source_facilities(&fac_rows, &pwsid);
            source_mix_summary = fac_summary.derive_source_mix_summary();
            direct_sources_json = fac_summary.to_json();

            for conn in &fac_summary.wholesale_connections {
                // Only trace Permanent (`P`) or Seasonal (`S`) wholesale connections automatically
                // (emergency interties are still listed under `directSources.wholesaleConnections`).
                if matches!(conn.availability_code.as_str(), "P" | "S")
                    && seen_upstream.insert(conn.seller_pwsid.to_ascii_uppercase())
                {
                    let rel = if conn.availability_code == "P" {
                        "Permanent Wholesale Supplier"
                    } else {
                        "Seasonal Wholesale Supplier"
                    };
                    upstream_targets.push((
                        conn.seller_pwsid.clone(),
                        conn.seller_name.clone(),
                        rel.to_string(),
                    ));
                    if upstream_targets.len() >= MAX_UPSTREAM_WHOLESALERS {
                        break;
                    }
                }
            }
        }

        // If the boundary service also reported an overlapping wholesale district not yet traced,
        // include it cleanly (up to MAX_UPSTREAM_WHOLESALERS) labeled as boundary wholesaler.
        if upstream_targets.len() < MAX_UPSTREAM_WHOLESALERS {
            for wh in &resolved.overlapping_wholesalers {
                if seen_upstream.insert(wh.pwsid.to_ascii_uppercase()) {
                    upstream_targets.push((
                        wh.pwsid.clone(),
                        wh.name.clone().unwrap_or_else(|| wh.pwsid.clone()),
                        "Overlapping Wholesale District (boundary)".to_string(),
                    ));
                    if upstream_targets.len() >= MAX_UPSTREAM_WHOLESALERS {
                        break;
                    }
                }
            }
        }

        if !upstream_targets.is_empty() {
            let mut futs = Vec::with_capacity(upstream_targets.len());
            for (sid, sname, rel) in &upstream_targets {
                futs.push(fetch_upstream_wholesaler_detail(
                    http,
                    &eps.envirofacts_base_url,
                    sid,
                    sname,
                    rel,
                ));
            }
            let results = futures::future::join_all(futs).await;
            for item in results.into_iter().flatten() {
                upstream_wholesalers.push(item);
            }
        }

        let mut summary_parts = vec![format!("{pws_name} ({pwsid})")];
        if primary_source_label != "Unknown" {
            summary_parts.push(primary_source_label.clone());
        } else {
            summary_parts.push("Primary source: Unknown".to_string());
        }
        if let Some(ref mix) = source_mix_summary {
            summary_parts.push(mix.clone());
        }
        if let Some(first_up) = upstream_wholesalers.first() {
            if let Some(up_name) = first_up.get("name").and_then(Value::as_str) {
                summary_parts.push(format!("Wholesale: {up_name}"));
            }
        }
        supply_chain_summary = Some(summary_parts.join(" · "));

        if primary_source_label == "Unknown" {
            provenance_notes.push(
                "Retail water system boundary matched in EPA/state GIS, but EPA Envirofacts SDWIS did not return a concrete primary source classification — reported as Unknown."
                    .to_string(),
            );
        } else {
            provenance_notes.push(
                "Retail supplier, primary source classification, and active source facilities come directly from US EPA SDWIS / Envirofacts (exact household blend can vary seasonally across system zones; confirm with the utility's annual Consumer Confidence Report)."
                    .to_string(),
            );
        }
    } else if !boundary_checked {
        supplier_status = "lookup_unavailable";
        provenance_notes.push(
            "Public water-system boundary lookup did not respond; drinking water supplier and source are reported as Unknown."
                .to_string(),
        );
    } else if !resolved.overlapping_wholesalers.is_empty() {
        supplier_status = "wholesale_only";
        provenance_notes.push(
            "Only a wholesale water district boundary overlaps this parcel with no mapped retail community water system; retail drinking water supplier and source are reported as Unknown (verify with seller or local water district)."
                .to_string(),
        );
        for wh in resolved
            .overlapping_wholesalers
            .iter()
            .take(MAX_UPSTREAM_WHOLESALERS)
        {
            upstream_wholesalers.push(json!({
                "pwsid": wh.pwsid,
                "name": wh.name.clone().unwrap_or_else(|| wh.pwsid.clone()),
                "primarySourceCode": Value::Null,
                "primarySourceLabel": "Unknown",
                "relationship": "Overlapping Wholesale District (boundary)",
                "echoUrl": echo_sdwis_url(&wh.pwsid),
                "wellsCount": 0,
                "namedSources": [],
                "secondaryWholesalers": [],
            }));
        }
    } else {
        supplier_status = "no_public_boundary";
        provenance_notes.push(
            "No mapped public community water system boundary covers this parcel in US EPA SDWIS / state GIS; drinking water origin is Unknown (the property may rely on a private well or unmapped small water system — verify via seller disclosure or county well records)."
                .to_string(),
        );
    }

    let has_supplier_source = supplier_status == "matched" && primary_source_label != "Unknown";
    let has_geo_hydro = watershed_opt.is_some()
        || aquifer_opt
            .as_ref()
            .and_then(|a| a.get("mapped").and_then(Value::as_bool))
            .unwrap_or(false);
    let origin_status = if has_supplier_source {
        "verified"
    } else if supplier_status == "matched" || has_geo_hydro {
        "partial"
    } else {
        "unknown"
    };

    Ok(Some(json!({
        "extensionId": WATER_ORIGIN_EXT_ID,
        "fetchedAt": now_iso(),
        "checked": true,
        "originStatus": origin_status,
        "supplierStatus": supplier_status,
        "primarySourceCode": primary_source_code,
        "primarySourceLabel": primary_source_label,
        "sourceMixSummary": source_mix_summary,
        "supplyChainSummary": supply_chain_summary,
        "supplier": supplier_json,
        "directSources": direct_sources_json,
        "upstreamWholesalers": upstream_wholesalers,
        "watershed": watershed_opt.unwrap_or(Value::Null),
        "aquifer": aquifer_opt.unwrap_or(Value::Null),
        "provenanceNotes": provenance_notes,
        "referenceUrl": reference_url,
        "sources": sources,
    })))
}

/// Queries `water_origin` through `ExtensionHub::global()` (geohash6 shared cache, rate limiting,
/// and admin enablement). Returns `None` cleanly when disabled, offline, or non-US.
pub async fn fetch_water_origin_via_hub(
    http: &HttpClient,
    env: &EnvConfig,
    lat: f64,
    lon: f64,
    geo: &Value,
) -> Option<Value> {
    if http.is_offline_external_blocked() {
        return None;
    }
    let query = ExtensionQueryProto {
        address: geo
            .get("matched")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        city: geo
            .get("city")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        state: geo
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        zip: geo
            .get("zip")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        county_fips: geo
            .get("countyFips")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        lat: Some(lat),
        lon: Some(lon),
        ..Default::default()
    };
    let hub = crate::extensions::ExtensionHub::global();
    let envs = match hub
        .execute_enabled_extension(WATER_ORIGIN_EXT_ID, &query, http, env)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "water_origin: extension fetch unavailable");
            return None;
        }
    };
    for env_msg in envs {
        if env_msg.extension_id != WATER_ORIGIN_EXT_ID {
            continue;
        }
        if let Some(Payload::RawJson(raw)) = env_msg.payload {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                return Some(val);
            }
        }
    }
    None
}

/// Native `ExtensionHub` adapter for `water_origin`.
pub struct WaterOriginAdapter;

impl DataExtensionAdapter for WaterOriginAdapter {
    fn manifest(&self) -> ExtensionManifestProto {
        ExtensionManifestProto {
            extension_id: WATER_ORIGIN_EXT_ID.to_string(),
            name: "Drinking Water Origin, Supply Sources, Watershed & Principal Aquifer".to_string(),
            version: "1.0.0".to_string(),
            description: "Keyless US EPA SDWIS / CA SWRCB community water system boundaries, EPA Envirofacts active source facilities (surface intakes, reservoirs, groundwater wells, springs, and upstream wholesale supply chain tracing), USGS Watershed Boundary Dataset (HUC-12/HUC-8/HUC-6), and USGS Principal Aquifers lookup. Strictly reports Unknown whenever concrete public-source provenance is absent."
                .to_string(),
            domain: CapabilityDomain::DomainNaturalHazards as i32,
            additional_domains: vec![
                CapabilityDomain::DomainNaturalHazards as i32,
                CapabilityDomain::DomainEnvironmental as i32,
            ],
            driver: DriverKind::DriverNativeAdapter as i32,
            geo_scope: Some(GeoScopeProto {
                country: "US".to_string(),
                nationwide: true,
                ..Default::default()
            }),
            auth: Some(AuthSpecProto {
                auth_type: "none".to_string(),
                ..Default::default()
            }),
            rate_limit: Some(RateLimitSpecProto {
                requests_per_second: 4,
                burst: 8,
                timeout_ms: 10_000,
                max_retries: 1,
            }),
            cache_ttl_secs: WATER_ORIGIN_CACHE_TTL_SECS,
            priority: 218,
            enabled: true,
            builtin: true,
            tier: ExtensionTier::Basic as i32,
            license_class: LicenseClass::PublicOpenData as i32,
            execution_mode: ExecutionMode::Eager as i32,
            enabled_by_default: Some(true),
            proto_message_type: "openestate.extension.v1.HazardSummaryProto".to_string(),
            openapi_spec_file: None,
            homepage_url: Some(WATER_ORIGIN_HOMEPAGE_URL.to_string()),
            documentation_url: Some(WATER_ORIGIN_DOCS_URL.to_string()),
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
                scope: ShareScope::Geohash6 as i32,
                ttl_secs: WATER_ORIGIN_CACHE_TTL_SECS,
                stale_while_revalidate_secs: 86_400,
                background_refresh: false,
                key_fields: Vec::new(),
            }),
            source_attribution: Some(ManifestSourceAttributionProto {
                name: WATER_ORIGIN_SOURCE_NAME.to_string(),
                url: WATER_ORIGIN_HOMEPAGE_URL.to_string(),
                reference_url_template:
                    "https://echo.epa.gov/detailed-facility-report?fid={{pwsid}}&sys=SDWIS"
                        .to_string(),
                schedule_or_version: None,
                notes: Some(
                    "Resolves retail & upstream wholesale public water system source facilities, USGS HUC-12/8/6 watershed, and USGS Principal Aquifer; reports Unknown whenever no concrete public source is found."
                        .to_string(),
                ),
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
            if http.is_offline_external_blocked() {
                return Ok(Vec::new());
            }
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
            let Some(wo_val) = fetch_water_origin(http, lat, lon, &query.state).await? else {
                return Ok(Vec::new());
            };
            let latency_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
            let fetched_at = wo_val
                .get("fetchedAt")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(now_iso);
            let ref_url = wo_val
                .get("referenceUrl")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| WATER_ORIGIN_HOMEPAGE_URL.to_string());

            Ok(vec![ExtensionEnvelopeProto {
                extension_id: WATER_ORIGIN_EXT_ID.to_string(),
                domain: CapabilityDomain::DomainNaturalHazards as i32,
                priority: 218,
                geo_specificity: 500,
                attribution: Some(SourceAttributionProto {
                    extension_id: WATER_ORIGIN_EXT_ID.to_string(),
                    source_name: WATER_ORIGIN_SOURCE_NAME.to_string(),
                    source_url: ref_url,
                    provenance_tier: ProvenanceTier::ProvenanceLiveVerified as i32,
                    fetched_at_rfc3339: fetched_at,
                    schedule_or_version: Some("1.0.0".to_string()),
                    notes: None,
                }),
                latency_ms,
                cached: false,
                payload: Some(Payload::RawJson(serde_json::to_string(&wo_val)?)),
            }])
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn offline_and_non_us_queries_return_empty_without_fabricating_water_origin() {
        let http = HttpClient::offline_loopback_only(None);
        let env = EnvConfig::from_map(HashMap::new());
        let adapter = WaterOriginAdapter;

        let us_q = ExtensionQueryProto {
            lat: Some(37.2821),
            lon: Some(-121.9618),
            state: "CA".to_string(),
            ..Default::default()
        };
        let envs = adapter.execute_async(&us_q, &http, &env).await.unwrap();
        assert!(
            envs.is_empty(),
            "offline mode must never fabricate water origin data"
        );

        let mut ca_country_q = us_q.clone();
        ca_country_q
            .extra_params
            .insert("country".to_string(), "CA".to_string());
        let ca_envs = adapter
            .execute_async(&ca_country_q, &http, &env)
            .await
            .unwrap();
        assert!(
            ca_envs.is_empty(),
            "non-US country must return empty envelopes"
        );

        let no_coord_q = ExtensionQueryProto {
            state: "CA".to_string(),
            ..Default::default()
        };
        assert!(adapter
            .execute_async(&no_coord_q, &http, &env)
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn sdwis_code_mappings_handle_all_canonical_codes_and_whitespace() {
        assert_eq!(map_primary_source_code(Some("SW")), Some("Surface Water"));
        assert_eq!(
            map_primary_source_code(Some("SWP")),
            Some("Purchased Surface Water")
        );
        assert_eq!(map_primary_source_code(Some("GW")), Some("Groundwater"));
        assert_eq!(
            map_primary_source_code(Some("GWP")),
            Some("Purchased Groundwater")
        );
        assert_eq!(
            map_primary_source_code(Some("GU")),
            Some("Groundwater Under Direct Influence of Surface Water (GUDI)")
        );
        assert_eq!(
            map_primary_source_code(Some("GUP")),
            Some("Purchased Groundwater Under Direct Influence of Surface Water")
        );
        assert_eq!(map_primary_source_code(Some("  ")), None);
        assert_eq!(map_primary_source_code(Some("ZZ")), None);

        // CA SWRCB SABL returns `"P "` with trailing whitespace
        assert_eq!(
            map_owner_type_code(Some("P ")),
            Some("Private / Investor-Owned")
        );
        assert_eq!(
            map_owner_type_code(Some("L")),
            Some("Local Government / Municipal")
        );
        assert_eq!(map_facility_type_code(Some("IN")), Some("Surface Water Intake"));
        assert_eq!(map_facility_type_code(Some("RS")), Some("Reservoir"));
        assert_eq!(map_facility_type_code(Some("WL")), Some("Groundwater Well"));
        assert_eq!(
            map_facility_type_code(Some("CC")),
            Some("Wholesale Consecutive Connection")
        );
        assert_eq!(map_availability_code(Some("P")), Some("Permanent"));
        assert_eq!(map_availability_code(Some("E")), Some("Emergency / Standby"));
        assert_eq!(map_treatment_or_filtration_code(Some("FIL")), Some("Filtered"));
    }

    #[test]
    fn boundary_resolution_separates_retail_supplier_from_wholesaler_district() {
        let ca_rows = vec![json!({
            "SABL_PWSID": "CA4310011",
            "WATER_SYSTEM_NAME": "SAN JOSE WATER",
            "BOUNDARY_TYPE": "Water Service Area",
            "POPULATION": 1039920,
            "SERVICE_CONNECTIONS": 232926,
            "FEDERAL_CLASSIFICATION": "COMMUNITY",
            "OWNER_TYPE_CODE": "P ",
            "VERIFIED_STATUS": "Not Verified"
        })];
        let epa_rows = vec![
            json!({
                "PWSID": "CA4310027",
                "PWS_Name": "SANTA CLARA VALLEY WATER DISTRICT",
                "Population_Served_Count": 0,
                "Service_Connections_Count": 25,
                "Service_Area_Type": "Wholesaler of Water"
            }),
            json!({
                "PWSID": "CA4310011",
                "PWS_Name": "SAN JOSE WATER",
                "Population_Served_Count": 1039920,
                "Service_Connections_Count": 237130,
                "Service_Area_Type": "Residential Area"
            }),
        ];

        let res = resolve_boundary_systems(Some(&ca_rows), Some(&epa_rows));
        let retail = res.primary_retail.expect("retail supplier matched");
        assert_eq!(retail.pwsid, "CA4310011");
        assert_eq!(retail.name.as_deref(), Some("SAN JOSE WATER"));
        assert_eq!(retail.owner.as_deref(), Some("Private / Investor-Owned"));
        assert_eq!(retail.boundary_source, "CA SWRCB / US EPA SDWIS");
        assert_eq!(res.overlapping_wholesalers.len(), 1);
        assert_eq!(res.overlapping_wholesalers[0].pwsid, "CA4310027");

        // Wholesale-only overlap must NOT be promoted to retail supplier
        let wh_only = resolve_boundary_systems(None, Some(&epa_rows[0..1]));
        assert!(wh_only.primary_retail.is_none());
        assert_eq!(wh_only.overlapping_wholesalers.len(), 1);
    }

    #[test]
    fn facility_summary_extracts_intakes_wells_and_wholesale_sellers_and_skips_destroyed() {
        let rows = vec![
            json!({
                "facility_name": "SARATOGA WTP - COMBINED INFLUENT",
                "facility_type_code": "IN",
                "water_type_code": "SW",
                "availability_code": "S",
                "facility_activity_code": "A",
                "is_source_ind": "Y",
                "is_source_treated_ind": "Y"
            }),
            json!({
                "facility_name": "SCVWD - CAMPBELL CONNECTION",
                "facility_type_code": "CC",
                "water_type_code": "SW",
                "availability_code": "P",
                "facility_activity_code": "A",
                "is_source_ind": "Y",
                "seller_pwsid": "CA4310027",
                "seller_pws_name": "SANTA CLARA VALLEY WATER DISTRICT",
                "seller_treatment_code": "F"
            }),
            json!({
                "facility_name": "SCVWD - HAMILTON CONNECTION - DESTROYED",
                "facility_type_code": "IN",
                "water_type_code": "SW",
                "availability_code": "P",
                "facility_activity_code": "A",
                "is_source_ind": "Y"
            }),
            json!({
                "facility_name": "CAMPBELL WELL 02",
                "facility_type_code": "WL",
                "water_type_code": "GW",
                "availability_code": "P",
                "facility_activity_code": "A",
                "is_source_ind": "Y"
            }),
            json!({
                "facility_name": "WILLOW GLEN WAY WELL 04-STANDBY",
                "facility_type_code": "WL",
                "water_type_code": "GW",
                "availability_code": "E",
                "facility_activity_code": "A",
                "is_source_ind": "Y"
            }),
        ];

        let summary = summarize_source_facilities(&rows, "CA4310011");
        assert_eq!(summary.total_active_sources, 5);
        assert_eq!(summary.named_surface_sources.len(), 1);
        assert_eq!(
            summary.named_surface_sources[0].name,
            "SARATOGA WTP - COMBINED INFLUENT"
        );
        assert_eq!(summary.permanent_wells_count, 1);
        assert_eq!(summary.standby_wells_count, 1);
        assert_eq!(summary.wholesale_connections.len(), 1);
        assert_eq!(summary.wholesale_connections[0].seller_pwsid, "CA4310027");
        assert_eq!(
            summary.wholesale_connections[0].seller_treatment.as_deref(),
            Some("Filtered")
        );
        let mix = summary.derive_source_mix_summary().expect("mix summary");
        assert!(mix.contains("direct surface water"));
        assert!(mix.contains("purchased wholesale water"));
        assert!(mix.contains("active groundwater wells"));
    }

    #[test]
    fn aquifer_parser_rejects_other_rocks_and_accepts_real_principal_aquifers() {
        let coastal = parse_usgs_aquifer(&[json!({
            "AQ_NAME": "California Coastal Basin aquifers",
            "AQ_CODE": 103,
            "ROCK_NAME": "Unconsolidated sand and gravel aquifers",
            "ROCK_TYPE": 100
        })]);
        assert_eq!(coastal.get("mapped").and_then(Value::as_bool), Some(true));
        assert_eq!(
            coastal.get("name").and_then(Value::as_str),
            Some("California Coastal Basin aquifers")
        );

        let other_rocks = parse_usgs_aquifer(&[json!({
            "AQ_NAME": "Other rocks",
            "AQ_CODE": 999,
            "ROCK_NAME": " ",
            "ROCK_TYPE": 999
        })]);
        assert_eq!(
            other_rocks.get("mapped").and_then(Value::as_bool),
            Some(false)
        );
        assert!(other_rocks.get("name").unwrap().is_null());
    }

    #[test]
    fn watershed_parser_builds_huc_hierarchy_and_epa_deep_link() {
        let ws = parse_usgs_watershed(
            Some(&[json!({
                "huc12": "180500030401",
                "name": "San Tomas Aquinas Creek",
                "areasqkm": 58.551,
                "states": "CA"
            })]),
            Some(&[json!({
                "huc8": "18050003",
                "name": "Coyote",
                "areasqkm": 1865.62
            })]),
            Some(&[json!({
                "huc6": "180500",
                "name": "San Francisco Bay"
            })]),
        )
        .expect("watershed parsed");
        assert_eq!(
            ws.get("subwatershedName").and_then(Value::as_str),
            Some("San Tomas Aquinas Creek")
        );
        assert_eq!(
            ws.get("subbasinName").and_then(Value::as_str),
            Some("Coyote")
        );
        assert_eq!(
            ws.get("basinName").and_then(Value::as_str),
            Some("San Francisco Bay")
        );
        assert_eq!(
            ws.get("howIsMyWaterwayUrl").and_then(Value::as_str),
            Some("https://mywaterway.epa.gov/community/180500030401/overview")
        );
    }
}
