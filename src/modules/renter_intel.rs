//! Deterministic Renter Intelligence Engine (`renter_intel`).
//!
//! Synthesizes grounded, zero-mock, zero-PII tenant financial, fair-rent, statutory protection,
//! multi-unit parcel honesty, and habitability/livability intelligence from existing report
//! modules (`facts`, `geo`, `valuation`, `buyerDiligence`, `buyerLivingIntel`, `titleLegalRadar`,
//! `permitsAndCondition`, `hazards`, `environment`, `civic`, `hoaProfile`, `insurance`, `broadband`)
//! combined with optional explicit user rental overrides (`RenterInputOverrides`).
//!
//! Strict Data Honesty Rules:
//! - Never invent asking rent, security deposits, fees, utility costs, rental comps, or broadband/5G
//!   coverage when absent — return `null` / `insufficient_data` / empty arrays instead.
//! - State HO-4 renter's insurance figures are explicitly labeled as regional benchmarks and paired
//!   with flood/earthquake personal-property gap warnings when parcel hazards apply.
//! - Multi-unit apartment parcel guard prevents whole-building assessor sq ft/value/utilities from
//!   being misattributed to an individual apartment unit (e.g., `Apt 4B`).

use crate::ai::pdf::redact_title_pii;
use crate::registry::tenant_laws::{lookup_tenant_protections, TenantProtectionProfile};
use crate::registry::us_geo::{normalize_us_state_abbr, state_abbr_for_fips};
use crate::shared::{round_n, scrub_competitor_brands, unwrap_data, ModuleOutput, SourceItem};
use chrono::Datelike;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;

pub const RENTER_INTEL_DISCLAIMER: &str = "Informational renter cost, market-comp, public-record habitability, and statutory baseline summary ONLY — NOT legal advice, an appraisal, a fair-housing determination, or an insurance quote. Confirm exact rent, mandatory fees, utility billing/RUBS, rent-stabilization coverage, and lease clauses in writing before signing or sending funds.";

/// Optional explicit rental listing/user overrides passed via query params, report `rentalInputs`,
/// or `POST /api/renter-intel/recalc`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RenterInputOverrides {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub asking_rent: Option<f64>,
    #[serde(default)]
    pub deposit: Option<f64>,
    #[serde(default)]
    pub lease_months: Option<u16>,
    #[serde(default)]
    pub pet_rent: Option<f64>,
    #[serde(default)]
    pub parking_fee: Option<f64>,
    #[serde(default)]
    pub other_fees: Option<f64>,
    #[serde(default)]
    pub pet_deposit: Option<f64>,
    #[serde(default)]
    pub admin_app_fees: Option<f64>,
    #[serde(default)]
    pub last_month_required: Option<bool>,
    #[serde(default)]
    pub concession_months_free: Option<f64>,
    #[serde(default)]
    pub included_utilities: Vec<String>,
    #[serde(default)]
    pub unit_sqft: Option<f64>,
    #[serde(default)]
    pub unit_beds: Option<f64>,
    #[serde(default)]
    pub unit_baths: Option<f64>,
}

// ------------------------- Compiled Regexes -------------------------

static RE_UNIT_DESIGNATOR: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:^|[\s,])((?:apt\.?|apartment|unit|ste\.?|suite)\s*#?\s*[a-z0-9][a-z0-9-]{0,11}|#\s*[a-z0-9][a-z0-9-]{0,11})\b",
    )
    .expect("unit designator regex")
});

static RE_HIGHWAY_HASH: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:hwy|highway|route|rte|rt|sr|cr|fm|us|state\s+route)\s*#").expect("hwy regex")
});

static RE_NO_AC: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:no\s+(?:a/?c|air\s+conditioning|central\s+air|cooling)|cooling\s*:\s*none|a/?c\s*:\s*none)\b")
        .expect("no ac regex")
});

static RE_HAS_AC: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:central\s+(?:a/?c|air|cooling)|air\s+conditioning|mini[- ]?split|heat\s+pump|forced\s+air\s+cooling|evaporative\s+cooler)\b")
        .expect("has ac regex")
});

// ------------------------- JSON Helpers -------------------------

fn module_data<'a>(report: &'a Value, key: &str) -> &'a Value {
    report
        .pointer(&format!("/modules/{key}"))
        .map(unwrap_data)
        .filter(|v| v.is_object())
        .or_else(|| report.get(key).map(unwrap_data).filter(|v| v.is_object()))
        .unwrap_or(&Value::Null)
}

fn val_f64(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    if let Some(n) = val.as_f64() {
        return n.is_finite().then_some(n);
    }
    if let Some(i) = val.as_i64() {
        return Some(i as f64);
    }
    if let Some(s) = val.as_str() {
        let clean: String = s
            .trim()
            .replace([',', '$', '%'], "")
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
            .collect();
        if clean.is_empty() || clean == "-" || clean == "." {
            return None;
        }
        return clean.parse::<f64>().ok().filter(|n| n.is_finite());
    }
    None
}

fn val_i64(v: Option<&Value>) -> Option<i64> {
    val_f64(v).map(|n| n.round() as i64)
}

fn val_str<'a>(v: Option<&'a Value>) -> Option<&'a str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn clean_census_city(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let lc = t.to_ascii_lowercase();
    for suffix in [
        " city",
        " town",
        " village",
        " borough",
        " cdp",
        " municipality",
    ] {
        if lc.ends_with(suffix) && t.len() > suffix.len() {
            return t[..t.len() - suffix.len()].trim().to_string();
        }
    }
    t.to_string()
}

fn sanitize_free_text(raw: &str) -> String {
    let scrubbed = scrub_competitor_brands(raw);
    redact_title_pii(&scrubbed).masked_text.trim().to_string()
}

fn push_unique_sanitized(list: &mut Vec<String>, seen: &mut HashSet<String>, msg: String) {
    let clean = sanitize_free_text(&msg);
    if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
        list.push(clean);
    }
}

fn positive_opt(v: Option<f64>) -> Option<f64> {
    v.filter(|&x| x.is_finite() && x > 0.0)
}

fn non_negative_opt(v: Option<f64>) -> Option<f64> {
    v.filter(|&x| x.is_finite() && x >= 0.0)
}

fn canonicalize_utility_token(raw: &str) -> Vec<&'static str> {
    let k = raw
        .trim()
        .to_ascii_lowercase()
        .replace(['-', ' '], "_");
    match k.as_str() {
        "electric" | "electricity" | "power" => vec!["electric"],
        "gas" | "natural_gas" | "heat" | "heating" => vec!["gas"],
        "water" => vec!["water"],
        "sewer" | "wastewater" | "sanitary_sewer" => vec!["sewer"],
        "trash" | "garbage" | "waste" | "recycling" | "refuse" => vec!["trash"],
        "internet" | "wifi" | "wi_fi" | "broadband" | "fiber" | "cable" => vec!["internet"],
        "water_sewer_trash" | "wst" | "water_trash" => {
            vec!["water", "sewer", "trash", "water_sewer_trash"]
        }
        _ => Vec::new(),
    }
}

fn normalize_included_utilities(list: &[String]) -> (Vec<String>, HashSet<&'static str>) {
    let mut set: HashSet<&'static str> = HashSet::new();
    let mut ordered: Vec<String> = Vec::new();
    for raw in list {
        for tok in canonicalize_utility_token(raw) {
            if set.insert(tok) && tok != "water_sewer_trash" {
                ordered.push(tok.to_string());
            }
        }
    }
    (ordered, set)
}

/// State-indexed HO-4 renter's insurance monthly benchmark (~$14–$36/mo for ~$30k Coverage C /
/// $100k liability). Clearly surfaced as an informational benchmark, never a bindable quote.
pub fn state_ho4_monthly_benchmark(state: &str) -> (f64, &'static str) {
    match state.trim().to_ascii_uppercase().as_str() {
        "LA" => (32.0, "LA HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "MS" => (30.0, "MS HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "OK" => (28.0, "OK HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "FL" => (27.0, "FL HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "TX" => (26.0, "TX HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "AL" | "AR" | "GA" => (24.0, "Southeast HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "SC" | "KS" => (23.0, "Regional HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "MO" | "TN" | "RI" => (22.0, "Regional HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "CA" => (21.0, "CA HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "NY" => (21.0, "NY HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "CO" | "MI" | "NJ" | "CT" => (20.0, "Regional HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "DC" | "IL" | "NV" | "AZ" | "MA" | "MD" | "NM" | "KY" => {
            (19.0, "Regional HO-4 State Benchmark (~$30k contents / $100k liability)")
        }
        "PA" | "NC" | "OH" | "VA" | "IN" | "NE" | "DE" | "HI" | "AK" => {
            (18.0, "Regional HO-4 State Benchmark (~$30k contents / $100k liability)")
        }
        "WA" | "WV" => (17.0, "Regional HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "OR" | "MN" => (16.0, "Regional HO-4 State Benchmark (~$30k contents / $100k liability)"),
        "WI" | "UT" | "IA" | "ID" | "MT" | "NH" | "ME" | "VT" => {
            (15.0, "Regional HO-4 State Benchmark (~$30k contents / $100k liability)")
        }
        "ND" | "SD" | "WY" => (14.0, "Northern Plains HO-4 State Benchmark (~$30k contents / $100k liability)"),
        _ => (19.0, "US National HO-4 Benchmark (~$30k contents / $100k liability)"),
    }
}

fn percentile_sorted(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    if sorted.len() == 1 {
        return Some(sorted[0]);
    }
    let idx = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    if lo == hi {
        Some(sorted[lo])
    } else {
        let frac = idx - lo as f64;
        Some(sorted[lo] + (sorted[hi] - sorted[lo]) * frac)
    }
}

fn extract_nri_score(hazards: &Value, code: &str) -> Option<f64> {
    if let Some(arr) = hazards.pointer("/nri/topHazards").and_then(Value::as_array) {
        for item in arr {
            if item.get("code").and_then(Value::as_str) == Some(code) {
                if let Some(sc) = val_f64(item.get("score")) {
                    return Some(sc);
                }
            }
        }
    }
    val_f64(hazards.pointer(&format!("/nri/hazards/{code}/score")))
}

fn detect_unit_designator(candidates: &[Option<&str>]) -> (bool, Option<String>) {
    for raw in candidates.iter().flatten() {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        // Strip highway/route numbers like "Highway #1" before scanning for unit `#`
        let cleaned = RE_HIGHWAY_HASH.replace_all(s, "hwy ");
        if let Some(cap) = RE_UNIT_DESIGNATOR.captures(&cleaned) {
            if let Some(m) = cap.get(1) {
                let lbl = m
                    .as_str()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                return (true, Some(lbl));
            }
        }
    }
    (false, None)
}

fn extract_stored_overrides(report: &Value) -> RenterInputOverrides {
    for candidate in [
        report.get("rentalInputs"),
        report.pointer("/meta/rentalInputs"),
        report.pointer("/facts/rentalInputs"),
    ] {
        if let Some(v) = candidate.filter(|v| v.is_object()) {
            if let Ok(parsed) = serde_json::from_value::<RenterInputOverrides>(v.clone()) {
                return parsed;
            }
        }
    }
    RenterInputOverrides::default()
}

fn merge_overrides(
    base: &RenterInputOverrides,
    explicit: Option<&RenterInputOverrides>,
    report: &Value,
    facts: &Value,
) -> RenterInputOverrides {
    if let Some(ov) = explicit {
        let mode = ov.mode.clone().or_else(|| {
            val_str(report.get("mode"))
                .or_else(|| val_str(report.pointer("/meta/mode")))
                .map(String::from)
        });
        return RenterInputOverrides {
            mode,
            asking_rent: positive_opt(ov.asking_rent),
            deposit: non_negative_opt(ov.deposit),
            lease_months: ov.lease_months.filter(|&m| m > 0),
            pet_rent: non_negative_opt(ov.pet_rent),
            parking_fee: non_negative_opt(ov.parking_fee),
            other_fees: non_negative_opt(ov.other_fees),
            pet_deposit: non_negative_opt(ov.pet_deposit),
            admin_app_fees: non_negative_opt(ov.admin_app_fees),
            last_month_required: ov.last_month_required,
            concession_months_free: non_negative_opt(ov.concession_months_free),
            included_utilities: ov.included_utilities.clone(),
            unit_sqft: positive_opt(ov.unit_sqft),
            unit_beds: non_negative_opt(ov.unit_beds),
            unit_baths: non_negative_opt(ov.unit_baths),
        };
    }

    let mode = base.mode.clone().or_else(|| {
        val_str(report.get("mode"))
            .or_else(|| val_str(report.pointer("/meta/mode")))
            .map(String::from)
    });

    // Strict Data Honesty: only read explicit asking rent, NEVER valuation.monthlyRent!
    let asking_rent = positive_opt(base.asking_rent)
        .or_else(|| positive_opt(val_f64(facts.get("askingRent"))))
        .or_else(|| positive_opt(val_f64(facts.pointer("/listing/askingRent"))));

    let deposit = non_negative_opt(base.deposit)
        .or_else(|| non_negative_opt(val_f64(facts.get("securityDeposit"))));

    let lease_months = base.lease_months.filter(|&m| m > 0).or_else(|| {
        val_i64(facts.get("leaseMonths"))
            .filter(|&m| m > 0 && m <= 60)
            .map(|m| m as u16)
    });

    RenterInputOverrides {
        mode,
        asking_rent,
        deposit,
        lease_months,
        pet_rent: non_negative_opt(base.pet_rent),
        parking_fee: non_negative_opt(base.parking_fee),
        other_fees: non_negative_opt(base.other_fees),
        pet_deposit: non_negative_opt(base.pet_deposit),
        admin_app_fees: non_negative_opt(base.admin_app_fees),
        last_month_required: base.last_month_required,
        concession_months_free: non_negative_opt(base.concession_months_free),
        included_utilities: base.included_utilities.clone(),
        unit_sqft: positive_opt(base.unit_sqft),
        unit_beds: non_negative_opt(base.unit_beds),
        unit_baths: non_negative_opt(base.unit_baths),
    }
}

/// Pure synchronous, zero-network deterministic Renter Intelligence builder.
///
/// Consumes existing report modules (`facts`, `geo`, `valuation`, `buyerDiligence`,
/// `buyerLivingIntel`, `titleLegalRadar`, `permitsAndCondition`, `hazards`, `environment`,
/// `civic`, `hoaProfile`, `insurance`, `broadband`) and optional `RenterInputOverrides`,
/// returning a `ModuleOutput` suitable for storing at `report["modules"]["renterIntel"]` or
/// returning from `POST /api/renter-intel/recalc`.
pub fn build_renter_intel_deterministic(
    report: &Value,
    overrides: Option<&RenterInputOverrides>,
) -> ModuleOutput {
    let facts = module_data(report, "facts");
    let geo = module_data(report, "geo");
    let valuation = module_data(report, "valuation");
    let buyer_diligence = module_data(report, "buyerDiligence");
    let buyer_living_intel = module_data(report, "buyerLivingIntel");
    let title_legal_radar = module_data(report, "titleLegalRadar");
    let permits_and_condition = {
        let p = module_data(report, "permitsAndCondition");
        if p.is_object() {
            p
        } else {
            module_data(report, "condition")
        }
    };
    let hazards = module_data(report, "hazards");
    let environment = module_data(report, "environment");
    let civic = module_data(report, "civic");
    let hoa_profile = module_data(report, "hoaProfile");
    let insurance = module_data(report, "insurance");
    let broadband = module_data(report, "broadband");

    let stored_ov = extract_stored_overrides(report);
    let eff = merge_overrides(&stored_ov, overrides, report, facts);

    // Resolve jurisdiction & core property attributes
    let county_fips = val_str(geo.get("countyFips")).unwrap_or("");
    let state_raw = val_str(geo.get("state"))
        .or_else(|| val_str(report.pointer("/meta/state")))
        .or_else(|| val_str(facts.get("state")))
        .or_else(|| val_str(geo.get("stateFips")).and_then(state_abbr_for_fips))
        .or_else(|| state_abbr_for_fips(county_fips))
        .unwrap_or("");
    let state = normalize_us_state_abbr(state_raw)
        .map(String::from)
        .unwrap_or_else(|| state_raw.trim().to_ascii_uppercase());

    let city_raw = val_str(geo.get("city"))
        .or_else(|| val_str(geo.get("place")))
        .or_else(|| val_str(facts.get("city")))
        .or_else(|| val_str(report.pointer("/meta/city")))
        .unwrap_or("");
    let city = clean_census_city(city_raw);

    let now_year = chrono::Utc::now().year();
    let year_built = val_i64(facts.get("yearBuilt"))
        .or_else(|| val_i64(facts.pointer("/buildingRegister/yearBuilt")))
        .or_else(|| val_i64(facts.pointer("/countyRecords/buildingRecord/yearBuilt")))
        .map(|y| y as i32)
        .filter(|&y| y >= 1700 && y <= now_year + 2);

    let property_type = val_str(facts.get("propertyType"))
        .or_else(|| val_str(facts.pointer("/buildingRegister/propertyType")))
        .or_else(|| val_str(facts.pointer("/listing/propertyType")))
        .map(String::from);

    let parcel_sqft = val_f64(facts.get("sqft"))
        .or_else(|| val_f64(facts.get("livingAreaSqft")))
        .or_else(|| val_f64(facts.pointer("/buildingRegister/livingSqft")))
        .or_else(|| val_f64(facts.pointer("/countyRecords/buildingRecord/livingAreaSqft")))
        .filter(|&s| s > 0.0);

    let parcel_units = val_i64(facts.get("units"))
        .or_else(|| val_i64(facts.get("unitCount")))
        .or_else(|| val_i64(facts.get("numberOfUnits")))
        .or_else(|| val_i64(facts.pointer("/buildingRegister/units")))
        .or_else(|| val_i64(facts.pointer("/countyRecords/buildingRecord/units")))
        .filter(|&u| u > 0);

    // -------------------------------------------------------------------------
    // 1. Mode & Normalized Inputs
    // -------------------------------------------------------------------------
    let explicit_rental_mode = eff
        .mode
        .as_deref()
        .map(|m| {
            let l = m.trim().to_ascii_lowercase();
            l == "rental" || l == "renter" || l == "lease"
        })
        .unwrap_or(false);
    let has_any_rental_inputs = eff.asking_rent.is_some()
        || eff.deposit.is_some()
        || eff.pet_rent.is_some()
        || eff.parking_fee.is_some()
        || eff.other_fees.is_some()
        || eff.pet_deposit.is_some()
        || eff.admin_app_fees.is_some()
        || eff.concession_months_free.is_some()
        || eff.last_month_required == Some(true)
        || !eff.included_utilities.is_empty();

    let mode = if explicit_rental_mode || has_any_rental_inputs {
        "rental"
    } else {
        "standard"
    };

    let lease_months: u16 = eff.lease_months.unwrap_or(12).clamp(1, 60);
    let concession_months_free: f64 = eff
        .concession_months_free
        .unwrap_or(0.0)
        .clamp(0.0, (lease_months as f64 - 0.5).max(0.0));
    let (included_utilities_canon, included_util_set) =
        normalize_included_utilities(&eff.included_utilities);

    // -------------------------------------------------------------------------
    // 5. Multi-Unit Parcel Guard (computed early because it governs utility honesty)
    // -------------------------------------------------------------------------
    let addr_candidates = [
        val_str(report.pointer("/meta/address")),
        val_str(report.pointer("/meta/displayAddress")),
        val_str(report.get("address")),
        val_str(geo.get("displayAddress")),
        val_str(geo.get("formatted")),
        val_str(geo.get("street")),
        val_str(facts.get("address")),
        val_str(facts.get("unit")),
    ];
    let (mut has_unit_designator, mut unit_label) = detect_unit_designator(&addr_candidates);
    if !has_unit_designator {
        if let Some(u) = val_str(facts.get("unit")) {
            has_unit_designator = true;
            unit_label = Some(format!("Unit {u}"));
        }
    }

    let ptype_lc = property_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let ptype_looks_multi_building = ptype_lc.contains("apartment")
        || ptype_lc.contains("multifamily")
        || ptype_lc.contains("multi-family")
        || ptype_lc.contains("multi family")
        || ptype_lc.contains("commercial")
        || ptype_lc.contains("mixed-use")
        || ptype_lc.contains("mixed use")
        || ptype_lc.contains("5+")
        || ptype_lc.contains("residential income");

    let is_multi_unit_building_parcel = has_unit_designator
        && (parcel_units.is_some_and(|u| u >= 5)
            || ptype_looks_multi_building
            || parcel_sqft.is_some_and(|s| s > 6_000.0));

    let unit_overrides_applied =
        eff.unit_sqft.is_some() || eff.unit_beds.is_some() || eff.unit_baths.is_some();

    let multi_unit_warning: Option<String> = if is_multi_unit_building_parcel {
        let ulbl = unit_label.as_deref().unwrap_or("this unit");
        let parcel_hint = match (parcel_units, parcel_sqft) {
            (Some(u), Some(s)) => format!(" ({u} units / {:.0} total sq ft)", s),
            (Some(u), None) => format!(" ({u} units)"),
            (None, Some(s)) => format!(" ({:.0} total building sq ft)", s),
            (None, None) => String::new(),
        };
        if unit_overrides_applied {
            Some(format!(
                "County assessor data reflects the entire multi-unit building parcel{parcel_hint} rather than {ulbl}; using your unit-specific overrides for unit sizing and excluding whole-building utility/tax totals."
            ))
        } else {
            Some(format!(
                "County assessor data reflects the entire multi-unit building parcel{parcel_hint}, NOT {ulbl}. Whole-building square footage, assessed value, and utility estimates are not representative of a single apartment — enter your unit's sq ft, beds, and baths directly."
            ))
        }
    } else {
        None
    };

    let multi_unit_guard = json!({
        "hasUnitDesignator": has_unit_designator,
        "unitLabel": unit_label,
        "isMultiUnitBuildingParcel": is_multi_unit_building_parcel,
        "parcelUnits": parcel_units,
        "parcelAssessorSqft": parcel_sqft.map(|s| round_n(s, 0)),
        "parcelPropertyType": property_type,
        "unitOverridesApplied": unit_overrides_applied,
        "warning": multi_unit_warning,
    });

    // -------------------------------------------------------------------------
    // 6. Tenant Protections Registry
    // -------------------------------------------------------------------------
    let tenant_protections: TenantProtectionProfile =
        lookup_tenant_protections(&state, &city, year_built, property_type.as_deref());

    // -------------------------------------------------------------------------
    // 2. Monthly Cost Breakdown (Net-Effective Rent, Utilities, Fees, HO-4)
    // -------------------------------------------------------------------------
    let asking_rent = eff.asking_rent.map(|r| round_n(r, 2));
    let net_effective_rent = asking_rent.map(|r| {
        let paid_months = (lease_months as f64 - concession_months_free).max(0.0);
        round_n(r * paid_months / (lease_months as f64), 2)
    });

    let bd_utils = buyer_diligence
        .pointer("/ongoingCosts/monthlyUtilities")
        .filter(|v| v.is_object())
        .or_else(|| {
            buyer_diligence
                .get("monthlyUtilities")
                .filter(|v| v.is_object())
        })
        .unwrap_or(&Value::Null);

    let est_internet = val_f64(
        buyer_diligence.pointer("/connectivity/broadbandCatalog/estMonthlyInternetUsd"),
    )
    .or_else(|| val_f64(broadband.get("estMonthlyInternetUsd")))
    .or_else(|| val_f64(broadband.pointer("/broadbandCatalog/estMonthlyInternetUsd")))
    .filter(|&v| v > 0.0);

    let mut utilities_breakdown: Vec<Value> = Vec::new();
    let mut modeled_sum = 0.0_f64;
    let mut modeled_count = 0_usize;
    let mut tenant_paid_sum = 0.0_f64;
    let mut landlord_savings_sum = 0.0_f64;

    let mut push_util_row = |key: &str, label: &str, est_opt: Option<f64>, included: bool| {
        let est_clean = est_opt.filter(|&v| v.is_finite() && v >= 0.0).map(|v| round_n(v, 2));
        if let Some(v) = est_clean {
            modeled_sum += v;
            modeled_count += 1;
            if included {
                landlord_savings_sum += v;
            } else {
                tenant_paid_sum += v;
            }
        }
        utilities_breakdown.push(json!({
            "key": key,
            "label": label,
            "estimatedMonthly": est_clean,
            "includedInRent": included,
        }));
    };

    let building_utils_suppressed = is_multi_unit_building_parcel;
    let elec_est = if building_utils_suppressed {
        None
    } else {
        val_f64(bd_utils.get("electricityUsd"))
            .or_else(|| val_f64(bd_utils.pointer("/electricCarrier/estimatedMonthlyUsd")))
    };
    let gas_est = if building_utils_suppressed {
        None
    } else {
        val_f64(bd_utils.get("heatingGasUsd"))
            .or_else(|| val_f64(bd_utils.pointer("/gasCarrier/estimatedMonthlyUsd")))
    };
    let water_est = if building_utils_suppressed {
        None
    } else {
        val_f64(bd_utils.pointer("/waterSewerTrash/waterMonthlyUsd"))
    };
    let sewer_est = if building_utils_suppressed {
        None
    } else {
        val_f64(bd_utils.pointer("/waterSewerTrash/sewerMonthlyUsd"))
    };
    let trash_est = if building_utils_suppressed {
        None
    } else {
        val_f64(bd_utils.pointer("/waterSewerTrash/trashMonthlyUsd"))
    };
    let combined_wst_est = if building_utils_suppressed {
        None
    } else {
        val_f64(bd_utils.get("waterSewerTrashUsd"))
            .or_else(|| val_f64(bd_utils.pointer("/waterSewerTrash/combinedMonthlyUsd")))
    };

    push_util_row(
        "electric",
        "Electricity",
        elec_est,
        included_util_set.contains("electric"),
    );
    push_util_row(
        "gas",
        "Natural Gas / Heating",
        gas_est,
        included_util_set.contains("gas"),
    );

    let has_individual_wst = water_est.is_some() || sewer_est.is_some() || trash_est.is_some();
    if has_individual_wst || combined_wst_est.is_none() {
        push_util_row(
            "water",
            "Water",
            water_est,
            included_util_set.contains("water"),
        );
        push_util_row(
            "sewer",
            "Sanitary Sewer",
            sewer_est,
            included_util_set.contains("sewer"),
        );
        push_util_row(
            "trash",
            "Trash & Recycling",
            trash_est,
            included_util_set.contains("trash"),
        );
    } else {
        let wst_included = included_util_set.contains("water_sewer_trash")
            || (included_util_set.contains("water")
                && included_util_set.contains("sewer")
                && included_util_set.contains("trash"))
            || (included_util_set.contains("water") && included_util_set.contains("trash"));
        push_util_row(
            "water_sewer_trash",
            "Water, Sewer & Trash",
            combined_wst_est,
            wst_included,
        );
    }
    push_util_row(
        "internet",
        "Home Internet",
        est_internet,
        included_util_set.contains("internet"),
    );

    let modeled_utilities_total = (modeled_count > 0).then(|| round_n(modeled_sum, 2));
    let tenant_paid_utilities_total = (modeled_count > 0).then(|| round_n(tenant_paid_sum, 2));
    let landlord_included_utilities_savings = round_n(landlord_savings_sum, 2);

    let recurring_fees_total = round_n(
        eff.pet_rent.unwrap_or(0.0)
            + eff.parking_fee.unwrap_or(0.0)
            + eff.other_fees.unwrap_or(0.0),
        2,
    );

    // HO-4 Renter's Insurance benchmark + Flood / Earthquake personal-property gap warnings
    let (ho4_monthly, ho4_benchmark_label) = state_ho4_monthly_benchmark(&state);
    let mut ho4_gap_warnings: Vec<String> = Vec::new();

    let flood_obj = hazards.get("flood").unwrap_or(&Value::Null);
    let flood_zone = val_str(flood_obj.get("zone")).unwrap_or("");
    let flood_zone_up = flood_zone.to_ascii_uppercase();
    let flood_sfha = flood_obj.get("sfha").and_then(Value::as_bool) == Some(true)
        || flood_zone_up.starts_with('A')
        || flood_zone_up.starts_with('V')
        || val_str(flood_obj.get("risk"))
            .map(|r| r.eq_ignore_ascii_case("high"))
            .unwrap_or(false);
    let nri_flood = extract_nri_score(hazards, "IFLD")
        .into_iter()
        .chain(extract_nri_score(hazards, "CFLD"))
        .fold(0.0_f64, f64::max);
    let flood_moderate_or_nri = nri_flood >= 75.0
        || val_str(flood_obj.get("risk"))
            .map(|r| r.eq_ignore_ascii_case("moderate"))
            .unwrap_or(false);

    if flood_sfha || flood_moderate_or_nri {
        let zone_desc = if !flood_zone.is_empty() {
            format!("FEMA Flood Zone {flood_zone}")
        } else {
            format!("elevated FEMA NRI flood exposure (score {nri_flood:.0}/100)")
        };
        ho4_gap_warnings.push(format!(
            "Flood Exclusion Gap: Standard HO-4 renter's insurance EXCLUDES flood damage to personal belongings. This address shows {zone_desc} — evaluate a standalone NFIP or private contents-only flood policy."
        ));
    }

    let nri_quake = extract_nri_score(hazards, "ERQK").unwrap_or(0.0);
    let pga = val_f64(hazards.pointer("/earthquake/designMaps/pgaM"))
        .or_else(|| val_f64(hazards.pointer("/earthquake/designMaps/pga")))
        .unwrap_or(0.0);
    let ca_ap_zone = hazards
        .pointer("/earthquake/california/alquistPriolo/inZone")
        .and_then(Value::as_bool)
        == Some(true);
    let ca_liq_zone = hazards
        .pointer("/earthquake/california/liquefaction/inZone")
        .and_then(Value::as_bool)
        == Some(true);
    let quake_score_low = val_i64(hazards.pointer("/scores/earthquake")).is_some_and(|s| s <= 45);
    let high_seismic = nri_quake >= 70.0 || pga >= 0.35 || ca_ap_zone || ca_liq_zone || quake_score_low;

    if high_seismic {
        let detail = if ca_ap_zone {
            "mapped Alquist-Priolo fault zone".to_string()
        } else if ca_liq_zone {
            "mapped seismic liquefaction zone".to_string()
        } else if nri_quake >= 70.0 {
            format!("high FEMA NRI earthquake score ({nri_quake:.0}/100)")
        } else if pga >= 0.35 {
            format!("strong design ground shaking ({pga:.2}g PGA)")
        } else {
            "elevated regional seismic risk".to_string()
        };
        ho4_gap_warnings.push(format!(
            "Earthquake Exclusion Gap: Standard HO-4 renter's insurance EXCLUDES earthquake damage to personal property and displacement expenses ({detail}). Price a separate earthquake renter's policy (e.g., CEA in CA or private endorsement)."
        ));
    }

    let ca_fhsz_cls = val_i64(hazards.pointer("/wildfire/california/fhszClass")).unwrap_or(0);
    let whp_cls = val_i64(hazards.pointer("/wildfire/whp/class")).unwrap_or(0);
    let nri_wildfire = extract_nri_score(hazards, "WFIR").unwrap_or(0.0);
    if ca_fhsz_cls >= 2 || whp_cls >= 4 || nri_wildfire >= 80.0 {
        ho4_gap_warnings.push(
            "Wildfire Coverage Tip: Confirm your HO-4 policy uses Replacement Cost Value (RCV) for contents and adequate Loss-of-Use (Coverage D) limits for temporary housing if smoke or wildfire evacuation occurs.".to_string(),
        );
    }

    // Also inspect insurance module if present for additional context (without overriding HO-4 benchmark with HO-3!)
    let _owner_ins_present = insurance.is_object();

    // True All-In Monthly Burn — STRICTLY computed ONLY when askingRent is present!
    let true_all_in_monthly = net_effective_rent.map(|ner| {
        round_n(
            ner + tenant_paid_utilities_total.unwrap_or(0.0) + recurring_fees_total + ho4_monthly,
            2,
        )
    });

    let utilities_note = if building_utils_suppressed {
        Some(
            "Whole-building parcel utilities were omitted because this address maps to a multi-unit building parcel; verify actual unit utility history and any RUBS ratio billing with the landlord.".to_string(),
        )
    } else if modeled_utilities_total.is_none() {
        Some(
            "Property-level utility usage estimates are unavailable for this report; confirm average electric, gas, water, sewer, and trash bills with the landlord.".to_string(),
        )
    } else {
        None
    };

    let monthly_cost = json!({
        "askingRent": asking_rent,
        "leaseMonths": lease_months,
        "concessionMonthsFree": round_n(concession_months_free, 2),
        "netEffectiveRent": net_effective_rent,
        "modeledUtilitiesTotal": modeled_utilities_total,
        "tenantPaidUtilitiesTotal": tenant_paid_utilities_total,
        "landlordIncludedUtilitiesSavings": landlord_included_utilities_savings,
        "recurringFeesTotal": recurring_fees_total,
        "ho4InsuranceMonthly": ho4_monthly,
        "ho4IsBenchmark": true,
        "ho4BenchmarkLabel": ho4_benchmark_label,
        "ho4GapWarnings": ho4_gap_warnings,
        "trueAllInMonthly": true_all_in_monthly,
        "utilitiesBreakdown": utilities_breakdown,
        "utilitiesNote": utilities_note,
    });

    // -------------------------------------------------------------------------
    // 3. Move-In Cash Required & Statutory Deposit-Cap Verification
    // -------------------------------------------------------------------------
    let first_month = asking_rent;
    let security_deposit = eff.deposit.map(|d| round_n(d, 2));
    let deposit_cap_max_usd = match (asking_rent, tenant_protections.security_deposit_cap_months) {
        (Some(r), Some(cap_mo)) => Some(round_n(r * cap_mo, 2)),
        _ => None,
    };
    let deposit_exceeds_state_cap = match (security_deposit, deposit_cap_max_usd) {
        (Some(dep), Some(max_usd)) => dep > max_usd + 0.01,
        _ => false,
    };
    let deposit_cap_excess_usd = if deposit_exceeds_state_cap {
        match (security_deposit, deposit_cap_max_usd) {
            (Some(dep), Some(max_usd)) => Some(round_n(dep - max_usd, 2)),
            _ => None,
        }
    } else {
        None
    };
    let deposit_cap_warning: Option<String> = if deposit_exceeds_state_cap {
        Some(format!(
            "Requested security deposit (${:.0}) exceeds the standard {} statutory cap (${:.0}, {:.1}x monthly rent). {}",
            security_deposit.unwrap_or(0.0),
            if state.is_empty() { "state" } else { &state },
            deposit_cap_max_usd.unwrap_or(0.0),
            tenant_protections.security_deposit_cap_months.unwrap_or(0.0),
            tenant_protections.deposit_cap_note
        ))
    } else {
        None
    };

    let last_month = if eff.last_month_required == Some(true) {
        asking_rent
    } else {
        None
    };
    let pet_deposit = eff.pet_deposit.filter(|&v| v > 0.0).map(|v| round_n(v, 2));
    let admin_app_fees = eff
        .admin_app_fees
        .filter(|&v| v > 0.0)
        .map(|v| round_n(v, 2));

    let estimated_total_move_in_cash = first_month.map(|fm| {
        round_n(
            fm + security_deposit.unwrap_or(0.0)
                + last_month.unwrap_or(0.0)
                + pet_deposit.unwrap_or(0.0)
                + admin_app_fees.unwrap_or(0.0),
            2,
        )
    });

    let move_in_cash = json!({
        "firstMonth": first_month,
        "securityDeposit": security_deposit,
        "depositExceedsStateCap": deposit_exceeds_state_cap,
        "depositCapMonths": tenant_protections.security_deposit_cap_months,
        "depositCapMaxUsd": deposit_cap_max_usd,
        "depositCapExcessUsd": deposit_cap_excess_usd,
        "depositCapWarning": deposit_cap_warning,
        "lastMonth": last_month,
        "petDeposit": pet_deposit,
        "adminAppFees": admin_app_fees,
        "estimatedTotalMoveInCash": estimated_total_move_in_cash,
    });

    // -------------------------------------------------------------------------
    // 4. Fair-Rent Benchmark & Scam-Risk Detection (`valuation.rentResearch`)
    // -------------------------------------------------------------------------
    let rent_research = valuation
        .get("rentResearch")
        .filter(|v| v.is_object())
        .or_else(|| {
            report
                .pointer("/valuation/rentResearch")
                .filter(|v| v.is_object())
        })
        .unwrap_or(&Value::Null);

    let rr_whole = val_f64(rent_research.get("wholeHomeMonthly")).filter(|&v| v > 0.0);
    let rr_adu = val_f64(rent_research.get("aduMonthly")).filter(|&v| v > 0.0);
    let rr_room = val_f64(rent_research.get("roomMonthly")).filter(|&v| v > 0.0);
    let rr_source_label = val_str(rent_research.get("sourceLabel")).map(String::from);

    let raw_comps = rent_research
        .get("comps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut home_rents: Vec<f64> = Vec::new();
    let mut adu_rents: Vec<f64> = Vec::new();
    let mut room_rents: Vec<f64> = Vec::new();
    for c in raw_comps {
        let Some(mr) = val_f64(c.get("monthlyRent").or_else(|| c.get("rent")))
            .filter(|&v| v > 0.0)
        else {
            continue;
        };
        let k = val_str(c.get("kind"))
            .unwrap_or("home")
            .to_ascii_lowercase();
        match k.as_str() {
            "room" => room_rents.push(mr),
            "adu" => adu_rents.push(mr),
            _ => home_rents.push(mr),
        }
    }

    let preferred_bucket = if ptype_lc.contains("room") {
        "room"
    } else if ptype_lc.contains("adu")
        || ptype_lc.contains("in-law")
        || ptype_lc.contains("in law")
        || ptype_lc.contains("casita")
    {
        "adu"
    } else {
        "whole_home"
    };

    let (bucket_kind, mut selected_rents, summary_anchor) = match preferred_bucket {
        "room" if !room_rents.is_empty() || rr_room.is_some() => ("room", room_rents, rr_room),
        "adu" if !adu_rents.is_empty() || rr_adu.is_some() => ("adu", adu_rents, rr_adu),
        _ if !home_rents.is_empty() || rr_whole.is_some() => ("whole_home", home_rents, rr_whole),
        _ if !adu_rents.is_empty() || rr_adu.is_some() => ("adu", adu_rents, rr_adu),
        _ if !room_rents.is_empty() || rr_room.is_some() => ("room", room_rents, rr_room),
        _ => ("whole_home", Vec::new(), None),
    };

    selected_rents.sort_by(|a, b| a.total_cmp(b));
    let comp_count = selected_rents.len();
    let comp_p25 = if comp_count >= 2 {
        percentile_sorted(&selected_rents, 0.25).map(|v| round_n(v, 0))
    } else {
        None
    };
    let comp_median = if comp_count >= 1 {
        percentile_sorted(&selected_rents, 0.50).map(|v| round_n(v, 0))
    } else {
        summary_anchor.map(|v| round_n(v, 0))
    };
    let comp_p75 = if comp_count >= 2 {
        percentile_sorted(&selected_rents, 0.75).map(|v| round_n(v, 0))
    } else {
        None
    };

    let (delta_pct, verdict, scam_risk_flag, scam_risk_reason) =
        match (asking_rent, comp_median.filter(|&m| m > 0.0)) {
            (Some(ask), Some(med)) => {
                let raw_delta = (ask - med) / med;
                let pct = round_n(raw_delta * 100.0, 1);
                let is_scam_risk = comp_count >= 3 && raw_delta < -0.35;
                if is_scam_risk {
                    (
                        Some(pct),
                        "suspiciously_low",
                        true,
                        Some(format!(
                            "Asking rent (${ask:.0}/mo) is {:.1}% below the local comparable median (${med:.0}/mo across {comp_count} comps) — a high-risk pattern for phantom listings or advance-fee rental scams. Never wire deposits or pay application fees before touring inside the unit and verifying landlord ownership against county tax records.",
                            pct.abs()
                        )),
                    )
                } else if pct < -10.0 {
                    (Some(pct), "below_market", false, None)
                } else if pct > 10.0 {
                    (Some(pct), "above_market", false, None)
                } else {
                    (Some(pct), "fair", false, None)
                }
            }
            _ => (None, "insufficient_data", false, None),
        };

    let fair_rent = json!({
        "compMedianMonthly": comp_median,
        "compP25Monthly": comp_p25,
        "compP75Monthly": comp_p75,
        "compCount": comp_count,
        "bucketKind": bucket_kind,
        "deltaPct": delta_pct,
        "verdict": verdict,
        "scamRiskFlag": scam_risk_flag,
        "scamRiskReason": scam_risk_reason,
        "sourceLabel": rr_source_label,
    });

    // -------------------------------------------------------------------------
    // 7. Habitability, Landlord Distress, Noise, Construction & WFH Synthesis
    // -------------------------------------------------------------------------
    // 7a. Code Enforcement & Open Violations
    let mut open_ce_count: i64 = 0;
    let mut code_enforcement_flags: Vec<String> = Vec::new();
    let mut ce_seen: HashSet<String> = HashSet::new();

    if let Some(tl_ce) = title_legal_radar
        .pointer("/litigationAndDockets/codeEnforcement")
        .filter(|v| v.is_object())
    {
        if let Some(oc) = val_i64(tl_ce.get("openCount")) {
            open_ce_count = open_ce_count.max(oc.max(0));
        }
        if let Some(cases) = tl_ce.get("cases").and_then(Value::as_array) {
            for c in cases.iter().take(6) {
                let st = val_str(c.get("status")).unwrap_or("");
                let st_lc = st.to_ascii_lowercase();
                if st_lc.contains("closed") || st_lc.contains("resolved") || st_lc.contains("abated") {
                    continue;
                }
                let desc = val_str(c.get("description"))
                    .or_else(|| val_str(c.get("summary")))
                    .or_else(|| val_str(c.get("type")))
                    .unwrap_or("Open municipal code-enforcement case");
                let num = val_str(c.get("caseNumber").or_else(|| c.get("id")));
                let label = match num {
                    Some(n) => format!("Open code case {n}: {desc}"),
                    None => format!("Open code violation: {desc}"),
                };
                push_unique_sanitized(&mut code_enforcement_flags, &mut ce_seen, label);
            }
        }
    }

    if let Some(pc_ce) = permits_and_condition
        .get("codeEnforcement")
        .filter(|v| v.is_object())
    {
        if let Some(oc) = val_i64(pc_ce.get("openCount")) {
            open_ce_count = open_ce_count.max(oc.max(0));
        } else if pc_ce.get("hasOpenViolation").and_then(Value::as_bool) == Some(true) {
            open_ce_count = open_ce_count.max(1);
        }
        if open_ce_count > 0 {
            if let Some(note) = val_str(pc_ce.get("note")) {
                push_unique_sanitized(&mut code_enforcement_flags, &mut ce_seen, note.to_string());
            }
        }
    }

    // Fallback: direct `facts.codeEnforcement` array/object if upstream modules haven't run
    if let Some(arr) = facts
        .get("codeEnforcement")
        .or_else(|| facts.pointer("/disclosures/codeEnforcement/items"))
        .and_then(Value::as_array)
    {
        let mut raw_open = 0_i64;
        for item in arr.iter().take(10) {
            let st_lc = val_str(item.get("status"))
                .unwrap_or("open")
                .to_ascii_lowercase();
            let is_closed = st_lc.contains("closed")
                || st_lc.contains("resolved")
                || st_lc.contains("complied")
                || st_lc.contains("dismissed");
            if !is_closed {
                raw_open += 1;
                let desc = val_str(item.get("description"))
                    .or_else(|| val_str(item.get("violation")))
                    .or_else(|| val_str(item.get("type")))
                    .unwrap_or("Open code-enforcement record");
                push_unique_sanitized(
                    &mut code_enforcement_flags,
                    &mut ce_seen,
                    format!("Open code violation: {desc}"),
                );
            }
        }
        open_ce_count = open_ce_count.max(raw_open);
    } else if let Some(obj) = facts.get("codeEnforcement").filter(|v| v.is_object()) {
        if let Some(oc) = val_i64(obj.get("openCount")) {
            open_ce_count = open_ce_count.max(oc.max(0));
        }
    }

    if open_ce_count > 0 && code_enforcement_flags.is_empty() {
        push_unique_sanitized(
            &mut code_enforcement_flags,
            &mut ce_seen,
            format!(
                "{open_ce_count} open municipal code-enforcement violation(s) recorded on parcel — verify habitability clearance before move-in."
            ),
        );
    }

    if permits_and_condition
        .pointer("/unpermittedAreaScreen/potentialUnpermittedArea")
        .and_then(Value::as_bool)
        == Some(true)
    {
        push_unique_sanitized(
            &mut code_enforcement_flags,
            &mut ce_seen,
            "Potential unpermitted living-area / ADU conversion discrepancy detected — confirm legal Certificate of Occupancy for the rented space.".to_string(),
        );
    }

    // 7b. Pre-Foreclosure / Landlord Distress (`titleLegalRadar`)
    let mut pre_foreclosure_or_distress_flag = false;
    let mut distress_signals: Vec<String> = Vec::new();
    let mut distress_seen: HashSet<String> = HashSet::new();
    let mut push_distress = |msg: String| {
        let clean = sanitize_free_text(&msg);
        if !clean.is_empty() && distress_seen.insert(clean.to_ascii_lowercase()) {
            distress_signals.push(clean);
        }
    };

    if let Some(fc) = title_legal_radar
        .get("foreclosureAndDistress")
        .filter(|v| v.is_object())
    {
        let stage = val_str(fc.get("distressStage")).unwrap_or("");
        let active = fc.get("isActivelyDistressed").and_then(Value::as_bool) == Some(true)
            || stage == "active_nod_or_nts"
            || stage == "tax_delinquent";
        if active {
            pre_foreclosure_or_distress_flag = true;
            let ftype = val_str(fc.pointer("/activeFiling/filingType"))
                .unwrap_or(if stage == "tax_delinquent" {
                    "Tax Delinquency / Tax-Lien Notice"
                } else {
                    "Active Pre-Foreclosure Filing (NOD / NTS / Lis Pendens)"
                });
            let fdate = val_str(fc.pointer("/activeFiling/filingDate"))
                .map(|d| format!(" (filed {d})"))
                .unwrap_or_default();
            let adate = val_str(fc.pointer("/activeFiling/auctionDate"))
                .map(|d| format!("; auction scheduled {d}"))
                .unwrap_or_default();
            push_distress(format!(
                "{ftype}{fdate}{adate}: verify landlord mortgage/tax standing and federal Protecting Tenants at Foreclosure Act (PTFA) bona-fide lease protections before paying move-in cash."
            ));
        }
    }

    if let Some(flags) = title_legal_radar
        .pointer("/recordedLiensAndEncumbrances/flags")
        .and_then(Value::as_array)
    {
        for f in flags.iter().take(10) {
            let cat = val_str(f.get("category")).unwrap_or("").to_ascii_lowercase();
            let code = val_str(f.get("code")).unwrap_or("").to_ascii_lowercase();
            let sev = val_str(f.get("severity")).unwrap_or("").to_ascii_lowercase();
            if cat.contains("foreclosure")
                || cat.contains("tax")
                || code.contains("nod")
                || code.contains("nts")
                || code.contains("tax_delinq")
                || code.contains("hoa_foreclosure")
                || sev == "critical"
            {
                pre_foreclosure_or_distress_flag = true;
                let title = val_str(f.get("title")).unwrap_or("Recorded title distress signal");
                let detail = val_str(f.get("detail")).unwrap_or("");
                if detail.is_empty() {
                    push_distress(title.to_string());
                } else {
                    push_distress(format!("{title}: {detail}"));
                }
            }
        }
    }

    if !pre_foreclosure_or_distress_flag {
        if let Some(fc) = facts.get("foreclosure").filter(|v| v.is_object()) {
            let st = val_str(fc.get("status")).unwrap_or("");
            let st_lc = st.to_ascii_lowercase();
            if fc.get("isDistressed").and_then(Value::as_bool) == Some(true)
                || st_lc.contains("default")
                || st_lc.contains("foreclos")
                || st_lc.contains("trustee")
                || st_lc.contains("lis pendens")
            {
                pre_foreclosure_or_distress_flag = true;
                push_distress(format!(
                    "Parcel foreclosure/distress record ({}) — verify landlord title standing and PTFA tenant protections prior to signing.",
                    if st.is_empty() { "Pre-Foreclosure" } else { st }
                ));
            }
        }
    }

    // Also surface HOA rental cap / NODA risk if hoaProfile shows active assessment foreclosure
    if hoa_profile
        .pointer("/debtAndLienStatus/nodaDetected")
        .and_then(Value::as_bool)
        == Some(true)
    {
        pre_foreclosure_or_distress_flag = true;
        push_distress(
            "HOA Notice of Delinquent Assessment (NODA) detected on property — unpaid HOA dues can trigger association foreclosure or amenity suspension.".to_string(),
        );
    }

    // 7c. Lead Paint & Aging Systems Flags
    let lead_paint_pre_1978 = tenant_protections.lead_paint_disclosure_required;
    let mut aging_systems_flags: Vec<String> = Vec::new();
    let mut aging_seen: HashSet<String> = HashSet::new();

    if let Some(ic) = buyer_living_intel
        .get("insurabilityCliff")
        .filter(|v| v.is_object())
    {
        if val_str(ic.pointer("/roofCliff/cliffStatus"))
            == Some("immediate_non_renewal_or_acv_cliff")
        {
            push_unique_sanitized(
                &mut aging_systems_flags,
                &mut aging_seen,
                "Aging or non-standard roof flagged — ask landlord about recent roof maintenance and leak history.".to_string(),
            );
        }
        for ptr in [
            "/vintageSystems/electrical/documentedHazards",
            "/vintageSystems/plumbing/documentedHazards",
            "/vintageSystems/electrical/eraCheckTriggers",
            "/vintageSystems/plumbing/eraCheckTriggers",
        ] {
            if let Some(arr) = ic.pointer(ptr).and_then(Value::as_array) {
                for item in arr.iter().take(3) {
                    if let Some(s) = val_str(Some(item)) {
                        push_unique_sanitized(&mut aging_systems_flags, &mut aging_seen, s.to_string());
                    }
                }
            }
        }
    }

    if let Some(arr) = permits_and_condition
        .get("eraHazardFlags")
        .and_then(Value::as_array)
    {
        for item in arr.iter().take(4) {
            if let Some(s) = val_str(Some(item)).or_else(|| val_str(item.get("label"))) {
                push_unique_sanitized(&mut aging_systems_flags, &mut aging_seen, s.to_string());
            }
        }
    }
    if let Some(arr) = permits_and_condition
        .pointer("/capex5YrSummary/urgentInspectionSystems")
        .and_then(Value::as_array)
    {
        for item in arr.iter().take(4) {
            if let Some(s) = val_str(Some(item)) {
                push_unique_sanitized(
                    &mut aging_systems_flags,
                    &mut aging_seen,
                    format!(
                        "Aging building system ({s}) — test operation during tour and confirm landlord repair SLAs."
                    ),
                );
            }
        }
    }
    if aging_systems_flags.is_empty() {
        if let Some(yb) = year_built {
            if yb < 1975 {
                push_unique_sanitized(
                    &mut aging_systems_flags,
                    &mut aging_seen,
                    format!(
                        "Built in {yb} (pre-1975): check water pressure, drain speed, and grounded 3-prong outlets during your tour."
                    ),
                );
            }
        }
    }

    // 7d. A/C & Cooling Degree-Days
    let cooling_degree_days = val_i64(bd_utils.get("estimatedCdd"))
        .or_else(|| val_i64(buyer_diligence.pointer("/postClosingAndClimate/coolingDegreeDays")));

    let ac_corpus = format!(
        "{} {} {}",
        val_str(facts.get("cooling")).unwrap_or(""),
        val_str(facts.get("acType")).unwrap_or(""),
        val_str(facts.get("remarks"))
            .or_else(|| val_str(facts.get("description")))
            .unwrap_or("")
    );
    let explicitly_no_ac = RE_NO_AC.is_match(&ac_corpus)
        || val_str(facts.get("cooling"))
            .map(|c| c.eq_ignore_ascii_case("none"))
            .unwrap_or(false);
    let confirmed_ac = !explicitly_no_ac
        && (RE_HAS_AC.is_match(&ac_corpus)
            || val_str(facts.get("cooling")).is_some()
            || val_str(facts.get("acType"))
                .map(|c| !c.eq_ignore_ascii_case("none"))
                .unwrap_or(false));

    let ac_cooling_warning: Option<String> = match cooling_degree_days {
        Some(cdd) if cdd >= 1_000 && explicitly_no_ac => Some(format!(
            "Hot-summer climate ({cdd} cooling degree-days/yr) with NO air conditioning reported — verify whether portable/window A/C is allowed by lease and supported by electrical circuits."
        )),
        Some(cdd) if cdd >= 1_000 && !confirmed_ac => Some(format!(
            "High summer cooling load ({cdd} cooling degree-days/yr) and A/C is not confirmed in property records — verify central or mini-split A/C works and confirm repair responsibility in the lease."
        )),
        Some(cdd) if cdd >= 500 && explicitly_no_ac => Some(format!(
            "Moderate summer cooling demand ({cdd} cooling degree-days/yr) with no A/C reported — check cross-ventilation, west-facing heat gain, and window/portable A/C rules."
        )),
        _ if explicitly_no_ac => Some(
            "Property records indicate no air conditioning — confirm summer comfort and whether window/portable A/C units are permitted.".to_string(),
        ),
        _ => None,
    };

    // 7e. Nighttime Noise & Acoustic Alerts (`buyerLivingIntel.timeOfDayNoise`)
    let tod_noise = buyer_living_intel
        .get("timeOfDayNoise")
        .filter(|v| v.is_object())
        .unwrap_or(&Value::Null);
    let nighttime_noise_db = val_f64(tod_noise.get("nighttimeDb"));
    let mut noise_alerts: Vec<String> = Vec::new();

    if let Some(ndb) = nighttime_noise_db {
        if ndb >= 55.0 {
            noise_alerts.push(format!(
                "Elevated nighttime transportation noise (~{ndb:.0} dB, 10 PM–7 AM) — test bedroom window soundproofing (STC glazing) during evening hours."
            ));
        } else if ndb >= 50.0 {
            noise_alerts.push(format!(
                "Moderate nighttime background noise (~{ndb:.0} dB) — check facing-street window seal and bedroom orientation."
            ));
        }
    }

    if let Some(av_risk) = val_str(tod_noise.pointer("/aviationCorridor/corridorRisk")) {
        if av_risk == "high_overflight_contour" || av_risk == "moderate_approach_corridor_watch" {
            let note = val_str(tod_noise.pointer("/aviationCorridor/timeWindowNote"))
                .unwrap_or("Located near an airport approach/departure corridor — listen for early-morning and late-evening flight banks.");
            noise_alerts.push(sanitize_free_text(note));
        }
    }
    if tod_noise
        .pointer("/railHornExposure/withinHornZone1000Ft")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let note = val_str(tod_noise.pointer("/railHornExposure/fraHornRuleNote"))
            .unwrap_or("Within ~1,000 ft of a rail corridor (FRA grade-crossing horn exposure unless Quiet Zone).");
        noise_alerts.push(sanitize_free_text(note));
    }
    if let Some(fwy_m) = val_i64(tod_noise.pointer("/roadFreightCorridor/nearestFreewayM")) {
        if fwy_m <= 400 {
            let note = val_str(tod_noise.pointer("/roadFreightCorridor/nocturnalFreightNote"))
                .unwrap_or("Within 400 m of a freeway corridor — nocturnal heavy truck traffic can elevate overnight noise.");
            noise_alerts.push(sanitize_free_text(note));
        }
    }
    if tod_noise
        .pointer("/schoolCurbCongestion/flaggedWithin250m")
        .and_then(Value::as_bool)
        == Some(true)
    {
        noise_alerts.push(
            "Within 250 m of an elementary/middle school — expect weekday drop-off/pick-up traffic & parking congestion (8:00–8:45 AM & 2:30–3:30 PM).".to_string(),
        );
    }
    // Check environment.noise only if nighttime_noise_db was absent and environment shows loud 24h band
    if noise_alerts.is_empty() {
        if let Some(env_db) = val_f64(environment.pointer("/noise/lowDb")) {
            if env_db >= 60.0 {
                noise_alerts.push(format!(
                    "Mapped 24-hour transportation noise floor is >={env_db:.0} dB — inspect window sound insulation before signing."
                ));
            }
        }
    }

    // 7f. Nearby Construction & Future Change Radar (`buyerLivingIntel.futureChangeRadar`)
    let fcr = buyer_living_intel
        .get("futureChangeRadar")
        .filter(|v| v.is_object())
        .unwrap_or(&Value::Null);
    let mapped_projects = fcr
        .get("mappedProjects")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let nearby_construction_count: usize = if !mapped_projects.is_empty() {
        mapped_projects.len()
    } else {
        val_i64(fcr.get("withinHalfMileCount"))
            .filter(|&c| c > 0)
            .map(|c| c as usize)
            .unwrap_or(0)
    };
    let qtr_mi_cnt = val_i64(fcr.get("withinQuarterMileCount")).unwrap_or(0);
    let construction_summary: Option<String> = if nearby_construction_count > 0 {
        let top_names: Vec<String> = mapped_projects
            .iter()
            .take(2)
            .filter_map(|p| val_str(p.get("name")).map(sanitize_free_text))
            .filter(|s| !s.is_empty())
            .collect();
        let names_part = if top_names.is_empty() {
            String::new()
        } else {
            format!(" (including {})", top_names.join("; "))
        };
        Some(format!(
            "{nearby_construction_count} active construction or planning project(s) mapped within 0.50 mi ({qtr_mi_cnt} within 0.25 mi){names_part} — factor weekday daytime construction noise, dust, and parking impacts."
        ))
    } else if fcr.get("available").and_then(Value::as_bool) == Some(true) {
        Some("No active construction or planning entitlements mapped within 0.50 mi in checked feeds.".to_string())
    } else {
        None
    };

    // 7g. WFH Internet & 5G Summary (`buyerDiligence.connectivity`, `broadband`, `buyerLivingIntel.mobile5gCoverage`)
    let conn = buyer_diligence
        .get("connectivity")
        .filter(|v| v.is_object())
        .unwrap_or(&Value::Null);
    let fcc_obj = conn.get("fcc").filter(|v| v.is_object()).unwrap_or(&Value::Null);
    let bb_cat = conn
        .get("broadbandCatalog")
        .filter(|v| v.is_object())
        .or_else(|| broadband.get("broadbandCatalog").filter(|v| v.is_object()))
        .unwrap_or(&Value::Null);

    let fcc_status = val_str(fcc_obj.get("status"))
        .or_else(|| val_str(conn.get("verificationStatus")))
        .or_else(|| val_str(bb_cat.get("verificationStatus")))
        .or_else(|| val_str(broadband.get("verificationStatus")))
        .unwrap_or("unverified");

    let fiber_confirmed = conn
        .get("fiberConfirmedAddress")
        .and_then(Value::as_bool)
        == Some(true)
        || fcc_obj.get("fiberAvailable").and_then(Value::as_bool) == Some(true)
        || (fcc_status != "unverified"
            && bb_cat.get("fiberAvailable").and_then(Value::as_bool) == Some(true))
        || broadband.get("fiberAvailable").and_then(Value::as_bool) == Some(true);

    let has_fiber: Option<bool> = if fiber_confirmed {
        Some(true)
    } else if fcc_status == "live_verified" || fcc_status == "fcc_bdc_live" || fcc_status == "verified" {
        Some(false)
    } else {
        None
    };

    let max_download_mbps = val_i64(fcc_obj.get("maxDownloadMbps"))
        .or_else(|| val_i64(bb_cat.get("maxDownloadMbps")))
        .or_else(|| val_i64(broadband.get("maxDownloadMbps")))
        .filter(|&mbps| mbps > 0);

    let mut carriers_5g: Vec<String> = Vec::new();
    let mut c5g_seen: HashSet<String> = HashSet::new();
    if let Some(arr) = buyer_living_intel
        .pointer("/mobile5gCoverage/carriers")
        .and_then(Value::as_array)
    {
        for c in arr {
            let Some(name) = val_str(c.get("carrierName").or_else(|| c.get("name"))) else {
                continue;
            };
            let has_5g = c
                .get("outdoor5gNr35x3")
                .map(|v| {
                    v.as_bool() == Some(true)
                        || v.as_str()
                            .map(|s| {
                                let lc = s.to_ascii_lowercase();
                                !lc.contains("not_")
                                    && !lc.contains("unverified")
                                    && !lc.contains("unavailable")
                                    && !lc.contains("none")
                                    && (lc.contains("verified")
                                        || lc.contains("available")
                                        || lc == "yes")
                            })
                            .unwrap_or(false)
                })
                .unwrap_or(false);
            if has_5g && c5g_seen.insert(name.to_ascii_lowercase()) {
                carriers_5g.push(name.to_string());
            }
        }
    }

    let wfh_summary_text = match (has_fiber, max_download_mbps, carriers_5g.len()) {
        (Some(true), Some(mbps), n5g) if n5g > 0 => format!(
            "Fiber internet confirmed (up to {mbps} Mbps download) with {n5g} verified 5G mobile carrier(s)."
        ),
        (Some(true), Some(mbps), _) => format!(
            "Fiber internet confirmed (up to {mbps} Mbps download); verify indoor cellular signal during your tour."
        ),
        (Some(true), None, _) => {
            "Fiber internet confirmed at address; verify apartment wiring drop and monthly ISP plan.".to_string()
        }
        (Some(false), Some(mbps), _) => format!(
            "No fiber confirmed in checked records (max {mbps} Mbps fixed broadband reported); verify upload speeds if working remotely."
        ),
        (_, Some(mbps), _) => format!(
            "Max fixed broadband reported at {mbps} Mbps; confirm exact unit ISP drop before signing."
        ),
        _ => "Address-level fiber and broadband speeds are unverified — check ISP availability for your exact unit before signing.".to_string(),
    };

    // Optional civic walkability context (does not fabricate when absent)
    let _walk_idx = val_f64(civic.pointer("/walkability/index"));

    let wfh_internet_summary = json!({
        "hasFiber": has_fiber,
        "maxDownloadMbps": max_download_mbps,
        "carriers5g": carriers_5g,
        "verificationStatus": fcc_status,
        "summary": wfh_summary_text,
    });

    let habitability_and_risk = json!({
        "openCodeViolationsCount": open_ce_count,
        "codeEnforcementFlags": code_enforcement_flags,
        "preForeclosureOrDistressFlag": pre_foreclosure_or_distress_flag,
        "distressSignals": distress_signals,
        "leadPaintPre1978": lead_paint_pre_1978,
        "agingSystemsFlags": aging_systems_flags,
        "acCoolingWarning": ac_cooling_warning,
        "coolingDegreeDays": cooling_degree_days,
        "nighttimeNoiseDb": nighttime_noise_db,
        "noiseAlerts": noise_alerts,
        "nearbyConstructionCount": nearby_construction_count,
        "constructionSummary": construction_summary,
        "wfhInternetSummary": wfh_internet_summary,
    });

    let inputs_json = json!({
        "mode": mode,
        "askingRent": asking_rent,
        "deposit": security_deposit,
        "leaseMonths": lease_months,
        "petRent": eff.pet_rent.map(|v| round_n(v, 2)),
        "parkingFee": eff.parking_fee.map(|v| round_n(v, 2)),
        "otherFees": eff.other_fees.map(|v| round_n(v, 2)),
        "petDeposit": pet_deposit,
        "adminAppFees": admin_app_fees,
        "lastMonthRequired": eff.last_month_required.unwrap_or(false),
        "concessionMonthsFree": round_n(concession_months_free, 2),
        "includedUtilities": included_utilities_canon,
        "unitSqft": eff.unit_sqft.map(|v| round_n(v, 0)),
        "unitBeds": eff.unit_beds,
        "unitBaths": eff.unit_baths,
    });

    let data = json!({
        "mode": mode,
        "inputs": inputs_json,
        "monthlyCost": monthly_cost,
        "moveInCash": move_in_cash,
        "fairRent": fair_rent,
        "multiUnitGuard": multi_unit_guard,
        "tenantProtections": tenant_protections,
        "habitabilityAndRisk": habitability_and_risk,
        "disclaimer": RENTER_INTEL_DISCLAIMER,
    });

    let mut warnings: Vec<String> = Vec::new();
    if let Some(w) = multi_unit_guard.get("warning").and_then(Value::as_str) {
        warnings.push(w.to_string());
    }
    if deposit_exceeds_state_cap {
        if let Some(w) = deposit_cap_warning {
            warnings.push(w);
        }
    }
    if let Some(ref reason) = scam_risk_reason {
        warnings.push(reason.clone());
    }

    let sources = vec![
        SourceItem::new(
            "State & Municipal Residential Landlord-Tenant Statutory Baseline Registry",
            "https://www.hud.gov/topics/rental_assistance/tenantrights",
        ),
        SourceItem::new(
            "U.S. EPA — Federal Lead-Based Paint Disclosure Rule (42 U.S.C. § 4852d)",
            "https://www.epa.gov/lead/real-estate-disclosures-about-potential-lead-hazards",
        ),
    ];

    ModuleOutput {
        data,
        sources,
        warnings,
    }
}
