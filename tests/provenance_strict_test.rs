// Strict Data Provenance Integration Tests:
// Verifies that roof age, reroof status, major system ages/CapEx, property features,
// insurance underwriting attributes, panel amperage, HOA inclusions, and well/septic status
// are ONLY displayed when backed by a concrete source (verified permit, explicit county/MLS
// record, or concrete disclosure), and otherwise explicitly emit `null` / `"Unknown"` rather
// than fabricating guesses from `yearBuilt`, lot size, or static defaults.

use open_estate::modules::buyer_diligence::build_buyer_diligence_and_hoa_deterministic;
use open_estate::modules::buyer_living_nuances::build_buyer_living_nuances_deterministic;
use open_estate::modules::ev_electrification::evaluate_panel_readiness;
use open_estate::modules::insurance::run_insurance_with_condition;
use open_estate::modules::insurance_quotes::build_insurance_quotes;
use open_estate::modules::property_features::build_property_features_and_tags;
use open_estate::property::permit_pipeline::{extract_roof_lifecycle, roof_intel_to_json};
use open_estate::property::{
    evaluate_condition_and_capex, score_property_condition_from_photos,
};
use serde_json::{json, Value};

#[test]
fn unsourced_roof_age_and_systems_remain_unknown_across_all_modules() {
    let geo = json!({
        "matched": true,
        "displayAddress": "1503 Synth Creek Rd, San Jose, CA 95125",
        "state": "CA",
        "county": "Santa Clara County",
        "countyFips": "06085",
        "city": "San Jose",
        "zip": "95125",
        "lat": 37.2910,
        "lon": -121.9010
    });
    // Deliberately sparse facts: known yearBuilt (1971) & sqft (1920), NO roof/HVAC/WH/panel
    // permits, NO roof material, NO foundation, NO propertyType, NO heating/cooling.
    let facts = json!({
        "address": "1503 Synth Creek Rd, San Jose, CA 95125",
        "yearBuilt": 1971,
        "sqft": 1920,
        "permits": []
    });

    // 1. Permit pipeline roof lifecycle
    let roof_intel = extract_roof_lifecycle(&[], Some(1971), None, None, 2026);
    assert_eq!(roof_intel.verification_status, "unknown");
    assert_eq!(roof_intel.effective_year, None);
    assert_eq!(roof_intel.effective_year_source, "unknown");
    assert_eq!(roof_intel.verified_reroof_year, None);
    assert!(!roof_intel.reroof_verified);
    let roof_json = roof_intel_to_json(&roof_intel);
    assert!(roof_json["effectiveYear"].is_null());
    assert!(roof_json["concreteSource"].is_null());
    assert!(roof_json["permitNumber"].is_null());

    // 2. Condition & 5-yr CapEx engine
    let cond = evaluate_condition_and_capex(&facts, &[], None, &geo, None);
    let roof = &cond["systems"]["roof"];
    assert_eq!(roof["verificationStatus"], json!("unknown"));
    assert_eq!(roof["effectiveYearSource"], json!("unknown"));
    assert!(roof["installedOrEffectiveYear"].is_null());
    assert!(roof["estimatedAgeYears"].is_null());
    assert!(roof["remainingUsefulLifeYears"].is_null());
    assert!(roof["expected5YrCapexUSD"].is_null());
    assert!(roof["typicalLifespanYears"].is_null());
    assert!(roof["replacementCostRangeUSD"].is_null());
    assert_eq!(roof["reroofVerified"], json!(false));

    for sys_key in ["hvac", "waterHeater", "electrical", "plumbing", "foundationDrainage"] {
        let sys = &cond["systems"][sys_key];
        assert!(
            sys["installedOrEffectiveYear"].is_null(),
            "{sys_key} must not fall back to yearBuilt: {sys}"
        );
        assert!(
            sys["estimatedAgeYears"].is_null(),
            "{sys_key} estimatedAgeYears must be null when unsourced: {sys}"
        );
        assert!(
            sys["remainingUsefulLifeYears"].is_null(),
            "{sys_key} remainingUsefulLifeYears must be null when unsourced: {sys}"
        );
        assert!(
            sys["expected5YrCapexUSD"].is_null(),
            "{sys_key} expected5YrCapexUSD must be null when unsourced: {sys}"
        );
        assert_eq!(
            sys["ageSource"],
            json!("unknown"),
            "{sys_key} ageSource must be unknown: {sys}"
        );
    }
    assert!(cond["capex5YrSummary"]["fiveYearExpectedUSD"].is_null());
    assert!(cond["capex5YrSummary"]["fiveYearLowUSD"].is_null());
    assert!(cond["capex5YrSummary"]["fiveYearHighUSD"].is_null());
    assert_eq!(cond["capex5YrSummary"]["verifiedSystemsCount"], json!(0));
    assert_eq!(cond["capex5YrSummary"]["unknownSystemsCount"], json!(6));
    assert_eq!(cond["unpermittedAreaScreen"]["evaluated"], json!(false));
    assert!(cond["unpermittedAreaScreen"]["potentialUnpermittedArea"].is_null());

    // Build-era inspection flags still work from known yearBuilt, but cripple-wall does NOT fire without foundation fact
    let era_ids: Vec<&str> = cond["eraHazardFlags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["id"].as_str())
        .collect();
    assert!(era_ids.contains(&"pre1978_fpe_zinsco_panel_risk"));
    assert!(
        !era_ids.contains(&"pre1980_cripple_wall_anchor_risk"),
        "missing foundation fact must not assume raised crawlspace"
    );

    // 3. Photo condition scorer with zero visual/remark/permit signals
    let photo_cond = score_property_condition_from_photos(&facts);
    assert_eq!(photo_cond["grade"], json!("Unknown"));
    assert!(photo_cond["conditionScore"].is_null());

    // 4. Insurance underwriting — never fabricates 21/26-yr roof age or composition_shingle default
    let ins = run_insurance_with_condition(&facts, &Value::Null, &Value::Null, &geo, Some(&cond), None);
    let ru = &ins.data["roofUnderwriting"];
    assert_eq!(ru["verificationStatus"], json!("unknown"));
    assert_eq!(ru["effectiveYearSource"], json!("unknown"));
    assert!(ru["estimatedAgeYears"].is_null());
    assert!(ru["effectiveYear"].is_null());
    assert!(ru["materialClass"].is_null());
    assert!(ru["exceedsCarrierAgeCutoff"].is_null());
    assert_eq!(ru["hasVerifiedReroofPermit"], json!(false));
    assert_eq!(ru["estimatedAgeFromYearBuilt"], json!(false));

    // 5. Insurance quotes — no hardcoded Single-family / Composition shingle / Raised Crawl space / ISO Class 3 defaults
    let report = json!({
        "meta": { "displayAddress": "1503 Synth Creek Rd, San Jose, CA 95125" },
        "geo": geo,
        "facts": facts,
        "condition": cond,
        "insurance": ins.data,
        "modules": {
            "condition": { "data": cond },
            "insurance": { "data": ins.data },
            "hazards": { "data": { "flood": { "sfha": false } } }
        },
        "hoaProfile": { "hasHoa": false }
    });
    let quotes = build_insurance_quotes(&report);
    let uw = &quotes["underwritingProfile"];
    assert!(uw["propertyType"].is_null());
    assert!(uw["roofMaterial"].is_null());
    assert!(uw["roofEstimatedAgeYears"].is_null());
    assert!(uw["foundation"].is_null());
    assert!(uw["heating"].is_null());
    assert!(uw["cooling"].is_null());
    assert!(uw["constructionFrame"].is_null());
    assert!(uw["fireProtectionClassEst"].is_null());
    let fact_sheet = uw["copyableFactSheet"].as_str().unwrap_or("");
    assert!(!fact_sheet.contains("Composition shingle"));
    assert!(!fact_sheet.contains("Raised / Crawl space"));
    assert!(!fact_sheet.contains("ISO Class 3"));

    // 6. Buyer living nuances roof cliff
    let living = build_buyer_living_nuances_deterministic(&report);
    let cliff = &living["insurabilityCliff"]["roofCliff"];
    assert!(cliff["estimatedRoofAgeYears"].is_null());
    assert_eq!(cliff["ageBasis"], json!("unknown"));
    assert_eq!(cliff["cliffStatus"], json!("unknown"));
    assert!(cliff["acvOnlyRisk"].is_null());

    // 7. EV electrification panel readiness — no yearBuilt-based amperage guessing
    let pr = evaluate_panel_readiness(Some(1971), None);
    assert_eq!(pr["status"], json!("unknown"));
    assert!(pr["estimatedPanelClass"].is_null());
    assert!(pr["panelUpgradeLikelyNeeded"].is_null());

    // 8. Property features — no fabricated No HOA, FEMA Zone X, 1-Car / Street, No Pool, or Standard Lot
    let pf = build_property_features_and_tags(&report);
    let tag_ids: Vec<&str> = pf["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["id"].as_str())
        .collect();
    assert!(!tag_ids.contains(&"no_hoa"), "missing hoaMonthly must not fabricate No HOA tag");
    assert!(
        !tag_ids.contains(&"outside_sfha_flood"),
        "missing flood.zone must not fabricate FEMA Zone X tag"
    );
    let all_items: Vec<&Value> = pf["categories"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["items"].as_array().unwrap())
        .collect();
    let badge_of = |id: &str| {
        all_items
            .iter()
            .find(|i| i["id"] == id)
            .and_then(|i| i["badge"].as_str())
            .unwrap_or("")
    };
    assert_eq!(badge_of("garage_rv"), "Unknown");
    assert_eq!(badge_of("pool_spa"), "Not Recorded");
    assert_eq!(badge_of("lot_character"), "Unknown");
    assert_eq!(badge_of("fire_wind_hardening"), "Unknown");
}

#[test]
fn verified_reroof_permit_and_solar_pv_exclusion_and_unfinaled_guard() {
    let geo = json!({
        "matched": true,
        "displayAddress": "1503 Synth Creek Rd, San Jose, CA 95125",
        "state": "CA",
        "county": "Santa Clara County",
        "countyFips": "06085",
        "city": "San Jose",
        "zip": "95125",
        "lat": 37.2910,
        "lon": -121.9010
    });

    // Case A: Solar PV permit + unfinaled issued reroof permit + unverified listing remark claiming "new roof 2024"
    // Must NOT mark reroof verified or fabricate effective roof age!
    let permits_unverified = vec![
        json!({
            "permitNumber": "SOL-2024-11",
            "type": "Roof Mounted PV",
            "description": "Roof Mounted Solar PV 6.4 kW (16 panels)",
            "status": "Finaled",
            "finalDate": "2024-05-01",
            "sourceName": "City Building Dept"
        }),
        json!({
            "permitNumber": "RRF-2025-88",
            "category": "reroof",
            "description": "Tear-off and reroof composition shingle",
            "status": "Permit Issued",
            "issueDate": "2025-09-10",
            "finalDate": null,
            "finaled": false,
            "sourceName": "City Building Dept"
        }),
    ];
    let facts_unverified = json!({
        "yearBuilt": 1971,
        "sqft": 1920,
        "roof": "Composition shingle",
        "remarks": "Seller says brand new roof 2024; needs new roof inspection; no fireplace; no hardwood; fire-hardening required.",
        "permits": permits_unverified
    });
    let cond_unv = evaluate_condition_and_capex(&facts_unverified, &permits_unverified, None, &geo, None);
    assert_eq!(cond_unv["systems"]["roof"]["reroofVerified"], json!(false));
    assert_eq!(cond_unv["systems"]["roof"]["issuedReroofYear"], json!(2025));
    assert!(cond_unv["systems"]["roof"]["installedOrEffectiveYear"].is_null());
    assert!(cond_unv["systems"]["roof"]["estimatedAgeYears"].is_null());
    assert_eq!(cond_unv["systems"]["roof"]["effectiveYearSource"], json!("unknown"));
    assert_eq!(cond_unv["systems"]["roof"]["verificationStatus"], json!("issued_unfinaled"));
    // No synthetic "Unverified Disclosure Claim" pseudo-permits injected
    let serialized_cond = serde_json::to_string(&cond_unv).unwrap();
    assert!(!serialized_cond.contains("Unverified Disclosure Claim"));

    // Negation guards in property_features
    let pf_neg = build_property_features_and_tags(&json!({
        "meta": { "displayAddress": "1503 Synth Creek Rd, San Jose, CA 95125" },
        "geo": geo,
        "facts": {
            "yearBuilt": 1971,
            "sqft": 1920,
            "remarks": "Needs new roof; no fireplace; no hardwood; Class-A roof required by insurer.",
            "permits": [
                { "number": "SOL-2024-11", "date": "2024-05-01", "status": "Finaled", "description": "Roof Mounted Solar PV 6.4 kW" },
                { "number": "EL-2022-05", "date": "2022-03-01", "status": "Finaled", "description": "Main panel upgrade" }
            ]
        }
    }));
    let neg_items: Vec<&Value> = pf_neg["categories"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["items"].as_array().unwrap())
        .collect();
    let status_of = |id: &str| {
        neg_items
            .iter()
            .find(|i| i["id"] == id)
            .and_then(|i| i["status"].as_str())
            .unwrap_or("")
    };
    assert_eq!(status_of("plumbing_sewer_roof"), "not_detected");
    assert_eq!(status_of("flooring_millwork"), "not_detected");
    assert_eq!(status_of("fire_wind_hardening"), "not_detected");
    assert_eq!(
        pf_neg["energyAndEquipmentSummary"]["has200AmpPanel"],
        json!(false),
        "generic panel upgrade permit without explicit 200A rating must not set has200AmpPanel=true"
    );

    // Case B: Concrete verified finaled reroof permit (2021) -> displayed with source attribution everywhere
    let permits_verified = vec![json!({
        "permitNumber": "RRF-2021-900",
        "category": "reroof",
        "description": "Tear-off and reroof Class-A composition shingle",
        "status": "Finaled",
        "finalDate": "2021-08-10",
        "finaled": true,
        "sourceName": "City of San Jose Building Permits",
        "sourceUrl": "https://permits.sanjoseca.gov/record/RRF-2021-900"
    })];
    let facts_verified = json!({
        "yearBuilt": 1971,
        "sqft": 1920,
        "roof": "Composition shingle",
        "permits": permits_verified
    });
    let cond_ver = evaluate_condition_and_capex(&facts_verified, &permits_verified, None, &geo, None);
    assert_eq!(cond_ver["systems"]["roof"]["reroofVerified"], json!(true));
    assert_eq!(cond_ver["systems"]["roof"]["verifiedReroofYear"], json!(2021));
    assert_eq!(cond_ver["systems"]["roof"]["installedOrEffectiveYear"], json!(2021));
    assert_eq!(cond_ver["systems"]["roof"]["effectiveYearSource"], json!("verified_reroof_permit"));
    assert_eq!(
        cond_ver["systems"]["roof"]["concreteSource"],
        json!("City of San Jose Building Permits · Permit #RRF-2021-900")
    );
    assert_eq!(
        cond_ver["systems"]["roof"]["concreteSourceUrl"],
        json!("https://permits.sanjoseca.gov/record/RRF-2021-900")
    );
    assert_eq!(cond_ver["systems"]["roof"]["permitNumber"], json!("RRF-2021-900"));
    assert!(cond_ver["systems"]["roof"]["estimatedAgeYears"].is_number());
    assert_eq!(cond_ver["capex5YrSummary"]["verifiedSystemsCount"], json!(1));
    assert!(cond_ver["capex5YrSummary"]["fiveYearExpectedUSD"].is_number());

    let ins_ver = run_insurance_with_condition(
        &facts_verified,
        &Value::Null,
        &Value::Null,
        &geo,
        Some(&cond_ver),
        None,
    );
    assert_eq!(ins_ver.data["roofUnderwriting"]["hasVerifiedReroofPermit"], json!(true));
    assert_eq!(ins_ver.data["roofUnderwriting"]["latestReroofPermitYear"], json!(2021));
    assert_eq!(ins_ver.data["roofUnderwriting"]["verificationStatus"], json!("verified_reroof"));
    assert_eq!(
        ins_ver.data["roofUnderwriting"]["effectiveYearSource"],
        json!("verified_reroof_permit")
    );
    assert!(ins_ver.data["roofUnderwriting"]["estimatedAgeYears"].is_number());
}

#[test]
fn buyer_diligence_omits_unsourced_property_type_and_hoa_inclusions() {
    let rep = json!({
        "meta": { "displayAddress": "400 Synth Condo Way, San Jose, CA 95112" },
        "geo": {
            "matched": true,
            "state": "CA",
            "county": "Santa Clara County",
            "countyFips": "06085",
            "city": "San Jose",
            "zip": "95112",
            "lat": 37.335,
            "lon": -121.889
        },
        "facts": {
            "sqft": 1200,
            "hoaMonthly": 520,
            "remarks": "Near municipal water park; trash pickup Tuesdays."
        },
        "modules": {}
    });
    let bundle = build_buyer_diligence_and_hoa_deterministic(&rep);
    assert!(
        bundle.hoa_profile["propertyType"].is_null(),
        "missing propertyType must serialize as null rather than Single-family"
    );
    let included = bundle
        .hoa_profile
        .pointer("/coverageBreakdown/utilitiesAndMaintenanceIncluded/included")
        .and_then(Value::as_array)
        .unwrap();
    assert!(
        included.is_empty(),
        "unsourced condo/HOA text must not fabricate HOA water/trash inclusions: {included:?}"
    );
}
