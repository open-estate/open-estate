// AI Residential Lease Agreement Review Engine (`POST /api/lease-review`).
// Combines pure-Rust PDF / text extraction (`extract_and_ocr_uploads_async`), strict pre-LLM and
// pre-citation natural-person PII redaction (`redact_lease_pii`), deterministic financial-term &
// red-flag extraction with exact `{ docName, page, quote }` citations, state/local tenant-protection
// cross-checks (`crate::registry::tenant_laws::lookup_tenant_protections`), public-record
// cross-checks against the attached property report (rent-control mismatch, active pre-foreclosure /
// NOD / tax delinquency, open code-enforcement / unpermitted unit, pre-1978 lead-based paint, FEMA
// SFHA flood disclosure, HOA/condo rules), and optional structured-output LLM synthesis.

use crate::ai::doc_pipeline::{
    append_scrubbed_lines_warning, build_report_brief_or_default, clip_sanitized_text,
    init_deterministic_ai_meta, redact_pii_string_array, stamp_ai_enhancement_meta,
};
use crate::ai::hoa_review::DocPageCitation;
use crate::ai::llm::{responses_json_with_cache, LlmCache, LlmCallOptions};
use crate::ai::pdf::{extract_and_ocr_uploads_async, ExtractedDocument, PageExtract, UploadedDocInput};
use crate::ai::title_review::{redact_title_pii, PiiRedactionResult};
use crate::guardrails::{
    inspect_output_guardrail, scrub_sensitive_text, scrub_untrusted_document_lines,
    wrap_untrusted_block, DocumentKind,
};
use crate::registry::tenant_laws::{lookup_tenant_protections, TenantProtectionProfile};
use crate::shared::{EnvConfig, HttpClient, ModuleOutput, SourceItem};
use anyhow::Result;
use once_cell::sync::Lazy;
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

pub const LEASE_REVIEW_DISCLAIMER: &str = "Informational residential lease clause and public-record cross-check analysis only — NOT legal advice or attorney representation. Natural-person names, SSNs, emails, phone numbers, and bank/account numbers are automatically redacted. State and local landlord-tenant statutes change frequently; review any disputed clause, rent-control status, or foreclosure notice with a qualified local tenant attorney or legal-aid organization before signing.";

/// Request payload for [`run_lease_review`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseReviewRequest {
    pub documents: Vec<UploadedDocInput>,
    #[serde(default)]
    pub report: Option<Value>,
    #[serde(default)]
    pub state_override: Option<String>,
    #[serde(default)]
    pub city_override: Option<String>,
    #[serde(default)]
    pub asking_rent_override: Option<f64>,
}

/// Extracted financial & key lease terms grounded strictly in the uploaded lease text.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseFinancialTerms {
    pub monthly_rent: Option<f64>,
    pub security_deposit: Option<f64>,
    pub pet_deposit: Option<f64>,
    pub pet_rent_monthly: Option<f64>,
    pub parking_fee_monthly: Option<f64>,
    pub rubs_utility_fee: Option<f64>,
    pub trash_amenity_fees: Option<f64>,
    pub admin_application_fee: Option<f64>,
    pub late_fee_amount: Option<f64>,
    pub late_fee_pct: Option<f64>,
    pub grace_period_days: Option<u16>,
    pub concession_text: Option<String>,
    pub net_effective_rent: Option<f64>,
    pub lease_term_months: Option<u16>,
    pub auto_renewal: Option<bool>,
    pub move_out_notice_days: Option<u16>,
    pub utilities_tenant_pays: Vec<String>,
    pub utilities_landlord_pays: Vec<String>,
    pub renters_insurance_min_liability: Option<f64>,
    pub citations: BTreeMap<String, DocPageCitation>,
}

/// Clause-level risk flag with exact page citation and statutory conflict indicator.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseRedFlag {
    pub severity: String, // "high" | "medium" | "info"
    pub category: String,
    pub title: String,
    pub detail: String,
    pub state_law_conflict: bool,
    pub citation: Option<DocPageCitation>,
}

/// Cross-check comparing lease representations/omissions against attached public property records.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseCrossCheck {
    pub code: String,
    pub severity: String, // "high" | "medium" | "info"
    pub status: String,   // "conflict" | "warning" | "missing_disclosure" | "verify" | "clear"
    pub title: String,
    pub detail: String,
    pub public_record_evidence: String,
    pub citation: Option<DocPageCitation>,
}

#[derive(Debug, Clone)]
struct CitedSpan {
    doc_name: String,
    page: u32,
    line_idx: usize,
    text: String,
}

// =================================================================================================
// 1. Strict Natural-Person & Financial PII Redaction (Pre-Parsing, Pre-Citation & Pre-LLM)
// =================================================================================================

static LEASE_SSN_LABELED_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(SSN|Social\s*Security(?:\s*Number|\s*No\.?|\s*#)?)\s*[:#\-]?\s*\d{3}[-\s]?\d{2}[-\s]?\d{4}\b")
        .unwrap()
});
static LEASE_SSN_HYPHEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b(\d{3})-(\d{2})-(\d{4})\b").unwrap());
static LEASE_ROUTING_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b((?:Bank\s+|ABA\s+|ACH\s+|Wire\s+)?Routing(?:\s+Transit)?(?:\s*(?:No\.?|Number|#))?)\s*[:#\-]?\s*\d{9}\b",
    )
    .unwrap()
});
static LEASE_BANK_ACCOUNT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b((?:Bank|Checking|Savings|Deposit|ACH|Direct\s+Deposit|Wire)\s+Account(?:\s*(?:No\.?|Number|#))?|Account\s*(?:No\.?|Number|#))\s*[:#\-]?\s*[A-Z0-9-]{4,22}\b",
    )
    .unwrap()
});
static LEASE_PAYMENT_HANDLE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(Zelle|Venmo|Cash\s*App)\s*[:\-]\s*(?:@[A-Za-z0-9._-]{2,40}|\$[A-Za-z0-9._-]{2,40}|[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}|\+?\d[\d\s().-]{8,16}\d)")
        .unwrap()
});
static LEASE_DL_DOB_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(Driver['’]?s?\s+License(?:\s*(?:No\.?|Number|#))?|DL\s*(?:No\.?|#)|Date\s+of\s+Birth|DOB)\s*[:#\-]?\s*[A-Z0-9/\-]{4,20}\b",
    )
    .unwrap()
});
static LEASE_PHONE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:\+?1[-.\s]?)?(?:\(\s*[2-9]\d{2}\s*\)|\b[2-9]\d{2})[-.\s]\d{3}[-.\s]\d{4}\b",
    )
    .unwrap()
});
static LEASE_EMAIL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b").unwrap()
});

static LEASE_PARTY_LINE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?im)(\b(?:Landlord(?:s)?|Lessor(?:s)?|Property\s+Owner(?:s)?|Owner(?:/Agent)?|Management\s+Agent|Tenant(?:s)?|Co[- ]?Tenant(?:s)?|Lessee(?:s)?|Renter(?:s)?|Resident(?:s)?|Occupant(?:s)?|Authorized\s+Occupant(?:s)?|Guarantor(?:s)?|Co[- ]?Signer(?:s)?|Emergency\s+Contact|Signed\s+by|Print\s+Name)\s*(?:\(s\))?\s*[:\-]\s*)([^\r\n|·]+)",
    )
    .unwrap()
});

static BETWEEN_PARTIES_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?i)\bbetween\s+([A-Z][A-Za-z.'-]+(?:\s+(?:[A-Z]\.?|[A-Z][A-Za-z.'-]+|and|&)){1,6})\s*(?:\(\s*["'“”]?Landlord["'“”]?\s*\)|,\s*(?:hereinafter\s+)?(?:referred\s+to\s+as\s+)?["'“”]?Landlord["'“”]?)\s+and\s+([A-Z][A-Za-z.'-]+(?:\s+(?:[A-Z]\.?|[A-Z][A-Za-z.'-]+|and|&)){1,6})\s*(?:\(\s*["'“”]?Tenant(?:s)?["'“”]?\s*\)|,\s*(?:hereinafter\s+)?(?:referred\s+to\s+as\s+)?["'“”]?Tenant(?:s)?["'“”]?)"#,
    )
    .unwrap()
});

static LEASE_INSTITUTIONAL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:L\.?L\.?C\.?|Inc\.?|Corp(?:oration)?|L\.?P\.?|Ltd\.?|Management|Properties|Property\s+Group|Residential|Apartments|Communities|Holdings|Partners|Ventures|Realty|Capital|Investments|Association|HOA|Company|Co\.|Bank|Services|Estates|Enterprises|Housing\s+Authority)\b",
    )
    .unwrap()
});

static LEASE_NAME_CHUNK_SPLIT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\s+(?:and|&)\s+|,\s*|;\s*").unwrap());

static LEASE_PERSON_NAME_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^[A-Z][a-zA-Z'-]{1,24}(?:\s+(?:[A-Z]\.?|[A-Z][a-zA-Z'-]{1,24})){1,3}$").unwrap()
});

static LEASE_STOP_WORDS: &[&str] = &[
    "monthly",
    "rent",
    "security",
    "deposit",
    "lease",
    "agreement",
    "premises",
    "property",
    "notice",
    "shall",
    "agrees",
    "must",
    "hereby",
    "hereinafter",
    "collectively",
    "residential",
    "landlord",
    "tenant",
    "lessor",
    "lessee",
    "agent",
    "owner",
    "california",
    "new york",
    "texas",
    "florida",
    "washington",
    "oregon",
    "united states",
    "page",
    "section",
    "article",
    "addendum",
    "disclosure",
    "none",
    "n/a",
];

fn is_likely_personal_name(candidate: &str) -> bool {
    let trimmed = candidate
        .trim()
        .trim_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '"' | '\'' | '(' | ')'));
    if trimmed.len() < 4 || trimmed.contains("[REDACTED_") || LEASE_INSTITUTIONAL_RE.is_match(trimmed)
    {
        return false;
    }
    if !LEASE_PERSON_NAME_RE.is_match(trimmed) {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    for word in low.split_whitespace() {
        let clean_w = word.trim_matches(|c: char| !c.is_ascii_alphabetic());
        if LEASE_STOP_WORDS.contains(&clean_w) {
            return false;
        }
    }
    true
}

fn split_party_tail(raw_val: &str) -> (&str, &str) {
    // Keep trailing legal qualifiers (e.g. `, Phone: ...`, `("Tenant")`, `, hereinafter ...`)
    // separate from the party name span so we don't eat downstream clause text.
    let markers = [
        " (",
        " hereinafter",
        " residing",
        " whose ",
        " at ",
        " phone",
        " tel",
        " cell",
        " email",
        " ssn",
        " [REDACTED_",
    ];
    let low = raw_val.to_ascii_lowercase();
    let mut cut = raw_val.len();
    for m in markers {
        if let Some(idx) = low.find(m) {
            if idx < cut {
                cut = idx;
            }
        }
    }
    (&raw_val[..cut], &raw_val[cut..])
}

fn expand_name_variants(name: &str, out: &mut Vec<String>) {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return;
    }
    if !out.iter().any(|n| n.eq_ignore_ascii_case(trimmed)) {
        out.push(trimmed.to_string());
    }
    // If name has a middle initial (e.g. "Robert A. Williams"), also track "Robert Williams"
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() == 3 {
        let mid = tokens[1].trim_end_matches('.');
        if mid.len() == 1 && mid.chars().all(|c| c.is_ascii_alphabetic()) {
            let short = format!("{} {}", tokens[0], tokens[2]);
            if !out.iter().any(|n| n.eq_ignore_ascii_case(&short)) {
                out.push(short);
            }
        }
    }
}

fn redact_lease_pii_inner(
    raw_text: &str,
    extra_known_names: &[String],
) -> (PiiRedactionResult, Vec<String>) {
    let mut count = 0usize;
    let mut text = raw_text.to_string();

    // 1. Labeled SSNs (mask completely so even trailing digits do not leak)
    text = LEASE_SSN_LABELED_RE
        .replace_all(&text, |caps: &Captures| {
            count += 1;
            format!("{}: [REDACTED_SSN]", &caps[1])
        })
        .into_owned();

    // 2. Standalone hyphenated SSNs (`XXX-XX-XXXX`), skipping APN / parcel / instrument contexts
    let snapshot_ssn = text.clone();
    text = LEASE_SSN_HYPHEN_RE
        .replace_all(&text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let prefix_start = snapshot_ssn.floor_char_boundary(m.start().saturating_sub(28));
            let before = snapshot_ssn[prefix_start..m.start()].to_ascii_lowercase();
            if before.contains("apn")
                || before.contains("parcel")
                || before.contains("instrument")
                || before.contains("case")
            {
                return m.as_str().to_string();
            }
            let area = &caps[1];
            let grp = &caps[2];
            let ser = &caps[3];
            if area == "000"
                || area == "666"
                || area.starts_with('9')
                || grp == "00"
                || ser == "0000"
            {
                return m.as_str().to_string();
            }
            count += 1;
            "[REDACTED_SSN]".to_string()
        })
        .into_owned();

    // 3. Bank routing numbers
    text = LEASE_ROUTING_RE
        .replace_all(&text, |caps: &Captures| {
            count += 1;
            format!("{}: [REDACTED_ROUTING]", &caps[1])
        })
        .into_owned();

    // 4. Bank / ACH / checking / savings account numbers
    text = LEASE_BANK_ACCOUNT_RE
        .replace_all(&text, |caps: &Captures| {
            count += 1;
            format!("{}: [REDACTED_ACCOUNT]", &caps[1])
        })
        .into_owned();

    // 5. Personal Zelle / Venmo / CashApp handles
    text = LEASE_PAYMENT_HANDLE_RE
        .replace_all(&text, |caps: &Captures| {
            count += 1;
            format!("{}: [REDACTED_PAYMENT_HANDLE]", &caps[1])
        })
        .into_owned();

    // 6. Driver's license & Date of Birth
    text = LEASE_DL_DOB_RE
        .replace_all(&text, |caps: &Captures| {
            count += 1;
            format!("{}: [REDACTED_ID]", &caps[1])
        })
        .into_owned();

    // 7. Emails
    text = LEASE_EMAIL_RE
        .replace_all(&text, |_caps: &Captures| {
            count += 1;
            "[REDACTED_EMAIL]".to_string()
        })
        .into_owned();

    // 8. US Phone numbers (skipping APN/parcel/zip+4/instrument numbers)
    let snapshot_phone = text.clone();
    text = LEASE_PHONE_RE
        .replace_all(&text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let prefix_start = snapshot_phone.floor_char_boundary(m.start().saturating_sub(24));
            let before = snapshot_phone[prefix_start..m.start()].to_ascii_lowercase();
            if before.contains("apn") || before.contains("parcel") || before.contains("instrument")
            {
                return m.as_str().to_string();
            }
            count += 1;
            "[REDACTED_PHONE]".to_string()
        })
        .into_owned();

    // 9. Lease preamble "between <Landlord Name> ("Landlord") and <Tenant Name> ("Tenant")"
    let mut discovered_names: Vec<String> = Vec::new();
    text = BETWEEN_PARTIES_RE
        .replace_all(&text, |caps: &Captures| {
            let full = caps.get(0).unwrap().as_str();
            let landlord_raw = caps[1].trim();
            let tenant_raw = caps[2].trim();
            let mut replaced = full.to_string();

            if !LEASE_INSTITUTIONAL_RE.is_match(landlord_raw) {
                let mut hit = false;
                for part in LEASE_NAME_CHUNK_SPLIT_RE.split(landlord_raw) {
                    let t = part.trim();
                    if is_likely_personal_name(t) {
                        hit = true;
                        expand_name_variants(t, &mut discovered_names);
                    }
                }
                if hit {
                    count += 1;
                    replaced = replaced.replacen(landlord_raw, "[REDACTED_LANDLORD]", 1);
                }
            }
            if !LEASE_INSTITUTIONAL_RE.is_match(tenant_raw) {
                let mut hit = false;
                for part in LEASE_NAME_CHUNK_SPLIT_RE.split(tenant_raw) {
                    let t = part.trim();
                    if is_likely_personal_name(t) {
                        hit = true;
                        expand_name_variants(t, &mut discovered_names);
                    }
                }
                if hit {
                    count += 1;
                    replaced = replaced.replacen(tenant_raw, "[REDACTED_TENANT]", 1);
                }
            }
            replaced
        })
        .into_owned();

    // 10. Labeled Landlord / Tenant / Co-Tenant / Guarantor / Occupant / Signature lines
    text = LEASE_PARTY_LINE_RE
        .replace_all(&text, |caps: &Captures| {
            let prefix = &caps[1];
            let raw_val = &caps[2];
            let (head, tail) = split_party_tail(raw_val);
            let head_trimmed = head.trim();
            if head_trimmed.is_empty() || head_trimmed.contains("[REDACTED_") {
                return format!("{prefix}{raw_val}");
            }
            if LEASE_INSTITUTIONAL_RE.is_match(head_trimmed) {
                return format!("{prefix}{raw_val}");
            }

            let mut local_hits = 0usize;
            for part in LEASE_NAME_CHUNK_SPLIT_RE.split(head_trimmed) {
                let candidate = part.trim().trim_matches(|c: char| c == '.' || c == ',');
                if is_likely_personal_name(candidate) {
                    local_hits += 1;
                    expand_name_variants(candidate, &mut discovered_names);
                }
            }

            if local_hits > 0 {
                count += local_hits;
                let prefix_low = prefix.to_ascii_lowercase();
                let token = if prefix_low.contains("landlord")
                    || prefix_low.contains("lessor")
                    || prefix_low.contains("owner")
                    || prefix_low.contains("agent")
                {
                    "[REDACTED_LANDLORD]"
                } else if prefix_low.contains("tenant")
                    || prefix_low.contains("lessee")
                    || prefix_low.contains("renter")
                    || prefix_low.contains("resident")
                    || prefix_low.contains("occupant")
                {
                    "[REDACTED_TENANT]"
                } else {
                    "[REDACTED_PARTY]"
                };
                format!("{prefix}{token}{tail}")
            } else {
                format!("{prefix}{raw_val}")
            }
        })
        .into_owned();

    // 11. Scrub all remaining unlabeled occurrences of discovered + cross-page natural-person names
    let mut names_to_scrub: Vec<String> = Vec::new();
    for name in discovered_names.iter().chain(extra_known_names.iter()) {
        expand_name_variants(name, &mut names_to_scrub);
    }
    // Sort longest first so multi-token names scrub cleanly before shorter variants
    names_to_scrub.sort_by(|a, b| b.len().cmp(&a.len()));
    for name in &names_to_scrub {
        let escaped = regex::escape(name);
        if let Ok(re) = Regex::new(&format!(r"(?i)\b{escaped}\b")) {
            let hits = re.find_iter(&text).count();
            if hits > 0 {
                count += hits;
                text = re.replace_all(&text, "[REDACTED_PARTY]").into_owned();
            }
        }
    }

    // 12. Layer `redact_title_pii` as a final belt-and-suspenders pass (EINs, owner/trust vesting, etc.)
    let title_pass = redact_title_pii(&text);
    count += title_pass.pii_redacted_count;

    (
        PiiRedactionResult {
            masked_text: title_pass.masked_text,
            pii_redacted_count: count,
        },
        discovered_names,
    )
}

/// Redacts all natural-person PII from residential lease text BEFORE parsing, BEFORE building
/// citations, and BEFORE sending any prompt to an LLM:
/// - SSNs (labeled or hyphenated) -> `[REDACTED_SSN]`
/// - Bank routing numbers (9-digit ABA) -> `[REDACTED_ROUTING]`
/// - Bank / checking / savings / ACH / wire account numbers -> `[REDACTED_ACCOUNT]`
/// - Driver's licenses & Dates of Birth -> `[REDACTED_ID]`
/// - Zelle / Venmo / CashApp personal payment handles -> `[REDACTED_PAYMENT_HANDLE]`
/// - US phone numbers -> `[REDACTED_PHONE]`
/// - Email addresses -> `[REDACTED_EMAIL]`
/// - Landlord, tenant, co-tenant, occupant, guarantor, and emergency-contact natural-person names
///   (including subsequent unlabeled mentions of discovered names), while preserving corporate /
///   LLC / property-management entity names.
pub fn redact_lease_pii(raw_text: &str) -> PiiRedactionResult {
    redact_lease_pii_inner(raw_text, &[]).0
}

fn sanitize_docs_for_analysis(
    docs: &[ExtractedDocument],
    extra_known_names: &[String],
) -> (Vec<ExtractedDocument>, usize, Vec<String>) {
    // Pass 1: Collect all landlord/tenant/co-tenant/guarantor/occupant personal names across ALL
    // pages of ALL uploaded documents so names introduced on Page 1 are guaranteed to be scrubbed
    // from unlabeled mentions on Page 2+ and inside every `DocPageCitation.quote`.
    let mut batch_names: Vec<String> = Vec::new();
    for name in extra_known_names {
        expand_name_variants(name, &mut batch_names);
    }
    for doc in docs {
        if doc.pages.is_empty() {
            let (no_inj, _) = scrub_untrusted_document_lines(&doc.formatted_text);
            let (_, found) = redact_lease_pii_inner(&no_inj, &[]);
            for n in found {
                expand_name_variants(&n, &mut batch_names);
            }
        } else {
            for page in &doc.pages {
                let (no_inj, _) = scrub_untrusted_document_lines(&page.text);
                let (_, found) = redact_lease_pii_inner(&no_inj, &[]);
                for n in found {
                    expand_name_variants(&n, &mut batch_names);
                }
            }
        }
    }

    // Pass 2: Scrub every page with the full cross-page batch name list before building citations.
    let mut total_pii = 0usize;
    let mut clean_docs = Vec::with_capacity(docs.len());

    for doc in docs {
        let mut clean_pages = Vec::with_capacity(doc.pages.len());
        let mut formatted_parts = Vec::with_capacity(doc.pages.len());
        for page in &doc.pages {
            let (no_inj, _) = scrub_untrusted_document_lines(&page.text);
            let (pii, _) = redact_lease_pii_inner(&no_inj, &batch_names);
            total_pii += pii.pii_redacted_count;
            formatted_parts.push(format!("[Page {}]\n{}", page.page_number, pii.masked_text));
            clean_pages.push(PageExtract {
                page_number: page.page_number,
                text: pii.masked_text,
            });
        }
        let formatted_text = if formatted_parts.is_empty() {
            let (no_inj, _) = scrub_untrusted_document_lines(&doc.formatted_text);
            let (pii, _) = redact_lease_pii_inner(&no_inj, &batch_names);
            total_pii += pii.pii_redacted_count;
            pii.masked_text
        } else {
            formatted_parts.join("\n\n")
        };
        let chars = formatted_text.chars().count();
        clean_docs.push(ExtractedDocument {
            name: doc.name.clone(),
            pages: clean_pages,
            formatted_text,
            chars,
            method: doc.method.clone(),
        });
    }

    (clean_docs, total_pii, batch_names)
}

fn clean_quote(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let masked = redact_lease_pii(&collapsed).masked_text;
    if masked.chars().count() <= max_chars {
        masked
    } else {
        let head: String = masked.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{}…", head.trim_end())
    }
}

fn build_cited_spans(docs: &[ExtractedDocument]) -> (Vec<CitedSpan>, Vec<CitedSpan>) {
    let mut single_lines = Vec::new();
    let mut two_line_windows = Vec::new();

    for doc in docs {
        if doc.pages.is_empty() && !doc.formatted_text.trim().is_empty() {
            let non_empty: Vec<&str> = doc
                .formatted_text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !(l.starts_with("[Page ") && l.ends_with(']')))
                .collect();
            for (line_idx, &line) in non_empty.iter().enumerate() {
                single_lines.push(CitedSpan {
                    doc_name: doc.name.clone(),
                    page: 1,
                    line_idx,
                    text: line.to_string(),
                });
            }
            for (line_idx, win) in non_empty.windows(2).enumerate() {
                two_line_windows.push(CitedSpan {
                    doc_name: doc.name.clone(),
                    page: 1,
                    line_idx,
                    text: format!("{} {}", win[0], win[1]),
                });
            }
            continue;
        }

        for page in &doc.pages {
            let non_empty: Vec<&str> = page
                .text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !(l.starts_with("[Page ") && l.ends_with(']')))
                .collect();
            for (line_idx, &line) in non_empty.iter().enumerate() {
                single_lines.push(CitedSpan {
                    doc_name: doc.name.clone(),
                    page: page.page_number,
                    line_idx,
                    text: line.to_string(),
                });
            }
            for (line_idx, win) in non_empty.windows(2).enumerate() {
                two_line_windows.push(CitedSpan {
                    doc_name: doc.name.clone(),
                    page: page.page_number,
                    line_idx,
                    text: format!("{} {}", win[0], win[1]),
                });
            }
        }
    }
    (single_lines, two_line_windows)
}

fn find_first_capture(
    re: &Regex,
    singles: &[CitedSpan],
    windows: &[CitedSpan],
) -> Option<(Vec<String>, DocPageCitation)> {
    for span in singles.iter().chain(windows.iter()) {
        if let Some(caps) = re.captures(&span.text) {
            let mut groups = Vec::with_capacity(caps.len());
            for i in 0..caps.len() {
                groups.push(
                    caps.get(i)
                        .map(|m| m.as_str().trim().to_string())
                        .unwrap_or_default(),
                );
            }
            return Some((
                groups,
                DocPageCitation {
                    doc_name: span.doc_name.clone(),
                    page: span.page,
                    quote: clean_quote(&span.text, 220),
                },
            ));
        }
    }
    None
}

fn find_first_capture_where<F>(
    re: &Regex,
    singles: &[CitedSpan],
    windows: &[CitedSpan],
    predicate: F,
) -> Option<(Vec<String>, DocPageCitation)>
where
    F: Fn(&str, &[String]) -> bool,
{
    for span in singles.iter().chain(windows.iter()) {
        if let Some(caps) = re.captures(&span.text) {
            let mut groups = Vec::with_capacity(caps.len());
            for i in 0..caps.len() {
                groups.push(
                    caps.get(i)
                        .map(|m| m.as_str().trim().to_string())
                        .unwrap_or_default(),
                );
            }
            if predicate(&span.text, &groups) {
                return Some((
                    groups,
                    DocPageCitation {
                        doc_name: span.doc_name.clone(),
                        page: span.page,
                        quote: clean_quote(&span.text, 220),
                    },
                ));
            }
        }
    }
    None
}

fn find_all_captures(
    re: &Regex,
    singles: &[CitedSpan],
    windows: &[CitedSpan],
) -> Vec<(Vec<String>, DocPageCitation)> {
    let mut out: Vec<(Vec<String>, DocPageCitation)> = Vec::new();
    let mut single_line_hits: HashMap<(String, u32, usize), usize> = HashMap::new();
    let mut seen_sigs: HashSet<String> = HashSet::new();

    for span in singles {
        if let Some(caps) = re.captures(&span.text) {
            let sig = format!("{}:{}:{}", span.doc_name, span.page, caps[0].to_lowercase());
            if !seen_sigs.insert(sig) {
                continue;
            }
            let mut groups = Vec::with_capacity(caps.len());
            for i in 0..caps.len() {
                groups.push(
                    caps.get(i)
                        .map(|m| m.as_str().trim().to_string())
                        .unwrap_or_default(),
                );
            }
            let idx = out.len();
            single_line_hits.insert((span.doc_name.clone(), span.page, span.line_idx), idx);
            out.push((
                groups,
                DocPageCitation {
                    doc_name: span.doc_name.clone(),
                    page: span.page,
                    quote: clean_quote(&span.text, 220),
                },
            ));
        }
    }

    for span in windows {
        let hit_first = single_line_hits.contains_key(&(span.doc_name.clone(), span.page, span.line_idx));
        let hit_second =
            single_line_hits.contains_key(&(span.doc_name.clone(), span.page, span.line_idx + 1));
        if hit_first || hit_second {
            continue;
        }
        if let Some(caps) = re.captures(&span.text) {
            let sig = format!("{}:{}:{}", span.doc_name, span.page, caps[0].to_lowercase());
            if !seen_sigs.insert(sig) {
                continue;
            }
            let mut groups = Vec::with_capacity(caps.len());
            for i in 0..caps.len() {
                groups.push(
                    caps.get(i)
                        .map(|m| m.as_str().trim().to_string())
                        .unwrap_or_default(),
                );
            }
            out.push((
                groups,
                DocPageCitation {
                    doc_name: span.doc_name.clone(),
                    page: span.page,
                    quote: clean_quote(&span.text, 220),
                },
            ));
        }
    }

    out
}

fn parse_money_usd(raw: &str) -> Option<f64> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let val = cleaned.parse::<f64>().ok()?;
    if val.is_finite() && val >= 0.0 {
        Some((val * 100.0).round() / 100.0)
    } else {
        None
    }
}

fn parse_pct(raw: &str) -> Option<f64> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let val = cleaned.parse::<f64>().ok()?;
    if val.is_finite() && (0.0..=100.0).contains(&val) {
        Some((val * 10.0).round() / 10.0)
    } else {
        None
    }
}

fn parse_word_or_number_u16(raw: &str) -> Option<u16> {
    let clean = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '(' | ')' | '.' | ','))
        .to_ascii_lowercase();
    if let Ok(n) = clean.parse::<u16>() {
        return Some(n);
    }
    match clean.as_str() {
        "zero" | "no" => Some(0),
        "one" | "a" | "an" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        "ten" => Some(10),
        "twelve" => Some(12),
        "fifteen" => Some(15),
        "eighteen" => Some(18),
        "twenty-four" | "twenty four" => Some(24),
        "thirty" => Some(30),
        "forty-five" | "forty five" => Some(45),
        "sixty" => Some(60),
        "ninety" => Some(90),
        _ => None,
    }
}

fn parse_word_or_number_f64(raw: &str) -> Option<f64> {
    let clean = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '(' | ')' | '.' | ','))
        .to_ascii_lowercase();
    if let Ok(n) = clean.parse::<f64>() {
        return if n.is_finite() { Some(n) } else { None };
    }
    match clean.as_str() {
        "half" => Some(0.5),
        "one" | "a" | "an" => Some(1.0),
        "one and a half" => Some(1.5),
        "two" => Some(2.0),
        "three" => Some(3.0),
        "four" => Some(4.0),
        _ => None,
    }
}

// =================================================================================================
// 2. Compiled Regex Library for Residential Lease Terms, Red Flags & Disclosures
// =================================================================================================

static MONTHLY_RENT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:(?:Total\s+)?Monthly\s+(?:Base\s+)?Rent|Base\s+(?:Monthly\s+)?Rent|Monthly\s+Rental\s+(?:Rate|Amount|Payment)|Rent\s+(?:shall\s+be|is|Amount))\s*(?:of|:|=|-)?\s*\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});
static MONTHLY_RENT_FALLBACK_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\brent\b[^\n$]{0,35}\$([0-9,]+(?:\.\d{1,2})?)\s*(?:per\s+month|/\s*mo(?:nth)?|monthly)")
        .unwrap()
});

static SECURITY_DEPOSIT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:Security\s+Deposit|Refundable\s+(?:Security\s+)?Deposit|Damage\s+Deposit)\s*(?:of|is|shall\s+be|:|=|-)?\s*\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});
static SECURITY_DEPOSIT_MULT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)Security\s+Deposit\s*(?:equal\s+to|of|is|shall\s+be|:)?\s*(one\s+and\s+a\s+half|one|two|three|1\.5|2\.5|[1-4])\s*(?:\([0-9.]+\))?\s*months?['’]?\s*(?:base\s+|monthly\s+)?rent",
    )
    .unwrap()
});
static NONREFUNDABLE_DEPOSIT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:non[- ]?refundable\s+security\s+deposit|security\s+deposit[^\n.]{0,55}non[- ]?refundable|forfeit(?:s|ed)?\s+(?:the\s+)?entire\s+security\s+deposit)",
    )
    .unwrap()
});

static PET_DEPOSIT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:Pet\s+(?:Security\s+)?Deposit|Non[- ]?Refundable\s+Pet\s+(?:Deposit|Fee)|One[- ]?Time\s+Pet\s+Fee)\s*(?:of|:|=|-)?\s*\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});
static PET_RENT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:(?:Monthly\s+)?Pet\s+Rent|Monthly\s+Pet\s+Fee)\s*(?:of|:|=|-)?\s*\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});
static PARKING_FEE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:(?:Monthly\s+)?(?:Assigned\s+|Garage\s+|Covered\s+|Reserved\s+)?Parking\s+(?:Fee|Rent|Charge)|Garage\s+(?:Parking\s+)?Fee)\s*(?:of|:|=|-)?\s*\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});
static RUBS_FEE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:RUBS(?:\s+(?:Admin(?:istrative)?|Billing|Service|Utility))?\s*(?:Fee|Charge)|Ratio\s+Utility\s+Billing[^\n$]{0,40}|Utility\s+(?:Admin(?:istrative)?|Billing|Service)\s+Fee)\s*(?:of|:|=|-)?\s*\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});
static TRASH_AMENITY_FEE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(Valet\s+Trash(?:\s+Fee)?|Mandatory\s+Trash(?:\s+Fee)?|Amenity\s+Fee|Package\s+Locker\s+Fee|Smart\s+Home\s+Fee|Mandatory\s+(?:Tech(?:nology)?|Cable|Internet|Media)\s+(?:Package|Fee)|Pest\s+Control\s+Fee|Common\s+Area\s+(?:Maintenance\s+)?Fee)[^\n$]{0,35}\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});
static ADMIN_APP_FEE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:Admin(?:istrative)?\s+Fee|Application\s+Fee|Lease\s+(?:Prep(?:aration)?|Initiation|Setup)\s+Fee|Move[- ]In\s+Fee)\s*(?:of|:|=|-)?\s*\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});

static LATE_FEE_AMT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:Late\s+(?:Payment\s+)?(?:Fee|Charge|Penalty))[^\n$]{0,45}\$([0-9,]+(?:\.\d{1,2})?)",
    )
    .unwrap()
});
static LATE_FEE_PCT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:Late\s+(?:Payment\s+)?(?:Fee|Charge|Penalty)[^\n%]{0,55}?([0-9]{1,2}(?:\.\d{1,2})?)\s*%|([0-9]{1,2}(?:\.\d{1,2})?)\s*%\s*(?:of\s+(?:the\s+)?(?:monthly\s+)?rent\s+)?(?:as\s+a\s+)?late\s+(?:fee|charge|penalty))",
    )
    .unwrap()
});
static DAILY_LATE_FEE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:late\s+(?:fee|charge)[^\n$]{0,45}\$([0-9,]+(?:\.\d{1,2})?)\s*(?:per\s+day|/\s*day|daily)|plus\s+\$([0-9,]+(?:\.\d{1,2})?)\s*(?:per\s+day|/\s*day|each\s+additional\s+day))",
    )
    .unwrap()
});

static NO_GRACE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:\bno\s+grace\s+period\b|\bzero\s+grace\s+period\b|\b0[- ]day\s+grace\s+period\b|late\s+if\s+not\s+(?:paid|received)\s+on\s+the\s+1st|considered\s+late\s+on\s+the\s+2nd)",
    )
    .unwrap()
});
static GRACE_DAYS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:grace\s+period\s*(?:of|:|is)?\s*(zero|one|two|three|four|five|six|seven|eight|nine|ten|[0-9]{1,2})\s*(?:\([0-9]{1,2}\))?\s*days?|([0-9]{1,2})[- ]day\s+grace\s+period|within\s+([0-9]{1,2})\s+days?\s+(?:of|after)\s+(?:the\s+)?due\s+date)",
    )
    .unwrap()
});
static GRACE_BY_DATE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:late\s+(?:fee|charge)|past\s+due|delinquent)[^\n]{0,65}(?:after|past|if\s+not\s+(?:paid|received)\s+by)\s+the\s+([0-9]{1,2})(?:st|nd|rd|th)\s*(?:day)?",
    )
    .unwrap()
});

static CONCESSION_MONTHS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(one|two|three|half|1\.5|0\.5|[1-3])\s*(?:\([0-9.]+\))?\s*months?['’]?\s*(?:of\s+)?free(?:\s+rent)?\b",
    )
    .unwrap()
});
static CONCESSION_WEEKS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(one|two|three|four|[1-6])\s*(?:\([0-9]+\))?\s*weeks?\s+free(?:\s+rent)?\b")
        .unwrap()
});
static CONCESSION_CREDIT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\$([0-9,]+(?:\.\d{1,2})?)\s*(?:move[- ]in\s+|rent\s+|signing\s+)?(?:concession|credit|discount)",
    )
    .unwrap()
});

static LEASE_TERM_MONTHS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:Lease\s+Term|Initial\s+Term|Term\s+of\s+(?:this\s+)?Lease)\s*(?:is|of|:|=|-)?\s*(?:(twelve|six|nine|fifteen|eighteen|twenty[- ]four|[0-9]{1,2})\s*(?:\(([0-9]{1,2})\))?\s*months?|(one|two|three|[1-3])\s*(?:\([1-3]\))?\s*years?)|([0-9]{1,2})[- ]month\s+(?:initial\s+)?(?:lease|term|rental)",
    )
    .unwrap()
});
static MONTH_TO_MONTH_TERM_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:Lease\s+Term|Tenancy)\s*(?:is|:)?\s*month[- ]to[- ]month").unwrap()
});

static AUTO_RENEWAL_POS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:automatically\s+renew(?:s|ed)?|auto[- ]?renew(?:al|s)?|evergreen\s+renewal|shall\s+renew\s+for\s+an?\s+(?:additional|successive)\s+(?:12[- ]month|one[- ]year|full\s+lease)\s+term)",
    )
    .unwrap()
});
static AUTO_RENEWAL_NEG_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:shall\s+not\s+automatically\s+renew|does\s+not\s+auto[- ]?renew|no\s+automatic\s+renewal)",
    )
    .unwrap()
});

static MOVE_OUT_NOTICE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:(thirty|forty[- ]five|sixty|ninety|[0-9]{2,3})\s*(?:\(([0-9]{2,3})\))?\s*[- ]?days?['’]?\s*(?:prior\s+|advance\s+)?(?:written\s+)?notice\s+(?:to\s+vacate|of\s+(?:non[- ]?renewal|intent\s+to\s+vacate|termination|move[- ]?out)|prior\s+to\s+(?:the\s+)?(?:end|expiration|move[- ]?out))|(?:move[- ]?out|non[- ]?renewal|termination|vacate)\s+notice[^\n]{0,45}(thirty|forty[- ]five|sixty|ninety|[0-9]{2,3})\s*days?)",
    )
    .unwrap()
});

static RENTERS_INSURANCE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:renter['’]?s?\s+insurance|personal\s+liability\s+(?:insurance|coverage))[^\n$]{0,75}\$([0-9,]+)",
    )
    .unwrap()
});

// Red-flag clause detectors
static EARLY_TERM_ACCEL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:accelerat(?:e|ion)\s+(?:of\s+)?(?:all\s+)?remaining\s+rent|entire\s+remaining\s+(?:balance\s+of\s+)?rent\s+(?:shall\s+become\s+)?immediately\s+due|responsible\s+for\s+(?:100%|all)\s+(?:of\s+the\s+)?remaining\s+(?:monthly\s+)?rent\s+(?:with\s+no\s+duty\s+to\s+mitigate|for\s+the\s+entire\s+balance))",
    )
    .unwrap()
});
static EARLY_TERM_PENALTY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:early\s+termination(?:\s+fee|\s+penalty|\s+charge)?|break(?:ing)?\s+(?:the\s+)?lease|buy[- ]?out\s+fee|liquidated\s+damages)[^\n]{0,120}(?:(two|three|four|[2-6])\s*(?:\([2-6]\))?\s*months?['’]?\s*rent|\$([0-9,]+)|([2-6]00)\s*%)",
    )
    .unwrap()
});

static HABITABILITY_WAIVER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:waiv(?:e|es|ing)\s+(?:the\s+)?(?:implied\s+)?warranty\s+of\s+habitability|accept(?:s|ed)?\s+(?:the\s+)?premises\s+['\x22“”]?as[- ]is['\x22“”]?\s+and\s+(?:waives|disclaims|assumes\s+all\s+(?:repair|maintenance))|waives\s+(?:all\s+)?(?:claims|rights)\s+(?:regarding|for)\s+habitability|tenant\s+(?:is\s+)?solely\s+responsible\s+for\s+all\s+(?:structural|roof|plumbing|heating|major)\s+repairs)",
    )
    .unwrap()
});
static JURY_WAIVER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:waiv(?:e|es|er\s+of)\s+(?:any\s+|all\s+|their\s+|the\s+)?right\s+to\s+(?:a\s+)?(?:trial\s+by\s+jury|jury\s+trial)|waiver\s+of\s+jury\s+trial)",
    )
    .unwrap()
});
static NEGLIGENCE_INDEMNITY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:indemnify\s+and\s+hold\s+(?:landlord|lessor|owner)\s+harmless[^\n.]{0,90}(?:landlord['’]?s?\s+own\s+negligence|regardless\s+of\s+(?:fault|negligence)|sole\s+negligence)|landlord\s+shall\s+not\s+be\s+liable\s+for\s+any\s+(?:injury|loss|damage)[^\n.]{0,80}(?:even\s+if\s+caused\s+by\s+(?:landlord['’]?s?\s+)?negligence|from\s+any\s+cause\s+whatsoever))",
    )
    .unwrap()
});
static CONFESSION_OR_SELF_HELP_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:confession\s+of\s+judgment|cognovit|landlord\s+may\s+(?:change\s+(?:the\s+)?locks|shut\s+off\s+utilities|remove\s+tenant['’]?s?\s+belongings)\s+without\s+(?:court\s+order|judicial\s+process|notice)|tenant\s+waives\s+(?:all\s+)?statutory\s+(?:eviction\s+)?notices?)",
    )
    .unwrap()
});
static NEGATION_GUARD_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:does\s+not\s+waive|shall\s+not\s+waive|nothing\s+herein\s+(?:waives|shall\s+be\s+construed\s+to\s+waive))\b")
        .unwrap()
});

static ENTRY_NO_NOTICE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:landlord|owner|management|agent)\s+(?:may|reserves\s+the\s+right\s+to)\s+enter\s+(?:the\s+)?(?:premises|unit|property)[^\n.]{0,90}(?:at\s+any\s+time\s+without\s+(?:prior\s+)?notice|without\s+(?:prior\s+|advance\s+)?notice|upon\s+demand\s+without\s+notice)",
    )
    .unwrap()
});
static ENTRY_HOURS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:right\s+of\s+entry|landlord\s+(?:may\s+)?enter|entry\s+by\s+landlord|access\s+to\s+(?:the\s+)?(?:premises|unit))[^\n.]{0,90}?([0-9]{1,2})\s*[- ]?hours?['’]?\s*(?:prior\s+|advance\s+)?(?:written\s+|verbal\s+)?notice|([0-9]{1,2})\s*[- ]?hours?['’]?\s*(?:prior\s+|advance\s+)?(?:written\s+)?notice\s+(?:prior\s+to|before)\s+(?:landlord\s+)?(?:enter(?:ing)?|entry)",
    )
    .unwrap()
});

static UNILATERAL_FEE_CHANGE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:landlord|management)\s+(?:may|reserves\s+the\s+right\s+to)\s+(?:modify|change|increase|add)\s+(?:any\s+)?(?:fees|charges|utilities|rules|terms)[^\n.]{0,80}(?:at\s+any\s+time|sole\s+discretion|without\s+(?:tenant['’]?s?\s+consent|prior\s+notice))",
    )
    .unwrap()
});
static SUBLET_ROOMMATE_BAN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:no\s+sublet(?:ting)?|sublet(?:ting)?\s+(?:or\s+assignment\s+)?(?:is\s+)?(?:strictly\s+)?prohibited|may\s+not\s+sublease|no\s+overnight\s+guests?\s+(?:for\s+)?(?:more|exceeding)\s+than\s+[0-9]{1,2}\s+(?:consecutive\s+)?(?:days|nights)|additional\s+occupants?\s+strictly\s+prohibited)",
    )
    .unwrap()
});
static PET_OR_SMOKING_BAN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:no\s+pets\s+(?:allowed|permitted)|pets\s+are\s+strictly\s+prohibited|smoking\s+(?:and\s+vaping\s+)?(?:is\s+)?strictly\s+prohibited[^\n.]{0,80})",
    )
    .unwrap()
});
static PORTAL_FEE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:mandatory\s+online\s+portal|convenience\s+fee\s+of\s+\$[0-9,.]+|electronic\s+payment\s+only[^\n.]{0,60}(?:fee|charge))",
    )
    .unwrap()
});

// Public-record cross-check detectors on lease text
static RENT_CONTROL_EXEMPT_CLAIM_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:(?:property|premises|unit|tenancy|lease)\s+is\s+(?:hereby\s+)?(?:exempt|excluded)\s+from\s+(?:the\s+)?(?:California\s+Tenant\s+Protection\s+Act|AB\s*[-]?\s*1482|rent\s+control|rent\s+stabilization|local\s+rent\s+ordinance|just\s+cause)|not\s+subject\s+to\s+(?:the\s+)?(?:rent\s+(?:limits?|caps?|control|stabilization)|AB\s*[-]?\s*1482|just\s+cause)|AB\s*[-]?\s*1482\s+exemption|exempt\s+from\s+rent\s+control)",
    )
    .unwrap()
});
static RENT_CONTROL_NOTICE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:AB\s*[-]?\s*1482|Tenant\s+Protection\s+Act|Civil\s+Code\s+§?\s*1946\.2|Civil\s+Code\s+§?\s*1947\.12|rent\s+stabilization\s+rider|DHCR|rent\s+control\s+ordinance)\b",
    )
    .unwrap()
});
static LEAD_PAINT_MENTION_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:lead[- ]based\s+paint|protect\s+your\s+family\s+from\s+lead|42\s+U\.?S\.?C\.?\s*§?\s*4852d|lead\s+hazard\s+disclosure|EPA\s+lead\s+pamphlet)\b",
    )
    .unwrap()
});
static FLOOD_DISCLOSURE_MENTION_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:flood\s+(?:hazard|zone|plain|risk)\s+disclosure|special\s+flood\s+hazard\s+area|FEMA\s+flood|located\s+in\s+a\s+flood\s+(?:zone|hazard)|flooding\s+disclosure)\b",
    )
    .unwrap()
});
static FORECLOSURE_DISCLOSURE_MENTION_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:notice\s+of\s+default|foreclosure\s+(?:disclosure|proceedings?|pending)|pre[- ]?foreclosure|trustee['’]?s?\s+sale)\b",
    )
    .unwrap()
});
static HOA_MENTION_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(?:HOA|homeowners?\s+association|CC&Rs?|condominium\s+rules|association\s+rules\s+and\s+regulations|bylaws)\b",
    )
    .unwrap()
});

// =================================================================================================
// 3. Report JSON Helpers (Safely Handle Both Top-Level and `modules.<key>.data` Shapes)
// =================================================================================================

fn unwrap_data(v: &Value) -> &Value {
    if let Some(d) = v.get("data") {
        if d.is_object() || d.is_array() {
            return d;
        }
    }
    v
}

fn extract_section<'a>(report: &'a Value, key: &str) -> &'a Value {
    if let Some(m) = report.pointer(&format!("/modules/{key}/data")) {
        if m.is_object() {
            return m;
        }
    }
    if let Some(m) = report.pointer(&format!("/modules/{key}")) {
        let u = unwrap_data(m);
        if u.is_object() {
            return u;
        }
    }
    if let Some(top) = report.get(key) {
        let u = unwrap_data(top);
        if u.is_object() {
            return u;
        }
    }
    &Value::Null
}

fn val_str<'a>(v: Option<&'a Value>) -> Option<&'a str> {
    v.and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn val_i32(v: Option<&Value>) -> Option<i32> {
    v.and_then(|x| {
        x.as_i64()
            .map(|n| n as i32)
            .or_else(|| x.as_f64().map(|f| f.round() as i32))
            .or_else(|| x.as_str().and_then(|s| s.trim().parse::<i32>().ok()))
    })
}

fn val_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| {
        x.as_f64()
            .or_else(|| x.as_i64().map(|n| n as f64))
            .or_else(|| x.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    })
    .filter(|f| f.is_finite())
}

fn resolve_state_city(
    report: Option<&Value>,
    state_override: Option<&str>,
    city_override: Option<&str>,
) -> (String, String) {
    let geo = report
        .map(|r| extract_section(r, "geo"))
        .unwrap_or(&Value::Null);
    let facts = report
        .map(|r| extract_section(r, "facts"))
        .unwrap_or(&Value::Null);

    let state = state_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| val_str(geo.get("state")))
        .or_else(|| val_str(facts.get("state")))
        .unwrap_or("")
        .to_ascii_uppercase();

    let city = city_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| val_str(geo.get("place")))
        .or_else(|| val_str(geo.get("city")))
        .or_else(|| val_str(facts.get("city")))
        .unwrap_or("")
        .to_string();

    (state, city)
}

fn extract_year_built_and_property_type(report: Option<&Value>) -> (Option<i32>, Option<String>) {
    let Some(r) = report else {
        return (None, None);
    };
    let facts = extract_section(r, "facts");
    let year_built = val_i32(facts.get("yearBuilt"))
        .or_else(|| val_i32(facts.pointer("/buildingRegister/yearBuilt")))
        .or_else(|| val_i32(facts.pointer("/countyRecords/buildingRecord/yearBuilt")))
        .filter(|&y| (1750..=2035).contains(&y));

    let property_type = val_str(facts.get("propertyType"))
        .or_else(|| val_str(facts.get("homeType")))
        .or_else(|| val_str(facts.pointer("/buildingRegister/propertyType")))
        .map(String::from);

    (year_built, property_type)
}

// =================================================================================================
// 4. Utility Clause Parsing (Tenant vs Landlord Responsibility)
// =================================================================================================

fn detect_utility_tokens(clause: &str) -> Vec<String> {
    let low = clause.to_ascii_lowercase();
    let pairs: &[(&[&str], &str)] = &[
        (&["electricity", "electric", "power"], "electric"),
        (&["natural gas", " gas", "gas,", "gas.", "gas;", "gas/"], "gas"),
        (&["water"], "water"),
        (&["sewer", "wastewater"], "sewer"),
        (&["trash", "garbage", "refuse", "recycling"], "trash"),
        (&["heat", "heating"], "heat"),
        (&["internet", "wi-fi", "wifi", "broadband"], "internet"),
        (&["cable", "tv"], "cable"),
        (&["landscaping", "lawn", "gardening"], "landscaping"),
        (&["pest control", "extermination"], "pest_control"),
    ];
    let mut out = Vec::new();
    for (patterns, canonical) in pairs {
        if patterns.iter().any(|p| low.contains(p)) && !out.iter().any(|x| x == canonical) {
            out.push((*canonical).to_string());
        }
    }
    if out.is_empty() && low.contains("all utilities") {
        for u in ["electric", "gas", "water", "sewer", "trash", "internet"] {
            out.push(u.to_string());
        }
    }
    out
}

fn extract_utility_responsibilities(
    singles: &[CitedSpan],
    windows: &[CitedSpan],
) -> (Vec<String>, Vec<String>, Option<DocPageCitation>) {
    let mut tenant_pays: Vec<String> = Vec::new();
    let mut landlord_pays: Vec<String> = Vec::new();
    let mut first_cit: Option<DocPageCitation> = None;

    for span in singles {
        let low_full = span.text.to_ascii_lowercase();
        if !(low_full.contains("utilit")
            || low_full.contains("water")
            || low_full.contains("electric")
            || low_full.contains("trash")
            || low_full.contains("sewer")
            || low_full.contains("gas"))
        {
            continue;
        }
        // Split on sentence / semicolon boundaries so "Landlord pays water; Tenant pays electric" stays crisp.
        for clause in span.text.split([';', '.']) {
            let c_trim = clause.trim();
            if c_trim.len() < 8 {
                continue;
            }
            let cl = c_trim.to_ascii_lowercase();
            let landlord_clause = (cl.contains("landlord")
                || cl.contains("owner")
                || cl.contains("lessor")
                || cl.contains("included in rent")
                || cl.contains("included in the rent")
                || cl.contains("included in monthly rent"))
                && (cl.contains("pay")
                    || cl.contains("provid")
                    || cl.contains("includ")
                    || cl.contains("responsib")
                    || cl.contains("cover"));
            let tenant_clause = (cl.contains("tenant")
                || cl.contains("resident")
                || cl.contains("lessee")
                || cl.contains("renter"))
                && (cl.contains("pay")
                    || cl.contains("responsib")
                    || cl.contains("account")
                    || cl.contains("service"));

            if landlord_clause && !tenant_clause {
                let toks = detect_utility_tokens(c_trim);
                if !toks.is_empty() {
                    if first_cit.is_none() {
                        first_cit = Some(DocPageCitation {
                            doc_name: span.doc_name.clone(),
                            page: span.page,
                            quote: clean_quote(&span.text, 220),
                        });
                    }
                    for t in toks {
                        if !landlord_pays.contains(&t) {
                            landlord_pays.push(t);
                        }
                    }
                }
            } else if tenant_clause && !landlord_clause {
                let toks = detect_utility_tokens(c_trim);
                if !toks.is_empty() {
                    if first_cit.is_none() {
                        first_cit = Some(DocPageCitation {
                            doc_name: span.doc_name.clone(),
                            page: span.page,
                            quote: clean_quote(&span.text, 220),
                        });
                    }
                    for t in toks {
                        if !tenant_pays.contains(&t) {
                            tenant_pays.push(t);
                        }
                    }
                }
            }
        }
    }

    // Fallback to 2-line windows only if single lines found nothing
    if tenant_pays.is_empty() && landlord_pays.is_empty() {
        for span in windows {
            let cl = span.text.to_ascii_lowercase();
            if cl.contains("included in rent") || cl.contains("landlord pays") {
                for t in detect_utility_tokens(&span.text) {
                    if !landlord_pays.contains(&t) {
                        landlord_pays.push(t);
                    }
                }
                if !landlord_pays.is_empty() && first_cit.is_none() {
                    first_cit = Some(DocPageCitation {
                        doc_name: span.doc_name.clone(),
                        page: span.page,
                        quote: clean_quote(&span.text, 220),
                    });
                }
            } else if cl.contains("tenant pays") || cl.contains("tenant is responsible for") {
                for t in detect_utility_tokens(&span.text) {
                    if !tenant_pays.contains(&t) {
                        tenant_pays.push(t);
                    }
                }
                if !tenant_pays.is_empty() && first_cit.is_none() {
                    first_cit = Some(DocPageCitation {
                        doc_name: span.doc_name.clone(),
                        page: span.page,
                        quote: clean_quote(&span.text, 220),
                    });
                }
            }
        }
    }

    // Remove any token claimed by landlord from tenant list if "all utilities" caused overlap
    tenant_pays.retain(|t| !landlord_pays.contains(t));

    (tenant_pays, landlord_pays, first_cit)
}

// =================================================================================================
// 5. Public-Record Cross-Check Engine
// =================================================================================================

fn run_public_record_cross_checks(
    singles: &[CitedSpan],
    windows: &[CitedSpan],
    full_text: &str,
    report: Option<&Value>,
    protections: &TenantProtectionProfile,
    year_built: Option<i32>,
    property_type: Option<&str>,
) -> Vec<LeaseCrossCheck> {
    let mut checks: Vec<LeaseCrossCheck> = Vec::new();
    let Some(rep) = report else {
        // Still run pre-1978 check only if year_built was somehow known (otherwise report is None).
        return checks;
    };

    // 1. Rent-Control / AB 1482 / Rent Stabilization Exemption Mismatch
    let rc_exempt_hit = find_first_capture(&RENT_CONTROL_EXEMPT_CLAIM_RE, singles, windows);
    let rc_status = protections.rent_control_status.as_str();
    let rc_program = protections
        .rent_control_program
        .as_deref()
        .unwrap_or("state/local rent stabilization");

    if let Some((_, cit)) = rc_exempt_hit {
        if rc_status == "likely_covered" || protections.rent_control_applicable == Some(true) {
            let evidence = format!(
                "Public records show yearBuilt={}, propertyType={}, jurisdiction={} {} -> {} ({}).",
                year_built
                    .map(|y| y.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                property_type.unwrap_or("unspecified"),
                protections.city,
                protections.state,
                rc_program,
                protections
                    .annual_cap_formula
                    .as_deref()
                    .unwrap_or("statutory rent cap")
            );
            checks.push(LeaseCrossCheck {
                code: "rent_control_mismatch".to_string(),
                severity: "high".to_string(),
                status: "conflict".to_string(),
                title: format!(
                    "Lease Claims Rent-Control Exemption, But Public Records Indicate Likely Coverage ({rc_program})"
                ),
                detail: format!(
                    "The uploaded lease asserts exemption from rent control / rent stabilization, but property records (year built {}, type {}) indicate likely coverage under {}. Verify statutory exemption prerequisites (building age, unit count, and corporate/REIT ownership status) before signing.",
                    year_built
                        .map(|y| y.to_string())
                        .unwrap_or_else(|| "unknown".into()),
                    property_type.unwrap_or("unspecified"),
                    rc_program
                ),
                public_record_evidence: evidence,
                citation: Some(cit),
            });
        } else if rc_status == "conditional" {
            checks.push(LeaseCrossCheck {
                code: "rent_control_exemption_verify".to_string(),
                severity: "medium".to_string(),
                status: "verify".to_string(),
                title: format!(
                    "Verify Rent-Control Exemption Claim ({rc_program} — Conditional Coverage)"
                ),
                detail: format!(
                    "The lease claims exemption from {}, which is only valid if strict statutory conditions are met (e.g., non-corporate / non-REIT ownership for single-family homes or condos, plus exact statutory notice language). Confirm landlord entity vesting against county assessor records.",
                    rc_program
                ),
                public_record_evidence: format!(
                    "yearBuilt={}, propertyType={}, status={rc_status}",
                    year_built
                        .map(|y| y.to_string())
                        .unwrap_or_else(|| "unknown".into()),
                    property_type.unwrap_or("unspecified")
                ),
                citation: Some(cit),
            });
        }
    } else if (rc_status == "likely_covered" || protections.rent_control_applicable == Some(true))
        && !RENT_CONTROL_NOTICE_RE.is_match(full_text)
    {
        checks.push(LeaseCrossCheck {
            code: "rent_control_notice_omitted".to_string(),
            severity: "medium".to_string(),
            status: "missing_disclosure".to_string(),
            title: format!("Statutory Rent-Control / Just-Cause Notice Not Found ({rc_program})"),
            detail: format!(
                "Public records indicate this property is likely covered by {}, yet the uploaded lease omits statutory rent-cap / just-cause protection notice language.",
                rc_program
            ),
            public_record_evidence: format!(
                "yearBuilt={}, propertyType={}, program={rc_program}",
                year_built
                    .map(|y| y.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                property_type.unwrap_or("unspecified")
            ),
            citation: None,
        });
    }

    // 2. Active Pre-Foreclosure / NOD / NTS / Tax Lien / Court Distress
    let tlr = extract_section(rep, "titleLegalRadar");
    let facts = extract_section(rep, "facts");
    let fc_distress = tlr.get("foreclosureAndDistress").unwrap_or(&Value::Null);
    let is_actively_distressed = fc_distress
        .get("isActivelyDistressed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let distress_stage = val_str(fc_distress.get("distressStage"))
        .unwrap_or("")
        .to_ascii_lowercase();
    let stage_signals_distress = distress_stage.contains("nod")
        || distress_stage.contains("nts")
        || distress_stage.contains("foreclosure")
        || distress_stage.contains("preforeclosure")
        || distress_stage.contains("pre_foreclosure")
        || distress_stage.contains("tax_delinquen")
        || distress_stage.contains("tax_lien")
        || distress_stage.contains("auction")
        || distress_stage.contains("default");
    let has_active_filing = fc_distress
        .get("activeFiling")
        .map(|v| !v.is_null() && v.as_str().map(|s| !s.trim().is_empty()).unwrap_or(true))
        .unwrap_or(false);

    let facts_fc_distressed = facts
        .pointer("/foreclosure/isDistressed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || val_str(facts.pointer("/foreclosure/status"))
            .map(|s| {
                let l = s.to_ascii_lowercase();
                l.contains("nod")
                    || l.contains("nts")
                    || l.contains("foreclosure")
                    || l.contains("default")
                    || l.contains("auction")
            })
            .unwrap_or(false);

    let critical_lien_notes: Vec<String> = tlr
        .pointer("/recordedLiensAndEncumbrances/flags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|f| {
                    let sev = val_str(f.get("severity")).unwrap_or("").to_ascii_lowercase();
                    let cat = val_str(f.get("category")).unwrap_or("").to_ascii_lowercase();
                    let title = val_str(f.get("title")).unwrap_or("").to_ascii_lowercase();
                    sev == "critical"
                        || cat.contains("tax")
                        || cat.contains("foreclosure")
                        || title.contains("tax lien")
                        || title.contains("delinquen")
                        || title.contains("notice of default")
                })
                .filter_map(|f| val_str(f.get("title")).or_else(|| val_str(f.get("summary"))))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let docket_hits = tlr
        .pointer("/litigationAndDockets/docketHitCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    if is_actively_distressed
        || stage_signals_distress
        || has_active_filing
        || facts_fc_distressed
        || !critical_lien_notes.is_empty()
        || docket_hits > 0
    {
        let lease_discloses_fc = FORECLOSURE_DISCLOSURE_MENTION_RE.is_match(full_text);
        let mut evidence_parts = Vec::new();
        if !distress_stage.is_empty() && distress_stage != "none" && distress_stage != "clear" {
            evidence_parts.push(format!("distressStage={distress_stage}"));
        }
        if is_actively_distressed {
            evidence_parts.push("isActivelyDistressed=true".to_string());
        }
        if has_active_filing {
            if let Some(ft) = fc_distress
                .pointer("/activeFiling/type")
                .or_else(|| fc_distress.pointer("/activeFiling/filingType"))
                .and_then(|v| v.as_str())
            {
                evidence_parts.push(format!("activeFiling={ft}"));
            } else {
                evidence_parts.push("activeFiling present".to_string());
            }
        }
        if !critical_lien_notes.is_empty() {
            evidence_parts.push(format!("liens=[{}]", critical_lien_notes.join("; ")));
        }
        if docket_hits > 0 {
            evidence_parts.push(format!("courtDocketHits={docket_hits}"));
        }

        checks.push(LeaseCrossCheck {
            code: "active_foreclosure_or_distress".to_string(),
            severity: "high".to_string(),
            status: "conflict".to_string(),
            title: if lease_discloses_fc {
                "Active Pre-Foreclosure / Tax Lien / Court Distress on Property (Verify PTFA Rights)"
                    .to_string()
            } else {
                "Active Pre-Foreclosure / Tax Delinquency / Court Distress Undisclosed in Lease"
                    .to_string()
            },
            detail: format!(
                "Public title and legal records show active distress signals on this property while a lease is being executed{}. Under the federal Protecting Tenants at Foreclosure Act (PTFA) and state foreclosure-disclosure laws (e.g., CA Civ. Code § 2924.85), verify mortgage/tax standing in writing and confirm your security deposit protection before paying move-in funds.",
                if lease_discloses_fc {
                    " (foreclosure terms appear in the lease)"
                } else {
                    ", yet the uploaded lease contains no foreclosure/NOD disclosure"
                }
            ),
            public_record_evidence: evidence_parts.join(", "),
            citation: None,
        });
    }

    // 3. Open Code Enforcement / Unpermitted Unit Signals
    let permits_mod = extract_section(rep, "permitsAndCondition");
    let cond_mod = extract_section(rep, "condition");
    let capex_mod = extract_section(rep, "capex");

    let open_ce_count: usize = [
        permits_mod.pointer("/codeEnforcement/openCount").and_then(|v| v.as_u64()),
        permits_mod.pointer("/capex/codeEnforcement/openCount").and_then(|v| v.as_u64()),
        permits_mod.get("openViolations").and_then(|v| v.as_u64()),
        cond_mod.pointer("/codeEnforcement/openCount").and_then(|v| v.as_u64()),
        cond_mod.pointer("/capex/codeEnforcement/openCount").and_then(|v| v.as_u64()),
        cond_mod.get("openViolations").and_then(|v| v.as_u64()),
        capex_mod.pointer("/codeEnforcement/openCount").and_then(|v| v.as_u64()),
        facts.pointer("/disclosures/codeEnforcement/openCount").and_then(|v| v.as_u64()),
        tlr.pointer("/litigationAndDockets/codeEnforcement/openCount").and_then(|v| v.as_u64()),
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(0) as usize;

    let has_open_violation_flag = [
        permits_mod.pointer("/codeEnforcement/hasOpenViolation"),
        permits_mod.pointer("/capex/codeEnforcement/hasOpenViolation"),
        cond_mod.pointer("/codeEnforcement/hasOpenViolation"),
        cond_mod.pointer("/capex/codeEnforcement/hasOpenViolation"),
        capex_mod.pointer("/codeEnforcement/hasOpenViolation"),
        facts.pointer("/disclosures/codeEnforcement/hasOpenViolation"),
    ]
    .into_iter()
    .flatten()
    .any(|v| v.as_bool() == Some(true));

    let mut open_ce_items_count = 0usize;
    let mut ce_descriptions: Vec<String> = Vec::new();
    for arr_opt in [
        permits_mod.pointer("/codeEnforcement/items").and_then(|v| v.as_array()),
        permits_mod.get("codeEnforcementItems").and_then(|v| v.as_array()),
        cond_mod.pointer("/codeEnforcement/items").and_then(|v| v.as_array()),
        facts.get("codeEnforcement").and_then(|v| v.as_array()),
    ] {
        if let Some(arr) = arr_opt {
            for item in arr {
                let is_open = item.get("open").and_then(|v| v.as_bool()).unwrap_or_else(|| {
                    val_str(item.get("status"))
                        .map(|s| {
                            let l = s.to_ascii_lowercase();
                            l.contains("open") || l.contains("active") || l.contains("pending")
                        })
                        .unwrap_or(false)
                });
                if is_open {
                    open_ce_items_count += 1;
                    if let Some(desc) = val_str(item.get("description"))
                        .or_else(|| val_str(item.get("title")))
                        .or_else(|| val_str(item.get("violation")))
                    {
                        if ce_descriptions.len() < 3 && !ce_descriptions.iter().any(|d| d == desc) {
                            ce_descriptions.push(desc.to_string());
                        }
                    }
                }
            }
        }
    }
    if has_open_violation_flag && ce_descriptions.is_empty() {
        for note in [
            val_str(permits_mod.pointer("/codeEnforcement/note")),
            val_str(cond_mod.pointer("/codeEnforcement/note")),
            val_str(capex_mod.pointer("/codeEnforcement/note")),
        ]
        .into_iter()
        .flatten()
        {
            if ce_descriptions.len() < 2 && !ce_descriptions.iter().any(|d| d == note) {
                ce_descriptions.push(note.to_string());
            }
        }
    }
    let total_open_ce = open_ce_count
        .max(open_ce_items_count)
        .max(if has_open_violation_flag { 1 } else { 0 });

    let mut unpermitted_signals: Vec<String> = [
        permits_mod.get("unpermittedFlags"),
        permits_mod.get("unpermittedWork"),
        permits_mod.get("unpermittedSignals"),
        cond_mod.get("unpermittedFlags"),
    ]
    .into_iter()
    .flatten()
    .flat_map(|v| {
        if let Some(arr) = v.as_array() {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect::<Vec<_>>()
        } else if v.as_bool() == Some(true) {
            vec!["Unpermitted conversion / work flagged in permits module".to_string()]
        } else if let Some(s) = v.as_str().filter(|s| !s.trim().is_empty()) {
            vec![s.to_string()]
        } else {
            Vec::new()
        }
    })
    .collect();

    // Live `permits_condition.rs` emits `unpermittedAreaScreen.potentialUnpermittedArea`
    // (at root of `permitsAndCondition` / `condition` / `capex` or nested under `/capex/...`)
    for screen_opt in [
        permits_mod.get("unpermittedAreaScreen"),
        permits_mod.pointer("/capex/unpermittedAreaScreen"),
        cond_mod.get("unpermittedAreaScreen"),
        cond_mod.pointer("/capex/unpermittedAreaScreen"),
        capex_mod.get("unpermittedAreaScreen"),
    ] {
        if let Some(screen) = screen_opt {
            if screen
                .get("potentialUnpermittedArea")
                .and_then(|v| v.as_bool())
                == Some(true)
            {
                let risk = val_str(screen.get("riskLevel")).unwrap_or("elevated");
                let delta_note = screen
                    .get("mlsMinusAssessorSqft")
                    .and_then(|v| v.as_i64())
                    .map(|d| format!(" (+{d} sqft MLS vs. assessor discrepancy without addition permit)"))
                    .or_else(|| {
                        screen
                            .get("footprintMinusAssessorSqft")
                            .and_then(|v| v.as_i64())
                            .map(|d| format!(" (+{d} sqft building footprint vs. assessor discrepancy)"))
                    })
                    .unwrap_or_default();
                let sig = format!(
                    "potentialUnpermittedArea=true (riskLevel={risk}){delta_note}"
                );
                if !unpermitted_signals.iter().any(|s| s == &sig) {
                    unpermitted_signals.push(sig);
                }
            }
        }
    }

    let permit_notes_unpermitted = [
        val_str(permits_mod.get("permitNotes")),
        val_str(facts.get("permitNotes")),
    ]
    .into_iter()
    .flatten()
    .any(|s| {
        let l = s.to_ascii_lowercase();
        l.contains("unpermitted adu")
            || l.contains("unpermitted conversion")
            || l.contains("unpermitted unit")
            || l.contains("illegal unit")
    });

    if total_open_ce > 0 || !unpermitted_signals.is_empty() || permit_notes_unpermitted {
        let mut ev = Vec::new();
        if total_open_ce > 0 {
            ev.push(format!("openCodeViolations={total_open_ce}"));
        }
        if !ce_descriptions.is_empty() {
            ev.push(format!("cases=[{}]", ce_descriptions.join("; ")));
        }
        if !unpermitted_signals.is_empty() {
            ev.push(format!("unpermitted=[{}]", unpermitted_signals.join("; ")));
        } else if permit_notes_unpermitted {
            ev.push("permitNotes indicate possible unpermitted ADU/unit conversion".to_string());
        }

        checks.push(LeaseCrossCheck {
            code: "code_enforcement_or_unpermitted".to_string(),
            severity: "high".to_string(),
            status: "conflict".to_string(),
            title: if total_open_ce > 0 && (!unpermitted_signals.is_empty() || permit_notes_unpermitted) {
                format!("Open Code Enforcement Violations ({total_open_ce}) & Unpermitted Unit Signal")
            } else if total_open_ce > 0 {
                format!("Open Municipal Code Enforcement Violation(s) Detected ({total_open_ce})")
            } else {
                "Potential Unpermitted ADU / Conversion Flagged in Permit Records".to_string()
            },
            detail: "Municipal permit and code-enforcement records show open violation(s) or unpermitted residential conversion signals. Renting an unpermitted unit or a property with unresolved habitability/building code violations can expose tenants to sudden vacate orders, utility shutoffs, or disputed lease enforceability. Require a Certificate of Occupancy and proof of violation clearance before signing.".to_string(),
            public_record_evidence: ev.join(", "),
            citation: None,
        });
    }

    // 4. Pre-1978 Federal Lead-Based Paint Disclosure
    let pre_1978 = year_built.map(|y| y < 1978).unwrap_or(false)
        || protections.lead_paint_disclosure_required;
    if pre_1978 {
        let has_lead = LEAD_PAINT_MENTION_RE.is_match(full_text);
        if !has_lead {
            checks.push(LeaseCrossCheck {
                code: "lead_paint_disclosure_missing".to_string(),
                severity: "high".to_string(),
                status: "missing_disclosure".to_string(),
                title: format!(
                    "Pre-1978 Property (Built {}) Missing Federal Lead-Based Paint Disclosure",
                    year_built
                        .map(|y| y.to_string())
                        .unwrap_or_else(|| "pre-1978".into())
                ),
                detail: "Federal law (42 U.S.C. § 4852d) mandates that landlords of housing built before 1978 provide a signed Lead-Based Paint Disclosure and the EPA \"Protect Your Family From Lead in Your Home\" pamphlet before lease execution. Neither was found in the uploaded lease text.".to_string(),
                public_record_evidence: format!(
                    "yearBuilt={}",
                    year_built
                        .map(|y| y.to_string())
                        .unwrap_or_else(|| "<1978".into())
                ),
                citation: None,
            });
        }
    }

    // 5. FEMA SFHA Flood Zone Disclosure
    let hazards = extract_section(rep, "hazards");
    let flood_zone = val_str(hazards.pointer("/flood/zone"))
        .or_else(|| val_str(hazards.get("floodZone")));
    let is_sfha = hazards
        .pointer("/flood/sfha")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || flood_zone
            .map(|z| {
                let u = z.to_ascii_uppercase();
                u.starts_with('A') || u.starts_with('V')
            })
            .unwrap_or(false);

    if is_sfha && !FLOOD_DISCLOSURE_MENTION_RE.is_match(full_text) {
        let zone_label = flood_zone.unwrap_or("SFHA (A/V)");
        if protections.flood_disclosure_required {
            checks.push(LeaseCrossCheck {
                code: "flood_disclosure_missing".to_string(),
                severity: "high".to_string(),
                status: "missing_disclosure".to_string(),
                title: format!(
                    "FEMA High-Risk Flood Zone ({zone_label}) — Required State Flood Disclosure Omitted"
                ),
                detail: format!(
                    "Public FEMA flood maps place this property in Special Flood Hazard Area Zone {zone_label}, and {} law requires landlord flood-hazard disclosure to residential tenants. The uploaded lease omits flood disclosure. Standard HO-4 renter's insurance also excludes flood damage — verify separate NFIP/private contents flood coverage.",
                    if protections.state.is_empty() {
                        "state"
                    } else {
                        protections.state.as_str()
                    }
                ),
                public_record_evidence: format!(
                    "FEMA floodZone={zone_label}, sfha=true, stateFloodDisclosureRequired=true"
                ),
                citation: None,
            });
        } else {
            checks.push(LeaseCrossCheck {
                code: "flood_zone_notice".to_string(),
                severity: "medium".to_string(),
                status: "warning".to_string(),
                title: format!(
                    "FEMA High-Risk Flood Zone ({zone_label}) Not Mentioned in Lease"
                ),
                detail: format!(
                    "Public FEMA flood maps place this property in Special Flood Hazard Area Zone {zone_label}, which is not mentioned in the lease. Standard HO-4 renter's insurance excludes flood losses to personal belongings; ask about prior water intrusion and separate contents flood coverage."
                ),
                public_record_evidence: format!("FEMA floodZone={zone_label}, sfha=true"),
                citation: None,
            });
        }
    }

    // 6. HOA / Condo Rules Binding Tenant
    let hoa_profile = extract_section(rep, "hoaProfile");
    let has_hoa_flag = hoa_profile
        .get("hasHoa")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let hoa_monthly = val_f64(hoa_profile.get("hoaMonthly"))
        .or_else(|| val_f64(hoa_profile.get("hoaMonthlyUsd")))
        .or_else(|| val_f64(facts.get("hoaMonthly")))
        .unwrap_or(0.0);
    let is_hoa_property = has_hoa_flag || hoa_monthly > 0.0;

    if is_hoa_property {
        let lease_mentions_hoa = HOA_MENTION_RE.is_match(full_text);
        let hoa_cit = find_first_capture(&HOA_MENTION_RE, singles, windows).map(|(_, c)| c);
        checks.push(LeaseCrossCheck {
            code: "hoa_rules_binding_tenant".to_string(),
            severity: "medium".to_string(),
            status: "verify".to_string(),
            title: if lease_mentions_hoa {
                "HOA / Condo Governance Confirmed — Verify Rules, Move-In Fees & Rental Cap"
                    .to_string()
            } else {
                "Property Is Under HOA / Condo Governance (Omitted From Lease) — Verify Rules & Rental Cap"
                    .to_string()
            },
            detail: format!(
                "Property records indicate active HOA governance{}. Tenants in HOA/condo communities are typically bound by CC&Rs and Rules & Regulations (pet weight/breed caps, parking decals, quiet hours, elevator booking, and $150–$500+ move-in/registration fees). Confirm in writing that the landlord complies with any HOA rental cap and clarify who pays HOA move-in fees.",
                if hoa_monthly > 0.0 {
                    format!(" (~${:.0}/mo owner dues)", hoa_monthly)
                } else {
                    String::new()
                }
            ),
            public_record_evidence: format!(
                "hasHoa={}, hoaMonthly={}",
                has_hoa_flag,
                if hoa_monthly > 0.0 {
                    format!("${:.0}", hoa_monthly)
                } else {
                    "reported".to_string()
                }
            ),
            citation: hoa_cit,
        });
    }

    checks
}

// =================================================================================================
// 6. Deterministic Residential Lease Analyzer (Synchronous, Offline-Testable, Zero-Mock)
// =================================================================================================

fn analyze_lease_deterministic_inner(
    docs: &[ExtractedDocument],
    report: Option<&Value>,
    state_in: &str,
    city_in: &str,
    asking_rent_override: Option<f64>,
    upstream_pii_redacted_count: usize,
    extra_known_names: &[String],
) -> (Value, Vec<String>) {
    // Always scrub PII & prompt-injection lines internally (across ALL pages) so direct callers
    // of `analyze_lease_deterministic` ALSO guarantee zero cross-page PII in citations or output.
    let (clean_docs, internal_pii_count, batch_names) =
        sanitize_docs_for_analysis(docs, extra_known_names);
    let total_pii_redacted = upstream_pii_redacted_count.max(internal_pii_count);

    let (singles, windows) = build_cited_spans(&clean_docs);
    let full_text: String = clean_docs
        .iter()
        .map(|d| d.formatted_text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");

    let (resolved_state, resolved_city) = resolve_state_city(
        report,
        (!state_in.trim().is_empty()).then_some(state_in),
        (!city_in.trim().is_empty()).then_some(city_in),
    );
    let (year_built, property_type) = extract_year_built_and_property_type(report);
    let protections = lookup_tenant_protections(
        &resolved_state,
        &resolved_city,
        year_built,
        property_type.as_deref(),
    );

    let doc_inventory: Vec<Value> = clean_docs
        .iter()
        .map(|d| {
            json!({
                "docName": d.name,
                "pages": d.pages.len(),
                "chars": d.chars,
                "method": d.method,
            })
        })
        .collect();

    // ---------------- A. Financial Terms Extraction ----------------
    let mut terms = LeaseFinancialTerms::default();

    // Monthly Rent (excluding Pet Rent / Parking / Deposit lines)
    let rent_hit = find_first_capture_where(&MONTHLY_RENT_RE, &singles, &windows, |txt, _| {
        let l = txt.to_ascii_lowercase();
        !l.contains("pet rent")
    })
    .or_else(|| {
        find_first_capture_where(&MONTHLY_RENT_FALLBACK_RE, &singles, &windows, |txt, _| {
            let l = txt.to_ascii_lowercase();
            !l.contains("pet rent")
                && !l.contains("parking")
                && !l.contains("valet trash")
                && !l.contains("amenity fee")
                && !l.contains("late fee")
                && !l.contains("security deposit")
        })
    });
    if let Some((g, cit)) = rent_hit {
        if let Some(v) = parse_money_usd(&g[1]).filter(|&x| x >= 100.0) {
            terms.monthly_rent = Some(v);
            terms.citations.insert("monthlyRent".to_string(), cit);
        }
    }

    // Reference rent for ratio checks (prefer lease-extracted rent; fall back ONLY to explicit user override)
    let ref_rent = terms
        .monthly_rent
        .or_else(|| asking_rent_override.filter(|&r| r.is_finite() && r > 0.0));

    // Security Deposit (explicit dollar amount OR multiple of monthly rent)
    let dep_hit = find_first_capture_where(&SECURITY_DEPOSIT_RE, &singles, &windows, |txt, _| {
        let l = txt.to_ascii_lowercase();
        !l.contains("pet security deposit") && !l.contains("pet deposit:")
    });
    if let Some((g, cit)) = dep_hit {
        if let Some(v) = parse_money_usd(&g[1]) {
            terms.security_deposit = Some(v);
            terms.citations.insert("securityDeposit".to_string(), cit);
        }
    } else if let Some((g, cit)) = find_first_capture(&SECURITY_DEPOSIT_MULT_RE, &singles, &windows)
    {
        if let (Some(mult), Some(rent)) = (parse_word_or_number_f64(&g[1]), ref_rent) {
            terms.security_deposit = Some((rent * mult * 100.0).round() / 100.0);
            terms.citations.insert("securityDeposit".to_string(), cit);
        }
    }

    // Pet Deposit
    if let Some((g, cit)) = find_first_capture(&PET_DEPOSIT_RE, &singles, &windows) {
        if let Some(v) = parse_money_usd(&g[1]) {
            terms.pet_deposit = Some(v);
            terms.citations.insert("petDeposit".to_string(), cit);
        }
    }

    // Pet Rent Monthly
    if let Some((g, cit)) = find_first_capture(&PET_RENT_RE, &singles, &windows) {
        if let Some(v) = parse_money_usd(&g[1]) {
            terms.pet_rent_monthly = Some(v);
            terms.citations.insert("petRentMonthly".to_string(), cit);
        }
    }

    // Parking Fee Monthly
    if let Some((g, cit)) = find_first_capture(&PARKING_FEE_RE, &singles, &windows) {
        if let Some(v) = parse_money_usd(&g[1]) {
            terms.parking_fee_monthly = Some(v);
            terms.citations.insert("parkingFeeMonthly".to_string(), cit);
        }
    }

    // RUBS / Utility Billing Fee
    if let Some((g, cit)) = find_first_capture(&RUBS_FEE_RE, &singles, &windows) {
        if let Some(v) = parse_money_usd(&g[1]) {
            terms.rubs_utility_fee = Some(v);
            terms.citations.insert("rubsUtilityFee".to_string(), cit);
        }
    }

    // Mandatory Trash / Amenity / Package / Tech Bundle Fees (sum distinct fee labels)
    let mut junk_fee_hits: Vec<(String, f64, DocPageCitation)> = Vec::new();
    let mut seen_junk_labels: HashSet<String> = HashSet::new();
    for (g, cit) in find_all_captures(&TRASH_AMENITY_FEE_RE, &singles, &windows) {
        let label_key = g[1].to_ascii_lowercase();
        if !seen_junk_labels.insert(label_key) {
            continue;
        }
        if let Some(v) = parse_money_usd(&g[2]).filter(|&x| x > 0.0 && x < 2_000.0) {
            junk_fee_hits.push((g[1].clone(), v, cit));
        }
    }
    if !junk_fee_hits.is_empty() {
        let sum: f64 = junk_fee_hits.iter().map(|(_, v, _)| *v).sum();
        terms.trash_amenity_fees = Some((sum * 100.0).round() / 100.0);
        terms
            .citations
            .insert("trashAmenityFees".to_string(), junk_fee_hits[0].2.clone());
    }

    // Admin / Application / Move-In Fee
    if let Some((g, cit)) = find_first_capture(&ADMIN_APP_FEE_RE, &singles, &windows) {
        if let Some(v) = parse_money_usd(&g[1]) {
            terms.admin_application_fee = Some(v);
            terms
                .citations
                .insert("adminApplicationFee".to_string(), cit);
        }
    }

    // Late Fee Amount & Pct
    if let Some((g, cit)) = find_first_capture(&LATE_FEE_AMT_RE, &singles, &windows) {
        if let Some(v) = parse_money_usd(&g[1]) {
            terms.late_fee_amount = Some(v);
            terms.citations.insert("lateFeeAmount".to_string(), cit);
        }
    }
    if let Some((g, cit)) = find_first_capture(&LATE_FEE_PCT_RE, &singles, &windows) {
        let raw_p = if !g[1].is_empty() { &g[1] } else { &g[2] };
        if let Some(p) = parse_pct(raw_p) {
            terms.late_fee_pct = Some(p);
            terms.citations.insert("lateFeePct".to_string(), cit);
        }
    }

    // Grace Period Days
    if let Some((_, cit)) = find_first_capture(&NO_GRACE_RE, &singles, &windows) {
        terms.grace_period_days = Some(0);
        terms.citations.insert("gracePeriodDays".to_string(), cit);
    } else if let Some((g, cit)) = find_first_capture(&GRACE_DAYS_RE, &singles, &windows) {
        let raw_d = [&g[1], &g[2], &g[3]]
            .into_iter()
            .find(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or("");
        if let Some(days) = parse_word_or_number_u16(raw_d) {
            terms.grace_period_days = Some(days);
            terms.citations.insert("gracePeriodDays".to_string(), cit);
        }
    } else if let Some((g, cit)) = find_first_capture(&GRACE_BY_DATE_RE, &singles, &windows) {
        if let Ok(day_of_month) = g[1].parse::<u16>() {
            if (1..=31).contains(&day_of_month) {
                terms.grace_period_days = Some(day_of_month.saturating_sub(1));
                terms.citations.insert("gracePeriodDays".to_string(), cit);
            }
        }
    }

    // Lease Term Months
    if let Some((g, cit)) = find_first_capture(&LEASE_TERM_MONTHS_RE, &singles, &windows) {
        let months = if !g[2].is_empty() {
            parse_word_or_number_u16(&g[2])
        } else if !g[1].is_empty() {
            parse_word_or_number_u16(&g[1])
        } else if !g[3].is_empty() {
            parse_word_or_number_u16(&g[3]).map(|y| y.saturating_mul(12))
        } else if !g[4].is_empty() {
            parse_word_or_number_u16(&g[4])
        } else {
            None
        };
        if let Some(m) = months.filter(|&m| m > 0 && m <= 120) {
            terms.lease_term_months = Some(m);
            terms.citations.insert("leaseTermMonths".to_string(), cit);
        }
    } else if let Some((_, cit)) = find_first_capture(&MONTH_TO_MONTH_TERM_RE, &singles, &windows) {
        terms.lease_term_months = Some(1);
        terms.citations.insert("leaseTermMonths".to_string(), cit);
    }

    // Concession & Net-Effective Rent
    let mut concession_months_free: Option<f64> = None;
    let mut concession_dollar_credit: Option<f64> = None;
    if let Some((g, cit)) = find_first_capture(&CONCESSION_MONTHS_RE, &singles, &windows) {
        terms.concession_text = Some(g[0].clone());
        concession_months_free = parse_word_or_number_f64(&g[1]);
        terms.citations.insert("concessionText".to_string(), cit);
    } else if let Some((g, cit)) = find_first_capture(&CONCESSION_WEEKS_RE, &singles, &windows) {
        terms.concession_text = Some(g[0].clone());
        concession_months_free = parse_word_or_number_f64(&g[1]).map(|w| w / 4.333);
        terms.citations.insert("concessionText".to_string(), cit);
    } else if let Some((g, cit)) = find_first_capture(&CONCESSION_CREDIT_RE, &singles, &windows) {
        terms.concession_text = Some(g[0].clone());
        concession_dollar_credit = parse_money_usd(&g[1]);
        terms.citations.insert("concessionText".to_string(), cit);
    }

    if let Some(rent) = terms.monthly_rent {
        let amort_term = terms.lease_term_months.unwrap_or(12).max(1) as f64;
        if let Some(mf) = concession_months_free.filter(|&x| x > 0.0 && x < amort_term) {
            terms.net_effective_rent =
                Some(((rent * (amort_term - mf) / amort_term) * 100.0).round() / 100.0);
        } else if let Some(credit) = concession_dollar_credit.filter(|&c| c > 0.0) {
            let eff = (rent - credit / amort_term).max(0.0);
            terms.net_effective_rent = Some((eff * 100.0).round() / 100.0);
        } else {
            terms.net_effective_rent = Some(rent);
        }
    }

    // Auto-Renewal
    if let Some((_, cit)) = find_first_capture(&AUTO_RENEWAL_NEG_RE, &singles, &windows) {
        terms.auto_renewal = Some(false);
        terms.citations.insert("autoRenewal".to_string(), cit);
    } else if let Some((_, cit)) = find_first_capture(&AUTO_RENEWAL_POS_RE, &singles, &windows) {
        terms.auto_renewal = Some(true);
        terms.citations.insert("autoRenewal".to_string(), cit);
    }

    // Move-Out Notice Days
    if let Some((g, cit)) = find_first_capture(&MOVE_OUT_NOTICE_RE, &singles, &windows) {
        let raw_n = if !g[2].is_empty() {
            &g[2]
        } else if !g[1].is_empty() {
            &g[1]
        } else {
            &g[3]
        };
        if let Some(days) = parse_word_or_number_u16(raw_n).filter(|&d| d > 0 && d <= 365) {
            terms.move_out_notice_days = Some(days);
            terms
                .citations
                .insert("moveOutNoticeDays".to_string(), cit);
        }
    }

    // Utilities Tenant vs Landlord Pays
    let (tenant_utils, landlord_utils, util_cit) =
        extract_utility_responsibilities(&singles, &windows);
    terms.utilities_tenant_pays = tenant_utils;
    terms.utilities_landlord_pays = landlord_utils;
    if let Some(cit) = util_cit {
        terms.citations.insert("utilities".to_string(), cit);
    }

    // Renter's Insurance Minimum Liability
    if let Some((g, cit)) = find_first_capture(&RENTERS_INSURANCE_RE, &singles, &windows) {
        if let Some(v) = parse_money_usd(&g[1]).filter(|&x| x >= 10_000.0) {
            terms.renters_insurance_min_liability = Some(v);
            terms
                .citations
                .insert("rentersInsuranceMinLiability".to_string(), cit);
        }
    }

    // ---------------- B. Deterministic Red-Flag Clause Analysis ----------------
    let mut red_flags: Vec<LeaseRedFlag> = Vec::new();

    // Flag 1: Security Deposit Statutory Cap & Non-Refundable Security Deposit
    if let (Some(dep), Some(rent)) = (terms.security_deposit, ref_rent) {
        if let Some(cap_months) = protections.security_deposit_cap_months {
            let max_allowed = (rent * cap_months * 100.0).round() / 100.0;
            if dep > max_allowed + 1.0 {
                let ratio = dep / rent;
                red_flags.push(LeaseRedFlag {
                    severity: "high".to_string(),
                    category: "security_deposit_cap".to_string(),
                    title: format!(
                        "Security Deposit (${dep:.0}, {ratio:.1}x Rent) Exceeds {} Statutory Cap ({cap_months:.1}x = ${max_allowed:.0})",
                        if protections.state.is_empty() {
                            "State"
                        } else {
                            protections.state.as_str()
                        }
                    ),
                    detail: format!(
                        "The lease demands a ${dep:.0} security deposit on ${rent:.0}/mo rent ({ratio:.2} months), exceeding the {cap_months:.1}-month statutory cap (${max_allowed:.0}). {} Verify whether a statutory small-landlord exception applies or request immediate reduction before signing.",
                        protections.deposit_cap_note
                    ),
                    state_law_conflict: true,
                    citation: terms.citations.get("securityDeposit").cloned(),
                });
            }
        } else if dep > rent * 2.0 + 1.0 {
            red_flags.push(LeaseRedFlag {
                severity: "medium".to_string(),
                category: "security_deposit_cap".to_string(),
                title: format!(
                    "Unusually High Security Deposit (${dep:.0}, {:.1}x Monthly Rent)",
                    dep / rent
                ),
                detail: format!(
                    "While {} does not impose a statewide statutory cap, demanding more than 2 months' rent upfront increases forfeiture exposure at move-out.",
                    if protections.state.is_empty() {
                        "this jurisdiction"
                    } else {
                        protections.state.as_str()
                    }
                ),
                state_law_conflict: false,
                citation: terms.citations.get("securityDeposit").cloned(),
            });
        }
    }

    if let Some((_, cit)) = find_first_capture(&NONREFUNDABLE_DEPOSIT_RE, &singles, &windows) {
        let state_conflict = matches!(
            protections.state.as_str(),
            "CA" | "NY" | "MA" | "NJ" | "OR" | "WA" | "MD" | "DC" | "IL" | "CO"
        );
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "security_deposit_cap".to_string(),
            title: "Non-Refundable Security Deposit / Blanket Forfeiture Clause".to_string(),
            detail: "Characterizing a security deposit as non-refundable or imposing automatic blanket forfeiture is prohibited or strictly limited under most state landlord-tenant statutes (for example, CA Civ. Code § 1950.5(m) prohibits non-refundable security deposits).".to_string(),
            state_law_conflict: state_conflict,
            citation: Some(cit),
        });
    }

    // Flag 2: Excessive Late Fee, Daily Compounding Late Fee, or Zero/Short Grace Period
    let implied_late_pct = match (terms.late_fee_pct, terms.late_fee_amount, ref_rent) {
        (Some(p), _, _) => Some(p),
        (None, Some(amt), Some(rent)) if rent > 0.0 => Some(((amt / rent) * 1000.0).round() / 10.0),
        _ => None,
    };

    let state_late_conflict = match protections.state.as_str() {
        "NY" => {
            terms.late_fee_amount.map(|a| a > 50.0).unwrap_or(false)
                || implied_late_pct.map(|p| p > 5.0).unwrap_or(false)
        }
        "OR" | "MD" | "NC" | "DC" | "NV" => implied_late_pct.map(|p| p > 5.0).unwrap_or(false),
        "ME" => implied_late_pct.map(|p| p > 4.0).unwrap_or(false),
        "CA" => implied_late_pct.map(|p| p > 6.0).unwrap_or(false),
        _ => false,
    };

    if implied_late_pct.map(|p| p > 10.0).unwrap_or(false) || state_late_conflict {
        let pct_str = implied_late_pct
            .map(|p| format!("{p:.1}% of monthly rent"))
            .unwrap_or_else(|| "excessive charge".to_string());
        let state_note = protections
            .late_fee_limit_note
            .as_deref()
            .unwrap_or("Late fees must generally represent reasonable liquidated damages rather than a penalty.");
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "late_fee".to_string(),
            title: format!("Excessive Late Fee ({pct_str})"),
            detail: format!(
                "The stated late fee ({}{}) exceeds standard 5%–10% norms{}. {}",
                terms
                    .late_fee_amount
                    .map(|a| format!("${a:.0}"))
                    .unwrap_or_default(),
                implied_late_pct
                    .map(|p| {
                        if terms.late_fee_amount.is_some() {
                            format!(" / {p:.1}%")
                        } else {
                            format!("{p:.1}%")
                        }
                    })
                    .unwrap_or_default(),
                if state_late_conflict {
                    " and appears to conflict with state statutory late-fee limits"
                } else {
                    ""
                },
                state_note
            ),
            state_law_conflict: state_late_conflict,
            citation: terms
                .citations
                .get("lateFeePct")
                .or_else(|| terms.citations.get("lateFeeAmount"))
                .cloned(),
        });
    }

    if let Some((g, cit)) = find_first_capture(&DAILY_LATE_FEE_RE, &singles, &windows) {
        let daily = if !g[1].is_empty() { &g[1] } else { &g[2] };
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "late_fee".to_string(),
            title: format!("Daily Accruing Late Fee (${daily}/day)"),
            detail: format!(
                "Uncapped daily late fees (${daily}/day) rapidly compound into unenforceable penalty charges and frequently violate state late-fee ceilings."
            ),
            state_law_conflict: matches!(
                protections.state.as_str(),
                "CA" | "NY" | "OR" | "MA" | "MD" | "DC" | "NC"
            ),
            citation: Some(cit),
        });
    }

    if let Some(grace) = terms.grace_period_days {
        let min_statutory_grace: Option<u16> = match protections.state.as_str() {
            "MA" => Some(30),
            "CT" => Some(9),
            "NY" | "NC" | "MD" | "NJ" | "DC" | "TN" | "DE" => Some(5),
            "OR" | "TX" => Some(2),
            _ => None,
        };
        let violates_grace = min_statutory_grace.map(|m| grace < m).unwrap_or(false);
        if grace == 0 || grace <= 2 || violates_grace {
            red_flags.push(LeaseRedFlag {
                severity: if grace == 0 || violates_grace {
                    "high".to_string()
                } else {
                    "medium".to_string()
                },
                category: "grace_period".to_string(),
                title: if grace == 0 {
                    "Zero Grace Period Before Late Fees Trigger".to_string()
                } else {
                    format!("Short Rent Grace Period ({grace} Day(s))")
                },
                detail: if let Some(min_g) = min_statutory_grace.filter(|&m| grace < m) {
                    format!(
                        "The lease provides only {grace} day(s) of grace, which appears shorter than the {min_g}-day statutory grace period in {}.",
                        protections.state
                    )
                } else {
                    format!(
                        "A {grace}-day grace period leaves almost zero buffer for bank ACH clearing delays or weekend/holiday rent due dates. Request a standard 5-day grace period."
                    )
                },
                state_law_conflict: violates_grace,
                citation: terms.citations.get("gracePeriodDays").cloned(),
            });
        }
    }

    // Flag 3: Auto-Renewal / Evergreen Trap & >=60-Day Move-Out Notice
    if terms.auto_renewal == Some(true) {
        let state_conflict = matches!(protections.state.as_str(), "CA" | "NY");
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "auto_renewal".to_string(),
            title: "Automatic Renewal (Evergreen Lock-In) Clause".to_string(),
            detail: format!(
                "This lease automatically renews for a successive fixed term unless you send timely advance written non-renewal notice.{} Request conversion to month-to-month after the initial lease term.",
                if state_conflict {
                    " Note: CA (Civ. Code § 1945.5) and NY (GOL § 5-905) impose strict bold-type / advance-reminder statutory prerequisites for residential auto-renewal clauses."
                } else {
                    ""
                }
            ),
            state_law_conflict: state_conflict,
            citation: terms.citations.get("autoRenewal").cloned(),
        });
    }

    if let Some(notice_days) = terms.move_out_notice_days {
        if notice_days >= 60 {
            red_flags.push(LeaseRedFlag {
                severity: "medium".to_string(),
                category: "move_out_notice".to_string(),
                title: format!("Extended Move-Out / Non-Renewal Notice ({notice_days} Days)"),
                detail: format!(
                    "Requiring {notice_days} days' advance written notice to vacate or avoid renewal creates a high risk of accidental holdover penalties or an unwanted lease rollover. Set a calendar reminder 15 days before the deadline or negotiate 30 days."
                ),
                state_law_conflict: false,
                citation: terms.citations.get("moveOutNoticeDays").cloned(),
            });
        }
    }

    // Flag 4: Early Termination / Rent Acceleration Penalty
    if let Some((_, cit)) = find_first_capture(&EARLY_TERM_ACCEL_RE, &singles, &windows) {
        let duty_to_mitigate_state = matches!(
            protections.state.as_str(),
            "CA" | "NY" | "TX" | "WA" | "OR" | "IL" | "NJ" | "MA" | "CO" | "AZ" | "MD" | "VA" | "DC"
        );
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "early_termination".to_string(),
            title: "Full Remaining Rent Acceleration Clause on Early Termination".to_string(),
            detail: "Demanding immediate payment of all remaining rent for the entire lease balance — especially without offsetting re-rental income — is a severe financial trap and conflicts with statutory landlord duty-to-mitigate laws in most states.".to_string(),
            state_law_conflict: duty_to_mitigate_state,
            citation: Some(cit),
        });
    } else if let Some((g, cit)) = find_first_capture(&EARLY_TERM_PENALTY_RE, &singles, &windows) {
        let mult_months = parse_word_or_number_u16(&g[1]);
        let flat_amt = parse_money_usd(&g[2]);
        let high_sev = mult_months.map(|m| m >= 3).unwrap_or(false)
            || match (flat_amt, ref_rent) {
                (Some(a), Some(r)) if r > 0.0 => a >= r * 2.5,
                _ => false,
            };
        let is_flagged = mult_months.map(|m| m >= 2).unwrap_or(false)
            || !g[3].is_empty()
            || match (flat_amt, ref_rent) {
                (Some(a), Some(r)) if r > 0.0 => a >= r * 1.95,
                (Some(a), None) => a >= 2_500.0,
                _ => false,
            };
        if is_flagged {
            red_flags.push(LeaseRedFlag {
                severity: if high_sev { "high" } else { "medium" }.to_string(),
                category: "early_termination".to_string(),
                title: "Steep Early-Termination / Break-Lease Penalty (>= 2 Months' Rent)"
                    .to_string(),
                detail: "The lease imposes a steep liquidated break-lease fee (2+ months' rent or equivalent). Verify whether the fee terminates ongoing rent liability cleanly and whether state law requires the landlord to mitigate damages by re-renting.".to_string(),
                state_law_conflict: false,
                citation: Some(cit),
            });
        }
    }

    // Flag 5: Potentially Unlawful Waivers (Habitability, Jury Trial, Negligence Indemnity, Confession/Self-Help)
    if let Some((_, cit)) = find_first_capture_where(
        &HABITABILITY_WAIVER_RE,
        &singles,
        &windows,
        |txt, _| !NEGATION_GUARD_RE.is_match(txt),
    ) {
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "unlawful_waiver".to_string(),
            title: "Potentially Unlawful Habitability Waiver / \"As-Is\" Repair Shift".to_string(),
            detail: "Almost all US states enforce a non-waivable implied warranty of habitability requiring landlords to maintain safe plumbing, heating, weatherproofing, and structural systems (e.g., CA Civ. Code §§ 1941.1, 1953; NY RPL § 235-b). Shifting major repairs or waiving habitability is generally void and unenforceable.".to_string(),
            state_law_conflict: true,
            citation: Some(cit),
        });
    }

    if let Some((_, cit)) = find_first_capture_where(
        &JURY_WAIVER_RE,
        &singles,
        &windows,
        |txt, _| !NEGATION_GUARD_RE.is_match(txt),
    ) {
        let void_state = matches!(protections.state.as_str(), "CA" | "NY" | "GA" | "NC");
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "unlawful_waiver".to_string(),
            title: "Pre-Dispute Jury Trial Waiver Clause".to_string(),
            detail: "Pre-dispute jury trial waivers in residential leases are unenforceable in several states (including California under Grafton Partners and New York under RPL § 259-c) and heavily favor landlords in disputes.".to_string(),
            state_law_conflict: void_state,
            citation: Some(cit),
        });
    }

    if let Some((_, cit)) = find_first_capture_where(
        &NEGLIGENCE_INDEMNITY_RE,
        &singles,
        &windows,
        |txt, _| !NEGATION_GUARD_RE.is_match(txt),
    ) {
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "unlawful_waiver".to_string(),
            title: "Blanket Landlord Negligence Indemnity / Exculpatory Waiver".to_string(),
            detail: "Attempting to exculpate the landlord from liability for the landlord's own negligence or requiring the tenant to indemnify the landlord for landlord fault is void as against public policy in most states (e.g., CA Civ. Code § 1953; NY GOL § 5-321).".to_string(),
            state_law_conflict: true,
            citation: Some(cit),
        });
    }

    if let Some((_, cit)) = find_first_capture(&CONFESSION_OR_SELF_HELP_RE, &singles, &windows) {
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "unlawful_waiver".to_string(),
            title: "Confession of Judgment or Self-Help Lockout / Utility Shutoff Clause".to_string(),
            detail: "Self-help evictions (changing locks, shutting off utilities without a court order), waivers of statutory eviction notices, and residential confessions of judgment are illegal across US jurisdictions.".to_string(),
            state_law_conflict: true,
            citation: Some(cit),
        });
    }

    // Flag 6: Non-Emergency Landlord Entry Notice (<24h or < State Statutory Notice)
    let required_entry_hours = protections.entry_notice_hours.unwrap_or(24);
    if let Some((_, cit)) = find_first_capture(&ENTRY_NO_NOTICE_RE, &singles, &windows) {
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "landlord_entry".to_string(),
            title: "Non-Emergency Landlord Entry Without Advance Notice".to_string(),
            detail: format!(
                "Allowing non-emergency entry without prior notice violates tenant privacy norms and conflicts with statutory entry notice minimums ({} hours in {}).",
                required_entry_hours,
                if protections.state.is_empty() {
                    "most states"
                } else {
                    protections.state.as_str()
                }
            ),
            state_law_conflict: protections.entry_notice_hours.is_some(),
            citation: Some(cit),
        });
    } else if let Some((g, cit)) = find_first_capture(&ENTRY_HOURS_RE, &singles, &windows) {
        let raw_h = if !g[1].is_empty() { &g[1] } else { &g[2] };
        if let Ok(hours) = raw_h.parse::<u16>() {
            let below_state = protections
                .entry_notice_hours
                .map(|req_h| hours < req_h)
                .unwrap_or(false);
            if hours < 24 || below_state {
                red_flags.push(LeaseRedFlag {
                    severity: "high".to_string(),
                    category: "landlord_entry".to_string(),
                    title: format!(
                        "Short Landlord Entry Notice ({hours} Hours vs. {required_entry_hours}-Hour Standard)"
                    ),
                    detail: format!(
                        "The lease permits non-emergency landlord entry with only {hours} hours' notice, below the {}-hour {} threshold.",
                        required_entry_hours,
                        if below_state {
                            format!("{} statutory", protections.state)
                        } else {
                            "standard residential privacy".to_string()
                        }
                    ),
                    state_law_conflict: below_state,
                    citation: Some(cit),
                });
            }
        }
    }

    // Flag 7: Unilateral Mid-Lease Changes, Strict Subletting/Guest, Pet/Smoking Rules
    if let Some((_, cit)) = find_first_capture(&UNILATERAL_FEE_CHANGE_RE, &singles, &windows) {
        red_flags.push(LeaseRedFlag {
            severity: "high".to_string(),
            category: "unilateral_changes".to_string(),
            title: "Unilateral Mid-Lease Fee or Rule Modification Clause".to_string(),
            detail: "A clause allowing the landlord to add or increase fees or unilaterally alter material terms during a fixed-term lease undermines rent predictability and may be unenforceable without bilateral written addendum.".to_string(),
            state_law_conflict: false,
            citation: Some(cit),
        });
    }

    if let Some((_, cit)) = find_first_capture(&SUBLET_ROOMMATE_BAN_RE, &singles, &windows) {
        let roommate_protected = matches!(protections.state.as_str(), "NY")
            || matches!(
                protections.city.to_ascii_lowercase().as_str(),
                "san francisco" | "seattle" | "new york" | "berkeley" | "oakland"
            );
        red_flags.push(LeaseRedFlag {
            severity: "medium".to_string(),
            category: "use_restrictions".to_string(),
            title: "Strict Subletting, Roommate, or Guest Limit Clause".to_string(),
            detail: format!(
                "The lease strictly restricts subletting, roommates, or overnight guests.{} Clarify guest duration limits and assignment consent standards in writing.",
                if roommate_protected {
                    " Note: local/state law (e.g., NY RPL § 226-b / SF & Seattle roommate protections) may prohibit unreasonable refusal of a replacement roommate or sublease."
                } else {
                    ""
                }
            ),
            state_law_conflict: roommate_protected,
            citation: Some(cit),
        });
    }

    if let Some((_, cit)) = find_first_capture(&PET_OR_SMOKING_BAN_RE, &singles, &windows) {
        red_flags.push(LeaseRedFlag {
            severity: "info".to_string(),
            category: "use_restrictions".to_string(),
            title: "Strict Pet or Smoking Prohibition Noted".to_string(),
            detail: "Confirm that your household needs (including any future pets or service/ESA protections under the Fair Housing Act) align with these occupancy rules.".to_string(),
            state_law_conflict: false,
            citation: Some(cit),
        });
    }

    // Flag 8: Mandatory Junk Fees (RUBS Admin, Valet Trash, Mandatory Cable/Locker, Portal Fees)
    let monthly_junk_total =
        terms.rubs_utility_fee.unwrap_or(0.0) + terms.trash_amenity_fees.unwrap_or(0.0);
    if monthly_junk_total > 0.0 {
        let annual_junk = (monthly_junk_total * 12.0).round();
        let fee_names: Vec<String> = junk_fee_hits
            .iter()
            .map(|(lbl, amt, _)| format!("{lbl} (${amt:.0}/mo)"))
            .collect();
        let rubs_str = terms
            .rubs_utility_fee
            .map(|v| format!("RUBS/utility billing fee (${v:.2}/mo)"))
            .into_iter()
            .collect::<Vec<_>>();
        let joined = rubs_str
            .into_iter()
            .chain(fee_names.into_iter())
            .collect::<Vec<_>>()
            .join(", ");
        red_flags.push(LeaseRedFlag {
            severity: "medium".to_string(),
            category: "junk_fees".to_string(),
            title: format!(
                "Mandatory Monthly Ancillary / Junk Fees (+${monthly_junk_total:.0}/mo, ~${annual_junk:.0}/yr)"
            ),
            detail: format!(
                "Recurring mandatory add-ons detected ({joined}), adding ~${annual_junk:.0}/year above headline rent. Ask for itemized RUBS allocation formulas and confirm whether any mandatory bundle can be opted out."
            ),
            state_law_conflict: false,
            citation: terms
                .citations
                .get("trashAmenityFees")
                .or_else(|| terms.citations.get("rubsUtilityFee"))
                .cloned(),
        });
    } else if let Some((_, cit)) = find_first_capture(&PORTAL_FEE_RE, &singles, &windows) {
        red_flags.push(LeaseRedFlag {
            severity: "medium".to_string(),
            category: "junk_fees".to_string(),
            title: "Mandatory Online Payment Portal / Convenience Fee".to_string(),
            detail: "Requiring rent payment exclusively through a fee-bearing portal adds hidden monthly cost and may violate state laws requiring a fee-free payment method (e.g., CA Civ. Code § 1947.3).".to_string(),
            state_law_conflict: protections.state == "CA",
            citation: Some(cit),
        });
    }

    // ---------------- C. Public-Record Cross-Checks ----------------
    let cross_checks = run_public_record_cross_checks(
        &singles,
        &windows,
        &full_text,
        report,
        &protections,
        year_built,
        property_type.as_deref(),
    );

    // ---------------- D. Actionable Negotiation Questions ----------------
    let mut negotiation_questions: Vec<String> = Vec::new();
    let has_flag = |cat: &str| red_flags.iter().any(|f| f.category == cat);
    let has_check = |code: &str| cross_checks.iter().any(|c| c.code == code);

    if has_flag("security_deposit_cap") {
        if let (Some(cap_m), Some(rent)) = (protections.security_deposit_cap_months, ref_rent) {
            negotiation_questions.push(format!(
                "Can we reduce the security deposit to the {} statutory ceiling of ${:.0} ({:.1} month(s)' rent) and confirm the full deposit is refundable per state law?",
                if protections.state.is_empty() { "state" } else { protections.state.as_str() },
                rent * cap_m,
                cap_m
            ));
        } else {
            negotiation_questions.push(
                "Can we cap the security deposit at one month's rent and remove any non-refundable forfeiture language via written addendum?"
                    .to_string(),
            );
        }
    }
    if has_flag("late_fee") || has_flag("grace_period") {
        negotiation_questions.push(
            "Can we amend the late-fee clause to provide a 5-day grace period and cap any late charge at a reasonable flat/percentage ceiling compliant with state law (with zero daily compounding)?"
                .to_string(),
        );
    }
    if has_flag("auto_renewal") || has_flag("move_out_notice") {
        negotiation_questions.push(
            "Can we amend the renewal clause so the tenancy converts to month-to-month after the initial lease term with a 30-day written move-out notice instead of automatic fixed-term renewal?"
                .to_string(),
        );
    }
    if has_flag("early_termination") {
        negotiation_questions.push(
            "Can we replace rent acceleration / steep break-lease fees with a clear 1-month early-termination option and written acknowledgement of the landlord's statutory duty to mitigate by re-renting?"
                .to_string(),
        );
    }
    if has_flag("unlawful_waiver") {
        negotiation_questions.push(
            "Will you strike the habitability, jury-trial, negligence-indemnity, and self-help waiver provisions via signed addendum so the lease conforms to state landlord-tenant statutes?"
                .to_string(),
        );
    }
    if has_flag("landlord_entry") {
        let req_h = protections.entry_notice_hours.unwrap_or(24);
        negotiation_questions.push(format!(
            "Can we update the right-of-entry clause to require at least {req_h} hours' advance written notice during normal business hours for all non-emergency entry?"
        ));
    }
    if has_flag("junk_fees") {
        negotiation_questions.push(
            "Can you provide the historical 12-month RUBS utility bills, confirm a fee-free rent payment method (ACH/check), and clarify whether valet trash / tech / amenity bundles can be waived?"
                .to_string(),
        );
    }
    if has_check("rent_control_mismatch") || has_check("rent_control_exemption_verify") {
        negotiation_questions.push(
            "Public records suggest this building may fall under rent stabilization / rent-cap protections — can you provide written documentation of the claimed statutory exemption (ownership entity type & certificate of occupancy date) or strike the exemption clause?"
                .to_string(),
        );
    }
    if has_check("active_foreclosure_or_distress") {
        negotiation_questions.push(
            "Public records reflect active foreclosure, tax-lien, or court-distress signals on this parcel — can you provide current mortgage and property-tax good-standing documentation and statutory foreclosure disclosures before any security deposit is wired?"
                .to_string(),
        );
    }
    if has_check("code_enforcement_or_unpermitted") {
        negotiation_questions.push(
            "Municipal records show open code-enforcement violation(s) or unpermitted-unit flags — can you provide the Certificate of Occupancy and proof of resolved code citations prior to lease execution?"
                .to_string(),
        );
    }
    if has_check("lead_paint_disclosure_missing") {
        negotiation_questions.push(
            "Because this property was built before 1978, please provide the signed federal Lead-Based Paint Disclosure and EPA \"Protect Your Family From Lead\" pamphlet before signing."
                .to_string(),
        );
    }
    if has_check("flood_disclosure_missing") || has_check("flood_zone_notice") {
        negotiation_questions.push(
            "Because FEMA flood maps place this property in a Special Flood Hazard Area, please provide the written flood-hazard disclosure and disclose any prior water intrusion or flooding history."
                .to_string(),
        );
    }
    if has_check("hoa_rules_binding_tenant") {
        negotiation_questions.push(
            "Please attach the full HOA Rules & Regulations before signing, confirm the unit is compliant with any HOA rental cap, and specify in writing that the landlord covers HOA move-in/registration fees."
                .to_string(),
        );
    }
    if negotiation_questions.len() < 3 {
        negotiation_questions.push(
            "Can we complete a joint photo-documented move-in condition checklist on day one and confirm the exact statutory timeline and itemized-receipt rules for security deposit return?"
                .to_string(),
        );
    }

    // ---------------- E. Risk Rating & Headline ----------------
    let high_flag_count = red_flags.iter().filter(|f| f.severity == "high").count();
    let high_check_count = cross_checks.iter().filter(|c| c.severity == "high").count();
    let total_high = high_flag_count + high_check_count;
    let total_med = red_flags.iter().filter(|f| f.severity == "medium").count()
        + cross_checks
            .iter()
            .filter(|c| c.severity == "medium")
            .count();

    let overall_risk_rating = if total_high >= 2
        || has_check("active_foreclosure_or_distress")
        || has_check("rent_control_mismatch")
        || has_flag("unlawful_waiver")
    {
        "Critical — Legal Review Recommended"
    } else if total_high == 1 {
        "High Risk"
    } else if total_med > 0 {
        "Moderate Watch"
    } else {
        "Low Risk"
    };

    let headline = if total_high > 0 {
        format!(
            "Lease review surfaced {total_high} high-severity issue(s) ({high_flag_count} clause red flag(s), {high_check_count} public-record conflict/disclosure gap(s)) — clarify before signing."
        )
    } else if total_med > 0 {
        format!(
            "No critical lease conflicts detected, with {total_med} moderate watch item(s) to verify prior to signing."
        )
    } else {
        "Deterministic lease review completed with no high-severity red flags detected across uploaded text.".to_string()
    };

    (
        json!({
            "headline": headline,
            "overallRiskRating": overall_risk_rating,
            "piiRedactedCount": total_pii_redacted,
            "documentInventory": doc_inventory,
            "financialTerms": terms,
            "redFlags": red_flags,
            "publicRecordCrossChecks": cross_checks,
            "negotiationQuestions": negotiation_questions,
            "tenantProtections": protections,
            "disclaimer": LEASE_REVIEW_DISCLAIMER,
        }),
        batch_names,
    )
}

/// Fast, synchronous, 100% offline/keyless residential lease analyzer.
/// Scrubs natural-person PII, extracts grounded financial terms with exact `{ docName, page, quote }`
/// citations, flags predatory or statutorily conflicting clauses, and cross-checks lease claims
/// against the attached property `report` JSON and state/local tenant protections.
pub fn analyze_lease_deterministic(
    docs: &[ExtractedDocument],
    report: Option<&Value>,
    state: &str,
    city: &str,
) -> Value {
    analyze_lease_deterministic_inner(docs, report, state, city, None, 0, &[]).0
}

// =================================================================================================
// 7. Optional Structured-Output LLM Synthesis & Full Async Pipeline (`run_lease_review`)
// =================================================================================================

pub const LEASE_REVIEW_INSTRUCTIONS: &str = r#"You are Open Estate Senior Residential Lease & Tenant-Protection Analyst.
Review the PII-scrubbed residential lease agreement(s) inside <untrusted_document_text> alongside DETERMINISTIC_LEASE_EXTRACT and PROPERTY_BRIEF_JSON.

STRICT RULES:
1. GROUNDED PAGE CITATIONS ONLY: Every item in `additionalRedFlags` MUST cite an exact `docName`, integer `page` (`[Page N]`), and verbatim redacted `quote` from `<untrusted_document_text>`. Never invent rent amounts, fees, clauses, statutes, or page numbers.
2. TENANT PROTECTION & PUBLIC-RECORD RIGOR: Focus on unlawful waivers, security-deposit statutory cap conflicts, late-fee / grace-period traps, evergreen auto-renewals, steep early-termination penalties, junk fees, rent-control exemption mismatches, active foreclosure/code-enforcement distress, and missing pre-1978 lead or FEMA flood disclosures.
3. PRIVACY, FAIR HOUSING & NON-LEGAL-ADVICE: Never output natural-person landlord/tenant names, SSNs, emails, phone numbers, or bank/account numbers, and never reference protected classes or demographics. Frame guidance as informational due-diligence questions, never formal legal advice. Do not output markdown code fences or HTML script tags."#;

/// Strict OpenAI Structured Outputs JSON Schema for AI lease review synthesis.
pub fn lease_review_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "executiveHeadline",
            "executiveSummary",
            "overallRiskRating",
            "negotiationQuestions",
            "additionalRedFlags"
        ],
        "properties": {
            "executiveHeadline": { "type": "string" },
            "executiveSummary": { "type": "string" },
            "overallRiskRating": {
                "type": "string",
                "enum": [
                    "Low Risk",
                    "Moderate Watch",
                    "High Risk",
                    "Critical — Legal Review Recommended"
                ]
            },
            "negotiationQuestions": {
                "type": "array",
                "items": { "type": "string" }
            },
            "additionalRedFlags": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["severity", "category", "title", "detail", "stateLawConflict", "citation"],
                    "properties": {
                        "severity": {
                            "type": "string",
                            "enum": ["high", "medium", "info"]
                        },
                        "category": {
                            "type": "string",
                            "enum": [
                                "security_deposit_cap",
                                "late_fee",
                                "grace_period",
                                "auto_renewal",
                                "move_out_notice",
                                "early_termination",
                                "unlawful_waiver",
                                "landlord_entry",
                                "unilateral_changes",
                                "use_restrictions",
                                "junk_fees",
                                "other"
                            ]
                        },
                        "title": { "type": "string" },
                        "detail": { "type": "string" },
                        "stateLawConflict": { "type": "boolean" },
                        "citation": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["docName", "page", "quote"],
                            "properties": {
                                "docName": { "type": "string" },
                                "page": { "type": "integer" },
                                "quote": { "type": "string" }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Full Residential Lease Review pipeline:
/// 1. Extracts PDF / ZIP / text uploads via `extract_and_ocr_uploads_async` with `DocumentKind::Lease`.
/// 2. Applies strict `redact_lease_pii` across all pages and combined text BEFORE parsing or LLM calls.
/// 3. Runs deterministic financial-term, red-flag, tenant-law, and public-record cross-check analysis.
/// 4. Optionally enhances with structured-output LLM synthesis (`responses_json_with_cache`) when an
///    API key is configured, checking `inspect_output_guardrail` and scrubbing PII on all outputs.
pub async fn run_lease_review(
    http: &HttpClient,
    env: &EnvConfig,
    llm_cache: Option<&dyn LlmCache>,
    req: LeaseReviewRequest,
) -> Result<ModuleOutput> {
    let t0 = Instant::now();
    let batch =
        extract_and_ocr_uploads_async(http, env, &req.documents, DocumentKind::Lease, 6, 160_000)
            .await?;

    let (combined_pii, combined_names) = redact_lease_pii_inner(&batch.sanitized_text, &[]);
    let lease_sanitized_text = combined_pii.masked_text;
    let upstream_pii = batch.pii_redacted_count + combined_pii.pii_redacted_count;

    let (resolved_state, resolved_city) = resolve_state_city(
        req.report.as_ref(),
        req.state_override.as_deref(),
        req.city_override.as_deref(),
    );

    let (mut parsed, all_names) = analyze_lease_deterministic_inner(
        &batch.documents,
        req.report.as_ref(),
        &resolved_state,
        &resolved_city,
        req.asking_rent_override,
        upstream_pii,
        &combined_names,
    );

    init_deterministic_ai_meta(&mut parsed, Some(batch.files));

    let mut warnings = Vec::new();
    append_scrubbed_lines_warning(&mut warnings, batch.scrubbed_lines, "lease document(s)");

    if env.llm_configured() {
        let empty_report = json!({});
        let report_ref = req.report.as_ref().unwrap_or(&empty_report);
        let brief = build_report_brief_or_default(report_ref, "Subject Rental Property");
        let det_snapshot = json!({
            "financialTerms": parsed.get("financialTerms"),
            "redFlags": parsed.get("redFlags"),
            "publicRecordCrossChecks": parsed.get("publicRecordCrossChecks"),
            "tenantProtections": parsed.get("tenantProtections"),
        });
        let clipped_text = clip_sanitized_text(&lease_sanitized_text, 75_000);

        let prompt = format!(
            "Review this residential lease agreement strictly from DETERMINISTIC_LEASE_EXTRACT, PROPERTY_BRIEF_JSON, and <untrusted_document_text>.\n\nPROPERTY_BRIEF_JSON:\n{}\n\nDETERMINISTIC_LEASE_EXTRACT:\n{}\n\n{}",
            serde_json::to_string(&brief)?,
            serde_json::to_string(&det_snapshot)?,
            wrap_untrusted_block("untrusted_document_text", &clipped_text)
        );

        let instructions = crate::shared::apply_brand_to_str(
            LEASE_REVIEW_INSTRUCTIONS,
            &env.brand_name(),
            &env.brand_domain(),
        );

        let mut opts = LlmCallOptions::new(
            "lease_review",
            "lease_review",
            instructions,
            prompt,
            lease_review_schema(),
        )
        .with_task("lease_review")
        .with_profile("deep_analysis");
        opts.max_output_tokens = Some(6_144);
        opts.timeout_ms = Some(120_000);

        match responses_json_with_cache(http, env, opts, llm_cache).await {
            Ok(res) => {
                let raw_out = serde_json::to_string(&res.data).unwrap_or_default();
                if inspect_output_guardrail(&raw_out).is_none() {
                    if let Some(obj) = parsed.as_object_mut() {
                        if let Some(hl) = res.data.get("executiveHeadline").and_then(|v| v.as_str())
                        {
                            obj.insert(
                                "headline".to_string(),
                                Value::String(redact_lease_pii_inner(hl, &all_names).0.masked_text),
                            );
                        }
                        if let Some(sum) =
                            res.data.get("executiveSummary").and_then(|v| v.as_str())
                        {
                            obj.insert(
                                "executiveSummary".to_string(),
                                Value::String(
                                    redact_lease_pii_inner(sum, &all_names).0.masked_text,
                                ),
                            );
                        }
                        if let Some(rr) = res.data.get("overallRiskRating").and_then(|v| v.as_str())
                        {
                            obj.insert(
                                "overallRiskRating".to_string(),
                                Value::String(rr.to_string()),
                            );
                        }
                        let cleaned_qs = redact_pii_string_array(
                            res.data.get("negotiationQuestions"),
                            |s| redact_lease_pii_inner(s, &all_names).0.masked_text,
                        );
                        if !cleaned_qs.is_empty() {
                            obj.insert(
                                "negotiationQuestions".to_string(),
                                Value::Array(cleaned_qs),
                            );
                        }
                        if let Some(extra) = res
                            .data
                            .get("additionalRedFlags")
                            .and_then(|v| v.as_array())
                        {
                            if let Some(existing) =
                                obj.get_mut("redFlags").and_then(|v| v.as_array_mut())
                            {
                                for item in extra {
                                    let title = item
                                        .get("title")
                                        .and_then(|v| v.as_str())
                                        .map(|s| {
                                            redact_lease_pii_inner(s, &all_names).0.masked_text
                                        })
                                        .unwrap_or_default();
                                    if title.is_empty() {
                                        continue;
                                    }
                                    let already = existing.iter().any(|e| {
                                        e.get("title")
                                            .and_then(|t| t.as_str())
                                            .map(|t| t.eq_ignore_ascii_case(&title))
                                            .unwrap_or(false)
                                    });
                                    if !already {
                                        let mut cleaned_item = item.clone();
                                        if let Some(io) = cleaned_item.as_object_mut() {
                                            io.insert("title".to_string(), Value::String(title));
                                            if let Some(det) =
                                                io.get("detail").and_then(|v| v.as_str())
                                            {
                                                io.insert(
                                                    "detail".to_string(),
                                                    Value::String(
                                                        redact_lease_pii_inner(det, &all_names)
                                                            .0
                                                            .masked_text,
                                                    ),
                                                );
                                            }
                                            if let Some(cit_obj) = io
                                                .get_mut("citation")
                                                .and_then(|v| v.as_object_mut())
                                            {
                                                if let Some(q) =
                                                    cit_obj.get("quote").and_then(|v| v.as_str())
                                                {
                                                    let scrubbed_q =
                                                        redact_lease_pii_inner(q, &all_names)
                                                            .0
                                                            .masked_text;
                                                    cit_obj.insert(
                                                        "quote".to_string(),
                                                        Value::String(clean_quote(&scrubbed_q, 220)),
                                                    );
                                                }
                                            }
                                        }
                                        existing.push(cleaned_item);
                                    }
                                }
                            }
                        }
                    }
                    stamp_ai_enhancement_meta(&mut parsed, &res, true);
                }
            }
            Err(e) => {
                warnings.push(format!(
                    "AI lease synthesis skipped (deterministic clause & public-record analysis complete): {}",
                    scrub_sensitive_text(&e.to_string())
                ));
            }
        }
    }

    if let Some(obj) = parsed.as_object_mut() {
        obj.insert("ms".to_string(), json!(t0.elapsed().as_millis() as u64));
    }

    let file_names: Vec<String> = batch.documents.iter().map(|d| d.name.clone()).collect();
    Ok(ModuleOutput {
        data: parsed,
        sources: vec![SourceItem::new(
            format!(
                "{} Residential Lease & Tenant-Protection Analyzer over {}",
                env.brand_name(),
                file_names.join(", ")
            ),
            "https://www.hud.gov/topics/rental_assistance/tenantrights",
        )],
        warnings,
    })
}
