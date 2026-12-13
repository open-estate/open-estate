//! Integration tests for Renter Scoring Presets, Rental Cost Model, Budget Gate,
//! Trilingual Renter Explanations, and Renter Copilot Workflows (Functions 1–3).
//!
//! Run:
//!   `cargo test -p open-estate --test renter_scoring_copilot_test --offline`

mod common;

use open_estate::modules::buyer_copilot::{
    apply_renter_negotiation_patch, build_renter_action_menu,
    build_renter_lease_and_habitability_reader, build_renter_tour_and_negotiation_pack,
    build_renter_tour_checklist, compute_renter_fair_rent_check, init_renter_negotiation_draft,
    normalize_copilot_role, COPILOT_STANDING_DISCLAIMER, RENTER_NEGOTIATION_DISCLAIMER,
};
use open_estate::scoring::catalog::{catalog_json, Dimension, Lang};
use open_estate::scoring::engine::{rank, CommuteMatrix, DropReason, GateKind, GateReason};
use open_estate::scoring::explain::{
    render_explanation, render_explanation_for_mode, render_gate, Explanation,
};
use open_estate::scoring::factors::{Grade, HomeFactors};
use open_estate::scoring::presets::{is_renter_preset, preset, PRESETS, RENTER_PRESETS};
use open_estate::scoring::profile::{Profile, ALLOWED_PROFILE_KEYS};
use open_estate::scoring::utility::{cost_utility, EstimateReason};
use serde_json::{json, Value};

const FORBIDDEN_INTERNAL_STRINGS: &[&str] = &[
    "gpt-4",
    "gpt-5",
    "claude-",
    "fable-",
    "fallbackUsed",
    "aiModel",
    "deterministic-fallback",
];

fn assert_no_forbidden_strings(v: &Value, context: &str) {
    let serialized = serde_json::to_string(v).expect("serialize JSON");
    for banned in FORBIDDEN_INTERNAL_STRINGS {
        assert!(
            !serialized.contains(banned),
            "{context} leaked forbidden internal string {banned:?}"
        );
    }
}

fn build_synthetic_rental_report(
    slug: &str,
    asking_rent: Option<f64>,
    net_effective_rent: Option<f64>,
    true_all_in: Option<f64>,
    deposit: Option<f64>,
    comp_median: Option<f64>,
    env_score: f64,
    conv_score: f64,
    mortgage_total: f64,
) -> Value {
    let mut r = common::synth_report_for_slug(slug);
    r["meta"]["slug"] = json!(slug);
    r["meta"]["generatedAt"] = json!("2026-11-15T00:00:00Z");
    r["geo"]["city"] = json!("San Jose");
    r["geo"]["state"] = json!("CA");
    r["geo"]["displayAddress"] = json!("420 Synth Rental Way, San Jose, CA 95112");
    r["geo"]["matchedAddress"] = json!("420 Synth Rental Way, San Jose, CA 95112");
    r["facts"]["yearBuilt"] = json!(1968);
    r["facts"]["propertyType"] = json!("Apartment / Multi-Family");
    r["facts"]["beds"] = json!(2);
    r["facts"]["baths"] = json!(2.0);
    r["facts"]["sqft"] = json!(1150);
    r["facts"]["daysOnMarket"] = json!(26);
    r["facts"]["cooling"] = json!("None");
    r["facts"]["parkingSpaces"] = json!(1);

    r["modules"]["environment"]["data"] = json!({
        "scores": { "overall": env_score },
        "noise": { "atProperty": { "all": { "lowDb": 55, "highDb": 62, "label": "55-62 dB" } } }
    });
    r["modules"]["amenities"]["data"] = json!({
        "accessScore": conv_score,
        "proximity": {
            "freeway": { "distM": 135.0 }
        }
    });
    r["modules"]["civic"]["data"]["scores"]["walkability"] = json!(conv_score);
    r["summary"]["scores"]["investment"] = json!(91.0);

    r["modules"]["valuation"]["data"] = json!({
        "estimate": { "value": 1_800_000.0, "asOf": "2026-11-15" },
        "ownership": {
            "price": 1_800_000.0,
            "downPaymentPct": 20.0,
            "rate30": 6.5,
            "rateDate": "2026-11-15",
            "monthly": {
                "total": mortgage_total,
                "principalInterest": mortgage_total * 0.72,
                "hoa": 0.0
            }
        },
        "rentResearch": comp_median.map(|med| json!({
            "wholeHomeMonthly": med,
            "lowMonthly": (med * 0.90).round(),
            "highMonthly": (med * 1.12).round(),
            "sampleCount": 5,
            "comps": [
                { "title": "402 Synth Maple Apt 2", "monthlyRent": (med * 0.92).round(), "beds": 2, "baths": 2.0, "sqft": 1100, "distanceMi": 0.25, "kind": "home" },
                { "title": "455 Synth Cedar Ave", "monthlyRent": med.round(), "beds": 2, "baths": 2.0, "sqft": 1160, "distanceMi": 0.40, "kind": "home" },
                { "title": "510 Synth Oak Ter", "monthlyRent": (med * 1.08).round(), "beds": 2, "baths": 2.0, "sqft": 1200, "distanceMi": 0.65, "kind": "home" }
            ]
        })).unwrap_or(Value::Null)
    });

    if asking_rent.is_some() || true_all_in.is_some() || deposit.is_some() {
        let dep_exceeds = match (deposit, asking_rent) {
            (Some(d), Some(a)) if a > 0.0 => d > a,
            _ => false,
        };
        let delta_pct = match (net_effective_rent.or(asking_rent), comp_median) {
            (Some(a), Some(m)) if m > 0.0 => Some(((a / m - 1.0) * 1000.0).round() / 10.0),
            _ => None,
        };
        let scam = delta_pct.map_or(false, |d| d <= -35.0);
        let verdict = if scam {
            "suspiciously_low"
        } else if delta_pct.map_or(false, |d| d <= -8.0) {
            "below_market"
        } else if delta_pct.map_or(false, |d| d >= 8.0) {
            "above_market"
        } else if delta_pct.is_some() {
            "fair"
        } else {
            "insufficient_data"
        };

        r["modules"]["renterIntel"] = json!({
            "data": {
                "mode": "rental",
                "inputs": {
                    "askingRent": asking_rent,
                    "deposit": deposit,
                    "leaseMonths": 12,
                    "includedUtilities": ["water", "trash"]
                },
                "monthlyCost": {
                    "askingRent": asking_rent,
                    "netEffectiveRent": net_effective_rent.or(asking_rent),
                    "modeledUtilitiesTotal": 280.0,
                    "tenantPaidUtilitiesTotal": 195.0,
                    "landlordIncludedUtilitiesSavings": 85.0,
                    "recurringFeesTotal": 75.0,
                    "ho4InsuranceMonthly": 22.0,
                    "ho4GapWarnings": ["Standard HO-4 excludes earthquake and flood personal-property loss."],
                    "trueAllInMonthly": true_all_in,
                    "utilitiesBreakdown": [
                        { "key": "water", "label": "Water", "estimatedMonthly": 50.0, "includedInRent": true },
                        { "key": "trash", "label": "Trash", "estimatedMonthly": 35.0, "includedInRent": true },
                        { "key": "electric", "label": "Electricity", "estimatedMonthly": 135.0, "includedInRent": false },
                        { "key": "gas", "label": "Gas", "estimatedMonthly": 60.0, "includedInRent": false }
                    ]
                },
                "moveInCash": {
                    "firstMonth": asking_rent,
                    "securityDeposit": deposit,
                    "depositExceedsStateCap": dep_exceeds,
                    "depositCapMaxUsd": asking_rent,
                    "lastMonth": 0.0,
                    "petDeposit": 0.0,
                    "adminAppFees": 55.0,
                    "estimatedTotalMoveInCash": match (asking_rent, deposit) {
                        (Some(a), Some(d)) => json!(a + d + 55.0),
                        _ => Value::Null
                    }
                },
                "fairRent": {
                    "compMedianMonthly": comp_median,
                    "compP25Monthly": comp_median.map(|m| (m * 0.91).round()),
                    "compP75Monthly": comp_median.map(|m| (m * 1.10).round()),
                    "compCount": if comp_median.is_some() { 5 } else { 0 },
                    "bucketKind": "whole_home",
                    "deltaPct": delta_pct,
                    "verdict": verdict,
                    "scamRiskFlag": scam,
                    "scamRiskReason": if scam {
                        json!("Asking rent is >35% below nearby comp median — verify deed ownership before paying any deposit.")
                    } else {
                        Value::Null
                    }
                },
                "tenantProtections": {
                    "state": "CA",
                    "city": "San Jose",
                    "securityDepositCapMonths": 1.0,
                    "depositCapNote": "CA Civil Code § 1950.5 (AB 12): capped at 1 month's rent for most landlords.",
                    "depositReturnDays": 21,
                    "entryNoticeHours": 24,
                    "rentControlApplicable": true,
                    "rentControlStatus": "likely_covered",
                    "rentControlProgram": "San Jose Apartment Rent Ordinance (ARO) + CA AB 1482",
                    "annualCapFormula": "5% annual cap under San Jose ARO (or 5% + CPI max 10% under AB 1482)",
                    "justCauseEviction": true,
                    "floodDisclosureRequired": true,
                    "leadPaintDisclosureRequired": true
                },
                "habitabilityAndRisk": {
                    "openCodeViolationsCount": 2,
                    "codeEnforcementFlags": ["Unpermitted balcony rail repair (Case #CE-2026-104)"],
                    "preForeclosureOrDistressFlag": true,
                    "distressSignals": ["Recorded Notice of Default (NOD) on parcel"],
                    "leadPaintPre1978": true,
                    "agingSystemsFlags": ["1968 build: verify galvanized supply lines and grounded electrical outlets"],
                    "acCoolingWarning": true,
                    "coolingDegreeDays": 1150,
                    "nighttimeNoiseDb": 62.0,
                    "noiseAlerts": ["Freeway within 500 ft; modeled nighttime ambient ~62 dB"],
                    "nearbyConstructionCount": 3,
                    "constructionSummary": "3 active infill permits within 0.35 mi",
                    "wfhInternetSummary": {
                        "hasFiber": false,
                        "maxDownloadMbps": 300,
                        "carriers5g": 2
                    }
                }
            }
        });
    }

    r
}

// =================================================================================================
// 1. Renter Presets & Backward Compatibility
// =================================================================================================

#[test]
fn renter_presets_sum_to_100_have_zero_investment_and_preserve_buyer_presets() {
    // Existing 10 buyer presets remain 100% untouched.
    assert_eq!(PRESETS.len(), 10);
    for p in PRESETS.iter() {
        assert!(!is_renter_preset(p.key));
        assert!(!p.to_profile().renter_mode);
        let sum: u32 = p.weights.iter().map(|w| u32::from(*w)).sum();
        assert_eq!(sum, 100);
    }

    // 4 new renter presets.
    assert_eq!(RENTER_PRESETS.len(), 4);
    let keys: Vec<&str> = RENTER_PRESETS.iter().map(|p| p.key).collect();
    assert_eq!(
        keys,
        [
            "renter_wfh_quiet",
            "renter_commuter",
            "renter_family_schools",
            "renter_budget"
        ]
    );

    for p in RENTER_PRESETS.iter() {
        let sum: u32 = p.weights.iter().map(|w| u32::from(*w)).sum();
        assert_eq!(sum, 100, "preset {} weights must sum to 100", p.key);
        assert_eq!(
            p.weight(Dimension::Investment),
            0,
            "renter preset {} must set Investment=0",
            p.key
        );
        assert!(is_renter_preset(p.key));
        assert_eq!(preset(p.key), Some(p));

        // Trilingual parity: zero empty or English-fallback labels/descriptions.
        assert!(!p.label.en.is_empty() && !p.label.zh.is_empty() && !p.label.es.is_empty());
        assert_ne!(p.label.zh, p.label.en);
        assert_ne!(p.label.es, p.label.en);
        assert_ne!(p.description.zh, p.description.en);
        assert_ne!(p.description.es, p.description.en);

        let prof = p.to_profile();
        assert!(prof.renter_mode, "{} must set renter_mode=true", p.key);
        assert_eq!(prof.preset.as_deref(), Some(p.key));
        assert_eq!(prof.weight(Dimension::Investment), 0.0);
        assert!(prof.validate().is_ok(), "{} profile must validate", p.key);
    }

    // Catalog JSON exposes both buyer presets (10) and renterPresets (4) across all 3 languages.
    for lang in Lang::ALL {
        let cat = catalog_json(lang);
        assert_eq!(cat["presets"].as_array().unwrap().len(), 10);
        let rp = cat["renterPresets"].as_array().unwrap();
        assert_eq!(rp.len(), 4);
        for item in rp {
            assert_eq!(item["renterMode"], true);
            assert_eq!(item["weights"]["investment"], 0);
            assert!(!item["label"].as_str().unwrap().is_empty());
            assert!(!item["description"].as_str().unwrap().is_empty());
        }
    }
}

// =================================================================================================
// 2. Factor Extraction (`CostFactors` Renter Fields) & Data Honesty
// =================================================================================================

#[test]
fn home_factors_extracts_renter_cost_fields_honestly_and_never_fabricates() {
    // Full renterIntel present: prefers renter_monthly_total over monthly_rent.
    let rep_full = build_synthetic_rental_report(
        "rental-full-a",
        Some(3400.0),
        Some(3117.0),
        Some(3409.0),
        Some(3400.0),
        Some(3300.0),
        82.0,
        78.0,
        11_500.0,
    );
    let hf = HomeFactors::from_report(&rep_full);
    assert_eq!(hf.cost.monthly_rent.as_ref().map(|f| f.value), Some(3117.0));
    assert!(!hf.cost.monthly_rent.as_ref().unwrap().estimated);
    assert_eq!(
        hf.cost.renter_monthly_total.as_ref().map(|f| f.value),
        Some(3409.0)
    );
    assert_eq!(
        hf.cost.security_deposit.as_ref().map(|f| f.value),
        Some(3400.0)
    );
    assert_eq!(hf.cost.included_utilities_count, Some(2));
    assert_eq!(hf.cost.monthly_rent_for_budget(), Some(3409.0));
    // Buyer price_for_budget stays intact.
    assert_eq!(hf.cost.price_for_budget(), Some(1_800_000.0));

    let j = hf.to_report_json();
    assert_no_forbidden_strings(&j, "HomeFactors::to_report_json");
    let roundtrip: HomeFactors = serde_json::from_value(j).expect("HomeFactors roundtrip");
    assert_eq!(roundtrip, hf);

    // Only valuation.rentResearch.wholeHomeMonthly present (no renterIntel): marked estimated=true.
    let rep_est = build_synthetic_rental_report(
        "rental-est-only",
        None,
        None,
        None,
        None,
        Some(3250.0),
        75.0,
        70.0,
        11_000.0,
    );
    let hf_est = HomeFactors::from_report(&rep_est);
    let mr = hf_est
        .cost
        .monthly_rent
        .as_ref()
        .expect("comp median fallback");
    assert_eq!(mr.value, 3250.0);
    assert!(mr.estimated, "comp median fallback MUST be marked estimated");
    assert_eq!(mr.grade, Grade::Area);
    assert!(hf_est.cost.renter_monthly_total.is_none());
    assert!(hf_est.cost.security_deposit.is_none());
    assert!(hf_est.cost.included_utilities_count.is_none());
    assert_eq!(hf_est.cost.monthly_rent_for_budget(), Some(3250.0));

    // Neither renterIntel nor rentResearch present: all renter cost fields MUST remain None.
    let rep_empty = build_synthetic_rental_report(
        "rental-no-data",
        None,
        None,
        None,
        None,
        None,
        75.0,
        70.0,
        11_000.0,
    );
    let hf_none = HomeFactors::from_report(&rep_empty);
    assert!(hf_none.cost.monthly_rent.is_none());
    assert!(hf_none.cost.renter_monthly_total.is_none());
    assert!(hf_none.cost.security_deposit.is_none());
    assert!(hf_none.cost.included_utilities_count.is_none());
    assert_eq!(hf_none.cost.monthly_rent_for_budget(), None);

    // Explicit rental mode with zero landlord-included utilities MUST honestly report Some(0).
    let mut rep_zero_inc = build_synthetic_rental_report(
        "rental-zero-inc",
        Some(3000.0),
        Some(3000.0),
        Some(3280.0),
        Some(3000.0),
        Some(3100.0),
        75.0,
        70.0,
        11_000.0,
    );
    rep_zero_inc["modules"]["renterIntel"]["data"]["inputs"]["includedUtilities"] = json!([]);
    rep_zero_inc["modules"]["renterIntel"]["data"]["monthlyCost"]["utilitiesBreakdown"] = json!([
        { "key": "electric", "label": "Electricity", "estimatedMonthly": 135.0, "includedInRent": false },
        { "key": "water", "label": "Water", "estimatedMonthly": 50.0, "includedInRent": false }
    ]);
    let hf_zero = HomeFactors::from_report(&rep_zero_inc);
    assert_eq!(hf_zero.cost.included_utilities_count, Some(0));
}

// =================================================================================================
// 3. Renter Scoring Engine, Budget Gate, Investment Exclusion & Trilingual Explanations
// =================================================================================================

#[test]
fn renter_mode_scores_against_rent_not_mortgage_enforces_budget_gate_and_explains_for_renters() {
    // Backward compatibility: legacy Profile JSON without renterMode/maxMonthlyRent parses fine.
    let legacy = Profile::from_json(r#"{"version":1,"weights":{"cost":50,"schools":50}}"#)
        .expect("legacy profile parses");
    assert!(!legacy.renter_mode);
    assert_eq!(legacy.max_monthly_rent, None);
    assert!(ALLOWED_PROFILE_KEYS.contains(&"renterMode"));
    assert!(ALLOWED_PROFILE_KEYS.contains(&"maxMonthlyRent"));

    // Invalid maxMonthlyRent rejected.
    let mut bad = preset("renter_budget").unwrap().to_profile();
    bad.max_monthly_rent = Some(-100.0);
    assert!(bad.validate().is_err());

    // Build 3 homes:
    // - Home A: HUGE mortgage ($18,000/mo) but LOW all-in rent ($2,800/mo) & quiet (env=90)
    // - Home B: Lower mortgage ($9,000/mo) but HIGHER all-in rent ($3,400/mo) & noisier (env=55)
    // - Home C: All-in rent $4,150/mo -> exceeds max_monthly_rent ($3,500) -> near_miss via RentOver gate!
    let rep_a = build_synthetic_rental_report(
        "home-a-affordable-quiet",
        Some(2600.0),
        Some(2600.0),
        Some(2800.0),
        Some(2600.0),
        Some(3100.0),
        90.0,
        85.0,
        18_000.0,
    );
    let rep_b = build_synthetic_rental_report(
        "home-b-pricier-louder",
        Some(3150.0),
        Some(3150.0),
        Some(3400.0),
        Some(3150.0),
        Some(3100.0),
        55.0,
        62.0,
        9_000.0,
    );
    let rep_c = build_synthetic_rental_report(
        "home-c-over-rent-cap",
        Some(3900.0),
        Some(3900.0),
        Some(4150.0),
        Some(3900.0),
        Some(3100.0),
        88.0,
        88.0,
        10_000.0,
    );

    let homes = vec![
        HomeFactors::from_report(&rep_a),
        HomeFactors::from_report(&rep_b),
        HomeFactors::from_report(&rep_c),
    ];

    let mut profile = preset("renter_wfh_quiet").unwrap().to_profile();
    profile.max_monthly_rent = Some(3500.0);
    assert!(profile.validate().is_ok());

    let mut res = rank(&profile, &homes, &CommuteMatrix::new());
    assert!(res.renter_mode);
    // Investment weight is 0, so it must NOT appear in active weights or dropped dimensions.
    assert!(!res.weights.iter().any(|w| w.dimension == Dimension::Investment));
    assert!(!res.dropped.iter().any(|d| d.dimension == Dimension::Investment));

    // Home C must be moved to near_misses by GateReason::RentOver!
    assert_eq!(res.ranked.len(), 2);
    assert_eq!(res.near_misses.len(), 1);
    assert_eq!(res.near_misses[0].id, "home-c-over-rent-cap");
    assert_eq!(res.near_misses[0].gates.len(), 1);
    assert_eq!(res.near_misses[0].gates[0].reason, GateReason::RentOver);
    assert_eq!(res.near_misses[0].gates[0].kind, GateKind::MustHave);
    assert_eq!(res.near_misses[0].gates[0].value, Some(4150.0));
    assert_eq!(res.near_misses[0].gates[0].limit, Some(3500.0));

    // Home A beats Home B because Cost is scored against rent ($2,800/$3,500 = 0.80 -> 100.0),
    // NOT against Home A's $18,000 mortgage!
    assert_eq!(res.ranked[0].id, "home-a-affordable-quiet");
    let cost_a = res.ranked[0].utility(Dimension::Cost).unwrap();
    let cost_b = res.ranked[1].utility(Dimension::Cost).unwrap();
    assert!((cost_a - 100.0).abs() < 1e-6, "got {cost_a}");
    assert!((cost_b - cost_utility(3400.0 / 3500.0)).abs() < 1e-6);
    assert!(cost_a > cost_b);

    // Localize in EN / zh-CN / es and verify renter-specific wording & RentOver gate wording.
    res.localize(Lang::En);
    let gate_en = res.near_misses[0].gates[0].text.as_deref().unwrap();
    assert!(gate_en.contains("Monthly rent $4,150/month is above your $3,500 limit"));
    let has_renter_cost_or_env = res.ranked[0].reasons.iter().any(|r| {
        let t = r.text.as_deref().unwrap_or("");
        t.contains("monthly rent & utilities") || t.contains("Quieter surroundings")
    });
    assert!(
        has_renter_cost_or_env,
        "renter reasons should use renter wording: {:?}",
        res.ranked[0].reasons
    );

    // Direct trilingual check for renter explanations & RentOver gate.
    let sample_exp = Explanation {
        dimension: Dimension::Cost,
        utility: 95.0,
        median: 75.0,
        impact: 4.0,
        text: None,
    };
    let buyer_en = render_explanation(&sample_exp, Lang::En);
    let renter_en = render_explanation_for_mode(&sample_exp, Lang::En, true);
    let renter_zh = render_explanation_for_mode(&sample_exp, Lang::ZhCn, true);
    let renter_es = render_explanation_for_mode(&sample_exp, Lang::Es, true);
    assert_ne!(buyer_en, renter_en);
    assert!(renter_en.contains("monthly rent & utilities"));
    assert!(renter_zh.contains("月租"));
    assert!(renter_es.contains("Renta mensual"));

    let gate_zh = render_gate(&res.near_misses[0].gates[0], Lang::ZhCn);
    let gate_es = render_gate(&res.near_misses[0].gates[0], Lang::Es);
    assert!(gate_zh.contains("每月租金") && gate_zh.contains("$4,150"));
    assert!(gate_es.contains("La renta mensual") && gate_es.contains("$3,500"));

    // Estimated market-median rent propagates SourceEstimate cleanly.
    let rep_est = build_synthetic_rental_report(
        "home-est-median",
        None,
        None,
        None,
        None,
        Some(3000.0),
        80.0,
        80.0,
        12_000.0,
    );
    let res_est = rank(&profile, &[HomeFactors::from_report(&rep_est)], &CommuteMatrix::new());
    let est_home = &res_est.ranked[0];
    assert!(est_home.is_estimated(Dimension::Cost));
    assert!(est_home
        .estimated
        .iter()
        .any(|e| e.dimension == Dimension::Cost && e.reason == EstimateReason::SourceEstimate));

    // Missing rent budget drops Cost with DropReason::NoBudget and renter-friendly drop text.
    let no_budget_profile = preset("renter_budget").unwrap().to_profile();
    let mut res_nb = rank(&no_budget_profile, &homes[..1], &CommuteMatrix::new());
    res_nb.localize(Lang::En);
    let cost_drop = res_nb
        .dropped
        .iter()
        .find(|d| d.dimension == Dimension::Cost)
        .expect("Cost dropped without rent budget");
    assert_eq!(cost_drop.reason, DropReason::NoBudget);
    assert!(cost_drop
        .text
        .as_deref()
        .unwrap()
        .contains("max monthly rent"));
}

// =================================================================================================
// 4. Renter Copilot Workflows (Functions 1–3)
// =================================================================================================

#[test]
fn copilot_role_normalization_and_renter_function_1_fair_rent_and_scam_check() {
    assert_eq!(normalize_copilot_role(Some("renter")), "renter");
    assert_eq!(normalize_copilot_role(Some("Tenant")), "renter");
    assert_eq!(normalize_copilot_role(Some("LESSEE")), "renter");
    assert_eq!(normalize_copilot_role(Some("buyer")), "buyer");
    assert_eq!(normalize_copilot_role(Some("seller")), "seller");
    assert_eq!(normalize_copilot_role(Some("agent")), "agent");
    assert_eq!(normalize_copilot_role(None), "unset");

    let menu = build_renter_action_menu();
    assert_eq!(menu.as_array().unwrap().len(), 3);
    assert_eq!(menu[0]["id"], "renter_fair_rent");
    assert_eq!(menu[1]["id"], "renter_lease_habitability");
    assert_eq!(menu[2]["id"], "renter_tour_negotiation");

    // Normal above-market listing with deposit exceeding CA 1-month cap.
    let rep = build_synthetic_rental_report(
        "420-synth-rental-way",
        Some(3700.0),
        Some(3700.0),
        Some(3992.0),
        Some(5500.0),
        Some(3300.0),
        70.0,
        75.0,
        11_000.0,
    );
    let f1 = compute_renter_fair_rent_check(
        "420-synth-rental-way",
        &rep["geo"],
        &rep["facts"],
        Some(&rep),
        None,
    );
    assert_eq!(f1["function"], "renter_fair_rent");
    assert_eq!(f1["role"], "renter");
    assert_eq!(f1["monthlyCost"]["askingRent"], 3700.0);
    assert_eq!(f1["monthlyCost"]["trueAllInMonthly"], 3992.0);
    assert_eq!(f1["fairRent"]["compMedianMonthly"], 3300);
    assert_eq!(f1["fairRent"]["verdict"], "above_market");
    assert_eq!(f1["fairRent"]["scamRiskFlag"], false);
    assert_eq!(f1["moveInCash"]["depositExceedsStateCap"], true);
    assert_eq!(f1["comps"][0]["address"], "402 Synth Maple Apt 2");
    assert_eq!(f1["comps"][0]["rawMonthlyRent"], 3036);
    assert_eq!(f1["standingDisclaimer"], COPILOT_STANDING_DISCLAIMER);
    assert_no_forbidden_strings(&f1, "renter_function_1");

    // Suspiciously-low asking rent (>35% below $3,300 median with >=3 comps -> scam alert!).
    let f1_scam = compute_renter_fair_rent_check(
        "420-synth-rental-way",
        &rep["geo"],
        &rep["facts"],
        Some(&rep),
        Some(1800.0),
    );
    assert_eq!(f1_scam["fairRent"]["verdict"], "suspiciously_low");
    assert_eq!(f1_scam["fairRent"]["scamRiskFlag"], true);
    assert!(f1_scam["fairRent"]["scamRiskReason"]
        .as_str()
        .unwrap()
        .contains("35%"));

    // Data Honesty: missing asking rent -> null askingRent / trueAllInMonthly, never invented!
    let rep_missing = build_synthetic_rental_report(
        "no-asking-rent",
        None,
        None,
        None,
        None,
        Some(3300.0),
        75.0,
        75.0,
        11_000.0,
    );
    let f1_missing = compute_renter_fair_rent_check(
        "no-asking-rent",
        &rep_missing["geo"],
        &rep_missing["facts"],
        Some(&rep_missing),
        None,
    );
    assert!(f1_missing["monthlyCost"]["askingRent"].is_null());
    assert!(f1_missing["monthlyCost"]["trueAllInMonthly"].is_null());
    assert_eq!(f1_missing["fairRent"]["verdict"], "insufficient_data");
    assert_eq!(f1_missing["fairRent"]["compMedianMonthly"], 3300);
}

#[test]
fn renter_function_2_lease_and_habitability_reader_handles_missing_and_uploaded_lease() {
    let mut rep = build_synthetic_rental_report(
        "420-synth-rental-way",
        Some(3600.0),
        Some(3600.0),
        Some(3892.0),
        Some(5400.0),
        Some(3300.0),
        58.0,
        72.0,
        11_000.0,
    );
    rep["modules"]["hazards"]["data"]["flood"] = json!({ "zone": "AE", "sfha": true });

    // Case A: No lease uploaded yet -> explicit uploadPrompt + all 6 public-record checks active!
    let f2_no_lease = build_renter_lease_and_habitability_reader(
        "420-synth-rental-way",
        &rep["geo"],
        &rep["facts"],
        Some(&rep),
        None,
    );
    assert_eq!(f2_no_lease["hasUploadedLease"], false);
    assert_eq!(f2_no_lease["leaseStatus"], "not_uploaded");
    assert!(f2_no_lease["uploadPrompt"]
        .as_str()
        .unwrap()
        .contains("Upload your draft lease"));
    let checks = f2_no_lease["publicRecordChecks"].as_array().unwrap();
    assert_eq!(checks.len(), 6);
    assert_eq!(checks[0]["id"], "tenant_protections");
    assert_eq!(checks[0]["severity"], "high"); // deposit exceeds CA cap
    assert_eq!(checks[1]["id"], "landlord_distress");
    assert_eq!(checks[1]["severity"], "high"); // NOD active
    assert_eq!(checks[2]["id"], "code_enforcement");
    assert_eq!(checks[2]["openCount"], 2);
    assert_eq!(checks[3]["leadPaintPre1978"], true);
    assert_eq!(checks[3]["sfhaFlood"], true);
    assert_eq!(checks[4]["nearbyConstructionCount"], 3);
    assert_eq!(checks[5]["acCoolingWarning"], true);
    assert!(f2_no_lease["priorityAlerts"].as_array().unwrap().len() >= 4);
    assert_no_forbidden_strings(&f2_no_lease, "renter_function_2_no_lease");

    // Case B: Lease uploaded on report.leaseReview -> cites exact red flags & cross-checks!
    rep["leaseReview"] = json!({
        "financialTerms": {
            "monthlyRent": 3600,
            "securityDeposit": 5400,
            "leaseTermMonths": 12,
            "autoRenewal": true,
            "moveOutNoticeDays": 60
        },
        "redFlags": [
            {
                "severity": "high",
                "category": "security_deposit",
                "title": "Security deposit exceeds CA AB 12 1-month cap",
                "detail": "Lease requires $5,400 (1.5x rent) vs CA 1.0x statutory limit.",
                "stateLawConflict": true,
                "citation": { "docName": "draft_lease.pdf", "page": 2, "quote": "Security Deposit: $5,400 due prior to move-in." }
            }
        ],
        "publicRecordCrossChecks": [
            {
                "code": "rent_control_mismatch",
                "status": "conflict",
                "severity": "high",
                "title": "Lease claims AB 1482 exemption on 1968 multi-unit apartment",
                "detail": "Public records show a 1968 multi-unit apartment likely covered by San Jose ARO and AB 1482.",
                "publicRecordEvidence": "yearBuilt=1968, propertyType=Apartment / Multi-Family",
                "citation": { "docName": "draft_lease.pdf", "page": 7, "quote": "Tenant acknowledges property is exempt from rent control." }
            },
            {
                "code": "flood_disclosure_check",
                "status": "clear",
                "severity": "info",
                "title": "Flood disclosure present",
                "detail": "No conflict.",
                "publicRecordEvidence": "Zone X",
                "citation": null
            }
        ],
        "negotiationQuestions": [
            "Reduce security deposit to $3,600 (1 month's rent) per CA Civil Code § 1950.5.",
            "Clarify statutory rent-control coverage for a 1968 multi-unit building."
        ]
    });

    let f2_with_lease = build_renter_lease_and_habitability_reader(
        "420-synth-rental-way",
        &rep["geo"],
        &rep["facts"],
        Some(&rep),
        None,
    );
    assert_eq!(f2_with_lease["hasUploadedLease"], true);
    assert_eq!(f2_with_lease["leaseStatus"], "analyzed");
    assert!(f2_with_lease["uploadPrompt"].is_null());
    assert_eq!(f2_with_lease["leaseSummary"]["highSeverityCount"], 1);
    assert_eq!(f2_with_lease["leaseSummary"]["stateLawConflictCount"], 1);
    assert_eq!(
        f2_with_lease["leaseSummary"]["redFlags"][0]["citation"]["page"],
        2
    );
    assert_eq!(
        f2_with_lease["leaseSummary"]["publicRecordCrossChecks"][0]["citation"]["docName"],
        "draft_lease.pdf"
    );
    // Clear cross-checks are excluded from priorityAlerts, while conflict cross-checks are included with `code` mapped to `category`.
    let alerts = f2_with_lease["priorityAlerts"].as_array().unwrap();
    assert!(alerts
        .iter()
        .any(|a| a["category"] == "rent_control_mismatch" && a["status"] == "conflict"));
    assert!(!alerts.iter().any(|a| a["category"] == "flood_disclosure_check"));
    assert_no_forbidden_strings(&f2_with_lease, "renter_function_2_with_lease");
}

#[test]
fn renter_function_3_tour_checklist_and_negotiation_builder_are_property_grounded() {
    let mut rep = build_synthetic_rental_report(
        "420-synth-rental-way",
        Some(3600.0),
        Some(3600.0),
        Some(3892.0),
        Some(5400.0),
        Some(3300.0),
        58.0,
        72.0,
        11_000.0,
    );
    rep["modules"]["buyerLivingIntel"] = json!({
        "data": {
            "mobile5gCoverage": {
                "carriers5g35x3Count": 2,
                "carriers": [
                    { "carrierName": "Carrier A", "nr35x3": { "covered": true, "inVehicleMobile": true } },
                    { "carrierName": "Carrier B", "nr35x3": { "covered": false, "inVehicleMobile": false } }
                ]
            },
            "timeOfDayNoise": {
                "nighttimeDb": 62.0,
                "railHornExposure": { "nearestRailM": 240.0, "inHornZone1000ft": true },
                "aviationCorridor": { "corridorRisk": "moderate_approach_corridor_watch", "distanceMiles": 4.2 }
            }
        }
    });
    rep["modules"]["hazards"]["data"]["flood"] = json!({ "zone": "AE", "sfha": true });

    let checklist = build_renter_tour_checklist(&rep["geo"], &rep["facts"], Some(&rep));
    let ids: Vec<&str> = checklist["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["id"].as_str())
        .collect();
    for expected_id in [
        "cell_and_broadband",
        "ac_cooling",
        "windows_and_noise",
        "nearby_construction",
        "pre_1975_plumbing",
        "pre_1978_lead_paint",
        "parking_ev_laundry",
        "rubs_fees_and_rent_control",
        "verify_landlord_standing",
        "verify_code_abatement",
        "flood_history_and_contents",
    ] {
        assert!(
            ids.contains(&expected_id),
            "expected property-grounded checklist item {expected_id} in {ids:?}"
        );
    }
    // Cell item cites weak carrier B!
    let cell_item = checklist["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "cell_and_broadband")
        .unwrap();
    assert!(cell_item["triggeredBy"].as_str().unwrap().contains("Carrier B"));
    assert_eq!(cell_item["reason"], cell_item["triggeredBy"]);

    // Initialize negotiation draft -> auto-proposes local comp median ($3,300 vs $3,600 asking).
    let mut draft = init_renter_negotiation_draft(
        "420-synth-rental-way",
        &rep["geo"],
        &rep["facts"],
        Some(&rep),
    );
    assert_eq!(draft.asking_rent_monthly, Some(3600));
    assert_eq!(draft.proposed_rent_monthly, Some(3300));
    assert_eq!(draft.lease_term_months, 12);

    // Apply user edits: 15-month lease, 1 month free concession, waive pet & parking fees, move-in date.
    apply_renter_negotiation_patch(
        &mut draft,
        &json!({
            "proposedRentMonthly": 3450,
            "leaseTermMonths": 15,
            "targetMoveInDate": "2026-12-15",
            "requestFreeMonths": 1.0,
            "requestWaivePetFee": true,
            "requestWaiveParkingFee": true,
            "requestIncludedUtilities": ["water", "trash"],
            "applicantStrengths": "780+ credit score, 3.8x verifiable income, quiet WFH tenant",
            "tone": "data_driven"
        }),
    );

    let pack = build_renter_tour_and_negotiation_pack(&draft, &rep["geo"], &rep["facts"], Some(&rep));
    assert_eq!(pack["function"], "renter_tour_negotiation");
    assert_eq!(pack["negotiation"]["isBindingLease"], false);
    assert_eq!(pack["negotiation"]["disclaimer"], RENTER_NEGOTIATION_DISCLAIMER);
    assert_eq!(pack["disclaimer"], RENTER_NEGOTIATION_DISCLAIMER);
    assert_eq!(pack["negotiationScript"], pack["negotiation"]["draftMessage"]["body"]);
    assert_eq!(pack["standingDisclaimer"], COPILOT_STANDING_DISCLAIMER);
    assert_eq!(pack["negotiation"]["daysOnMarket"], 26);

    // Net-effective rent math: $3,450 * (15 - 1) / 15 = $3,220.00/mo -> $380/mo savings vs $3,600 asking.
    let impact = &pack["negotiation"]["effectiveMonthlyImpact"];
    assert_eq!(impact["proposedNetEffectiveRentMonthly"], 3220.0);
    assert_eq!(impact["estimatedMonthlySavingsUsd"], 380.0);
    assert_eq!(impact["estimatedLeaseTermSavingsUsd"], 5700.0);

    let msg_body = pack["negotiation"]["draftMessage"]["body"].as_str().unwrap();
    assert!(msg_body.contains("$3,450/mo"));
    assert!(msg_body.contains("15 months"));
    assert!(msg_body.contains("2026-12-15"));
    assert!(msg_body.contains("1.00 month(s) free"));
    assert!(msg_body.contains("monthly pet fee/rent"));
    assert!(msg_body.contains("monthly parking fee"));
    assert!(msg_body.contains("26 days"));
    assert!(msg_body.contains("state statutory cap"));
    assert!(pack["negotiation"]["markdownSummary"]
        .as_str()
        .unwrap()
        .contains(RENTER_NEGOTIATION_DISCLAIMER));
    assert_no_forbidden_strings(&pack, "renter_function_3");
}

#[test]
fn renter_copilot_matches_live_module_schemas_for_ac_warning_distress_rail_5g_and_fiber() {
    // Regression test verifying exact live-module field names from renter_intel, title_legal_radar,
    // buyer_living_nuances, permits_condition, and buyer_diligence (zero hardcoded fallbacks).
    let rep = json!({
        "meta": { "slug": "900-synth-live-schema-ln" },
        "geo": {
            "displayAddress": "900 Synth Live Schema Ln, San Jose, CA 95112",
            "city": "San Jose",
            "state": "CA"
        },
        "facts": {
            "yearBuilt": 2005,
            "propertyType": "Condo",
            "cooling": "Central"
        },
        "modules": {
            "renterIntel": {
                "data": {
                    "habitabilityAndRisk": {
                        "acCoolingWarning": "High summer cooling load (~1,450 CDD65): confirm central A/C performance.",
                        "coolingDegreeDays": 650,
                        "openCodeViolationsCount": null,
                        "preForeclosureOrDistressFlag": false
                    }
                }
            },
            "titleLegalRadar": {
                "data": {
                    "foreclosureAndDistress": {
                        "isActivelyDistressed": true,
                        "distressStage": "notice_of_default"
                    }
                }
            },
            "permitsAndCondition": {
                "data": {
                    "codeEnforcement": {
                        "hasOpenViolation": true
                    }
                }
            },
            "buyerDiligence": {
                "data": {
                    "connectivity": {
                        "fiberConfirmedAddress": false
                    }
                }
            },
            "buyerLivingIntel": {
                "data": {
                    "mobile5gCoverage": {
                        "carriers5g35x3Count": 2,
                        "carriers": [
                            { "carrierName": "Verizon", "outdoor5gNr35x3": "verified_fcc_bdc_35_3_mbps" },
                            { "carrierName": "AT&T", "outdoor5gNr35x3": "not_reported_at_35_3_tier" },
                            { "carrierName": "T-Mobile", "outdoor5gNr35x3": "verified_fcc_bdc_35_3_mbps" }
                        ]
                    },
                    "timeOfDayNoise": {
                        "railHornExposure": {
                            "withinHornZone1000Ft": true,
                            "nearestRailM": 850.0
                        }
                    }
                }
            }
        }
    });

    let f2 = build_renter_lease_and_habitability_reader(
        "900-synth-live-schema-ln",
        &rep["geo"],
        &rep["facts"],
        Some(&rep),
        None,
    );
    let checks = f2["publicRecordChecks"].as_array().unwrap();
    // Title Legal Radar `isActivelyDistressed` triggers Priority 2 landlord_distress high alert!
    assert_eq!(checks[1]["id"], "landlord_distress");
    assert_eq!(checks[1]["severity"], "high");
    // permitsAndCondition `codeEnforcement.hasOpenViolation` triggers Priority 3!
    assert_eq!(checks[2]["id"], "code_enforcement");
    assert_eq!(checks[2]["severity"], "high");
    // String `acCoolingWarning` & `connectivity.fiberConfirmedAddress` recognized cleanly!
    assert_eq!(checks[5]["id"], "wfh_and_climate");
    assert_eq!(checks[5]["acCoolingWarning"], true);
    assert!(checks[5]["acCoolingWarningNote"]
        .as_str()
        .unwrap()
        .contains("High summer cooling load"));
    assert_eq!(checks[5]["hasFiber"], false);

    let checklist = build_renter_tour_checklist(&rep["geo"], &rep["facts"], Some(&rep));
    let items = checklist["items"].as_array().unwrap();
    // `outdoor5gNr35x3: "not_reported_at_35_3_tier"` flags AT&T cleanly!
    let cell = items.iter().find(|i| i["id"] == "cell_and_broadband").unwrap();
    assert_eq!(cell["triggered"], true);
    assert!(cell["triggeredBy"].as_str().unwrap().contains("AT&T"));
    // String `acCoolingWarning` triggers `ac_cooling` even when CDD < 800 & cooling == "Central"!
    let ac = items.iter().find(|i| i["id"] == "ac_cooling").unwrap();
    assert_eq!(ac["triggered"], true);
    assert!(ac["triggeredBy"]
        .as_str()
        .unwrap()
        .contains("High summer cooling load"));
    // `withinHornZone1000Ft: true` triggers `windows_and_noise` even when nearestRailM > 500!
    let noise = items.iter().find(|i| i["id"] == "windows_and_noise").unwrap();
    assert_eq!(noise["triggered"], true);
    assert!(noise["triggeredBy"].as_str().unwrap().contains("rail / horn"));
    // `isActivelyDistressed` triggers `verify_landlord_standing` even when renterIntel flag is false!
    assert!(items.iter().any(|i| i["id"] == "verify_landlord_standing"));
}
