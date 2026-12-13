use open_estate::modules::renter_intel::{
    build_renter_intel_deterministic, RenterInputOverrides,
};
use open_estate::registry::tenant_laws::lookup_tenant_protections;
use open_estate::registry::us_geo::US_JURISDICTIONS;
use serde_json::{json, Value};

fn full_sample_ca_report() -> Value {
    json!({
        "meta": {
            "address": "450 Synthoak Ln, Campbell, CA 95008",
            "state": "CA",
            "city": "Campbell"
        },
        "geo": {
            "state": "CA",
            "city": "Campbell",
            "county": "Santa Clara",
            "countyFips": "06085",
            "displayAddress": "450 Synthoak Ln, Campbell, CA 95008"
        },
        "facts": {
            "sqft": 1650,
            "beds": 3,
            "baths": 2.0,
            "yearBuilt": 1972,
            "propertyType": "Multi-Family",
            "cooling": "None"
        },
        "modules": {
            "valuation": {
                "data": {
                    "monthlyRent": 3400,
                    "rentResearch": {
                        "liveResearchUsed": true,
                        "sourceLabel": "Local Rental Listings",
                        "wholeHomeMonthly": 3200,
                        "aduMonthly": 2100,
                        "roomMonthly": 1200,
                        "comps": [
                            { "title": "3BR near Oak", "monthlyRent": 3000, "kind": "home" },
                            { "title": "3BR Campbell", "monthlyRent": 3100, "kind": "home" },
                            { "title": "3BR Westgate", "monthlyRent": 3200, "kind": "home" },
                            { "title": "3BR Pruneyard", "monthlyRent": 3300, "kind": "home" },
                            { "title": "3BR Winchester", "monthlyRent": 3400, "kind": "home" }
                        ]
                    }
                }
            },
            "buyerDiligence": {
                "data": {
                    "ongoingCosts": {
                        "monthlyUtilities": {
                            "electricityUsd": 180,
                            "heatingGasUsd": 65,
                            "estimatedCdd": 1450,
                            "waterSewerTrashUsd": 130,
                            "waterSewerTrash": {
                                "waterMonthlyUsd": 55,
                                "sewerMonthlyUsd": 40,
                                "trashMonthlyUsd": 35
                            }
                        }
                    },
                    "connectivity": {
                        "fiberConfirmedAddress": true,
                        "verificationStatus": "fcc_bdc_live",
                        "fcc": {
                            "status": "live_verified",
                            "fiberAvailable": true,
                            "maxDownloadMbps": 1000
                        },
                        "broadbandCatalog": {
                            "fiberAvailable": true,
                            "maxDownloadMbps": 1000,
                            "estMonthlyInternetUsd": 70
                        }
                    }
                }
            },
            "buyerLivingIntel": {
                "data": {
                    "insurabilityCliff": {
                        "roofCliff": {
                            "cliffStatus": "immediate_non_renewal_or_acv_cliff"
                        },
                        "vintageSystems": {
                            "electrical": {
                                "documentedHazards": ["Documented Federal Pacific (Stab-Lok) breaker panel clue"]
                            },
                            "plumbing": {
                                "eraCheckTriggers": ["Built in 1972 (pre-1975): verify galvanized vs copper supply lines"]
                            }
                        }
                    },
                    "timeOfDayNoise": {
                        "nighttimeDb": 58,
                        "aviationCorridor": {
                            "corridorRisk": "moderate_approach_corridor_watch",
                            "timeWindowNote": "SJC sits 6.1 mi NE: check early-morning and late-evening arrival banks."
                        },
                        "railHornExposure": {
                            "withinHornZone1000Ft": true,
                            "fraHornRuleNote": "Rail line is 240 m away — inside 1,000 ft FRA grade-crossing horn zone."
                        },
                        "roadFreightCorridor": {
                            "nearestFreewayM": 320,
                            "nocturnalFreightNote": "Nocturnal Class-8 truck traffic elevates overnight noise."
                        },
                        "schoolCurbCongestion": {
                            "flaggedWithin250m": true
                        }
                    },
                    "futureChangeRadar": {
                        "available": true,
                        "withinQuarterMileCount": 1,
                        "withinHalfMileCount": 2,
                        "mappedProjects": [
                            { "name": "Hamilton Mixed-Use Infill", "category": "active_construction" },
                            { "name": "Bascom Transit Village", "category": "approved_planning_entitlement" }
                        ]
                    },
                    "mobile5gCoverage": {
                        "available": true,
                        "carriers": [
                            { "carrierName": "T-Mobile", "outdoor5gNr35x3": "verified_fcc_bdc_35_3_mbps" },
                            { "carrierName": "Verizon", "outdoor5gNr35x3": "verified_fcc_bdc_35_3_mbps" },
                            { "carrierName": "AT&T", "outdoor5gNr35x3": "unverified" },
                            { "carrierName": "Dish" }
                        ]
                    }
                }
            },
            "titleLegalRadar": {
                "data": {
                    "foreclosureAndDistress": {
                        "distressStage": "active_nod_or_nts",
                        "isActivelyDistressed": true,
                        "activeFiling": {
                            "filingType": "Notice of Default (NOD)",
                            "filingDate": "2026-01-15",
                            "auctionDate": "2026-06-10"
                        }
                    },
                    "litigationAndDockets": {
                        "codeEnforcement": {
                            "openCount": 2,
                            "closedCount": 1,
                            "cases": [
                                {
                                    "caseNumber": "CE-2026-041",
                                    "status": "Open",
                                    "description": "Substandard heating & water-heater venting defect"
                                },
                                {
                                    "caseNumber": "CE-2025-880",
                                    "status": "Closed",
                                    "description": "Overgrown weeds abated"
                                }
                            ]
                        }
                    }
                }
            },
            "permitsAndCondition": {
                "data": {
                    "codeEnforcement": {
                        "openCount": 2,
                        "hasOpenViolation": true,
                        "note": "2 open municipal code violations pending abatement"
                    },
                    "unpermittedAreaScreen": {
                        "potentialUnpermittedArea": true
                    },
                    "capex5YrSummary": {
                        "urgentInspectionSystems": ["HVAC", "Water Heater"]
                    }
                }
            },
            "hazards": {
                "data": {
                    "flood": {
                        "zone": "AE",
                        "sfha": true,
                        "risk": "high"
                    },
                    "nri": {
                        "topHazards": [
                            { "code": "ERQK", "score": 94.2 }
                        ]
                    },
                    "earthquake": {
                        "designMaps": { "pgaM": 0.72 }
                    }
                }
            }
        }
    })
}

#[test]
fn tenant_laws_covers_all_50_states_and_dc_plus_major_rent_control_programs() {
    for j in US_JURISDICTIONS.iter().filter(|j| !j.is_territory) {
        let profile = lookup_tenant_protections(j.abbr, "", Some(1988), Some("Apartment"));
        assert_eq!(profile.state, j.abbr);
        assert!(
            profile.deposit_return_days.is_some(),
            "missing deposit_return_days for {}",
            j.abbr
        );
        assert!(!profile.deposit_cap_note.is_empty());
        assert!(!profile.disclaimer.is_empty());
    }

    // CA AB 12 + AB 1482 (multifamily covered vs SFR conditional vs new-build exempt)
    let ca_mf = lookup_tenant_protections("CA", "Campbell", Some(1985), Some("Apartment"));
    assert_eq!(ca_mf.security_deposit_cap_months, Some(1.0));
    assert_eq!(ca_mf.deposit_return_days, Some(21));
    assert_eq!(ca_mf.entry_notice_hours, Some(24));
    assert_eq!(ca_mf.rent_control_applicable, Some(true));
    assert_eq!(ca_mf.rent_control_status, "likely_covered");
    assert_eq!(
        ca_mf.annual_cap_formula.as_deref(),
        Some("5% + local CPI (max 10%)")
    );
    assert_eq!(ca_mf.just_cause_eviction, Some(true));
    assert!(ca_mf.flood_disclosure_required);

    let ca_sfr = lookup_tenant_protections("California", "Campbell", Some(1975), Some("Single Family"));
    assert_eq!(ca_sfr.state, "CA");
    assert_eq!(ca_sfr.rent_control_applicable, None);
    assert_eq!(ca_sfr.rent_control_status, "conditional");
    assert!(ca_sfr.lead_paint_disclosure_required);

    let ca_new = lookup_tenant_protections("CA", "San Diego", Some(2023), Some("Apartment"));
    assert_eq!(ca_new.rent_control_applicable, Some(false));
    assert_eq!(ca_new.rent_control_status, "likely_exempt");

    // Local CA rent control overlays
    for (city, yr, expected_substr) in [
        ("San Francisco", 1965, "San Francisco Rent Ordinance"),
        ("Los Angeles", 1970, "Los Angeles Rent Stabilization"),
        ("Oakland", 1980, "Oakland Rent Adjustment"),
        ("Berkeley", 1975, "Berkeley Rent Stabilization"),
        ("San Jose", 1974, "San Jose Apartment Rent"),
        ("Santa Monica", 1968, "Santa Monica Rent Control"),
    ] {
        let p = lookup_tenant_protections("CA", city, Some(yr), Some("Apartment"));
        assert_eq!(p.rent_control_applicable, Some(true), "city {city}");
        assert_eq!(p.rent_control_status, "likely_covered", "city {city}");
        assert!(
            p.rent_control_program
                .as_deref()
                .unwrap_or("")
                .contains(expected_substr),
            "city {city} program mismatch: {:?}",
            p.rent_control_program
        );
    }

    // NYC Rent Stabilization (pre-1974 multifamily vs condo exempt)
    let nyc_rs = lookup_tenant_protections("NY", "Brooklyn", Some(1960), Some("Apartment"));
    assert_eq!(nyc_rs.security_deposit_cap_months, Some(1.0));
    assert_eq!(nyc_rs.deposit_return_days, Some(14));
    assert_eq!(nyc_rs.rent_control_applicable, Some(true));
    assert_eq!(nyc_rs.rent_control_status, "likely_covered");
    assert!(nyc_rs
        .rent_control_program
        .as_deref()
        .unwrap_or("")
        .contains("NYC Rent Stabilization"));
    assert!(nyc_rs.flood_disclosure_required);
    assert!(nyc_rs.lead_paint_disclosure_required);

    let nyc_condo = lookup_tenant_protections("NY", "Manhattan", Some(1960), Some("Condo"));
    assert_eq!(nyc_condo.rent_control_applicable, Some(false));
    assert_eq!(nyc_condo.rent_control_status, "likely_exempt");

    // OR SB 608 + Portland FAIR Ordinance
    let pdx = lookup_tenant_protections("OR", "Portland", Some(1995), Some("Single Family"));
    assert_eq!(pdx.security_deposit_cap_months, Some(1.0));
    assert_eq!(pdx.rent_control_applicable, Some(true));
    assert_eq!(pdx.rent_control_status, "likely_covered");
    assert_eq!(pdx.just_cause_eviction, Some(true));

    // DC, NJ, WA/Seattle, St. Paul MN, Montgomery County MD
    let dc = lookup_tenant_protections("DC", "Washington", Some(1968), Some("Apartment"));
    assert_eq!(dc.security_deposit_cap_months, Some(1.0));
    assert_eq!(dc.rent_control_applicable, Some(true));
    assert_eq!(dc.just_cause_eviction, Some(true));

    let nj = lookup_tenant_protections("NJ", "Hoboken", Some(1970), Some("Apartment"));
    assert_eq!(nj.security_deposit_cap_months, Some(1.5));
    assert_eq!(nj.rent_control_applicable, Some(true));
    assert_eq!(nj.just_cause_eviction, Some(true));
    assert!(nj.flood_disclosure_required);

    let sea = lookup_tenant_protections("WA", "Seattle", Some(2005), Some("Apartment"));
    assert_eq!(sea.security_deposit_cap_months, Some(1.0));
    assert_eq!(sea.entry_notice_hours, Some(48));
    assert_eq!(sea.just_cause_eviction, Some(true));

    let stp = lookup_tenant_protections("MN", "St. Paul", Some(1990), Some("Apartment"));
    assert_eq!(stp.rent_control_applicable, Some(true));
    assert!(stp
        .annual_cap_formula
        .as_deref()
        .unwrap_or("")
        .contains("3%"));

    let moco = lookup_tenant_protections("MD", "Bethesda", Some(1985), Some("Apartment"));
    assert_eq!(moco.security_deposit_cap_months, Some(1.0));
    assert_eq!(moco.rent_control_applicable, Some(true));
    assert!(moco
        .rent_control_program
        .as_deref()
        .unwrap_or("")
        .contains("Montgomery County"));

    // Non-rent-control states (TX, FL, IL)
    for st in ["TX", "FL", "IL"] {
        let p = lookup_tenant_protections(st, "", Some(1995), Some("Apartment"));
        assert_eq!(p.security_deposit_cap_months, None, "state {st}");
        assert_eq!(p.rent_control_applicable, Some(false), "state {st}");
        assert_eq!(p.rent_control_status, "none_statewide", "state {st}");
    }
}

#[test]
fn net_effective_rent_utility_inclusions_ho4_gaps_and_deposit_cap_violation() {
    let report = full_sample_ca_report();
    let overrides = RenterInputOverrides {
        mode: Some("rental".to_string()),
        asking_rent: Some(3600.0),
        deposit: Some(6000.0), // exceeds CA AB 12 1-month cap ($3,600)
        lease_months: Some(12),
        pet_rent: Some(50.0),
        parking_fee: Some(150.0),
        other_fees: Some(35.0),
        pet_deposit: Some(500.0),
        admin_app_fees: Some(100.0),
        last_month_required: Some(true),
        concession_months_free: Some(1.0), // 1 month free -> $3,300 net effective
        included_utilities: vec!["Water".to_string(), "Trash".to_string()],
        ..Default::default()
    };

    let out = build_renter_intel_deterministic(&report, Some(&overrides));
    let d = &out.data;
    assert_eq!(d["mode"], "rental");

    // Monthly Cost
    let mc = &d["monthlyCost"];
    assert_eq!(mc["askingRent"].as_f64(), Some(3600.0));
    assert_eq!(mc["netEffectiveRent"].as_f64(), Some(3300.0));
    // Utilities: 180 (elec) + 65 (gas) + 55 (water) + 40 (sewer) + 35 (trash) + 70 (internet) = 445
    assert_eq!(mc["modeledUtilitiesTotal"].as_f64(), Some(445.0));
    // Landlord includes water (55) + trash (35) = 90
    assert_eq!(mc["landlordIncludedUtilitiesSavings"].as_f64(), Some(90.0));
    assert_eq!(mc["tenantPaidUtilitiesTotal"].as_f64(), Some(355.0));
    assert_eq!(mc["recurringFeesTotal"].as_f64(), Some(235.0));
    // CA HO-4 benchmark = $21
    assert_eq!(mc["ho4InsuranceMonthly"].as_f64(), Some(21.0));
    assert_eq!(mc["ho4IsBenchmark"].as_bool(), Some(true));
    // True all-in = 3300 + 355 + 235 + 21 = 3911
    assert_eq!(mc["trueAllInMonthly"].as_f64(), Some(3911.0));

    // HO-4 Flood + Earthquake personal property gap warnings both triggered
    let gap_warnings = mc["ho4GapWarnings"].as_array().expect("ho4GapWarnings array");
    assert!(
        gap_warnings.iter().any(|w| w.as_str().unwrap_or("").contains("Flood Exclusion Gap")),
        "expected flood gap warning: {gap_warnings:?}"
    );
    assert!(
        gap_warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("Earthquake Exclusion Gap")),
        "expected earthquake gap warning: {gap_warnings:?}"
    );

    // Move-In Cash & CA AB 12 deposit cap violation
    let mic = &d["moveInCash"];
    assert_eq!(mic["firstMonth"].as_f64(), Some(3600.0));
    assert_eq!(mic["securityDeposit"].as_f64(), Some(6000.0));
    assert_eq!(mic["depositCapMaxUsd"].as_f64(), Some(3600.0));
    assert_eq!(mic["depositExceedsStateCap"].as_bool(), Some(true));
    assert_eq!(mic["depositCapExcessUsd"].as_f64(), Some(2400.0));
    assert!(mic["depositCapWarning"].as_str().is_some());
    assert_eq!(mic["lastMonth"].as_f64(), Some(3600.0));
    assert_eq!(mic["petDeposit"].as_f64(), Some(500.0));
    assert_eq!(mic["adminAppFees"].as_f64(), Some(100.0));
    // Total move-in cash = 3600 + 6000 + 3600 + 500 + 100 = 13800
    assert_eq!(mic["estimatedTotalMoveInCash"].as_f64(), Some(13800.0));

    // Unchecking utilities on interactive recalc resets savings cleanly
    let mut cleared = overrides.clone();
    cleared.included_utilities = Vec::new();
    let out_cleared = build_renter_intel_deterministic(&report, Some(&cleared));
    assert_eq!(
        out_cleared.data["monthlyCost"]["landlordIncludedUtilitiesSavings"].as_f64(),
        Some(0.0)
    );
    assert_eq!(
        out_cleared.data["monthlyCost"]["tenantPaidUtilitiesTotal"].as_f64(),
        Some(445.0)
    );
    assert_eq!(
        out_cleared.data["monthlyCost"]["trueAllInMonthly"].as_f64(),
        Some(4001.0)
    );
}

#[test]
fn fair_rent_verdicts_and_scam_risk_detection() {
    let report = full_sample_ca_report();

    // Suspiciously low: $1,900 vs median $3,200 (-40.6%) with 5 comps -> scamRiskFlag = true
    let low_ov = RenterInputOverrides {
        asking_rent: Some(1900.0),
        ..Default::default()
    };
    let out_scam = build_renter_intel_deterministic(&report, Some(&low_ov));
    let fr = &out_scam.data["fairRent"];
    assert_eq!(fr["compMedianMonthly"].as_f64(), Some(3200.0));
    assert_eq!(fr["compP25Monthly"].as_f64(), Some(3100.0));
    assert_eq!(fr["compP75Monthly"].as_f64(), Some(3300.0));
    assert_eq!(fr["compCount"].as_u64(), Some(5));
    assert_eq!(fr["bucketKind"].as_str(), Some("whole_home"));
    assert_eq!(fr["verdict"].as_str(), Some("suspiciously_low"));
    assert_eq!(fr["scamRiskFlag"].as_bool(), Some(true));
    assert!(fr["scamRiskReason"].as_str().unwrap_or("").contains("below"));

    // Fair rent: $3,250 (+1.6%)
    let fair_ov = RenterInputOverrides {
        asking_rent: Some(3250.0),
        ..Default::default()
    };
    let out_fair = build_renter_intel_deterministic(&report, Some(&fair_ov));
    assert_eq!(out_fair.data["fairRent"]["verdict"].as_str(), Some("fair"));
    assert_eq!(out_fair.data["fairRent"]["scamRiskFlag"].as_bool(), Some(false));

    // Above market: $3,850 (+20.3%)
    let high_ov = RenterInputOverrides {
        asking_rent: Some(3850.0),
        ..Default::default()
    };
    let out_high = build_renter_intel_deterministic(&report, Some(&high_ov));
    assert_eq!(
        out_high.data["fairRent"]["verdict"].as_str(),
        Some("above_market")
    );

    // Fewer than 3 comps must NOT raise scamRiskFlag even if >35% below median
    let mut two_comp_report = report.clone();
    two_comp_report["modules"]["valuation"]["data"]["rentResearch"]["comps"] = json!([
        { "title": "Comp A", "monthlyRent": 3000, "kind": "home" },
        { "title": "Comp B", "monthlyRent": 3400, "kind": "home" }
    ]);
    let out_two = build_renter_intel_deterministic(&two_comp_report, Some(&low_ov));
    assert_eq!(out_two.data["fairRent"]["compCount"].as_u64(), Some(2));
    assert_eq!(out_two.data["fairRent"]["scamRiskFlag"].as_bool(), Some(false));
    assert_eq!(
        out_two.data["fairRent"]["verdict"].as_str(),
        Some("below_market")
    );
}

#[test]
fn habitability_foreclosure_code_enforcement_noise_construction_and_wfh() {
    let report = full_sample_ca_report();
    let out = build_renter_intel_deterministic(&report, None);
    let hab = &out.data["habitabilityAndRisk"];

    assert_eq!(hab["openCodeViolationsCount"].as_i64(), Some(2));
    let ce_flags = hab["codeEnforcementFlags"].as_array().unwrap();
    assert!(
        ce_flags.iter().any(|f| f.as_str().unwrap_or("").contains("CE-2026-041")),
        "expected open case CE-2026-041 in {ce_flags:?}"
    );
    assert!(
        ce_flags
            .iter()
            .any(|f| f.as_str().unwrap_or("").contains("unpermitted")),
        "expected unpermitted area flag in {ce_flags:?}"
    );

    assert_eq!(hab["preForeclosureOrDistressFlag"].as_bool(), Some(true));
    let distress = hab["distressSignals"].as_array().unwrap();
    assert!(
        distress
            .iter()
            .any(|s| s.as_str().unwrap_or("").contains("Notice of Default")),
        "expected NOD distress signal in {distress:?}"
    );

    assert_eq!(hab["leadPaintPre1978"].as_bool(), Some(true));
    assert!(!hab["agingSystemsFlags"].as_array().unwrap().is_empty());
    assert_eq!(hab["coolingDegreeDays"].as_i64(), Some(1450));
    assert!(hab["acCoolingWarning"]
        .as_str()
        .unwrap_or("")
        .contains("NO air conditioning"));

    assert_eq!(hab["nighttimeNoiseDb"].as_f64(), Some(58.0));
    assert!(hab["noiseAlerts"].as_array().unwrap().len() >= 3);
    assert_eq!(hab["nearbyConstructionCount"].as_u64(), Some(2));
    assert!(hab["constructionSummary"]
        .as_str()
        .unwrap_or("")
        .contains("Hamilton Mixed-Use Infill"));

    let wfh = &hab["wfhInternetSummary"];
    assert_eq!(wfh["hasFiber"].as_bool(), Some(true));
    assert_eq!(wfh["maxDownloadMbps"].as_i64(), Some(1000));
    let carriers: Vec<&str> = wfh["carriers5g"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(carriers, vec!["T-Mobile", "Verizon"]);
}

#[test]
fn multi_unit_parcel_guard_protects_unit_honesty_without_false_positives() {
    // 1. Apt 4B inside a 60-unit apartment building parcel -> guard triggers and suppresses building-scale utilities
    let apt_report = json!({
        "meta": { "address": "123 Synthmain St Apt 4B, San Francisco, CA 94105" },
        "geo": { "state": "CA", "city": "San Francisco", "displayAddress": "123 Synthmain St Apt 4B, San Francisco, CA 94105" },
        "facts": {
            "units": 60,
            "sqft": 54000,
            "yearBuilt": 1968,
            "propertyType": "Apartment"
        },
        "modules": {
            "buyerDiligence": {
                "data": {
                    "ongoingCosts": {
                        "monthlyUtilities": {
                            "electricityUsd": 8500,
                            "heatingGasUsd": 2200
                        }
                    }
                }
            }
        }
    });
    let out = build_renter_intel_deterministic(&apt_report, None);
    let guard = &out.data["multiUnitGuard"];
    assert_eq!(guard["hasUnitDesignator"].as_bool(), Some(true));
    assert_eq!(guard["unitLabel"].as_str(), Some("Apt 4B"));
    assert_eq!(guard["isMultiUnitBuildingParcel"].as_bool(), Some(true));
    assert!(guard["warning"].as_str().unwrap_or("").contains("Apt 4B"));
    // Must NOT attribute $8,500/mo whole-building electricity bill to Apt 4B
    assert!(out.data["monthlyCost"]["modeledUtilitiesTotal"].is_null());

    // 2. Florida address ("FL 33139") must NOT falsely match a unit designator
    let fl_sfr = json!({
        "meta": { "address": "123 Synthocean Dr, Miami, FL 33139" },
        "geo": { "state": "FL", "city": "Miami", "displayAddress": "123 Synthocean Dr, Miami, FL 33139" },
        "facts": { "sqft": 2400, "yearBuilt": 2005, "propertyType": "Single Family" }
    });
    let out_fl = build_renter_intel_deterministic(&fl_sfr, None);
    assert_eq!(
        out_fl.data["multiUnitGuard"]["hasUnitDesignator"].as_bool(),
        Some(false)
    );
    assert_eq!(
        out_fl.data["multiUnitGuard"]["isMultiUnitBuildingParcel"].as_bool(),
        Some(false)
    );

    // 3. Individual condo APN with Unit 2 (1,050 sq ft) -> hasUnitDesignator = true, NOT a whole-building parcel
    let condo = json!({
        "meta": { "address": "742 Synthelm St Unit 2, Austin, TX 78701" },
        "geo": { "state": "TX", "city": "Austin", "displayAddress": "742 Synthelm St Unit 2, Austin, TX 78701" },
        "facts": { "sqft": 1050, "yearBuilt": 2016, "propertyType": "Condo" }
    });
    let out_condo = build_renter_intel_deterministic(&condo, None);
    assert_eq!(
        out_condo.data["multiUnitGuard"]["hasUnitDesignator"].as_bool(),
        Some(true)
    );
    assert_eq!(
        out_condo.data["multiUnitGuard"]["isMultiUnitBuildingParcel"].as_bool(),
        Some(false)
    );
    assert!(out_condo.data["multiUnitGuard"]["warning"].is_null());
}

#[test]
fn data_honesty_never_fabricates_missing_rent_fees_or_forbidden_strings() {
    // Report has valuation.monthlyRent = 3400, but NO askingRent override -> askingRent MUST stay null!
    let report = full_sample_ca_report();
    let out = build_renter_intel_deterministic(&report, None);
    assert_eq!(out.data["mode"].as_str(), Some("standard"));
    assert!(out.data["monthlyCost"]["askingRent"].is_null());
    assert!(out.data["monthlyCost"]["netEffectiveRent"].is_null());
    assert!(out.data["monthlyCost"]["trueAllInMonthly"].is_null());
    assert!(out.data["moveInCash"]["firstMonth"].is_null());
    assert!(out.data["moveInCash"]["securityDeposit"].is_null());
    assert!(out.data["moveInCash"]["estimatedTotalMoveInCash"].is_null());
    assert_eq!(
        out.data["fairRent"]["verdict"].as_str(),
        Some("insufficient_data")
    );

    // Completely empty report degrades cleanly without panics or invented data
    let empty = json!({});
    let out_empty = build_renter_intel_deterministic(&empty, None);
    assert_eq!(out_empty.data["mode"].as_str(), Some("standard"));
    assert!(out_empty.data["monthlyCost"]["askingRent"].is_null());
    assert!(out_empty.data["monthlyCost"]["trueAllInMonthly"].is_null());
    assert!(out_empty.data["monthlyCost"]["modeledUtilitiesTotal"].is_null());
    assert!(out_empty.data["fairRent"]["compMedianMonthly"].is_null());
    assert!(out_empty.data["habitabilityAndRisk"]["wfhInternetSummary"]["hasFiber"].is_null());
    assert_eq!(
        out_empty.data["habitabilityAndRisk"]["wfhInternetSummary"]["carriers5g"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );

    // Zero forbidden internal strings or retired brands
    let serialized = serde_json::to_string(&out.data).unwrap().to_ascii_lowercase();
    let retired = concat!("home", "lens");
    for forbidden in [
        "gpt-4",
        "gpt-5",
        "claude-",
        "fable-",
        "fallbackused",
        "aimodel",
        "deterministic-fallback",
        retired,
    ] {
        assert!(
            !serialized.contains(forbidden),
            "forbidden token `{forbidden}` leaked into renterIntel output"
        );
    }
}
