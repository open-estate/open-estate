//! 50-state + DC residential landlord-tenant statutory baseline registry (`tenant_laws`).
//!
//! Provides deterministic, zero-network statutory reference profiles for security deposit caps,
//! deposit return deadlines, non-emergency landlord entry notice, late-fee limits, state/local
//! rent stabilization & just-cause eviction programs, statutory flood disclosures, and federal
//! pre-1978 lead-based paint disclosure requirements.
//!
//! Informational reference only — not legal advice. Local municipal ordinances, HOA rules, and
//! statutory exemptions (e.g., owner-occupied small multifamily or corporate ownership) must be
//! verified against current statutes and qualified legal counsel.

use crate::registry::us_geo::normalize_us_state_abbr;
use chrono::Datelike;
use serde::{Deserialize, Serialize};

pub const TENANT_LAWS_DISCLAIMER: &str = "General statutory summary for informational planning only — NOT legal advice. Municipal ordinances, exemptions (such as small-landlord, owner-occupied, or new-construction carve-outs), and recent statutory amendments may alter coverage; verify current rules with local housing agencies or a licensed landlord-tenant attorney.";

/// Deterministic tenant protection and statutory baseline profile for a US jurisdiction.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TenantProtectionProfile {
    pub state: String,
    pub city: String,
    pub security_deposit_cap_months: Option<f64>,
    pub deposit_cap_note: String,
    pub deposit_return_days: Option<u16>,
    pub entry_notice_hours: Option<u16>,
    pub late_fee_limit_note: Option<String>,
    pub rent_control_applicable: Option<bool>,
    pub rent_control_status: String,
    pub rent_control_program: Option<String>,
    pub annual_cap_formula: Option<String>,
    pub just_cause_eviction: Option<bool>,
    pub flood_disclosure_required: bool,
    pub lead_paint_disclosure_required: bool,
    pub notes: Vec<String>,
    pub disclaimer: String,
}

#[derive(Debug, Clone, Copy)]
struct StateBaseline {
    deposit_cap_months: Option<f64>,
    deposit_cap_note: &'static str,
    deposit_return_days: Option<u16>,
    entry_notice_hours: Option<u16>,
    late_fee_limit_note: Option<&'static str>,
    flood_disclosure_required: bool,
    flood_disclosure_note: Option<&'static str>,
    statewide_just_cause: bool,
    extra_note: Option<&'static str>,
}

fn state_baseline(state_abbr: &str) -> Option<StateBaseline> {
    Some(match state_abbr {
        "AL" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent (excludes pet, utility, or special-risk deposits; Ala. Code § 35-9A-201).",
            deposit_return_days: Some(60),
            entry_notice_hours: Some(48),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "AK" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent when monthly rent is $2,000 or less (additional 1 month allowed for pets; AS § 34.03.070).",
            deposit_return_days: Some(14),
            entry_notice_hours: Some(24),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Deposit return deadline extends from 14 to 30 days if deductions are claimed or proper move-out notice is not given."),
        },
        "AZ" => StateBaseline {
            deposit_cap_months: Some(1.5),
            deposit_cap_note: "1.5 months' rent unless tenant voluntarily agrees in writing to pay more (A.R.S. § 33-1321).",
            deposit_return_days: Some(14),
            entry_notice_hours: Some(48),
            late_fee_limit_note: Some("No fixed statewide percentage cap for standard residential leases; late fee must be reasonable and written in the lease."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Arizona's 14-day deposit return window counts business days."),
        },
        "AR" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent for landlords owning 6+ residential units or using a management agent (Ark. Code § 18-16-304).",
            deposit_return_days: Some(60),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "CA" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent general cap under CA AB 12 (Civ. Code § 1950.5, eff. July 1, 2024); small-landlord exception allows up to 2 months only if landlord is a natural person (or LLC of natural persons) owning <=2 properties totaling <=4 rental units (and tenant is not an active-duty service member).",
            deposit_return_days: Some(21),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Must reflect a reasonable estimate of actual administrative damages caused by late payment (Civ. Code § 1671); punitive flat penalties are generally unenforceable."),
            flood_disclosure_required: true,
            flood_disclosure_note: Some("California (Gov. Code § 8589.45) requires written landlord disclosure if the property is in a special flood hazard area or area of potential flooding."),
            statewide_just_cause: false,
            extra_note: Some("California requires 48 hours written notice for initial pre-move-out inspection and itemized receipts for deposit deductions over $125."),
        },
        "CO" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent cap (C.R.S. § 38-12-102.5); refundable pet deposit separately capped at $300 and pet rent at $35/mo or 1.5% of rent.",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: Some("Greater of $50 or 5% of past-due rent, only after a mandatory 7-day grace period (C.R.S. § 38-12-105)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: true,
            extra_note: Some("Colorado enacted For-Cause Eviction protections (HB 24-1098) for residential tenants after 12 months of occupancy; deposit return may extend to 60 days if expressly stated in the lease."),
        },
        "CT" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent (capped at 1 month's rent for tenants aged 62 or older; Conn. Gen. Stat. § 47a-21).",
            deposit_return_days: Some(21),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Lesser of $5/day (max $50), 5% of delinquent rent, or 5% of tenant's share of subsidized rent, after mandatory 9-day grace period (Conn. Gen. Stat. § 47a-4 / 47a-15a)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Tenants aged 62+ or with qualifying disabilities in 5+ unit buildings have statutory good-cause eviction protections in Connecticut."),
        },
        "DE" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent for unfurnished leases of 1 year or more; separate pet deposit up to 1 month's rent permitted (25 Del. C. § 5514).",
            deposit_return_days: Some(20),
            entry_notice_hours: Some(48),
            late_fee_limit_note: Some("Max 5% of monthly rent after a mandatory 5-day grace period (25 Del. C. § 5501(d))."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "DC" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent (14 DCMR § 308.2); must be held in an interest-bearing escrow account.",
            deposit_return_days: Some(45),
            entry_notice_hours: Some(48),
            late_fee_limit_note: Some("Max 5% of monthly rent after a mandatory 5-day grace period (D.C. Code § 42-3505.31)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: true,
            extra_note: Some("Washington, DC provides broad just-cause eviction protections across residential leases (D.C. Code § 42-3505.01)."),
        },
        "FL" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Fla. Stat. § 83.49); landlord must give 30-day written notice of depository account.",
            deposit_return_days: Some(15),
            entry_notice_hours: Some(24),
            late_fee_limit_note: None,
            flood_disclosure_required: true,
            flood_disclosure_note: Some("Florida (Fla. Stat. § 83.512 / SB 948) requires written flood disclosure for residential leases of 1 year or longer."),
            statewide_just_cause: false,
            extra_note: Some("Florida requires deposit return within 15 days if no deductions are claimed, or certified-mail notice of deductions within 30 days."),
        },
        "GA" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent under Georgia Safe at Home Act (HB 404 / O.C.G.A. § 44-7-30.1, eff. July 1, 2024).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: true,
            flood_disclosure_note: Some("Georgia (O.C.G.A. § 44-7-20) requires written landlord disclosure if living space flooded 3 or more times in the preceding 5 years."),
            statewide_just_cause: false,
            extra_note: None,
        },
        "HI" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent, plus up to 1 additional month solely for a pet deposit if pets are allowed (HRS § 521-44).",
            deposit_return_days: Some(14),
            entry_notice_hours: Some(48),
            late_fee_limit_note: Some("Max 8% of monthly rent due (HRS § 521-21(f))."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "ID" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Idaho Code § 6-321).",
            deposit_return_days: Some(21),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Deposit return is 21 days by default, extendable to 30 days if specified in the lease."),
        },
        "IL" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Chicago RLTO and Cook County RTLO impose strict escrow, receipt, and interest requirements).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("For buildings with 5+ units, 765 ILCS 710/1 requires itemized deductions within 30 days and full refund within 45 days; Chicago/Cook County ordinances require 48-hour entry notice and cap late fees."),
        },
        "IN" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Ind. Code § 32-31-3).",
            deposit_return_days: Some(45),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: true,
            flood_disclosure_note: Some("Indiana (Ind. Code § 32-31-1-21) requires written flood-plain disclosure when the lowest floor lies below the 100-year flood elevation."),
            statewide_just_cause: false,
            extra_note: Some("Indiana requires reasonable advance notice prior to non-emergency landlord entry (Ind. Code § 32-31-5-6)."),
        },
        "IA" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent (Iowa Code § 562A.12).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Max $12/day ($60/mo) when rent <= $700/mo, or $20/day ($100/mo) when rent > $700/mo (Iowa Code § 562A.9)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "KS" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent unfurnished (1.5 months furnished), plus up to 0.5 month for pets (K.S.A. § 58-2550).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Reasonable notice is required for non-emergency entry; deposit return due within 14 days of determining deductions and no later than 30 days after termination."),
        },
        "KY" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (URLTA counties require separate depository account and move-in inspection list; KRS § 383.580).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(48),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("48-hour entry notice and 30–60 day deposit accounting rules apply in Kentucky URLTA jurisdictions (including Louisville/Jefferson and Lexington/Fayette)."),
        },
        "LA" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (La. R.S. § 9:3251).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "ME" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent (14 M.R.S. § 6032).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Max 4% of monthly rent after a mandatory 15-day grace period (14 M.R.S. § 6028)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Deposit return is 30 days for written leases and 21 days for tenancies at will; Portland, ME also enforces a local rent-control ordinance."),
        },
        "MD" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent under Maryland Renters' Rights & Stabilization Act (Md. Code Real Prop. § 8-203, eff. Oct 1, 2024; 2-month exception limited to qualifying utility-assistance scenarios).",
            deposit_return_days: Some(45),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Max 5% of monthly rent due (Md. Code Real Prop. § 8-208(d)(3))."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Maryland requires statutory interest on deposits over $50 held at least 6 months."),
        },
        "MA" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent (M.G.L. c. 186 § 15B); landlord may separately collect first month, last month, and lock/key cost, and must deposit security funds in a separate MA interest-bearing account.",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("No late fee or interest may be charged until rent is at least 30 days past due (M.G.L. c. 186 § 15B(1)(c))."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "MI" => StateBaseline {
            deposit_cap_months: Some(1.5),
            deposit_cap_note: "1.5 months' rent (MCL § 554.602).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "MN" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Minn. Stat. § 504B.178); deposits must earn 1% simple annual interest.",
            deposit_return_days: Some(21),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Max 8% of overdue rent payment (Minn. Stat. § 504B.177)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "MS" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Miss. Code § 89-8-21).",
            deposit_return_days: Some(45),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "MO" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent (Mo. Rev. Stat. § 535.300).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "MT" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Mont. Code § 70-25-201).",
            deposit_return_days: Some(10),
            entry_notice_hours: Some(24),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Deposit return is 10 days if no deductions are claimed, or 30 days with an itemized deduction statement."),
        },
        "NE" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent, plus up to 0.25 month's rent pet deposit if pets are permitted (Neb. Rev. Stat. § 76-1416).",
            deposit_return_days: Some(14),
            entry_notice_hours: Some(24),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "NV" => StateBaseline {
            deposit_cap_months: Some(3.0),
            deposit_cap_note: "3 months' rent (NRS § 118A.242).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Max 5% of periodic rent; for longer than week-to-week tenancies, cannot be charged until 3 days past due (NRS § 118A.210)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "NH" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent or $100, whichever is greater (RSA § 540-A:6).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: true,
            extra_note: Some("New Hampshire requires good cause to terminate most non-exempt residential tenancies (RSA § 540:2) and adequate notice before landlord entry."),
        },
        "NJ" => StateBaseline {
            deposit_cap_months: Some(1.5),
            deposit_cap_note: "1.5 months' rent (N.J.S.A. § 46:8-21.2); annual deposit increase capped at 10% of existing deposit.",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Must be reasonable and written in lease; mandatory 5-business-day grace period for qualifying senior citizens / Social Security recipients (N.J.S.A. § 2A:42-6.1)."),
            flood_disclosure_required: true,
            flood_disclosure_note: Some("New Jersey (N.J.S.A. § 46:8-50) mandates a written NJ Flood Risk Notice in every residential lease."),
            statewide_just_cause: true,
            extra_note: Some("New Jersey's Anti-Eviction Act (N.J.S.A. § 2A:18-61.1) provides statewide good-cause eviction protections for most non-owner-occupied residential rentals."),
        },
        "NM" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent for leases under 1 year; leases of 1 year or more have no statutory cap provided landlord pays annual interest (NMSA § 47-8-18).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Max 10% of total monthly rent (NMSA § 47-8-15(D))."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "NY" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent statewide under NY Housing Stability and Tenant Protection Act (GOL § 7-108).",
            deposit_return_days: Some(14),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Lesser of $50 or 5% of monthly rent, only after a mandatory 5-day grace period (NY RPL § 238-a)."),
            flood_disclosure_required: true,
            flood_disclosure_note: Some("New York (NY RPL § 231-b) requires a written flood history and FEMA flood-zone disclosure in every residential lease."),
            statewide_just_cause: false,
            extra_note: Some("NY RPL § 226-c requires 30, 60, or 90 days advance written notice (based on tenancy length) for rent increases >= 5% or non-renewal; application/screening fees are capped at $20."),
        },
        "NC" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent for leases longer than month-to-month (1.5 months for month-to-month; 2 weeks for week-to-week; N.C.G.S. § 42-51).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: Some("Greater of $15 or 5% of monthly rent, only after a mandatory 5-day grace period (N.C.G.S. § 42-46)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Deposit return is 30 days (extendable to 60 days if an interim accounting is sent within 30 days)."),
        },
        "ND" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent general cap (up to 2 months in limited prior-judgment/felony cases; separate pet deposit up to $2,500 or 2 months' rent; N.D.C.C. § 47-16-07.1).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "OH" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (deposits exceeding 1 month's rent held > 6 months earn 5% annual interest on the excess; ORC § 5321.16).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "OK" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (41 O.S. § 115).",
            deposit_return_days: Some(45),
            entry_notice_hours: Some(24),
            late_fee_limit_note: None,
            flood_disclosure_required: true,
            flood_disclosure_note: Some("Oklahoma (41 O.S. § 113a) requires written disclosure if the landlord knows the premises flooded within the past 5 years."),
            statewide_just_cause: false,
            extra_note: None,
        },
        "OR" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (ORS § 90.300; City of Portland FAIR Ordinance caps deposits locally).",
            deposit_return_days: Some(31),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Reasonable flat fee or max 5% of periodic rent per 5-day period, only after a mandatory 4-day grace period (ORS § 90.260)."),
            flood_disclosure_required: true,
            flood_disclosure_note: Some("Oregon (ORS § 90.228) requires written disclosure if the dwelling unit lies within a 100-year flood plain."),
            statewide_just_cause: true,
            extra_note: Some("Oregon SB 608 establishes statewide for-cause termination requirements after the first year of occupancy."),
        },
        "PA" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent during Year 1; capped at 1 month's rent in Year 2 and thereafter (68 P.S. § 250.511a).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "RI" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent (R.I.G.L. § 34-18-19; additional 1-month furniture deposit permitted if furnished with >= $5,000 replacement value).",
            deposit_return_days: Some(20),
            entry_notice_hours: Some(48),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "SC" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (S.C. Code § 27-40-410).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "SD" => StateBaseline {
            deposit_cap_months: Some(1.0),
            deposit_cap_note: "1 month's rent unless special conditions pose a danger to maintenance of the premises (SDCL § 43-32-6.1).",
            deposit_return_days: Some(14),
            entry_notice_hours: Some(24),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Deposit return is 14 days (45 days to provide an itemized written statement upon tenant request)."),
        },
        "TN" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (T.C.A. § 66-28-301).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Max 10% of past-due rent after a mandatory 5-day grace period (T.C.A. § 66-28-201(d))."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "TX" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Tex. Prop. Code § 92.101–92.109).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: Some("Must be reasonable (presumed reasonable if <= 12% for 1–4 unit properties or <= 10% for 5+ unit properties), only after 2 full days past due (Tex. Prop. Code § 92.019)."),
            flood_disclosure_required: true,
            flood_disclosure_note: Some("Texas (Tex. Prop. Code § 92.0135) requires written landlord disclosure of 100-year flood-plain status and any known flooding in the prior 5 years."),
            statewide_just_cause: false,
            extra_note: None,
        },
        "UT" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Utah Code § 57-17-3).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(24),
            late_fee_limit_note: Some("Greater of $75 or 10% of agreed monthly rent (Utah Code § 57-22-4(5))."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "VT" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (9 V.S.A. § 4461; Burlington and select municipalities cap deposits at 1 month's rent).",
            deposit_return_days: Some(14),
            entry_notice_hours: Some(48),
            late_fee_limit_note: Some("Late fees must reflect actual reasonable costs incurred due to late payment; punitive flat fees are disallowed."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "VA" => StateBaseline {
            deposit_cap_months: Some(2.0),
            deposit_cap_note: "2 months' rent (Va. Code § 55.1-1226).",
            deposit_return_days: Some(45),
            entry_notice_hours: Some(72),
            late_fee_limit_note: Some("Lesser of 10% of periodic rent or 10% of remaining unpaid balance, only if stated in the lease (Va. Code § 55.1-1204(E))."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Virginia requires 72 hours notice for routine maintenance entry (24 hours for tenant-requested repairs)."),
        },
        "WA" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (RCW § 59.18.260 requires a signed move-in condition checklist; Seattle caps deposit + move-in fees locally).",
            deposit_return_days: Some(30),
            entry_notice_hours: Some(48),
            late_fee_limit_note: Some("Mandatory 5-day grace period before any late fee may be assessed; fees must be reasonable (RCW § 59.18.170)."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: true,
            extra_note: Some("Washington enacted statewide Just Cause Eviction protections (RCW § 59.18.650) and 60-day minimum rent-increase notice (180 days in Seattle)."),
        },
        "WV" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (W. Va. Code § 37-6A).",
            deposit_return_days: Some(60),
            entry_notice_hours: None,
            late_fee_limit_note: Some("Must be reasonable; no fixed statutory percentage cap."),
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Deposit return is within 60 days after termination or 45 days after subsequent occupancy, whichever is shorter."),
        },
        "WI" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Wis. Admin. Code ATCP § 134.06).",
            deposit_return_days: Some(21),
            entry_notice_hours: Some(12),
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: None,
        },
        "WY" => StateBaseline {
            deposit_cap_months: None,
            deposit_cap_note: "No statewide statutory cap on security deposit amount (Wyo. Stat. § 1-21-1208).",
            deposit_return_days: Some(30),
            entry_notice_hours: None,
            late_fee_limit_note: None,
            flood_disclosure_required: false,
            flood_disclosure_note: None,
            statewide_just_cause: false,
            extra_note: Some("Deposit return is 30 days (or 15 days after receipt of forwarding address, plus 30 days if deductions for damage apply)."),
        },
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropertyClass {
    SingleFamilyOrCondo,
    Multifamily,
    Unknown,
}

fn classify_property_type(property_type: Option<&str>) -> PropertyClass {
    let Some(raw) = property_type.map(str::trim).filter(|s| !s.is_empty()) else {
        return PropertyClass::Unknown;
    };
    let lc = raw.to_ascii_lowercase();
    if lc.contains("apartment")
        || lc.contains("multi")
        || lc.contains("duplex")
        || lc.contains("triplex")
        || lc.contains("fourplex")
        || lc.contains("quadplex")
        || lc.contains("2-4")
        || lc.contains("5+")
        || lc.contains("6+")
        || lc.contains("residential income")
        || lc.contains("mixed")
        || lc.contains("flat")
        || lc.contains("plex")
        || lc.contains("building")
    {
        return PropertyClass::Multifamily;
    }
    if lc.contains("single")
        || lc.contains("sfr")
        || lc.contains("detached")
        || lc.contains("house")
        || lc.contains("condo")
        || lc.contains("co-op")
        || lc.contains("coop")
        || lc.contains("townh")
        || lc.contains("pud")
        || lc.contains("manufactured")
        || lc.contains("mobile")
    {
        return PropertyClass::SingleFamilyOrCondo;
    }
    PropertyClass::Unknown
}

fn normalize_city_key(city: &str) -> String {
    let mut s = city.trim().to_ascii_lowercase();
    for suffix in [
        " city",
        " town",
        " village",
        " borough",
        " cdp",
        " municipality",
    ] {
        if s.ends_with(suffix) && s.len() > suffix.len() {
            s.truncate(s.len() - suffix.len());
            s = s.trim().to_string();
        }
    }
    s.replace('.', "")
}

/// Look up statutory tenant protections, deposit rules, rent-control applicability, and mandatory
/// disclosures for a US state/city, incorporating property vintage (`year_built`) and type.
pub fn lookup_tenant_protections(
    state: &str,
    city: &str,
    year_built: Option<i32>,
    property_type: Option<&str>,
) -> TenantProtectionProfile {
    let current_year = chrono::Utc::now().year();
    let city_clean = city.trim().to_string();
    let city_key = normalize_city_key(&city_clean);
    let prop_class = classify_property_type(property_type);
    let lead_paint_disclosure_required = year_built.is_some_and(|y| y > 0 && y < 1978);

    let state_abbr = normalize_us_state_abbr(state)
        .map(String::from)
        .unwrap_or_else(|| state.trim().to_ascii_uppercase());

    let Some(base) = state_baseline(&state_abbr) else {
        let mut notes = vec![
            "State could not be matched to a 50-state + DC statutory profile; verify state and local residential landlord-tenant statutes directly.".to_string(),
        ];
        if lead_paint_disclosure_required {
            notes.push(
                "Pre-1978 construction: federal law (42 U.S.C. § 4852d) mandates a Lead-Based Paint Disclosure and EPA 'Protect Your Family From Lead in Your Home' pamphlet before lease execution.".to_string(),
            );
        }
        return TenantProtectionProfile {
            state: state_abbr,
            city: city_clean,
            security_deposit_cap_months: None,
            deposit_cap_note: "State jurisdiction unavailable; verify applicable statutory security deposit cap.".to_string(),
            deposit_return_days: None,
            entry_notice_hours: None,
            late_fee_limit_note: None,
            rent_control_applicable: None,
            rent_control_status: "conditional".to_string(),
            rent_control_program: None,
            annual_cap_formula: None,
            just_cause_eviction: None,
            flood_disclosure_required: false,
            lead_paint_disclosure_required,
            notes,
            disclaimer: TENANT_LAWS_DISCLAIMER.to_string(),
        };
    };

    let mut security_deposit_cap_months = base.deposit_cap_months;
    let mut deposit_cap_note = base.deposit_cap_note.to_string();
    let mut entry_notice_hours = base.entry_notice_hours;
    let mut late_fee_limit_note = base.late_fee_limit_note.map(String::from);
    let mut rent_control_applicable: Option<bool> = Some(false);
    let mut rent_control_status = "none_statewide".to_string();
    let mut rent_control_program: Option<String> = None;
    let mut annual_cap_formula: Option<String> = None;
    let mut just_cause_eviction: Option<bool> = Some(base.statewide_just_cause);
    let mut notes: Vec<String> = Vec::new();

    if let Some(n) = base.extra_note {
        notes.push(n.to_string());
    }
    if let Some(fn_note) = base.flood_disclosure_note {
        notes.push(fn_note.to_string());
    }

    // --- State & Municipal Rent Stabilization / Just-Cause / Local Overlay Logic ---
    match state_abbr.as_str() {
        "CA" => {
            let age = year_built.map(|y| current_year - y);
            let ab1482_old_enough = age.is_some_and(|a| a >= 15);
            let ab1482_too_new = age.is_some_and(|a| a < 15);

            // Local California rent-control ordinances (stricter than AB 1482 for older multi-unit buildings)
            let local_rc: Option<(&str, i32, &str, bool)> = match city_key.as_str() {
                "san francisco" => Some((
                    "San Francisco Rent Ordinance (Residential Rent Stabilization & Arbitration Ordinance)",
                    1979,
                    "60% of Bay Area CPI (max 7% annually)",
                    true,
                )),
                "los angeles" => Some((
                    "Los Angeles Rent Stabilization Ordinance (LA RSO)",
                    1978,
                    "Local LA CPI (typically 3%–8% annually; verify LAHD annual rate)",
                    true,
                )),
                "oakland" => Some((
                    "Oakland Rent Adjustment Program (RAP)",
                    1983,
                    "60% of Bay Area CPI (capped at 3% annually)",
                    true,
                )),
                "berkeley" => Some((
                    "Berkeley Rent Stabilization & Eviction for Good Cause Ordinance",
                    1980,
                    "65% of Bay Area CPI (capped at 5% annually)",
                    true,
                )),
                "san jose" => Some((
                    "San Jose Apartment Rent Ordinance (ARO)",
                    1979,
                    "5% annual cap (one increase per 12 months)",
                    true,
                )),
                "santa monica" => Some((
                    "Santa Monica Rent Control Ordinance",
                    1979,
                    "75% of LA-area CPI (capped at 3% annually under Measure RC)",
                    true,
                )),
                _ => None,
            };

            let mut handled_local = false;
            if let Some((prog_name, cutoff_yr, local_formula, local_universal_jc)) = local_rc {
                if year_built.is_some_and(|y| y <= cutoff_yr) && prop_class == PropertyClass::Multifamily {
                    rent_control_applicable = Some(true);
                    rent_control_status = "likely_covered".to_string();
                    rent_control_program = Some(prog_name.to_string());
                    annual_cap_formula = Some(local_formula.to_string());
                    just_cause_eviction = Some(true);
                    notes.push(format!(
                        "Pre-{cutoff_yr} multi-unit building in {} is typically covered by {prog_name}, which is stricter than statewide CA AB 1482.",
                        city_clean
                    ));
                    handled_local = true;
                } else if year_built.is_some_and(|y| y <= cutoff_yr)
                    && prop_class == PropertyClass::SingleFamilyOrCondo
                {
                    rent_control_applicable = None;
                    rent_control_status = "conditional".to_string();
                    rent_control_program = Some(format!(
                        "{prog_name} / California Tenant Protection Act (AB 1482)"
                    ));
                    annual_cap_formula = Some(
                        "5% + local CPI (max 10%) if AB 1482 covered; SFR/condo generally exempt from local cap under Costa-Hawkins unless corporate-owned".to_string(),
                    );
                    just_cause_eviction = if local_universal_jc { Some(true) } else { None };
                    notes.push(
                        "Costa-Hawkins generally exempts separately alienable SFRs and condos from local municipal rent caps, but CA AB 1482 still applies if owned by a corporation/REIT or if statutory written exemption notice is omitted; local just-cause rules may still apply.".to_string(),
                    );
                    handled_local = true;
                } else if local_universal_jc && ab1482_too_new {
                    notes.push(format!(
                        "Newer than the 15-year AB 1482 rolling threshold and local {prog_name} cutoff; verify whether local just-cause eviction protections still apply in {}.",
                        city_clean
                    ));
                }
            }

            if !handled_local {
                rent_control_program =
                    Some("California Tenant Protection Act (AB 1482)".to_string());
                annual_cap_formula = Some("5% + local CPI (max 10%)".to_string());
                if ab1482_too_new {
                    rent_control_applicable = Some(false);
                    rent_control_status = "likely_exempt".to_string();
                    just_cause_eviction = Some(false);
                    if let Some(y) = year_built {
                        notes.push(format!(
                            "Built in {y} (< 15 years old): likely exempt from CA AB 1482 under the rolling 15-year new-construction exemption (becomes eligible in {}).",
                            y + 15
                        ));
                    }
                } else if ab1482_old_enough {
                    match prop_class {
                        PropertyClass::Multifamily => {
                            rent_control_applicable = Some(true);
                            rent_control_status = "likely_covered".to_string();
                            just_cause_eviction = Some(true);
                            notes.push(
                                "Multi-unit property >= 15 years old is generally covered by CA AB 1482 rent caps and just-cause eviction (narrow exception exists for owner-occupied duplexes).".to_string(),
                            );
                        }
                        PropertyClass::SingleFamilyOrCondo => {
                            rent_control_applicable = None;
                            rent_control_status = "conditional".to_string();
                            just_cause_eviction = None;
                            notes.push(
                                "CA AB 1482 single-family / condo exemption is conditional: exempt ONLY IF not owned by a REIT, corporation, or LLC with a corporate member AND the lease includes the statutory written AB 1482 exemption notice.".to_string(),
                            );
                        }
                        PropertyClass::Unknown => {
                            rent_control_applicable = None;
                            rent_control_status = "conditional".to_string();
                            just_cause_eviction = None;
                            notes.push(
                                "Building is >= 15 years old for CA AB 1482; confirm whether the unit is multi-unit (likely covered) or non-corporate SFR/condo with written statutory exemption notice.".to_string(),
                            );
                        }
                    }
                } else {
                    rent_control_applicable = None;
                    rent_control_status = "conditional".to_string();
                    just_cause_eviction = None;
                    notes.push(
                        "Year built unavailable: CA AB 1482 covers properties >= 15 years old (subject to non-corporate SFR/condo exemption with statutory notice).".to_string(),
                    );
                }
            }
        }
        "OR" => {
            let age = year_built.map(|y| current_year - y);
            let is_portland = city_key == "portland";
            if is_portland {
                security_deposit_cap_months = Some(1.0);
                deposit_cap_note = "Portland FAIR Ordinance caps security deposit at 1 month's rent (or 0.5 month if last month's rent is also collected; up to 1.5 months under conditional screening).".to_string();
                rent_control_program = Some(
                    "Oregon SB 608 / SB 611 Statewide Rent Stabilization + Portland Relocation & FAIR Ordinance".to_string(),
                );
                notes.push(
                    "Portland Mandatory Relocation Assistance is triggered by no-cause terminations or rent increases of 10% or more within a 12-month period.".to_string(),
                );
            } else {
                rent_control_program =
                    Some("Oregon Statewide Rent Stabilization & Just Cause (SB 608 / SB 611)".to_string());
            }
            annual_cap_formula =
                Some("Lesser of (7% + CPI) or 10% annually (ORS § 90.323)".to_string());
            just_cause_eviction = Some(true);

            if age.is_some_and(|a| a < 15) {
                rent_control_applicable = Some(false);
                rent_control_status = "likely_exempt".to_string();
                notes.push(
                    "Building is < 15 years old: exempt from Oregon SB 608 / SB 611 annual rent cap under the rolling 15-year new-construction exemption (statewide just-cause rules after 1 year still generally apply).".to_string(),
                );
            } else if age.is_some_and(|a| a >= 15) {
                rent_control_applicable = Some(true);
                rent_control_status = "likely_covered".to_string();
                notes.push(
                    "Oregon SB 608 / SB 611 covers both single-family and multi-unit rentals >= 15 years old.".to_string(),
                );
            } else {
                rent_control_applicable = None;
                rent_control_status = "conditional".to_string();
                notes.push(
                    "Verify building year built: Oregon SB 608 / SB 611 caps annual rent increases for properties >= 15 years old.".to_string(),
                );
            }
        }
        "NY" => {
            let is_nyc = matches!(
                city_key.as_str(),
                "new york" | "nyc" | "manhattan" | "brooklyn" | "queens" | "bronx" | "staten island"
            );
            let is_ny_local_rc_or_gc = matches!(
                city_key.as_str(),
                "yonkers"
                    | "white plains"
                    | "new rochelle"
                    | "mount vernon"
                    | "kingston"
                    | "albany"
                    | "ithaca"
                    | "rochester"
                    | "newburgh"
                    | "poughkeepsie"
                    | "beacon"
                    | "hudson"
                    | "nyack"
            );
            if is_nyc {
                if year_built.is_some_and(|y| y < 1974) && prop_class == PropertyClass::Multifamily {
                    rent_control_applicable = Some(true);
                    rent_control_status = "likely_covered".to_string();
                    rent_control_program = Some(
                        "NYC Rent Stabilization (ETPA / HSTPA 2019 — pre-1974 6+ unit buildings)".to_string(),
                    );
                    annual_cap_formula = Some(
                        "Annual 1-yr / 2-yr percentages set by NYC Rent Guidelines Board (RGB)".to_string(),
                    );
                    just_cause_eviction = Some(true);
                    notes.push(
                        "NYC multi-unit buildings constructed before 1974 with 6+ residential units are generally Rent Stabilized; request the official NY HCR/DHCR Rent History to verify legal regulated rent.".to_string(),
                    );
                } else if prop_class == PropertyClass::SingleFamilyOrCondo {
                    rent_control_applicable = Some(false);
                    rent_control_status = "likely_exempt".to_string();
                    rent_control_program = Some(
                        "NYC Rent Stabilization / NY Good Cause Eviction (Exempt Category)".to_string(),
                    );
                    annual_cap_formula = None;
                    just_cause_eviction = Some(false);
                    notes.push(
                        "Condos, co-ops, and 1–5 unit single-family homes are generally exempt from NYC Rent Stabilization (unless receiving 421-a/J-51 tax benefits) and NY Good Cause Eviction.".to_string(),
                    );
                } else {
                    rent_control_applicable = None;
                    rent_control_status = "conditional".to_string();
                    rent_control_program = Some(
                        "NYC Rent Stabilization (pre-1974 6+ units / 421-a / J-51) & NY Good Cause Eviction".to_string(),
                    );
                    annual_cap_formula = Some(
                        "NYC RGB percentages if Rent Stabilized; or Good Cause Eviction cap (lesser of 10% or 5% + CPI) for covered pre-2009 buildings".to_string(),
                    );
                    just_cause_eviction = None;
                    notes.push(
                        "Verify total building unit count (6+ units built pre-1974 or tax-abated 421-a/J-51 for Rent Stabilization) and landlord NY portfolio size (>10 units, pre-2009 for NY Good Cause Eviction).".to_string(),
                    );
                }
            } else if is_ny_local_rc_or_gc {
                rent_control_applicable = None;
                rent_control_status = "conditional".to_string();
                rent_control_program = Some(
                    "NY Emergency Tenant Protection Act (ETPA) / Local Good Cause Eviction Opt-In".to_string(),
                );
                annual_cap_formula = Some(
                    "County Rent Guidelines Board cap (ETPA) or lesser of 10% / 5% + CPI (Good Cause Eviction)".to_string(),
                );
                just_cause_eviction = None;
                notes.push(format!(
                    "{} has enacted local ETPA rent stabilization and/or NY Good Cause Eviction opt-in rules; verify building size, year built, and unit exemption status.",
                    city_clean
                ));
            } else {
                rent_control_applicable = Some(false);
                rent_control_status = "none_statewide".to_string();
                rent_control_program =
                    Some("NY HSTPA Statewide Tenant Protections (No Local Rent Cap Detected)".to_string());
                annual_cap_formula = None;
                just_cause_eviction = Some(false);
            }
        }
        "DC" => {
            rent_control_program = Some("DC Rental Housing Act of 1985 (Rent Stabilization)".to_string());
            annual_cap_formula = Some(
                "CPI-W + 2% (max 10% annually; lower cap for qualifying elderly/disabled tenants)".to_string(),
            );
            just_cause_eviction = Some(true);
            if year_built.is_some_and(|y| y <= 1975) && prop_class == PropertyClass::Multifamily {
                rent_control_applicable = Some(true);
                rent_control_status = "likely_covered".to_string();
                notes.push(
                    "DC multi-unit buildings built on or before 1975 are generally rent-stabilized unless owned by an exempt small landlord (<=4 units) or federally/DC subsidized.".to_string(),
                );
            } else if year_built.is_some_and(|y| y > 1975) {
                rent_control_applicable = Some(false);
                rent_control_status = "likely_exempt".to_string();
                notes.push(
                    "Built after 1975: generally exempt from DC rent-control caps, though DC universal just-cause eviction and TOPA tenant rights still apply.".to_string(),
                );
            } else {
                rent_control_applicable = None;
                rent_control_status = "conditional".to_string();
                notes.push(
                    "Verify building permit/construction year (<=1975 cutoff) and landlord unit count (<=4 unit natural-person exemption) for DC Rent Stabilization.".to_string(),
                );
            }
        }
        "NJ" => {
            let is_nj_rc_city = matches!(
                city_key.as_str(),
                "newark"
                    | "jersey city"
                    | "hoboken"
                    | "paterson"
                    | "elizabeth"
                    | "east orange"
                    | "weehawken"
                    | "union city"
                    | "west new york"
                    | "fort lee"
                    | "atlantic city"
                    | "new brunswick"
                    | "montclair"
                    | "morristown"
                    | "edison"
                    | "bayonne"
                    | "bloomfield"
                    | "passaic"
                    | "irvington"
            );
            just_cause_eviction = Some(true);
            if is_nj_rc_city {
                rent_control_program = Some(format!(
                    "{} Municipal Rent Control Ordinance & NJ Anti-Eviction Act",
                    city_clean
                ));
                annual_cap_formula = Some(
                    "Municipal rent-leveling cap (typically CPI or 2%–5% annually; verify local board)".to_string(),
                );
                let age = year_built.map(|y| current_year - y);
                if prop_class == PropertyClass::Multifamily && age.is_some_and(|a| a >= 30) {
                    rent_control_applicable = Some(true);
                    rent_control_status = "likely_covered".to_string();
                    notes.push(format!(
                        "{} enforces local rent control on older multi-unit buildings (verify unit-count threshold and whether a 30-year NJ statutory new-construction exemption was filed).",
                        city_clean
                    ));
                } else {
                    rent_control_applicable = None;
                    rent_control_status = "conditional".to_string();
                    notes.push(format!(
                        "{} has a local rent-leveling ordinance; verify unit count and NJ 30-year new-construction exemption filing (N.J.S.A. § 2A:42-84.2).",
                        city_clean
                    ));
                }
            } else {
                rent_control_applicable = None;
                rent_control_status = "conditional".to_string();
                rent_control_program = Some(
                    "NJ Anti-Eviction Act (Statewide Just Cause; over 100 NJ municipalities enforce local rent control)".to_string(),
                );
                annual_cap_formula = Some(
                    "No unconscionable rent increases statewide; verify if municipality has a local rent-leveling ordinance".to_string(),
                );
            }
        }
        "WA" => {
            just_cause_eviction = Some(true);
            if city_key == "seattle" {
                security_deposit_cap_months = Some(1.0);
                deposit_cap_note = "Seattle (SMC 7.24.035) caps security deposit plus nonrefundable move-in fees at 1 month's rent (with installment payment plan option).".to_string();
                rent_control_applicable = None;
                rent_control_status = "conditional".to_string();
                rent_control_program = Some(
                    "Seattle Just Cause Eviction Ordinance (SMC 22.206) & WA Statewide Just Cause (RCW 59.18.650)".to_string(),
                );
                annual_cap_formula = Some(
                    "Seattle requires 180-day written notice for any rent increase and EDRA relocation assistance for increases >= 10%; verify WA statutory cap rules".to_string(),
                );
                notes.push(
                    "Seattle enforces Just Cause Eviction, First-in-Time tenant screening, 180-day rent-increase notice, and Economic Displacement Relocation Assistance (EDRA) for >=10% increases.".to_string(),
                );
            } else {
                rent_control_applicable = None;
                rent_control_status = "conditional".to_string();
                rent_control_program =
                    Some("Washington Statewide Just Cause Eviction (RCW 59.18.650)".to_string());
                annual_cap_formula = Some(
                    "Verify WA statutory rent-increase cap & 60-day minimum advance written notice".to_string(),
                );
            }
        }
        "MN" => {
            if matches!(city_key.as_str(), "st paul" | "saint paul") {
                let age = year_built.map(|y| current_year - y);
                rent_control_program = Some("St. Paul Rent Stabilization Ordinance".to_string());
                annual_cap_formula = Some(
                    "3% annual cap (20-year rolling new-construction exemption; self-certification exceptions apply)".to_string(),
                );
                just_cause_eviction = Some(false);
                if age.is_some_and(|a| a < 20) {
                    rent_control_applicable = Some(false);
                    rent_control_status = "likely_exempt".to_string();
                } else if age.is_some_and(|a| a >= 20) {
                    rent_control_applicable = Some(true);
                    rent_control_status = "likely_covered".to_string();
                } else {
                    rent_control_applicable = None;
                    rent_control_status = "conditional".to_string();
                }
            }
        }
        "MD" => {
            if city_key == "takoma park" {
                rent_control_program = Some("Takoma Park Rent Stabilization Law".to_string());
                annual_cap_formula =
                    Some("Annual CPI-U rent-increase allowance set by City of Takoma Park".to_string());
                rent_control_applicable = Some(true);
                rent_control_status = "likely_covered".to_string();
            } else if matches!(
                city_key.as_str(),
                "montgomery"
                    | "montgomery county"
                    | "bethesda"
                    | "silver spring"
                    | "rockville"
                    | "gaithersburg"
                    | "wheaton"
                    | "germantown"
                    | "potomac"
                    | "chevy chase"
                    | "kensington"
                    | "olney"
                    | "aspen hill"
                    | "north bethesda"
            ) {
                let age = year_built.map(|y| current_year - y);
                rent_control_program =
                    Some("Montgomery County Rent Stabilization Law (Bill 15-23)".to_string());
                annual_cap_formula = Some(
                    "CPI-U + 3% (max 6% annually; 23-year new-construction exemption)".to_string(),
                );
                if age.is_some_and(|a| a <= 23) {
                    rent_control_applicable = Some(false);
                    rent_control_status = "likely_exempt".to_string();
                    notes.push(
                        "Montgomery County Bill 15-23 exempts newly constructed buildings for 23 years and small landlords owning 2 or fewer rental units.".to_string(),
                    );
                } else if age.is_some_and(|a| a > 23) && prop_class == PropertyClass::Multifamily {
                    rent_control_applicable = Some(true);
                    rent_control_status = "likely_covered".to_string();
                } else {
                    rent_control_applicable = None;
                    rent_control_status = "conditional".to_string();
                    notes.push(
                        "Verify Montgomery County Bill 15-23 exemptions (23-year building age, <=2 unit landlord exemption, or municipal carve-out such as Rockville/Gaithersburg).".to_string(),
                    );
                }
            }
        }
        "IL" => {
            if city_key == "chicago" {
                entry_notice_hours = Some(48);
                late_fee_limit_note = Some(
                    "Chicago RLTO caps late fees at $10/mo on the first $500 of rent plus 5% of any rent over $500, after a 5-day grace period.".to_string(),
                );
                notes.push(
                    "Chicago RLTO covers most non-owner-occupied residential buildings (excluding owner-occupied buildings with 6 or fewer units) and imposes strict security deposit escrow/interest rules.".to_string(),
                );
            }
        }
        "ME" => {
            if city_key == "portland" {
                rent_control_applicable = None;
                rent_control_status = "conditional".to_string();
                rent_control_program = Some("Portland, ME Rent Control Ordinance".to_string());
                annual_cap_formula = Some(
                    "70% of Greater Boston CPI (plus allowable banked/tax adjustments; max 10% total)".to_string(),
                );
            }
        }
        _ => {}
    }

    if lead_paint_disclosure_required {
        notes.push(
            "Pre-1978 housing: federal law (42 U.S.C. § 4852d) mandates a Lead-Based Paint Disclosure and EPA 'Protect Your Family From Lead in Your Home' pamphlet prior to lease signing.".to_string(),
        );
    }

    TenantProtectionProfile {
        state: state_abbr,
        city: city_clean,
        security_deposit_cap_months,
        deposit_cap_note,
        deposit_return_days: base.deposit_return_days,
        entry_notice_hours,
        late_fee_limit_note,
        rent_control_applicable,
        rent_control_status,
        rent_control_program,
        annual_cap_formula,
        just_cause_eviction,
        flood_disclosure_required: base.flood_disclosure_required,
        lead_paint_disclosure_required,
        notes,
        disclaimer: TENANT_LAWS_DISCLAIMER.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::us_geo::US_JURISDICTIONS;

    #[test]
    fn covers_all_50_states_plus_dc() {
        for j in US_JURISDICTIONS.iter().filter(|j| !j.is_territory) {
            let p = lookup_tenant_protections(j.abbr, "", Some(1990), Some("Apartment"));
            assert_eq!(p.state, j.abbr);
            assert!(
                p.deposit_return_days.is_some(),
                "expected deposit_return_days for {}",
                j.abbr
            );
            assert!(!p.deposit_cap_note.is_empty());
            assert!(!p.disclaimer.is_empty());
        }
    }

    #[test]
    fn ca_ab12_and_ab1482_rules() {
        let mf = lookup_tenant_protections("CA", "Campbell", Some(1985), Some("Apartment"));
        assert_eq!(mf.security_deposit_cap_months, Some(1.0));
        assert_eq!(mf.deposit_return_days, Some(21));
        assert_eq!(mf.entry_notice_hours, Some(24));
        assert_eq!(mf.rent_control_applicable, Some(true));
        assert_eq!(mf.rent_control_status, "likely_covered");
        assert!(mf.flood_disclosure_required);
        assert!(!mf.lead_paint_disclosure_required);

        let sfr = lookup_tenant_protections("California", "Campbell", Some(1970), Some("Single Family"));
        assert_eq!(sfr.state, "CA");
        assert_eq!(sfr.rent_control_applicable, None);
        assert_eq!(sfr.rent_control_status, "conditional");
        assert!(sfr.lead_paint_disclosure_required);

        let new_build = lookup_tenant_protections("CA", "San Diego", Some(2023), Some("Apartment"));
        assert_eq!(new_build.rent_control_applicable, Some(false));
        assert_eq!(new_build.rent_control_status, "likely_exempt");
    }

    #[test]
    fn nyc_and_tx_rules() {
        let nyc = lookup_tenant_protections("NY", "New York", Some(1962), Some("Apartment"));
        assert_eq!(nyc.security_deposit_cap_months, Some(1.0));
        assert_eq!(nyc.deposit_return_days, Some(14));
        assert_eq!(nyc.rent_control_applicable, Some(true));
        assert_eq!(nyc.rent_control_status, "likely_covered");
        assert!(nyc.flood_disclosure_required);
        assert!(nyc.lead_paint_disclosure_required);

        let tx = lookup_tenant_protections("TX", "Austin", Some(2015), Some("Single Family"));
        assert_eq!(tx.security_deposit_cap_months, None);
        assert_eq!(tx.deposit_return_days, Some(30));
        assert_eq!(tx.rent_control_applicable, Some(false));
        assert_eq!(tx.rent_control_status, "none_statewide");
        assert!(tx.flood_disclosure_required);
        assert!(!tx.lead_paint_disclosure_required);
    }
}
