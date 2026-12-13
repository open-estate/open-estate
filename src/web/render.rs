// Self-contained report HTML renderer embedding `assets/template.html` into the Rust binary.

use html_escape::encode_double_quoted_attribute;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::SystemTime;

static MODEL_ID_SCRUB_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:llm:)?(?:gpt-[a-z0-9._@-]+|claude-[a-z0-9._@-]+|gemini-[a-z0-9._@-]+|o[134](?:-[a-z0-9._@-]+)?)\b",
    )
    .expect("valid MODEL_ID_SCRUB_RE")
});

use crate::shared::{
    apply_brand_to_str, effective_brand_domain, effective_brand_name,
    localize_compass_in_cjk_value, sanitize_user_warnings,
};

/// Brings a stored report up to the current presentation rules without regenerating it:
/// Chinese AI text and translations get Chinese compass directions (坐北朝南, not 坐N朝S), and
/// warnings recorded by older builds lose raw request URLs and transport boilerplate.
/// Idempotent; returns `true` when anything changed.
/// Clears unverified offline broadband fabrication unless `conn_obj` carries live FCC
/// or confirmed address-level verification.
fn strip_unverified_offline_broadband(
    conn_obj: &mut serde_json::Map<String, Value>,
    clear_unverified_catalog: bool,
) {
    let is_verified_live = conn_obj
        .get("fcc")
        .and_then(|f| f.get("status"))
        .and_then(Value::as_str)
        == Some("live_fcc")
        || matches!(
            conn_obj.get("verificationStatus").and_then(Value::as_str),
            Some("confirmed_fcc" | "confirmed_address" | "address_verified")
        )
        || conn_obj.get("fiberConfirmedFcc").and_then(Value::as_bool) == Some(true)
        || conn_obj
            .get("fiberConfirmedAddress")
            .and_then(Value::as_bool)
            == Some(true);
    if is_verified_live {
        return;
    }
    let fcc_offline = conn_obj
        .get("fcc")
        .and_then(|f| f.get("status"))
        .and_then(Value::as_str)
        == Some("offline_deterministic_fallback");
    let conn_offline =
        conn_obj.get("status").and_then(Value::as_str) == Some("offline_deterministic_fallback");
    if conn_offline {
        conn_obj.insert("status".into(), Value::String("not_queried".into()));
    }
    if clear_unverified_catalog || conn_offline || fcc_offline {
        conn_obj.insert("fiberLikely".into(), Value::Null);
        conn_obj.insert("broadbandCatalog".into(), Value::Null);
        if let Some(fcc_obj) = conn_obj.get_mut("fcc").and_then(Value::as_object_mut) {
            if matches!(
                fcc_obj.get("status").and_then(Value::as_str),
                Some("offline_deterministic_fallback" | "heuristic")
            ) {
                fcc_obj.insert("status".into(), Value::String("not_queried".into()));
            }
        }
    }
}

pub fn normalize_stored_report(report: &mut Value) -> bool {
    let before = report_display_fingerprint(report);
    let ai_translations = report
        .get_mut("ai")
        .and_then(Value::as_object_mut)
        .and_then(|obj| obj.remove("translations"));
    if let Some(ai_tr) = ai_translations.as_ref() {
        crate::web::summary::apply_native_translations(report, Some(ai_tr), true);
    } else if report.pointer("/translations/es/data").is_none()
        || report.pointer("/translations/zh/data").is_none()
    {
        crate::web::summary::apply_native_translations(report, None, false);
    }
    if let Some(zh) = report.pointer_mut("/ai/fengShui/zh") {
        localize_compass_in_cjk_value(zh, false);
    }
    for (lang, traditional) in [("zh", false), ("zh-tw", true)] {
        if let Some(data) = report.pointer_mut(&format!("/translations/{lang}/data")) {
            localize_compass_in_cjk_value(data, traditional);
        }
    }
    for lang in ["zh", "zh-tw", "es"] {
        if let Some(data) = report.pointer_mut(&format!("/translations/{lang}/data")) {
            *data = crate::ai::analyst::sanitize_fair_housing(std::mem::replace(data, Value::Null));
        }
    }
    let clean = |slot: Option<&mut Value>| {
        if let Some(arr) = slot.and_then(|v| v.as_array_mut()) {
            let cleaned = sanitize_user_warnings(arr.iter().filter_map(|w| w.as_str()));
            *arr = cleaned.into_iter().map(Value::String).collect();
        }
    };
    clean(report.get_mut("warnings"));
    if let Some(modules) = report.get_mut("modules").and_then(|m| m.as_object_mut()) {
        for module in modules.values_mut() {
            clean(module.get_mut("warnings"));
        }
    }

    // Strip legacy synthetic ZHVI / roll-proxy entries out of `valuation.comps` and clear
    // fabricated `soldDate` / `listPrice` on synthetic `facts.comps` in older stored reports.
    for val_ptr in ["/valuation/comps", "/modules/valuation/data/comps"] {
        if let Some(arr) = report.pointer_mut(val_ptr).and_then(|v| v.as_array_mut()) {
            arr.retain(|c| !crate::property::facts::is_synthetic_comp_value(c));
        }
    }
    for facts_ptr in ["/facts/comps", "/modules/facts/data/comps"] {
        if let Some(arr) = report.pointer_mut(facts_ptr).and_then(|v| v.as_array_mut()) {
            for c in arr.iter_mut() {
                if crate::property::facts::is_synthetic_comp_value(c) {
                    if let Some(obj) = c.as_object_mut() {
                        obj.insert("isSynthetic".into(), Value::Bool(true));
                        obj.insert("synthetic".into(), Value::Bool(true));
                        obj.insert("soldDate".into(), Value::Null);
                        obj.insert("listPrice".into(), Value::Null);
                        obj.insert("saleToListPct".into(), Value::Null);
                    }
                }
            }
        }
    }
    crate::property::facts::ensure_county_records_on_report(report);
    crate::property::media::ensure_property_media_on_report(report);
    crate::modules::insurance_quotes::ensure_insurance_quotes_on_report(report);
    crate::ai::slides::ensure_walkthrough_slides_on_report(report);
    if report.get("remodelAndRebuild").is_none()
        && (report.get("facts").is_some() || report.get("geo").is_some())
    {
        let rem_out = crate::modules::remodel_rebuild::build_remodel_and_rebuild(report);
        if let Some(obj) = report.as_object_mut() {
            obj.insert("remodelAndRebuild".into(), rem_out.data);
        }
    } else if report
        .pointer("/remodelAndRebuild/readyToMoveIn")
        .is_none()
        && report
            .get("remodelAndRebuild")
            .map(|v| v.is_object())
            .unwrap_or(false)
    {
        let move_in = crate::modules::move_in_cost::build_ready_to_move_in_from_report(report);
        if let Some(rem_obj) = report
            .get_mut("remodelAndRebuild")
            .and_then(|v| v.as_object_mut())
        {
            rem_obj.insert("readyToMoveIn".into(), move_in);
        }
    }
    if (report.get("propertyFeatures").is_none() || report.get("propertyTags").is_none())
        && (report.get("facts").is_some() || report.get("property").is_some() || report.get("geo").is_some())
    {
        crate::modules::property_features::attach_property_features_and_tags(report);
    }
    if (report
        .get("buyerDiligence")
        .map(Value::is_null)
        .unwrap_or(true)
        || report
            .pointer("/buyerDiligence/ongoingCosts/monthlyUtilities/electricCarrier")
            .is_none())
        && (report.get("facts").is_some() || report.get("geo").is_some())
    {
        let bd_bundle =
            crate::modules::buyer_diligence::build_buyer_diligence_and_hoa_deterministic(report);
        if let Some(obj) = report.as_object_mut() {
            if obj.get("hoaProfile").is_none() {
                obj.insert("hoaProfile".into(), bd_bundle.hoa_profile);
            }
            // Preserve existing connectivity when present; otherwise strip unverified offline
            // broadband fallback fabrication so cached/stored reports never invent fiber drops.
            let existing_conn = obj
                .get("buyerDiligence")
                .and_then(|bd| bd.get("connectivity"))
                .filter(|c| c.is_object())
                .cloned();
            let mut new_bd = bd_bundle.buyer_diligence;
            if let Some(mut conn_val) = existing_conn {
                if let Some(conn_obj) = conn_val.as_object_mut() {
                    strip_unverified_offline_broadband(conn_obj, false);
                }
                if let Some(bd_obj) = new_bd.as_object_mut() {
                    bd_obj.insert("connectivity".into(), conn_val);
                }
            } else if let Some(conn_obj) = new_bd
                .get_mut("connectivity")
                .and_then(Value::as_object_mut)
            {
                strip_unverified_offline_broadband(conn_obj, true);
            }
            obj.insert("buyerDiligence".into(), new_bd);
        }
    }
    if report.get("facts").is_some() || report.get("geo").is_some() {
        if report
            .get("titleLegalRadar")
            .map(Value::is_null)
            .unwrap_or(true)
        {
            crate::modules::title_legal_radar::ensure_title_legal_radar_on_report(report);
        }
        if report
            .get("buyerLivingIntel")
            .map(Value::is_null)
            .unwrap_or(true)
        {
            crate::modules::buyer_living_nuances::ensure_buyer_living_nuances_on_report(report);
        }
        if report
            .pointer("/buyerDiligence/closingContingencyCalendar")
            .is_none()
            && report.get("buyerDiligence").is_some_and(Value::is_object)
        {
            let det_bd =
                crate::modules::buyer_diligence::build_buyer_diligence_and_hoa_deterministic(report);
            if let Some(cc) = det_bd
                .buyer_diligence
                .get("closingContingencyCalendar")
                .cloned()
            {
                if let Some(bd_obj) = report
                    .get_mut("buyerDiligence")
                    .and_then(Value::as_object_mut)
                {
                    if let Some(c2c_obj) = bd_obj
                        .get_mut("cashToClose")
                        .and_then(Value::as_object_mut)
                    {
                        c2c_obj.insert("closingContingencyCalendar".into(), cc.clone());
                    }
                    bd_obj.insert("closingContingencyCalendar".into(), cc);
                }
            }
        }
        if report.get("liquidityAndRateStress").is_none()
            && report
                .pointer("/modules/valuation/data/liquidityAndRateStress")
                .is_none()
        {
            if let Some(stress) =
                crate::modules::market_liquidity_stress::compute_market_liquidity_stress_from_report(
                    report, None,
                )
            {
                if let Some(v_obj) = report
                    .pointer_mut("/modules/valuation/data")
                    .and_then(Value::as_object_mut)
                {
                    v_obj.insert("liquidityAndRateStress".into(), stress.clone());
                }
                if let Some(root) = report.as_object_mut() {
                    root.insert("liquidityAndRateStress".into(), stress);
                }
            }
        }
        if report
            .pointer("/modules/renterIntel/data")
            .map(Value::is_null)
            .unwrap_or(true)
            || report.get("renterIntel").map(Value::is_null).unwrap_or(true)
        {
            let stored_overrides = report
                .get("rentalInputs")
                .or_else(|| report.pointer("/facts/rentalInputs"))
                .and_then(extract_renter_overrides_from_value);
            let ri_out = crate::modules::renter_intel::build_renter_intel_deterministic(
                report,
                stored_overrides.as_ref(),
            );
            let clean_warns = sanitize_user_warnings(&ri_out.warnings);
            if let Some(root) = report.as_object_mut() {
                if !root.get("modules").is_some_and(Value::is_object) {
                    root.insert("modules".into(), serde_json::json!({}));
                }
                if let Some(mobj) = root.get_mut("modules").and_then(Value::as_object_mut) {
                    mobj.insert(
                        "renterIntel".into(),
                        serde_json::json!({
                            "data": ri_out.data.clone(),
                            "warnings": clean_warns,
                        }),
                    );
                }
                root.insert("renterIntel".into(), ri_out.data);
            }
        }
        if report.get("summary").is_some_and(Value::is_object)
            && report.pointer("/summary/renterSummary").is_none()
        {
            if let Some(rs) = crate::web::summary::build_renter_summary(report) {
                if let Some(sobj) = report.get_mut("summary").and_then(Value::as_object_mut) {
                    sobj.insert("renterSummary".into(), rs);
                }
            }
        }
    }
    before != report_display_fingerprint(report)
}

/// Rental-only override keys stripped from `given_facts` before parcel/MLS fact assembly so
/// user unit overrides (`unitSqft`, `unitBeds`, `unitBaths`) never corrupt whole-building parcel records.
pub const RENTER_OVERRIDE_KEYS: &[&str] = &[
    "mode",
    "rentalInputs",
    "rental_inputs",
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

fn clean_opt_nonneg_f64(v: Option<f64>, max_val: f64) -> Option<f64> {
    v.filter(|x| x.is_finite() && *x >= 0.0 && *x <= max_val)
}

fn clean_opt_pos_f64(v: Option<f64>, min_val: f64, max_val: f64) -> Option<f64> {
    v.filter(|x| x.is_finite() && *x >= min_val && *x <= max_val)
}

fn clean_included_utilities<I, S>(iter: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for raw in iter {
        for part in raw.as_ref().split(',') {
            let tok: String = part
                .trim()
                .to_ascii_lowercase()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .take(32)
                .collect();
            if !tok.is_empty() && seen.insert(tok.clone()) {
                out.push(tok);
                if out.len() >= 12 {
                    return out;
                }
            }
        }
    }
    out
}

/// Sanitizes and bounds a [`crate::modules::renter_intel::RenterInputOverrides`] struct.
pub fn sanitize_renter_overrides(
    raw: &crate::modules::renter_intel::RenterInputOverrides,
) -> crate::modules::renter_intel::RenterInputOverrides {
    let mode = raw.mode.as_deref().and_then(|m| {
        let lc = m.trim().to_ascii_lowercase();
        match lc.as_str() {
            "rental" | "renter" | "rent" => Some("rental".to_string()),
            "standard" | "buyer" | "buy" => Some("standard".to_string()),
            _ => None,
        }
    });
    let lease_months = raw.lease_months.map(|m| m.clamp(1, 120));
    let max_free = lease_months.map(|m| m as f64).unwrap_or(12.0).min(12.0);
    crate::modules::renter_intel::RenterInputOverrides {
        mode,
        asking_rent: clean_opt_pos_f64(raw.asking_rent, 1.0, 250_000.0),
        deposit: clean_opt_nonneg_f64(raw.deposit, 1_000_000.0),
        lease_months,
        pet_rent: clean_opt_nonneg_f64(raw.pet_rent, 10_000.0),
        parking_fee: clean_opt_nonneg_f64(raw.parking_fee, 10_000.0),
        other_fees: clean_opt_nonneg_f64(raw.other_fees, 50_000.0),
        pet_deposit: clean_opt_nonneg_f64(raw.pet_deposit, 50_000.0),
        admin_app_fees: clean_opt_nonneg_f64(raw.admin_app_fees, 50_000.0),
        last_month_required: raw.last_month_required,
        concession_months_free: clean_opt_nonneg_f64(raw.concession_months_free, max_free),
        included_utilities: clean_included_utilities(&raw.included_utilities),
        unit_sqft: clean_opt_pos_f64(raw.unit_sqft, 50.0, 50_000.0),
        unit_beds: clean_opt_nonneg_f64(raw.unit_beds, 20.0),
        unit_baths: clean_opt_nonneg_f64(raw.unit_baths, 20.0),
    }
}

pub fn renter_overrides_is_empty(o: &crate::modules::renter_intel::RenterInputOverrides) -> bool {
    o.mode.is_none()
        && o.asking_rent.is_none()
        && o.deposit.is_none()
        && o.lease_months.is_none()
        && o.pet_rent.is_none()
        && o.parking_fee.is_none()
        && o.other_fees.is_none()
        && o.pet_deposit.is_none()
        && o.admin_app_fees.is_none()
        && o.last_month_required.is_none()
        && o.concession_months_free.is_none()
        && o.included_utilities.is_empty()
        && o.unit_sqft.is_none()
        && o.unit_beds.is_none()
        && o.unit_baths.is_none()
}

fn json_opt_f64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<f64> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if let Some(n) = v.as_f64() {
                return Some(n);
            }
            if let Some(i) = v.as_i64() {
                return Some(i as f64);
            }
            if let Some(s) = v.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    if let Ok(n) = t.parse::<f64>() {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

fn json_opt_bool(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<bool> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if let Some(b) = v.as_bool() {
                return Some(b);
            }
            if let Some(s) = v.as_str() {
                match s.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => return Some(true),
                    "0" | "false" | "no" | "off" => return Some(false),
                    _ => {}
                }
            }
        }
    }
    None
}

fn json_opt_u16(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u16> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if let Some(n) = v.as_u64() {
                return u16::try_from(n).ok();
            }
            if let Some(f) = v.as_f64() {
                if f.is_finite() && f >= 1.0 && f <= u16::MAX as f64 {
                    return Some(f.round() as u16);
                }
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<u16>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// Extracts optional [`crate::modules::renter_intel::RenterInputOverrides`] from a JSON object
/// (either nested under `rentalInputs`/`rental_inputs`/`overrides` or top-level camelCase/snake_case keys).
pub fn extract_renter_overrides_from_value(
    val: &Value,
) -> Option<crate::modules::renter_intel::RenterInputOverrides> {
    let src = val
        .get("rentalInputs")
        .or_else(|| val.get("rental_inputs"))
        .or_else(|| val.get("overrides"))
        .filter(|v| v.is_object())
        .unwrap_or(val);
    let obj = src.as_object()?;

    let mut out = crate::modules::renter_intel::RenterInputOverrides {
        mode: obj
            .get("mode")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
            .or_else(|| {
                val.get("mode")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string())
            }),
        asking_rent: json_opt_f64(obj, &["askingRent", "asking_rent"]),
        deposit: json_opt_f64(
            obj,
            &["deposit", "securityDeposit", "security_deposit"],
        ),
        lease_months: json_opt_u16(obj, &["leaseMonths", "lease_months"]),
        pet_rent: json_opt_f64(obj, &["petRent", "pet_rent"]),
        parking_fee: json_opt_f64(obj, &["parkingFee", "parking_fee"]),
        other_fees: json_opt_f64(obj, &["otherFees", "other_fees"]),
        pet_deposit: json_opt_f64(obj, &["petDeposit", "pet_deposit"]),
        admin_app_fees: json_opt_f64(obj, &["adminAppFees", "admin_app_fees"]),
        last_month_required: json_opt_bool(
            obj,
            &["lastMonthRequired", "last_month_required"],
        ),
        concession_months_free: json_opt_f64(
            obj,
            &["concessionMonthsFree", "concession_months_free"],
        ),
        included_utilities: Vec::new(),
        unit_sqft: json_opt_f64(obj, &["unitSqft", "unit_sqft"]),
        unit_beds: json_opt_f64(obj, &["unitBeds", "unit_beds"]),
        unit_baths: json_opt_f64(obj, &["unitBaths", "unit_baths"]),
    };

    if let Some(inc) = obj
        .get("includedUtilities")
        .or_else(|| obj.get("included_utilities"))
    {
        if let Some(arr) = inc.as_array() {
            let items: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
            out.included_utilities = clean_included_utilities(items);
        } else if let Some(csv) = inc.as_str() {
            out.included_utilities = clean_included_utilities([csv]);
        }
    }

    let clean = sanitize_renter_overrides(&out);
    if renter_overrides_is_empty(&clean) {
        None
    } else {
        Some(clean)
    }
}

/// Parses optional rental mode & cost overrides directly from a raw URL query string.
pub fn parse_renter_overrides_from_query(
    raw_query: &str,
) -> Option<crate::modules::renter_intel::RenterInputOverrides> {
    let q = raw_query.trim().trim_start_matches('?');
    if q.is_empty() {
        return None;
    }
    let mut raw = crate::modules::renter_intel::RenterInputOverrides::default();
    let mut utils_acc: Vec<String> = Vec::new();
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match k.as_ref() {
            "mode" => raw.mode = Some(val.to_string()),
            "askingRent" | "asking_rent" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.asking_rent = Some(n);
                }
            }
            "deposit" | "securityDeposit" | "security_deposit" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.deposit = Some(n);
                }
            }
            "leaseMonths" | "lease_months" => {
                if let Ok(n) = val.parse::<u16>() {
                    raw.lease_months = Some(n);
                }
            }
            "petRent" | "pet_rent" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.pet_rent = Some(n);
                }
            }
            "parkingFee" | "parking_fee" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.parking_fee = Some(n);
                }
            }
            "otherFees" | "other_fees" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.other_fees = Some(n);
                }
            }
            "petDeposit" | "pet_deposit" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.pet_deposit = Some(n);
                }
            }
            "adminAppFees" | "admin_app_fees" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.admin_app_fees = Some(n);
                }
            }
            "lastMonthRequired" | "last_month_required" => {
                match val.to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => raw.last_month_required = Some(true),
                    "0" | "false" | "no" | "off" => raw.last_month_required = Some(false),
                    _ => {}
                }
            }
            "concessionMonthsFree" | "concession_months_free" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.concession_months_free = Some(n);
                }
            }
            "includedUtilities" | "included_utilities" => {
                utils_acc.push(val.to_string());
            }
            "unitSqft" | "unit_sqft" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.unit_sqft = Some(n);
                }
            }
            "unitBeds" | "unit_beds" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.unit_beds = Some(n);
                }
            }
            "unitBaths" | "unit_baths" => {
                if let Ok(n) = val.parse::<f64>() {
                    raw.unit_baths = Some(n);
                }
            }
            _ => {}
        }
    }
    if !utils_acc.is_empty() {
        raw.included_utilities = clean_included_utilities(utils_acc);
    }
    let clean = sanitize_renter_overrides(&raw);
    if renter_overrides_is_empty(&clean) {
        None
    } else {
        Some(clean)
    }
}

/// Encodes sanitized rental overrides into a safe URL query string (without leading `?`).
pub fn encode_renter_overrides_query_string(
    o: &crate::modules::renter_intel::RenterInputOverrides,
) -> String {
    let clean = sanitize_renter_overrides(o);
    let mut pairs: Vec<(String, String)> = Vec::new();
    if let Some(ref m) = clean.mode {
        pairs.push(("mode".into(), m.clone()));
    }
    if let Some(v) = clean.asking_rent {
        pairs.push(("askingRent".into(), format!("{v}")));
    }
    if let Some(v) = clean.deposit {
        pairs.push(("deposit".into(), format!("{v}")));
    }
    if let Some(v) = clean.lease_months {
        pairs.push(("leaseMonths".into(), format!("{v}")));
    }
    if let Some(v) = clean.pet_rent {
        pairs.push(("petRent".into(), format!("{v}")));
    }
    if let Some(v) = clean.parking_fee {
        pairs.push(("parkingFee".into(), format!("{v}")));
    }
    if let Some(v) = clean.other_fees {
        pairs.push(("otherFees".into(), format!("{v}")));
    }
    if let Some(v) = clean.pet_deposit {
        pairs.push(("petDeposit".into(), format!("{v}")));
    }
    if let Some(v) = clean.admin_app_fees {
        pairs.push(("adminAppFees".into(), format!("{v}")));
    }
    if let Some(v) = clean.last_month_required {
        pairs.push(("lastMonthRequired".into(), if v { "true" } else { "false" }.into()));
    }
    if let Some(v) = clean.concession_months_free {
        pairs.push(("concessionMonthsFree".into(), format!("{v}")));
    }
    if !clean.included_utilities.is_empty() {
        pairs.push(("includedUtilities".into(), clean.included_utilities.join(",")));
    }
    if let Some(v) = clean.unit_sqft {
        pairs.push(("unitSqft".into(), format!("{v}")));
    }
    if let Some(v) = clean.unit_beds {
        pairs.push(("unitBeds".into(), format!("{v}")));
    }
    if let Some(v) = clean.unit_baths {
        pairs.push(("unitBaths".into(), format!("{v}")));
    }
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(&k, &v);
    }
    ser.finish()
}

/// Applies sanitized rental overrides onto an in-memory `report` JSON:
/// - Persists `report.rentalInputs` (preserving `unitSqft`/`unitBeds`/`unitBaths` cleanly without
///   corrupting whole-building parcel records in `facts`).
/// - Sets `report.mode` / `report.meta.mode` to `"rental"` when rental mode is requested.
/// - Recomputes deterministic `modules.renterIntel` + top-level `renterIntel` + `summary.renterSummary`.
pub fn apply_renter_overrides_to_report(
    report: &mut Value,
    overrides: &crate::modules::renter_intel::RenterInputOverrides,
) -> crate::shared::ModuleOutput {
    let clean = sanitize_renter_overrides(overrides);
    if let Some(root) = report.as_object_mut() {
        if let Ok(ov_val) = serde_json::to_value(&clean) {
            root.insert("rentalInputs".into(), ov_val);
        }
        if clean.mode.as_deref() == Some("rental") {
            root.insert("mode".into(), serde_json::json!("rental"));
            if let Some(meta) = root.get_mut("meta").and_then(Value::as_object_mut) {
                meta.insert("mode".into(), serde_json::json!("rental"));
            }
        }
    }
    let ri_out = crate::modules::renter_intel::build_renter_intel_deterministic(report, Some(&clean));
    let clean_warns = sanitize_user_warnings(&ri_out.warnings);
    if let Some(root) = report.as_object_mut() {
        if !root.get("modules").is_some_and(Value::is_object) {
            root.insert("modules".into(), serde_json::json!({}));
        }
        if let Some(mobj) = root.get_mut("modules").and_then(Value::as_object_mut) {
            mobj.insert(
                "renterIntel".into(),
                serde_json::json!({
                    "data": ri_out.data.clone(),
                    "warnings": clean_warns,
                }),
            );
        }
        root.insert("renterIntel".into(), ri_out.data.clone());
    }
    if report.get("summary").is_some_and(Value::is_object) {
        if let Some(rs) = crate::web::summary::build_renter_summary(report) {
            if let Some(sobj) = report.get_mut("summary").and_then(Value::as_object_mut) {
                sobj.insert("renterSummary".into(), rs);
            }
        }
    }
    ri_out
}

/// Applies runtime `system_modules` enablement from `RuntimeRegistrySnapshot` onto a report payload
/// before rendering `/r/:slug` or returning `/r/:slug/report.json`, so disabling a module in `/admin`
/// immediately hides/strips that capability on both new and cached reports without a restart.
pub fn apply_runtime_module_filter(
    report: &mut Value,
    snap: &crate::extensions::RuntimeRegistrySnapshot,
) {
    let enabled_ids = snap.enabled_module_ids();
    if let Some(obj) = report.as_object_mut() {
        obj.insert(
            "enabledModules".to_string(),
            serde_json::json!(enabled_ids),
        );
    }
    if let Some(meta) = report.get_mut("meta").and_then(Value::as_object_mut) {
        meta.insert(
            "enabledModules".to_string(),
            serde_json::json!(snap.enabled_module_ids()),
        );
        meta.insert(
            "registryGeneration".to_string(),
            serde_json::json!(snap.generation_version),
        );
    }

    let strip_mod_key = |rep: &mut Value, key: &str| {
        if let Some(mods) = rep.get_mut("modules").and_then(Value::as_object_mut) {
            mods.insert(
                key.to_string(),
                serde_json::json!({ "data": Value::Null, "disabled": true, "warnings": [] }),
            );
        }
    };

    if !snap.is_enabled("natural_hazards") {
        strip_mod_key(report, "hazards");
    }
    if !snap.is_enabled("natural_hazards") || !snap.is_extension_enabled("nws_weather") {
        if let Some(hz_data) = report
            .pointer_mut("/modules/hazards/data")
            .and_then(Value::as_object_mut)
        {
            hz_data.remove("weather");
        }
        if let Some(hz_top) = report.get_mut("hazards").and_then(Value::as_object_mut) {
            hz_top.remove("weather");
        }
        if let Some(obj) = report.as_object_mut() {
            obj.insert("nwsWeatherDisabled".to_string(), Value::Bool(true));
        }
    } else if let Some(obj) = report.as_object_mut() {
        obj.remove("nwsWeatherDisabled");
    }

    if !snap.is_enabled("natural_hazards") || !snap.is_extension_enabled("rainfall_climatology") {
        if let Some(hz_data) = report
            .pointer_mut("/modules/hazards/data")
            .and_then(Value::as_object_mut)
        {
            hz_data.remove("rainfall");
        }
        if let Some(hz_top) = report.get_mut("hazards").and_then(Value::as_object_mut) {
            hz_top.remove("rainfall");
        }
        if let Some(obj) = report.as_object_mut() {
            obj.insert("rainfallClimatologyDisabled".to_string(), Value::Bool(true));
        }
    } else if let Some(obj) = report.as_object_mut() {
        obj.remove("rainfallClimatologyDisabled");
    }

    if !snap.is_enabled("natural_hazards") || !snap.is_extension_enabled("usda_soil_moisture") {
        if let Some(hz_data) = report
            .pointer_mut("/modules/hazards/data")
            .and_then(Value::as_object_mut)
        {
            hz_data.remove("soilMoisture");
        }
        if let Some(hz_top) = report.get_mut("hazards").and_then(Value::as_object_mut) {
            hz_top.remove("soilMoisture");
        }
        if let Some(obj) = report.as_object_mut() {
            obj.insert("usdaSoilMoistureDisabled".to_string(), Value::Bool(true));
        }
    } else if let Some(obj) = report.as_object_mut() {
        obj.remove("usdaSoilMoistureDisabled");
    }

    if !snap.is_enabled("natural_hazards") || !snap.is_extension_enabled("water_origin") {
        if let Some(hz_data) = report
            .pointer_mut("/modules/hazards/data")
            .and_then(Value::as_object_mut)
        {
            hz_data.remove("waterOrigin");
        }
        if let Some(hz_top) = report.get_mut("hazards").and_then(Value::as_object_mut) {
            hz_top.remove("waterOrigin");
        }
        if let Some(obj) = report.as_object_mut() {
            obj.remove("waterOrigin");
            obj.insert("waterOriginDisabled".to_string(), Value::Bool(true));
        }
    } else if let Some(obj) = report.as_object_mut() {
        obj.remove("waterOriginDisabled");
    }

    if !snap.is_enabled("natural_hazards") || !snap.is_extension_enabled("usgs_asce7_seismic") {
        for base_ptr in ["/modules/hazards/data", "/hazards"] {
            if let Some(eq_obj) = report
                .pointer_mut(&format!("{base_ptr}/earthquake"))
                .and_then(Value::as_object_mut)
            {
                eq_obj.remove("designMaps");
                eq_obj.remove("recentLast10");
                eq_obj.remove("recentRadiusKm");
                eq_obj.remove("recentMinMag");
                eq_obj.remove("recentChecked");
                if let Some(hi) = eq_obj.get_mut("history").and_then(Value::as_object_mut) {
                    hi.remove("recentLast10");
                    hi.remove("recentRadiusKm");
                }
            }
            if let Some(checks) = report
                .pointer_mut(&format!("{base_ptr}/checks"))
                .and_then(Value::as_object_mut)
            {
                checks.remove("asce");
                checks.remove("recentQuakes");
            }
            if let Some(lyrs) = report
                .pointer_mut(&format!("{base_ptr}/layers"))
                .and_then(Value::as_object_mut)
            {
                lyrs.remove("recentQuakes");
            }
            if let Some(arr) = report
                .pointer_mut(&format!("{base_ptr}/mapLayers"))
                .and_then(Value::as_array_mut)
            {
                arr.retain(|lyr| {
                    lyr.get("id").and_then(Value::as_str)
                        != Some(crate::modules::earthquake::RECENT_EARTHQUAKES_LAYER_ID)
                });
            }
        }
        if let Some(obj) = report.as_object_mut() {
            obj.insert("usgsAsce7SeismicDisabled".to_string(), Value::Bool(true));
        }
    } else if let Some(obj) = report.as_object_mut() {
        obj.remove("usgsAsce7SeismicDisabled");
    }

    let strip_map_layers_at = |rep: &mut Value, ptrs: &[&str], drop_ids: &[&str]| {
        for ptr in ptrs {
            if let Some(arr) = rep.pointer_mut(ptr).and_then(Value::as_array_mut) {
                arr.retain(|lyr| {
                    let lid = lyr.get("id").and_then(Value::as_str).unwrap_or("");
                    !drop_ids.contains(&lid)
                });
            }
        }
    };

    for (ext_id, ext_key, layer_ids) in [
        (
            "faa_flight_noise",
            "faaFlight",
            &["noise-flight-corridors"][..],
        ),
        (
            "highway_traffic_noise",
            "highwayTraffic",
            &["noise-highway-aadt"][..],
        ),
        (
            "rail_transit_noise",
            "railTransit",
            &["noise-rail-lines", "noise-rail-crossings"][..],
        ),
        (
            "military_airspace_noise",
            "militaryAirspace",
            &["noise-military-airspace"][..],
        ),
    ] {
        if !snap.is_enabled("environmental_risk") || !snap.is_extension_enabled(ext_id) {
            for ptr in [
                "/modules/environment/data/noise/extensions",
                "/environment/noise/extensions",
            ] {
                if let Some(exts) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                    exts.remove(ext_key);
                }
            }
            strip_map_layers_at(
                report,
                &["/modules/environment/data/mapLayers", "/environment/mapLayers"],
                layer_ids,
            );
        }
    }

    if !snap.is_extension_enabled("solar_potential") {
        if let Some(obj) = report.as_object_mut() {
            obj.remove("solarPotential");
            obj.insert("solarPotentialDisabled".to_string(), Value::Bool(true));
        }
        strip_mod_key(report, "solar");
        if let Some(mods) = report.get_mut("modules").and_then(Value::as_object_mut) {
            mods.remove("solarPotential");
        }
    } else if let Some(obj) = report.as_object_mut() {
        obj.remove("solarPotentialDisabled");
    }

    if !snap.is_extension_enabled("fire_protection_hydrants") {
        for ptr in ["/insurance", "/modules/insurance/data"] {
            if let Some(ins) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                ins.remove("fireProtection");
            }
        }
        strip_map_layers_at(
            report,
            &["/insurance/mapLayers", "/modules/insurance/data/mapLayers"],
            &["fire-protection"],
        );
    }

    if !snap.is_extension_enabled("ev_fast_chargers_electrification") {
        if let Some(obj) = report.as_object_mut() {
            obj.remove("evElectrification");
        }
        for ptr in ["/buyerLivingIntel", "/modules/buyerLivingIntel/data"] {
            if let Some(bli) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                bli.remove("evElectrification");
            }
        }
        strip_map_layers_at(
            report,
            &[
                "/buyerLivingIntel/mapLayers",
                "/modules/buyerLivingIntel/data/mapLayers",
                "/modules/amenities/data/mapLayers",
                "/amenities/mapLayers",
            ],
            &["ev-chargers"],
        );
    }

    if !snap.is_extension_enabled("pipeline_row_easements") {
        for ptr in ["/remodelAndRebuild", "/modules/remodel/data"] {
            if let Some(rm) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                rm.insert("pipelineRowEasements".to_string(), Value::Null);
            }
        }
        strip_map_layers_at(
            report,
            &[
                "/remodelAndRebuild/mapLayers",
                "/modules/remodel/data/mapLayers",
            ],
            &["pipeline-easements"],
        );
    }

    if !snap.is_extension_enabled("fcc_mobile_5g") {
        for ptr in ["/buyerLivingIntel", "/modules/buyerLivingIntel/data"] {
            if let Some(bli) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                bli.insert("mobile5gCoverage".to_string(), Value::Null);
                bli.remove("mobile5gH3");
            }
        }
        if let Some(conn) = report
            .pointer_mut("/buyerDiligence/connectivity")
            .and_then(Value::as_object_mut)
        {
            conn.remove("mobile5gCoverage");
        }
        strip_map_layers_at(
            report,
            &[
                "/buyerLivingIntel/mapLayers",
                "/modules/buyerLivingIntel/data/mapLayers",
                "/buyerDiligence/mapLayers",
                "/modules/amenities/data/mapLayers",
            ],
            &["fcc-mobile-5g-h3"],
        );
    }

    if !snap.is_extension_enabled("planning_rezoning_radar") {
        for ptr in ["/buyerLivingIntel", "/modules/buyerLivingIntel/data"] {
            if let Some(bli) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                bli.remove("todRezoningRadar");
            }
        }
        strip_map_layers_at(
            report,
            &[
                "/buyerLivingIntel/mapLayers",
                "/modules/buyerLivingIntel/data/mapLayers",
                "/modules/amenities/data/mapLayers",
            ],
            &["tod-transit-stops"],
        );
    }

    if !snap.is_extension_enabled("fcc_asr_cell_towers") {
        for ptr in ["/buyerLivingIntel", "/modules/buyerLivingIntel/data"] {
            if let Some(bli) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                bli.remove("cellTowers");
            }
        }
        strip_map_layers_at(
            report,
            &[
                "/buyerLivingIntel/mapLayers",
                "/modules/buyerLivingIntel/data/mapLayers",
                "/modules/amenities/data/mapLayers",
            ],
            &["fcc-cell-towers"],
        );
    }

    if !snap.is_extension_enabled("closing_contingency_calendar") {
        if let Some(bd) = report.get_mut("buyerDiligence").and_then(Value::as_object_mut) {
            bd.remove("closingContingencyCalendar");
            if let Some(c2c) = bd.get_mut("cashToClose").and_then(Value::as_object_mut) {
                c2c.remove("closingContingencyCalendar");
            }
        }
    }

    if !snap.is_extension_enabled("market_liquidity_stress") {
        if let Some(obj) = report.as_object_mut() {
            obj.remove("liquidityAndRateStress");
        }
        for ptr in ["/valuation", "/modules/valuation/data"] {
            if let Some(v) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                v.remove("liquidityAndRateStress");
            }
        }
    }
    if !snap.is_enabled("environmental_risk") {
        strip_mod_key(report, "environment");
    }
    if !snap.is_enabled("neighborhood_livability") {
        strip_mod_key(report, "amenities");
        strip_mod_key(report, "civic");
        strip_mod_key(report, "access");
        strip_mod_key(report, "buyerLivingIntel");
        if let Some(obj) = report.as_object_mut() {
            obj.insert("buyerLivingIntel".to_string(), Value::Null);
        }
    }
    if !snap.is_enabled("feng_shui") {
        strip_mod_key(report, "fengshui");
        if let Some(ai_obj) = report.get_mut("ai").and_then(Value::as_object_mut) {
            ai_obj.remove("fengShui");
        }
    }
    if !snap.is_enabled("market_trends") {
        strip_mod_key(report, "market");
    }
    if !snap.is_enabled("valuation") {
        strip_mod_key(report, "valuation");
    }
    if !snap.is_enabled("buyer_diligence") {
        strip_mod_key(report, "titleLegalRadar");
        strip_mod_key(report, "titleInsuranceAndDeed");
        if let Some(obj) = report.as_object_mut() {
            obj.insert("buyerDiligence".to_string(), Value::Null);
            obj.insert("hoaProfile".to_string(), Value::Null);
            obj.insert("titleLegalRadar".to_string(), Value::Null);
            obj.insert("titleInsuranceAndDeed".to_string(), Value::Null);
        }
    } else if !snap.is_enabled("utilities_broadband") {
        if let Some(bd) = report.get_mut("buyerDiligence").and_then(Value::as_object_mut) {
            bd.insert("connectivity".to_string(), Value::Null);
            if let Some(ongoing) = bd
                .get_mut("ongoingCosts")
                .and_then(Value::as_object_mut)
                .and_then(|o| o.get_mut("monthlyUtilities"))
                .and_then(Value::as_object_mut)
            {
                ongoing.insert("electricCarrier".to_string(), Value::Null);
                ongoing.insert("gasCarrier".to_string(), Value::Null);
                ongoing.insert("waterCarrier".to_string(), Value::Null);
            }
        }
        for ptr in ["/buyerLivingIntel", "/modules/buyerLivingIntel/data"] {
            if let Some(bli) = report.pointer_mut(ptr).and_then(Value::as_object_mut) {
                bli.insert("mobile5gCoverage".to_string(), Value::Null);
                bli.insert("electrificationPayback".to_string(), Value::Null);
            }
        }
    }
    if !snap.is_enabled("ai_analyst") {
        if let Some(obj) = report.as_object_mut() {
            obj.remove("ai");
        }
        if let Some(meta) = report.get_mut("meta").and_then(Value::as_object_mut) {
            meta.insert("aiPending".to_string(), Value::Bool(false));
        }
    }
    if !snap.is_enabled("house_3d_lidar") {
        if let Some(obj) = report.as_object_mut() {
            obj.insert("house3dDisabled".to_string(), Value::Bool(true));
        }
    }
}

/// The slices of a report that `normalize_stored_report` may rewrite, for change detection.
fn report_display_fingerprint(report: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    for ptr in [
        "/ai/fengShui/zh",
        "/translations",
        "/warnings",
        "/valuation/comps",
        "/facts/comps",
        "/facts/countyRecords",
        "/propertyMedia",
        "/insuranceQuotes",
        "/walkthroughSlides",
        "/remodelAndRebuild/regionalCostIndex/regionalMultiplier",
        "/remodelAndRebuild/readyToMoveIn/totals",
        "/propertyTags",
        "/buyerDiligence/ongoingCosts/monthlyUtilities/electricCarrier",
        "/buyerDiligence/connectivity/broadbandCatalog",
        "/buyerDiligence/closingContingencyCalendar/state",
        "/liquidityAndRateStress/baseNoteRatePct",
        "/titleLegalRadar",
        "/buyerLivingIntel",
        "/modules/renterIntel/data",
        "/renterIntel",
        "/summary/renterSummary",
        "/sellerSuite",
        "/agentSuite",
    ] {
        parts.push(report.pointer(ptr).map(|v| v.to_string()).unwrap_or_default());
    }
    if let Some(modules) = report.get("modules").and_then(|m| m.as_object()) {
        for (k, m) in modules {
            parts.push(format!("{k}:{}", m.get("warnings").map(|w| w.to_string()).unwrap_or_default()));
        }
    }
    parts.join("\u{1f}")
}

pub const REPORT_TEMPLATE_HTML: &str = include_str!("../../assets/template.html");
pub const OPEN_ESTATE_CORE_JS: &str = include_str!("../../assets/shared/open_estate_core.js");

pub fn safe_open_estate_core_js() -> String {
    safe_inline_js(OPEN_ESTATE_CORE_JS)
}
/// Interactive 3D home model + embedded listing tours (`#house3d`, `assets/house3d.js`).
pub const HOUSE3D_JS: &str = include_str!("../../assets/house3d.js");
/// Standalone themed Leaflet weather radar, alerts & forecast widget (`#weather`, `assets/weather_widget.js`).
pub const WEATHER_WIDGET_JS: &str = include_str!("../../assets/weather_widget.js");
/// Standalone Sunroof-equivalent rooftop solar heatmap & 20-yr financial widget (`#solar`, `assets/solar_widget.js`).
pub const SOLAR_WIDGET_JS: &str = include_str!("../../assets/solar_widget.js");
/// Standalone acoustic dBA & route corridor enhancer (`#environment`, `assets/noise_widget.js`).
pub const NOISE_WIDGET_JS: &str = include_str!("../../assets/noise_widget.js");
/// Standalone rainfall climatology, design storms & USDA soil moisture enhancer (`#risk`, `assets/rainfall_moisture_widget.js`).
pub const RAINFALL_MOISTURE_WIDGET_JS: &str =
    include_str!("../../assets/rainfall_moisture_widget.js");
/// Standalone Origin of Water enhancer (`#risk`, `assets/water_origin_widget.js`).
pub const WATER_ORIGIN_WIDGET_JS: &str = include_str!("../../assets/water_origin_widget.js");
pub const REPORT_WORKSPACE_JS: &str = include_str!("../../assets/report_workspace.js");
pub const WALKIN_MEDIA_JS: &str = include_str!("../../assets/walkin_media.js");
pub const FLOORPLAN_WALKTHROUGH_JS: &str = include_str!("../../assets/floorplan_walkthrough.js");
pub const PDF_STUDIO_JS: &str = include_str!("../../assets/pdf_studio.js");
pub const BUYER_COPILOT_JS: &str = include_str!("../../assets/buyer_copilot.js");
pub const REPORT_MOTION_JS: &str = include_str!("../../assets/report_motion.js");
pub const REPORT_DASHBOARD_JS: &str = include_str!("../../assets/report_dashboard.js");
pub const I18NEXT_JS: &str = include_str!("../../assets/vendor/i18next.min.js");
pub const FFLATE_MIN_JS: &str = include_str!("../../assets/vendor/fflate.min.js");
pub const PDFJS_MIN_MJS: &str = include_str!("../../assets/vendor/pdf.min.mjs");
pub const PDFJS_WORKER_MIN_MJS: &str = include_str!("../../assets/vendor/pdf.worker.min.mjs");
pub const PDFJS_VIEWER_MIN_CSS: &str = include_str!("../../assets/vendor/pdf_viewer.min.css");
pub const THREE_MODULE_JS: &str = include_str!("../../assets/vendor/three.module.js");
pub const THREE_CORE_JS: &str = include_str!("../../assets/vendor/three.core.js");
pub const I18N_EN_JSON: &str = include_str!("../../assets/locales/en.json");
pub const I18N_ZH_JSON: &str = include_str!("../../assets/locales/zh-CN.json");
pub const I18N_ES_JSON: &str = include_str!("../../assets/locales/es.json");

pub fn safe_buyer_copilot_js() -> String {
    safe_inline_js(BUYER_COPILOT_JS)
}

pub fn safe_pdf_studio_js() -> String {
    safe_inline_js(PDF_STUDIO_JS)
}

/// Escapes inline JSON before embedding inside a `<script>` tag in a single pass.
pub fn safe_inline_json(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out: Option<String> = None;
    let mut last = 0usize;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'<' {
            let buf = out.get_or_insert_with(|| String::with_capacity(len + 32));
            buf.push_str(&raw[last..i]);
            buf.push_str("\\u003c");
            i += 1;
            last = i;
        } else if b == 0xE2
            && i + 2 < len
            && bytes[i + 1] == 0x80
            && (bytes[i + 2] == 0xA8 || bytes[i + 2] == 0xA9)
        {
            let repl = if bytes[i + 2] == 0xA8 {
                "\\u2028"
            } else {
                "\\u2029"
            };
            let buf = out.get_or_insert_with(|| String::with_capacity(len + 32));
            buf.push_str(&raw[last..i]);
            buf.push_str(repl);
            i += 3;
            last = i;
        } else {
            i += 1;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&raw[last..]);
            buf
        }
        None => raw.to_string(),
    }
}

/// Escapes closing `</script` sequences inside vendored inline JS.
pub fn safe_inline_js(raw: &str) -> String {
    raw.replace("</script", "<\\/script")
        .replace("</SCRIPT", "<\\/SCRIPT")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Single-pass placeholder substitution so substituted JSON/JS values are never re-scanned.
pub fn render_template_single_pass(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 4096);
    let mut rest = template;
    while !rest.is_empty() {
        let mut earliest: Option<(usize, &str, &str)> = None;
        for &(needle, repl) in pairs {
            if let Some(pos) = rest.find(needle) {
                if earliest.map(|(best, _, _)| pos < best).unwrap_or(true) {
                    earliest = Some((pos, needle, repl));
                }
            }
        }
        match earliest {
            Some((pos, needle, repl)) => {
                out.push_str(&rest[..pos]);
                out.push_str(repl);
                rest = &rest[pos + needle.len()..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
enum ReportTemplatePart {
    Literal(String),
    Title,
    Desc,
    BrandWordmark,
    BrandName,
    BrandDomain,
    BrandNameJson,
    BrandDomainJson,
    I18nEn,
    I18nZh,
    I18nEs,
    ReportJson,
}

#[derive(Debug, Clone)]
struct CompiledReportTemplate {
    parts: Vec<ReportTemplatePart>,
    default_en: String,
    default_zh: String,
    default_es: String,
    static_bytes_len: usize,
    bundle_hash: String,
}

impl CompiledReportTemplate {
    #[allow(clippy::too_many_arguments)]
    fn compile(
        template_html: &str,
        i18next_js: &str,
        core_js: &str,
        house3d_js: &str,
        weather_widget_js: &str,
        solar_widget_js: &str,
        noise_widget_js: &str,
        rainfall_moisture_widget_js: &str,
        water_origin_widget_js: &str,
        report_workspace_js: &str,
        walkin_media_js: &str,
        floorplan_walkthrough_js: &str,
        pdf_studio_js: &str,
        buyer_copilot_js: &str,
        report_motion_js: &str,
        report_dashboard_js: &str,
        i18n_en_json: &str,
        i18n_zh_json: &str,
        i18n_es_json: &str,
    ) -> Self {
        let safe_i18next = safe_inline_js(i18next_js);
        let safe_core_js = safe_inline_js(core_js);
        let safe_house3d = safe_inline_js(house3d_js);
        let safe_weather_widget = safe_inline_js(weather_widget_js);
        let safe_solar_widget = safe_inline_js(solar_widget_js);
        let safe_noise_widget = safe_inline_js(noise_widget_js);
        let safe_rainfall_moisture_widget = safe_inline_js(rainfall_moisture_widget_js);
        let safe_water_origin_widget = safe_inline_js(water_origin_widget_js);
        let combined_workspace_js = format!(
            "{report_workspace_js}\n;\n{walkin_media_js}\n;\n{floorplan_walkthrough_js}\n;\n{pdf_studio_js}\n;\n{buyer_copilot_js}"
        );
        let safe_report_workspace = safe_inline_js(&combined_workspace_js);
        let safe_report_motion = safe_inline_js(report_motion_js);
        let safe_report_dashboard = safe_inline_js(report_dashboard_js);
        let default_en = safe_inline_json(&localize_i18n_json_for_brand(
            i18n_en_json,
            "Open Estate",
            "open-estate.local",
        ));
        let default_zh = safe_inline_json(&localize_i18n_json_for_brand(
            i18n_zh_json,
            "Open Estate",
            "open-estate.local",
        ));
        let default_es = safe_inline_json(&localize_i18n_json_for_brand(
            i18n_es_json,
            "Open Estate",
            "open-estate.local",
        ));

        enum Action<'a> {
            Static(&'a str),
            Slot(ReportTemplatePart),
        }

        let specs: [(&str, Action<'_>); 22] = [
            ("__REPORT_TITLE__", Action::Slot(ReportTemplatePart::Title)),
            ("__REPORT_DESC__", Action::Slot(ReportTemplatePart::Desc)),
            (
                "__REPORT_BRAND_WORDMARK__",
                Action::Slot(ReportTemplatePart::BrandWordmark),
            ),
            (
                "__REPORT_BRAND_NAME__",
                Action::Slot(ReportTemplatePart::BrandName),
            ),
            (
                "__REPORT_BRAND_DOMAIN__",
                Action::Slot(ReportTemplatePart::BrandDomain),
            ),
            (
                "__REPORT_BRAND_NAME_JSON__",
                Action::Slot(ReportTemplatePart::BrandNameJson),
            ),
            (
                "__REPORT_BRAND_DOMAIN_JSON__",
                Action::Slot(ReportTemplatePart::BrandDomainJson),
            ),
            ("__I18NEXT_JS__", Action::Static(safe_i18next.as_str())),
            (
                "__OPEN_ESTATE_CORE_JS__",
                Action::Static(safe_core_js.as_str()),
            ),
            ("__HOUSE3D_JS__", Action::Static(safe_house3d.as_str())),
            (
                "__WEATHER_WIDGET_JS__",
                Action::Static(safe_weather_widget.as_str()),
            ),
            (
                "__SOLAR_WIDGET_JS__",
                Action::Static(safe_solar_widget.as_str()),
            ),
            (
                "__NOISE_WIDGET_JS__",
                Action::Static(safe_noise_widget.as_str()),
            ),
            (
                "__RAINFALL_MOISTURE_WIDGET_JS__",
                Action::Static(safe_rainfall_moisture_widget.as_str()),
            ),
            (
                "__WATER_ORIGIN_WIDGET_JS__",
                Action::Static(safe_water_origin_widget.as_str()),
            ),
            (
                "__REPORT_WORKSPACE_JS__",
                Action::Static(safe_report_workspace.as_str()),
            ),
            (
                "__REPORT_MOTION_JS__",
                Action::Static(safe_report_motion.as_str()),
            ),
            (
                "__REPORT_DASHBOARD_JS__",
                Action::Static(safe_report_dashboard.as_str()),
            ),
            ("__I18N_EN_JSON__", Action::Slot(ReportTemplatePart::I18nEn)),
            ("__I18N_ZH_JSON__", Action::Slot(ReportTemplatePart::I18nZh)),
            ("__I18N_ES_JSON__", Action::Slot(ReportTemplatePart::I18nEs)),
            (
                "__REPORT_JSON__",
                Action::Slot(ReportTemplatePart::ReportJson),
            ),
        ];

        let mut parts: Vec<ReportTemplatePart> = Vec::with_capacity(16);
        let mut cur_lit = String::with_capacity(template_html.len() + 1_100_000);
        let mut rest = template_html;

        while !rest.is_empty() {
            let mut earliest: Option<(usize, usize)> = None;
            for (idx, (needle, _)) in specs.iter().enumerate() {
                if let Some(pos) = rest.find(needle) {
                    if earliest.map(|(best, _)| pos < best).unwrap_or(true) {
                        earliest = Some((pos, idx));
                    }
                }
            }
            match earliest {
                Some((pos, idx)) => {
                    let (needle, action) = &specs[idx];
                    cur_lit.push_str(&rest[..pos]);
                    match action {
                        Action::Static(repl) => {
                            cur_lit.push_str(repl);
                        }
                        Action::Slot(slot) => {
                            if !cur_lit.is_empty() {
                                parts.push(ReportTemplatePart::Literal(std::mem::take(
                                    &mut cur_lit,
                                )));
                            }
                            parts.push(slot.clone());
                        }
                    }
                    rest = &rest[pos + needle.len()..];
                }
                None => {
                    cur_lit.push_str(rest);
                    break;
                }
            }
        }
        if !cur_lit.is_empty() {
            parts.push(ReportTemplatePart::Literal(cur_lit));
        }

        let mut static_bytes_len = 0usize;
        let mut hasher = Sha256::new();
        for p in &parts {
            match p {
                ReportTemplatePart::Literal(s) => {
                    static_bytes_len += s.len();
                    hasher.update(b"L:");
                    hasher.update((s.len() as u64).to_le_bytes());
                    hasher.update(s.as_bytes());
                }
                ReportTemplatePart::Title => hasher.update(b"S:T;"),
                ReportTemplatePart::Desc => hasher.update(b"S:D;"),
                ReportTemplatePart::BrandWordmark => hasher.update(b"S:B;"),
                ReportTemplatePart::BrandName => hasher.update(b"S:BN;"),
                ReportTemplatePart::BrandDomain => hasher.update(b"S:BD;"),
                ReportTemplatePart::BrandNameJson => hasher.update(b"S:BNJ;"),
                ReportTemplatePart::BrandDomainJson => hasher.update(b"S:BDJ;"),
                ReportTemplatePart::I18nEn => {
                    hasher.update(b"S:EN:");
                    hasher.update((default_en.len() as u64).to_le_bytes());
                    hasher.update(default_en.as_bytes());
                }
                ReportTemplatePart::I18nZh => {
                    hasher.update(b"S:ZH:");
                    hasher.update((default_zh.len() as u64).to_le_bytes());
                    hasher.update(default_zh.as_bytes());
                }
                ReportTemplatePart::I18nEs => {
                    hasher.update(b"S:ES:");
                    hasher.update((default_es.len() as u64).to_le_bytes());
                    hasher.update(default_es.as_bytes());
                }
                ReportTemplatePart::ReportJson => hasher.update(b"S:J;"),
            }
        }
        let digest = hasher.finalize();
        let bundle_hash = hex::encode(&digest[..12]);

        Self {
            parts,
            default_en,
            default_zh,
            default_es,
            static_bytes_len,
            bundle_hash,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render(
        &self,
        title: &str,
        desc: &str,
        brand_wordmark: &str,
        brand_name: &str,
        brand_domain: &str,
        brand_name_json: &str,
        brand_domain_json: &str,
        custom_i18n: Option<(&str, &str, &str)>,
        safe_json: &str,
    ) -> String {
        let (en_s, zh_s, es_s) =
            custom_i18n.unwrap_or((&self.default_en, &self.default_zh, &self.default_es));
        let mut out = String::with_capacity(
            self.static_bytes_len
                + title.len()
                + desc.len()
                + brand_wordmark.len()
                + brand_name.len()
                + brand_domain.len()
                + brand_name_json.len()
                + brand_domain_json.len()
                + en_s.len()
                + zh_s.len()
                + es_s.len()
                + safe_json.len(),
        );
        for part in &self.parts {
            match part {
                ReportTemplatePart::Literal(s) => out.push_str(s),
                ReportTemplatePart::Title => out.push_str(title),
                ReportTemplatePart::Desc => out.push_str(desc),
                ReportTemplatePart::BrandWordmark => out.push_str(brand_wordmark),
                ReportTemplatePart::BrandName => out.push_str(brand_name),
                ReportTemplatePart::BrandDomain => out.push_str(brand_domain),
                ReportTemplatePart::BrandNameJson => out.push_str(brand_name_json),
                ReportTemplatePart::BrandDomainJson => out.push_str(brand_domain_json),
                ReportTemplatePart::I18nEn => out.push_str(en_s),
                ReportTemplatePart::I18nZh => out.push_str(zh_s),
                ReportTemplatePart::I18nEs => out.push_str(es_s),
                ReportTemplatePart::ReportJson => out.push_str(safe_json),
            }
        }
        out
    }
}

static COMPILED_EMBEDDED_TEMPLATE: Lazy<CompiledReportTemplate> = Lazy::new(|| {
    CompiledReportTemplate::compile(
        REPORT_TEMPLATE_HTML,
        I18NEXT_JS,
        OPEN_ESTATE_CORE_JS,
        HOUSE3D_JS,
        WEATHER_WIDGET_JS,
        SOLAR_WIDGET_JS,
        NOISE_WIDGET_JS,
        RAINFALL_MOISTURE_WIDGET_JS,
        WATER_ORIGIN_WIDGET_JS,
        REPORT_WORKSPACE_JS,
        WALKIN_MEDIA_JS,
        FLOORPLAN_WALKTHROUGH_JS,
        PDF_STUDIO_JS,
        BUYER_COPILOT_JS,
        REPORT_MOTION_JS,
        REPORT_DASHBOARD_JS,
        I18N_EN_JSON,
        I18N_ZH_JSON,
        I18N_ES_JSON,
    )
});

fn resolve_live_assets_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("OPEN_ESTATE_ASSETS_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            let pb = PathBuf::from(trimmed);
            if pb.is_dir() {
                return Some(pb);
            }
        }
    }
    if let Ok(flag) = std::env::var("OPEN_ESTATE_TEMPLATE_DEV_RELOAD") {
        if crate::shared::is_truthy_flag(&flag) {
            let pb = PathBuf::from("assets");
            if pb.is_dir() {
                return Some(pb);
            }
        }
    }
    None
}

fn read_asset_or_fallback(dir: &Path, rel: &str, fallback: &'static str) -> std::borrow::Cow<'static, str> {
    match std::fs::read_to_string(dir.join(rel)) {
        Ok(s) if !s.is_empty() => std::borrow::Cow::Owned(s),
        _ => std::borrow::Cow::Borrowed(fallback),
    }
}

fn load_live_compiled_template(dir: &Path) -> CompiledReportTemplate {
    let tpl = read_asset_or_fallback(dir, "template.html", REPORT_TEMPLATE_HTML);
    let i18next = read_asset_or_fallback(dir, "vendor/i18next.min.js", I18NEXT_JS);
    let core = read_asset_or_fallback(dir, "shared/open_estate_core.js", OPEN_ESTATE_CORE_JS);
    let house3d = read_asset_or_fallback(dir, "house3d.js", HOUSE3D_JS);
    let weather_widget = read_asset_or_fallback(dir, "weather_widget.js", WEATHER_WIDGET_JS);
    let solar_widget = read_asset_or_fallback(dir, "solar_widget.js", SOLAR_WIDGET_JS);
    let noise_widget = read_asset_or_fallback(dir, "noise_widget.js", NOISE_WIDGET_JS);
    let rainfall_moisture_widget = read_asset_or_fallback(
        dir,
        "rainfall_moisture_widget.js",
        RAINFALL_MOISTURE_WIDGET_JS,
    );
    let water_origin_widget =
        read_asset_or_fallback(dir, "water_origin_widget.js", WATER_ORIGIN_WIDGET_JS);
    let workspace = read_asset_or_fallback(dir, "report_workspace.js", REPORT_WORKSPACE_JS);
    let walkin = read_asset_or_fallback(dir, "walkin_media.js", WALKIN_MEDIA_JS);
    let floorplan = read_asset_or_fallback(
        dir,
        "floorplan_walkthrough.js",
        FLOORPLAN_WALKTHROUGH_JS,
    );
    let pdf_studio = read_asset_or_fallback(dir, "pdf_studio.js", PDF_STUDIO_JS);
    let copilot = read_asset_or_fallback(dir, "buyer_copilot.js", BUYER_COPILOT_JS);
    let motion = read_asset_or_fallback(dir, "report_motion.js", REPORT_MOTION_JS);
    let dashboard = read_asset_or_fallback(dir, "report_dashboard.js", REPORT_DASHBOARD_JS);
    let en = read_asset_or_fallback(dir, "locales/en.json", I18N_EN_JSON);
    let zh = read_asset_or_fallback(dir, "locales/zh-CN.json", I18N_ZH_JSON);
    let es = read_asset_or_fallback(dir, "locales/es.json", I18N_ES_JSON);

    CompiledReportTemplate::compile(
        &tpl,
        &i18next,
        &core,
        &house3d,
        &weather_widget,
        &solar_widget,
        &noise_widget,
        &rainfall_moisture_widget,
        &water_origin_widget,
        &workspace,
        &walkin,
        &floorplan,
        &pdf_studio,
        &copilot,
        &motion,
        &dashboard,
        &en,
        &zh,
        &es,
    )
}

const LIVE_ASSET_REL_PATHS: [&str; 19] = [
    "template.html",
    "vendor/i18next.min.js",
    "shared/open_estate_core.js",
    "house3d.js",
    "weather_widget.js",
    "solar_widget.js",
    "noise_widget.js",
    "rainfall_moisture_widget.js",
    "water_origin_widget.js",
    "report_workspace.js",
    "walkin_media.js",
    "floorplan_walkthrough.js",
    "pdf_studio.js",
    "buyer_copilot.js",
    "report_motion.js",
    "report_dashboard.js",
    "locales/en.json",
    "locales/zh-CN.json",
    "locales/es.json",
];

type LiveAssetMetadata = [Option<(u64, Option<SystemTime>)>; 19];

struct LiveTemplateCache {
    dir: PathBuf,
    metadata: LiveAssetMetadata,
    compiled: Arc<CompiledReportTemplate>,
}

static LIVE_TEMPLATE_CACHE: Lazy<Mutex<Option<LiveTemplateCache>>> =
    Lazy::new(|| Mutex::new(None));
static LIVE_TEMPLATE_COMPILE_COUNT: AtomicU64 = AtomicU64::new(0);

/// Number of times `load_live_compiled_template` has compiled live assets from disk (used by diagnostics/tests).
pub fn live_template_compile_count() -> u64 {
    LIVE_TEMPLATE_COMPILE_COUNT.load(Ordering::Relaxed)
}

fn collect_live_asset_metadata(dir: &Path) -> LiveAssetMetadata {
    std::array::from_fn(|idx| {
        std::fs::metadata(dir.join(LIVE_ASSET_REL_PATHS[idx]))
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    })
}

fn get_live_compiled_template(dir: &Path) -> Arc<CompiledReportTemplate> {
    let meta = collect_live_asset_metadata(dir);
    let mut guard = LIVE_TEMPLATE_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(ref cached) = *guard {
        if cached.dir == dir && cached.metadata == meta {
            return Arc::clone(&cached.compiled);
        }
    }
    let compiled = Arc::new(load_live_compiled_template(dir));
    LIVE_TEMPLATE_COMPILE_COUNT.fetch_add(1, Ordering::Relaxed);
    *guard = Some(LiveTemplateCache {
        dir: dir.to_path_buf(),
        metadata: meta,
        compiled: Arc::clone(&compiled),
    });
    compiled
}

/// Deterministic digest of the active report HTML template + inline JS/CSS/i18n asset bundle,
/// used by HTTP `ETag` calculation so template or JS/CSS edits immediately invalidate stale caches.
pub fn report_template_bundle_hash() -> String {
    if let Some(dir) = resolve_live_assets_dir() {
        get_live_compiled_template(&dir).bundle_hash.clone()
    } else {
        COMPILED_EMBEDDED_TEMPLATE.bundle_hash.clone()
    }
}

// Strip internal LLM tech metadata (model names, effort, provider, fallbackUsed)
// from report JSON before embedding into `<script id="report-data">` HTML so rendered pages never leak
// internal model routing details, while keeping `/r/:slug/report.json` compatible.
fn scrub_tech_str(s: &str) -> String {
    let mut out = s.to_string();
    for eff in [
        " · max reasoning",
        " · high reasoning",
        " · medium reasoning",
        " · low reasoning",
        " · minimal reasoning",
        "max reasoning",
        "high reasoning",
        "medium reasoning",
        "low reasoning",
        " · max",
        " · high",
        " · medium",
        " · low",
        " · minimal",
    ] {
        if out.contains(eff) {
            out = out.replace(eff, "");
        }
    }
    if MODEL_ID_SCRUB_RE.is_match(&out) {
        out = MODEL_ID_SCRUB_RE.replace_all(&out, "AI Analyst").into_owned();
    }
    if out.contains("deterministic-fallback") {
        out = out.replace("deterministic-fallback", "AI Analyst");
    }
    for key_var in ["OPENAI_API_KEY", "OPENAI_BASE_URL"] {
        if out.contains(key_var) {
            out = out.replace(key_var, "");
        }
    }
    for redundant in [" (AI Analyst)", "(AI Analyst)"] {
        if out.contains(redundant) {
            out = out.replace(redundant, "");
        }
    }
    out = crate::shared::scrub_internal_tech_words(&out, "work", "carrier", "companies");
    if out.contains("fallbackUsed") {
        out = out.replace("fallbackUsed", "deterministicUsed");
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn rename_html_safe_key(k: &str) -> String {
    match k {
        "providers" => "carriers".to_string(),
        "providersCount" => "carriersCount".to_string(),
        "providerName" => "carrierName".to_string(),
        "provider" => "carrier".to_string(),
        _ => k
            .replace("providers", "carriers")
            .replace("Providers", "Carriers")
            .replace("provider", "carrier")
            .replace("Provider", "Carrier")
            .replace("effort", "work")
            .replace("Effort", "Work")
            .replace("fallbackUsed", "deterministicUsed"),
    }
}

fn rename_html_safe_key_needed(k: &str) -> bool {
    k.contains("provider")
        || k.contains("Provider")
        || k.contains("effort")
        || k.contains("Effort")
        || k.contains("fallbackUsed")
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower_ascii: &[u8]) -> bool {
    let n = needle_lower_ascii.len();
    let h = haystack.as_bytes();
    if n == 0 {
        return true;
    }
    if h.len() < n {
        return false;
    }
    h.windows(n).any(|w| {
        w.iter()
            .zip(needle_lower_ascii.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    })
}

#[inline]
fn might_need_tech_scrub(s: &str) -> bool {
    let b = s.as_bytes();
    let len = b.len();
    if len < 2 {
        return false;
    }
    for i in 0..len - 1 {
        match b[i] {
            b'o' | b'O' => {
                if matches!(b[i + 1], b'1' | b'3' | b'4')
                    || (i + 14 <= len && b[i..i + 14].eq_ignore_ascii_case(b"openai_api_key"))
                {
                    return true;
                }
            }
            b'g' | b'G' => {
                if (i + 4 <= len && b[i..i + 4].eq_ignore_ascii_case(b"gpt-"))
                    || (i + 7 <= len && b[i..i + 7].eq_ignore_ascii_case(b"gemini-"))
                {
                    return true;
                }
            }
            b'c' | b'C' => {
                if i + 7 <= len && b[i..i + 7].eq_ignore_ascii_case(b"claude-") {
                    return true;
                }
            }
            b'p' | b'P' => {
                if i + 8 <= len && b[i..i + 8].eq_ignore_ascii_case(b"provider") {
                    return true;
                }
            }
            b'e' | b'E' => {
                if i + 6 <= len && b[i..i + 6].eq_ignore_ascii_case(b"effort") {
                    return true;
                }
            }
            b'd' | b'D' => {
                if i + 22 <= len && b[i..i + 22].eq_ignore_ascii_case(b"deterministic-fallback") {
                    return true;
                }
            }
            b'm' | b'M' => {
                if i + 13 <= len && b[i..i + 13].eq_ignore_ascii_case(b"max reasoning") {
                    return true;
                }
            }
            b'f' | b'F' => {
                if i + 12 <= len && b[i..i + 12].eq_ignore_ascii_case(b"fallbackused") {
                    return true;
                }
            }
            b'h' | b'H' => {
                if i + 8 <= len
                    && b[i..i + 4].eq_ignore_ascii_case(b"home")
                    && contains_ascii_ci(&s[i + 4..], b"lens")
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

#[inline]
fn might_have_competitor_brand(s: &str) -> bool {
    let b = s.as_bytes();
    let len = b.len();
    if len < 4 {
        return false;
    }
    for i in 0..=len - 4 {
        match b[i] {
            b'z' | b'Z' => {
                if (i + 6 <= len && b[i..i + 6].eq_ignore_ascii_case(b"zillow"))
                    || (i + 9 <= len && b[i..i + 9].eq_ignore_ascii_case(b"zestimate"))
                    || b[i..i + 4].eq_ignore_ascii_case(b"zhvi")
                    || b[i..i + 4].eq_ignore_ascii_case(b"zori")
                {
                    return true;
                }
            }
            b'r' | b'R' => {
                if (i + 6 <= len && b[i..i + 6].eq_ignore_ascii_case(b"redfin"))
                    || (i + 11 <= len && b[i..i + 11].eq_ignore_ascii_case(b"realtor.com"))
                {
                    return true;
                }
            }
            b'w' | b'W' => {
                if b[i..i + 4].eq_ignore_ascii_case(b"walk") {
                    return true;
                }
            }
            b'h' | b'H' => {
                if (i + 9 <= len && b[i..i + 9].eq_ignore_ascii_case(b"homes.com"))
                    || (i + 11 <= len && b[i..i + 11].eq_ignore_ascii_case(b"housecanary"))
                {
                    return true;
                }
            }
            b't' | b'T' => {
                if i + 6 <= len && b[i..i + 6].eq_ignore_ascii_case(b"trulia") {
                    return true;
                }
            }
            b'm' | b'M' => {
                if i + 6 <= len && b[i..i + 6].eq_ignore_ascii_case(b"movoto") {
                    return true;
                }
            }
            b'o' | b'O' => {
                if i + 8 <= len && b[i..i + 8].eq_ignore_ascii_case(b"opendoor") {
                    return true;
                }
            }
            b'l' | b'L' => {
                if i + 7 <= len && b[i..i + 7].eq_ignore_ascii_case(b"loopnet") {
                    return true;
                }
            }
            b'c' | b'C' => {
                if (i + 5 <= len && b[i..i + 5].eq_ignore_ascii_case(b"crexi"))
                    || (i + 8 <= len && b[i..i + 8].eq_ignore_ascii_case(b"coldwell"))
                    || (b[i] == b'C' && i + 7 <= len && &b[i..i + 7] == b"Compass")
                {
                    return true;
                }
            }
            b'k' | b'K' => {
                if i + 6 <= len && b[i..i + 6].eq_ignore_ascii_case(b"keller") {
                    return true;
                }
            }
            b'x' | b'X' => {
                if b[i..i + 4].eq_ignore_ascii_case(b"xome") {
                    return true;
                }
            }
            b'e' | b'E' => {
                if i + 8 <= len && b[i..i + 8].eq_ignore_ascii_case(b"estately") {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn is_internal_id_or_url_key(k: &str) -> bool {
    matches!(
        k,
        "key"
            | "id"
            | "visualKind"
            | "targetSection"
            | "slug"
            | "reportSlug"
            | "url"
            | "sourceUrl"
            | "secondaryUrl"
            | "listingUrl"
            | "portalUrl"
            | "datasetUrl"
            | "redfinUrl"
            | "zillowUrl"
            | "realtorUrl"
            | "homesUrl"
            | "openHouseUrl"
            | "virtualOpenHouseUrl"
    )
}

fn sanitize_html_value_recursive(
    v: &mut Value,
    preserve_sources_credit: bool,
    parent_key: Option<&str>,
    depth: usize,
) {
    match v {
        Value::String(s) => {
            if s.len() < 2 {
                return;
            }
            if might_need_tech_scrub(s)
                && (MODEL_ID_SCRUB_RE.is_match(s)
                    || contains_ascii_ci(s, b"deterministic-fallback")
                    || contains_ascii_ci(s, b"max reasoning")
                    || contains_ascii_ci(s, b"provider")
                    || contains_ascii_ci(s, b"effort")
                    || contains_ascii_ci(s, b"fallbackused")
                    || contains_ascii_ci(s, b"openai_api_key")
                    || contains_ascii_ci(s, b"openai_base_url")
                    || crate::shared::has_retired_brand(s))
            {
                *s = scrub_tech_str(s);
            }
            let skip_brand = preserve_sources_credit
                || parent_key.map(is_internal_id_or_url_key).unwrap_or(false);
            if !skip_brand
                && might_have_competitor_brand(s)
                && crate::shared::has_competitor_brand(s)
            {
                *s = crate::shared::scrub_competitor_brands(s);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                sanitize_html_value_recursive(
                    item,
                    preserve_sources_credit,
                    parent_key,
                    depth + 1,
                );
            }
        }
        Value::Object(map) => {
            let needs_key_rewrite = map.keys().any(|k| {
                matches!(k.as_str(), "model" | "effort" | "fallbackUsed" | "aiModel")
                    || rename_html_safe_key_needed(k)
            });
            if !needs_key_rewrite {
                for (k, child) in map.iter_mut() {
                    let child_preserve_sources = preserve_sources_credit
                        || (k == "sources"
                            && (depth == 0
                                || matches!(parent_key, Some("facts") | Some("data"))));
                    sanitize_html_value_recursive(
                        child,
                        child_preserve_sources,
                        Some(k.as_str()),
                        depth + 1,
                    );
                }
                return;
            }
            let keys: Vec<String> = map.keys().cloned().collect();
            for k in keys {
                if matches!(k.as_str(), "model" | "effort" | "fallbackUsed" | "aiModel") {
                    map.remove(&k);
                    continue;
                }
                if let Some(mut child) = map.remove(&k) {
                    // Leave the bottom Data Sources lists (`report.sources` and `facts.sources`)
                    // unchanged per product rule while scrubbing inline module data and prose.
                    let child_preserve_sources = preserve_sources_credit
                        || (k == "sources"
                            && (depth == 0
                                || matches!(parent_key, Some("facts") | Some("data"))));
                    sanitize_html_value_recursive(
                        &mut child,
                        child_preserve_sources,
                        Some(k.as_str()),
                        depth + 1,
                    );
                    let clean_key = rename_html_safe_key(&k);
                    map.entry(clean_key).or_insert(child);
                }
            }
        }
        _ => {}
    }
}

fn retain_non_competitor_portal_links(arr: &mut Vec<Value>) {
    arr.retain(|item| {
        let u = item.get("url").and_then(Value::as_str).unwrap_or("");
        !crate::shared::is_competitor_portal_url(u)
    });
}

pub fn sanitize_report_for_html(report: &Value) -> Value {
    let mut clean = report.clone();
    if clean.get("remodelAndRebuild").is_none()
        && (clean.get("facts").is_some() || clean.get("geo").is_some())
    {
        let rem_out = crate::modules::remodel_rebuild::build_remodel_and_rebuild(&clean);
        if let Some(obj) = clean.as_object_mut() {
            obj.insert("remodelAndRebuild".into(), rem_out.data);
        }
    }
    if clean.get("propertyFeatures").is_none() || clean.get("propertyTags").is_none() {
        crate::modules::property_features::attach_property_features_and_tags(&mut clean);
    }
    let ai_tr = clean
        .get_mut("ai")
        .and_then(Value::as_object_mut)
        .and_then(|o| o.remove("translations"));
    if let Some(tr) = ai_tr.as_ref() {
        crate::web::summary::apply_native_translations(&mut clean, Some(tr), false);
    }
    {
        let Some(root) = clean.as_object_mut() else {
            return clean;
        };

        for section in [
            "ai",
            "inspection",
            "titleReview",
            "hoaReview",
            "packetReview",
            "repairAddendum",
            "creReview",
        ] {
            if let Some(obj) = root.get_mut(section).and_then(Value::as_object_mut) {
                obj.remove("model");
                obj.remove("effort");
                obj.remove("fallbackUsed");
                obj.remove("usage");
                obj.remove("provider");
                if let Some(warns) = obj.get_mut("warnings").and_then(Value::as_array_mut) {
                    warns.retain(|w| {
                        let s = w.as_str().unwrap_or("");
                        !(s.contains("fell back to")
                            || s.contains("OPENAI_API_KEY")
                            || MODEL_ID_SCRUB_RE.is_match(s))
                    });
                }
            }
        }

        if let Some(afr) = root
            .get_mut("publicResearch")
            .and_then(|pr| pr.get_mut("apiFetchedReviews"))
            .and_then(Value::as_object_mut)
        {
            for sub_key in ["inspection", "titleReview", "hoaReview", "packetReview"] {
                if let Some(sub_obj) = afr.get_mut(sub_key).and_then(Value::as_object_mut) {
                    sub_obj.remove("model");
                    sub_obj.remove("effort");
                    sub_obj.remove("fallbackUsed");
                    sub_obj.remove("usage");
                    sub_obj.remove("provider");
                }
            }
        }

        // Strict Simplified Chinese-only Feng Shui synthesis inside HTML reports
        if let Some(fs_obj) = root
            .get_mut("ai")
            .and_then(|a| a.get_mut("fengShui"))
            .and_then(Value::as_object_mut)
        {
            fs_obj.insert("en".to_string(), Value::String(String::new()));
        }
        if let Some(fs_obj) = root
            .get_mut("modules")
            .and_then(|m| m.get_mut("ai"))
            .and_then(|a| a.get_mut("data"))
            .and_then(|d| d.get_mut("fengShui"))
            .and_then(Value::as_object_mut)
        {
            fs_obj.insert("en".to_string(), Value::String(String::new()));
        }

        if let Some(pc) = root
            .get_mut("condition")
            .and_then(|c| c.get_mut("photoCondition"))
            .and_then(Value::as_object_mut)
        {
            pc.remove("model");
        }
        if let Some(pc) = root
            .get_mut("modules")
            .and_then(|m| m.get_mut("condition"))
            .and_then(|c| c.get_mut("data"))
            .and_then(|d| d.get_mut("photoCondition"))
            .and_then(Value::as_object_mut)
        {
            pc.remove("model");
        }

        if let Some(trs) = root.get_mut("translations").and_then(Value::as_object_mut) {
            for tr_val in trs.values_mut() {
                if let Some(tr_obj) = tr_val.as_object_mut() {
                    tr_obj.remove("provider");
                    tr_obj.remove("model");
                }
            }
        }

        if let Some(mls) = root
            .get_mut("facts")
            .and_then(|f| f.get_mut("mlsListing"))
            .and_then(Value::as_object_mut)
        {
            if let Some(feed) = mls.remove("provider") {
                mls.entry("feedSource".to_string()).or_insert(feed);
            }
        }

        if let Some(warns) = root.get_mut("warnings").and_then(Value::as_array_mut) {
            warns.retain(|w| {
                let s = w.as_str().unwrap_or("");
                !(s.contains("fell back to")
                    || s.contains("OPENAI_API_KEY")
                    || MODEL_ID_SCRUB_RE.is_match(s))
            });
        }

        if let Some(srcs) = root.get_mut("sources").and_then(Value::as_array_mut) {
            for src in srcs.iter_mut() {
                if let Some(sobj) = src.as_object_mut() {
                    if let Some(name) = sobj.get("name").and_then(Value::as_str) {
                        let scrubbed = scrub_tech_str(name);
                        if scrubbed != name {
                            sobj.insert("name".to_string(), Value::String(scrubbed));
                        }
                    }
                }
            }
        }
    }

    crate::property::media::ensure_property_media_on_report(&mut clean);
    crate::modules::insurance_quotes::ensure_insurance_quotes_on_report(&mut clean);
    crate::ai::slides::ensure_walkthrough_slides_on_report(&mut clean);

    if let Some(ext_links) = clean
        .pointer_mut("/propertyMedia/externalGalleryLinks")
        .and_then(Value::as_array_mut)
    {
        let non_portal_count = ext_links
            .iter()
            .filter(|item| {
                let u = item.get("url").and_then(Value::as_str).unwrap_or("");
                !crate::shared::is_competitor_portal_url(u)
            })
            .count();
        if non_portal_count > 0 {
            retain_non_competitor_portal_links(ext_links);
        }
    }
    for portal_ptr in [
        "/facts/countyRecords/officialPortals",
        "/modules/facts/data/countyRecords/officialPortals",
    ] {
        if let Some(arr) = clean.pointer_mut(portal_ptr).and_then(Value::as_array_mut) {
            retain_non_competitor_portal_links(arr);
        }
    }
    if let Some(mods) = clean.get_mut("modules").and_then(Value::as_object_mut) {
        for mval in mods.values_mut() {
            if let Some(msrcs) = mval.get_mut("sources").and_then(Value::as_array_mut) {
                retain_non_competitor_portal_links(msrcs);
            }
        }
    }

    sanitize_html_value_recursive(&mut clean, false, None, 0);
    clean
}

/// Rewrites default brand strings inside an embedded i18n resource JSON bundle when a custom
/// white-label `brand_name` or `brand_domain` is active.
pub fn localize_i18n_json_for_brand(
    raw_json: &str,
    brand_name: &str,
    brand_domain: &str,
) -> String {
    let eff_name = effective_brand_name(brand_name);
    let eff_domain = effective_brand_domain(brand_domain);
    if eff_name == "Open Estate"
        && eff_domain == "open-estate.local"
        && !crate::shared::has_retired_brand(raw_json)
    {
        return raw_json.to_string();
    }
    fn walk_json(v: &mut Value, eff_name: &str, eff_domain: &str) {
        match v {
            Value::String(s) => {
                let updated = apply_brand_to_str(s, eff_name, eff_domain);
                if updated != *s {
                    *s = updated;
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    walk_json(item, eff_name, eff_domain);
                }
            }
            Value::Object(map) => {
                for val in map.values_mut() {
                    walk_json(val, eff_name, eff_domain);
                }
            }
            _ => {}
        }
    }
    if let Ok(mut parsed) = serde_json::from_str::<Value>(raw_json) {
        walk_json(&mut parsed, eff_name, eff_domain);
        if let Ok(out) = serde_json::to_string(&parsed) {
            return out;
        }
    }
    let esc_name = serde_json::to_string(eff_name)
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_else(|_| eff_name.to_string());
    let esc_domain = serde_json::to_string(eff_domain)
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_else(|_| eff_domain.to_string());
    let mut out = crate::shared::normalize_retired_brand(raw_json);
    if eff_domain != "open-estate.local" {
        out = out.replace("open-estate.local", &esc_domain);
    }
    if eff_name != "Open Estate" {
        out = out.replace("Open Estate AI", &esc_name);
        out = out.replace("Open Estate", &esc_name);
    }
    out
}

/// Recursively localizes default `"Open Estate"` / `"open-estate.local"` (and any retired brand) strings
/// inside a report JSON value for white-label serving while preserving internal identifiers and third-party URLs.
pub fn localize_report_value_for_brand(val: &mut Value, brand_name: &str, brand_domain: &str) {
    let eff_name = effective_brand_name(brand_name);
    let eff_domain = effective_brand_domain(brand_domain);
    let eff_ai_name = crate::shared::brand_ai_name(eff_name);
    if let Some(obj) = val.as_object_mut() {
        let mut brand_obj = obj
            .get("brand")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        brand_obj.insert("name".to_string(), Value::String(eff_name.to_string()));
        brand_obj.insert("domain".to_string(), Value::String(eff_domain.to_string()));
        brand_obj.insert("aiName".to_string(), Value::String(eff_ai_name.clone()));
        obj.insert("brand".to_string(), Value::Object(brand_obj.clone()));
        if let Some(meta) = obj.get_mut("meta").and_then(Value::as_object_mut) {
            let mut mbrand = meta
                .get("brand")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            mbrand.insert("name".to_string(), Value::String(eff_name.to_string()));
            mbrand.insert("domain".to_string(), Value::String(eff_domain.to_string()));
            mbrand.insert("aiName".to_string(), Value::String(eff_ai_name));
            meta.insert("brand".to_string(), Value::Object(mbrand));
        }
    }
    fn walk(v: &mut Value, key_hint: Option<&str>, eff_name: &str, eff_domain: &str) {
        match v {
            Value::String(s) => {
                if matches!(
                    key_hint,
                    Some(
                        "id" | "key"
                            | "slug"
                            | "rawSlug"
                            | "visualKind"
                            | "targetSection"
                            | "thumbUrl"
                            | "icon"
                    )
                ) {
                    return;
                }
                if matches!(key_hint, Some("url" | "sourceUrl" | "href" | "portalUrl")) {
                    if crate::shared::has_retired_brand(s) {
                        *s = crate::shared::normalize_retired_brand(s);
                    }
                    if eff_domain != "open-estate.local" && s.contains("open-estate.local") {
                        *s = s.replace("open-estate.local", eff_domain);
                    }
                    return;
                }
                let updated = apply_brand_to_str(s, eff_name, eff_domain);
                if updated != *s {
                    *s = updated;
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    walk(item, key_hint, eff_name, eff_domain);
                }
            }
            Value::Object(map) => {
                for (k, child) in map.iter_mut() {
                    walk(child, Some(k.as_str()), eff_name, eff_domain);
                }
            }
            _ => {}
        }
    }
    walk(val, None, eff_name, eff_domain);
}

/// Computes a deterministic 12-hex-char SHA-256 content hash for immutable static asset filenames.
pub fn hash_static_asset_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(&digest[..6])
}

/// Content-hashed static asset bundle extracted from `assets/template.html` and the 18 report
/// JS/i18n bundles so Cloudflare Workers Static Assets (or `/static/:file`) can serve the ~3.5 MiB
/// static shell with `Cache-Control: public, max-age=31536000, immutable`.
#[derive(Debug, Clone)]
pub struct ExternalizedAssetEntry {
    pub logical_name: &'static str,
    pub filename: String,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ExternalizedReportAssets {
    pub shell_css_filename: String,
    pub i18next_js_filename: String,
    pub i18n_res_js_filename: String,
    pub report_app_js_filename: String,
    pub report_widgets_js_filename: String,
    pub entries: Vec<ExternalizedAssetEntry>,
    shell_template_html: String,
}

fn sanitize_static_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if (trimmed.starts_with("https://") || trimmed.starts_with("http://") || trimmed.starts_with('/'))
        && !trimmed.chars().any(|c| matches!(c, '"' | '\'' | '<' | '>' | ' ' | '\r' | '\n'))
    {
        trimmed.to_string()
    } else {
        String::new()
    }
}

fn build_externalized_report_assets() -> ExternalizedReportAssets {
    let tpl = REPORT_TEMPLATE_HTML;

    // 1. Extract the top-level static `<style>...</style>` block (~120 KB)
    let (shell_css, tpl_no_style) = if let (Some(s_start), Some(s_end)) =
        (tpl.find("<style>"), tpl.find("</style>"))
    {
        if s_end > s_start + "<style>".len() {
            let css = tpl[s_start + "<style>".len()..s_end].to_string();
            let mut replaced = String::with_capacity(tpl.len().saturating_sub(css.len()) + 128);
            replaced.push_str(&tpl[..s_start]);
            replaced.push_str("<link rel=\"stylesheet\" href=\"__STATIC_SHELL_CSS_URL__\">");
            replaced.push_str(&tpl[s_end + "</style>".len()..]);
            (css, replaced)
        } else {
            (String::new(), tpl.to_string())
        }
    } else {
        (String::new(), tpl.to_string())
    };

    // 2. Extract the ~1.25 MB inline report app `<script>...</script>` block after echarts.min.js
    let echarts_marker = "<script src=\"https://cdn.jsdelivr.net/npm/echarts@5.5.1/dist/echarts.min.js\"></script>";
    let widgets_start_marker = "<script>__OPEN_ESTATE_CORE_JS__</script>";
    let (report_app_js, tpl_thin) = if let (Some(ec_pos), Some(ws_pos)) = (
        tpl_no_style.find(echarts_marker),
        tpl_no_style.find(widgets_start_marker),
    ) {
        let search_from = ec_pos + echarts_marker.len();
        let between = &tpl_no_style[search_from..ws_pos];
        if let (Some(sc_rel), Some(sc_end_rel)) = (between.find("<script>"), between.rfind("</script>"))
        {
            let js_raw = &between[sc_rel + "<script>".len()..sc_end_rel];
            // Replace compile-time brand placeholders with runtime window globals set in the thin shell
            let js_external = js_raw
                .replace("__REPORT_BRAND_NAME_JSON__", "window.__OE_TPL_BRAND__")
                .replace("__REPORT_BRAND_DOMAIN_JSON__", "window.__OE_TPL_DOMAIN__");
            let abs_start = search_from + sc_rel;
            let abs_end = search_from + sc_end_rel + "</script>".len();
            let mut replaced = String::with_capacity(tpl_no_style.len().saturating_sub(js_raw.len()) + 256);
            replaced.push_str(&tpl_no_style[..abs_start]);
            replaced.push_str("<script src=\"__STATIC_REPORT_APP_JS_URL__\"></script>");
            replaced.push_str(&tpl_no_style[abs_end..]);
            (js_external, replaced)
        } else {
            (String::new(), tpl_no_style)
        }
    } else {
        (String::new(), tpl_no_style)
    };

    // 3. Replace inline i18next, i18n JSON resources, and 11 widget `<script>` tags with external URLs
    let mut shell_html = tpl_thin;
    shell_html = shell_html.replace(
        "<script>__I18NEXT_JS__</script>",
        "<script src=\"__STATIC_I18NEXT_JS_URL__\"></script>",
    );
    if let (Some(i18n_s), Some(i18n_e)) = (
        shell_html.find("<script>\nwindow.__OPEN_ESTATE_I18N_RES__"),
        shell_html.find("<script id=\"report-data\""),
    ) {
        if i18n_e > i18n_s {
            let mut next = String::with_capacity(shell_html.len() + 160);
            next.push_str(&shell_html[..i18n_s]);
            next.push_str("<script>window.__OE_TPL_BRAND__=__REPORT_BRAND_NAME_JSON__;window.__OE_TPL_DOMAIN__=__REPORT_BRAND_DOMAIN_JSON__;</script>\n<script src=\"__STATIC_I18N_RES_JS_URL__\"></script>\n");
            next.push_str(&shell_html[i18n_e..]);
            shell_html = next;
        }
    }
    let inline_widgets_block = "<script>__OPEN_ESTATE_CORE_JS__</script>\n<script>__HOUSE3D_JS__</script>\n<script>__REPORT_WORKSPACE_JS__</script>\n<script>__REPORT_MOTION_JS__</script>\n<script>__REPORT_DASHBOARD_JS__</script>\n<script>__WEATHER_WIDGET_JS__</script>\n<script>__SOLAR_WIDGET_JS__</script>\n<script>__NOISE_WIDGET_JS__</script>\n<script>__RAINFALL_MOISTURE_WIDGET_JS__</script>\n<script>__WATER_ORIGIN_WIDGET_JS__</script>";
    if shell_html.contains(inline_widgets_block) {
        shell_html = shell_html.replace(
            inline_widgets_block,
            "<script src=\"__STATIC_REPORT_WIDGETS_JS_URL__\"></script>__STATIC_EXTRA_SCRIPT_TAG__",
        );
    } else {
        // Fallback line-by-line removal if line endings differ
        for needle in [
            "<script>__OPEN_ESTATE_CORE_JS__</script>",
            "<script>__HOUSE3D_JS__</script>",
            "<script>__REPORT_WORKSPACE_JS__</script>",
            "<script>__REPORT_MOTION_JS__</script>",
            "<script>__REPORT_DASHBOARD_JS__</script>",
            "<script>__WEATHER_WIDGET_JS__</script>",
            "<script>__SOLAR_WIDGET_JS__</script>",
            "<script>__NOISE_WIDGET_JS__</script>",
            "<script>__RAINFALL_MOISTURE_WIDGET_JS__</script>",
            "<script>__WATER_ORIGIN_WIDGET_JS__</script>",
        ] {
            shell_html = shell_html.replace(needle, "");
        }
        shell_html = shell_html.replace(
            "</body>",
            "<script src=\"__STATIC_REPORT_WIDGETS_JS_URL__\"></script>__STATIC_EXTRA_SCRIPT_TAG__\n</body>",
        );
    }

    // 4. Assemble content-hashed asset bytes (with runtime white-label brand localization for i18n-res)
    let i18n_res_js = format!(
        "(function(){{\nvar res={{\n  en:{{translation:{}}},\n  'zh-CN':{{translation:{}}},\n  es:{{translation:{}}}\n}};\nvar bn=window.__OE_TPL_BRAND__;\nvar bd=window.__OE_TPL_DOMAIN__;\nif((bn&&bn!=='Open Estate')||(bd&&bd!=='open-estate.local')){{\n  try{{\n    var s=JSON.stringify(res);\n    if(bn&&bn!=='Open Estate')s=s.split('Open Estate').join(bn);\n    if(bd&&bd!=='open-estate.local')s=s.split('open-estate.local').join(bd);\n    res=JSON.parse(s);\n  }}catch(_e){{}}\n}}\nwindow.__OPEN_ESTATE_I18N_RES__=res;\n}})();\n",
        localize_i18n_json_for_brand(I18N_EN_JSON, "Open Estate", "open-estate.local"),
        localize_i18n_json_for_brand(I18N_ZH_JSON, "Open Estate", "open-estate.local"),
        localize_i18n_json_for_brand(I18N_ES_JSON, "Open Estate", "open-estate.local"),
    );

    let report_widgets_js = [
        OPEN_ESTATE_CORE_JS,
        HOUSE3D_JS,
        REPORT_WORKSPACE_JS,
        WALKIN_MEDIA_JS,
        FLOORPLAN_WALKTHROUGH_JS,
        PDF_STUDIO_JS,
        BUYER_COPILOT_JS,
        REPORT_MOTION_JS,
        REPORT_DASHBOARD_JS,
        WEATHER_WIDGET_JS,
        SOLAR_WIDGET_JS,
        NOISE_WIDGET_JS,
        RAINFALL_MOISTURE_WIDGET_JS,
        WATER_ORIGIN_WIDGET_JS,
    ]
    .join("\n;\n");

    let shell_css_bytes = shell_css.into_bytes();
    let i18next_bytes = I18NEXT_JS.as_bytes().to_vec();
    let i18n_res_bytes = i18n_res_js.into_bytes();
    let report_app_bytes = report_app_js.into_bytes();
    let report_widgets_bytes = report_widgets_js.into_bytes();

    let shell_css_filename = format!("report-shell.{}.css", hash_static_asset_bytes(&shell_css_bytes));
    let i18next_js_filename = format!("i18next.{}.js", hash_static_asset_bytes(&i18next_bytes));
    let i18n_res_js_filename = format!("i18n-res.{}.js", hash_static_asset_bytes(&i18n_res_bytes));
    let report_app_js_filename = format!("report-app.{}.js", hash_static_asset_bytes(&report_app_bytes));
    let report_widgets_js_filename = format!(
        "report-widgets.{}.js",
        hash_static_asset_bytes(&report_widgets_bytes)
    );

    let entries = vec![
        ExternalizedAssetEntry {
            logical_name: "report-shell.css",
            filename: shell_css_filename.clone(),
            content_type: "text/css; charset=utf-8",
            bytes: shell_css_bytes,
        },
        ExternalizedAssetEntry {
            logical_name: "i18next.js",
            filename: i18next_js_filename.clone(),
            content_type: "application/javascript; charset=utf-8",
            bytes: i18next_bytes,
        },
        ExternalizedAssetEntry {
            logical_name: "i18n-res.js",
            filename: i18n_res_js_filename.clone(),
            content_type: "application/javascript; charset=utf-8",
            bytes: i18n_res_bytes,
        },
        ExternalizedAssetEntry {
            logical_name: "report-app.js",
            filename: report_app_js_filename.clone(),
            content_type: "application/javascript; charset=utf-8",
            bytes: report_app_bytes,
        },
        ExternalizedAssetEntry {
            logical_name: "report-widgets.js",
            filename: report_widgets_js_filename.clone(),
            content_type: "application/javascript; charset=utf-8",
            bytes: report_widgets_bytes,
        },
    ];

    ExternalizedReportAssets {
        shell_css_filename,
        i18next_js_filename,
        i18n_res_js_filename,
        report_app_js_filename,
        report_widgets_js_filename,
        entries,
        shell_template_html: shell_html,
    }
}

static EXTERNALIZED_REPORT_ASSETS: Lazy<ExternalizedReportAssets> =
    Lazy::new(build_externalized_report_assets);

/// Returns the precomputed content-hashed static asset bundle for report pages.
pub fn externalized_report_assets() -> &'static ExternalizedReportAssets {
    &EXTERNALIZED_REPORT_ASSETS
}

/// Resolves an embedded content-hashed static asset by filename (e.g. `report-app.<hash>.js`)
/// for local fallback serving at `GET /static/:filename` (`Cache-Control: public, max-age=31536000, immutable`).
pub fn resolve_embedded_static_asset(filename: &str) -> Option<(&'static str, &'static [u8])> {
    let clean = filename.trim();
    if clean.is_empty() || clean.contains('/') || clean.contains('\\') || clean.contains("..") {
        return None;
    }
    EXTERNALIZED_REPORT_ASSETS
        .entries
        .iter()
        .find(|e| e.filename == clean)
        .map(|e| (e.content_type, e.bytes.as_slice()))
}

/// Exports all content-hashed report static assets (plus optional extra assets such as Cloud
/// `commercial-ui.<hash>.js`) and a `manifest.json` to `out_dir` for Cloudflare Workers Static Assets.
pub fn export_externalized_static_assets(
    out_dir: &Path,
    extra_assets: &[(&str, &str, &[u8])],
) -> anyhow::Result<serde_json::Value> {
    std::fs::create_dir_all(out_dir)?;
    let mut manifest = serde_json::Map::new();
    let mut total_bytes = 0usize;
    for entry in &EXTERNALIZED_REPORT_ASSETS.entries {
        let dest = out_dir.join(&entry.filename);
        std::fs::write(&dest, &entry.bytes)?;
        total_bytes += entry.bytes.len();
        manifest.insert(
            entry.logical_name.to_string(),
            serde_json::json!({
                "filename": entry.filename,
                "url": format!("/static/{}", entry.filename),
                "contentType": entry.content_type,
                "bytes": entry.bytes.len(),
            }),
        );
    }
    for &(stem, content_type, bytes) in extra_assets {
        let ext = if content_type.contains("css") { "css" } else { "js" };
        let hash = hash_static_asset_bytes(bytes);
        let filename = format!("{stem}.{hash}.{ext}");
        let dest = out_dir.join(&filename);
        std::fs::write(&dest, bytes)?;
        total_bytes += bytes.len();
        manifest.insert(
            format!("{stem}.{ext}"),
            serde_json::json!({
                "filename": filename,
                "url": format!("/static/{filename}"),
                "contentType": content_type,
                "bytes": bytes.len(),
            }),
        );
    }
    let summary = serde_json::json!({
        "ok": true,
        "fileCount": manifest.len(),
        "totalBytes": total_bytes,
        "assets": manifest,
    });
    std::fs::write(
        out_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&summary)?,
    )?;
    Ok(summary)
}

/// Renders the thin HTML report shell referencing content-hashed static assets served from
/// Cloudflare Workers Static Assets (or `/static/*` fallback), cutting static HTML payload by >99%.
pub fn render_report_html_externalized(
    report: &Value,
    brand_name: &str,
    brand_domain: &str,
    static_base_url: &str,
    extra_script_url: Option<&str>,
) -> String {
    let eff_name = effective_brand_name(brand_name);
    let eff_domain = effective_brand_domain(brand_domain);
    let display_addr = report
        .pointer("/meta/displayAddress")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Property");

    let title = format!("{display_addr} — {eff_name} Property Intelligence Report");
    let desc = format!(
        "Value, upside/downside, hazards, pollution, neighborhood, buyer diligence and feng shui for {display_addr}"
    );

    let mut sanitized =
        if report.get("propertyFeatures").is_none() || report.get("propertyTags").is_none() {
            let mut with_features = report.clone();
            crate::modules::property_features::attach_property_features_and_tags(&mut with_features);
            sanitize_report_for_html(&with_features)
        } else {
            sanitize_report_for_html(report)
        };
    localize_report_value_for_brand(&mut sanitized, eff_name, eff_domain);

    let wordmark_html = crate::shared::format_brand_wordmark_html(eff_name);
    let raw_json = serde_json::to_string(&sanitized).unwrap_or_else(|_| "{}".to_string());
    let safe_json = safe_inline_json(&raw_json);
    let esc_title = encode_double_quoted_attribute(&title);
    let esc_desc = encode_double_quoted_attribute(&desc);
    let esc_brand_name = encode_double_quoted_attribute(eff_name);
    let esc_brand_domain = encode_double_quoted_attribute(eff_domain);
    let brand_name_js = safe_inline_json(
        &serde_json::to_string(eff_name).unwrap_or_else(|_| "\"Open Estate\"".into()),
    );
    let brand_domain_js = safe_inline_json(
        &serde_json::to_string(eff_domain).unwrap_or_else(|_| "\"open-estate.local\"".into()),
    );

    let base = sanitize_static_base_url(static_base_url);
    let ext = externalized_report_assets();
    let css_url = format!("{base}/static/{}", ext.shell_css_filename);
    let i18next_url = format!("{base}/static/{}", ext.i18next_js_filename);
    let i18n_res_url = format!("{base}/static/{}", ext.i18n_res_js_filename);
    let app_url = format!("{base}/static/{}", ext.report_app_js_filename);
    let widgets_url = format!("{base}/static/{}", ext.report_widgets_js_filename);
    let extra_tag = match extra_script_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url)
            if !url
                .chars()
                .any(|c| matches!(c, '"' | '\'' | '<' | '>' | ' ' | '\r' | '\n')) =>
        {
            format!("\n<script src=\"{url}\"></script>")
        }
        _ => String::new(),
    };

    ext.shell_template_html
        .replace("__REPORT_TITLE__", esc_title.as_ref())
        .replace("__REPORT_DESC__", esc_desc.as_ref())
        .replace("__REPORT_BRAND_WORDMARK__", wordmark_html.as_str())
        .replace("__REPORT_BRAND_NAME__", esc_brand_name.as_ref())
        .replace("__REPORT_BRAND_DOMAIN__", esc_brand_domain.as_ref())
        .replace("__REPORT_BRAND_NAME_JSON__", brand_name_js.as_str())
        .replace("__REPORT_BRAND_DOMAIN_JSON__", brand_domain_js.as_str())
        .replace("__STATIC_SHELL_CSS_URL__", &css_url)
        .replace("__STATIC_I18NEXT_JS_URL__", &i18next_url)
        .replace("__STATIC_I18N_RES_JS_URL__", &i18n_res_url)
        .replace("__STATIC_REPORT_APP_JS_URL__", &app_url)
        .replace("__STATIC_REPORT_WIDGETS_JS_URL__", &widgets_url)
        .replace("__STATIC_EXTRA_SCRIPT_TAG__", &extra_tag)
        .replace("__REPORT_JSON__", safe_json.as_str())
}

/// Injects `report` JSON and vendored `i18next` bundles into `assets/template.html` safely.
pub fn render_report_html(report: &Value) -> String {
    render_report_html_with_brand(report, "Open Estate", "open-estate.local")
}

/// Injects `report` JSON, vendored `i18next` bundles, and configurable white-label branding.
pub fn render_report_html_with_brand(
    report: &Value,
    brand_name: &str,
    brand_domain: &str,
) -> String {
    let eff_name = effective_brand_name(brand_name);
    let eff_domain = effective_brand_domain(brand_domain);
    let display_addr = report
        .pointer("/meta/displayAddress")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Property");

    let title = format!("{display_addr} — {eff_name} Property Intelligence Report");
    let desc = format!(
        "Value, upside/downside, hazards, pollution, neighborhood, buyer diligence and feng shui for {display_addr}"
    );

    let mut sanitized =
        if report.get("propertyFeatures").is_none() || report.get("propertyTags").is_none() {
            let mut with_features = report.clone();
            crate::modules::property_features::attach_property_features_and_tags(&mut with_features);
            sanitize_report_for_html(&with_features)
        } else {
            sanitize_report_for_html(report)
        };
    localize_report_value_for_brand(&mut sanitized, eff_name, eff_domain);
    let wordmark_html = crate::shared::format_brand_wordmark_html(eff_name);
    let raw_json = serde_json::to_string(&sanitized).unwrap_or_else(|_| "{}".to_string());
    let safe_json = safe_inline_json(&raw_json);
    let esc_title = encode_double_quoted_attribute(&title);
    let esc_desc = encode_double_quoted_attribute(&desc);
    let esc_brand_name = encode_double_quoted_attribute(eff_name);
    let esc_brand_domain = encode_double_quoted_attribute(eff_domain);
    let brand_name_js = safe_inline_json(
        &serde_json::to_string(eff_name).unwrap_or_else(|_| "\"Open Estate\"".into()),
    );
    let brand_domain_js = safe_inline_json(
        &serde_json::to_string(eff_domain).unwrap_or_else(|_| "\"open-estate.local\"".into()),
    );

    let custom_i18n_owned = if eff_name != "Open Estate" || eff_domain != "open-estate.local" {
        Some((
            safe_inline_json(&localize_i18n_json_for_brand(
                I18N_EN_JSON,
                eff_name,
                eff_domain,
            )),
            safe_inline_json(&localize_i18n_json_for_brand(
                I18N_ZH_JSON,
                eff_name,
                eff_domain,
            )),
            safe_inline_json(&localize_i18n_json_for_brand(
                I18N_ES_JSON,
                eff_name,
                eff_domain,
            )),
        ))
    } else {
        None
    };
    let custom_i18n_refs = custom_i18n_owned
        .as_ref()
        .map(|(en, zh, es)| (en.as_str(), zh.as_str(), es.as_str()));

    if let Some(dir) = resolve_live_assets_dir() {
        get_live_compiled_template(&dir).render(
            esc_title.as_ref(),
            esc_desc.as_ref(),
            wordmark_html.as_str(),
            esc_brand_name.as_ref(),
            esc_brand_domain.as_ref(),
            brand_name_js.as_str(),
            brand_domain_js.as_str(),
            custom_i18n_refs,
            safe_json.as_str(),
        )
    } else {
        COMPILED_EMBEDDED_TEMPLATE.render(
            esc_title.as_ref(),
            esc_desc.as_ref(),
            wordmark_html.as_str(),
            esc_brand_name.as_ref(),
            esc_brand_domain.as_ref(),
            brand_name_js.as_str(),
            brand_domain_js.as_str(),
            custom_i18n_refs,
            safe_json.as_str(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::ExtensionHub;
    use serde_json::json;

    #[test]
    fn normalize_stored_report_strips_offline_broadband_fabrication_and_is_idempotent() {
        let mut rep = json!({
            "meta": { "address": "742 Synth Ave, Synth City, CA 95008" },
            "geo": { "state": "CA", "county": "Santa Clara County", "countyFips": "06085" },
            "facts": { "listPrice": 2_450_000 },
            "buyerDiligence": {
                "connectivity": {
                    "status": "offline_deterministic_fallback",
                    "fiberLikely": true,
                    "broadbandCatalog": { "carriers": ["Modeled Fiber"] },
                    "fcc": { "status": "heuristic", "confidence": "high" }
                }
            }
        });

        assert!(normalize_stored_report(&mut rep));
        let conn = &rep["buyerDiligence"]["connectivity"];
        assert!(conn["fiberLikely"].is_null());
        assert!(conn["broadbandCatalog"].is_null());
        assert_eq!(conn["fcc"]["status"], "not_queried");

        // Second pass must be a strict no-op (idempotent)
        assert!(!normalize_stored_report(&mut rep));
    }

    #[test]
    fn apply_runtime_module_filter_respects_disabled_modules() {
        let hub = ExtensionHub::new_default();
        let base_report = json!({
            "buyerLivingIntel": {
                "mobile5gCoverage": { "5g": true },
                "electrificationPayback": { "roiYears": 6.2 },
                "walkScore": 65
            },
            "titleLegalRadar": { "overallRadarStatus": "screened_verify_prelim" },
            "titleInsuranceAndDeed": { "status": "ok" },
            "modules": {
                "buyerLivingIntel": {
                    "data": {
                        "mobile5gCoverage": { "5g": true },
                        "electrificationPayback": { "roiYears": 6.2 }
                    }
                },
                "titleLegalRadar": { "data": { "overallRadarStatus": "screened_verify_prelim" } },
                "titleInsuranceAndDeed": { "data": { "status": "ok" } }
            }
        });

        // 1. Disabling `buyer_diligence` nulls top-level fields and marks module entries disabled
        hub.set_module_enabled("buyer_diligence", false).unwrap();
        let mut r1 = base_report.clone();
        apply_runtime_module_filter(&mut r1, &hub.snapshot());
        assert!(r1.get("titleLegalRadar").is_some_and(Value::is_null));
        assert!(r1.get("titleInsuranceAndDeed").is_some_and(Value::is_null));
        assert_eq!(
            r1.pointer("/modules/titleLegalRadar/disabled"),
            Some(&json!(true))
        );
        assert!(r1
            .pointer("/modules/titleLegalRadar/data")
            .is_some_and(Value::is_null));
        assert_eq!(
            r1.pointer("/modules/titleInsuranceAndDeed/disabled"),
            Some(&json!(true))
        );
        assert!(r1
            .pointer("/modules/titleInsuranceAndDeed/data")
            .is_some_and(Value::is_null));

        // 2. Disabling `utilities_broadband` nulls mobile5gCoverage + electrificationPayback inside buyerLivingIntel
        hub.set_module_enabled("buyer_diligence", true).unwrap();
        hub.set_module_enabled("utilities_broadband", false).unwrap();
        let mut r2 = base_report.clone();
        apply_runtime_module_filter(&mut r2, &hub.snapshot());
        assert!(r2
            .pointer("/buyerLivingIntel/mobile5gCoverage")
            .is_some_and(|v| v.is_null()));
        assert!(r2
            .pointer("/buyerLivingIntel/electrificationPayback")
            .is_some_and(|v| v.is_null()));
        assert!(r2
            .pointer("/modules/buyerLivingIntel/data/mobile5gCoverage")
            .is_some_and(|v| v.is_null()));

        // 3. Disabling `neighborhood_livability` nulls buyerLivingIntel and marks its module entry disabled
        hub.set_module_enabled("neighborhood_livability", false).unwrap();
        let mut r3 = base_report;
        apply_runtime_module_filter(&mut r3, &hub.snapshot());
        assert!(r3.get("buyerLivingIntel").is_some_and(Value::is_null));
        assert_eq!(
            r3.pointer("/modules/buyerLivingIntel/disabled"),
            Some(&json!(true))
        );
        assert!(r3
            .pointer("/modules/buyerLivingIntel/data")
            .is_some_and(Value::is_null));
    }

    #[test]
    fn apply_runtime_module_filter_strips_nws_weather_when_disabled() {
        let hub = ExtensionHub::new_default();
        let report_with_weather = json!({
            "modules": {
                "hazards": {
                    "data": {
                        "flood": { "zone": "X" },
                        "weather": { "office": "MTR", "radarStation": "KMUX" }
                    }
                }
            }
        });

        let mut r_enabled = report_with_weather.clone();
        apply_runtime_module_filter(&mut r_enabled, &hub.snapshot());
        assert!(r_enabled
            .pointer("/modules/hazards/data/weather/office")
            .is_some());
        assert!(r_enabled.get("nwsWeatherDisabled").is_none());

        hub.enable("nws_weather", false).unwrap();
        let mut r_disabled = report_with_weather;
        apply_runtime_module_filter(&mut r_disabled, &hub.snapshot());
        assert!(r_disabled
            .pointer("/modules/hazards/data/weather")
            .is_none());
        assert_eq!(
            r_disabled.pointer("/modules/hazards/data/flood/zone"),
            Some(&json!("X"))
        );
        assert_eq!(r_disabled.get("nwsWeatherDisabled"), Some(&json!(true)));
    }

    #[test]
    fn apply_runtime_module_filter_strips_wave2_extensions_when_disabled() {
        let hub = ExtensionHub::new_default();
        let base = json!({
            "solarPotential": { "recommendedKw": 6.56 },
            "liquidityAndRateStress": { "baseNoteRatePct": 6.5 },
            "evElectrification": { "extensionId": "ev_fast_chargers_electrification" },
            "insurance": {
                "fireProtection": { "isoPpcProxy": { "ppcClass": 3 } },
                "mapLayers": [{ "id": "fire-protection", "features": [] }]
            },
            "remodelAndRebuild": {
                "pipelineRowEasements": { "extensionId": "pipeline_row_easements" },
                "mapLayers": [{ "id": "pipeline-easements", "features": [] }]
            },
            "buyerDiligence": {
                "closingContingencyCalendar": { "state": "CA" },
                "cashToClose": { "closingContingencyCalendar": { "state": "CA" } },
                "connectivity": { "mobile5gCoverage": { "h3Id": "88283472a7fffff" } },
                "mapLayers": [{ "id": "fcc-mobile-5g-h3", "features": [] }]
            },
            "buyerLivingIntel": {
                "mobile5gCoverage": { "available": true },
                "evElectrification": { "extensionId": "ev_fast_chargers_electrification" },
                "todRezoningRadar": { "extensionId": "planning_rezoning_radar" },
                "cellTowers": { "extensionId": "fcc_asr_cell_towers" },
                "mapLayers": [
                    { "id": "fcc-mobile-5g-h3", "features": [] },
                    { "id": "ev-chargers", "features": [] },
                    { "id": "tod-transit-stops", "features": [] },
                    { "id": "fcc-cell-towers", "features": [] }
                ]
            },
            "modules": {
                "solar": { "data": { "recommendedKw": 6.56 }, "warnings": [] },
                "valuation": { "data": { "liquidityAndRateStress": { "baseNoteRatePct": 6.5 } } },
                "hazards": {
                    "data": {
                        "rainfall": { "annualNormalIn": 16.2 },
                        "soilMoisture": { "drainageClass": "Well drained" }
                    }
                },
                "environment": {
                    "data": {
                        "noise": {
                            "extensions": {
                                "faaFlight": { "estLdnDba": 52.0 },
                                "highwayTraffic": { "estLdnDba": 58.0 },
                                "railTransit": { "estLdnDba": 49.0 },
                                "militaryAirspace": { "estLdnDba": 41.0 }
                            }
                        },
                        "mapLayers": [
                            { "id": "noise-flight-corridors", "features": [] },
                            { "id": "noise-highway-aadt", "features": [] },
                            { "id": "noise-rail-lines", "features": [] },
                            { "id": "noise-rail-crossings", "features": [] },
                            { "id": "noise-military-airspace", "features": [] },
                            { "id": "env-npl", "features": [] }
                        ]
                    }
                }
            }
        });

        for ext in [
            "rainfall_climatology",
            "usda_soil_moisture",
            "faa_flight_noise",
            "highway_traffic_noise",
            "rail_transit_noise",
            "military_airspace_noise",
            "solar_potential",
            "fire_protection_hydrants",
            "ev_fast_chargers_electrification",
            "pipeline_row_easements",
            "fcc_mobile_5g",
            "planning_rezoning_radar",
            "fcc_asr_cell_towers",
            "closing_contingency_calendar",
            "market_liquidity_stress",
        ] {
            hub.enable(ext, false).unwrap();
        }

        let mut filtered = base;
        apply_runtime_module_filter(&mut filtered, &hub.snapshot());

        assert!(filtered.pointer("/modules/hazards/data/rainfall").is_none());
        assert!(filtered.pointer("/modules/hazards/data/soilMoisture").is_none());
        assert_eq!(filtered.get("rainfallClimatologyDisabled"), Some(&json!(true)));
        assert_eq!(filtered.get("usdaSoilMoistureDisabled"), Some(&json!(true)));
        assert_eq!(filtered.get("solarPotentialDisabled"), Some(&json!(true)));
        assert!(filtered.get("solarPotential").is_none());
        assert_eq!(filtered.pointer("/modules/solar/disabled"), Some(&json!(true)));
        assert!(filtered.pointer("/modules/environment/data/noise/extensions/faaFlight").is_none());
        assert!(filtered.pointer("/modules/environment/data/noise/extensions/highwayTraffic").is_none());
        assert!(filtered.pointer("/modules/environment/data/noise/extensions/railTransit").is_none());
        assert!(filtered.pointer("/modules/environment/data/noise/extensions/militaryAirspace").is_none());
        assert_eq!(
            filtered
                .pointer("/modules/environment/data/mapLayers")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(1)
        );
        assert!(filtered.pointer("/insurance/fireProtection").is_none());
        assert!(filtered.pointer("/remodelAndRebuild/pipelineRowEasements").is_some_and(Value::is_null));
        assert!(filtered.get("evElectrification").is_none());
        assert!(filtered.pointer("/buyerLivingIntel/evElectrification").is_none());
        assert!(filtered.pointer("/buyerLivingIntel/todRezoningRadar").is_none());
        assert!(filtered.pointer("/buyerLivingIntel/cellTowers").is_none());
        assert!(filtered.pointer("/buyerLivingIntel/mobile5gCoverage").is_some_and(Value::is_null));
        assert_eq!(
            filtered
                .pointer("/buyerLivingIntel/mapLayers")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(0)
        );
        assert!(filtered.pointer("/buyerDiligence/closingContingencyCalendar").is_none());
        assert!(filtered.pointer("/valuation/liquidityAndRateStress").is_none());
        assert!(filtered.pointer("/modules/valuation/data/liquidityAndRateStress").is_none());
    }

    #[test]
    fn report_template_layout_satisfies_reorg_and_summary_removal_invariants() {
        // 1. Auto-generated summary blurb (#verdictFindingLine) is deleted from template & workspace JS
        assert!(
            !REPORT_TEMPLATE_HTML.contains("id=\"verdictFindingLine\""),
            "template.html must not contain #verdictFindingLine"
        );
        assert!(
            !REPORT_WORKSPACE_JS.contains("verdictFindingLine"),
            "report_workspace.js must not build #verdictFindingLine"
        );
        assert!(
            !REPORT_WORKSPACE_JS.contains("Estimated near "),
            "report_workspace.js must not contain the deleted summary blurb text"
        );

        // 2. Solar section sits inside #qDrawerLiving ("What is it like to live here?"), NOT #qDrawerPotential
        let living_start = REPORT_TEMPLATE_HTML
            .find("id=\"qDrawerLiving\"")
            .expect("qDrawerLiving");
        let pot_start = REPORT_TEMPLATE_HTML
            .find("id=\"qDrawerPotential\"")
            .expect("qDrawerPotential");
        let pot_end = REPORT_TEMPLATE_HTML[pot_start..]
            .find("</article>")
            .map(|o| pot_start + o)
            .expect("qDrawerPotential closing article");
        let living_slice = &REPORT_TEMPLATE_HTML[living_start..pot_start];
        let pot_slice = &REPORT_TEMPLATE_HTML[pot_start..pot_end];
        assert!(
            living_slice.contains("<section id=\"solar\" class=\"sec\"></section>"),
            "#solar must be inside #qDrawerLiving"
        );
        assert!(
            !pot_slice.contains("<section id=\"solar\""),
            "#solar must be removed from #qDrawerPotential"
        );

        // 3. Dedicated lazy section guard + ready status never renders fallback stub
        assert!(REPORT_TEMPLATE_HTML.contains("'solar',"));
        assert!(!REPORT_TEMPLATE_HTML.contains("This section is ready."));
        assert!(REPORT_TEMPLATE_HTML.contains("status === 'ready' || status === 'succeeded'"));

        // 4. Natural Hazards checklist and Origin of Water hook live in #risk (Climate & seismic)
        assert!(REPORT_TEMPLATE_HTML.contains("id=\"climateNaturalHazardChecks\""));
        assert!(REPORT_TEMPLATE_HTML.contains("window.OpenEstateWaterOrigin?.mount?.()"));
        assert!(REPORT_TEMPLATE_HTML.contains("__WATER_ORIGIN_WIDGET_JS__"));
    }

    #[test]
    fn report_summary_removes_flags_and_public_record_checks_completely() {
        assert!(
            !REPORT_TEMPLATE_HTML.contains("id=\"verdictFlagsChecks\""),
            "template.html must not render #verdictFlagsChecks in summary"
        );
        assert!(
            !REPORT_WORKSPACE_JS.contains("verdictFlagsChecks"),
            "report_workspace.js must not populate #verdictFlagsChecks"
        );
        assert!(
            !REPORT_WORKSPACE_JS.contains("Flags & Public-Record Checks"),
            "report_workspace.js must not render 'Flags & Public-Record Checks' title"
        );
        assert!(
            REPORT_TEMPLATE_HTML.contains("id=\"climateNaturalHazardChecks\""),
            "Natural Hazards Screening inside #risk must remain intact"
        );
    }

    #[test]
    fn report_debug_mode_gates_unverified_warnings_and_api_errors_behind_query_flag() {
        assert!(
            OPEN_ESTATE_CORE_JS.contains("isDebugModeEnabled"),
            "open_estate_core.js must export isDebugModeEnabled()"
        );
        assert!(
            REPORT_TEMPLATE_HTML.contains("dataset.debug="),
            "template.html early bootstrap must set html[data-debug] from ?debug=true"
        );
        assert!(
            REPORT_WORKSPACE_JS.contains("function isDebugModeOn()"),
            "report_workspace.js must expose isDebugModeOn() helper"
        );
        assert!(
            REPORT_TEMPLATE_HTML.contains("isDebugModeEnabled() && warn.length"),
            "Warnings & data gaps section must only render when ?debug=true is enabled"
        );
        assert!(
            WATER_ORIGIN_WIDGET_JS.contains("isDebugModeEnabled"),
            "water_origin_widget.js must gate completely unverified mount behind ?debug=true"
        );
        assert!(
            SOLAR_WIDGET_JS.contains("isDebugModeEnabled"),
            "solar_widget.js must gate unavailable state behind ?debug=true"
        );
        assert!(
            HOUSE3D_JS.contains("isDebugModeEnabled"),
            "house3d.js must gate #h3dWarn behind ?debug=true"
        );
    }

    #[test]
    fn externalized_static_assets_shrink_html_shell_and_match_cloudflare_manifest() {
        let rep = json!({
            "meta": { "slug": "100-synthmain-st-san-jose-ca-95118", "displayAddress": "100 Synthmain St, San Jose, CA 95118" },
            "geo": { "state": "CA", "city": "San Jose", "zip": "95118" },
            "facts": { "listPrice": 1_500_000 }
        });
        let inline_html = render_report_html_with_brand(&rep, "HomeScope", "homescope.example");
        let external_html = render_report_html_externalized(
            &rep,
            "HomeScope",
            "homescope.example",
            "",
            Some("/static/commercial-ui.deadbeef1234.js"),
        );

        // Externalized HTML must cut the ~3.5 MiB static shell by >95%
        assert!(
            inline_html.len() > 2_500_000,
            "expected large inline HTML baseline, got {} B",
            inline_html.len()
        );
        assert!(
            external_html.len() < 120_000,
            "externalized HTML shell should be tiny, got {} B",
            external_html.len()
        );
        let ext = externalized_report_assets();
        assert!(external_html.contains(&format!("/static/{}", ext.shell_css_filename)));
        assert!(external_html.contains(&format!("/static/{}", ext.i18next_js_filename)));
        assert!(external_html.contains(&format!("/static/{}", ext.i18n_res_js_filename)));
        assert!(external_html.contains(&format!("/static/{}", ext.report_app_js_filename)));
        assert!(external_html.contains(&format!("/static/{}", ext.report_widgets_js_filename)));
        assert!(external_html.contains("/static/commercial-ui.deadbeef1234.js"));
        assert!(external_html.contains("window.__OE_TPL_BRAND__=\"HomeScope\""));
        assert!(external_html.contains("id=\"report-data\""));

        // All 5 content-hashed bundles must resolve cleanly and reject path traversal
        for entry in &ext.entries {
            let (ct, bytes) = resolve_embedded_static_asset(&entry.filename)
                .expect("embedded static asset must resolve");
            assert_eq!(ct, entry.content_type);
            assert_eq!(bytes.len(), entry.bytes.len());
            assert!(bytes.len() > 1024);
        }
        assert!(resolve_embedded_static_asset("../etc/passwd").is_none());
        assert!(resolve_embedded_static_asset("static/foo.js").is_none());

        // If `cloudflare/dist-assets/static/manifest.json` exists, verify 100% hash parity with Node builder
        let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../cloudflare/dist-assets/static/manifest.json");
        if let Ok(raw) = std::fs::read_to_string(&manifest_path) {
            let manifest: Value = serde_json::from_str(&raw).expect("valid CF manifest.json");
            for entry in &ext.entries {
                let cf_file = manifest["staticAssets"][entry.logical_name]["filename"]
                    .as_str()
                    .unwrap_or("");
                assert_eq!(
                    cf_file, entry.filename,
                    "Cloudflare static asset hash mismatch for {}",
                    entry.logical_name
                );
            }
        }
    }
}
