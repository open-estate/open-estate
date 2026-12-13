//! Property Copilot Conversational Workflow Engine (`buyer_copilot`).
//!
//! Implements the role-aware Open Estate AI workflow:
//!   0. Address Validation, Honest Basic Info & Listing Status Gate (`for_sale` vs.
//!      "Not currently listed" soft notice; hard errors reserved for invalid addresses).
//!   1. Comps & Pricing (`Function 1`): Strict Appendix sold-comp table (`90%–110% sqft`,
//!      similar age, same property type, `<= 3 mo`, `<= 1 mi`) with 1-click sparse fallback
//!      (`80%–120% sqft`, `<= 6 mo`, `<= 2 mi`), session-pinned `compSetId`, and three
//!      independent non-linear follow-ups reusing the exact same comp set:
//!        - Comp-based Price Estimate (range + confidence level)
//!        - Similar Active Listings (`+-15% sqft`, `<= 2 mi`)
//!        - Recently Sold or Pending
//!   2. Disclosures Priority Reader (`Function 2`): Coupled with `crate::ai::packet_review`
//!      (`priorityReading` in strict `1..=6` order, explicit missing-document reporting,
//!      concise Red Flags list, standing non-advice disclaimer, and source-document audit log).
//!   3. Guided Offer Builder (`Function 3`): 6-group guided form with jurisdiction-backed
//!      city/county transfer tax & title/escrow custom lookup defaults (`rates_and_costs`),
//!      editable `2.5%` default buyer-agent commission, running inline-editable summary after
//!      every answer, and non-binding printable Offer Summary for buyer & agent review.

use crate::db::ListingRow;
use crate::property::facts::is_synthetic_comp_value;
use crate::property::mls::classify_asset_class;
use crate::registry::rates_and_costs::{estimate_transfer_tax_schedule, lookup_who_pays};
use crate::shared::{fmt_usd, haversine_mi, round_n};
use chrono::{NaiveDate, Utc};
use html_escape::encode_text;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub const COPILOT_STANDING_DISCLAIMER: &str = "Informational research only — not legal advice, tax advice, real-estate brokerage advice, a home inspection, or a licensed real-estate appraisal.";

pub const OFFER_SUMMARY_DISCLAIMER: &str = "INFORMATIONAL OFFER SUMMARY FOR BUYER & AGENT REVIEW ONLY — THIS IS NOT A SIGNED OR BINDING PURCHASE CONTRACT, LEGAL ADVICE, OR A LICENSED APPRAISAL.";

pub const RENTER_NEGOTIATION_DISCLAIMER: &str = "INFORMATIONAL RENT & LEASE NEGOTIATION DRAFT FOR RENTER REVIEW ONLY — THIS IS NOT A SIGNED OR BINDING LEASE CONTRACT, LEGAL ADVICE, OR TENANT-COUNSEL REPRESENTATION. VERIFY ALL TERMS, LOCAL RENT-CONTROL ORDINANCES, AND STATUTORY DISCLOSURES IN WRITING BEFORE SIGNING.";

pub const POST_NAR_BUYER_BROKER_NOTICE: &str = "Post-NAR Settlement Notice: Buyer-broker compensation is 100% negotiable, is never fixed by law or any MLS/association, and MLS-participating agents working with a buyer generally require a written Buyer-Broker Representation Agreement specifying compensation terms before touring a home. Any seller-paid buyer-broker compensation or concession must be explicitly negotiated in the purchase contract.";

pub const TRANSFER_TAX_CUSTOMARINESS_DISCLAIMER: &str = "State, County & City Transfer-Tax Customariness Disclaimer: Pre-filled transfer-tax schedules and buyer/seller closing-fee splits reflect general regional custom for informational modeling only, not statutory mandates. Actual documentary/conveyance tax rates (including tiered municipal measures and exemptions) and fee allocations are negotiable in the purchase contract and must be verified with your escrow officer, licensed broker, or real-estate/tax attorney.";

/// Normalizes an optional assistant role into `"buyer"`, `"renter"`, `"seller"`, `"agent"`, or `"unset"`.
pub fn normalize_copilot_role(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "buyer" => "buyer",
        "renter" | "tenant" | "lessee" => "renter",
        "seller" => "seller",
        "agent" | "broker" | "realtor" => "agent",
        _ => "unset",
    }
}

/// Returns the 3-item renter quick-action menu mirroring the buyer Copilot action menu.
pub fn build_renter_action_menu() -> Value {
    json!([
        {
            "id": "renter_fair_rent",
            "number": 1,
            "title": "Fair-Rent & Comps Check",
            "subtitle": "Compare asking rent vs. local comps, net-effective rent, true all-in monthly burn & scam check"
        },
        {
            "id": "renter_lease_habitability",
            "number": 2,
            "title": "Lease & Habitability Reader",
            "subtitle": "Uploaded lease red flags + public-record rent control, foreclosure, code & noise checks"
        },
        {
            "id": "renter_tour_negotiation",
            "number": 3,
            "title": "Tour Checklist & Rent Negotiation",
            "subtitle": "Property-grounded in-person tour checklist & editable non-binding rent/concession draft"
        }
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeTypeBucket {
    SingleFamily,
    Condo,
    Townhouse,
    MultiFamily,
    Land,
    Commercial,
    Unknown,
}

impl HomeTypeBucket {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::SingleFamily => "Single-Family",
            Self::Condo => "Condo / Co-op",
            Self::Townhouse => "Townhouse",
            Self::MultiFamily => "Multi-Family (2–4 Unit)",
            Self::Land => "Land / Lot",
            Self::Commercial => "Commercial",
            Self::Unknown => "Residential",
        }
    }
}

pub fn normalize_home_type_bucket(raw: Option<&str>) -> HomeTypeBucket {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return HomeTypeBucket::Unknown;
    };
    let lc = s.to_ascii_lowercase();
    if lc.contains("town") || lc.contains("row") {
        HomeTypeBucket::Townhouse
    } else if lc.contains("condo")
        || lc.contains("co-op")
        || lc.contains("coop")
        || lc.contains("apart")
        || lc.contains("flat")
    {
        HomeTypeBucket::Condo
    } else if lc.contains("multi")
        || lc.contains("duplex")
        || lc.contains("triplex")
        || lc.contains("fourplex")
        || lc.contains("quad")
        || lc.contains("2-4")
    {
        HomeTypeBucket::MultiFamily
    } else if lc == "land" || lc.contains("vacant") || lc.contains("lot") {
        HomeTypeBucket::Land
    } else if lc.contains("commercial")
        || lc.contains("retail")
        || lc.contains("office")
        || lc.contains("industrial")
    {
        HomeTypeBucket::Commercial
    } else if lc.contains("single")
        || lc.contains("sfr")
        || lc.contains("detached")
        || lc == "house"
        || lc == "residential"
    {
        HomeTypeBucket::SingleFamily
    } else if let Some(ac) = classify_asset_class(Some(s)) {
        match ac.as_str() {
            "sfr" => HomeTypeBucket::SingleFamily,
            "condo" => HomeTypeBucket::Condo,
            "townhouse" => HomeTypeBucket::Townhouse,
            "multifamily" => HomeTypeBucket::MultiFamily,
            "commercial_land" | "agricultural_farm" => HomeTypeBucket::Land,
            "cre" => HomeTypeBucket::Commercial,
            _ => HomeTypeBucket::Unknown,
        }
    } else {
        HomeTypeBucket::Unknown
    }
}

fn types_compatible(subj: HomeTypeBucket, cand: HomeTypeBucket) -> bool {
    if subj == HomeTypeBucket::Unknown || cand == HomeTypeBucket::Unknown {
        return true;
    }
    subj == cand
}

fn norm_addr_dedup_key(addr: &str) -> String {
    let head = addr.split(',').next().unwrap_or(addr).trim();
    head.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn parse_iso_date_prefix(raw: &str) -> Option<NaiveDate> {
    let t = raw.trim();
    if t.len() < 10 {
        return None;
    }
    NaiveDate::parse_from_str(&t[..10], "%Y-%m-%d").ok()
}

fn resolve_reference_date(report: Option<&Value>) -> NaiveDate {
    if let Some(rep) = report {
        for ptr in ["/facts/asOf", "/facts/valuationAsOf", "/meta/generatedAt"] {
            if let Some(ds) = rep.pointer(ptr).and_then(|v| v.as_str()) {
                if let Some(dt) = parse_iso_date_prefix(ds) {
                    return dt;
                }
            }
        }
    }
    Utc::now().date_naive()
}

fn opt_f64(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    val.as_f64()
        .or_else(|| val.as_i64().map(|i| i as f64))
        .or_else(|| {
            val.as_str()
                .and_then(|s| s.trim().replace(',', "").parse::<f64>().ok())
        })
        .filter(|x| x.is_finite())
}

fn opt_i64(v: Option<&Value>) -> Option<i64> {
    opt_f64(v).map(|x| x.round() as i64)
}

fn opt_pos_i64(v: Option<&Value>) -> Option<i64> {
    opt_i64(v).filter(|&x| x > 0)
}

/// Resolves normalized listing status (`"for_sale" | "pending" | "sold" | "off_market"`)
/// from a merged report / facts / DB listing row.
pub fn resolve_subject_listing_status(
    facts: &Value,
    valuation: Option<&Value>,
    db_row: Option<&ListingRow>,
) -> (&'static str, &'static str) {
    let raw_mls_status = facts
        .pointer("/mlsListing/status")
        .or_else(|| facts.get("listingStatus"))
        .or_else(|| facts.get("status"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if !raw_mls_status.is_empty() {
        if raw_mls_status.contains("pending")
            || raw_mls_status.contains("under contract")
            || raw_mls_status.contains("active under contract")
            || raw_mls_status.contains("contingent")
        {
            return ("pending", "Pending / Under Contract");
        }
        if raw_mls_status == "active"
            || raw_mls_status == "for sale"
            || raw_mls_status == "for_sale"
            || raw_mls_status.contains("coming soon")
            || (raw_mls_status.contains("active") && !raw_mls_status.contains("inactive"))
        {
            return ("for_sale", "Actively For Sale");
        }
        if raw_mls_status.contains("sold") || raw_mls_status.contains("closed") {
            return ("sold", "Recently Sold — Not Active");
        }
        if raw_mls_status.contains("off")
            || raw_mls_status.contains("inactive")
            || raw_mls_status.contains("expired")
            || raw_mls_status.contains("withdrawn")
            || raw_mls_status.contains("canceled")
        {
            return ("off_market", "Not Currently Listed");
        }
    }

    if let Some(row) = db_row {
        match row.status.as_str() {
            "for_sale" => return ("for_sale", "Actively For Sale"),
            "pending" => return ("pending", "Pending / Under Contract"),
            "sold" => return ("sold", "Recently Sold — Not Active"),
            "off_market" => return ("off_market", "Not Currently Listed"),
            _ => {}
        }
    }

    let explicit_for_sale = facts
        .get("forSale")
        .and_then(|v| v.as_bool())
        .or_else(|| valuation.and_then(|v| v.get("forSale")).and_then(|x| x.as_bool()));
    if explicit_for_sale == Some(true) {
        return ("for_sale", "Actively For Sale");
    }
    if opt_pos_i64(facts.get("listPrice").or_else(|| facts.pointer("/mlsListing/listPrice")))
        .is_some()
        && explicit_for_sale != Some(false)
    {
        return ("for_sale", "Actively For Sale");
    }

    ("off_market", "Not Currently Listed")
}

/// Builds the Stage-0 Property Status Card (`D -> E` or `D -> F`).
pub fn build_property_status_card(
    slug: &str,
    geo: &Value,
    facts: &Value,
    valuation: Option<&Value>,
    db_row: Option<&ListingRow>,
) -> Value {
    let (status_code, status_label) = resolve_subject_listing_status(facts, valuation, db_row);
    let on_market = status_code == "for_sale";

    let matched_address = geo
        .get("matchedAddress")
        .or_else(|| facts.get("address"))
        .and_then(|v| v.as_str())
        .or_else(|| db_row.map(|r| r.address.as_str()))
        .unwrap_or("")
        .to_string();

    let raw_ptype = facts
        .get("propertyType")
        .and_then(|v| v.as_str())
        .or_else(|| db_row.and_then(|r| r.property_type.as_deref()));
    let bucket = normalize_home_type_bucket(raw_ptype);
    let property_type_label = raw_ptype
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| bucket.as_label());

    let sqft = opt_pos_i64(facts.get("sqft")).or_else(|| db_row.and_then(|r| r.sqft).filter(|&x| x > 0));
    let lot_sqft = opt_pos_i64(facts.get("lotSqft"))
        .or_else(|| db_row.and_then(|r| r.lot_sqft).filter(|&x| x > 0));
    let beds = opt_f64(facts.get("beds"))
        .filter(|&x| x > 0.0)
        .or_else(|| db_row.and_then(|r| r.beds).filter(|&x| x > 0.0));
    let baths = opt_f64(facts.get("baths"))
        .filter(|&x| x > 0.0)
        .or_else(|| db_row.and_then(|r| r.baths).filter(|&x| x > 0.0));
    let year_built = opt_pos_i64(facts.get("yearBuilt"))
        .filter(|&y| y > 1700)
        .or_else(|| db_row.and_then(|r| r.year_built).filter(|&y| y > 1700));
    let hoa_monthly = opt_i64(facts.get("hoaMonthly"))
        .filter(|&h| h >= 0)
        .or_else(|| db_row.and_then(|r| r.hoa_monthly).filter(|&h| h >= 0));

    let list_price = opt_pos_i64(
        facts
            .get("listPrice")
            .or_else(|| facts.pointer("/mlsListing/listPrice")),
    )
    .or_else(|| {
        db_row.and_then(|r| {
            r.list_price
                .filter(|&p| p > 0)
                .or_else(|| if r.status == "for_sale" { r.price.filter(|&p| p > 0) } else { None })
        })
    });

    let last_sale_price = opt_pos_i64(facts.get("lastSalePrice"))
        .or_else(|| db_row.and_then(|r| r.sold_price).filter(|&p| p > 0));
    let last_sale_date = facts
        .get("lastSaleDate")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| db_row.and_then(|r| r.sold_date.clone()));
    let days_on_market = opt_i64(
        facts
            .pointer("/mlsListing/daysOnMarket")
            .or_else(|| facts.get("daysOnMarket")),
    )
    .filter(|&d| d >= 0)
    .or_else(|| db_row.and_then(|r| r.days_on_market).filter(|&d| d >= 0));

    let status_notice = if on_market {
        Value::Null
    } else if status_code == "pending" {
        json!("Not currently available as an active listing — this property is Pending / Under Contract. Basic property details from public & MLS records are shown below.")
    } else {
        json!("Not currently listed for sale on the active market. Basic property information from public records is shown below.")
    };

    let action_menu = if on_market {
        json!([
            {
                "id": "comps_pricing",
                "number": 1,
                "title": "Comps & Pricing",
                "subtitle": "Market comps table, comp-based price range, similar active listings & pending sales"
            },
            {
                "id": "disclosures",
                "number": 2,
                "title": "Disclosures Reader",
                "subtitle": "Upload .zip / PDFs (Inspection, Termite, Prelim Title, NHD, HOA, Permits) by priority"
            },
            {
                "id": "offer_builder",
                "number": 3,
                "title": "Offer Builder",
                "subtitle": "6-step guided offer form with editable commission, local tax/fee splits & live summary"
            }
        ])
    } else {
        json!([])
    };

    let material_request_mailto = build_copilot_mailto_request(geo, facts);

    json!({
        "slug": slug,
        "matchedAddress": matched_address,
        "city": geo.get("city").cloned().or_else(|| db_row.and_then(|r| r.city.as_deref()).map(|s| json!(s))),
        "state": geo.get("state").cloned().or_else(|| db_row.and_then(|r| r.state.as_deref()).map(|s| json!(s))),
        "zip": geo.get("zip").cloned().or_else(|| db_row.map(|r| json!(r.zip))),
        "county": geo.get("county"),
        "countyFips": geo.get("countyFips"),
        "lat": geo.get("lat").cloned().or_else(|| db_row.and_then(|r| r.lat).map(|v| json!(v))),
        "lon": geo.get("lon").cloned().or_else(|| db_row.and_then(|r| r.lon).map(|v| json!(v))),
        "listingStatus": status_code,
        "listingStatusLabel": status_label,
        "onMarket": on_market,
        "statusNotice": status_notice,
        "basicInfo": {
            "propertyType": property_type_label,
            "propertyTypeBucket": bucket.as_label(),
            "beds": beds,
            "baths": baths,
            "sqft": sqft,
            "lotSqft": lot_sqft,
            "yearBuilt": year_built,
            "hoaMonthly": hoa_monthly,
            "listPrice": list_price,
            "daysOnMarket": days_on_market,
            "lastSalePrice": last_sale_price,
            "lastSaleDate": last_sale_date,
        },
        "actionMenu": action_menu,
        "materialRequestMailto": material_request_mailto,
        "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
    })
}

/// Builds a prefilled `mailto:` material-request payload for requesting the 6 priority disclosure
/// documents from the listing agent or buyer's agent (zero server SMTP required).
pub fn build_copilot_mailto_request(geo: &Value, facts: &Value) -> Value {
    let display_address = geo
        .get("displayAddress")
        .or_else(|| geo.get("matchedAddress"))
        .or_else(|| facts.get("address"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Subject Property");
    let ctx = json!({
        "geo": geo,
        "facts": facts,
    });
    build_material_request_mailto(Some(&ctx), display_address)
}

fn clean_plain_text(raw: Option<&str>, max_chars: usize) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len().min(max_chars));
    let mut in_tag = false;
    for ch in s.chars() {
        if ch == '<' {
            in_tag = true;
            continue;
        }
        if ch == '>' {
            in_tag = false;
            continue;
        }
        if in_tag || (ch.is_control() && ch != '\n' && ch != ' ') {
            continue;
        }
        out.push(ch);
        if out.chars().count() >= max_chars {
            break;
        }
    }
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn sanitize_mailto_email(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    crate::search::validate_email_input(s).unwrap_or_default()
}

fn extract_report_str(
    report_opt: Option<&Value>,
    ptrs: &[&str],
    max_chars: usize,
) -> Option<String> {
    let report = report_opt?;
    for ptr in ptrs {
        if let Some(val) = report.pointer(ptr).and_then(Value::as_str) {
            if let Some(clean) = clean_plain_text(Some(val), max_chars) {
                return Some(clean);
            }
        }
    }
    None
}

fn build_material_request_mailto(report_opt: Option<&Value>, display_address: &str) -> Value {
    let addr_clean = clean_plain_text(Some(display_address), 240)
        .filter(|s| s != "Subject Property")
        .or_else(|| {
            extract_report_str(
                report_opt,
                &[
                    "/meta/displayAddress",
                    "/geo/displayAddress",
                    "/geo/matchedAddress",
                    "/facts/address",
                ],
                240,
            )
        })
        .unwrap_or_else(|| "Subject Property".to_string());

    let recipient_email = extract_report_str(
        report_opt,
        &[
            "/facts/mlsListing/agentEmail",
            "/facts/mlsListing/listingAgent/email",
            "/facts/listingAgent/email",
            "/modules/mls/data/mlsListing/agentEmail",
            "/modules/mls/data/mlsListing/listingAgent/email",
        ],
        200,
    )
    .map(|e| sanitize_mailto_email(Some(&e)))
    .unwrap_or_default();

    let agent_name = extract_report_str(
        report_opt,
        &[
            "/facts/mlsListing/agentName",
            "/facts/mlsListing/listingAgent/name",
            "/facts/listingAgent/name",
            "/modules/mls/data/mlsListing/agentName",
            "/modules/mls/data/mlsListing/listingAgent/name",
        ],
        120,
    );
    let office_name = extract_report_str(
        report_opt,
        &[
            "/facts/mlsListing/officeName",
            "/facts/mlsListing/listingOffice/name",
            "/modules/mls/data/mlsListing/officeName",
        ],
        140,
    );

    let recipient_label = match (agent_name.as_deref(), office_name.as_deref()) {
        (Some(n), Some(o)) => format!("Listing Agent — {n} ({o})"),
        (Some(n), None) => format!("Listing Agent — {n}"),
        (None, Some(o)) => format!("Listing Brokerage — {o}"),
        (None, None) => "Listing Agent or Buyer's Agent".to_string(),
    };

    let apn = extract_report_str(report_opt, &["/facts/apn", "/facts/parcelNumber"], 64);
    let mls_num = extract_report_str(
        report_opt,
        &[
            "/facts/mlsListing/mlsNumber",
            "/modules/mls/data/mlsListing/mlsNumber",
        ],
        64,
    );

    let mut meta_lines = vec![format!("Property Address: {addr_clean}")];
    if let Some(ref a) = apn {
        meta_lines.push(format!("APN: {a}"));
    }
    if let Some(ref m) = mls_num {
        meta_lines.push(format!("MLS #: {m}"));
    }

    let subject = format!("Disclosure & Inspection Packet Request — {addr_clean}");
    let body = format!(
        "Hello,\n\n\
         I am evaluating the property below and would appreciate copies of any available disclosure and inspection documents (PDFs or .zip packet):\n\
         {}\n\n\
         Priority Documents Requested:\n\
         1. Home Inspection Report (including Roof, Sewer Lateral & Foundation/Structural)\n\
         2. Termite / Wood-Destroying Organism (WDO) Inspection Report\n\
         3. Preliminary Title Report (Schedule A/B, easements & liens)\n\
         4. Natural Hazard Disclosure (NHD) Report\n\
         5. HOA Financials, CC&Rs & Reserve Study (if applicable)\n\
         6. Building Permits & Municipal Records\n\n\
         Please reply with the .zip packet or PDF files when available. Thank you!",
        meta_lines.join("\n")
    );

    let mailto_href = format!(
        "mailto:{}?subject={}&body={}",
        recipient_email,
        urlencoding::encode(&subject),
        urlencoding::encode(&body)
    );

    json!({
        "recipientEmail": recipient_email,
        "recipientLabel": recipient_label,
        "apn": apn,
        "subject": subject,
        "body": body,
        "mailtoHref": mailto_href,
        "uploadFollowUpPrompt": "Once you receive the .zip archive or PDF reports, upload them here in Docs & AI for your one-time private analysis — original files are discarded immediately after analysis.",
        "smtpDisabled": true,
    })
}

fn non_empty_str_ptr<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn insert_if_some(map: &mut serde_json::Map<String, Value>, key: &str, val: Option<Value>) {
    if let Some(v) = val.filter(|x| !x.is_null()) {
        map.insert(key.to_string(), v);
    }
}

/// Mode 3 — Always computes open-government-data disclosure equivalents for every property
/// without ever inventing missing figures (`AGENTS.md` Data Honesty).
pub fn build_public_record_equivalents(
    slug: &str,
    geo: &Value,
    facts: &Value,
    full_report_opt: Option<&Value>,
) -> Value {
    // 1. Natural Hazards & Environmental Baseline (FEMA / USGS / CAL FIRE / EPA)
    let hazards = full_report_opt
        .and_then(|r| r.pointer("/modules/hazards/data").or_else(|| r.get("hazards")));
    let env_mod = full_report_opt.and_then(|r| {
        r.pointer("/modules/environment/data")
            .or_else(|| r.get("environment"))
    });
    let mut hz_metrics = serde_json::Map::new();
    let mut hz_parts: Vec<String> = Vec::new();
    if let Some(hz) = hazards {
        if let Some(zone) = non_empty_str_ptr(hz, "/flood/zone") {
            let sfha = hz.pointer("/flood/sfha").and_then(Value::as_bool);
            hz_metrics.insert("floodZone".into(), json!(zone));
            if let Some(in_sfha) = sfha {
                hz_metrics.insert("inSfha".into(), json!(in_sfha));
                hz_parts.push(format!(
                    "FEMA Flood Zone {zone} ({})",
                    if in_sfha { "High-Risk SFHA" } else { "Non-SFHA" }
                ));
            } else {
                hz_parts.push(format!("FEMA Flood Zone {zone}"));
            }
        }
        if let Some(sdc) = non_empty_str_ptr(hz, "/earthquake/sdc") {
            hz_metrics.insert("seismicDesignCategory".into(), json!(sdc));
            let pga = hz.pointer("/earthquake/pga").and_then(Value::as_f64);
            if let Some(p) = pga {
                hz_metrics.insert("seismicPga".into(), json!(round_n(p, 2)));
                hz_parts.push(format!("USGS Seismic SDC {sdc} (PGA {:.2}g)", p));
            } else {
                hz_parts.push(format!("USGS Seismic SDC {sdc}"));
            }
        }
        if let Some(fname) = non_empty_str_ptr(hz, "/earthquake/nearestFaultName") {
            hz_metrics.insert("nearestFaultName".into(), json!(fname));
            if let Some(fkm) = hz.pointer("/earthquake/nearestFaultKm").and_then(Value::as_f64) {
                hz_metrics.insert("nearestFaultKm".into(), json!(round_n(fkm, 1)));
                hz_parts.push(format!("Nearest fault: {fname} ({:.1} km)", fkm));
            }
        }
        if let Some(wf) = non_empty_str_ptr(hz, "/wildfire/zone")
            .or_else(|| non_empty_str_ptr(hz, "/wildfire/whpClass"))
        {
            hz_metrics.insert("wildfireZone".into(), json!(wf));
            hz_parts.push(format!("Wildfire class: {wf}"));
        }
        if let Some(rz) = hz.pointer("/radon/epaZone").and_then(Value::as_i64) {
            hz_metrics.insert("radonEpaZone".into(), json!(rz));
            hz_parts.push(format!("EPA Radon Zone {rz}"));
        }
        for (label, ptr) in [
            ("alquistPriolo", "/other/alquistPriolo/inZone"),
            ("liquefaction", "/other/liquefaction/inZone"),
            ("landslide", "/other/landslide/inZone"),
            ("damInundation", "/other/damInundation/inZone"),
        ] {
            if let Some(b) = hz.pointer(ptr).and_then(Value::as_bool) {
                hz_metrics.insert(label.into(), json!(b));
            }
        }
    }
    if let Some(em) = env_mod {
        insert_if_some(
            &mut hz_metrics,
            "superfundWithin3Mi",
            em.pointer("/sites/superfundWithin3Mi").cloned(),
        );
        insert_if_some(
            &mut hz_metrics,
            "openLustWithinHalfMi",
            em.pointer("/sites/openLustWithinHalfMi").cloned(),
        );
        if let Some(aqi) = em.pointer("/air/meanAqi").and_then(Value::as_f64) {
            hz_metrics.insert("meanAqi30d".into(), json!(aqi.round() as i64));
            hz_parts.push(format!("30-day mean US AQI: {}", aqi.round() as i64));
        }
        insert_if_some(
            &mut hz_metrics,
            "waterHealthViolations5yr",
            em.pointer("/water/healthViolations5yr").cloned(),
        );
    }
    let state_str = geo.get("state").and_then(Value::as_str).unwrap_or("").trim();
    let county_str = geo.get("county").and_then(Value::as_str).unwrap_or("").trim();
    let hz_summary = if !hz_parts.is_empty() {
        hz_parts.join(" · ")
    } else {
        let loc = [county_str, state_str]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        if loc.is_empty() {
            "FEMA flood, USGS seismic, wildfire, and EPA environmental layers have not been run for this session yet — generate the full property report to load public GIS hazard data.".to_string()
        } else {
            format!("Public GIS hazard screening for {loc} has not been fetched in this lightweight lookup — open the full property report to run FEMA NFHL, USGS seismic, wildfire, and EPA checks.")
        }
    };

    // 2. County Assessor, Tax & Deed Sale History
    let mut tax_metrics = serde_json::Map::new();
    let mut tax_parts: Vec<String> = Vec::new();
    if let Some(apn) = facts
        .get("apn")
        .or_else(|| facts.get("parcelNumber"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tax_metrics.insert("apn".into(), json!(apn));
        tax_parts.push(format!("APN {apn}"));
    }
    if let Some(rate) = opt_f64(facts.get("taxRate")).filter(|&r| r > 0.0) {
        tax_metrics.insert("taxRate".into(), json!(round_n(rate, 5)));
    }
    let assessed = opt_pos_i64(facts.pointer("/officialAssessment/totalAssessedValue"))
        .or_else(|| {
            facts
                .pointer("/taxHistory/0/assessedValue")
                .or_else(|| facts.pointer("/taxHistory/0/assessed"))
                .and_then(|v| opt_pos_i64(Some(v)))
        });
    if let Some(av) = assessed {
        tax_metrics.insert("assessedValueUsd".into(), json!(av));
        tax_parts.push(format!("Assessed value {}", fmt_usd(av as f64)));
    }
    let annual_tax = opt_pos_i64(facts.pointer("/officialAssessment/annualTax")).or_else(|| {
        facts
            .pointer("/taxHistory/0/taxAmount")
            .or_else(|| facts.pointer("/taxHistory/0/tax"))
            .and_then(|v| opt_pos_i64(Some(v)))
    });
    if let Some(tx) = annual_tax {
        tax_metrics.insert("annualTaxUsd".into(), json!(tx));
        tax_parts.push(format!("Annual tax {}", fmt_usd(tx as f64)));
    }
    let last_sale_price = opt_pos_i64(facts.pointer("/lastSale/price"))
        .or_else(|| opt_pos_i64(facts.get("lastSalePrice")));
    let last_sale_date = non_empty_str_ptr(facts, "/lastSale/date")
        .or_else(|| non_empty_str_ptr(facts, "/lastSaleDate"));
    if let Some(sp) = last_sale_price {
        tax_metrics.insert("lastSalePriceUsd".into(), json!(sp));
        if let Some(sd) = last_sale_date {
            tax_metrics.insert("lastSaleDate".into(), json!(sd));
            tax_parts.push(format!("Last recorded sale {} on {}", fmt_usd(sp as f64), sd));
        } else {
            tax_parts.push(format!("Last recorded sale {}", fmt_usd(sp as f64)));
        }
    }
    if let Some(sh) = facts.get("saleHistory").and_then(Value::as_array) {
        if !sh.is_empty() {
            tax_metrics.insert("saleHistoryCount".into(), json!(sh.len()));
            tax_metrics.insert(
                "recentTransfers".into(),
                Value::Array(sh.iter().take(3).cloned().collect()),
            );
        }
    }
    let tax_summary = if !tax_parts.is_empty() {
        tax_parts.join(" · ")
    } else {
        "County assessor tax roll & deed transfer records were not present in this lightweight lookup; verify parcel APN, tax bill, and recorded deeds directly with the county assessor/recorder.".to_string()
    };

    // 3. Building Permits, Year Built & Zoning Context
    let mut perm_metrics = serde_json::Map::new();
    let mut perm_parts: Vec<String> = Vec::new();
    if let Some(yb) = opt_pos_i64(facts.get("yearBuilt")).filter(|&y| y > 1700) {
        perm_metrics.insert("yearBuilt".into(), json!(yb));
        perm_parts.push(format!("Built {yb}"));
    }
    if let Some(sq) = opt_pos_i64(facts.get("sqft")) {
        perm_metrics.insert("livingSqft".into(), json!(sq));
        perm_parts.push(format!("{sq} sq ft living area"));
    }
    if let Some(lsq) = opt_pos_i64(facts.get("lotSqft")) {
        perm_metrics.insert("lotSqft".into(), json!(lsq));
    }
    if let Some(zn) = non_empty_str_ptr(facts, "/zoning") {
        perm_metrics.insert("zoning".into(), json!(zn));
        perm_parts.push(format!("Zoning {zn}"));
    }
    let permits_arr = facts
        .get("permits")
        .and_then(Value::as_array)
        .or_else(|| {
            full_report_opt
                .and_then(|r| r.pointer("/condition/permits"))
                .and_then(Value::as_array)
        });
    if let Some(arr) = permits_arr {
        perm_metrics.insert("permitRecordCount".into(), json!(arr.len()));
        if !arr.is_empty() {
            perm_metrics.insert(
                "recentPermits".into(),
                Value::Array(arr.iter().take(5).cloned().collect()),
            );
            perm_parts.push(format!("{} public building permit record(s) found", arr.len()));
        } else {
            perm_parts.push("0 public permit records returned in parcel feed".to_string());
        }
    }
    let perm_summary = if !perm_parts.is_empty() {
        perm_parts.join(" · ")
    } else {
        "Public permit and zoning records were not present for this parcel; verify finaled permits directly with the municipal building department.".to_string()
    };

    // 4. HOA & Special Tax Districts
    let mut hoa_metrics = serde_json::Map::new();
    let mut hoa_parts: Vec<String> = Vec::new();
    let hoa_monthly = opt_i64(
        facts
            .get("hoaMonthly")
            .or_else(|| full_report_opt.and_then(|r| r.pointer("/hoaProfile/monthlyFeeUsd"))),
    )
    .filter(|&h| h >= 0);
    if let Some(hm) = hoa_monthly {
        hoa_metrics.insert("hoaMonthlyUsd".into(), json!(hm));
        hoa_parts.push(format!("Public/listing HOA fee: {}/mo", fmt_usd(hm as f64)));
    }
    if let Some(has_hoa) = full_report_opt
        .and_then(|r| r.pointer("/hoaProfile/hasHoa"))
        .and_then(Value::as_bool)
    {
        hoa_metrics.insert("hasHoa".into(), json!(has_hoa));
    }
    let mello_annual = opt_f64(facts.get("melloRoosAnnual")).or_else(|| {
        full_report_opt.and_then(|r| {
            opt_f64(r.pointer("/buyerDiligence/specialDistricts/melloRoosCfd/annualUsd"))
        })
    });
    if let Some(mr) = mello_annual.filter(|&x| x >= 0.0) {
        hoa_metrics.insert("melloRoosAnnualUsd".into(), json!(mr.round() as i64));
        hoa_parts.push(format!("Mello-Roos / CFD: {}/yr", fmt_usd(mr)));
    }
    if let Some(sd_mo) = full_report_opt
        .and_then(|r| opt_f64(r.pointer("/buyerDiligence/ongoingCosts/specialDistrictsMonthlyUsd")))
        .filter(|&x| x > 0.0)
    {
        hoa_metrics.insert(
            "specialDistrictsMonthlyUsd".into(),
            json!(sd_mo.round() as i64),
        );
    }
    if !state_str.is_empty() {
        let tax_info = decompose_jurisdiction_transfer_taxes(geo, 0.0, 0.0);
        hoa_metrics.insert(
            "transferTaxJurisdiction".into(),
            json!(tax_info.jurisdiction_label),
        );
        if !tax_info.custom_note.is_empty() {
            hoa_metrics.insert("transferTaxCustomNote".into(), json!(tax_info.custom_note));
        }
        hoa_parts.push(format!("Transfer tax schedule: {}", tax_info.jurisdiction_label));
    }
    let hoa_summary = if !hoa_parts.is_empty() {
        hoa_parts.join(" · ")
    } else {
        "Public HOA & special-assessment data not yet populated; request HOA resale package & county tax bill breakdown.".to_string()
    };

    let items = vec![
        json!({
            "id": "natural_hazards",
            "priorityCategory": 4,
            "title": "Public GIS Natural Hazard & Environmental Baseline",
            "source": "FEMA NFHL / USGS / CAL FIRE / EPA",
            "status": if hazards.is_some() { "available" } else { "pending_full_report" },
            "summary": hz_summary,
            "highlights": hz_parts,
            "metrics": hz_metrics,
            "limitations": "Public GIS layers do not replace statutory third-party NHD disclosures or site-specific geotechnical/environmental Phase I reports.",
        }),
        json!({
            "id": "county_tax_deed",
            "priorityCategory": 3,
            "title": "County Assessor, Property Tax & Deed History",
            "source": "County Assessor & Recorder Public Roll",
            "status": if !tax_parts.is_empty() { "available" } else { "partial_facts_only" },
            "summary": tax_summary,
            "highlights": tax_parts,
            "metrics": tax_metrics,
            "limitations": "Assessor rolls exclude unrecorded easements, Schedule B title exceptions, mechanics liens, and solar UCC-1 filings — review a Preliminary Title Report.",
        }),
        json!({
            "id": "permits_zoning",
            "priorityCategory": 6,
            "title": "Building Permits, Year Built & Zoning Context",
            "source": "Municipal Building Dept / County Parcel Roll",
            "status": if !perm_parts.is_empty() { "available" } else { "partial_facts_only" },
            "summary": perm_summary,
            "highlights": perm_parts,
            "metrics": perm_metrics,
            "limitations": "Open-data permit feeds may lag or omit historic permits; confirm finaled sign-offs directly with the local building department.",
        }),
        json!({
            "id": "hoa_special_tax",
            "priorityCategory": 5,
            "title": "HOA & Special Tax District Baseline",
            "source": "Parcel Tax Roll / Jurisdiction Fee Schedule",
            "status": if !hoa_parts.is_empty() { "available" } else { "partial_facts_only" },
            "summary": hoa_summary,
            "highlights": hoa_parts,
            "metrics": hoa_metrics,
            "limitations": "HOA reserve funding %, CC&Rs, minutes, and pending special assessments require the association's private financial & governance packet.",
        }),
    ];

    json!({
        "available": true,
        "slug": slug,
        "hasFullReportData": full_report_opt.is_some(),
        "disclaimer": "Open-government and public-record context only — provides baseline diligence when private seller disclosures are unavailable, and is NOT a substitute for a licensed home inspection, Preliminary Title Report, statutory NHD, or HOA resale packet.",
        "items": items,
    })
}

// =================================================================================================
// Function 1: Market Comps & Non-Linear Follow-Ups (Price Estimate, Similar Active, Sold/Pending)
// =================================================================================================

fn is_distressed_transfer(c: &Value) -> bool {
    let combined = format!(
        "{} {} {} {}",
        c.get("saleType").and_then(|v| v.as_str()).unwrap_or(""),
        c.get("dealType").and_then(|v| v.as_str()).unwrap_or(""),
        c.get("status").and_then(|v| v.as_str()).unwrap_or(""),
        c.get("remarks").and_then(|v| v.as_str()).unwrap_or(""),
    )
    .to_ascii_lowercase();
    combined.contains("foreclos")
        || combined.contains("short sale")
        || combined.contains("reo")
        || combined.contains("auction")
        || combined.contains("quitclaim")
        || combined.contains("probate")
}

fn listing_row_to_candidate_json(row: &ListingRow, subj_lat: Option<f64>, subj_lon: Option<f64>) -> Value {
    let dist_mi = match (subj_lat, subj_lon, row.lat, row.lon) {
        (Some(sla), Some(slo), Some(cla), Some(clo)) => Some(round_n(haversine_mi(sla, slo, cla, clo), 2)),
        _ => None,
    };
    let price = if row.status == "sold" {
        row.sold_price.or(row.price)
    } else {
        row.price.or(row.list_price)
    };
    let ppsf = row.price_per_sqft.or_else(|| match (price, row.sqft) {
        (Some(p), Some(s)) if p > 0 && s > 0 => Some(((p as f64) / (s as f64)).round() as i64),
        _ => None,
    });
    json!({
        "address": row.address,
        "lat": row.lat,
        "lon": row.lon,
        "status": row.status,
        "price": price,
        "soldPrice": row.sold_price.or_else(|| if row.status == "sold" { row.price } else { None }),
        "listPrice": row.list_price.or_else(|| if row.status != "sold" { row.price } else { None }),
        "soldDate": row.sold_date,
        "listedDate": row.listed_date,
        "beds": row.beds,
        "baths": row.baths,
        "sqft": row.sqft,
        "lotSqft": row.lot_sqft,
        "yearBuilt": row.year_built,
        "propertyType": row.property_type,
        "pricePerSqft": ppsf,
        "distanceMi": dist_mi,
        "daysOnMarket": row.days_on_market,
        "source": "Licensed / Synced MLS Index",
    })
}

/// Computes Function 1's Sold Comps table (`H1`) under either `"strict"` (Appendix exact rules:
/// `90%–110% sqft`, similar age `+-15 yrs`, same property type, `<= 3 mo`, `<= 1.0 mi`) or
/// `"expanded"` (`80%–120% sqft`, `+-25 yrs`, `<= 6 mo`, `<= 2.0 mi`) mode, producing a
/// deterministic `compSetId` that all follow-ups reuse.
pub fn compute_copilot_comps(
    slug: &str,
    geo: &Value,
    facts: &Value,
    report: Option<&Value>,
    db_nearby: &[ListingRow],
    mode: &str,
) -> Value {
    let expand = mode.eq_ignore_ascii_case("expanded");
    let eff_mode = if expand { "expanded" } else { "strict" };

    let subj_addr_key = norm_addr_dedup_key(
        geo.get("matchedAddress")
            .or_else(|| facts.get("address"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let subj_lat = opt_f64(geo.get("lat"));
    let subj_lon = opt_f64(geo.get("lon"));
    let subj_sqft = opt_f64(facts.get("sqft")).filter(|&x| x > 0.0);
    let subj_yb = opt_pos_i64(facts.get("yearBuilt")).filter(|&y| y > 1700);
    let subj_bucket = normalize_home_type_bucket(facts.get("propertyType").and_then(|v| v.as_str()));
    let ref_date = resolve_reference_date(report);

    // Gather deduplicated arm's-length sold candidates
    let mut raw_candidates: Vec<Value> = Vec::new();
    let mut seen_addrs: HashSet<String> = HashSet::new();
    if !subj_addr_key.is_empty() {
        seen_addrs.insert(subj_addr_key.clone());
    }

    let mut push_candidate = |c: Value| {
        if is_synthetic_comp_value(&c) || is_distressed_transfer(&c) {
            return;
        }
        let Some(addr) = c.get("address").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let key = norm_addr_dedup_key(addr);
        if key.is_empty() || !seen_addrs.insert(key) {
            return;
        }
        raw_candidates.push(c);
    };

    if let Some(arr) = facts.get("comps").and_then(|v| v.as_array()) {
        for c in arr {
            push_candidate(c.clone());
        }
    }
    if let Some(rep) = report {
        if let Some(arr) = rep.pointer("/valuation/comps").and_then(|v| v.as_array()) {
            for c in arr {
                push_candidate(c.clone());
            }
        }
    }
    for row in db_nearby.iter().filter(|r| r.status == "sold") {
        push_candidate(listing_row_to_candidate_json(row, subj_lat, subj_lon));
    }

    let eval_candidate = |c: &Value, is_expanded_pass: bool| -> Option<(Value, bool)> {
        let sold_price = opt_pos_i64(c.get("soldPrice").or_else(|| c.get("price")))?;
        let c_sqft = opt_f64(c.get("sqft")).filter(|&s| s > 0.0)?;
        let sold_dt_str = c.get("soldDate").and_then(|v| v.as_str()).unwrap_or("").trim();
        let sold_dt = parse_iso_date_prefix(sold_dt_str)?;
        let days_ago = (ref_date - sold_dt).num_days();
        if days_ago < 0 {
            return None;
        }

        let dist_mi = opt_f64(c.get("distanceMi")).or_else(|| {
            let cla = opt_f64(c.get("lat"))?;
            let clo = opt_f64(c.get("lon"))?;
            Some(round_n(haversine_mi(subj_lat?, subj_lon?, cla, clo), 2))
        })?;

        let c_bucket = normalize_home_type_bucket(
            c.get("propertyType")
                .or_else(|| c.get("assetClass"))
                .and_then(|v| v.as_str()),
        );
        if !types_compatible(subj_bucket, c_bucket) {
            return None;
        }

        let c_yb = opt_pos_i64(c.get("yearBuilt")).filter(|&y| y > 1700);

        let strict_sqft_ok = match subj_sqft {
            Some(ssq) => c_sqft >= ssq * 0.90 && c_sqft <= ssq * 1.10,
            None => true,
        };
        let strict_age_ok = match (subj_yb, c_yb) {
            (Some(sy), Some(cy)) => (sy - cy).abs() <= 15,
            _ => true,
        };
        let strict_ok = strict_sqft_ok && strict_age_ok && days_ago <= 92 && dist_mi <= 1.0;

        if !is_expanded_pass && !strict_ok {
            return None;
        }
        if is_expanded_pass && !strict_ok {
            let exp_sqft_ok = match subj_sqft {
                Some(ssq) => c_sqft >= ssq * 0.80 && c_sqft <= ssq * 1.20,
                None => true,
            };
            let exp_age_ok = match (subj_yb, c_yb) {
                (Some(sy), Some(cy)) => (sy - cy).abs() <= 25,
                _ => true,
            };
            if !(exp_sqft_ok && exp_age_ok && days_ago <= 183 && dist_mi <= 2.0) {
                return None;
            }
        }

        let ppsf = ((sold_price as f64) / c_sqft).round() as i64;
        let sqft_pct_of_subj = subj_sqft.map(|ssq| round_n((c_sqft / ssq) * 100.0, 1));
        Some((
            json!({
                "address": c.get("address"),
                "soldPrice": sold_price,
                "soldDate": &sold_dt_str[..sold_dt_str.len().min(10)],
                "daysAgo": days_ago,
                "sqft": c_sqft.round() as i64,
                "sqftPctOfSubject": sqft_pct_of_subj,
                "pricePerSqft": ppsf,
                "beds": opt_f64(c.get("beds")).filter(|&x| x > 0.0),
                "baths": opt_f64(c.get("baths")).filter(|&x| x > 0.0),
                "yearBuilt": c_yb,
                "propertyType": c.get("propertyType").and_then(|v| v.as_str()).unwrap_or_else(|| c_bucket.as_label()),
                "distanceMi": round_n(dist_mi, 2),
                "matchTier": if strict_ok { "strict" } else { "expanded" },
                "source": c.get("source").and_then(|v| v.as_str()).unwrap_or("Recorded / MLS Sale"),
            }),
            strict_ok,
        ))
    };

    let mut strict_rows: Vec<Value> = raw_candidates
        .iter()
        .filter_map(|c| eval_candidate(c, false).map(|(v, _)| v))
        .collect();
    strict_rows.sort_by(|a, b| {
        let da = opt_f64(a.get("distanceMi")).unwrap_or(99.0);
        let db = opt_f64(b.get("distanceMi")).unwrap_or(99.0);
        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
    });
    let strict_count = strict_rows.len();

    let mut selected_rows = if expand {
        let mut rows: Vec<Value> = raw_candidates
            .iter()
            .filter_map(|c| eval_candidate(c, true).map(|(v, _)| v))
            .collect();
        rows.sort_by(|a, b| {
            let ta = if a.get("matchTier").and_then(|v| v.as_str()) == Some("strict") { 0 } else { 1 };
            let tb = if b.get("matchTier").and_then(|v| v.as_str()) == Some("strict") { 0 } else { 1 };
            ta.cmp(&tb).then_with(|| {
                let da = opt_f64(a.get("distanceMi")).unwrap_or(99.0);
                let db = opt_f64(b.get("distanceMi")).unwrap_or(99.0);
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            })
        });
        rows
    } else {
        strict_rows
    };
    selected_rows.truncate(15);

    let mut ppsf_vals: Vec<f64> = selected_rows
        .iter()
        .filter_map(|r| opt_f64(r.get("pricePerSqft")).filter(|&p| p > 0.0))
        .collect();
    ppsf_vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let avg_ppsf = if ppsf_vals.is_empty() {
        None
    } else {
        Some((ppsf_vals.iter().sum::<f64>() / (ppsf_vals.len() as f64)).round() as i64)
    };
    let median_ppsf = if ppsf_vals.is_empty() {
        None
    } else {
        let mid = ppsf_vals.len() / 2;
        let m = if ppsf_vals.len() % 2 == 1 {
            ppsf_vals[mid]
        } else {
            (ppsf_vals[mid - 1] + ppsf_vals[mid]) / 2.0
        };
        Some(m.round() as i64)
    };

    // Deterministic compSetId from slug + mode + selected comp addresses & prices
    let mut hasher = Sha256::new();
    hasher.update(format!("cset_v1|{slug}|{eff_mode}|").as_bytes());
    for r in &selected_rows {
        hasher.update(
            format!(
                "{}:{};",
                r.get("address").and_then(|v| v.as_str()).unwrap_or(""),
                r.get("soldPrice").and_then(|v| v.as_i64()).unwrap_or(0)
            )
            .as_bytes(),
        );
    }
    let hex_digest = hex::encode(hasher.finalize());
    let comp_set_id = format!("cset_{}", &hex_digest[..12]);

    let can_expand = !expand && strict_count < 3;
    let filter_summary = if expand {
        "Expanded filter: 80%–120% sq ft, +-25 yrs age, same property type, sold within past 6 months, within 2.0 miles."
    } else {
        "Strict filter: 90%–110% sq ft, +-15 yrs age, same property type, sold within past 3 months, within 1.0 mile."
    };

    json!({
        "compSetId": comp_set_id,
        "slug": slug,
        "mode": eff_mode,
        "referenceDate": ref_date.to_string(),
        "filterSummary": filter_summary,
        "subjectBasis": {
            "sqft": subj_sqft.map(|s| s.round() as i64),
            "yearBuilt": subj_yb,
            "propertyType": subj_bucket.as_label(),
        },
        "strictMatchCount": strict_count,
        "totalCandidateCount": raw_candidates.len(),
        "canExpandSearch": can_expand,
        "expandPrompt": if can_expand {
            json!(format!(
                "Found {} strict comp(s) within 90%–110% sq ft, <= 3 months, and <= 1 mile. You can expand to 6 months / 2 miles for broader sample size.",
                strict_count
            ))
        } else {
            Value::Null
        },
        "avgPricePerSqft": avg_ppsf,
        "medianPricePerSqft": median_ppsf,
        "comps": selected_rows,
        "followUpOptions": [
            {
                "id": "estimate",
                "label": "Generate Estimate Price",
                "description": "Comp-based value range & confidence level reusing this exact comp set"
            },
            {
                "id": "similar_active",
                "label": "Similar Properties For Sale",
                "description": "Active listings of the same property type within +-15% sq ft and 1–2 miles"
            },
            {
                "id": "sold_or_pending",
                "label": "Recently Sold or Pending",
                "description": "Pinned sold comps alongside nearby Pending / Under-Contract listings"
            }
        ],
        "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
    })
}

/// Executes any of the three optional Function 1 follow-ups (`"estimate"`, `"similar_active"`,
/// `"sold_or_pending"`) in any order, strictly reusing `pinned_comp_set` so numbers stay consistent.
pub fn compute_copilot_followup(
    follow_up: &str,
    pinned_comp_set: &Value,
    geo: &Value,
    facts: &Value,
    db_nearby: &[ListingRow],
) -> Result<Value, String> {
    let comp_set_id = pinned_comp_set
        .get("compSetId")
        .and_then(|v| v.as_str())
        .unwrap_or("cset_session");
    let pinned_comps = pinned_comp_set
        .get("comps")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let avg_ppsf = opt_f64(pinned_comp_set.get("avgPricePerSqft")).filter(|&x| x > 0.0);
    let subj_sqft = opt_f64(pinned_comp_set.pointer("/subjectBasis/sqft"))
        .or_else(|| opt_f64(facts.get("sqft")))
        .filter(|&x| x > 0.0);
    let subj_lat = opt_f64(geo.get("lat"));
    let subj_lon = opt_f64(geo.get("lon"));
    let subj_bucket = normalize_home_type_bucket(facts.get("propertyType").and_then(|v| v.as_str()));
    let subj_addr_key = norm_addr_dedup_key(
        geo.get("matchedAddress")
            .or_else(|| facts.get("address"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );

    match follow_up.trim().to_ascii_lowercase().as_str() {
        "estimate" => {
            if pinned_comps.is_empty() || subj_sqft.is_none() || avg_ppsf.is_none() {
                return Ok(json!({
                    "followUp": "estimate",
                    "compSetId": comp_set_id,
                    "reusedCompCount": pinned_comps.len(),
                    "comps": pinned_comps,
                    "avgPricePerSqft": avg_ppsf.map(|p| p.round() as i64),
                    "subjectSqft": subj_sqft.map(|s| s.round() as i64),
                    "estimateRangeUsd": Value::Null,
                    "confidence": {
                        "level": "Insufficient Data",
                        "score": 0,
                        "rationale": "At least 1 arm's-length comparable sale and verified subject sq ft are required to compute a comp-based price range."
                    },
                    "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
                }));
            }

            let ssq = subj_sqft.unwrap();
            let mean_ppsf = avg_ppsf.unwrap();
            let ppsf_list: Vec<f64> = pinned_comps
                .iter()
                .filter_map(|c| opt_f64(c.get("pricePerSqft")).filter(|&p| p > 0.0))
                .collect();
            let n = ppsf_list.len();
            let variance = if n > 1 {
                ppsf_list
                    .iter()
                    .map(|p| (p - mean_ppsf).powi(2))
                    .sum::<f64>()
                    / ((n - 1) as f64)
            } else {
                0.0
            };
            let std_dev = variance.sqrt();
            let cv = if mean_ppsf > 0.0 { std_dev / mean_ppsf } else { 0.10 };

            let strict_n = pinned_comps
                .iter()
                .filter(|c| c.get("matchTier").and_then(|v| v.as_str()) == Some("strict"))
                .count();

            let (conf_level, conf_score, min_band_pct) = if strict_n >= 4 && cv <= 0.12 {
                ("High", 86, 0.045)
            } else if strict_n >= 2 || (n >= 3 && cv <= 0.18) {
                ("Medium", 68, 0.070)
            } else {
                ("Low", 42, 0.110)
            };

            let half_spread_pct = cv.clamp(min_band_pct, 0.16);
            let mid_usd = (((mean_ppsf * ssq) / 1000.0).round() as i64) * 1000;
            let low_usd = ((((mean_ppsf * ssq) * (1.0 - half_spread_pct)) / 1000.0).round() as i64) * 1000;
            let high_usd = ((((mean_ppsf * ssq) * (1.0 + half_spread_pct)) / 1000.0).round() as i64) * 1000;

            let list_price = opt_pos_i64(
                facts
                    .get("listPrice")
                    .or_else(|| facts.pointer("/mlsListing/listPrice")),
            );
            let vs_list_pct = list_price.map(|lp| round_n(((mid_usd as f64 / lp as f64) - 1.0) * 100.0, 1));

            Ok(json!({
                "followUp": "estimate",
                "compSetId": comp_set_id,
                "reusedCompCount": n,
                "subjectSqft": ssq.round() as i64,
                "avgPricePerSqft": mean_ppsf.round() as i64,
                "medianPricePerSqft": pinned_comp_set.get("medianPricePerSqft"),
                "estimateRangeUsd": {
                    "low": low_usd,
                    "mid": mid_usd,
                    "high": high_usd,
                },
                "listPriceUsd": list_price,
                "midpointVsListPct": vs_list_pct,
                "confidence": {
                    "level": conf_level,
                    "score": conf_score,
                    "rationale": format!(
                        "Derived from {} pinned comp(s) ({} strict match) at ${}/sq ft average ({:.1}% $/sq ft dispersion) × {} sq ft.",
                        n,
                        strict_n,
                        mean_ppsf.round() as i64,
                        cv * 100.0,
                        ssq.round() as i64
                    ),
                },
                "comps": pinned_comps,
                "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
            }))
        }

        "similar_active" => {
            let mut seen: HashSet<String> = HashSet::new();
            if !subj_addr_key.is_empty() {
                seen.insert(subj_addr_key);
            }
            let mut active_candidates: Vec<Value> = Vec::new();
            if let Some(arr) = facts.get("nearbyListings").and_then(|v| v.as_array()) {
                for item in arr {
                    active_candidates.push(item.clone());
                }
            }
            for row in db_nearby.iter().filter(|r| r.status == "for_sale") {
                active_candidates.push(listing_row_to_candidate_json(row, subj_lat, subj_lon));
            }

            let mut filtered: Vec<Value> = Vec::new();
            for item in active_candidates {
                let Some(addr) = item.get("address").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let key = norm_addr_dedup_key(addr);
                if key.is_empty() || !seen.insert(key) {
                    continue;
                }
                let Some(price) = opt_pos_i64(item.get("price").or_else(|| item.get("listPrice"))) else {
                    continue;
                };
                let Some(lsq) = opt_f64(item.get("sqft")).filter(|&s| s > 0.0) else {
                    continue;
                };
                if let Some(ssq) = subj_sqft {
                    if lsq < ssq * 0.85 || lsq > ssq * 1.15 {
                        continue;
                    }
                }
                let l_bucket = normalize_home_type_bucket(
                    item.get("propertyType")
                        .or_else(|| item.get("assetClass"))
                        .and_then(|v| v.as_str()),
                );
                if !types_compatible(subj_bucket, l_bucket) {
                    continue;
                }
                let dist_mi = opt_f64(item.get("distanceMi")).or_else(|| {
                    let la = opt_f64(item.get("lat"))?;
                    let lo = opt_f64(item.get("lon"))?;
                    Some(round_n(haversine_mi(subj_lat?, subj_lon?, la, lo), 2))
                });
                let Some(d_mi) = dist_mi else {
                    continue;
                };
                if d_mi > 2.0 {
                    continue;
                }
                let ppsf = ((price as f64) / lsq).round() as i64;
                let vs_comp_ppsf_pct = avg_ppsf.map(|cp| round_n(((ppsf as f64 / cp) - 1.0) * 100.0, 1));
                filtered.push(json!({
                    "address": addr,
                    "sqft": lsq.round() as i64,
                    "beds": opt_f64(item.get("beds")).filter(|&b| b > 0.0),
                    "baths": opt_f64(item.get("baths")).filter(|&b| b > 0.0),
                    "yearBuilt": opt_pos_i64(item.get("yearBuilt")).filter(|&y| y > 1700),
                    "price": price,
                    "pricePerSqft": ppsf,
                    "distanceMi": round_n(d_mi, 2),
                    "inOneToTwoMileBand": (1.0..=2.0).contains(&d_mi),
                    "vsCompSetAvgPpsfPct": vs_comp_ppsf_pct,
                    "daysOnMarket": opt_i64(item.get("daysOnMarket")).filter(|&d| d >= 0),
                }));
            }

            filtered.sort_by(|a, b| {
                let band_a = if a.get("inOneToTwoMileBand").and_then(|v| v.as_bool()) == Some(true) { 0 } else { 1 };
                let band_b = if b.get("inOneToTwoMileBand").and_then(|v| v.as_bool()) == Some(true) { 0 } else { 1 };
                band_a.cmp(&band_b).then_with(|| {
                    let da = opt_f64(a.get("distanceMi")).unwrap_or(99.0);
                    let db = opt_f64(b.get("distanceMi")).unwrap_or(99.0);
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                })
            });
            filtered.truncate(15);

            Ok(json!({
                "followUp": "similar_active",
                "compSetId": comp_set_id,
                "compSetAvgPricePerSqft": avg_ppsf.map(|p| p.round() as i64),
                "filterSummary": "Same property type, +-15% sq ft range (85%–115%), actively listed within 2.0 miles (1–2 mile band prioritized).",
                "activeListings": filtered,
                "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
            }))
        }

        "sold_or_pending" => {
            let mut seen: HashSet<String> = HashSet::new();
            if !subj_addr_key.is_empty() {
                seen.insert(subj_addr_key);
            }
            for sc in &pinned_comps {
                if let Some(a) = sc.get("address").and_then(|v| v.as_str()) {
                    seen.insert(norm_addr_dedup_key(a));
                }
            }

            let mut pending_raw: Vec<Value> = Vec::new();
            if let Some(arr) = facts.get("nearbyPending").and_then(|v| v.as_array()) {
                for item in arr {
                    pending_raw.push(item.clone());
                }
            }
            for row in db_nearby.iter().filter(|r| r.status == "pending") {
                pending_raw.push(listing_row_to_candidate_json(row, subj_lat, subj_lon));
            }

            let mut pending_rows: Vec<Value> = Vec::new();
            for item in pending_raw {
                let Some(addr) = item.get("address").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let key = norm_addr_dedup_key(addr);
                if key.is_empty() || !seen.insert(key) {
                    continue;
                }
                let p_bucket = normalize_home_type_bucket(
                    item.get("propertyType")
                        .or_else(|| item.get("assetClass"))
                        .and_then(|v| v.as_str()),
                );
                if !types_compatible(subj_bucket, p_bucket) {
                    continue;
                }
                let dist_mi = opt_f64(item.get("distanceMi")).or_else(|| {
                    let la = opt_f64(item.get("lat"))?;
                    let lo = opt_f64(item.get("lon"))?;
                    Some(round_n(haversine_mi(subj_lat?, subj_lon?, la, lo), 2))
                });
                if let Some(d) = dist_mi {
                    if d > 2.0 {
                        continue;
                    }
                }
                let sq = opt_f64(item.get("sqft")).filter(|&s| s > 0.0);
                if let (Some(ssq), Some(psq)) = (subj_sqft, sq) {
                    if psq < ssq * 0.80 || psq > ssq * 1.20 {
                        continue;
                    }
                }
                let price = opt_pos_i64(item.get("price").or_else(|| item.get("listPrice")));
                let ppsf = match (price, sq) {
                    (Some(p), Some(s)) if s > 0.0 => Some(((p as f64) / s).round() as i64),
                    _ => None,
                };
                pending_rows.push(json!({
                    "address": addr,
                    "status": "Pending",
                    "listPrice": price,
                    "sqft": sq.map(|s| s.round() as i64),
                    "pricePerSqft": ppsf,
                    "beds": opt_f64(item.get("beds")).filter(|&b| b > 0.0),
                    "baths": opt_f64(item.get("baths")).filter(|&b| b > 0.0),
                    "yearBuilt": opt_pos_i64(item.get("yearBuilt")).filter(|&y| y > 1700),
                    "distanceMi": dist_mi.map(|d| round_n(d, 2)),
                }));
            }
            pending_rows.sort_by(|a, b| {
                let da = opt_f64(a.get("distanceMi")).unwrap_or(99.0);
                let db = opt_f64(b.get("distanceMi")).unwrap_or(99.0);
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            });
            pending_rows.truncate(12);

            Ok(json!({
                "followUp": "sold_or_pending",
                "compSetId": comp_set_id,
                "compSetAvgPricePerSqft": avg_ppsf.map(|p| p.round() as i64),
                "recentlySold": pinned_comps,
                "pendingListings": pending_rows,
                "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
            }))
        }

        other => Err(format!(
            "Unsupported followUp '{other}'. Expected 'estimate', 'similar_active', or 'sold_or_pending'."
        )),
    }
}

// =================================================================================================
// Function 3: 6-Group Guided Offer Builder + Jurisdiction Tax/Fee Lookup + Running Editable Summary
// =================================================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferDraft {
    pub slug: String,
    pub property_address: String,
    pub current_step: u8,
    pub completed_steps: Vec<u8>,

    // Group 1: Offer Price
    pub offer_price_usd: Option<i64>,

    // Group 2: Downpayment & Loan Split
    pub financing_type: String, // "conventional" | "fha" | "va" | "cash"
    pub down_payment_pct: f64,
    pub loan_pct: f64,
    pub earnest_money_pct: f64,

    // Group 3: Close of Escrow (COE)
    pub coe_days: u16,
    pub target_close_date: Option<String>,

    // Group 4: Contingencies
    pub loan_contingency_enabled: bool,
    pub loan_contingency_days: u16,
    pub inspection_contingency_enabled: bool,
    pub inspection_contingency_days: u16,
    pub appraisal_contingency_enabled: bool,
    pub appraisal_contingency_days: u16,
    pub rent_back_enabled: bool,
    pub rent_back_days: u16,
    pub rent_back_deposit_usd: i64,
    pub rent_back_daily_rate_usd: i64,
    pub sale_of_property_contingency_enabled: bool,
    pub sale_of_property_address: String,
    pub sale_of_property_days: u16,

    // Group 5: Who Pays What (editable commission + lookup-table defaults)
    pub buyer_agent_commission_pct: f64,
    pub buyer_agent_commission_payer: String, // "seller" | "buyer" | "split_50_50"
    pub city_transfer_tax_payer: String,      // "seller" | "buyer" | "split_50_50"
    pub county_transfer_tax_payer: String,    // "seller" | "buyer" | "split_50_50"
    pub escrow_fee_payer: String,             // "seller" | "buyer" | "split_50_50"
    pub owners_title_payer: String,           // "seller" | "buyer" | "split_50_50"
    pub lenders_title_payer: String,          // "seller" | "buyer" | "split_50_50"
    pub home_warranty_enabled: bool,
    pub home_warranty_months: u16,
    pub home_warranty_max_usd: i64,
    pub home_warranty_payer: String, // "seller" | "buyer"

    // Group 6: Other Input (Seller Repairs, Credits, Included Items)
    pub seller_repairs: String,
    pub seller_credit_usd: i64,
    pub included_items: String,
    pub other_terms: String,
}

fn clean_payer(raw: Option<&str>, fallback: &str) -> String {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "buyer" => "buyer".to_string(),
        "seller" => "seller".to_string(),
        "split" | "split_50_50" | "50/50" | "50_50" | "buyer_or_split" | "negotiable" => {
            "split_50_50".to_string()
        }
        _ => fallback.to_string(),
    }
}

fn payer_label(p: &str) -> &'static str {
    match p {
        "buyer" => "Buyer pays 100%",
        "seller" => "Seller pays 100%",
        "split_50_50" => "Split 50% / 50%",
        _ => "Negotiable / Per Custom",
    }
}

fn split_amount_by_payer(total_usd: f64, payer: &str) -> (i64, i64) {
    let tot = total_usd.max(0.0);
    match payer {
        "buyer" => (tot.round() as i64, 0),
        "split_50_50" => {
            let b = (tot * 0.5).round() as i64;
            (b, (tot.round() as i64 - b).max(0))
        }
        _ => (0, tot.round() as i64),
    }
}

struct JurisdictionTaxDecomposition {
    jurisdiction_label: String,
    city_tax_total_usd: f64,
    city_default_payer: &'static str,
    county_state_tax_total_usd: f64,
    county_default_payer: &'static str,
    buyer_mortgage_recording_tax_usd: i64,
    custom_note: String,
    breakdown: Vec<String>,
}

fn decompose_jurisdiction_transfer_taxes(
    geo: &Value,
    offer_price: f64,
    loan_amount: f64,
) -> JurisdictionTaxDecomposition {
    let state = geo.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let county = geo.get("county").and_then(|v| v.as_str()).unwrap_or("");
    let county_fips = geo.get("countyFips").and_then(|v| v.as_str()).unwrap_or("");
    let city = geo.get("city").and_then(|v| v.as_str()).unwrap_or("");

    if offer_price <= 0.0 {
        // Probe with $1,000,000 solely to discover customary payer split, emitting $0 amounts
        let probe = estimate_transfer_tax_schedule(state, county, county_fips, city, 1_000_000.0, 800_000.0);
        let city_lc = city.to_ascii_lowercase();
        let default_city_payer = if city_lc.contains("oakland")
            || city_lc.contains("berkeley")
            || city_lc.contains("san jose")
        {
            "split_50_50"
        } else if probe.buyer_share_usd > 0.0 && probe.seller_share_usd > 0.0 {
            "split_50_50"
        } else if probe.buyer_share_usd > 0.0 {
            "buyer"
        } else {
            "seller"
        };
        let default_county_payer = if probe.seller_share_usd == 0.0 && probe.buyer_share_usd > 0.0 {
            "buyer"
        } else if state.eq_ignore_ascii_case("PA")
            || state.eq_ignore_ascii_case("MD")
            || state.eq_ignore_ascii_case("DC")
        {
            "split_50_50"
        } else {
            "seller"
        };
        return JurisdictionTaxDecomposition {
            jurisdiction_label: probe.jurisdiction,
            city_tax_total_usd: 0.0,
            city_default_payer: default_city_payer,
            county_state_tax_total_usd: 0.0,
            county_default_payer: default_county_payer,
            buyer_mortgage_recording_tax_usd: 0,
            custom_note: probe.payer_custom_note,
            breakdown: Vec::new(),
        };
    }

    let sched = estimate_transfer_tax_schedule(state, county, county_fips, city, offer_price, loan_amount);
    let mut city_total = 0.0;
    let mut county_total = 0.0;

    for line in &sched.breakdown {
        let ll = line.to_ascii_lowercase();
        let dollar_val = line
            .rsplit('$')
            .next()
            .map(|s| {
                s.chars()
                    .filter(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<f64>()
                    .unwrap_or(0.0)
            })
            .unwrap_or(0.0);
        if ll.contains("mortgage recording") {
            continue;
        }
        if ll.contains("city")
            || ll.contains("conveyance")
            || ll.contains("measure e")
            || ll.contains("measure ula")
            || ll.contains("nyc rptt")
            || ll.contains("chicago")
            || ll.contains("philadelphia")
        {
            city_total += dollar_val;
        } else {
            county_total += dollar_val;
        }
    }

    if city_total == 0.0 && county_total == 0.0 && sched.total_tax_usd > 0.0 {
        county_total = sched.total_tax_usd;
    }

    let city_lc = city.to_ascii_lowercase();
    let city_default_payer = if city_total <= 0.0 {
        "seller"
    } else if city_lc.contains("oakland")
        || city_lc.contains("berkeley")
        || city_lc.contains("san jose")
    {
        "split_50_50"
    } else if city_lc.contains("chicago") && sched.buyer_share_usd > 0.0 {
        "buyer"
    } else {
        "seller"
    };

    let county_default_payer = if state.eq_ignore_ascii_case("PA")
        || state.eq_ignore_ascii_case("MD")
        || state.eq_ignore_ascii_case("DC")
    {
        "split_50_50"
    } else if sched.seller_share_usd == 0.0 && sched.buyer_share_usd > 0.0 {
        "buyer"
    } else {
        "seller"
    };

    JurisdictionTaxDecomposition {
        jurisdiction_label: sched.jurisdiction,
        city_tax_total_usd: city_total,
        city_default_payer,
        county_state_tax_total_usd: county_total,
        county_default_payer,
        buyer_mortgage_recording_tax_usd: sched.buyer_mortgage_recording_tax_usd.round() as i64,
        custom_note: sched.payer_custom_note,
        breakdown: sched.breakdown,
    }
}

/// Initializes a jurisdiction-calibrated `OfferDraft` for a property (`geo` + `facts`).
pub fn init_offer_draft(slug: &str, geo: &Value, facts: &Value) -> OfferDraft {
    let matched_address = geo
        .get("matchedAddress")
        .or_else(|| facts.get("address"))
        .and_then(|v| v.as_str())
        .unwrap_or(slug)
        .to_string();

    let list_price = opt_pos_i64(
        facts
            .get("listPrice")
            .or_else(|| facts.pointer("/mlsListing/listPrice")),
    );

    let who_pays = lookup_who_pays(geo);
    let tax_probe = decompose_jurisdiction_transfer_taxes(
        geo,
        list_price.unwrap_or(0) as f64,
        (list_price.unwrap_or(0) as f64) * 0.80,
    );

    OfferDraft {
        slug: slug.to_string(),
        property_address: matched_address,
        current_step: 1,
        completed_steps: Vec::new(),
        offer_price_usd: list_price,
        financing_type: "conventional".to_string(),
        down_payment_pct: 20.0,
        loan_pct: 80.0,
        earnest_money_pct: 3.0,
        coe_days: 30,
        target_close_date: None,
        loan_contingency_enabled: true,
        loan_contingency_days: 17,
        inspection_contingency_enabled: true,
        inspection_contingency_days: 12,
        appraisal_contingency_enabled: true,
        appraisal_contingency_days: 17,
        rent_back_enabled: false,
        rent_back_days: 0,
        rent_back_deposit_usd: 0,
        rent_back_daily_rate_usd: 0,
        sale_of_property_contingency_enabled: false,
        sale_of_property_address: String::new(),
        sale_of_property_days: 30,
        buyer_agent_commission_pct: 2.5,
        buyer_agent_commission_payer: "seller".to_string(),
        city_transfer_tax_payer: tax_probe.city_default_payer.to_string(),
        county_transfer_tax_payer: tax_probe.county_default_payer.to_string(),
        escrow_fee_payer: clean_payer(Some(who_pays.escrow_fee_payer), "split_50_50"),
        owners_title_payer: clean_payer(Some(who_pays.owners_policy_payer), "seller"),
        lenders_title_payer: clean_payer(Some(who_pays.lenders_policy_payer), "buyer"),
        home_warranty_enabled: true,
        home_warranty_months: 12,
        home_warranty_max_usd: 750,
        home_warranty_payer: "seller".to_string(),
        seller_repairs: String::new(),
        seller_credit_usd: 0,
        included_items: String::new(),
        other_terms: String::new(),
    }
}

/// Applies user step answers or inline edits onto `OfferDraft` cleanly.
pub fn apply_offer_patch(draft: &mut OfferDraft, patch: &Value) {
    if let Some(step) = patch.get("step").and_then(|v| v.as_u64()) {
        let st = (step as u8).clamp(1, 6);
        if !draft.completed_steps.contains(&st) {
            draft.completed_steps.push(st);
            draft.completed_steps.sort_unstable();
        }
        draft.current_step = (st + 1).min(6);
    }
    if let Some(cs) = patch.get("currentStep").and_then(|v| v.as_u64()) {
        draft.current_step = (cs as u8).clamp(1, 6);
    }

    // Group 1: Offer Price
    if let Some(op_val) = patch.get("offerPriceUsd") {
        if op_val.is_null() {
            draft.offer_price_usd = None;
        } else if let Some(p) = opt_pos_i64(Some(op_val)) {
            draft.offer_price_usd = Some(p.clamp(1_000, 500_000_000));
        }
    }

    // Group 2: Downpayment & Loan
    if let Some(ft) = patch.get("financingType").and_then(|v| v.as_str()) {
        let low = ft.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "conventional" | "fha" | "va" | "cash") {
            draft.financing_type = low.clone();
            if low == "cash" {
                draft.down_payment_pct = 100.0;
                draft.loan_pct = 0.0;
                draft.loan_contingency_enabled = false;
                draft.appraisal_contingency_enabled = false;
            }
        }
    }
    if let Some(dp) = opt_f64(patch.get("downPaymentPct")) {
        let clamped = if draft.financing_type == "cash" {
            100.0
        } else {
            round_n(dp.clamp(0.0, 100.0), 2)
        };
        draft.down_payment_pct = clamped;
        draft.loan_pct = round_n((100.0 - clamped).max(0.0), 2);
    } else if let Some(lp) = opt_f64(patch.get("loanPct")) {
        let clamped = if draft.financing_type == "cash" {
            0.0
        } else {
            round_n(lp.clamp(0.0, 100.0), 2)
        };
        draft.loan_pct = clamped;
        draft.down_payment_pct = round_n((100.0 - clamped).max(0.0), 2);
    }
    if let Some(emd) = opt_f64(patch.get("earnestMoneyPct")) {
        draft.earnest_money_pct = round_n(emd.clamp(0.0, 25.0), 2);
    }

    // Group 3: Close of Escrow
    if let Some(days) = opt_i64(patch.get("coeDays")) {
        draft.coe_days = (days.clamp(3, 365)) as u16;
    }
    if let Some(tcd) = patch.get("targetCloseDate") {
        if tcd.is_null() {
            draft.target_close_date = None;
        } else if let Some(s) = tcd.as_str() {
            let trimmed: String = s.trim().chars().take(32).collect();
            draft.target_close_date = if trimmed.is_empty() { None } else { Some(trimmed) };
        }
    }

    // Group 4: Contingencies
    if let Some(b) = patch.get("loanContingencyEnabled").and_then(|v| v.as_bool()) {
        draft.loan_contingency_enabled = b;
    }
    if let Some(d) = opt_i64(patch.get("loanContingencyDays")) {
        draft.loan_contingency_days = d.clamp(0, 120) as u16;
    }
    if let Some(b) = patch.get("inspectionContingencyEnabled").and_then(|v| v.as_bool()) {
        draft.inspection_contingency_enabled = b;
    }
    if let Some(d) = opt_i64(patch.get("inspectionContingencyDays")) {
        draft.inspection_contingency_days = d.clamp(0, 90) as u16;
    }
    if let Some(b) = patch.get("appraisalContingencyEnabled").and_then(|v| v.as_bool()) {
        draft.appraisal_contingency_enabled = b;
    }
    if let Some(d) = opt_i64(patch.get("appraisalContingencyDays")) {
        draft.appraisal_contingency_days = d.clamp(0, 90) as u16;
    }
    if let Some(b) = patch.get("rentBackEnabled").and_then(|v| v.as_bool()) {
        draft.rent_back_enabled = b;
    }
    if let Some(d) = opt_i64(patch.get("rentBackDays")) {
        draft.rent_back_days = d.clamp(0, 180) as u16;
    }
    if let Some(dep) = opt_i64(patch.get("rentBackDepositUsd")) {
        draft.rent_back_deposit_usd = dep.clamp(0, 500_000);
    }
    if let Some(rate) = opt_i64(patch.get("rentBackDailyRateUsd")) {
        draft.rent_back_daily_rate_usd = rate.clamp(0, 25_000);
    }
    if let Some(b) = patch.get("saleOfPropertyContingencyEnabled").and_then(|v| v.as_bool()) {
        draft.sale_of_property_contingency_enabled = b;
    }
    if let Some(s) = patch.get("saleOfPropertyAddress").and_then(|v| v.as_str()) {
        draft.sale_of_property_address = s.trim().chars().take(200).collect();
    }
    if let Some(d) = opt_i64(patch.get("saleOfPropertyDays")) {
        draft.sale_of_property_days = d.clamp(0, 180) as u16;
    }

    // Group 5: Who Pays What
    if let Some(comm) = opt_f64(patch.get("buyerAgentCommissionPct")) {
        draft.buyer_agent_commission_pct = round_n(comm.clamp(0.0, 10.0), 2);
    }
    if let Some(p) = patch.get("buyerAgentCommissionPayer").and_then(|v| v.as_str()) {
        draft.buyer_agent_commission_payer = clean_payer(Some(p), &draft.buyer_agent_commission_payer);
    }
    if let Some(p) = patch.get("cityTransferTaxPayer").and_then(|v| v.as_str()) {
        draft.city_transfer_tax_payer = clean_payer(Some(p), &draft.city_transfer_tax_payer);
    }
    if let Some(p) = patch.get("countyTransferTaxPayer").and_then(|v| v.as_str()) {
        draft.county_transfer_tax_payer = clean_payer(Some(p), &draft.county_transfer_tax_payer);
    }
    if let Some(p) = patch.get("escrowFeePayer").and_then(|v| v.as_str()) {
        draft.escrow_fee_payer = clean_payer(Some(p), &draft.escrow_fee_payer);
    }
    if let Some(p) = patch.get("ownersTitlePayer").and_then(|v| v.as_str()) {
        draft.owners_title_payer = clean_payer(Some(p), &draft.owners_title_payer);
    }
    if let Some(p) = patch.get("lendersTitlePayer").and_then(|v| v.as_str()) {
        draft.lenders_title_payer = clean_payer(Some(p), &draft.lenders_title_payer);
    }
    if let Some(b) = patch.get("homeWarrantyEnabled").and_then(|v| v.as_bool()) {
        draft.home_warranty_enabled = b;
    }
    if let Some(m) = opt_i64(patch.get("homeWarrantyMonths")) {
        draft.home_warranty_months = m.clamp(0, 60) as u16;
    }
    if let Some(w) = opt_i64(patch.get("homeWarrantyMaxUsd")) {
        draft.home_warranty_max_usd = w.clamp(0, 25_000);
    }
    if let Some(p) = patch.get("homeWarrantyPayer").and_then(|v| v.as_str()) {
        let low = p.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "seller" | "buyer") {
            draft.home_warranty_payer = low;
        }
    }

    // Group 6: Other Input
    if let Some(s) = patch.get("sellerRepairs").and_then(|v| v.as_str()) {
        draft.seller_repairs = s.trim().chars().take(1_500).collect();
    }
    if let Some(c) = opt_i64(patch.get("sellerCreditUsd")) {
        draft.seller_credit_usd = c.clamp(0, 5_000_000);
    }
    if let Some(s) = patch.get("includedItems").and_then(|v| v.as_str()) {
        draft.included_items = s.trim().chars().take(600).collect();
    }
    if let Some(s) = patch.get("otherTerms").and_then(|v| v.as_str()) {
        draft.other_terms = s.trim().chars().take(1_500).collect();
    }
}

/// Evaluates an `OfferDraft` against local county/city fee lookup tables and builds:
/// - `runningSummary` (live editable summary updated after every answer)
/// - `markdownSummary` & `printableHtml` (final buyer + agent review document, non-contract)
pub fn build_offer_evaluation(
    draft: &OfferDraft,
    geo: &Value,
    facts: &Value,
    pinned_estimate: Option<&Value>,
    disclosure_red_flags: Option<&[Value]>,
) -> Value {
    let offer_price_f = draft.offer_price_usd.unwrap_or(0) as f64;
    let down_payment_usd = if offer_price_f > 0.0 {
        Some(((offer_price_f * (draft.down_payment_pct / 100.0)).round()) as i64)
    } else {
        None
    };
    let loan_amount_usd = match (draft.offer_price_usd, down_payment_usd) {
        (Some(op), Some(dp)) => Some((op - dp).max(0)),
        _ => None,
    };
    let earnest_money_usd = if offer_price_f > 0.0 {
        Some(((offer_price_f * (draft.earnest_money_pct / 100.0)).round()) as i64)
    } else {
        None
    };

    let commission_total_usd = if offer_price_f > 0.0 {
        ((offer_price_f * (draft.buyer_agent_commission_pct / 100.0)).round()) as i64
    } else {
        0
    };
    let (comm_buyer_usd, comm_seller_usd) = split_amount_by_payer(
        commission_total_usd as f64,
        &draft.buyer_agent_commission_payer,
    );

    let who_pays = lookup_who_pays(geo);
    let tax_decomp = decompose_jurisdiction_transfer_taxes(
        geo,
        offer_price_f,
        loan_amount_usd.unwrap_or(0) as f64,
    );

    let (city_tax_buyer_usd, city_tax_seller_usd) =
        split_amount_by_payer(tax_decomp.city_tax_total_usd, &draft.city_transfer_tax_payer);
    let (county_tax_buyer_usd, county_tax_seller_usd) = split_amount_by_payer(
        tax_decomp.county_state_tax_total_usd,
        &draft.county_transfer_tax_payer,
    );

    let warranty_total_usd = if draft.home_warranty_enabled {
        draft.home_warranty_max_usd.max(0)
    } else {
        0
    };
    let warranty_buyer_usd = if draft.home_warranty_enabled && draft.home_warranty_payer == "buyer" {
        warranty_total_usd
    } else {
        0
    };
    let warranty_seller_usd = if draft.home_warranty_enabled && draft.home_warranty_payer == "seller" {
        warranty_total_usd
    } else {
        0
    };

    let estimated_buyer_cash_before_lender_escrow = down_payment_usd.map(|dp| {
        (dp + comm_buyer_usd
            + city_tax_buyer_usd
            + county_tax_buyer_usd
            + tax_decomp.buyer_mortgage_recording_tax_usd
            + warranty_buyer_usd
            - draft.seller_credit_usd)
            .max(0)
    });

    let mut active_contingencies: Vec<String> = Vec::new();
    if draft.loan_contingency_enabled {
        active_contingencies.push(format!("Loan ({} days)", draft.loan_contingency_days));
    } else {
        active_contingencies.push("Loan Contingency Waived".to_string());
    }
    if draft.inspection_contingency_enabled {
        active_contingencies.push(format!(
            "Inspection ({} days)",
            draft.inspection_contingency_days
        ));
    } else {
        active_contingencies.push("Inspection Contingency Waived".to_string());
    }
    if draft.appraisal_contingency_enabled {
        active_contingencies.push(format!(
            "Appraisal ({} days)",
            draft.appraisal_contingency_days
        ));
    } else {
        active_contingencies.push("Appraisal Contingency Waived".to_string());
    }
    if draft.rent_back_enabled && draft.rent_back_days > 0 {
        active_contingencies.push(format!(
            "Seller Rent-Back ({} days, ${} deposit, ${}/day)",
            draft.rent_back_days, draft.rent_back_deposit_usd, draft.rent_back_daily_rate_usd
        ));
    }
    if draft.sale_of_property_contingency_enabled {
        let addr_part = if draft.sale_of_property_address.is_empty() {
            "Buyer's existing property".to_string()
        } else {
            draft.sale_of_property_address.clone()
        };
        active_contingencies.push(format!(
            "Contingent on Sale of {} ({} days)",
            addr_part, draft.sale_of_property_days
        ));
    }

    let list_price = opt_pos_i64(
        facts
            .get("listPrice")
            .or_else(|| facts.pointer("/mlsListing/listPrice")),
    );

    let price_str = draft
        .offer_price_usd
        .map(|p| fmt_usd(p as f64))
        .unwrap_or_else(|| "Not entered yet".to_string());
    let dp_str = match down_payment_usd {
        Some(dp) => format!("{} ({:.1}%)", fmt_usd(dp as f64), draft.down_payment_pct),
        None => format!("{:.1}%", draft.down_payment_pct),
    };
    let loan_str = match loan_amount_usd {
        Some(ln) => format!(
            "{} ({:.1}% · {})",
            fmt_usd(ln as f64),
            draft.loan_pct,
            draft.financing_type.to_uppercase()
        ),
        None => format!("{:.1}% ({})", draft.loan_pct, draft.financing_type.to_uppercase()),
    };
    let coe_str = match &draft.target_close_date {
        Some(dt) => format!("{} days (Target: {})", draft.coe_days, dt),
        None => format!("{} days from acceptance", draft.coe_days),
    };

    let md = format!(
        "# Buyer Offer Review Summary (Non-Binding)\n\
         > **{disclaimer}**\n\n\
         **Property:** {addr}\n\
         - **1. Offer Price:** {price}\n\
         - **2. Financing Split:** Downpayment {dp} | Loan {loan} | Earnest Deposit {emd:.1}%\n\
         - **3. Close of Escrow (COE):** {coe}\n\
         - **4. Contingencies:** {cont}\n\
         - **5. Who Pays What ({region}):**\n\
           - Buyer Agent Commission ({comm_pct:.2}% = {comm_tot} — negotiable): {comm_payer}\n\
           - City Transfer Tax ({city_tot}): {city_payer}\n\
           - County/State Transfer Tax ({cnty_tot}): {cnty_payer}\n\
           - Escrow / Settlement Fee: {escrow_payer}\n\
           - Owner's Title Insurance: {own_title_payer} | Lender's Title Insurance: {lnd_title_payer}\n\
           - Home Warranty: {warranty_line}\n\
         - **6. Repairs, Credits & Other Terms:**\n\
           - Seller Closing Credit Ask: {credit}\n\
           - Repair Requests: {repairs}\n\
           - Included Items / Other Terms: {other}\n\n\
         > {post_nar}\n\n\
         > {transfer_tax_disc}\n",
        disclaimer = OFFER_SUMMARY_DISCLAIMER,
        post_nar = POST_NAR_BUYER_BROKER_NOTICE,
        transfer_tax_disc = TRANSFER_TAX_CUSTOMARINESS_DISCLAIMER,
        addr = draft.property_address,
        price = price_str,
        dp = dp_str,
        loan = loan_str,
        emd = draft.earnest_money_pct,
        coe = coe_str,
        cont = active_contingencies.join("; "),
        region = who_pays.region_name,
        comm_pct = draft.buyer_agent_commission_pct,
        comm_tot = fmt_usd(commission_total_usd as f64),
        comm_payer = payer_label(&draft.buyer_agent_commission_payer),
        city_tot = fmt_usd(tax_decomp.city_tax_total_usd),
        city_payer = payer_label(&draft.city_transfer_tax_payer),
        cnty_tot = fmt_usd(tax_decomp.county_state_tax_total_usd),
        cnty_payer = payer_label(&draft.county_transfer_tax_payer),
        escrow_payer = payer_label(&draft.escrow_fee_payer),
        own_title_payer = payer_label(&draft.owners_title_payer),
        lnd_title_payer = payer_label(&draft.lenders_title_payer),
        warranty_line = if draft.home_warranty_enabled {
            format!(
                "{} mos up to {} ({})",
                draft.home_warranty_months,
                fmt_usd(warranty_total_usd as f64),
                payer_label(&draft.home_warranty_payer)
            )
        } else {
            "Waived / None".to_string()
        },
        credit = fmt_usd(draft.seller_credit_usd as f64),
        repairs = if draft.seller_repairs.is_empty() {
            "None specified"
        } else {
            draft.seller_repairs.as_str()
        },
        other = if draft.included_items.is_empty() && draft.other_terms.is_empty() {
            "Standard contract terms".to_string()
        } else {
            format!("{} {}", draft.included_items, draft.other_terms)
                .trim()
                .to_string()
        },
    );

    let printable_html = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Offer Summary — {addr}</title>
<style>
  body{{font:14px/1.55 Inter,system-ui,sans-serif;color:#111827;max-width:820px;margin:28px auto;padding:0 20px}}
  .banner{{background:#fef3c7;border:1px solid #f59e0b;color:#78350f;padding:12px 16px;border-radius:10px;font-weight:700;font-size:12.5px;margin-bottom:18px}}
  h1{{font-size:22px;margin:0 0 4px}}
  .sub{{color:#4b5563;font-size:13px;margin-bottom:18px}}
  table{{width:100%;border-collapse:collapse;margin:12px 0 20px}}
  th,td{{text-align:left;padding:9px 11px;border-bottom:1px solid #e5e7eb;vertical-align:top}}
  th{{width:34%;color:#374151;font-weight:700;background:#f9fafb}}
  @media print{{body{{margin:0}}}}
</style></head><body>
<div class="banner">{disclaimer}</div>
<h1>Buyer &amp; Agent Offer Review Summary</h1>
<div class="sub">Subject Property: <strong>{addr}</strong> · Local Custom Schedule: {region}</div>
<table>
  <tr><th>1. Offer Price</th><td><strong>{price}</strong></td></tr>
  <tr><th>2. Downpayment &amp; Loan</th><td>Downpayment: {dp}<br>Loan: {loan}<br>Earnest Money Deposit: {emd:.1}%</td></tr>
  <tr><th>3. Close of Escrow (COE)</th><td>{coe}</td></tr>
  <tr><th>4. Contingencies</th><td>{cont}</td></tr>
  <tr><th>5. Who Pays What</th><td>
    • Buyer Agent Commission ({comm_pct:.2}% = {comm_tot}, negotiable): <strong>{comm_payer}</strong><br>
    • City Transfer Tax ({city_tot}): <strong>{city_payer}</strong><br>
    • County/State Transfer Tax ({cnty_tot}): <strong>{cnty_payer}</strong><br>
    • Escrow / Settlement Fee: <strong>{escrow_payer}</strong><br>
    • Title Insurance: Owner's Policy — <strong>{own_title_payer}</strong> · Lender's Policy — <strong>{lnd_title_payer}</strong><br>
    • Home Warranty: <strong>{warranty_line}</strong>
  </td></tr>
  <tr><th>6. Seller Repairs &amp; Other Terms</th><td>
    • Seller Closing Credit Ask: <strong>{credit}</strong><br>
    • Seller Repairs: {repairs}<br>
    • Included Items / Notes: {other}
  </td></tr>
</table>
<p style="font-size:12px;color:#374151;margin:0 0 8px"><strong>Post-NAR Buyer-Broker Notice:</strong> {post_nar}</p>
<p style="font-size:12px;color:#374151;margin:0 0 8px"><strong>Transfer-Tax &amp; Local Custom Disclaimer:</strong> {transfer_tax_disc}</p>
<p style="font-size:12px;color:#6b7280">{standing}</p>
</body></html>"#,
        disclaimer = encode_text(OFFER_SUMMARY_DISCLAIMER),
        post_nar = encode_text(POST_NAR_BUYER_BROKER_NOTICE),
        transfer_tax_disc = encode_text(TRANSFER_TAX_CUSTOMARINESS_DISCLAIMER),
        addr = encode_text(&draft.property_address),
        region = encode_text(who_pays.region_name),
        price = encode_text(&price_str),
        dp = encode_text(&dp_str),
        loan = encode_text(&loan_str),
        emd = draft.earnest_money_pct,
        coe = encode_text(&coe_str),
        cont = encode_text(&active_contingencies.join(" · ")),
        comm_pct = draft.buyer_agent_commission_pct,
        comm_tot = encode_text(&fmt_usd(commission_total_usd as f64)),
        comm_payer = encode_text(payer_label(&draft.buyer_agent_commission_payer)),
        city_tot = encode_text(&fmt_usd(tax_decomp.city_tax_total_usd)),
        city_payer = encode_text(payer_label(&draft.city_transfer_tax_payer)),
        cnty_tot = encode_text(&fmt_usd(tax_decomp.county_state_tax_total_usd)),
        cnty_payer = encode_text(payer_label(&draft.county_transfer_tax_payer)),
        escrow_payer = encode_text(payer_label(&draft.escrow_fee_payer)),
        own_title_payer = encode_text(payer_label(&draft.owners_title_payer)),
        lnd_title_payer = encode_text(payer_label(&draft.lenders_title_payer)),
        warranty_line = encode_text(&if draft.home_warranty_enabled {
            format!(
                "{} months up to {} ({})",
                draft.home_warranty_months,
                fmt_usd(warranty_total_usd as f64),
                payer_label(&draft.home_warranty_payer)
            )
        } else {
            "Waived / None".to_string()
        }),
        credit = encode_text(&fmt_usd(draft.seller_credit_usd as f64)),
        repairs = encode_text(if draft.seller_repairs.is_empty() {
            "None specified"
        } else {
            draft.seller_repairs.as_str()
        }),
        other = encode_text(&if draft.included_items.is_empty() && draft.other_terms.is_empty() {
            "Standard contract terms".to_string()
        } else {
            format!("{} {}", draft.included_items, draft.other_terms)
                .trim()
                .to_string()
        }),
        standing = encode_text(COPILOT_STANDING_DISCLAIMER),
    );

    let suggested_repair_items: Vec<Value> = disclosure_red_flags
        .unwrap_or(&[])
        .iter()
        .take(6)
        .map(|rf| {
            json!({
                "title": rf.get("title"),
                "severity": rf.get("severity"),
                "sourceDoc": rf.get("sourceDoc"),
                "sourcePage": rf.get("sourcePage"),
            })
        })
        .collect();

    json!({
        "draft": draft,
        "context": {
            "listPriceUsd": list_price,
            "compEstimateRangeUsd": pinned_estimate.and_then(|e| e.get("estimateRangeUsd")).cloned().unwrap_or(Value::Null),
            "SuggestedDisclosureRedFlags": suggested_repair_items,
            "jurisdictionDefaults": {
                "regionName": who_pays.region_name,
                "closingModel": who_pays.closing_model,
                "titleEscrowCustomNote": who_pays.custom_note,
                "transferTaxJurisdiction": tax_decomp.jurisdiction_label,
                "transferTaxCustomNote": tax_decomp.custom_note,
                "transferTaxBreakdown": tax_decomp.breakdown,
                "commissionNegotiabilityNote": POST_NAR_BUYER_BROKER_NOTICE,
                "postNarSettlementNotice": POST_NAR_BUYER_BROKER_NOTICE,
                "transferTaxCustomarinessDisclaimer": TRANSFER_TAX_CUSTOMARINESS_DISCLAIMER,
            }
        },
        "runningSummary": {
            "offerPriceUsd": draft.offer_price_usd,
            "downPaymentUsd": down_payment_usd,
            "downPaymentPct": draft.down_payment_pct,
            "loanAmountUsd": loan_amount_usd,
            "loanPct": draft.loan_pct,
            "financingType": draft.financing_type,
            "earnestMoneyUsd": earnest_money_usd,
            "earnestMoneyPct": draft.earnest_money_pct,
            "coeDays": draft.coe_days,
            "targetCloseDate": draft.target_close_date,
            "activeContingencies": active_contingencies,
            "whoPaysWhat": {
                "buyerAgentCommission": {
                    "pct": draft.buyer_agent_commission_pct,
                    "totalUsd": commission_total_usd,
                    "payer": draft.buyer_agent_commission_payer,
                    "buyerShareUsd": comm_buyer_usd,
                    "sellerShareUsd": comm_seller_usd,
                },
                "cityTransferTax": {
                    "totalUsd": tax_decomp.city_tax_total_usd.round() as i64,
                    "payer": draft.city_transfer_tax_payer,
                    "buyerShareUsd": city_tax_buyer_usd,
                    "sellerShareUsd": city_tax_seller_usd,
                },
                "countyTransferTax": {
                    "totalUsd": tax_decomp.county_state_tax_total_usd.round() as i64,
                    "payer": draft.county_transfer_tax_payer,
                    "buyerShareUsd": county_tax_buyer_usd,
                    "sellerShareUsd": county_tax_seller_usd,
                },
                "buyerMortgageRecordingTaxUsd": tax_decomp.buyer_mortgage_recording_tax_usd,
                "escrowFeePayer": draft.escrow_fee_payer,
                "ownersTitlePayer": draft.owners_title_payer,
                "lendersTitlePayer": draft.lenders_title_payer,
                "homeWarranty": {
                    "enabled": draft.home_warranty_enabled,
                    "months": draft.home_warranty_months,
                    "maxUsd": warranty_total_usd,
                    "payer": draft.home_warranty_payer,
                    "buyerShareUsd": warranty_buyer_usd,
                    "sellerShareUsd": warranty_seller_usd,
                }
            },
            "sellerCreditUsd": draft.seller_credit_usd,
            "sellerRepairs": draft.seller_repairs,
            "estimatedBuyerCashBeforeLenderFeesUsd": estimated_buyer_cash_before_lender_escrow,
        },
        "finalReview": {
            "isContract": false,
            "disclaimer": OFFER_SUMMARY_DISCLAIMER,
            "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
            "postNarSettlementNotice": POST_NAR_BUYER_BROKER_NOTICE,
            "transferTaxDisclaimer": TRANSFER_TAX_CUSTOMARINESS_DISCLAIMER,
            "markdownSummary": md,
            "printableHtml": printable_html,
        }
    })
}

// =================================================================================================
// Renter Copilot Workflows (Functions 1–3 for `role = "renter"`)
// =================================================================================================

fn report_module<'a>(report: &'a Value, key: &str) -> Option<&'a Value> {
    report
        .pointer(&format!("/modules/{key}/data"))
        .filter(|v| v.is_object())
        .or_else(|| report.get(key).filter(|v| v.is_object()))
}

fn quantile_sorted_f64(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    if sorted.len() == 1 {
        return Some(sorted[0]);
    }
    let pos = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        Some(sorted[lo])
    } else {
        let frac = pos - lo as f64;
        Some(sorted[lo] * (1.0 - frac) + sorted[hi] * frac)
    }
}

fn parse_ac_cooling_warning(hab: Option<&Value>) -> (bool, Option<String>) {
    match hab.and_then(|h| h.get("acCoolingWarning")) {
        Some(Value::Bool(true)) => (true, None),
        Some(Value::String(s)) => {
            let clean = s.trim();
            if clean.is_empty() {
                (false, None)
            } else {
                (true, Some(clean.to_string()))
            }
        }
        _ => (false, None),
    }
}

fn resolve_fiber_available(
    report: Option<&Value>,
    hab: Option<&Value>,
    diligence: Option<&Value>,
) -> Option<bool> {
    hab.and_then(|h| h.pointer("/wfhInternetSummary/hasFiber"))
        .and_then(Value::as_bool)
        .or_else(|| {
            diligence.and_then(|d| {
                d.pointer("/connectivity/fiberConfirmedAddress")
                    .or_else(|| d.pointer("/connectivity/fcc/fiberAvailable"))
                    .or_else(|| d.pointer("/connectivity/broadbandCatalog/fiberAvailable"))
                    .or_else(|| d.pointer("/broadband/fiberAvailable"))
                    .and_then(Value::as_bool)
            })
        })
        .or_else(|| {
            report
                .and_then(|r| report_module(r, "broadband"))
                .and_then(|b| {
                    b.get("fiberConfirmedAddress")
                        .or_else(|| b.get("fiberAvailable"))
                        .and_then(Value::as_bool)
                })
        })
}

fn resolve_renter_address(geo: &Value, facts: &Value, slug: &str) -> String {
    geo.get("displayAddress")
        .or_else(|| geo.get("matchedAddress"))
        .or_else(|| facts.get("address"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(slug)
        .to_string()
}

fn extract_grounded_rental_comps(valuation: Option<&Value>) -> (Vec<Value>, Vec<f64>) {
    let Some(val) = valuation else {
        return (Vec::new(), Vec::new());
    };
    let mut raw_list: Vec<&Value> = Vec::new();
    for ptr in [
        "/rentResearch/comps",
        "/rentalResearch/comps",
        "/investorMetrics/rentalResearch/comps",
        "/rentResearch/examples",
        "/rentalComps",
    ] {
        if let Some(arr) = val.pointer(ptr).and_then(Value::as_array) {
            if !arr.is_empty() {
                raw_list.extend(arr.iter().filter(|v| v.is_object()));
                break;
            }
        }
    }

    let mut out = Vec::new();
    let mut rents = Vec::new();
    for item in raw_list.into_iter().take(15) {
        if is_synthetic_comp_value(item) {
            continue;
        }
        let rent = opt_f64(
            item.get("monthlyRent")
                .or_else(|| item.get("rent"))
                .or_else(|| item.get("adjustedRent"))
                .or_else(|| item.get("price")),
        )
        .filter(|&r| r > 0.0);
        let Some(r_val) = rent else {
            continue;
        };
        let label = item
            .get("address")
            .or_else(|| item.get("title"))
            .or_else(|| item.get("label"))
            .and_then(Value::as_str)
            .unwrap_or("Local Rental Comp");
        let raw_rent = opt_f64(item.get("rawMonthlyRent")).filter(|&r| r > 0.0).unwrap_or(r_val);
        let adj_rent = opt_f64(item.get("adjustedMonthlyRent").or_else(|| item.get("adjustedRent")))
            .filter(|&r| r > 0.0)
            .unwrap_or(r_val);
        rents.push(r_val);
        out.push(json!({
            "title": label,
            "address": label,
            "monthlyRent": r_val.round() as i64,
            "rawMonthlyRent": raw_rent.round() as i64,
            "adjustedMonthlyRent": adj_rent.round() as i64,
            "beds": opt_f64(item.get("beds")).filter(|&b| b >= 0.0),
            "baths": opt_f64(item.get("baths")).filter(|&b| b > 0.0),
            "sqft": opt_pos_i64(item.get("sqft")),
            "distanceMi": opt_f64(item.get("distanceMi")).map(|d| round_n(d, 2)),
            "kind": item.get("kind").or_else(|| item.get("exampleKind")).and_then(Value::as_str).unwrap_or("home"),
        }));
    }
    rents.sort_by(f64::total_cmp);
    (out, rents)
}

/// Renter Function 1 — Fair-Rent & Comps Check.
///
/// Pulls from `valuation.rentResearch` + `modules.renterIntel.data` (`fairRent`, `monthlyCost`,
/// `moveInCash`) to summarize asking rent vs. local comp median/P25/P75, net-effective rent,
/// true all-in monthly burn (utilities + fees + HO-4), and any suspiciously-low scam flag.
/// Never invents asking rent or missing comps (Data Honesty).
pub fn compute_renter_fair_rent_check(
    slug: &str,
    geo: &Value,
    facts: &Value,
    report: Option<&Value>,
    asking_rent_override: Option<f64>,
) -> Value {
    let matched_address = resolve_renter_address(geo, facts, slug);
    let renter_intel = report.and_then(|r| report_module(r, "renterIntel"));
    let valuation = report.and_then(|r| report_module(r, "valuation"));
    let rent_research = valuation
        .and_then(|v| v.get("rentResearch"))
        .filter(|v| v.is_object());
    let rental_research = valuation
        .and_then(|v| {
            v.get("rentalResearch")
                .or_else(|| v.pointer("/investorMetrics/rentalResearch"))
        })
        .filter(|v| v.is_object());
    let rental_summary = valuation
        .and_then(|v| v.get("rentalSummary"))
        .filter(|v| v.is_object());

    let ri_asking = renter_intel
        .and_then(|r| {
            opt_f64(r.pointer("/monthlyCost/askingRent"))
                .or_else(|| opt_f64(r.pointer("/inputs/askingRent")))
        })
        .filter(|&v| v > 0.0);
    let override_clean = asking_rent_override.filter(|v| v.is_finite() && *v > 0.0);
    let asking_rent = override_clean
        .or(ri_asking)
        .or_else(|| report.and_then(|r| opt_f64(r.pointer("/rentalInputs/askingRent"))).filter(|&v| v > 0.0));
    let asking_overridden = match (override_clean, ri_asking) {
        (Some(ov), Some(ri)) => (ov - ri).abs() > 1e-6,
        (Some(_), None) => true,
        _ => false,
    };

    let lease_months = renter_intel
        .and_then(|r| opt_pos_i64(r.pointer("/inputs/leaseMonths")))
        .or_else(|| report.and_then(|r| opt_pos_i64(r.pointer("/rentalInputs/leaseMonths"))))
        .map(|m| m.clamp(1, 36) as u16);
    let concession_months_free = renter_intel
        .and_then(|r| opt_f64(r.pointer("/inputs/concessionMonthsFree")))
        .or_else(|| report.and_then(|r| opt_f64(r.pointer("/rentalInputs/concessionMonthsFree"))))
        .filter(|&c| c >= 0.0);

    let net_effective_rent = if !asking_overridden {
        renter_intel
            .and_then(|r| opt_f64(r.pointer("/monthlyCost/netEffectiveRent")))
            .filter(|&v| v > 0.0)
            .or(asking_rent)
    } else {
        asking_rent.map(|ask| {
            let term = f64::from(lease_months.unwrap_or(12));
            let free = concession_months_free.unwrap_or(0.0).min(term * 0.5);
            if free > 0.0 && term > 0.0 {
                round_n(ask * (term - free) / term, 2)
            } else {
                ask
            }
        })
    };

    let modeled_utilities = renter_intel
        .and_then(|r| opt_f64(r.pointer("/monthlyCost/modeledUtilitiesTotal")))
        .filter(|&v| v >= 0.0);
    let tenant_paid_utilities = renter_intel
        .and_then(|r| opt_f64(r.pointer("/monthlyCost/tenantPaidUtilitiesTotal")))
        .filter(|&v| v >= 0.0);
    let included_utilities_savings = renter_intel
        .and_then(|r| opt_f64(r.pointer("/monthlyCost/landlordIncludedUtilitiesSavings")))
        .filter(|&v| v >= 0.0);
    let recurring_fees = renter_intel
        .and_then(|r| opt_f64(r.pointer("/monthlyCost/recurringFeesTotal")))
        .filter(|&v| v >= 0.0);
    let ho4_monthly = renter_intel
        .and_then(|r| opt_f64(r.pointer("/monthlyCost/ho4InsuranceMonthly")))
        .filter(|&v| v >= 0.0);
    let ho4_gap_warnings: Vec<String> = renter_intel
        .and_then(|r| r.pointer("/monthlyCost/ho4GapWarnings"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let utilities_breakdown = renter_intel
        .and_then(|r| r.pointer("/monthlyCost/utilitiesBreakdown"))
        .cloned()
        .unwrap_or_else(|| json!([]));

    let true_all_in_monthly = if !asking_overridden {
        renter_intel
            .and_then(|r| opt_f64(r.pointer("/monthlyCost/trueAllInMonthly")))
            .filter(|&v| v > 0.0)
    } else if let (Some(ner), Some(_)) = (net_effective_rent, renter_intel) {
        Some(round_n(
            ner + tenant_paid_utilities.unwrap_or(0.0)
                + recurring_fees.unwrap_or(0.0)
                + ho4_monthly.unwrap_or(0.0),
            2,
        ))
    } else {
        None
    };

    let move_in_cash = if let Some(mic) = renter_intel.and_then(|r| r.get("moveInCash")).filter(|v| v.is_object()) {
        mic.clone()
    } else {
        json!({
            "firstMonth": asking_rent,
            "securityDeposit": Value::Null,
            "depositExceedsStateCap": Value::Null,
            "depositCapMaxUsd": Value::Null,
            "lastMonth": Value::Null,
            "petDeposit": Value::Null,
            "adminAppFees": Value::Null,
            "estimatedTotalMoveInCash": Value::Null,
        })
    };

    // Local rental comps & distribution
    let (comps, comp_rents) = extract_grounded_rental_comps(valuation);
    let comp_median = renter_intel
        .and_then(|r| opt_f64(r.pointer("/fairRent/compMedianMonthly")))
        .filter(|&v| v > 0.0)
        .or_else(|| {
            rent_research
                .and_then(|rr| {
                    opt_f64(rr.get("wholeHomeMonthly"))
                        .or_else(|| opt_f64(rr.get("adjustedMedianMonthly")))
                        .or_else(|| opt_f64(rr.get("rawMedianMonthly")))
                        .or_else(|| opt_f64(rr.get("recommendedMonthlyRent")))
                })
                .filter(|&v| v > 0.0)
        })
        .or_else(|| {
            rental_research
                .and_then(|rr| opt_f64(rr.get("wholeHomeMonthly")))
                .filter(|&v| v > 0.0)
        })
        .or_else(|| {
            rental_summary
                .and_then(|rs| {
                    opt_f64(rs.get("medianRent"))
                        .or_else(|| opt_f64(rs.get("recommendedMonthlyRent")))
                        .or_else(|| opt_f64(rs.get("subjectEstRent")))
                })
                .filter(|&v| v > 0.0)
        })
        .or_else(|| quantile_sorted_f64(&comp_rents, 0.50));

    let comp_p25 = renter_intel
        .and_then(|r| opt_f64(r.pointer("/fairRent/compP25Monthly")))
        .filter(|&v| v > 0.0)
        .or_else(|| rent_research.and_then(|rr| opt_f64(rr.get("lowMonthly"))).filter(|&v| v > 0.0))
        .or_else(|| if comp_rents.len() >= 2 { quantile_sorted_f64(&comp_rents, 0.25) } else { None });

    let comp_p75 = renter_intel
        .and_then(|r| opt_f64(r.pointer("/fairRent/compP75Monthly")))
        .filter(|&v| v > 0.0)
        .or_else(|| rent_research.and_then(|rr| opt_f64(rr.get("highMonthly"))).filter(|&v| v > 0.0))
        .or_else(|| if comp_rents.len() >= 2 { quantile_sorted_f64(&comp_rents, 0.75) } else { None });

    let comp_count = renter_intel
        .and_then(|r| opt_i64(r.pointer("/fairRent/compCount")))
        .filter(|&c| c >= 0)
        .map(|c| c as usize)
        .or_else(|| {
            rent_research
                .and_then(|rr| opt_i64(rr.get("sampleCount")))
                .filter(|&c| c >= 0)
                .map(|c| c as usize)
        })
        .unwrap_or(comps.len());

    let bucket_kind = renter_intel
        .and_then(|r| non_empty_str_ptr(r, "/fairRent/bucketKind"))
        .unwrap_or("whole_home");

    let compare_rent = net_effective_rent.or(asking_rent);
    let delta_pct = match (compare_rent, comp_median) {
        (Some(ask), Some(med)) if med > 0.0 => Some(round_n(((ask / med) - 1.0) * 100.0, 1)),
        _ => None,
    };

    let (verdict, scam_risk_flag, scam_risk_reason) = if !asking_overridden {
        if let Some(ri_verdict) = renter_intel.and_then(|r| non_empty_str_ptr(r, "/fairRent/verdict")) {
            let scam = renter_intel
                .and_then(|r| r.pointer("/fairRent/scamRiskFlag"))
                .and_then(Value::as_bool)
                .unwrap_or(ri_verdict == "suspiciously_low");
            let reason = renter_intel
                .and_then(|r| non_empty_str_ptr(r, "/fairRent/scamRiskReason"))
                .map(str::to_string)
                .or_else(|| {
                    scam.then(|| {
                        "Asking rent is >35% below the local comp median — verify deed ownership, tour the interior in person, and never wire funds or pay deposits sight unseen.".to_string()
                    })
                });
            (ri_verdict.to_string(), scam, reason)
        } else {
            classify_fair_rent_verdict(delta_pct, comp_count)
        }
    } else {
        classify_fair_rent_verdict(delta_pct, comp_count)
    };

    let mut takeaways: Vec<String> = Vec::new();
    match (asking_rent, comp_median, delta_pct) {
        (Some(ask), Some(med), Some(d)) => {
            let dir = if d > 0.0 {
                format!("{d:.1}% above")
            } else if d < 0.0 {
                format!("{:.1}% below", d.abs())
            } else {
                "right in line with".to_string()
            };
            takeaways.push(format!(
                "Asking rent ({}/mo) is {} the local comparable median ({}/mo across {} comp(s)).",
                fmt_usd(ask),
                dir,
                fmt_usd(med),
                comp_count
            ));
        }
        (Some(ask), None, _) => {
            takeaways.push(format!(
                "Asking rent is {}/mo, but insufficient local rental comps are loaded to benchmark fair-market percentile.",
                fmt_usd(ask)
            ));
        }
        (None, Some(med), _) => {
            takeaways.push(format!(
                "No asking rent entered yet; local comparable median is {}/mo (P25 {} – P75 {}). Enter the listing's asking rent to compute fair-rent delta and true monthly burn.",
                fmt_usd(med),
                comp_p25.map(fmt_usd).unwrap_or_else(|| "n/a".to_string()),
                comp_p75.map(fmt_usd).unwrap_or_else(|| "n/a".to_string())
            ));
        }
        _ => {
            takeaways.push("No asking rent or local rental comps are present yet; enter asking rent to evaluate monthly cost.".to_string());
        }
    }

    if let (Some(ask), Some(ner)) = (asking_rent, net_effective_rent) {
        if (ask - ner).abs() >= 1.0 {
            takeaways.push(format!(
                "Net-effective monthly rent after concessions is {}/mo (vs. {}/mo face rent).",
                fmt_usd(ner),
                fmt_usd(ask)
            ));
        }
    }
    if let Some(burn) = true_all_in_monthly {
        takeaways.push(format!(
            "Estimated true all-in monthly burn (rent + tenant-paid utilities + recurring fees + HO-4 renter's insurance): {}/mo.",
            fmt_usd(burn)
        ));
    }
    if scam_risk_flag {
        takeaways.push(
            scam_risk_reason
                .clone()
                .unwrap_or_else(|| "Suspiciously low asking rent flagged — verify ownership and tour in person before sending any funds.".to_string()),
        );
    }
    if move_in_cash
        .get("depositExceedsStateCap")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let dep_txt = opt_f64(move_in_cash.get("securityDeposit"))
            .map(fmt_usd)
            .unwrap_or_else(|| "Entered deposit".to_string());
        let cap_txt = opt_f64(move_in_cash.get("depositCapMaxUsd"))
            .map(fmt_usd)
            .unwrap_or_else(|| "statutory cap".to_string());
        takeaways.push(format!(
            "Security deposit warning: {dep_txt} exceeds the state statutory cap baseline ({cap_txt})."
        ));
    }

    let summary = if scam_risk_flag {
        format!(
            "Potential below-market outlier / scam alert for {matched_address}: asking rent is {}% below local comp median — verify landlord ownership before sharing personal documents or deposits.",
            delta_pct.map(|d| d.abs()).unwrap_or(0.0)
        )
    } else if let (Some(ask), Some(med)) = (asking_rent, comp_median) {
        let burn_part = true_all_in_monthly
            .map(|b| format!(" True all-in monthly burn is estimated at {}/mo.", fmt_usd(b)))
            .unwrap_or_default();
        format!(
            "{matched_address}: asking {}/mo vs. local comp median {}/mo (verdict: {}).{}",
            fmt_usd(ask),
            fmt_usd(med),
            verdict.replace('_', " "),
            burn_part
        )
    } else if let Some(med) = comp_median {
        format!(
            "{matched_address}: local rental comp median is {}/mo. Enter an asking rent to benchmark fairness and calculate true all-in monthly burn.",
            fmt_usd(med)
        )
    } else {
        format!(
            "{matched_address}: enter an asking rent and refresh local rental comps to evaluate fair rent and true monthly burn."
        )
    };

    let multi_unit_guard = renter_intel
        .and_then(|r| r.get("multiUnitGuard"))
        .cloned()
        .unwrap_or(Value::Null);

    json!({
        "function": "renter_fair_rent",
        "role": "renter",
        "slug": slug,
        "matchedAddress": matched_address,
        "monthlyCost": {
            "askingRent": asking_rent,
            "netEffectiveRent": net_effective_rent,
            "concessionMonthsFree": concession_months_free,
            "leaseMonths": lease_months,
            "modeledUtilitiesTotal": modeled_utilities,
            "tenantPaidUtilitiesTotal": tenant_paid_utilities,
            "landlordIncludedUtilitiesSavings": included_utilities_savings,
            "recurringFeesTotal": recurring_fees,
            "ho4InsuranceMonthly": ho4_monthly,
            "ho4GapWarnings": ho4_gap_warnings,
            "trueAllInMonthly": true_all_in_monthly,
            "utilitiesBreakdown": utilities_breakdown,
        },
        "moveInCash": move_in_cash,
        "fairRent": {
            "compMedianMonthly": comp_median.map(|v| v.round() as i64),
            "compP25Monthly": comp_p25.map(|v| v.round() as i64),
            "compP75Monthly": comp_p75.map(|v| v.round() as i64),
            "compCount": comp_count,
            "bucketKind": bucket_kind,
            "deltaPct": delta_pct,
            "verdict": verdict,
            "scamRiskFlag": scam_risk_flag,
            "scamRiskReason": scam_risk_reason,
        },
        "comps": comps,
        "multiUnitGuard": multi_unit_guard,
        "summary": summary,
        "keyTakeaways": takeaways,
        "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
    })
}

fn classify_fair_rent_verdict(
    delta_pct: Option<f64>,
    comp_count: usize,
) -> (String, bool, Option<String>) {
    let Some(d) = delta_pct else {
        return ("insufficient_data".to_string(), false, None);
    };
    if d < -35.0 && comp_count >= 3 {
        (
            "suspiciously_low".to_string(),
            true,
            Some("Asking rent is more than 35% below the local comparable median across at least 3 comps — verify landlord ownership via county records, tour the interior in person, and never wire deposits sight unseen.".to_string()),
        )
    } else if d < -10.0 {
        ("below_market".to_string(), false, None)
    } else if d > 10.0 {
        ("above_market".to_string(), false, None)
    } else {
        ("fair".to_string(), false, None)
    }
}

/// Renter Function 2 — Lease & Habitability Priority Reader.
///
/// Synthesizes `report.leaseReview` (if uploaded, citing exact red flags & public-record
/// cross-checks) PLUS always-available public-record tenant checks (`renterIntel.tenantProtections`
/// rent-control/deposit-cap rules, `titleLegalRadar` pre-foreclosure/NOD warning,
/// `permitsAndCondition` open code-enforcement violations, pre-1978 lead paint, day/night noise
/// & nearby construction). Explicitly reports when no lease PDF has been uploaded yet and prompts
/// the user to upload it.
pub fn build_renter_lease_and_habitability_reader(
    slug: &str,
    geo: &Value,
    facts: &Value,
    report: Option<&Value>,
    lease_review_override: Option<&Value>,
) -> Value {
    let matched_address = resolve_renter_address(geo, facts, slug);
    let renter_intel = report.and_then(|r| report_module(r, "renterIntel"));
    let title_radar = report.and_then(|r| report_module(r, "titleLegalRadar"));
    let permits_cond = report.and_then(|r| {
        report_module(r, "permitsAndCondition").or_else(|| report_module(r, "condition"))
    });
    let living_intel = report.and_then(|r| report_module(r, "buyerLivingIntel"));
    let hazards = report.and_then(|r| report_module(r, "hazards"));
    let environment = report.and_then(|r| report_module(r, "environment"));
    let diligence = report.and_then(|r| report_module(r, "buyerDiligence"));

    let lease_review = lease_review_override
        .filter(|v| v.is_object() && !v.as_object().map_or(true, |m| m.is_empty()))
        .or_else(|| {
            report.and_then(|r| {
                r.get("leaseReview")
                    .or_else(|| r.pointer("/modules/leaseReview/data"))
                    .filter(|v| v.is_object() && !v.as_object().map_or(true, |m| m.is_empty()))
            })
        });

    let has_uploaded_lease = lease_review.is_some();
    let lease_red_flags: Vec<Value> = lease_review
        .and_then(|lr| lr.get("redFlags"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let lease_cross_checks: Vec<Value> = lease_review
        .and_then(|lr| lr.get("publicRecordCrossChecks"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let lease_financial_terms = lease_review
        .and_then(|lr| lr.get("financialTerms"))
        .cloned()
        .unwrap_or(Value::Null);
    let lease_neg_questions: Vec<String> = lease_review
        .and_then(|lr| lr.get("negotiationQuestions"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let high_lease_flags = lease_red_flags
        .iter()
        .filter(|rf| rf.get("severity").and_then(Value::as_str) == Some("high"))
        .count();
    let state_law_conflicts = lease_red_flags
        .iter()
        .filter(|rf| rf.get("stateLawConflict").and_then(Value::as_bool) == Some(true))
        .count();

    let upload_prompt = if has_uploaded_lease {
        Value::Null
    } else {
        json!("No lease agreement PDF or text has been uploaded yet. Upload your draft lease in the AI Lease Review Studio to screen for excessive deposits, auto-renewal traps, junk fees, unlawful waivers, and mismatches against public property records.")
    };

    let hab = renter_intel.and_then(|r| r.get("habitabilityAndRisk"));
    let protections = renter_intel
        .and_then(|r| r.get("tenantProtections"))
        .filter(|v| v.is_object());

    let mut priority_alerts: Vec<Value> = Vec::new();
    for rf in &lease_red_flags {
        priority_alerts.push(json!({
            "source": "uploaded_lease",
            "severity": rf.get("severity").and_then(Value::as_str).unwrap_or("medium"),
            "category": rf.get("category").and_then(Value::as_str).unwrap_or("lease_clause"),
            "title": rf.get("title").and_then(Value::as_str).unwrap_or("Lease Clause Flag"),
            "detail": rf.get("detail").and_then(Value::as_str).unwrap_or(""),
            "stateLawConflict": rf.get("stateLawConflict").and_then(Value::as_bool).unwrap_or(false),
            "citation": rf.get("citation").cloned().unwrap_or(Value::Null),
        }));
    }
    for cc in &lease_cross_checks {
        if cc.get("status").and_then(Value::as_str) == Some("clear") {
            continue;
        }
        priority_alerts.push(json!({
            "source": "lease_public_record_cross_check",
            "severity": cc.get("severity").and_then(Value::as_str).unwrap_or("high"),
            "status": cc.get("status").and_then(Value::as_str).unwrap_or("warning"),
            "category": cc
                .get("code")
                .or_else(|| cc.get("category"))
                .and_then(Value::as_str)
                .unwrap_or("public_record_mismatch"),
            "title": cc.get("title").and_then(Value::as_str).unwrap_or("Public-Record Cross-Check"),
            "detail": cc.get("detail").and_then(Value::as_str).unwrap_or(""),
            "publicRecordEvidence": cc.get("publicRecordEvidence").cloned().unwrap_or(Value::Null),
            "citation": cc.get("citation").cloned().unwrap_or(Value::Null),
        }));
    }

    // Priority 1: Rent Control, Deposit Cap & Tenant Protections
    let (tp_status, tp_severity, tp_summary, tp_highlights) = if let Some(tp) = protections {
        let rc_status = non_empty_str_ptr(tp, "/rentControlStatus").unwrap_or("unknown");
        let rc_prog = non_empty_str_ptr(tp, "/rentControlProgram");
        let cap_mo = opt_f64(tp.get("securityDepositCapMonths"));
        let ret_days = opt_i64(tp.get("depositReturnDays"));
        let entry_hrs = opt_i64(tp.get("entryNoticeHours"));
        let mut hl = Vec::new();
        if let Some(prog) = rc_prog {
            hl.push(format!("Rent-control program: {prog} (status: {rc_status})"));
        } else {
            hl.push(format!("Rent-control status: {rc_status}"));
        }
        if let Some(formula) = non_empty_str_ptr(tp, "/annualCapFormula") {
            hl.push(format!("Annual cap formula: {formula}"));
        }
        if let Some(cm) = cap_mo {
            hl.push(format!("State security deposit cap baseline: {cm:.1} month(s)"));
        } else if let Some(note) = non_empty_str_ptr(tp, "/depositCapNote") {
            hl.push(format!("Deposit rule: {note}"));
        }
        if let Some(d) = ret_days {
            hl.push(format!("Deposit return deadline: {d} days"));
        }
        if let Some(h) = entry_hrs {
            hl.push(format!("Non-emergency entry notice: {h} hours"));
        }
        let dep_exceeds = renter_intel
            .and_then(|r| r.pointer("/moveInCash/depositExceedsStateCap"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sev = if dep_exceeds {
            priority_alerts.push(json!({
                "source": "public_record",
                "severity": "high",
                "category": "deposit_cap",
                "title": "Security deposit exceeds state statutory cap baseline",
                "detail": non_empty_str_ptr(tp, "/depositCapNote").unwrap_or("Entered security deposit exceeds state statutory maximum."),
                "citation": Value::Null,
            }));
            "high"
        } else {
            "info"
        };
        ("available", sev, hl.join(" · "), hl)
    } else {
        let st = geo.get("state").and_then(Value::as_str).unwrap_or("").trim();
        let msg = if st.is_empty() {
            "Tenant protection baseline is not loaded yet — refresh Renter Intel to check state deposit caps, entry notice, and local rent-control coverage.".to_string()
        } else {
            format!("Tenant protection profile for {st} is not attached yet — refresh Renter Intel to load statutory deposit caps, return windows, and rent-control rules.")
        };
        ("pending_renter_intel", "info", msg, Vec::new())
    };

    // Priority 2: Landlord Distress & Pre-Foreclosure / NOD Warning (`titleLegalRadar`)
    let fc_flag_ri = hab
        .and_then(|h| h.get("preForeclosureOrDistressFlag"))
        .and_then(Value::as_bool);
    let fc_stage = title_radar
        .and_then(|t| non_empty_str_ptr(t, "/foreclosureAndDistress/distressStage"))
        .or_else(|| non_empty_str_ptr(facts, "/foreclosure/status"));
    let fc_active_radar = title_radar
        .and_then(|t| {
            t.pointer("/foreclosureAndDistress/isActivelyDistressed")
                .or_else(|| t.pointer("/foreclosureAndDistress/activeDistress"))
        })
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || fc_stage.map_or(false, |s| {
            let lc = s.to_ascii_lowercase();
            lc.contains("nod")
                || lc.contains("nts")
                || lc.contains("preforeclos")
                || lc.contains("pre_foreclos")
                || lc.contains("default")
                || lc.contains("foreclos")
                || lc.contains("tax_lien")
        });
    let distress_active = fc_flag_ri.unwrap_or(false) || fc_active_radar;
    let mut distress_signals: Vec<String> = hab
        .and_then(|h| h.get("distressSignals"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if distress_signals.is_empty() {
        if let Some(stage) = fc_stage.filter(|_| distress_active) {
            distress_signals.push(format!("Public-record foreclosure/distress stage: {stage}"));
        }
    }
    let (fc_status, fc_severity, fc_summary) = if distress_active {
        let detail = format!(
            "Active pre-foreclosure / NOD or landlord distress signal detected ({}). Confirm owner-of-record, mortgage standing, and federal/state post-foreclosure tenant protections before paying any deposit.",
            if distress_signals.is_empty() {
                "public recorder alert".to_string()
            } else {
                distress_signals.join("; ")
            }
        );
        priority_alerts.push(json!({
            "source": "public_record",
            "severity": "high",
            "category": "landlord_distress",
            "title": "Pre-foreclosure / NOD landlord distress warning",
            "detail": detail,
            "citation": Value::Null,
        }));
        ("flagged", "high", detail)
    } else if title_radar.is_some() || fc_flag_ri.is_some() {
        (
            "clear",
            "clear",
            "No active pre-foreclosure NOD, NTS, or tax-default filing surfaced in available public records.".to_string(),
        )
    } else {
        (
            "pending_full_report",
            "info",
            "Title & Legal Radar has not been run yet — open the full report to screen for landlord pre-foreclosure/NOD or tax liens.".to_string(),
        )
    };

    // Priority 3: Open Code-Enforcement Violations (`permitsAndCondition` + `titleLegalRadar`)
    let open_code_count = hab
        .and_then(|h| opt_i64(h.get("openCodeViolationsCount")))
        .or_else(|| {
            title_radar.and_then(|t| opt_i64(t.pointer("/litigationAndDockets/codeEnforcement/openCount")))
        })
        .or_else(|| {
            permits_cond.and_then(|p| {
                opt_i64(p.pointer("/codeEnforcement/openCount"))
                    .or_else(|| opt_i64(p.get("openCodeViolationsCount")))
                    .or_else(|| {
                        p.pointer("/codeEnforcement/openViolations")
                            .or_else(|| p.get("openViolations"))
                            .and_then(Value::as_array)
                            .map(|a| a.len() as i64)
                    })
                    .or_else(|| {
                        (p.pointer("/codeEnforcement/hasOpenViolation")
                            .and_then(Value::as_bool)
                            == Some(true))
                        .then_some(1)
                    })
            })
        });
    let code_flags: Vec<String> = hab
        .and_then(|h| h.get("codeEnforcementFlags"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let (ce_status, ce_severity, ce_summary) = match open_code_count {
        Some(n) if n > 0 => {
            let detail = format!(
                "{n} open municipal code-enforcement violation(s) detected in public records{}. Request written proof of permit sign-off / abatement prior to move-in.",
                if code_flags.is_empty() {
                    String::new()
                } else {
                    format!(": {}", code_flags.join("; "))
                }
            );
            priority_alerts.push(json!({
                "source": "public_record",
                "severity": "high",
                "category": "code_enforcement",
                "title": format!("{n} open code-enforcement violation(s) on parcel"),
                "detail": detail,
                "citation": Value::Null,
            }));
            ("flagged", "high", detail)
        }
        Some(_) => (
            "clear",
            "clear",
            "0 open code-enforcement violations returned in available municipal records.".to_string(),
        ),
        None => (
            "pending_full_report",
            "info",
            "Municipal code-enforcement records were not present in this lookup — verify open complaints or unpermitted unit status with the local building department.".to_string(),
        ),
    };

    // Priority 4: Pre-1978 Lead-Based Paint & Flood Disclosure / Hazards
    let year_built = opt_pos_i64(facts.get("yearBuilt")).filter(|&y| y > 1700);
    let lead_pre_1978 = hab
        .and_then(|h| h.get("leadPaintPre1978"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| year_built.map_or(false, |y| y < 1978));
    let sfha_flood = hazards
        .and_then(|hz| hz.pointer("/flood/sfha"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let flood_zone = hazards.and_then(|hz| non_empty_str_ptr(hz, "/flood/zone"));
    let mut lead_hazard_highlights = Vec::new();
    let mut lead_hazard_sev = "clear";
    if lead_pre_1978 {
        lead_hazard_sev = "medium";
        let yb_lbl = year_built
            .map(|y| format!("Built {y}"))
            .unwrap_or_else(|| "Pre-1978 structure".to_string());
        let note = format!("{yb_lbl} — Federal law (42 U.S.C. § 4852d) requires a signed Lead-Based Paint Disclosure and EPA pamphlet before lease execution.");
        lead_hazard_highlights.push(note.clone());
        priority_alerts.push(json!({
            "source": "public_record",
            "severity": "medium",
            "category": "lead_paint",
            "title": "Pre-1978 Federal Lead-Based Paint Disclosure Required",
            "detail": note,
            "citation": Value::Null,
        }));
    }
    if sfha_flood {
        lead_hazard_sev = "high";
        let fz_lbl = flood_zone.unwrap_or("SFHA");
        let note = format!("FEMA High-Risk Flood Zone ({fz_lbl}) — verify landlord flood disclosure compliance and note that standard HO-4 renter's insurance excludes flood damage to personal belongings.");
        lead_hazard_highlights.push(note.clone());
        priority_alerts.push(json!({
            "source": "public_record",
            "severity": "high",
            "category": "flood_hazard",
            "title": format!("FEMA High-Risk Flood Zone ({fz_lbl})"),
            "detail": note,
            "citation": Value::Null,
        }));
    }
    if let Some(aging) = hab
        .and_then(|h| h.get("agingSystemsFlags"))
        .and_then(Value::as_array)
    {
        for item in aging.iter().filter_map(Value::as_str).take(4) {
            lead_hazard_highlights.push(item.to_string());
        }
    }
    let lead_hazard_summary = if !lead_hazard_highlights.is_empty() {
        lead_hazard_highlights.join(" · ")
    } else if let Some(yb) = year_built {
        format!("Built {yb} (post-1978 federal lead-paint cutoff); no FEMA SFHA flood flag surfaced.")
    } else {
        "Year built and FEMA flood-zone records not yet loaded; verify build year and hazard disclosures before signing.".to_string()
    };

    // Priority 5: Day/Night Noise & Nearby Construction Radar
    let nighttime_db = hab
        .and_then(|h| opt_f64(h.get("nighttimeNoiseDb")))
        .or_else(|| living_intel.and_then(|l| opt_f64(l.pointer("/timeOfDayNoise/nighttimeDb"))))
        .or_else(|| environment.and_then(|e| opt_f64(e.pointer("/noise/atProperty/all/highDb"))));
    let construction_count = hab
        .and_then(|h| opt_i64(h.get("nearbyConstructionCount")))
        .or_else(|| {
            living_intel
                .and_then(|l| l.pointer("/futureChangeRadar/mappedProjects"))
                .and_then(Value::as_array)
                .map(|a| a.len() as i64)
        });
    let mut noise_highlights: Vec<String> = hab
        .and_then(|h| h.get("noiseAlerts"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(db) = nighttime_db {
        noise_highlights.insert(0, format!("Modeled nighttime / ambient noise: {:.0} dB", db));
    }
    if let Some(cc) = construction_count.filter(|&c| c > 0) {
        let cs = hab
            .and_then(|h| non_empty_str_ptr(h, "/constructionSummary"))
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        noise_highlights.push(format!("{cc} nearby construction / infill project(s) mapped{cs}"));
    }
    let noise_sev = if nighttime_db.map_or(false, |db| db >= 60.0) {
        priority_alerts.push(json!({
            "source": "public_record",
            "severity": "medium",
            "category": "noise",
            "title": format!("Elevated nighttime noise ({:.0} dB)", nighttime_db.unwrap_or(60.0)),
            "detail": "Modeled noise exceeds quiet residential thresholds; test bedroom windows closed and visit during evening hours before signing.",
            "citation": Value::Null,
        }));
        "medium"
    } else if construction_count.map_or(false, |c| c > 0)
        || nighttime_db.map_or(false, |db| db >= 55.0)
    {
        "medium"
    } else {
        "info"
    };
    let noise_summary = if !noise_highlights.is_empty() {
        noise_highlights.join(" · ")
    } else {
        "Acoustic & nearby construction layers not loaded yet — check highway, rail, flight-path, and adjacent construction noise during an evening visit.".to_string()
    };

    // Priority 6: WFH Broadband / 5G & Cooling Habitability
    let has_fiber = resolve_fiber_available(report, hab, diligence);
    let max_dl = hab
        .and_then(|h| opt_i64(h.pointer("/wfhInternetSummary/maxDownloadMbps")));
    let cdd = hab
        .and_then(|h| opt_i64(h.get("coolingDegreeDays")))
        .or_else(|| diligence.and_then(|d| opt_i64(d.pointer("/utilities/estimatedCdd"))));
    let (ac_warn, ac_warn_note) = parse_ac_cooling_warning(hab);
    let mut wfh_highlights = Vec::new();
    if let Some(fib) = has_fiber {
        wfh_highlights.push(if fib {
            "Fiber broadband flagged available in area".to_string()
        } else {
            "Fiber broadband not confirmed — verify cable/5G upload speeds for video calls".to_string()
        });
    }
    if let Some(dl) = max_dl.filter(|&v| v > 0) {
        wfh_highlights.push(format!("Max advertised download: {dl} Mbps"));
    }
    if ac_warn || cdd.map_or(false, |c| c >= 1000) {
        if let Some(ref note) = ac_warn_note {
            wfh_highlights.push(note.clone());
        } else {
            wfh_highlights.push(format!(
                "High summer cooling demand{} — verify central or mini-split A/C performance",
                cdd.map(|c| format!(" ({c} CDD65)")).unwrap_or_default()
            ));
        }
    }
    let wfh_summary = if !wfh_highlights.is_empty() {
        wfh_highlights.join(" · ")
    } else {
        "Verify unit-level fiber/cable wall jacks, indoor 5G signal, and A/C cooling during your tour.".to_string()
    };

    // Sort alerts: high -> medium -> info
    priority_alerts.sort_by_key(|a| match a.get("severity").and_then(Value::as_str) {
        Some("high") => 0_u8,
        Some("medium") => 1_u8,
        _ => 2_u8,
    });

    let public_record_checks = json!([
        {
            "priority": 1,
            "id": "tenant_protections",
            "title": "Rent Control, Deposit Cap & Tenant Protections",
            "status": tp_status,
            "severity": tp_severity,
            "summary": tp_summary,
            "highlights": tp_highlights,
            "data": protections.cloned().unwrap_or(Value::Null),
        },
        {
            "priority": 2,
            "id": "landlord_distress",
            "title": "Pre-Foreclosure / NOD & Landlord Distress Radar",
            "status": fc_status,
            "severity": fc_severity,
            "summary": fc_summary,
            "signals": distress_signals,
        },
        {
            "priority": 3,
            "id": "code_enforcement",
            "title": "Open Code-Enforcement Violations & Building Records",
            "status": ce_status,
            "severity": ce_severity,
            "summary": ce_summary,
            "openCount": open_code_count,
            "flags": code_flags,
        },
        {
            "priority": 4,
            "id": "lead_paint_and_hazards",
            "title": "Pre-1978 Lead Paint, Aging Systems & Flood Disclosure",
            "status": if year_built.is_some() || hazards.is_some() { "available" } else { "partial" },
            "severity": lead_hazard_sev,
            "summary": lead_hazard_summary,
            "leadPaintPre1978": lead_pre_1978,
            "sfhaFlood": sfha_flood,
            "floodZone": flood_zone,
            "highlights": lead_hazard_highlights,
        },
        {
            "priority": 5,
            "id": "noise_and_construction",
            "title": "Day/Night Noise Profile & Nearby Construction Radar",
            "status": if nighttime_db.is_some() || construction_count.is_some() { "available" } else { "pending_full_report" },
            "severity": noise_sev,
            "summary": noise_summary,
            "nighttimeNoiseDb": nighttime_db,
            "nearbyConstructionCount": construction_count,
            "highlights": noise_highlights,
        },
        {
            "priority": 6,
            "id": "wfh_and_climate",
            "title": "WFH Broadband / 5G & Cooling Habitability",
            "status": if has_fiber.is_some() || cdd.is_some() { "available" } else { "partial" },
            "severity": if ac_warn { "medium" } else { "info" },
            "summary": wfh_summary,
            "hasFiber": has_fiber,
            "maxDownloadMbps": max_dl,
            "coolingDegreeDays": cdd,
            "acCoolingWarning": ac_warn,
            "acCoolingWarningNote": ac_warn_note,
            "highlights": wfh_highlights,
        },
    ]);

    let summary = if has_uploaded_lease {
        format!(
            "{matched_address}: uploaded lease analyzed ({} red flag(s), {} high-severity, {} state-law conflict(s), {} public-record cross-check(s)) alongside 6 public-record habitability checks.",
            lease_red_flags.len(),
            high_lease_flags,
            state_law_conflicts,
            lease_cross_checks.len()
        )
    } else {
        format!(
            "{matched_address}: no lease PDF uploaded yet — showing 6 public-record tenant & habitability checks ({} active alert(s)). Upload your draft lease to screen clauses and cross-check against public records.",
            priority_alerts.len()
        )
    };

    json!({
        "function": "renter_lease_habitability",
        "role": "renter",
        "slug": slug,
        "matchedAddress": matched_address,
        "hasUploadedLease": has_uploaded_lease,
        "leaseStatus": if has_uploaded_lease { "analyzed" } else { "not_uploaded" },
        "uploadPrompt": upload_prompt,
        "leaseSummary": {
            "financialTerms": lease_financial_terms,
            "redFlags": lease_red_flags,
            "highSeverityCount": high_lease_flags,
            "stateLawConflictCount": state_law_conflicts,
            "publicRecordCrossChecks": lease_cross_checks,
            "negotiationQuestions": lease_neg_questions,
        },
        "publicRecordChecks": public_record_checks,
        "priorityAlerts": priority_alerts,
        "summary": summary,
        "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
    })
}

/// Editable draft inputs for Renter Function 3 (Guided Rent-Negotiation / Concession Script Builder).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RenterNegotiationDraft {
    pub slug: String,
    pub property_address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asking_rent_monthly: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_rent_monthly: Option<i64>,
    pub lease_term_months: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_move_in_date: Option<String>,
    pub request_free_months: f64,
    pub request_waive_pet_fee: bool,
    pub request_waive_parking_fee: bool,
    pub request_waive_admin_fee: bool,
    #[serde(default)]
    pub request_included_utilities: Vec<String>,
    #[serde(default)]
    pub custom_requests: String,
    #[serde(default)]
    pub applicant_strengths: String,
    /// `"collaborative"` | `"data_driven"` | `"firm"`
    pub tone: String,
}

/// Initializes a grounded [`RenterNegotiationDraft`] from report & renter-intel context without
/// inventing missing asking rent or comps.
pub fn init_renter_negotiation_draft(
    slug: &str,
    geo: &Value,
    facts: &Value,
    report: Option<&Value>,
) -> RenterNegotiationDraft {
    let property_address = resolve_renter_address(geo, facts, slug);
    let renter_intel = report.and_then(|r| report_module(r, "renterIntel"));
    let valuation = report.and_then(|r| report_module(r, "valuation"));

    let asking_rent = renter_intel
        .and_then(|r| {
            opt_pos_i64(r.pointer("/monthlyCost/askingRent"))
                .or_else(|| opt_pos_i64(r.pointer("/inputs/askingRent")))
        })
        .or_else(|| report.and_then(|r| opt_pos_i64(r.pointer("/rentalInputs/askingRent"))));

    let comp_median = renter_intel
        .and_then(|r| opt_pos_i64(r.pointer("/fairRent/compMedianMonthly")))
        .or_else(|| {
            valuation.and_then(|v| {
                opt_pos_i64(v.pointer("/rentResearch/wholeHomeMonthly"))
                    .or_else(|| opt_pos_i64(v.pointer("/rentResearch/adjustedMedianMonthly")))
                    .or_else(|| opt_pos_i64(v.pointer("/rentResearch/recommendedMonthlyRent")))
            })
        });

    let proposed_rent = match (asking_rent, comp_median) {
        (Some(ask), Some(med)) if ask > med => Some(med),
        (Some(ask), _) => Some(ask),
        (None, _) => None,
    };

    let lease_term_months = renter_intel
        .and_then(|r| opt_pos_i64(r.pointer("/inputs/leaseMonths")))
        .or_else(|| report.and_then(|r| opt_pos_i64(r.pointer("/rentalInputs/leaseMonths"))))
        .map(|m| m.clamp(1, 36) as u16)
        .unwrap_or(12);

    RenterNegotiationDraft {
        slug: slug.to_string(),
        property_address,
        asking_rent_monthly: asking_rent,
        proposed_rent_monthly: proposed_rent,
        lease_term_months,
        target_move_in_date: None,
        request_free_months: 0.0,
        request_waive_pet_fee: false,
        request_waive_parking_fee: false,
        request_waive_admin_fee: false,
        request_included_utilities: Vec::new(),
        custom_requests: String::new(),
        applicant_strengths: String::new(),
        tone: "collaborative".to_string(),
    }
}

/// Applies validated inline edits onto a [`RenterNegotiationDraft`].
pub fn apply_renter_negotiation_patch(draft: &mut RenterNegotiationDraft, patch: &Value) {
    if let Some(v) = patch.get("askingRentMonthly") {
        if v.is_null() {
            draft.asking_rent_monthly = None;
        } else if let Some(n) = opt_pos_i64(Some(v)) {
            draft.asking_rent_monthly = Some(n.clamp(200, 250_000));
        }
    }
    if let Some(v) = patch.get("proposedRentMonthly") {
        if v.is_null() {
            draft.proposed_rent_monthly = None;
        } else if let Some(n) = opt_pos_i64(Some(v)) {
            draft.proposed_rent_monthly = Some(n.clamp(200, 250_000));
        }
    }
    if let Some(m) = opt_i64(patch.get("leaseTermMonths")) {
        draft.lease_term_months = m.clamp(1, 36) as u16;
    }
    if let Some(d) = patch.get("targetMoveInDate") {
        if d.is_null() {
            draft.target_move_in_date = None;
        } else if let Some(s) = d.as_str() {
            draft.target_move_in_date = clean_plain_text(Some(s), 32);
        }
    }
    if let Some(fm) = opt_f64(patch.get("requestFreeMonths")) {
        draft.request_free_months = round_n(fm.clamp(0.0, 6.0), 2);
    }
    if let Some(b) = patch.get("requestWaivePetFee").and_then(Value::as_bool) {
        draft.request_waive_pet_fee = b;
    }
    if let Some(b) = patch.get("requestWaiveParkingFee").and_then(Value::as_bool) {
        draft.request_waive_parking_fee = b;
    }
    if let Some(b) = patch.get("requestWaiveAdminFee").and_then(Value::as_bool) {
        draft.request_waive_admin_fee = b;
    }
    if let Some(arr) = patch
        .get("requestIncludedUtilities")
        .and_then(Value::as_array)
    {
        draft.request_included_utilities = arr
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|s| clean_plain_text(Some(s), 32))
            .take(8)
            .collect();
    }
    if let Some(s) = patch.get("customRequests").and_then(Value::as_str) {
        draft.custom_requests = clean_plain_text(Some(s), 800).unwrap_or_default();
    }
    if let Some(s) = patch.get("applicantStrengths").and_then(Value::as_str) {
        draft.applicant_strengths = clean_plain_text(Some(s), 400).unwrap_or_default();
    }
    if let Some(t) = patch.get("tone").and_then(Value::as_str) {
        let low = t.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "collaborative" | "data_driven" | "firm") {
            draft.tone = low;
        }
    }
}

/// Builds a property-grounded **In-Person Tour Checklist** triggered directly by report facts
/// (indoor cell signal for weak carriers, A/C under high cooling degree-days, windows/noise
/// facing highway/rail/flight paths, pre-1975 plumbing, pre-1978 lead paint, parking/EV/laundry,
/// RUBS/junk fees & written rent-control status, landlord distress, and code violations).
pub fn build_renter_tour_checklist(geo: &Value, facts: &Value, report: Option<&Value>) -> Value {
    let renter_intel = report.and_then(|r| report_module(r, "renterIntel"));
    let living_intel = report.and_then(|r| report_module(r, "buyerLivingIntel"));
    let amenities = report.and_then(|r| report_module(r, "amenities"));
    let environment = report.and_then(|r| report_module(r, "environment"));
    let hazards = report.and_then(|r| report_module(r, "hazards"));
    let diligence = report.and_then(|r| report_module(r, "buyerDiligence"));
    let ev_mod = report.and_then(|r| report_module(r, "evElectrification"));
    let hoa_profile = report.and_then(|r| report_module(r, "hoaProfile"));
    let hab = renter_intel.and_then(|r| r.get("habitabilityAndRisk"));
    let protections = renter_intel.and_then(|r| r.get("tenantProtections"));

    let mut items: Vec<Value> = Vec::new();

    // 1. Indoor Cell Signal & WFH Broadband
    let mut weak_carriers: Vec<String> = Vec::new();
    let mut carriers_5g_count: Option<i64> = living_intel
        .and_then(|l| opt_i64(l.pointer("/mobile5gCoverage/carriers5g35x3Count")));
    if let Some(arr) = living_intel
        .and_then(|l| l.pointer("/mobile5gCoverage/carriers"))
        .and_then(Value::as_array)
    {
        for c in arr {
            let name = c
                .get("carrierName")
                .or_else(|| c.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("Carrier");
            let outdoor_5g_str = c
                .get("outdoor5gNr35x3")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());
            let outdoor_5g_weak = outdoor_5g_str.as_deref().map_or(false, |s| {
                s.contains("not_reported")
                    || s.contains("unavailable")
                    || s == "none"
                    || s == "false"
                    || (s.contains("7_1") && !s.contains("35_3"))
            });
            let has_5g_35 = c
                .pointer("/nr35x3/covered")
                .or_else(|| c.get("has5g35x3"))
                .and_then(Value::as_bool);
            let indoor_ok = c
                .pointer("/nr35x3/inVehicleMobile")
                .or_else(|| c.get("indoorStrong"))
                .and_then(Value::as_bool);
            if outdoor_5g_weak || has_5g_35 == Some(false) || indoor_ok == Some(false) {
                weak_carriers.push(name.to_string());
            }
        }
    }
    if carriers_5g_count.is_none() {
        carriers_5g_count = hab
            .and_then(|h| h.pointer("/wfhInternetSummary/carriers5g"))
            .and_then(|v| {
                opt_i64(Some(v)).or_else(|| v.as_array().map(|a| a.len() as i64))
            });
    }
    let has_fiber = resolve_fiber_available(report, hab, diligence);

    if !weak_carriers.is_empty() || carriers_5g_count.map_or(false, |n| n < 3) || has_fiber == Some(false) {
        let trigger = if !weak_carriers.is_empty() {
            format!("Weak/partial 5G coverage reported for: {}", weak_carriers.join(", "))
        } else if let Some(n) = carriers_5g_count.filter(|&n| n < 3) {
            format!("Only {n}/3 major carriers show 5G-NR 35/3 coverage outdoors")
        } else {
            "Fiber broadband is not confirmed at this address".to_string()
        };
        items.push(json!({
            "id": "cell_and_broadband",
            "category": "connectivity_wfh",
            "priority": "high",
            "triggered": true,
            "triggeredBy": trigger,
            "item": "Test indoor cell signal & verify active broadband jack",
            "whatToCheck": "Place a live voice/video test call inside the bedroom and home-office area on your carrier, and locate the fiber ONT or coax wall jack.",
            "questionToAsk": "Which fixed internet providers are already wired to this exact unit, and is Wi-Fi calling needed indoors?",
        }));
    } else {
        items.push(json!({
            "id": "cell_and_broadband",
            "category": "connectivity_wfh",
            "priority": "standard",
            "triggered": false,
            "triggeredBy": "Standard WFH & connectivity verification",
            "item": "Confirm unit-level internet drop & indoor cell reception",
            "whatToCheck": "Verify router/ONT placement and check indoor cellular bars in interior rooms.",
            "questionToAsk": "Are fiber or high-speed cable lines already activated in this unit, and are there any landlord-mandated bulk internet fees?",
        }));
    }

    // 2. A/C & High Cooling Degree-Days
    let cdd = hab
        .and_then(|h| opt_i64(h.get("coolingDegreeDays")))
        .or_else(|| diligence.and_then(|d| opt_i64(d.pointer("/utilities/estimatedCdd"))))
        .or_else(|| ev_mod.and_then(|e| opt_i64(e.pointer("/climateAndThermalLoad/cdd65"))));
    let (ac_warn, ac_warn_note) = parse_ac_cooling_warning(hab);
    let cooling_raw = facts.get("cooling").and_then(Value::as_str).unwrap_or("");
    let no_central_ac = !cooling_raw.is_empty()
        && (cooling_raw.to_ascii_lowercase().contains("none")
            || cooling_raw.to_ascii_lowercase().contains("window")
            || cooling_raw.to_ascii_lowercase().contains("evap"));
    if ac_warn || cdd.map_or(false, |c| c >= 800) || no_central_ac {
        let trigger = if let Some(ref note) = ac_warn_note {
            note.clone()
        } else if let Some(c) = cdd.filter(|&c| c >= 800) {
            format!("High local cooling demand ({c} annual CDD65)")
        } else if ac_warn {
            "Cooling / A/C adequacy alert flagged in Renter Intel".to_string()
        } else {
            format!("Property facts report cooling as '{cooling_raw}'")
        };
        items.push(json!({
            "id": "ac_cooling",
            "category": "climate_hvac",
            "priority": "high",
            "triggered": true,
            "triggeredBy": trigger,
            "item": "Test A/C cooling output & inspect condenser/filters",
            "whatToCheck": "Run the A/C for 10+ minutes, confirm cold airflow in every bedroom (especially upstairs/west-facing rooms), and check thermostat responsiveness.",
            "questionToAsk": "When was the A/C last serviced, who pays for HVAC repairs/filters, and what are typical peak-summer electric bills?",
        }));
    }

    // 3. Windows & Acoustic Insulation (Freeway / Rail / Airport / Nighttime Noise)
    let fwy_m = amenities.and_then(|a| opt_f64(a.pointer("/proximity/freeway/distM")));
    let rail_m = living_intel
        .and_then(|l| opt_f64(l.pointer("/timeOfDayNoise/railHornExposure/nearestRailM")))
        .or_else(|| amenities.and_then(|a| opt_f64(a.pointer("/proximity/rail/distM"))));
    let rail_horn = living_intel
        .and_then(|l| {
            l.pointer("/timeOfDayNoise/railHornExposure/withinHornZone1000Ft")
                .or_else(|| l.pointer("/timeOfDayNoise/railHornExposure/inHornZone1000ft"))
        })
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let air_risk = living_intel
        .and_then(|l| non_empty_str_ptr(l, "/timeOfDayNoise/aviationCorridor/corridorRisk"))
        .unwrap_or("");
    let air_mi = living_intel
        .and_then(|l| opt_f64(l.pointer("/timeOfDayNoise/aviationCorridor/distanceMiles")));
    let night_db = hab
        .and_then(|h| opt_f64(h.get("nighttimeNoiseDb")))
        .or_else(|| living_intel.and_then(|l| opt_f64(l.pointer("/timeOfDayNoise/nighttimeDb"))))
        .or_else(|| environment.and_then(|e| opt_f64(e.pointer("/noise/atProperty/all/highDb"))));

    let mut noise_triggers = Vec::new();
    if let Some(m) = fwy_m.filter(|&m| m <= 500.0) {
        noise_triggers.push(format!("freeway {:.0} ft away", m * 3.28084));
    }
    if rail_horn || rail_m.map_or(false, |m| m <= 500.0) {
        noise_triggers.push("nearby rail / horn corridor".to_string());
    }
    if air_risk.contains("high") || air_risk.contains("moderate") || air_mi.map_or(false, |mi| mi <= 6.0) {
        noise_triggers.push("airport approach / flight-path contour".to_string());
    }
    if let Some(db) = night_db.filter(|&db| db >= 55.0) {
        noise_triggers.push(format!("modeled nighttime noise {:.0} dB", db));
    }
    if !noise_triggers.is_empty() {
        items.push(json!({
            "id": "windows_and_noise",
            "category": "noise_acoustics",
            "priority": "high",
            "triggered": true,
            "triggeredBy": format!("Acoustic exposure: {}", noise_triggers.join(", ")),
            "item": "Check window glazing & street/corridor noise isolation",
            "whatToCheck": "Stand silently in bedrooms with windows closed (and open) facing the highway, rail, or flight corridor; verify double-pane seals and bedroom orientation.",
            "questionToAsk": "Are the windows dual-pane acoustic glass, and can I visit briefly during evening rush hour or after 8 PM?",
        }));
    }

    // 4. Nearby Construction
    let constr_cnt = hab
        .and_then(|h| opt_i64(h.get("nearbyConstructionCount")))
        .or_else(|| {
            living_intel
                .and_then(|l| l.pointer("/futureChangeRadar/mappedProjects"))
                .and_then(Value::as_array)
                .map(|a| a.len() as i64)
        })
        .unwrap_or(0);
    if constr_cnt > 0 {
        items.push(json!({
            "id": "nearby_construction",
            "category": "noise_acoustics",
            "priority": "medium",
            "triggered": true,
            "triggeredBy": format!("{constr_cnt} nearby active construction / infill project(s) mapped"),
            "item": "Walk the block for active construction noise, dust & parking impact",
            "whatToCheck": "Look at adjacent parcels for scaffolding, grading, or staging trucks that could disrupt daytime WFH calls or street parking.",
            "questionToAsk": "Are any major building repairs, exterior painting, or neighboring construction projects scheduled during the lease term?",
        }));
    }

    // 5. Pre-1975 Plumbing & Pre-1978 Lead Paint
    let year_built = opt_pos_i64(facts.get("yearBuilt")).filter(|&y| y > 1700);
    if let Some(yb) = year_built.filter(|&y| y <= 1975) {
        items.push(json!({
            "id": "pre_1975_plumbing",
            "category": "plumbing_electrical",
            "priority": "high",
            "triggered": true,
            "triggeredBy": format!("Pre-1975 structure (built {yb})"),
            "item": "Test water pressure, hot-water recovery, drainage & grounded outlets",
            "whatToCheck": "Run the shower, run the bathroom sink, and flush the toilet simultaneously to check for galvanized-pipe pressure drops or slow drains; check for GFCI outlets in kitchen/baths and under-sink leaks.",
            "questionToAsk": "Have supply plumbing lines and the electrical panel been updated, and how quickly are urgent plumbing/electrical maintenance tickets resolved?",
        }));
    }
    if let Some(yb) = year_built.filter(|&y| y < 1978) {
        items.push(json!({
            "id": "pre_1978_lead_paint",
            "category": "habitability_disclosures",
            "priority": "high",
            "triggered": true,
            "triggeredBy": format!("Pre-1978 build year ({yb}) — federal Lead-Based Paint Disclosure applies"),
            "item": "Inspect painted sills/trim & confirm mandatory Lead Paint disclosure",
            "whatToCheck": "Check window frames, friction surfaces, and baseboards for chipping or peeling paint.",
            "questionToAsk": "Will the signed federal Lead-Based Paint Disclosure and EPA pamphlet be provided prior to lease signing?",
        }));
    }

    // 6. Parking, EV Charging & Laundry (Always included, grounded in property facts)
    let parking_spaces = opt_f64(facts.get("parkingSpaces").or_else(|| facts.get("garageSpaces")));
    let multi_unit = renter_intel
        .and_then(|r| r.pointer("/multiUnitGuard/isMultiUnitBuildingParcel"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parking_trigger = if multi_unit {
        "Multi-unit building parcel — confirm unit-specific parking & laundry rather than building-wide totals".to_string()
    } else if let Some(pk) = parking_spaces {
        format!("Public/listing records list {:.0} parking/garage space(s)", pk)
    } else {
        "Essential daily-living logistics check".to_string()
    };
    items.push(json!({
        "id": "parking_ev_laundry",
        "category": "amenities_logistics",
        "priority": if multi_unit { "high" } else { "standard" },
        "triggered": multi_unit,
        "triggeredBy": parking_trigger,
        "item": "Confirm assigned parking stall/EV policy & test laundry access",
        "whatToCheck": "Inspect the exact assigned stall or garage (tandem vs. independent, clearance, EV outlet/charger access) and test in-unit or shared washer/dryer machines.",
        "questionToAsk": "Is the exact parking stall number written into the lease, is there a monthly parking or EV charging fee, and is laundry in-unit or shared?",
    }));

    // 7. RUBS / Mandatory Junk Fees & Written Rent-Control / Deposit Status (Always included)
    let rc_prog = protections.and_then(|tp| non_empty_str_ptr(tp, "/rentControlProgram"));
    let rc_status = protections.and_then(|tp| non_empty_str_ptr(tp, "/rentControlStatus"));
    let recurring_fees = renter_intel
        .and_then(|r| opt_f64(r.pointer("/monthlyCost/recurringFeesTotal")))
        .filter(|&v| v > 0.0);
    let has_hoa = hoa_profile
        .and_then(|h| h.get("hasHoa"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || opt_f64(facts.get("hoaMonthly")).unwrap_or(0.0) > 0.0;
    let mut fee_triggers = Vec::new();
    if let Some(prog) = rc_prog {
        fee_triggers.push(format!("Jurisdiction program: {prog} ({})", rc_status.unwrap_or("verify")));
    }
    if let Some(rf) = recurring_fees {
        fee_triggers.push(format!("{} /mo recurring fees modeled", fmt_usd(rf)));
    }
    if has_hoa {
        fee_triggers.push("HOA governance detected (verify HOA tenant rules & move-in fees)".to_string());
    }
    items.push(json!({
        "id": "rubs_fees_and_rent_control",
        "category": "lease_fees_protections",
        "priority": "high",
        "triggered": !fee_triggers.is_empty(),
        "triggeredBy": if fee_triggers.is_empty() {
            "Core renter cost & statutory protection verification".to_string()
        } else {
            fee_triggers.join(" · ")
        },
        "item": "Request written fee sheet (RUBS/junk fees) & written rent-control status",
        "whatToCheck": "Review every mandatory monthly add-on (RUBS water/trash/sewer formula, trash valet, package locker, pest/admin fee, pet rent, HOA move-in fee) and confirm written rent-control coverage or statutory exemption notice.",
        "questionToAsk": "Can you email an itemized list of all mandatory monthly & move-in fees, the last 3 months of RUBS utility bills, and written confirmation of whether this unit is covered by or exempt from local/state rent control?",
    }));

    // 8. Conditional Landlord Distress / Open Code Violations / Flood Zone Checks
    let title_radar = report.and_then(|r| report_module(r, "titleLegalRadar"));
    let distress_flagged = hab
        .and_then(|h| h.get("preForeclosureOrDistressFlag"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || title_radar
            .and_then(|t| {
                t.pointer("/foreclosureAndDistress/isActivelyDistressed")
                    .or_else(|| t.pointer("/foreclosureAndDistress/activeDistress"))
            })
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if distress_flagged {
        items.push(json!({
            "id": "verify_landlord_standing",
            "category": "title_distress",
            "priority": "high",
            "triggered": true,
            "triggeredBy": "Pre-foreclosure / NOD distress signal surfaced in public records",
            "item": "Verify landlord ownership & mortgage standing before paying deposit",
            "whatToCheck": "Confirm the person signing the lease matches the county deed owner or authorized property manager with a written management agreement.",
            "questionToAsk": "Are there any pending foreclosure, trustee sale, or receivership notices on this property?",
        }));
    }
    if hab
        .and_then(|h| opt_i64(h.get("openCodeViolationsCount")))
        .unwrap_or(0)
        > 0
    {
        items.push(json!({
            "id": "verify_code_abatement",
            "category": "habitability_disclosures",
            "priority": "high",
            "triggered": true,
            "triggeredBy": "Open municipal code-enforcement violation(s) on parcel",
            "item": "Inspect cited repair areas & request code-violation clearance",
            "whatToCheck": "Look for signs of mold, leaks, broken smoke/CO detectors, egress obstructions, or unfinished unpermitted work.",
            "questionToAsk": "What is the status of the open municipal code-enforcement case, and will final abatement sign-off be completed before move-in?",
        }));
    }
    if hazards
        .and_then(|hz| hz.pointer("/flood/sfha"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        items.push(json!({
            "id": "flood_history_and_contents",
            "category": "habitability_disclosures",
            "priority": "high",
            "triggered": true,
            "triggeredBy": format!("FEMA SFHA Flood Zone ({})", hazards.and_then(|hz| non_empty_str_ptr(hz, "/flood/zone")).unwrap_or("High-Risk")),
            "item": "Inspect lower-level moisture/drainage & confirm flood disclosure",
            "whatToCheck": "Check ground-floor baseboards, garage, and storage areas for water lines, sump pumps, or musty odors.",
            "questionToAsk": "Has the unit or parking area ever experienced flooding or sewer backup, and is a written flood disclosure included with the lease?",
        }));
    }

    // Mirror `triggeredBy` into `reason` on each item so flat UI consumers can render trigger rationale directly.
    for it in &mut items {
        if let Some(obj) = it.as_object_mut() {
            if !obj.contains_key("reason") {
                if let Some(tb) = obj.get("triggeredBy").cloned() {
                    obj.insert("reason".to_string(), tb);
                }
            }
        }
    }

    let triggered_count = items
        .iter()
        .filter(|i| i.get("triggered").and_then(Value::as_bool) == Some(true))
        .count();

    json!({
        "propertyAddress": resolve_renter_address(geo, facts, ""),
        "totalItems": items.len(),
        "triggeredCount": triggered_count,
        "items": items,
    })
}

/// Renter Function 3 — Guided Tour Checklist & Rent-Negotiation / Concession Script Builder.
///
/// Combines the property-grounded in-person tour checklist with a structured, editable
/// non-binding rent & concession negotiation summary and ready-to-send draft message anchored
/// strictly to grounded report data (local comp median, days on market, move-in timing,
/// lease-term stability, free-month concession math, and fee waivers).
pub fn build_renter_tour_and_negotiation_pack(
    draft: &RenterNegotiationDraft,
    geo: &Value,
    facts: &Value,
    report: Option<&Value>,
) -> Value {
    let checklist = build_renter_tour_checklist(geo, facts, report);
    let renter_intel = report.and_then(|r| report_module(r, "renterIntel"));
    let valuation = report.and_then(|r| report_module(r, "valuation"));

    let comp_median = renter_intel
        .and_then(|r| opt_f64(r.pointer("/fairRent/compMedianMonthly")))
        .or_else(|| {
            valuation.and_then(|v| {
                opt_f64(v.pointer("/rentResearch/wholeHomeMonthly"))
                    .or_else(|| opt_f64(v.pointer("/rentResearch/adjustedMedianMonthly")))
                    .or_else(|| opt_f64(v.pointer("/rentResearch/recommendedMonthlyRent")))
            })
        })
        .filter(|&v| v > 0.0);

    let dom = opt_i64(
        facts
            .pointer("/mlsListing/daysOnMarket")
            .or_else(|| facts.get("daysOnMarket")),
    )
    .filter(|&d| d >= 0);

    let deposit_exceeds_cap = renter_intel
        .and_then(|r| r.pointer("/moveInCash/depositExceedsStateCap"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let deposit_cap_max = renter_intel
        .and_then(|r| opt_f64(r.pointer("/moveInCash/depositCapMaxUsd")))
        .filter(|&v| v > 0.0);

    let asking_f = draft.asking_rent_monthly.map(|v| v as f64);
    let proposed_face_f = draft
        .proposed_rent_monthly
        .or(draft.asking_rent_monthly)
        .map(|v| v as f64);
    let term_f = f64::from(draft.lease_term_months.max(1));
    let free_mo = draft.request_free_months.clamp(0.0, term_f * 0.5);

    let proposed_net_effective = proposed_face_f.map(|face| {
        if free_mo > 0.0 {
            round_n(face * (term_f - free_mo) / term_f, 2)
        } else {
            face
        }
    });

    let est_monthly_savings = match (asking_f, proposed_net_effective) {
        (Some(ask), Some(p_ner)) if ask > p_ner => Some(round_n(ask - p_ner, 2)),
        _ => None,
    };
    let est_term_savings = est_monthly_savings.map(|ms| round_n(ms * term_f, 2));

    let mut leverage_anchors: Vec<Value> = Vec::new();
    if let (Some(ask), Some(med)) = (asking_f, comp_median) {
        let delta_pct = round_n(((ask / med) - 1.0) * 100.0, 1);
        if delta_pct > 2.0 {
            leverage_anchors.push(json!({
                "kind": "local_comps",
                "label": format!("Asking rent is {delta_pct:.1}% above local comp median"),
                "detail": format!("Asking {}/mo vs. local comparable median of {}/mo.", fmt_usd(ask), fmt_usd(med)),
            }));
        } else {
            leverage_anchors.push(json!({
                "kind": "local_comps",
                "label": format!("Local comp median benchmark: {}/mo", fmt_usd(med)),
                "detail": format!("Asking {}/mo is {:.1}% {} local median; focus asks on concessions, lease term, or fee waivers.", fmt_usd(ask), delta_pct.abs(), if delta_pct < 0.0 { "below" } else { "near" }),
            }));
        }
    }
    if let Some(d) = dom.filter(|&d| d >= 14) {
        leverage_anchors.push(json!({
            "kind": "days_on_market",
            "label": format!("{d} days on market"),
            "detail": format!("Each vacant month costs the landlord ~8.3% of annual gross rent; a prompt move-in or 15-month lease can offset a modest concession."),
        }));
    }
    if draft.lease_term_months >= 15 {
        leverage_anchors.push(json!({
            "kind": "lease_term",
            "label": format!("{}-month lease term stability", draft.lease_term_months),
            "detail": format!("Offering a {}-month lease reduces turnover and vacancy risk for the landlord in exchange for rent or fee flexibility.", draft.lease_term_months),
        }));
    }
    if free_mo > 0.0 {
        let ner_txt = proposed_net_effective
            .map(|v| format!("{}/mo net-effective", fmt_usd(v)))
            .unwrap_or_else(|| "lower net-effective rent".to_string());
        leverage_anchors.push(json!({
            "kind": "concession",
            "label": format!("{free_mo:.2} month(s) free concession"),
            "detail": format!("Preserves the landlord's headline face rent while lowering your cost to {ner_txt} across {} months.", draft.lease_term_months),
        }));
    }
    if deposit_exceeds_cap {
        leverage_anchors.push(json!({
            "kind": "deposit_cap",
            "label": "Statutory security-deposit cap compliance",
            "detail": format!(
                "Request adjusting security deposit to comply with state statutory baseline{}.",
                deposit_cap_max.map(|c| format!(" ({})", fmt_usd(c))).unwrap_or_default()
            ),
        }));
    }

    // Build structured, polite, editable draft message grounded ONLY in present data
    let addr = if draft.property_address.trim().is_empty() {
        "the rental property".to_string()
    } else {
        draft.property_address.clone()
    };
    let subject = format!("Lease Inquiry & Terms Proposal — {addr}");

    let opening = match draft.tone.as_str() {
        "data_driven" => format!(
            "Hello,\n\nThank you for showing {addr}. I enjoyed touring the unit and would love to submit an application based on local rental comparables and the terms outlined below:"
        ),
        "firm" => format!(
            "Hello,\n\nThank you for showing {addr}. I am ready to move forward promptly if we can align on the following lease terms in writing:"
        ),
        _ => format!(
            "Hello,\n\nThank you so much for showing {addr} — it is a great fit for what I am looking for, and I would love to apply. Before submitting the lease, I wanted to see if you would be open to the following terms:"
        ),
    };

    let mut bullet_lines: Vec<String> = Vec::new();
    match (draft.proposed_rent_monthly, draft.asking_rent_monthly) {
        (Some(prop), Some(ask)) if prop < ask => {
            let comp_clause = comp_median
                .map(|m| format!(" (anchored near the local comparable median of {}/mo)", fmt_usd(m)))
                .unwrap_or_default();
            bullet_lines.push(format!(
                "- Monthly Rent: {}/mo (vs. {}/mo listed){comp_clause}",
                fmt_usd(prop as f64),
                fmt_usd(ask as f64)
            ));
        }
        (Some(prop), _) => {
            bullet_lines.push(format!("- Monthly Rent: {}/mo", fmt_usd(prop as f64)));
        }
        (None, Some(ask)) => {
            bullet_lines.push(format!("- Monthly Rent: {}/mo", fmt_usd(ask as f64)));
        }
        (None, None) => {
            bullet_lines.push("- Monthly Rent: [Insert proposed monthly rent]".to_string());
        }
    }
    bullet_lines.push(format!("- Lease Term: {} months", draft.lease_term_months));
    if let Some(ref dt) = draft.target_move_in_date {
        bullet_lines.push(format!("- Target Move-In Date: {dt}"));
    }
    if free_mo > 0.0 {
        let ner_note = proposed_net_effective
            .map(|n| format!(" ({}/mo net-effective)", fmt_usd(n)))
            .unwrap_or_default();
        bullet_lines.push(format!(
            "- Move-In Concession: {free_mo:.2} month(s) free rent credit{ner_note}"
        ));
    }
    let mut waivers = Vec::new();
    if draft.request_waive_pet_fee {
        waivers.push("monthly pet fee/rent");
    }
    if draft.request_waive_parking_fee {
        waivers.push("monthly parking fee");
    }
    if draft.request_waive_admin_fee {
        waivers.push("administrative/move-in fee");
    }
    if !waivers.is_empty() {
        bullet_lines.push(format!("- Fee Waiver Request: waive {}", waivers.join(", ")));
    }
    if !draft.request_included_utilities.is_empty() {
        bullet_lines.push(format!(
            "- Included Utilities: include {} in monthly rent",
            draft.request_included_utilities.join(", ")
        ));
    }
    if deposit_exceeds_cap {
        bullet_lines.push(format!(
            "- Security Deposit: align deposit with applicable state statutory cap{}",
            deposit_cap_max.map(|c| format!(" ({})", fmt_usd(c))).unwrap_or_default()
        ));
    }
    if !draft.custom_requests.trim().is_empty() {
        bullet_lines.push(format!("- Additional Request: {}", draft.custom_requests.trim()));
    }

    let mut closing_parts = Vec::new();
    if let Some(d) = dom.filter(|&d| d >= 14) {
        closing_parts.push(format!(
            "I noticed the unit has been available for {d} days, and I am prepared to complete screening and sign promptly."
        ));
    }
    if !draft.applicant_strengths.trim().is_empty() {
        closing_parts.push(format!(
            "For context on my application: {}.",
            draft.applicant_strengths.trim()
        ));
    }
    closing_parts.push(
        "Could you also confirm in writing the itemized monthly fee schedule (utilities/RUBS, parking, trash) and applicable rent-control/disclosure notices along with the draft lease?\n\nThank you for your time and consideration!".to_string(),
    );

    let draft_body = format!(
        "{opening}\n\n{}\n\n{}",
        bullet_lines.join("\n"),
        closing_parts.join(" ")
    );

    let md = format!(
        "# Renter Tour & Negotiation Summary (Non-Binding)\n\
         > **{disclaimer}**\n\n\
         **Property:** {addr}\n\
         - **Asking Rent:** {ask}\n\
         - **Proposed Face Rent:** {prop}\n\
         - **Lease Term:** {term} months | **Concession Ask:** {free:.2} month(s) free\n\
         - **Proposed Net-Effective Rent:** {ner}\n\
         - **Estimated Lease-Term Savings:** {sav}\n\n\
         ## Draft Message\n\
         **Subject:** {subject}\n\n\
         {body}\n\n\
         > {standing}\n",
        disclaimer = RENTER_NEGOTIATION_DISCLAIMER,
        addr = addr,
        ask = asking_f.map(fmt_usd).unwrap_or_else(|| "Not entered".to_string()),
        prop = proposed_face_f.map(fmt_usd).unwrap_or_else(|| "Not entered".to_string()),
        term = draft.lease_term_months,
        free = free_mo,
        ner = proposed_net_effective
            .map(fmt_usd)
            .unwrap_or_else(|| "Not entered".to_string()),
        sav = est_term_savings
            .map(fmt_usd)
            .unwrap_or_else(|| "n/a".to_string()),
        subject = subject,
        body = draft_body,
        standing = COPILOT_STANDING_DISCLAIMER,
    );

    json!({
        "function": "renter_tour_negotiation",
        "role": "renter",
        "slug": draft.slug,
        "matchedAddress": addr,
        "tourChecklist": checklist,
        "negotiationScript": draft_body,
        "disclaimer": RENTER_NEGOTIATION_DISCLAIMER,
        "negotiation": {
            "draft": draft,
            "compMedianMonthly": comp_median.map(|v| v.round() as i64),
            "daysOnMarket": dom,
            "leverageAnchors": leverage_anchors,
            "effectiveMonthlyImpact": {
                "askingRentMonthly": draft.asking_rent_monthly,
                "proposedFaceRentMonthly": draft.proposed_rent_monthly.or(draft.asking_rent_monthly),
                "concessionMonthsFree": free_mo,
                "leaseTermMonths": draft.lease_term_months,
                "proposedNetEffectiveRentMonthly": proposed_net_effective,
                "estimatedMonthlySavingsUsd": est_monthly_savings,
                "estimatedLeaseTermSavingsUsd": est_term_savings,
            },
            "draftMessage": {
                "subject": subject,
                "body": draft_body,
                "tone": draft.tone,
            },
            "markdownSummary": md,
            "isBindingLease": false,
            "disclaimer": RENTER_NEGOTIATION_DISCLAIMER,
        },
        "standingDisclaimer": COPILOT_STANDING_DISCLAIMER,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_card_handles_off_market_with_soft_notice() {
        let geo = json!({
            "matchedAddress": "742 Synth Evergreen Ter, Springfield, IL 62704",
            "city": "Springfield",
            "state": "IL",
            "zip": "62704",
            "lat": 39.78,
            "lon": -89.65
        });
        let facts = json!({
            "propertyType": "Single Family",
            "beds": 4,
            "baths": 2.5,
            "sqft": 2100,
            "yearBuilt": 1989,
            "forSale": false
        });
        let card = build_property_status_card("742-synth-evergreen", &geo, &facts, None, None);
        assert_eq!(card["onMarket"], false);
        assert_eq!(card["listingStatus"], "off_market");
        assert!(card["statusNotice"]
            .as_str()
            .unwrap()
            .contains("Not currently listed"));
        assert_eq!(card["basicInfo"]["sqft"], 2100);
        assert_eq!(card["basicInfo"]["listPrice"], Value::Null);
    }

    #[test]
    fn comps_strict_vs_expanded_and_consistent_followups() {
        let geo = json!({
            "matchedAddress": "100 Synth Main St, San Jose, CA 95112",
            "city": "San Jose",
            "state": "CA",
            "county": "Santa Clara",
            "countyFips": "06085",
            "lat": 37.3382,
            "lon": -121.8863
        });
        let facts = json!({
            "asOf": "2026-11-15",
            "propertyType": "Single Family",
            "sqft": 2000,
            "beds": 4,
            "baths": 2.5,
            "yearBuilt": 1998,
            "listPrice": 1_520_000,
            "forSale": true,
            "comps": [
                {
                    "address": "108 Synth Main St, San Jose, CA 95112",
                    "soldPrice": 1_500_000,
                    "soldDate": "2026-10-10",
                    "sqft": 2000,
                    "beds": 4,
                    "baths": 2.5,
                    "yearBuilt": 2001,
                    "propertyType": "Single Family",
                    "distanceMi": 0.25
                },
                {
                    "address": "240 Synth Oak Ave, San Jose, CA 95112",
                    "soldPrice": 1_584_000,
                    "soldDate": "2026-09-20",
                    "sqft": 2100,
                    "beds": 4,
                    "baths": 3.0,
                    "yearBuilt": 1995,
                    "propertyType": "Single Family",
                    "distanceMi": 0.60
                },
                {
                    "address": "900 Synth Farther Rd, San Jose, CA 95125",
                    "soldPrice": 1_650_000,
                    "soldDate": "2026-06-15",
                    "sqft": 2250,
                    "beds": 4,
                    "baths": 2.5,
                    "yearBuilt": 1982,
                    "propertyType": "Single Family",
                    "distanceMi": 1.65
                }
            ],
            "nearbyListings": [
                {
                    "address": "1500 Synth Willow St, San Jose, CA 95125",
                    "price": 1_595_000,
                    "sqft": 2150,
                    "beds": 4,
                    "baths": 2.5,
                    "yearBuilt": 1996,
                    "propertyType": "Single Family",
                    "distanceMi": 1.35
                },
                {
                    "address": "999 Synth Mansion Way, San Jose, CA 95125",
                    "price": 3_400_000,
                    "sqft": 4200,
                    "beds": 6,
                    "baths": 5.0,
                    "yearBuilt": 2015,
                    "propertyType": "Single Family",
                    "distanceMi": 1.20
                }
            ],
            "nearbyPending": [
                {
                    "address": "310 Synth Pine St, San Jose, CA 95112",
                    "price": 1_540_000,
                    "sqft": 1980,
                    "beds": 3,
                    "baths": 2.0,
                    "yearBuilt": 1994,
                    "propertyType": "Single Family",
                    "distanceMi": 0.85
                }
            ]
        });

        let strict_set = compute_copilot_comps("100-synth-main-st", &geo, &facts, None, &[], "strict");
        assert_eq!(strict_set["comps"].as_array().unwrap().len(), 2);
        assert_eq!(strict_set["canExpandSearch"], true);

        let exp_set = compute_copilot_comps("100-synth-main-st", &geo, &facts, None, &[], "expanded");
        assert_eq!(exp_set["comps"].as_array().unwrap().len(), 3);

        // Pick follow-ups in reverse/arbitrary order reusing `strict_set`:
        let f_sp = compute_copilot_followup("sold_or_pending", &strict_set, &geo, &facts, &[]).unwrap();
        assert_eq!(f_sp["compSetId"], strict_set["compSetId"]);
        assert_eq!(f_sp["recentlySold"].as_array().unwrap().len(), 2);
        assert_eq!(f_sp["pendingListings"].as_array().unwrap().len(), 1);

        let f_sim = compute_copilot_followup("similar_active", &strict_set, &geo, &facts, &[]).unwrap();
        assert_eq!(f_sim["activeListings"].as_array().unwrap().len(), 1);
        assert_eq!(
            f_sim["activeListings"][0]["address"],
            "1500 Synth Willow St, San Jose, CA 95125"
        );

        let f_est = compute_copilot_followup("estimate", &strict_set, &geo, &facts, &[]).unwrap();
        assert_eq!(f_est["compSetId"], strict_set["compSetId"]);
        assert!(f_est["estimateRangeUsd"]["low"].as_i64().unwrap() > 1_200_000);
        assert!(f_est["estimateRangeUsd"]["high"].as_i64().unwrap() > f_est["estimateRangeUsd"]["low"].as_i64().unwrap());
        assert_eq!(f_est["confidence"]["level"], "Medium");
    }

    #[test]
    fn offer_builder_prefills_jurisdiction_splits_editable_commission_and_post_nar_disclaimers() {
        let geo = json!({
            "matchedAddress": "500 Synth Grand Ave, Oakland, CA 94610",
            "city": "Oakland",
            "state": "CA",
            "county": "Alameda",
            "countyFips": "06001"
        });
        let facts = json!({
            "listPrice": 1_200_000,
            "forSale": true
        });
        let mut draft = init_offer_draft("500-synth-grand-ave", &geo, &facts);
        // Oakland city transfer tax is customarily split 50/50, Alameda county seller-paid,
        // Northern CA Alameda title/escrow is buyer-paid!
        assert_eq!(draft.buyer_agent_commission_pct, 2.5);
        assert_eq!(draft.city_transfer_tax_payer, "split_50_50");
        assert_eq!(draft.county_transfer_tax_payer, "seller");
        assert_eq!(draft.owners_title_payer, "buyer");
        assert_eq!(draft.escrow_fee_payer, "buyer");

        // User edits commission to 2.0% and sets offer price to $1,250,000
        apply_offer_patch(
            &mut draft,
            &json!({
                "step": 1,
                "offerPriceUsd": 1_250_000,
                "buyerAgentCommissionPct": 2.0,
                "rentBackEnabled": true,
                "rentBackDays": 15,
                "rentBackDepositUsd": 5000
            }),
        );
        let eval = build_offer_evaluation(&draft, &geo, &facts, None, None);
        assert_eq!(eval["runningSummary"]["offerPriceUsd"], 1_250_000);
        assert_eq!(
            eval["runningSummary"]["whoPaysWhat"]["buyerAgentCommission"]["totalUsd"],
            25_000
        );
        assert_eq!(eval["finalReview"]["isContract"], false);
        assert!(eval["finalReview"]["postNarSettlementNotice"]
            .as_str()
            .unwrap()
            .contains("Buyer-Broker Representation Agreement"));
        assert!(eval["finalReview"]["transferTaxDisclaimer"]
            .as_str()
            .unwrap()
            .contains("regional custom"));
        assert!(eval["finalReview"]["markdownSummary"]
            .as_str()
            .unwrap()
            .contains("Post-NAR Settlement Notice"));
        assert!(eval["finalReview"]["printableHtml"]
            .as_str()
            .unwrap()
            .contains("Post-NAR Buyer-Broker Notice"));
    }

    #[test]
    fn mailto_request_and_public_record_equivalents_follow_data_honesty() {
        let geo = json!({
            "matchedAddress": "100 Synth Main St, San Jose, CA 95112",
            "displayAddress": "100 Synth Main St, San Jose, CA 95112",
            "city": "San Jose",
            "state": "CA",
            "county": "Santa Clara",
            "countyFips": "06085",
        });
        let facts = json!({
            "apn": "123-45-001",
            "yearBuilt": 1998,
            "sqft": 2000,
            "mlsListing": {
                "agentEmail": "listing.agent@example.com",
                "agentName": "Jane Agent",
                "officeName": "Valley Realty"
            }
        });
        let mailto = build_copilot_mailto_request(&geo, &facts);
        assert_eq!(mailto["recipientEmail"], "listing.agent@example.com");
        assert!(mailto["mailtoHref"]
            .as_str()
            .unwrap()
            .starts_with("mailto:listing.agent@example.com?subject="));
        assert!(mailto["body"].as_str().unwrap().contains("123-45-001"));
        assert!(mailto["body"].as_str().unwrap().contains("Termite"));
        assert!(mailto["body"].as_str().unwrap().contains("Preliminary Title"));
        assert_eq!(mailto["smtpDisabled"], true);

        let equiv = build_public_record_equivalents("100-synth-main-st", &geo, &facts, None);
        assert_eq!(equiv["available"], true);
        assert_eq!(equiv["hasFullReportData"], false);
        assert_eq!(equiv["items"].as_array().unwrap().len(), 4);
        // Never invent missing flood zone or assessed value when full report & tax facts are absent
        assert!(equiv["items"][0]["metrics"].get("floodZone").is_none());
        assert!(equiv["items"][1]["metrics"].get("assessedValueUsd").is_none());
        assert_eq!(equiv["items"][1]["metrics"]["apn"], "123-45-001");
        assert_eq!(equiv["items"][2]["metrics"]["yearBuilt"], 1998);
    }

    #[test]
    fn normalize_copilot_role_maps_expected_values() {
        assert_eq!(normalize_copilot_role(Some("buyer")), "buyer");
        assert_eq!(normalize_copilot_role(Some("renter")), "renter");
        assert_eq!(normalize_copilot_role(Some("Tenant")), "renter");
        assert_eq!(normalize_copilot_role(Some("lessee")), "renter");
        assert_eq!(normalize_copilot_role(Some("Seller")), "seller");
        assert_eq!(normalize_copilot_role(Some("agent")), "agent");
        assert_eq!(normalize_copilot_role(Some("all")), "unset");
        assert_eq!(normalize_copilot_role(None), "unset");
    }
}
