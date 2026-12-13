//! $0 Local Document Pre-Check Paywall Teaser Analysis.
//!
//! Runs strictly in-memory using pure-Rust `lopdf` / `pdf-extract` digital text extraction
//! and ZIP unpacking (`crate::ai::pdf`) with ZERO LLM calls, ZERO OCR subprocesses,
//! ZERO external network calls, and ZERO disk persistence.
//!
//! Produces a concise, factual pre-check teaser (file count, page count, detected document
//! categories, up to 3 deterministic keyword/risk surface flags, recommended workspace
//! section, and required paywall tier) before a user spends credits or checks out.

use crate::ai::pdf::{
    decode_base64_payload, expand_uploaded_documents_with_zip, UploadedDocInput,
    MAX_PACKET_DOCUMENTS, MAX_PAGE_DECOMPRESSED_BYTES, MAX_PDF_PAGES,
};
use crate::guardrails::GuardrailError;
use lopdf::Document;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum characters accumulated per uploaded document during $0 pre-check scanning
/// so large multi-hundred-page packets remain sub-100ms in-memory.
const MAX_PRECHECK_CHARS_PER_DOC: usize = 250_000;

/// Maximum number of factual surface flags returned in a pre-check teaser.
pub const MAX_SURFACE_FLAGS: usize = 3;

/// Normalized pre-check document categories in deterministic priority order.
pub const PRECHECK_DOC_CATEGORIES: &[&str] = &[
    "cre_offering_memo",
    "cre_rent_roll_t12",
    "pest_wdo",
    "seller_disclosure_tds",
    "hoa_resale",
    "prelim_title",
    "natural_hazard",
    "home_inspection",
    "other",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrecheckFileEntry {
    pub name: String,
    pub pages: u32,
    pub chars: usize,
    pub category: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrecheckSurfaceFlag {
    pub category: String,
    pub label: String,
    pub file: String,
    pub mentions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DocPrecheckSummary {
    pub file_count: usize,
    pub total_pages: u32,
    pub total_chars: usize,
    pub detected_types: Vec<String>,
    pub files: Vec<PrecheckFileEntry>,
    pub surface_flags: Vec<PrecheckSurfaceFlag>,
    pub section_id: String,
    pub required_tier: String,
    pub credit_cost: i64,
}

/// Human-readable display label for a normalized pre-check document category.
pub fn precheck_category_label(category: &str) -> &'static str {
    match category {
        "home_inspection" => "Home Inspection",
        "pest_wdo" => "Pest / WDO Inspection",
        "seller_disclosure_tds" => "Seller Disclosure (TDS/SPQ)",
        "hoa_resale" => "HOA & Reserve Package",
        "prelim_title" => "Preliminary Title Report",
        "natural_hazard" => "Natural Hazard Disclosure (NHD)",
        "cre_offering_memo" => "CRE Offering Memorandum",
        "cre_rent_roll_t12" => "CRE Rent Roll / T-12",
        _ => "Property Document",
    }
}

struct SurfaceFlagRule {
    category: &'static str,
    label: &'static str,
    priority: u8,
    regex: Regex,
}

static SURFACE_FLAG_RULES: Lazy<Vec<SurfaceFlagRule>> = Lazy::new(|| {
    vec![
        SurfaceFlagRule {
            category: "water_intrusion",
            label: "Water intrusion / leak mentions",
            priority: 12,
            regex: Regex::new(
                r"(?i)\b(water intrusion|active leak|water leak|roof leak|plumbing leak|moisture intrusion|water damage|water staining|efflorescence|mold growth|microbial growth|standing water|seepage)\b",
            )
            .expect("water_intrusion regex"),
        },
        SurfaceFlagRule {
            category: "foundation",
            label: "Foundation / structural mentions",
            priority: 11,
            regex: Regex::new(
                r"(?i)\b(foundation crack|structural crack|differential settlement|foundation settlement|slab crack|structural movement|floor slope|sloping floor|retaining wall failure|bowing wall|foundation repair|underpinning)\b",
            )
            .expect("foundation regex"),
        },
        SurfaceFlagRule {
            category: "roof",
            label: "Roof / flashing mentions",
            priority: 10,
            regex: Regex::new(
                r"(?i)\b(roof flashing|flashing defect|damaged flashing|missing flashing|roof damage|roof repair|roof replacement|roof defect|worn shingles|missing shingles|damaged shingles|blistering shingles|rotting fascia|ponding water|aged roof|end of useful life|roofing defect|roofing repair)\b",
            )
            .expect("roof regex"),
        },
        SurfaceFlagRule {
            category: "electrical_panel",
            label: "Electrical panel / wiring mentions",
            priority: 10,
            regex: Regex::new(
                r"(?i)\b(federal pacific|stab-lok|zinsco|sylvania panel|knob[- ]and[- ]tube|aluminum branch wiring|double[- ]tapped|ungrounded outlet|open ground|electrical hazard|overheated breaker|scorched wire|panel replacement|recalled panel|undersized panel|fuse box)\b",
            )
            .expect("electrical_panel regex"),
        },
        SurfaceFlagRule {
            category: "polybutylene",
            label: "Polybutylene / aging piping mentions",
            priority: 9,
            regex: Regex::new(
                r"(?i)\b(polybutylene|quest pipe|galvanized pipe|galvanized plumbing|cast iron drain|orangeburg|corroded pipe|pinhole leak|sewer root intrusion|root intrusion|sewer lateral defect|kitec)\b",
            )
            .expect("polybutylene regex"),
        },
        SurfaceFlagRule {
            category: "special_assessment",
            label: "HOA special assessment / reserve mentions",
            priority: 9,
            regex: Regex::new(
                r"(?i)\b(special assessment|underfunded reserve|reserve shortfall|deferred reserve|dues increase|assessment increase|reserve deficit|unfunded liability|delinquency rate)\b",
            )
            .expect("special_assessment regex"),
        },
        SurfaceFlagRule {
            category: "litigation",
            label: "Litigation / legal dispute mentions",
            priority: 9,
            regex: Regex::new(
                r"(?i)\b(pending litigation|active litigation|lawsuit|construction defect|legal action|lis pendens|arbitration demand|boundary dispute|hoa litigation|class action)\b",
            )
            .expect("litigation regex"),
        },
        SurfaceFlagRule {
            category: "lien",
            label: "Lien / title encumbrance mentions",
            priority: 8,
            regex: Regex::new(
                r"(?i)\b(mechanic'?s lien|tax lien|judgment lien|abstract of judgment|notice of default|ucc-1|delinquent tax|cloud on title|unreleased deed of trust|solar lien|pace lien|hero lien)\b",
            )
            .expect("lien regex"),
        },
        SurfaceFlagRule {
            category: "unpermitted_work",
            label: "Unpermitted work / permit mentions",
            priority: 8,
            regex: Regex::new(
                r"(?i)\b(unpermitted|without permit|without a permit|no permit on file|open permit|expired permit|code violation|notice of violation|non-conforming addition|illegal conversion)\b",
            )
            .expect("unpermitted_work regex"),
        },
        SurfaceFlagRule {
            category: "easement",
            label: "Easement / encroachment mentions",
            priority: 7,
            regex: Regex::new(
                r"(?i)\b(easement|encroachment|right[- ]of[- ]way|shared driveway|prescriptive easement|access easement|utility easement|cc&r violation)\b",
            )
            .expect("easement regex"),
        },
        SurfaceFlagRule {
            category: "pest_wdo",
            label: "Termite / wood-destroying organism mentions",
            priority: 7,
            regex: Regex::new(
                r"(?i)\b(subterranean termite|drywood termite|active infestation|wood[- ]destroying|dry rot|fungus damage|earth[- ]to[- ]wood|cellulose debris|termite damage|section 1 item)\b",
            )
            .expect("pest_wdo regex"),
        },
        SurfaceFlagRule {
            category: "deferred_maintenance",
            label: "Deferred maintenance / CapEx mentions",
            priority: 6,
            regex: Regex::new(
                r"(?i)\b(deferred maintenance|immediate repair|capital expenditure|capex reserve|below[- ]market rent|near[- ]term rollover|lease rollover|vacancy loss|phase i esa|asbestos|lead[- ]based paint|radon|underground storage tank)\b",
            )
            .expect("deferred_maintenance regex"),
        },
    ]
});

static INLINE_PAGE_MARKER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?im)^\s*(?:#{1,4}\s*|\*\*\s*)?\[Page\s+(\d+)\](?:\s*\*\*)?[ \t:—\-]*")
        .expect("page marker regex")
});

static PDF_PAGE_DICT_FALLBACK_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"/Type\s*/Page\b").expect("pdf page fallback regex"));

struct ScannedDocument {
    name: String,
    page_count: u32,
    page_texts: Vec<(u32, String)>,
    total_chars: usize,
    combined_sample: String,
}

fn clean_doc_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "uploaded-document.pdf".to_string()
    } else {
        trimmed.chars().take(140).collect()
    }
}

fn split_text_pages_fast(raw: &str) -> Vec<(u32, String)> {
    let mut pages: Vec<(u32, String)> = Vec::new();
    let mut last_end = 0usize;
    let mut current_page: Option<u32> = None;

    for caps in INLINE_PAGE_MARKER_RE.captures_iter(raw) {
        let m = caps.get(0).unwrap();
        if let Some(pnum) = current_page {
            let chunk = raw[last_end..m.start()].trim();
            if !chunk.is_empty() {
                pages.push((pnum, chunk.to_string()));
            }
        } else {
            let leading = raw[..m.start()].trim();
            if !leading.is_empty() {
                pages.push((1, leading.to_string()));
            }
        }
        current_page = caps.get(1).and_then(|c| c.as_str().parse::<u32>().ok());
        last_end = m.end();
    }

    if let Some(pnum) = current_page {
        let tail = raw[last_end..].trim();
        if !tail.is_empty() {
            pages.push((pnum, tail.to_string()));
        }
    } else {
        let whole = raw.trim();
        if !whole.is_empty() {
            pages.push((1, whole.to_string()));
        }
    }

    pages
}

fn pdf_extract_pages_safe(bytes: &[u8]) -> Option<Vec<String>> {
    let owned = bytes.to_vec();
    std::panic::catch_unwind(move || pdf_extract::extract_text_from_mem_by_pages(&owned).ok())
        .ok()
        .flatten()
}

fn scan_pdf_bytes_local(name: String, bytes: &[u8]) -> std::result::Result<ScannedDocument, GuardrailError> {
    let mut page_texts: Vec<(u32, String)> = Vec::new();
    let mut total_chars: usize = 0;

    if let Ok(doc) = Document::load_mem(bytes) {
        let page_map = doc.get_pages();
        if page_map.len() > MAX_PDF_PAGES {
            return Err(GuardrailError::new(
                "TOO_MANY_PDF_PAGES",
                format!("PDF \"{name}\" exceeds maximum page limit ({MAX_PDF_PAGES} pages)."),
                400,
            ));
        }
        let page_count = page_map.len().max(1) as u32;

        for &page_num in page_map.keys() {
            if total_chars >= MAX_PRECHECK_CHARS_PER_DOC {
                break;
            }
            if let Ok(raw) = doc.extract_text_with_limit(&[page_num], MAX_PAGE_DECOMPRESSED_BYTES) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let remaining = MAX_PRECHECK_CHARS_PER_DOC.saturating_sub(total_chars);
                    let clipped: String = trimmed.chars().take(remaining).collect();
                    total_chars += clipped.chars().count();
                    page_texts.push((page_num, clipped));
                }
            }
        }

        // Pure-Rust fallback via `pdf-extract` if `lopdf` yielded sparse digital text
        // (e.g. custom ToUnicode / CMap encodings). Still $0 and strictly local.
        if total_chars < 25 {
            if let Some(pe_pages) = pdf_extract_pages_safe(bytes) {
                let mut pe_texts: Vec<(u32, String)> = Vec::new();
                let mut pe_chars = 0usize;
                for (idx, raw_p) in pe_pages.into_iter().take(MAX_PDF_PAGES).enumerate() {
                    if pe_chars >= MAX_PRECHECK_CHARS_PER_DOC {
                        break;
                    }
                    let trimmed = raw_p.trim();
                    if !trimmed.is_empty() {
                        let remaining = MAX_PRECHECK_CHARS_PER_DOC.saturating_sub(pe_chars);
                        let clipped: String = trimmed.chars().take(remaining).collect();
                        pe_chars += clipped.chars().count();
                        pe_texts.push(((idx + 1) as u32, clipped));
                    }
                }
                if pe_chars > total_chars {
                    page_texts = pe_texts;
                    total_chars = pe_chars;
                }
            }
        }

        let combined_sample = build_classification_sample(&page_texts);
        return Ok(ScannedDocument {
            name,
            page_count,
            page_texts,
            total_chars,
            combined_sample,
        });
    }

    // Safe fallback if `lopdf` could not parse a non-standard PDF structure
    if let Some(pe_pages) = pdf_extract_pages_safe(bytes) {
        if pe_pages.len() > MAX_PDF_PAGES {
            return Err(GuardrailError::new(
                "TOO_MANY_PDF_PAGES",
                format!("PDF \"{name}\" exceeds maximum page limit ({MAX_PDF_PAGES} pages)."),
                400,
            ));
        }
        let page_count = pe_pages.len().max(1) as u32;
        for (idx, raw_p) in pe_pages.into_iter().enumerate() {
            if total_chars >= MAX_PRECHECK_CHARS_PER_DOC {
                break;
            }
            let trimmed = raw_p.trim();
            if !trimmed.is_empty() {
                let remaining = MAX_PRECHECK_CHARS_PER_DOC.saturating_sub(total_chars);
                let clipped: String = trimmed.chars().take(remaining).collect();
                total_chars += clipped.chars().count();
                page_texts.push(((idx + 1) as u32, clipped));
            }
        }
        let combined_sample = build_classification_sample(&page_texts);
        return Ok(ScannedDocument {
            name,
            page_count,
            page_texts,
            total_chars,
            combined_sample,
        });
    }

    // Last-resort heuristic page count from raw PDF bytes (`/Type /Page` markers)
    let lossy = String::from_utf8_lossy(bytes);
    let heuristic_pages = PDF_PAGE_DICT_FALLBACK_RE
        .find_iter(&lossy)
        .count()
        .clamp(1, MAX_PDF_PAGES) as u32;

    Ok(ScannedDocument {
        name,
        page_count: heuristic_pages,
        page_texts: Vec::new(),
        total_chars: 0,
        combined_sample: String::new(),
    })
}

fn build_classification_sample(page_texts: &[(u32, String)]) -> String {
    let mut out = String::new();
    for (_, text) in page_texts {
        if out.len() >= 12_000 {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        let remaining = 12_000usize.saturating_sub(out.len());
        let chunk: String = text.chars().take(remaining).collect();
        out.push_str(&chunk);
    }
    out
}

fn scan_uploaded_document(doc: &UploadedDocInput) -> std::result::Result<ScannedDocument, GuardrailError> {
    let name = clean_doc_name(&doc.name);

    if let Some(ref b64) = doc.base64 {
        if !b64.trim().is_empty() {
            let bytes = decode_base64_payload(b64)?;
            let lower_name = name.to_ascii_lowercase();
            let looks_like_pdf = bytes.starts_with(b"%PDF")
                || bytes.windows(4).take(1024).any(|w| w == b"%PDF")
                || lower_name.ends_with(".pdf")
                || b64
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("data:application/pdf");

            if looks_like_pdf {
                return scan_pdf_bytes_local(name, &bytes);
            }

            let utf8 = String::from_utf8_lossy(&bytes);
            let page_texts = split_text_pages_fast(&utf8);
            let page_count = page_texts.len().max(1) as u32;
            let total_chars: usize = page_texts.iter().map(|(_, t)| t.chars().count()).sum();
            let combined_sample = build_classification_sample(&page_texts);
            return Ok(ScannedDocument {
                name,
                page_count,
                page_texts,
                total_chars,
                combined_sample,
            });
        }
    }

    if let Some(ref txt) = doc.text {
        let page_texts = split_text_pages_fast(txt);
        let page_count = page_texts.len().max(1) as u32;
        let total_chars: usize = page_texts.iter().map(|(_, t)| t.chars().count()).sum();
        let combined_sample = build_classification_sample(&page_texts);
        return Ok(ScannedDocument {
            name,
            page_count,
            page_texts,
            total_chars,
            combined_sample,
        });
    }

    Err(GuardrailError::new(
        "EMPTY_DOCUMENT",
        format!("Uploaded document \"{name}\" contains neither text nor base64 file data."),
        400,
    ))
}

/// Deterministically classifies a single uploaded document into one of the normalized
/// pre-check categories using filename + extracted digital text heuristics.
pub fn classify_precheck_document(name: &str, text: &str) -> &'static str {
    let name_l = name.to_ascii_lowercase();
    let sample_l: String = text
        .chars()
        .take(10_000)
        .collect::<String>()
        .to_ascii_lowercase();

    let mut scores: BTreeMap<&'static str, i32> = BTreeMap::new();
    for &cat in PRECHECK_DOC_CATEGORIES {
        scores.insert(cat, 0);
    }
    let mut bump = |cat: &'static str, pts: i32| {
        if let Some(v) = scores.get_mut(cat) {
            *v += pts;
        }
    };

    // --- 1. Filename heuristics ---
    if name_l.contains("offering_memo")
        || name_l.contains("offering-memo")
        || name_l.contains("offering memo")
        || name_l.contains("cre_om")
        || name_l.contains("cre-om")
        || name_l.contains("investment_summary")
        || name_l.contains("investment-summary")
        || name_l.contains("marketing_package")
        || name_l.contains("property_memorandum")
        || name_l.starts_with("om_")
        || name_l.starts_with("om-")
        || name_l.contains("_om.")
        || name_l.contains("-om.")
        || name_l == "om.pdf"
    {
        bump("cre_offering_memo", 10);
    }

    if name_l.contains("rent_roll")
        || name_l.contains("rent-roll")
        || name_l.contains("rentroll")
        || name_l.contains("rent roll")
        || name_l.contains("t12")
        || name_l.contains("t-12")
        || name_l.contains("t_12")
        || name_l.contains("trailing_12")
        || name_l.contains("trailing-12")
        || name_l.contains("operating_statement")
        || name_l.contains("operating-statement")
        || name_l.contains("income_expense")
        || name_l.contains("lease_schedule")
    {
        bump("cre_rent_roll_t12", 10);
    }

    if name_l.contains("wdo")
        || name_l.contains("termite")
        || name_l.contains("pest")
        || name_l.contains("wood_destroying")
        || name_l.contains("wood-destroying")
    {
        bump("pest_wdo", 10);
    }

    if name_l.contains("nhd")
        || name_l.contains("natural_hazard")
        || name_l.contains("natural-hazard")
        || name_l.contains("natural hazard")
        || name_l.contains("hazard_disclosure")
        || name_l.contains("hazard-disclosure")
    {
        bump("natural_hazard", 10);
    }

    if name_l.contains("tds")
        || name_l.contains("spq")
        || name_l.contains("avid")
        || name_l.contains("seller_disclosure")
        || name_l.contains("seller-disclosure")
        || name_l.contains("seller disclosure")
        || name_l.contains("transfer_disclosure")
        || name_l.contains("transfer-disclosure")
        || (name_l.contains("disclosure")
            && !name_l.contains("nhd")
            && !name_l.contains("hazard")
            && !name_l.contains("hoa"))
    {
        bump("seller_disclosure_tds", 9);
    }

    if name_l.contains("hoa")
        || name_l.contains("reserve")
        || name_l.contains("cc&r")
        || name_l.contains("ccr")
        || name_l.contains("bylaw")
        || name_l.contains("resale")
        || name_l.contains("condo_docs")
        || name_l.contains("association")
        || name_l.contains("board_minutes")
        || name_l.contains("minutes")
    {
        bump("hoa_resale", 9);
    }

    if name_l.contains("prelim")
        || name_l.contains("title")
        || name_l.contains("alta")
        || name_l.contains("deed")
    {
        bump("prelim_title", 9);
    }

    if name_l.contains("home_inspection")
        || name_l.contains("home-inspection")
        || name_l.contains("home inspection")
        || name_l.contains("general_inspection")
        || name_l.contains("property_inspection")
        || name_l.contains("roof_inspection")
        || name_l.contains("sewer")
        || name_l.contains("foundation")
        || name_l.contains("structural")
        || (name_l.contains("inspection")
            && !name_l.contains("pest")
            && !name_l.contains("wdo")
            && !name_l.contains("termite"))
    {
        bump("home_inspection", 8);
    }

    // --- 2. Extracted digital text heuristics ---
    if sample_l.contains("offering memorandum")
        || sample_l.contains("investment highlights")
        || sample_l.contains("commercial real estate")
        || (sample_l.contains("cap rate") && sample_l.contains("net operating income"))
        || (sample_l.contains("nnn lease") || sample_l.contains("triple net"))
        || (sample_l.contains("debt service coverage") || sample_l.contains("pro forma noi"))
    {
        bump("cre_offering_memo", 12);
    }
    if sample_l.contains("cap rate") || sample_l.contains("net operating income") {
        bump("cre_offering_memo", 5);
    }

    if sample_l.contains("rent roll")
        || sample_l.contains("trailing 12")
        || sample_l.contains("trailing twelve")
        || sample_l.contains("t-12 operating")
        || sample_l.contains("t12 operating")
        || (sample_l.contains("operating statement")
            && (sample_l.contains("gross potential rent")
                || sample_l.contains("effective gross income")
                || sample_l.contains("operating expenses")))
        || (sample_l.contains("scheduled rent") && sample_l.contains("lease expiration"))
        || (sample_l.contains("base rent") && sample_l.contains("cam reimbursement"))
    {
        bump("cre_rent_roll_t12", 12);
    }

    if sample_l.contains("wood destroying pests")
        || sample_l.contains("wood-destroying")
        || sample_l.contains("structural pest control")
        || sample_l.contains("subterranean termite")
        || sample_l.contains("drywood termite")
        || sample_l.contains("wdo inspection")
        || (sample_l.contains("section 1")
            && (sample_l.contains("termite")
                || sample_l.contains("fungus")
                || sample_l.contains("dry rot")))
    {
        bump("pest_wdo", 12);
    }

    if sample_l.contains("transfer disclosure statement")
        || sample_l.contains("seller property questionnaire")
        || sample_l.contains("seller's disclosure")
        || sample_l.contains("seller disclosure")
        || sample_l.contains("real estate transfer disclosure")
        || sample_l.contains("are you (seller) aware of")
        || sample_l.contains("agent visual inspection disclosure")
    {
        bump("seller_disclosure_tds", 12);
    }

    if sample_l.contains("homeowners association")
        || sample_l.contains("reserve study")
        || sample_l.contains("percent funded")
        || sample_l.contains("fully funded balance")
        || sample_l.contains("covenants, conditions and restrictions")
        || sample_l.contains("covenants, conditions, and restrictions")
        || sample_l.contains("condominium project questionnaire")
        || sample_l.contains("resale certificate")
        || (sample_l.contains("special assessment") && sample_l.contains("hoa"))
    {
        bump("hoa_resale", 11);
    }

    if sample_l.contains("preliminary report")
        || sample_l.contains("preliminary title")
        || sample_l.contains("alta commitment")
        || (sample_l.contains("schedule a") && sample_l.contains("schedule b"))
        || (sample_l.contains("deed of trust") && sample_l.contains("vested in"))
        || sample_l.contains("exceptions from coverage")
    {
        bump("prelim_title", 11);
    }

    if sample_l.contains("natural hazard disclosure")
        || sample_l.contains("alquist-priolo")
        || (sample_l.contains("special flood hazard area")
            && sample_l.contains("fire hazard severity"))
        || sample_l.contains("very high fire hazard severity zone")
        || sample_l.contains("seismic hazard zone")
    {
        bump("natural_hazard", 11);
    }

    if sample_l.contains("general home inspection")
        || sample_l.contains("home inspection report")
        || sample_l.contains("property inspection report")
        || sample_l.contains("roof inspection")
        || sample_l.contains("foundation inspection")
        || sample_l.contains("sewer lateral")
        || (sample_l.contains("electrical")
            && sample_l.contains("plumbing")
            && sample_l.contains("hvac"))
        || (sample_l.contains("roof")
            && sample_l.contains("water heater")
            && sample_l.contains("crawlspace"))
    {
        bump("home_inspection", 10);
    }

    let mut best_cat = "other";
    let mut best_score = 0i32;
    for &cat in PRECHECK_DOC_CATEGORIES {
        if cat == "other" {
            continue;
        }
        let sc = *scores.get(cat).unwrap_or(&0);
        if sc > best_score {
            best_score = sc;
            best_cat = cat;
        }
    }
    best_cat
}

fn extract_surface_flags(docs: &[ScannedDocument]) -> Vec<PrecheckSurfaceFlag> {
    // Track the highest-count file per distinct flag category so the teaser surfaces
    // up to 3 distinct, factual, highest-signal flags with zero hallucination.
    let mut best_by_rule: Vec<(u8, PrecheckSurfaceFlag)> = Vec::new();

    for rule in SURFACE_FLAG_RULES.iter() {
        let mut best_doc_mentions = 0usize;
        let mut best_doc_name = String::new();
        let mut best_doc_first_page: Option<u32> = None;

        for doc in docs {
            let mut doc_mentions = 0usize;
            let mut first_page: Option<u32> = None;

            for (page_num, page_text) in &doc.page_texts {
                let count = rule.regex.find_iter(page_text).count();
                if count > 0 {
                    doc_mentions += count;
                    if first_page.is_none() {
                        first_page = Some(*page_num);
                    }
                }
            }

            if doc_mentions > best_doc_mentions {
                best_doc_mentions = doc_mentions;
                best_doc_name = doc.name.clone();
                best_doc_first_page = first_page;
            }
        }

        if best_doc_mentions > 0 {
            best_by_rule.push((
                rule.priority,
                PrecheckSurfaceFlag {
                    category: rule.category.to_string(),
                    label: rule.label.to_string(),
                    file: best_doc_name,
                    mentions: best_doc_mentions,
                    page: best_doc_first_page,
                },
            ));
        }
    }

    // Deterministic ordering: highest mentions first, then highest severity priority, then category name.
    best_by_rule.sort_by(|a, b| {
        b.1.mentions
            .cmp(&a.1.mentions)
            .then_with(|| b.0.cmp(&a.0))
            .then_with(|| a.1.category.cmp(&b.1.category))
    });

    best_by_rule
        .into_iter()
        .take(MAX_SURFACE_FLAGS)
        .map(|(_, flag)| flag)
        .collect()
}

/// Runs deterministic, $0-cost local document pre-check analysis across uploaded PDFs,
/// plain-text disclosures, and `.zip` packets (using existing zip-bomb & size guardrails).
pub fn precheck_documents(
    docs: &[UploadedDocInput],
) -> std::result::Result<DocPrecheckSummary, GuardrailError> {
    let expanded = expand_uploaded_documents_with_zip(docs, MAX_PACKET_DOCUMENTS)?;

    let mut scanned_docs: Vec<ScannedDocument> = Vec::with_capacity(expanded.len());
    for doc in &expanded {
        scanned_docs.push(scan_uploaded_document(doc)?);
    }

    let mut files: Vec<PrecheckFileEntry> = Vec::with_capacity(scanned_docs.len());
    let mut detected_types: Vec<String> = Vec::new();
    let mut total_pages: u32 = 0;
    let mut total_chars: usize = 0;

    for scanned in &scanned_docs {
        let category = classify_precheck_document(&scanned.name, &scanned.combined_sample);
        let cat_str = category.to_string();
        if !detected_types.iter().any(|existing| existing == &cat_str) {
            detected_types.push(cat_str.clone());
        }
        total_pages = total_pages.saturating_add(scanned.page_count);
        total_chars = total_chars.saturating_add(scanned.total_chars);

        files.push(PrecheckFileEntry {
            name: scanned.name.clone(),
            pages: scanned.page_count,
            chars: scanned.total_chars,
            category: cat_str,
            label: precheck_category_label(category).to_string(),
        });
    }

    let surface_flags = extract_surface_flags(&scanned_docs);

    let has_cre = files
        .iter()
        .any(|f| matches!(f.category.as_str(), "cre_offering_memo" | "cre_rent_roll_t12"));
    let only_inspection_or_wdo = !files.is_empty()
        && files
            .iter()
            .all(|f| matches!(f.category.as_str(), "home_inspection" | "pest_wdo"));

    let (section_id, required_tier) = if has_cre {
        ("creReview", "cre_deal")
    } else if only_inspection_or_wdo {
        ("inspection", "single_deal")
    } else {
        ("packetReview", "single_deal")
    };

    Ok(DocPrecheckSummary {
        file_count: files.len(),
        total_pages,
        total_chars,
        detected_types,
        files,
        surface_flags,
        section_id: section_id.to_string(),
        required_tier: required_tier.to_string(),
        credit_cost: 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::pdf::crc32_ieee;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use flate2::{write::DeflateEncoder, Compression};
    use lopdf::{
        content::{Content, Operation},
        dictionary, Object, Stream, StringFormat,
    };
    use std::io::Write;

    fn build_minimal_pdf(pages: &[&[&str]]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();

        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });

        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });

        let mut kids: Vec<Object> = Vec::with_capacity(pages.len());
        for lines in pages {
            let mut ops = vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 11.into()]),
                Operation::new("TL", vec![16.into()]),
                Operation::new("Td", vec![48.into(), 740.into()]),
            ];
            for (i, line) in lines.iter().enumerate() {
                if i > 0 {
                    ops.push(Operation::new("T*", vec![]));
                }
                ops.push(Operation::new(
                    "Tj",
                    vec![Object::String(
                        (*line).as_bytes().to_vec(),
                        StringFormat::Literal,
                    )],
                ));
            }
            ops.push(Operation::new("ET", vec![]));

            let raw = (Content { operations: ops })
                .encode()
                .expect("encode PDF page content");
            let mut stream = Stream::new(dictionary! {}, raw);
            stream.compress().expect("compress PDF stream");
            let content_id = doc.add_object(stream);
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content_id,
                "Resources" => resources_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            });
            kids.push(page_id.into());
        }

        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => pages.len() as i64,
            }),
        );

        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut out = Vec::new();
        doc.save_to(&mut out).expect("save PDF bytes");
        out
    }

    fn build_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf: Vec<u8> = Vec::new();
        let mut cd_records: Vec<Vec<u8>> = Vec::with_capacity(entries.len());

        for &(name, raw) in entries {
            let local_offset = buf.len() as u32;
            let crc = crc32_ieee(raw);
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
            enc.write_all(raw).expect("deflate");
            let comp = enc.finish().expect("finish deflate");
            let name_bytes = name.as_bytes();

            buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            buf.extend_from_slice(&20u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&8u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&crc.to_le_bytes());
            buf.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(name_bytes);
            buf.extend_from_slice(&comp);

            let mut cd = Vec::new();
            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&8u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
            cd_records.push(cd);
        }

        let cd_offset = buf.len() as u32;
        let mut cd_size = 0u32;
        for cd in &cd_records {
            cd_size += cd.len() as u32;
            buf.extend_from_slice(cd);
        }

        buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    }

    #[test]
    fn residential_packet_counts_pages_classifies_and_extracts_top_surface_flags() {
        let insp_pdf = build_minimal_pdf(&[
            &[
                "General Home Inspection Report",
                "Roof flashing is deteriorating near the chimney and worn shingles require roof replacement.",
                "Active water intrusion and water staining observed under the upstairs shower pan.",
            ],
            &[
                "Electrical, Plumbing, and HVAC Summary",
                "Federal Pacific Stab-Lok electrical panel detected in garage; panel replacement recommended.",
                "Second roof flashing gap found near skylight.",
            ],
        ]);
        let tds_pdf = build_minimal_pdf(&[&[
            "Real Estate Transfer Disclosure Statement",
            "Are you (Seller) aware of any unpermitted additions or room conversions? Yes, unpermitted patio enclosure.",
        ]]);
        let hoa_pdf = build_minimal_pdf(&[
            &[
                "Homeowners Association Reserve Study",
                "Current reserve fund is 28 percent funded with a reserve shortfall.",
            ],
            &[
                "Board Meeting Minutes",
                "Proposed special assessment of $12,500 per unit for siding and roof repair.",
            ],
            &[
                "HOA Litigation Addendum",
                "No pending claims reported.",
            ],
        ]);

        let docs = vec![
            UploadedDocInput {
                name: "01_Home_Inspection.pdf".to_string(),
                text: None,
                base64: Some(format!(
                    "data:application/pdf;base64,{}",
                    STANDARD.encode(&insp_pdf)
                )),
            },
            UploadedDocInput {
                name: "02_Seller_TDS.pdf".to_string(),
                text: None,
                base64: Some(STANDARD.encode(&tds_pdf)),
            },
            UploadedDocInput {
                name: "03_HOA_Resale_Package.pdf".to_string(),
                text: None,
                base64: Some(STANDARD.encode(&hoa_pdf)),
            },
        ];

        let summary = precheck_documents(&docs).expect("precheck residential packet");
        assert_eq!(summary.file_count, 3);
        assert_eq!(summary.total_pages, 6);
        assert!(summary.total_chars > 200);
        assert_eq!(
            summary.detected_types,
            vec!["home_inspection", "seller_disclosure_tds", "hoa_resale"]
        );
        assert_eq!(summary.files[0].pages, 2);
        assert_eq!(summary.files[0].category, "home_inspection");
        assert_eq!(summary.files[0].label, "Home Inspection");
        assert_eq!(summary.files[1].pages, 1);
        assert_eq!(summary.files[1].category, "seller_disclosure_tds");
        assert_eq!(summary.files[2].pages, 3);
        assert_eq!(summary.files[2].category, "hoa_resale");
        assert_eq!(summary.section_id, "packetReview");
        assert_eq!(summary.required_tier, "single_deal");
        assert_eq!(summary.credit_cost, 1);

        assert_eq!(summary.surface_flags.len(), 3);
        assert!(summary
            .surface_flags
            .iter()
            .any(|f| f.category == "roof" && f.file == "01_Home_Inspection.pdf" && f.mentions >= 3));
        assert!(summary
            .surface_flags
            .iter()
            .all(|f| f.mentions >= 1 && f.page.is_some()));
    }

    #[test]
    fn inspection_and_wdo_only_routes_to_inspection_section() {
        let insp_pdf = build_minimal_pdf(&[&[
            "General Home Inspection Report",
            "Foundation crack noted on west perimeter wall.",
        ]]);
        let wdo_pdf = build_minimal_pdf(&[&[
            "Structural Pest Control Report",
            "Section 1 item: subterranean termite activity and dry rot in garage trim.",
        ]]);

        let summary = precheck_documents(&[
            UploadedDocInput {
                name: "Home_Inspection.pdf".to_string(),
                text: None,
                base64: Some(STANDARD.encode(&insp_pdf)),
            },
            UploadedDocInput {
                name: "Termite_WDO.pdf".to_string(),
                text: None,
                base64: Some(STANDARD.encode(&wdo_pdf)),
            },
        ])
        .expect("precheck inspection + wdo");

        assert_eq!(summary.section_id, "inspection");
        assert_eq!(summary.required_tier, "single_deal");
        assert_eq!(summary.detected_types, vec!["home_inspection", "pest_wdo"]);
        assert!(summary
            .surface_flags
            .iter()
            .any(|f| f.category == "pest_wdo" && f.file == "Termite_WDO.pdf"));
    }

    #[test]
    fn cre_documents_route_to_cre_review_and_cre_deal_tier() {
        let om_pdf = build_minimal_pdf(&[&[
            "CONFIDENTIAL OFFERING MEMORANDUM",
            "12-Unit Retail Strip Center - 6.25% Cap Rate - Net Operating Income $410,000",
            "NNN Lease structure with near-term rollover risk and deferred maintenance noted on parking lot.",
        ]]);
        let t12_pdf = build_minimal_pdf(&[&[
            "Trailing 12 Operating Statement and Rent Roll",
            "Scheduled rent and lease expiration schedule for suites 101-112.",
        ]]);

        let summary = precheck_documents(&[
            UploadedDocInput {
                name: "Oak_Plaza_Offering_Memo.pdf".to_string(),
                text: None,
                base64: Some(STANDARD.encode(&om_pdf)),
            },
            UploadedDocInput {
                name: "Oak_Plaza_T12_Rent_Roll.pdf".to_string(),
                text: None,
                base64: Some(STANDARD.encode(&t12_pdf)),
            },
        ])
        .expect("precheck cre docs");

        assert_eq!(summary.file_count, 2);
        assert_eq!(summary.total_pages, 2);
        assert_eq!(
            summary.detected_types,
            vec!["cre_offering_memo", "cre_rent_roll_t12"]
        );
        assert_eq!(summary.section_id, "creReview");
        assert_eq!(summary.required_tier, "cre_deal");
        assert!(summary
            .surface_flags
            .iter()
            .any(|f| f.category == "deferred_maintenance"));
    }

    #[test]
    fn zip_packet_unpacks_and_scanned_pdf_produces_zero_hallucinated_flags() {
        let scanned_pdf = build_minimal_pdf(&[&[], &[], &[], &[]]);
        let title_pdf = build_minimal_pdf(&[&[
            "Preliminary Report - Schedule A and Schedule B",
            "Exceptions from coverage include a utility easement and an unreleased deed of trust.",
        ]]);

        let zip_bytes = build_test_zip(&[
            ("01_Home_Inspection_Scan.pdf", &scanned_pdf),
            ("02_Prelim_Title.pdf", &title_pdf),
        ]);

        let summary = precheck_documents(&[UploadedDocInput {
            name: "Disclosure_Packet.zip".to_string(),
            text: None,
            base64: Some(format!(
                "data:application/zip;base64,{}",
                STANDARD.encode(&zip_bytes)
            )),
        }])
        .expect("precheck zip packet");

        assert_eq!(summary.file_count, 2);
        assert_eq!(summary.total_pages, 5);
        assert_eq!(summary.files[0].name, "01_Home_Inspection_Scan.pdf");
        assert_eq!(summary.files[0].pages, 4);
        assert_eq!(summary.files[0].chars, 0);
        assert_eq!(summary.files[0].category, "home_inspection");
        assert_eq!(summary.files[1].category, "prelim_title");
        assert_eq!(summary.section_id, "packetReview");
        assert_eq!(summary.required_tier, "single_deal");

        // Ensure zero flags are attributed to the textless scanned PDF
        assert!(summary
            .surface_flags
            .iter()
            .all(|f| f.file != "01_Home_Inspection_Scan.pdf"));
        assert!(summary
            .surface_flags
            .iter()
            .any(|f| f.category == "easement" || f.category == "lien"));
    }

    #[test]
    fn clean_document_emits_no_surface_flags_and_empty_input_errors() {
        let benign_pdf = build_minimal_pdf(&[&[
            "Natural Hazard Disclosure Statement",
            "Property is outside Alquist-Priolo and Special Flood Hazard Area zones.",
        ]]);

        let summary = precheck_documents(&[UploadedDocInput {
            name: "NHD_Report.pdf".to_string(),
            text: None,
            base64: Some(STANDARD.encode(&benign_pdf)),
        }])
        .expect("precheck benign doc");

        assert_eq!(summary.file_count, 1);
        assert_eq!(summary.files[0].category, "natural_hazard");
        assert!(summary.surface_flags.is_empty());

        let err = precheck_documents(&[]).unwrap_err();
        assert_eq!(err.code, "MISSING_DOCUMENTS");
        assert_eq!(err.status, 400);
    }
}
