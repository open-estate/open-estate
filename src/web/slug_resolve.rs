//! Canonical report slug alias resolution and US street-address slug recovery.
//!
//! Solves three real-world failure modes on `/r/:slug/` and `/r/:slug/report.json`:
//! 1. **Directional / suffix / unit slug mismatches** between user/listing raw slugs
//!    (e.g. `243-east-synthgrove-ave-4-campbell-ca-95008`, `...-unit-4-...`, `...-avenue-...`)
//!    and Census-canonical cached slugs (`243-e-synthgrove-ave-4-campbell-ca-95008`).
//! 2. **Queue / listing slug aliases** recorded in `report_build_queue` or `listings`.
//! 3. **Uncached valid US address slugs** visited directly at `/r/<us-address-slug>/`:
//!    recovers the exact listing address (with coordinates) or reconstructs the validated
//!    US street address so `GET /r/:slug/` redirects cleanly to `/report?address=...`
//!    instead of stranding users on a dead-end 404.

use crate::db::{CachedReportRecord, DbStore};
use crate::guardrails::{apply_security_headers, validate_street_address_input};
use crate::registry::us_geo::state_fips_for_abbr;
use crate::shared::{slugify, title_case};
use crate::web::server::{sanitize_us_coord_hint, AppState};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use std::collections::HashSet;

const MAX_ALIAS_CANDIDATES: usize = 24;

/// Sanitizes a raw URL slug parameter into lowercase ASCII `[a-z0-9-]` with collapsed hyphens.
pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(160));
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if lower == '-' && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 160 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn dir_full_to_abbr(tok: &str) -> Option<&'static str> {
    match tok {
        "north" => Some("n"),
        "south" => Some("s"),
        "east" => Some("e"),
        "west" => Some("w"),
        "northeast" => Some("ne"),
        "northwest" => Some("nw"),
        "southeast" => Some("se"),
        "southwest" => Some("sw"),
        _ => None,
    }
}

fn dir_abbr_to_full(tok: &str) -> Option<&'static str> {
    match tok {
        "n" => Some("north"),
        "s" => Some("south"),
        "e" => Some("east"),
        "w" => Some("west"),
        "ne" => Some("northeast"),
        "nw" => Some("northwest"),
        "se" => Some("southeast"),
        "sw" => Some("southwest"),
        _ => None,
    }
}

fn is_dir_token(tok: &str) -> bool {
    dir_full_to_abbr(tok).is_some() || dir_abbr_to_full(tok).is_some()
}

fn street_type_full_to_abbr(tok: &str) -> Option<&'static str> {
    match tok {
        "avenue" => Some("ave"),
        "street" => Some("st"),
        "road" => Some("rd"),
        "drive" => Some("dr"),
        "lane" => Some("ln"),
        "court" => Some("ct"),
        "place" => Some("pl"),
        "boulevard" => Some("blvd"),
        "circle" => Some("cir"),
        "terrace" => Some("ter"),
        "parkway" => Some("pkwy"),
        "highway" => Some("hwy"),
        "trail" => Some("trl"),
        "square" => Some("sq"),
        "expressway" => Some("expy"),
        "freeway" => Some("fwy"),
        "crossing" => Some("xing"),
        "calle" => Some("cll"),
        "alley" => Some("aly"),
        "plaza" => Some("plz"),
        "point" => Some("pt"),
        "ridge" => Some("rdg"),
        "creek" => Some("crk"),
        "valley" => Some("vly"),
        "cove" => Some("cv"),
        "bend" => Some("bnd"),
        "glen" => Some("gln"),
        "hill" => Some("hl"),
        "knoll" => Some("knl"),
        "view" => Some("vw"),
        _ => None,
    }
}

fn street_type_abbr_to_full(tok: &str) -> Option<&'static str> {
    match tok {
        "ave" => Some("avenue"),
        "st" => Some("street"),
        "rd" => Some("road"),
        "dr" => Some("drive"),
        "ln" => Some("lane"),
        "ct" => Some("court"),
        "pl" => Some("place"),
        "blvd" => Some("boulevard"),
        "cir" => Some("circle"),
        "ter" => Some("terrace"),
        "pkwy" => Some("parkway"),
        "hwy" => Some("highway"),
        "trl" => Some("trail"),
        "sq" => Some("square"),
        "cll" => Some("calle"),
        _ => None,
    }
}

fn is_street_type_token(tok: &str) -> bool {
    street_type_full_to_abbr(tok).is_some()
        || street_type_abbr_to_full(tok).is_some()
        || matches!(
            tok,
            "way"
                | "loop"
                | "expy"
                | "fwy"
                | "xing"
                | "aly"
                | "plz"
                | "pt"
                | "rdg"
                | "crk"
                | "vly"
                | "cv"
                | "bnd"
                | "gln"
                | "hl"
                | "knl"
                | "vw"
                | "run"
                | "pass"
                | "path"
                | "row"
                | "walk"
                | "pike"
                | "mall"
                | "real"
        )
}

fn is_unit_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "unit"
            | "apt"
            | "apartment"
            | "ste"
            | "suite"
            | "fl"
            | "floor"
            | "rm"
            | "room"
            | "bldg"
            | "no"
            | "num"
            | "lot"
            | "spc"
            | "space"
    )
}

fn unit_display_label(tok: &str) -> &'static str {
    match tok {
        "apt" | "apartment" => "Apt",
        "ste" | "suite" => "Ste",
        "fl" | "floor" => "Fl",
        "rm" | "room" => "Rm",
        "bldg" => "Bldg",
        "lot" => "Lot",
        "spc" | "space" => "Spc",
        _ => "Unit",
    }
}

fn is_zip5(tok: &str) -> bool {
    tok.len() == 5 && tok.bytes().all(|b| b.is_ascii_digit()) && tok != "00000"
}

fn is_house_number(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if bytes.is_empty() || bytes.len() > 8 {
        return false;
    }
    if !bytes[0].is_ascii_digit() {
        return false;
    }
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    !bytes.iter().all(|&b| b == b'0')
}

fn is_bare_unit_token(tok: &str) -> bool {
    if tok.is_empty() || tok.len() > 6 || is_zip5(tok) {
        return false;
    }
    if !tok.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    let has_digit = tok.bytes().any(|b| b.is_ascii_digit());
    let single_letter = tok.len() == 1 && tok.as_bytes()[0].is_ascii_alphabetic();
    has_digit || single_letter
}

fn full_state_to_abbr(tokens: &[&str]) -> Option<(usize, &'static str)> {
    if tokens.len() >= 2 {
        let pair = (tokens[tokens.len() - 2], tokens[tokens.len() - 1]);
        let two = match pair {
            ("new", "hampshire") => Some("nh"),
            ("new", "jersey") => Some("nj"),
            ("new", "mexico") => Some("nm"),
            ("new", "york") => Some("ny"),
            ("north", "carolina") => Some("nc"),
            ("north", "dakota") => Some("nd"),
            ("rhode", "island") => Some("ri"),
            ("south", "carolina") => Some("sc"),
            ("south", "dakota") => Some("sd"),
            ("west", "virginia") => Some("wv"),
            ("puerto", "rico") => Some("pr"),
            _ => None,
        };
        if let Some(abbr) = two {
            return Some((2, abbr));
        }
    }
    if tokens.len() >= 3
        && tokens[tokens.len() - 3] == "district"
        && tokens[tokens.len() - 2] == "of"
        && tokens[tokens.len() - 1] == "columbia"
    {
        return Some((3, "dc"));
    }
    let last = *tokens.last()?;
    let one = match last {
        "alabama" => Some("al"),
        "alaska" => Some("ak"),
        "arizona" => Some("az"),
        "arkansas" => Some("ar"),
        "california" => Some("ca"),
        "colorado" => Some("co"),
        "connecticut" => Some("ct"),
        "delaware" => Some("de"),
        "florida" => Some("fl"),
        "georgia" => Some("ga"),
        "hawaii" => Some("hi"),
        "idaho" => Some("id"),
        "illinois" => Some("il"),
        "indiana" => Some("in"),
        "iowa" => Some("ia"),
        "kansas" => Some("ks"),
        "kentucky" => Some("ky"),
        "louisiana" => Some("la"),
        "maine" => Some("me"),
        "maryland" => Some("md"),
        "massachusetts" => Some("ma"),
        "michigan" => Some("mi"),
        "minnesota" => Some("mn"),
        "mississippi" => Some("ms"),
        "missouri" => Some("mo"),
        "montana" => Some("mt"),
        "nebraska" => Some("ne"),
        "nevada" => Some("nv"),
        "ohio" => Some("oh"),
        "oklahoma" => Some("ok"),
        "oregon" => Some("or"),
        "pennsylvania" => Some("pa"),
        "tennessee" => Some("tn"),
        "texas" => Some("tx"),
        "utah" => Some("ut"),
        "vermont" => Some("vt"),
        "virginia" => Some("va"),
        "washington" => Some("wa"),
        "wisconsin" => Some("wi"),
        "wyoming" => Some("wy"),
        _ => None,
    }?;
    Some((1, one))
}

#[derive(Debug, Clone)]
struct ParsedSlugParts<'a> {
    house_num: &'a str,
    pre_dir: Option<&'a str>,
    street_name: Vec<&'a str>,
    street_type: Option<&'a str>,
    post_dir: Option<&'a str>,
    unit_kind: Option<&'a str>,
    unit_val: Option<&'a str>,
    city: Vec<&'a str>,
    state: &'a str,
    zip: &'a str,
}

fn parse_us_address_slug<'a>(tokens: &[&'a str]) -> Option<ParsedSlugParts<'a>> {
    if tokens.len() < 4 {
        return None;
    }
    let mut end = tokens.len();
    if end >= 5 && matches!(tokens[end - 1], "usa" | "us") && is_zip5(tokens[end - 2]) {
        end -= 1;
    } else if end >= 6
        && tokens[end - 2] == "united"
        && tokens[end - 1] == "states"
        && is_zip5(tokens[end - 3])
    {
        end -= 2;
    }

    if end < 4 {
        return None;
    }
    let house_num = tokens[0];
    if !is_house_number(house_num) {
        return None;
    }
    let zip = tokens[end - 1];
    if !is_zip5(zip) {
        return None;
    }

    let before_zip = &tokens[1..end - 1];
    if before_zip.len() < 2 {
        return None;
    }

    let (state, mid_end) = {
        let last = before_zip[before_zip.len() - 1];
        if last.len() == 2 && state_fips_for_abbr(&last.to_ascii_uppercase()).is_some() {
            (last, before_zip.len() - 1)
        } else if let Some((consumed, abbr)) = full_state_to_abbr(before_zip) {
            if before_zip.len() <= consumed {
                return None;
            }
            (abbr, before_zip.len() - consumed)
        } else {
            return None;
        }
    };

    let mid = &before_zip[..mid_end];
    if mid.len() < 2 {
        return None;
    }

    let mut pos = 0usize;
    let pre_dir = if mid.len() >= 3 && is_dir_token(mid[0]) {
        pos = 1;
        Some(mid[0])
    } else {
        None
    };

    // Street name must consume at least 1 token (`pos`), so search for the first street-type
    // token at `i >= pos + 1` that leaves at least 1 city token after it (`i + 1 < mid.len()`).
    let mut st_type_idx: Option<usize> = None;
    for i in (pos + 1)..mid.len().saturating_sub(1) {
        if is_street_type_token(mid[i]) {
            st_type_idx = Some(i);
            break;
        }
    }

    if let Some(ti) = st_type_idx {
        let street_name = mid[pos..ti].to_vec();
        let street_type = Some(mid[ti]);
        let mut cursor = ti + 1;

        // Optional post-direction (`NW`, `N`, `East`, etc.) if >= 1 city token remains.
        let post_dir = if cursor + 1 < mid.len() && is_dir_token(mid[cursor]) {
            let d = mid[cursor];
            cursor += 1;
            Some(d)
        } else {
            None
        };

        // Optional unit designator (explicit `unit-4`/`apt-4b` or bare `#4` -> `4`) if >= 1 city token remains.
        let (unit_kind, unit_val) = if cursor + 2 < mid.len()
            && is_unit_keyword(mid[cursor])
            && is_bare_unit_token(mid[cursor + 1])
        {
            let k = mid[cursor];
            let v = mid[cursor + 1];
            cursor += 2;
            (Some(k), Some(v))
        } else if cursor + 1 < mid.len() && is_bare_unit_token(mid[cursor]) {
            let v = mid[cursor];
            cursor += 1;
            (None, Some(v))
        } else {
            (None, None)
        };

        let city = mid[cursor..].to_vec();
        if street_name.is_empty() || city.is_empty() {
            return None;
        }
        return Some(ParsedSlugParts {
            house_num,
            pre_dir,
            street_name,
            street_type,
            post_dir,
            unit_kind,
            unit_val,
            city,
            state,
            zip,
        });
    }

    // No standard street suffix found (e.g. `100-broadway-oakland-ca-94607`).
    let has_street_letters = mid
        .iter()
        .any(|t| t.bytes().filter(|b| b.is_ascii_alphabetic()).count() >= 2);
    if !has_street_letters {
        return None;
    }
    Some(ParsedSlugParts {
        house_num,
        pre_dir,
        street_name: mid[pos..].to_vec(),
        street_type: None,
        post_dir: None,
        unit_kind: None,
        unit_val: None,
        city: Vec::new(),
        state,
        zip,
    })
}

fn assemble_slug(
    house_num: &str,
    pre_dir: Option<&str>,
    street_name: &[&str],
    street_type: Option<&str>,
    post_dir: Option<&str>,
    unit_kind: Option<&str>,
    unit_val: Option<&str>,
    city: &[&str],
    state: &str,
    zip: &str,
) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(12);
    parts.push(house_num);
    if let Some(d) = pre_dir {
        parts.push(d);
    }
    parts.extend_from_slice(street_name);
    if let Some(t) = street_type {
        parts.push(t);
    }
    if let Some(d) = post_dir {
        parts.push(d);
    }
    if let Some(v) = unit_val {
        if let Some(k) = unit_kind {
            parts.push(k);
        }
        parts.push(v);
    }
    parts.extend_from_slice(city);
    parts.push(state);
    parts.push(zip);
    let joined = parts.join("-");
    joined
        .chars()
        .take(80)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

/// Generates a bounded, priority-ordered list of plausible canonical/variant US address slugs
/// for `raw_slug` (excluding `clean_slug` itself).
///
/// Examples:
/// - `243-east-synthgrove-ave-4-campbell-ca-95008` -> `["243-e-synthgrove-ave-4-campbell-ca-95008", ...]`
/// - `243-e-synthgrove-ave-unit-4-campbell-ca-95008` -> `["243-e-synthgrove-ave-4-campbell-ca-95008", ...]`
/// - `1600-synthcivic-avenue-northwest-washington-dc-20500` -> `["1600-synthcivic-ave-nw-washington-dc-20500", ...]`
pub fn generate_slug_alias_candidates(raw_slug: &str) -> Vec<String> {
    let clean = sanitize_slug(raw_slug);
    if clean.is_empty() {
        return Vec::new();
    }
    let tokens: Vec<&str> = clean.split('-').filter(|t| !t.is_empty()).collect();
    if tokens.len() < 3 {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(clean.clone());

    let mut push = |cand: String| {
        if out.len() < MAX_ALIAS_CANDIDATES && !cand.is_empty() && seen.insert(cand.clone()) {
            out.push(cand);
        }
    };

    if let Some(p) = parse_us_address_slug(&tokens) {
        let abbr_pre = p.pre_dir.map(|d| dir_full_to_abbr(d).unwrap_or(d));
        let full_pre = p.pre_dir.map(|d| dir_abbr_to_full(d).unwrap_or(d));

        let abbr_st = p
            .street_type
            .map(|t| street_type_full_to_abbr(t).unwrap_or(t));
        let full_st = p
            .street_type
            .map(|t| street_type_abbr_to_full(t).unwrap_or(t));

        let abbr_post = p.post_dir.map(|d| dir_full_to_abbr(d).unwrap_or(d));
        let full_post = p.post_dir.map(|d| dir_abbr_to_full(d).unwrap_or(d));

        let mut unit_kinds: Vec<Option<&str>> = Vec::with_capacity(4);
        if p.unit_val.is_some() {
            unit_kinds.push(p.unit_kind);
            if p.unit_kind.is_some() {
                unit_kinds.push(None);
            }
            for alt in [Some("unit"), Some("apt"), Some("ste")] {
                if !unit_kinds.contains(&alt) {
                    unit_kinds.push(alt);
                }
            }
        } else {
            unit_kinds.push(None);
        }

        // Priority 1: Fully USPS-abbreviated (Census canonical format) with original then alt units.
        for &uk in &unit_kinds {
            push(assemble_slug(
                p.house_num,
                abbr_pre,
                &p.street_name,
                abbr_st,
                abbr_post,
                uk,
                p.unit_val,
                &p.city,
                p.state,
                p.zip,
            ));
        }

        // Priority 2: Original direction/suffix with alternate unit designators.
        for &uk in &unit_kinds {
            push(assemble_slug(
                p.house_num,
                p.pre_dir,
                &p.street_name,
                p.street_type,
                p.post_dir,
                uk,
                p.unit_val,
                &p.city,
                p.state,
                p.zip,
            ));
        }

        // Priority 3: Expanded direction + abbreviated street type (common MLS/listing form).
        for &uk in &unit_kinds {
            push(assemble_slug(
                p.house_num,
                full_pre,
                &p.street_name,
                abbr_st,
                full_post,
                uk,
                p.unit_val,
                &p.city,
                p.state,
                p.zip,
            ));
        }

        // Priority 4: Expanded direction + expanded street type (Nominatim / OSM fallback form).
        for &uk in unit_kinds.iter().take(2) {
            push(assemble_slug(
                p.house_num,
                full_pre,
                &p.street_name,
                full_st,
                full_post,
                uk,
                p.unit_val,
                &p.city,
                p.state,
                p.zip,
            ));
            push(assemble_slug(
                p.house_num,
                abbr_pre,
                &p.street_name,
                full_st,
                abbr_post,
                uk,
                p.unit_val,
                &p.city,
                p.state,
                p.zip,
            ));
        }
    } else {
        // Fallback for partial slugs without ZIP (e.g. `243-east-synthgrove-ave-campbell-ca`):
        // swap pre-direction at token 1 and street suffix tokens conservatively.
        if is_house_number(tokens[0]) {
            let mut abbr_toks: Vec<&str> = tokens.clone();
            let mut exp_toks: Vec<&str> = tokens.clone();
            if let Some(d) = dir_full_to_abbr(abbr_toks[1]) {
                abbr_toks[1] = d;
            }
            if let Some(d) = dir_abbr_to_full(exp_toks[1]) {
                exp_toks[1] = d;
            }
            for i in 2..abbr_toks.len().saturating_sub(1) {
                if let Some(st) = street_type_full_to_abbr(abbr_toks[i]) {
                    abbr_toks[i] = st;
                    break;
                }
            }
            push(abbr_toks.join("-"));
            push(exp_toks.join("-"));
        }
    }

    out
}

/// Reconstructs a validated US street address from a structured US address slug such as
/// `243-east-synthgrove-ave-4-campbell-ca-95008` -> `"243 East Synthgrove Ave #4, Campbell, CA 95008"`.
///
/// Returns `None` for non-address slugs (missing house number, invalid state, missing 5-digit ZIP,
/// or failing `validate_street_address_input`).
pub fn reconstruct_us_address_from_slug(raw_slug: &str) -> Option<String> {
    let clean = sanitize_slug(raw_slug);
    if clean.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = clean.split('-').filter(|t| !t.is_empty()).collect();
    let p = parse_us_address_slug(&tokens)?;

    let mut street_parts: Vec<String> = Vec::with_capacity(8);
    street_parts.push(p.house_num.to_ascii_uppercase());
    if let Some(d) = p.pre_dir {
        street_parts.push(format_dir_display(d));
    }
    for tok in &p.street_name {
        street_parts.push(title_case(tok));
    }
    if let Some(st) = p.street_type {
        street_parts.push(title_case(st));
    }
    if let Some(d) = p.post_dir {
        street_parts.push(format_dir_display(d));
    }
    if let Some(val) = p.unit_val {
        let up_val = val.to_ascii_uppercase();
        if let Some(kind) = p.unit_kind {
            street_parts.push(format!("{} {up_val}", unit_display_label(kind)));
        } else {
            street_parts.push(format!("#{up_val}"));
        }
    }

    let street_line = street_parts.join(" ");
    let state_up = p.state.to_ascii_uppercase();
    let candidate = if !p.city.is_empty() {
        let city_line = p
            .city
            .iter()
            .map(|t| title_case(t))
            .collect::<Vec<_>>()
            .join(" ");
        format!("{street_line}, {city_line}, {state_up} {}", p.zip)
    } else {
        format!("{street_line}, {state_up} {}", p.zip)
    };

    validate_street_address_input(&candidate).ok()
}

fn format_dir_display(tok: &str) -> String {
    match tok {
        "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw" => tok.to_ascii_uppercase(),
        _ => title_case(tok),
    }
}

/// Resolves `raw_slug` to the canonical slug of an existing row in `cached_reports`, checking:
/// 1. Exact `slug` match
/// 2. Batched alias candidates (`East` <-> `E`, `Avenue` <-> `Ave`, `#4` <-> `unit-4` / `apt-4`, etc.)
/// 3. `report_build_queue` mapping (`raw_slug` -> canonical `address` / `job_id` slug)
/// 4. `listings` mapping (`report_slug` / `external_id` -> canonical `address` slug)
pub async fn resolve_canonical_cached_slug(db: &DbStore, raw_slug: &str) -> Option<String> {
    let clean = sanitize_slug(raw_slug);
    if clean.is_empty() {
        return None;
    }

    if let Ok(Some(hdr)) = db.get_report_header(&clean).await {
        return Some(hdr.slug);
    }

    let aliases = generate_slug_alias_candidates(&clean);
    if !aliases.is_empty() {
        if let Ok(headers) = db.get_report_headers_batch(&aliases).await {
            for cand in &aliases {
                if let Some(hdr) = headers.get(cand) {
                    return Some(hdr.slug.clone());
                }
            }
        }
    }

    if let Ok(Some(qjob)) = db.get_build_queue_job(&clean).await {
        let mut queue_candidates = Vec::new();
        let addr_slug = slugify(&qjob.address);
        if !addr_slug.is_empty() && addr_slug != clean {
            queue_candidates.push(addr_slug.clone());
            queue_candidates.extend(generate_slug_alias_candidates(&addr_slug));
        }
        if let Some(ref jid) = qjob.id {
            if let Ok(Some(canon_q)) = db.get_build_queue_job_by_id(jid).await {
                if !canon_q.slug.is_empty() && canon_q.slug != clean {
                    queue_candidates.push(canon_q.slug);
                }
            }
        }
        if !queue_candidates.is_empty() {
            if let Ok(headers) = db.get_report_headers_batch(&queue_candidates).await {
                for cand in &queue_candidates {
                    if let Some(hdr) = headers.get(cand) {
                        return Some(hdr.slug.clone());
                    }
                }
            }
        }
    }

    if let Ok(rows) = db.list_listings_for_engagement(&clean, None).await {
        let mut listing_candidates = Vec::new();
        for row in rows {
            if let Some(rs) = row.report_slug.as_deref().map(sanitize_slug) {
                if !rs.is_empty() && rs != clean {
                    listing_candidates.push(rs);
                }
            }
            let addr_slug = slugify(&row.address);
            if !addr_slug.is_empty() {
                if addr_slug != clean {
                    listing_candidates.push(addr_slug.clone());
                }
                listing_candidates.extend(generate_slug_alias_candidates(&addr_slug));
            }
        }
        if !listing_candidates.is_empty() {
            if let Ok(headers) = db.get_report_headers_batch(&listing_candidates).await {
                for cand in &listing_candidates {
                    if let Some(hdr) = headers.get(cand) {
                        return Some(hdr.slug.clone());
                    }
                }
            }
        }
    }

    None
}

/// Resolves an alias slug to a cached report (DB or disk fallback) when an exact lookup missed.
pub(crate) async fn get_cached_or_disk_report_by_alias(
    state: &AppState,
    clean_slug: &str,
) -> Option<CachedReportRecord> {
    if let Some(canon_slug) = resolve_canonical_cached_slug(&state.db, clean_slug).await {
        if canon_slug != clean_slug {
            if let Ok(Some(rec)) = state.db.get_cached_report(&canon_slug).await {
                return Some(rec);
            }
        }
    }

    if state.reports_dir.is_dir() {
        for cand in generate_slug_alias_candidates(clean_slug) {
            let rj_path = state.reports_dir.join(&cand).join("report.json");
            if let Ok(raw_json) = tokio::fs::read_to_string(&rj_path).await {
                if let Ok(rep) = serde_json::from_str::<serde_json::Value>(&raw_json) {
                    if rep.get("error").is_none() {
                        let _ = state.db.put_cached_report(&cand, &rep, None).await;
                        if let Ok(Some(rec)) = state.db.get_cached_report(&cand).await {
                            return Some(rec);
                        }
                    }
                }
            }
        }
    }

    None
}

fn extract_safe_lang_query_param(raw_query: &str) -> Option<String> {
    for pair in raw_query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k.eq_ignore_ascii_case("lang") {
            let trimmed = v.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 16
                && trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn build_report_redirect_response(
    address: &str,
    coords: Option<(f64, f64)>,
    lang: Option<&str>,
) -> Option<Response> {
    let mut loc = format!("/report?address={}", urlencoding::encode(address));
    if let Some((la, lo)) = coords {
        loc.push_str(&format!("&lat={la:.6}&lon={lo:.6}"));
    }
    if let Some(l) = lang.filter(|s| !s.is_empty()) {
        loc.push_str(&format!("&lang={}", urlencoding::encode(l)));
    }
    let hv = HeaderValue::from_str(&loc).ok()?;
    let mut resp = StatusCode::FOUND.into_response();
    resp.headers_mut().insert(header::LOCATION, hv);
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    apply_security_headers(resp.headers_mut());
    Some(resp)
}

/// Builds a `302 Found` redirect from an alias `/r/<alias>/` to `/r/<canonical_slug>/`
/// preserving any safe query string (e.g. `?lang=zh`).
pub(crate) fn canonical_report_slug_redirect(canon_slug: &str, raw_query: &str) -> Response {
    let mut loc = format!("/r/{}/", urlencoding::encode(canon_slug));
    let clean_q = raw_query.trim();
    if !clean_q.is_empty() && !clean_q.contains('\r') && !clean_q.contains('\n') {
        loc.push('?');
        loc.push_str(clean_q);
    }
    let mut resp = StatusCode::FOUND.into_response();
    if let Ok(hv) = HeaderValue::from_str(&loc) {
        resp.headers_mut().insert(header::LOCATION, hv);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    apply_security_headers(resp.headers_mut());
    resp
}

/// Attempts to recover an uncached `GET /r/:slug/` browser request by redirecting to
/// `/report?address=...` when `clean_slug` corresponds to:
/// 1. An active in-flight build job (`job_mgr`)
/// 2. A non-failed `report_build_queue` row
/// 3. A known listing in `listings` (preserving verified US coordinates)
/// 4. A strictly valid US street-address slug (`<house-num>-<street>-<state>-<zip5>`)
///
/// Returns `None` for non-address / unknown slugs so genuine 404s remain `404 NOT_FOUND`.
pub(crate) async fn resolve_uncached_report_slug_redirect(
    state: &AppState,
    clean_slug: &str,
    raw_query: &str,
) -> Option<Response> {
    if clean_slug.is_empty() {
        return None;
    }
    let lang = extract_safe_lang_query_param(raw_query);
    let aliases = generate_slug_alias_candidates(clean_slug);

    // 1. In-memory active build job
    for cand in std::iter::once(clean_slug).chain(aliases.iter().map(String::as_str)) {
        if let Some(snap) = state.job_mgr.get_by_slug(cand) {
            if !snap.done && snap.error.is_none() {
                if let Ok(valid_addr) = validate_street_address_input(&snap.address) {
                    return build_report_redirect_response(&valid_addr, None, lang.as_deref());
                }
            }
        }
    }

    // 2. Persistent build queue row
    for cand in std::iter::once(clean_slug).chain(aliases.iter().take(2).map(String::as_str)) {
        if let Ok(Some(qjob)) = state.db.get_build_queue_job(cand).await {
            if qjob.status == "failed" && qjob.error.as_deref() == Some("ADDRESS_NOT_FOUND") {
                return None;
            }
            if let Ok(valid_addr) = validate_street_address_input(&qjob.address) {
                return build_report_redirect_response(&valid_addr, None, lang.as_deref());
            }
        }
    }

    // 3. Matching listing in `listings` table (recovers legacy rows or listings with raw slug)
    for cand in std::iter::once(clean_slug).chain(aliases.iter().take(3).map(String::as_str)) {
        if let Ok(rows) = state.db.list_listings_for_engagement(cand, None).await {
            for row in rows {
                if let Ok(valid_addr) = validate_street_address_input(&row.address) {
                    let coords = sanitize_us_coord_hint(row.lat, row.lon);
                    return build_report_redirect_response(&valid_addr, coords, lang.as_deref());
                }
            }
        }
    }

    // 4. Structured US street-address slug fallback (e.g. `243-east-synthgrove-ave-4-campbell-ca-95008`)
    if let Some(addr) = reconstruct_us_address_from_slug(clean_slug) {
        return build_report_redirect_response(&addr, None, lang.as_deref());
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_candidates_cover_directional_suffix_and_unit_variants() {
        let east_unit_hash = generate_slug_alias_candidates("243-east-synthgrove-ave-4-campbell-ca-95008");
        assert_eq!(
            east_unit_hash.first().map(String::as_str),
            Some("243-e-synthgrove-ave-4-campbell-ca-95008")
        );
        assert!(east_unit_hash.contains(&"243-e-synthgrove-ave-unit-4-campbell-ca-95008".to_string()));
        assert!(east_unit_hash.contains(&"243-e-synthgrove-ave-apt-4-campbell-ca-95008".to_string()));
        assert!(east_unit_hash.contains(&"243-east-synthgrove-avenue-4-campbell-ca-95008".to_string()));
        assert!(
            !east_unit_hash.contains(&"243-e-synthgrove-ave-campbell-ca-95008".to_string()),
            "unit slug must never collapse onto bare unitless building slug"
        );

        let unit_word = generate_slug_alias_candidates("243-e-synthgrove-ave-unit-4-campbell-ca-95008");
        assert_eq!(
            unit_word.first().map(String::as_str),
            Some("243-e-synthgrove-ave-4-campbell-ca-95008")
        );
        assert!(unit_word.contains(&"243-east-synthgrove-ave-4-campbell-ca-95008".to_string()));

        let full_words =
            generate_slug_alias_candidates("1600-synthcivic-avenue-northwest-washington-dc-20500");
        assert_eq!(
            full_words.first().map(String::as_str),
            Some("1600-synthcivic-ave-nw-washington-dc-20500")
        );

        let st_louis = generate_slug_alias_candidates("100-north-synthmain-street-st-louis-mo-63101");
        assert_eq!(
            st_louis.first().map(String::as_str),
            Some("100-n-synthmain-st-st-louis-mo-63101")
        );

        let st_charles = generate_slug_alias_candidates("100-e-st-charles-avenue-new-orleans-la-70130");
        assert_eq!(
            st_charles.first().map(String::as_str),
            Some("100-e-st-charles-ave-new-orleans-la-70130")
        );

        let with_country =
            generate_slug_alias_candidates("243-east-synthgrove-ave-4-campbell-california-95008-usa");
        assert_eq!(
            with_country.first().map(String::as_str),
            Some("243-e-synthgrove-ave-4-campbell-ca-95008")
        );
    }

    #[test]
    fn reconstruct_us_address_handles_real_slugs_and_rejects_non_addresses() {
        assert_eq!(
            reconstruct_us_address_from_slug("243-east-synthgrove-ave-4-campbell-ca-95008").as_deref(),
            Some("243 East Synthgrove Ave #4, Campbell, CA 95008")
        );
        assert_eq!(
            reconstruct_us_address_from_slug("243-e-synthgrove-ave-unit-4-campbell-ca-95008").as_deref(),
            Some("243 E Synthgrove Ave Unit 4, Campbell, CA 95008")
        );
        assert_eq!(
            reconstruct_us_address_from_slug("243-e-synthgrove-ave-apt-4b-campbell-ca-95008").as_deref(),
            Some("243 E Synthgrove Ave Apt 4B, Campbell, CA 95008")
        );
        assert_eq!(
            reconstruct_us_address_from_slug("1600-synthcivic-ave-nw-washington-dc-20500")
                .as_deref(),
            Some("1600 Synthcivic Ave NW, Washington, DC 20500")
        );
        assert_eq!(
            reconstruct_us_address_from_slug("123-synthmain-st-san-jose-ca-95118").as_deref(),
            Some("123 Synthmain St, San Jose, CA 95118")
        );
        assert_eq!(
            reconstruct_us_address_from_slug("100-synthmain-st-st-louis-mo-63101").as_deref(),
            Some("100 Synthmain St, St Louis, MO 63101")
        );

        assert_eq!(reconstruct_us_address_from_slug("nonexistent-slug"), None);
        assert_eq!(reconstruct_us_address_from_slug("missing-report-95008"), None);
        assert_eq!(reconstruct_us_address_from_slug("123-synthmain-st-nowhere-zz-99999"), None);
        assert_eq!(reconstruct_us_address_from_slug("campbell-civic"), None);
    }
}
