//! Programmatic-first 2D architectural floor plan parser, room/wall/doorway segmenter,
//! OCR room-label & dimension scale calibrator, and optional multimodal LLM photo-to-room mapper.
//!
//! Zero extra crate dependencies: decodes Netpbm (`P4`/`P5`/`P6`) and PNG (`flate2`) natively in
//! pure Rust, renders PDFs via `pdftoppm -r 180`, converts JPEG/WebP via `tesseract ... pdf` ->
//! `pdftoppm -r 180` when those system CLIs are available, and degrades gracefully when absent.

use crate::ai::llm::{
    resolve_llm_spec_for_call, responses_json, LlmCacheBackend, LlmCallOptions, LlmInput,
};
use crate::guardrails::IMMUTABLE_SYSTEM_PREAMBLE;
use crate::shared::{EnvConfig, HttpClient};
use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use flate2::read::ZlibDecoder;
use geo::{Area, Coord, LineString, Polygon as GeoPolygon, Simplify};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

const MAX_RASTER_DIM: u32 = 12_000;
const MAX_RASTER_PIXELS: usize = 36_000_000;
const MAX_PNG_DECOMPRESSED_BYTES: usize = 144 * 1024 * 1024;
const WORKING_GRID_MAX_SIDE: u32 = 640;
const DEFAULT_CLI_TIMEOUT_MS: u64 = 12_000;
const MAX_CONCURRENT_CLI_JOBS: usize = 2;
const MAX_CLI_STDOUT_BYTES: u64 = 16 * 1024 * 1024;

static CLI_SEMAPHORE: Lazy<CliSemaphore> = Lazy::new(|| CliSemaphore::new(MAX_CONCURRENT_CLI_JOBS));

struct CliSemaphore {
    active: Mutex<usize>,
    cvar: Condvar,
    limit: usize,
}

struct CliPermit<'a> {
    sem: &'a CliSemaphore,
}

impl CliSemaphore {
    fn new(limit: usize) -> Self {
        Self {
            active: Mutex::new(0),
            cvar: Condvar::new(),
            limit: limit.max(1),
        }
    }

    fn acquire(&self, timeout: Duration) -> Result<CliPermit<'_>> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        while *guard >= self.limit {
            let now = Instant::now();
            if now >= deadline {
                return Err(anyhow!("floorplan CLI semaphore timed out"));
            }
            let (g, wait_res) = self
                .cvar
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if wait_res.timed_out() && *guard >= self.limit {
                return Err(anyhow!("floorplan CLI semaphore timed out"));
            }
        }
        *guard += 1;
        Ok(CliPermit { sem: self })
    }
}

impl Drop for CliPermit<'_> {
    fn drop(&mut self) {
        let mut guard = self.sem.active.lock().unwrap_or_else(|e| e.into_inner());
        *guard = guard.saturating_sub(1);
        self.sem.cvar.notify_one();
    }
}

struct TempDirGuard {
    dir: PathBuf,
}

impl TempDirGuard {
    fn create() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "openestate-fp-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// =================================================================================================
// Public Shared API Schema (`camelCase`)
// =================================================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FloorPlanRoom {
    pub id: String,
    pub label: String,
    pub room_type: String,
    pub polygon_uv: Vec<[f64; 2]>,
    pub centroid_uv: [f64; 2],
    #[serde(default)]
    pub dimensions_text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FloorPlanWall {
    pub id: String,
    pub start_uv: [f64; 2],
    pub end_uv: [f64; 2],
    pub thickness_uv: f64,
    pub is_exterior: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FloorPlanDoorway {
    pub id: String,
    pub start_uv: [f64; 2],
    pub end_uv: [f64; 2],
    #[serde(default)]
    pub room_a: Option<String>,
    #[serde(default)]
    pub room_b: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FloorPlanPhotoPlacement {
    pub media_id: String,
    #[serde(default)]
    pub primary_room_id: Option<String>,
    #[serde(default)]
    pub visible_room_ids: Vec<String>,
    #[serde(default)]
    pub camera_uv: Option<[f64; 2]>,
    pub yaw_deg: f64,
    pub fov_deg: f64,
    pub confidence: f64,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FloorPlanMapEntry {
    pub id: String,
    pub media_id: String,
    pub image_url: String,
    pub title: String,
    pub level_index: u32,
    pub width_px: u32,
    pub height_px: u32,
    #[serde(default)]
    pub meters_per_uv_x: Option<f64>,
    #[serde(default)]
    pub meters_per_uv_y: Option<f64>,
    pub scale_confidence: String,
    pub analysis_method: String,
    #[serde(default)]
    pub rooms: Vec<FloorPlanRoom>,
    #[serde(default)]
    pub walls: Vec<FloorPlanWall>,
    #[serde(default)]
    pub doorways: Vec<FloorPlanDoorway>,
    #[serde(default)]
    pub photo_placements: Vec<FloorPlanPhotoPlacement>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientGeometryInput {
    #[serde(default)]
    pub width_px: Option<u32>,
    #[serde(default)]
    pub height_px: Option<u32>,
    #[serde(default)]
    pub rooms: Vec<FloorPlanRoom>,
    #[serde(default)]
    pub walls: Vec<FloorPlanWall>,
    #[serde(default)]
    pub doorways: Vec<FloorPlanDoorway>,
}

#[derive(Debug, Clone)]
pub struct FloorPlanOcrConfig {
    pub tesseract_bin: String,
    pub pdftoppm_bin: String,
    pub timeout: Duration,
}

impl Default for FloorPlanOcrConfig {
    fn default() -> Self {
        Self::from_env_config(&EnvConfig::from_env())
    }
}

impl FloorPlanOcrConfig {
    pub fn from_env_config(env: &EnvConfig) -> Self {
        let get_opt = |k: &str| {
            env.get(k)
                .map(str::to_string)
                .or_else(|| std::env::var(k).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let tesseract_bin = get_opt("TESSERACT_BIN").unwrap_or_else(|| "tesseract".to_string());
        let pdftoppm_bin = get_opt("PDFTOPPM_BIN").unwrap_or_else(|| "pdftoppm".to_string());
        let timeout_ms = get_opt("OPEN_ESTATE_OCR_TIMEOUT_MS")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ms| (50..=120_000).contains(&ms))
            .unwrap_or(DEFAULT_CLI_TIMEOUT_MS);
        Self {
            tesseract_bin,
            pdftoppm_bin,
            timeout: Duration::from_millis(timeout_ms),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FloorPlanHeuristicScore {
    pub is_floorplan: bool,
    pub confidence: f64,
    pub white_bg_ratio: f64,
    pub dark_stroke_ratio: f64,
    pub low_saturation_ratio: f64,
    pub mean_saturation: f64,
    pub bimodal_ratio: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OcrWordBox {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub conf: f64,
    pub text: String,
    pub block_num: i32,
    pub par_num: i32,
    pub line_num: i32,
    pub center_uv: [f64; 2],
    pub bbox_uv: [f64; 4], // [u0, v0, u1, v1]
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedDimension {
    pub raw_text: String,
    pub width_meters: f64,
    pub height_meters: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OcrRoomSeed {
    pub label: String,
    pub room_type: String,
    pub center_uv: [f64; 2],
    pub dimensions_text: Option<String>,
    pub width_meters: Option<f64>,
    pub height_meters: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct FloorPlanParseResult {
    pub width_px: u32,
    pub height_px: u32,
    pub meters_per_uv_x: Option<f64>,
    pub meters_per_uv_y: Option<f64>,
    pub scale_confidence: String,
    pub analysis_method: String,
    pub heuristic: Option<FloorPlanHeuristicScore>,
    pub rooms: Vec<FloorPlanRoom>,
    pub walls: Vec<FloorPlanWall>,
    pub doorways: Vec<FloorPlanDoorway>,
    pub ocr_words_count: usize,
    pub labeled_rooms_count: usize,
}

#[derive(Debug, Clone)]
pub struct PhotoCandidateDescriptor {
    pub media_id: String,
    pub category: String,
    pub room_tag: String,
    pub caption: String,
    pub filename: String,
    pub mime_type: String,
    pub is_uploaded: bool,
    pub is_auto_aerial: bool,
    pub image_bytes: Option<Vec<u8>>,
}

// =================================================================================================
// Pure-Rust Raster Decoders (Netpbm P4/P5/P6 + PNG via `flate2`) & CLI PDF/Raster Fallback
// =================================================================================================

fn next_netpbm_token<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if b == b'#' {
            while *pos < bytes.len() && bytes[*pos] != b'\n' {
                *pos += 1;
            }
            continue;
        }
        if b.is_ascii_whitespace() {
            *pos += 1;
            continue;
        }
        break;
    }
    let start = *pos;
    while *pos < bytes.len() && !bytes[*pos].is_ascii_whitespace() && bytes[*pos] != b'#' {
        *pos += 1;
    }
    if start == *pos {
        return None;
    }
    std::str::from_utf8(&bytes[start..*pos]).ok()
}

/// Decodes Netpbm `P4` (PBM), `P5` (PGM), or `P6` (PPM) binary buffers in pure Rust.
pub fn parse_netpbm_rgb(bytes: &[u8]) -> Result<RgbImage> {
    if bytes.len() < 7 || bytes[0] != b'P' {
        return Err(anyhow!("not a Netpbm buffer"));
    }
    let mut pos = 0usize;
    let magic = next_netpbm_token(bytes, &mut pos).ok_or_else(|| anyhow!("missing PNM magic"))?;
    let kind = match magic {
        "P4" => 4u8,
        "P5" => 5u8,
        "P6" => 6u8,
        other => return Err(anyhow!("unsupported Netpbm magic `{other}`")),
    };
    let w: u32 = next_netpbm_token(bytes, &mut pos)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("invalid PNM width"))?;
    let h: u32 = next_netpbm_token(bytes, &mut pos)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("invalid PNM height"))?;
    if w == 0 || h == 0 || w > MAX_RASTER_DIM || h > MAX_RASTER_DIM {
        return Err(anyhow!("PNM dimensions out of bounds: {w}x{h}"));
    }
    let pixel_count = (w as usize)
        .checked_mul(h as usize)
        .filter(|&n| n <= MAX_RASTER_PIXELS)
        .ok_or_else(|| anyhow!("PNM pixel count exceeds safe limit"))?;

    let maxval = if kind == 4 {
        1u32
    } else {
        next_netpbm_token(bytes, &mut pos)
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&mv| (1..=65535).contains(&mv))
            .ok_or_else(|| anyhow!("invalid PNM maxval"))?
    };

    // Exactly ONE whitespace delimiter separates the header from binary raster bytes.
    if pos >= bytes.len() || !bytes[pos].is_ascii_whitespace() {
        return Err(anyhow!("missing Netpbm header delimiter"));
    }
    pos += 1;
    let raster = &bytes[pos..];

    let mut rgb = vec![255u8; pixel_count * 3];
    match kind {
        4 => {
            let row_bytes = (w as usize).div_ceil(8);
            if raster.len() < row_bytes * (h as usize) {
                return Err(anyhow!("truncated P4 PBM raster"));
            }
            for y in 0..h as usize {
                let row = &raster[y * row_bytes..(y + 1) * row_bytes];
                for x in 0..w as usize {
                    let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                    let v = if bit == 1 { 0u8 } else { 255u8 };
                    let dst = (y * (w as usize) + x) * 3;
                    rgb[dst] = v;
                    rgb[dst + 1] = v;
                    rgb[dst + 2] = v;
                }
            }
        }
        5 => {
            if maxval <= 255 {
                if raster.len() < pixel_count {
                    return Err(anyhow!("truncated P5 PGM raster"));
                }
                for (i, &g_raw) in raster[..pixel_count].iter().enumerate() {
                    let g = if maxval == 255 {
                        g_raw
                    } else {
                        ((u32::from(g_raw) * 255) / maxval).min(255) as u8
                    };
                    rgb[i * 3] = g;
                    rgb[i * 3 + 1] = g;
                    rgb[i * 3 + 2] = g;
                }
            } else {
                if raster.len() < pixel_count * 2 {
                    return Err(anyhow!("truncated 16-bit P5 PGM raster"));
                }
                for i in 0..pixel_count {
                    let raw = u16::from_be_bytes([raster[i * 2], raster[i * 2 + 1]]) as u32;
                    let g = ((raw * 255) / maxval).min(255) as u8;
                    rgb[i * 3] = g;
                    rgb[i * 3 + 1] = g;
                    rgb[i * 3 + 2] = g;
                }
            }
        }
        6 => {
            if maxval <= 255 {
                if raster.len() < pixel_count * 3 {
                    return Err(anyhow!("truncated P6 PPM raster"));
                }
                if maxval == 255 {
                    rgb.copy_from_slice(&raster[..pixel_count * 3]);
                } else {
                    for i in 0..pixel_count * 3 {
                        rgb[i] = ((u32::from(raster[i]) * 255) / maxval).min(255) as u8;
                    }
                }
            } else {
                if raster.len() < pixel_count * 6 {
                    return Err(anyhow!("truncated 16-bit P6 PPM raster"));
                }
                for i in 0..pixel_count * 3 {
                    let raw = u16::from_be_bytes([raster[i * 2], raster[i * 2 + 1]]) as u32;
                    rgb[i] = ((raw * 255) / maxval).min(255) as u8;
                }
            }
        }
        _ => unreachable!(),
    }

    Ok(RgbImage {
        width: w,
        height: h,
        rgb,
    })
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// Pure-Rust PNG decoder using `flate2::read::ZlibDecoder` (supports color types 0, 2, 3, 4, 6;
/// composites alpha onto white paper background).
pub fn decode_png_rgb(bytes: &[u8]) -> Result<RgbImage> {
    if bytes.len() < 33 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return Err(anyhow!("not a PNG file"));
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut seen_ihdr = false;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns_alpha: Vec<u8> = Vec::new();
    let mut idat_all: Vec<u8> = Vec::new();

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let ctype = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start
            .checked_add(len)
            .ok_or_else(|| anyhow!("PNG chunk overflow"))?;
        if data_end + 4 > bytes.len() {
            return Err(anyhow!("truncated PNG chunk"));
        }
        let chunk_data = &bytes[data_start..data_end];
        if ctype == b"IHDR" {
            if len < 13 {
                return Err(anyhow!("invalid PNG IHDR"));
            }
            width =
                u32::from_be_bytes([chunk_data[0], chunk_data[1], chunk_data[2], chunk_data[3]]);
            height =
                u32::from_be_bytes([chunk_data[4], chunk_data[5], chunk_data[6], chunk_data[7]]);
            bit_depth = chunk_data[8];
            color_type = chunk_data[9];
            let compression = chunk_data[10];
            let filter = chunk_data[11];
            let interlace = chunk_data[12];
            if width == 0
                || height == 0
                || width > MAX_RASTER_DIM
                || height > MAX_RASTER_DIM
                || (width as usize).saturating_mul(height as usize) > MAX_RASTER_PIXELS
            {
                return Err(anyhow!("PNG dimensions out of bounds: {width}x{height}"));
            }
            if compression != 0 || filter != 0 {
                return Err(anyhow!("unsupported PNG compression/filter method"));
            }
            if interlace != 0 {
                return Err(anyhow!("interlaced PNG requires external fallback"));
            }
            seen_ihdr = true;
        } else if ctype == b"PLTE" {
            for tri in chunk_data.chunks_exact(3) {
                palette.push([tri[0], tri[1], tri[2]]);
            }
        } else if ctype == b"tRNS" {
            trns_alpha.extend_from_slice(chunk_data);
        } else if ctype == b"IDAT" {
            if idat_all.len() + chunk_data.len() > 48 * 1024 * 1024 {
                return Err(anyhow!("PNG IDAT stream exceeds limit"));
            }
            idat_all.extend_from_slice(chunk_data);
        } else if ctype == b"IEND" {
            break;
        }
        pos = data_end + 4;
    }

    if !seen_ihdr || idat_all.is_empty() {
        return Err(anyhow!("PNG missing IHDR or IDAT"));
    }

    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        other => return Err(anyhow!("unsupported PNG color_type {other}")),
    };
    if !matches!(bit_depth, 1 | 2 | 4 | 8 | 16) {
        return Err(anyhow!("unsupported PNG bit_depth {bit_depth}"));
    }

    let bits_per_pixel = channels * usize::from(bit_depth);
    let scanline_bytes = ((width as usize) * bits_per_pixel).div_ceil(8);
    let expected_raw = (scanline_bytes + 1) * (height as usize);
    if expected_raw > MAX_PNG_DECOMPRESSED_BYTES {
        return Err(anyhow!("PNG decompressed raster exceeds cap"));
    }

    let mut decoder = ZlibDecoder::new(idat_all.as_slice()).take((expected_raw + 1024) as u64);
    let mut raw = Vec::with_capacity(expected_raw);
    decoder.read_to_end(&mut raw)?;
    if raw.len() < expected_raw {
        return Err(anyhow!("truncated PNG scanline data"));
    }

    let bpp_filter = bits_per_pixel.div_ceil(8).max(1);
    let mut prev_row = vec![0u8; scanline_bytes];
    let mut cur_row = vec![0u8; scanline_bytes];
    let mut rgb = vec![255u8; (width as usize) * (height as usize) * 3];

    let blend_white = |c: u8, alpha: u8| -> u8 {
        let a = u16::from(alpha);
        ((u16::from(c) * a + 255 * (255 - a) + 127) / 255) as u8
    };

    for y in 0..height as usize {
        let row_in = &raw[y * (scanline_bytes + 1)..(y + 1) * (scanline_bytes + 1)];
        let filter_type = row_in[0];
        let src = &row_in[1..];
        match filter_type {
            0 => cur_row.copy_from_slice(src),
            1 => {
                for i in 0..scanline_bytes {
                    let left = if i >= bpp_filter {
                        cur_row[i - bpp_filter]
                    } else {
                        0
                    };
                    cur_row[i] = src[i].wrapping_add(left);
                }
            }
            2 => {
                for i in 0..scanline_bytes {
                    cur_row[i] = src[i].wrapping_add(prev_row[i]);
                }
            }
            3 => {
                for i in 0..scanline_bytes {
                    let left = if i >= bpp_filter {
                        u16::from(cur_row[i - bpp_filter])
                    } else {
                        0
                    };
                    let up = u16::from(prev_row[i]);
                    cur_row[i] = src[i].wrapping_add(((left + up) / 2) as u8);
                }
            }
            4 => {
                for i in 0..scanline_bytes {
                    let left = if i >= bpp_filter {
                        cur_row[i - bpp_filter]
                    } else {
                        0
                    };
                    let up = prev_row[i];
                    let up_left = if i >= bpp_filter {
                        prev_row[i - bpp_filter]
                    } else {
                        0
                    };
                    cur_row[i] = src[i].wrapping_add(paeth_predictor(left, up, up_left));
                }
            }
            other => return Err(anyhow!("invalid PNG scanline filter {other}")),
        }

        let row_dst = &mut rgb[y * (width as usize) * 3..(y + 1) * (width as usize) * 3];
        match (color_type, bit_depth) {
            (2, 8) => row_dst.copy_from_slice(&cur_row[..(width as usize) * 3]),
            (2, 16) => {
                for x in 0..width as usize {
                    row_dst[x * 3] = cur_row[x * 6];
                    row_dst[x * 3 + 1] = cur_row[x * 6 + 2];
                    row_dst[x * 3 + 2] = cur_row[x * 6 + 4];
                }
            }
            (6, 8) => {
                for x in 0..width as usize {
                    let a = cur_row[x * 4 + 3];
                    row_dst[x * 3] = blend_white(cur_row[x * 4], a);
                    row_dst[x * 3 + 1] = blend_white(cur_row[x * 4 + 1], a);
                    row_dst[x * 3 + 2] = blend_white(cur_row[x * 4 + 2], a);
                }
            }
            (6, 16) => {
                for x in 0..width as usize {
                    let a = cur_row[x * 8 + 6];
                    row_dst[x * 3] = blend_white(cur_row[x * 8], a);
                    row_dst[x * 3 + 1] = blend_white(cur_row[x * 8 + 2], a);
                    row_dst[x * 3 + 2] = blend_white(cur_row[x * 8 + 4], a);
                }
            }
            (0, 8) => {
                for x in 0..width as usize {
                    let g = cur_row[x];
                    row_dst[x * 3] = g;
                    row_dst[x * 3 + 1] = g;
                    row_dst[x * 3 + 2] = g;
                }
            }
            (0, 16) => {
                for x in 0..width as usize {
                    let g = cur_row[x * 2];
                    row_dst[x * 3] = g;
                    row_dst[x * 3 + 1] = g;
                    row_dst[x * 3 + 2] = g;
                }
            }
            (0, bd @ (1 | 2 | 4)) => {
                let mask = (1u8 << bd) - 1;
                let max_v = u32::from(mask);
                let per_byte = 8 / usize::from(bd);
                for x in 0..width as usize {
                    let b = cur_row[x / per_byte];
                    let shift = 8 - usize::from(bd) * ((x % per_byte) + 1);
                    let raw_v = u32::from((b >> shift) & mask);
                    let g = ((raw_v * 255) / max_v) as u8;
                    row_dst[x * 3] = g;
                    row_dst[x * 3 + 1] = g;
                    row_dst[x * 3 + 2] = g;
                }
            }
            (4, 8) => {
                for x in 0..width as usize {
                    let g = blend_white(cur_row[x * 2], cur_row[x * 2 + 1]);
                    row_dst[x * 3] = g;
                    row_dst[x * 3 + 1] = g;
                    row_dst[x * 3 + 2] = g;
                }
            }
            (4, 16) => {
                for x in 0..width as usize {
                    let g = blend_white(cur_row[x * 4], cur_row[x * 4 + 2]);
                    row_dst[x * 3] = g;
                    row_dst[x * 3 + 1] = g;
                    row_dst[x * 3 + 2] = g;
                }
            }
            (3, bd @ (1 | 2 | 4 | 8)) => {
                let mask = if bd == 8 { 0xFF } else { (1u8 << bd) - 1 };
                let per_byte = 8 / usize::from(bd);
                for x in 0..width as usize {
                    let idx = if bd == 8 {
                        cur_row[x] as usize
                    } else {
                        let b = cur_row[x / per_byte];
                        let shift = 8 - usize::from(bd) * ((x % per_byte) + 1);
                        ((b >> shift) & mask) as usize
                    };
                    let [r, g, b_col] = palette.get(idx).copied().unwrap_or([255, 255, 255]);
                    let a = trns_alpha.get(idx).copied().unwrap_or(255);
                    row_dst[x * 3] = blend_white(r, a);
                    row_dst[x * 3 + 1] = blend_white(g, a);
                    row_dst[x * 3 + 2] = blend_white(b_col, a);
                }
            }
            _ => {
                return Err(anyhow!(
                    "unsupported PNG color/depth ({color_type}, {bit_depth})"
                ))
            }
        }

        std::mem::swap(&mut prev_row, &mut cur_row);
    }

    Ok(RgbImage { width, height, rgb })
}

/// Encodes an [`RgbImage`] into a valid PNG byte buffer using pure-Rust deflate (`flate2`).
pub fn encode_rgb_as_png(img: &RgbImage) -> Result<Vec<u8>> {
    use flate2::{write::ZlibEncoder, Compression};
    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }
    fn write_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(data);
        let mut crc_buf = Vec::with_capacity(4 + data.len());
        crc_buf.extend_from_slice(tag);
        crc_buf.extend_from_slice(data);
        out.extend_from_slice(&crc32_ieee(&crc_buf).to_be_bytes());
    }

    let w = img.width as usize;
    let h = img.height as usize;
    if w == 0 || h == 0 || img.rgb.len() < w * h * 3 {
        return Err(anyhow!("invalid RgbImage dimensions for PNG encoding"));
    }

    let mut raw = Vec::with_capacity((w * 3 + 1) * h);
    for y in 0..h {
        raw.push(0); // Filter None
        raw.extend_from_slice(&img.rgb[y * w * 3..(y + 1) * w * 3]);
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&raw)?;
    let idat = enc.finish()?;

    let mut out = Vec::with_capacity(64 + idat.len());
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&img.width.to_be_bytes());
    ihdr.extend_from_slice(&img.height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    write_chunk(&mut out, b"IHDR", &ihdr);
    write_chunk(&mut out, b"IDAT", &idat);
    write_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Encodes an [`RgbImage`] as a binary `P6` PPM buffer.
pub fn encode_rgb_as_p6_ppm(img: &RgbImage) -> Vec<u8> {
    let header = format!("P6\n{} {}\n255\n", img.width, img.height);
    let mut out = Vec::with_capacity(header.len() + img.rgb.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(&img.rgb);
    out
}

fn run_command_with_timeout(
    bin: &str,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    max_stdout: u64,
) -> Result<Vec<u8>> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("OMP_THREAD_LIMIT", "1")
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("failed spawning '{bin}': {e}"))?;

    if let Some(bytes) = stdin_bytes {
        if let Some(mut stdin) = child.stdin.take() {
            let payload = bytes.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&payload);
            });
        }
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("missing stdout"))?;
    let reader_handle = std::thread::spawn(move || -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        stdout.take(max_stdout).read_to_end(&mut buf)?;
        Ok(buf)
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(anyhow!("'{bin}' timed out after {}ms", timeout.as_millis()));
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            Err(e) => {
                let _ = child.kill();
                return Err(anyhow!("'{bin}' wait failed: {e}"));
            }
        }
    };

    let stdout_bytes = reader_handle
        .join()
        .map_err(|_| anyhow!("stdout thread panicked"))??;

    if !status.success() {
        return Err(anyhow!("'{bin}' exited with status {status}"));
    }
    Ok(stdout_bytes)
}

fn probe_cli_available(bin: &str, arg: &str) -> bool {
    Command::new(bin)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn find_first_ppm_in_dir(dir: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ppm"))
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

fn render_pdf_page1_ppm(pdf_path: &Path, cfg: &FloorPlanOcrConfig) -> Result<RgbImage> {
    let tmp = TempDirGuard::create()?;
    let out_prefix = tmp.dir.join("page");
    let pdf_str = pdf_path
        .to_str()
        .ok_or_else(|| anyhow!("non-UTF8 PDF path"))?;
    let prefix_str = out_prefix
        .to_str()
        .ok_or_else(|| anyhow!("non-UTF8 output prefix"))?;
    let _permit = CLI_SEMAPHORE.acquire(cfg.timeout)?;
    let _ = run_command_with_timeout(
        &cfg.pdftoppm_bin,
        &["-r", "180", "-f", "1", "-l", "1", pdf_str, prefix_str],
        None,
        cfg.timeout,
        1024 * 1024,
    )?;
    let ppm_path =
        find_first_ppm_in_dir(&tmp.dir).ok_or_else(|| anyhow!("pdftoppm produced no PPM file"))?;
    let ppm_bytes = std::fs::read(ppm_path)?;
    parse_netpbm_rgb(&ppm_bytes)
}

fn detect_raster_ext(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        "jpg"
    } else if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        "png"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else if bytes.starts_with(b"%PDF-") {
        "pdf"
    } else {
        "bin"
    }
}

/// Decodes raw floor plan bytes (`P4`/`P5`/`P6` Netpbm, PNG, PDF via `pdftoppm`, or JPEG/WebP via
/// `tesseract <input> <tmp_base> pdf quiet` -> `pdftoppm -r 180` -> `P6` PPM) without extra crates.
pub fn decode_floorplan_image(bytes: &[u8], cfg: &FloorPlanOcrConfig) -> Result<RgbImage> {
    if bytes.len() < 8 {
        return Err(anyhow!("floorplan payload too small"));
    }
    if bytes[0] == b'P' && matches!(bytes[1], b'4' | b'5' | b'6') {
        if let Ok(img) = parse_netpbm_rgb(bytes) {
            return Ok(img);
        }
    }
    if &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        if let Ok(img) = decode_png_rgb(bytes) {
            return Ok(img);
        }
    }
    if bytes.starts_with(b"%PDF-") {
        let tmp = TempDirGuard::create()?;
        let pdf_path = tmp.dir.join("input.pdf");
        std::fs::write(&pdf_path, bytes)?;
        return render_pdf_page1_ppm(&pdf_path, cfg);
    }

    // JPEG / WebP / interlaced PNG fallback via `tesseract <in> <tmp_base> pdf quiet` -> `pdftoppm -r 180`
    let ext = detect_raster_ext(bytes);
    let tmp = TempDirGuard::create()?;
    let in_path = tmp.dir.join(format!("input.{ext}"));
    std::fs::write(&in_path, bytes)?;
    let pdf_base = tmp.dir.join("rendered");
    let in_str = in_path
        .to_str()
        .ok_or_else(|| anyhow!("non-UTF8 input path"))?;
    let base_str = pdf_base
        .to_str()
        .ok_or_else(|| anyhow!("non-UTF8 base path"))?;

    {
        let _permit = CLI_SEMAPHORE.acquire(cfg.timeout)?;
        let _ = run_command_with_timeout(
            &cfg.tesseract_bin,
            &[in_str, base_str, "pdf", "quiet"],
            None,
            cfg.timeout,
            1024 * 1024,
        )?;
    }
    let pdf_path = tmp.dir.join("rendered.pdf");
    if !pdf_path.is_file() {
        return Err(anyhow!("tesseract pdf conversion produced no output"));
    }
    render_pdf_page1_ppm(&pdf_path, cfg)
}

// =================================================================================================
// Pure-Rust Programmatic Floor Plan Detector
// =================================================================================================

/// Checks bimodal white paper background + dark architectural line stroke ratio + low color saturation.
pub fn detect_floorplan_heuristic(img: &RgbImage) -> FloorPlanHeuristicScore {
    let w = img.width as usize;
    let h = img.height as usize;
    let total = w.saturating_mul(h);
    if total == 0 || img.rgb.len() < total * 3 {
        return FloorPlanHeuristicScore {
            is_floorplan: false,
            confidence: 0.0,
            white_bg_ratio: 0.0,
            dark_stroke_ratio: 0.0,
            low_saturation_ratio: 0.0,
            mean_saturation: 1.0,
            bimodal_ratio: 0.0,
        };
    }

    let stride = (total / 80_000).max(1);
    let mut sampled = 0usize;
    let mut white_bg = 0usize;
    let mut dark_stroke = 0usize;
    let mut mid_gray = 0usize;
    let mut low_sat = 0usize;
    let mut sat_sum = 0.0f64;

    let mut idx = 0usize;
    while idx < total {
        let p = idx * 3;
        let r = img.rgb[p];
        let g = img.rgb[p + 1];
        let b = img.rgb[p + 2];
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        let chroma = max_c - min_c;
        let lum = (299u32 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000;
        let sat = if max_c == 0 {
            0.0
        } else {
            f64::from(chroma) / f64::from(max_c)
        };

        sat_sum += sat;
        if sat <= 0.18 || chroma <= 28 {
            low_sat += 1;
        }
        if lum >= 220 && chroma <= 32 {
            white_bg += 1;
        } else if lum <= 115 {
            dark_stroke += 1;
        } else if (125..=205).contains(&lum) {
            mid_gray += 1;
        }

        sampled += 1;
        idx += stride;
    }

    let n = sampled.max(1) as f64;
    let white_bg_ratio = white_bg as f64 / n;
    let dark_stroke_ratio = dark_stroke as f64 / n;
    let mid_ratio = mid_gray as f64 / n;
    let low_saturation_ratio = low_sat as f64 / n;
    let mean_saturation = sat_sum / n;
    let bimodal_ratio = (white_bg_ratio + dark_stroke_ratio)
        / (white_bg_ratio + dark_stroke_ratio + mid_ratio).max(1e-6);

    let is_floorplan = white_bg_ratio >= 0.45
        && (0.006..=0.38).contains(&dark_stroke_ratio)
        && low_saturation_ratio >= 0.70
        && mean_saturation <= 0.25
        && bimodal_ratio >= 0.65;

    let mut score = 0.0;
    score += ((white_bg_ratio - 0.30) / 0.55).clamp(0.0, 1.0) * 0.35;
    score += if (0.008..=0.35).contains(&dark_stroke_ratio) {
        0.25
    } else {
        0.0
    };
    score += ((low_saturation_ratio - 0.50) / 0.45).clamp(0.0, 1.0) * 0.20;
    score += ((bimodal_ratio - 0.50) / 0.45).clamp(0.0, 1.0) * 0.20;
    let confidence = (score * 100.0).round() / 100.0;

    FloorPlanHeuristicScore {
        is_floorplan,
        confidence,
        white_bg_ratio,
        dark_stroke_ratio,
        low_saturation_ratio,
        mean_saturation,
        bimodal_ratio,
    }
}

// =================================================================================================
// OCR TSV Extraction, Room Label Grouping & Architectural Dimension Parsing
// =================================================================================================

static RE_DIM_FEET_IN: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?i)(\d{1,2})\s*(?:['’′]|ft)\s*(?:[- ]?\s*(\d{1,2})\s*(?:["”″]|''|in)?)?\s*[x×*]\s*(\d{1,2})\s*(?:['’′]|ft)\s*(?:[- ]?\s*(\d{1,2})\s*(?:["”″]|''|in)?)?"#,
    )
    .unwrap()
});

static RE_DIM_METRIC: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(\d{1,2}(?:\.\d{1,2})?)\s*m\b\s*[x×*]\s*(\d{1,2}(?:\.\d{1,2})?)\s*m\b")
        .unwrap()
});

static RE_DIM_CM: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(\d{2,4})\s*cm\b\s*[x×*]\s*(\d{2,4})\s*cm\b").unwrap());

/// Parses architectural room dimension strings (`12' x 11'`, `14'-6" x 10'-2"`, `3.8m x 3.2m`, `380cm x 320cm`).
pub fn parse_architectural_dimensions(raw: &str) -> Option<ParsedDimension> {
    let cleaned = raw
        .trim()
        .replace('×', "x")
        .replace(['’', '′'], "'")
        .replace(['“', '”', '″'], "\"");
    if let Some(caps) = RE_DIM_FEET_IN.captures(&cleaned) {
        let f1: f64 = caps[1].parse().ok()?;
        let i1: f64 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0.0);
        let f2: f64 = caps[3].parse().ok()?;
        let i2: f64 = caps
            .get(4)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0.0);
        if i1 >= 12.0 || i2 >= 12.0 {
            return None;
        }
        let w_m = f1 * 0.3048 + i1 * 0.0254;
        let h_m = f2 * 0.3048 + i2 * 0.0254;
        if (0.8..=45.0).contains(&w_m) && (0.8..=45.0).contains(&h_m) {
            return Some(ParsedDimension {
                raw_text: caps[0].trim().to_string(),
                width_meters: w_m,
                height_meters: h_m,
            });
        }
    }
    if let Some(caps) = RE_DIM_METRIC.captures(&cleaned) {
        let w_m: f64 = caps[1].parse().ok()?;
        let h_m: f64 = caps[2].parse().ok()?;
        if (0.8..=45.0).contains(&w_m) && (0.8..=45.0).contains(&h_m) {
            return Some(ParsedDimension {
                raw_text: caps[0].trim().to_string(),
                width_meters: w_m,
                height_meters: h_m,
            });
        }
    }
    if let Some(caps) = RE_DIM_CM.captures(&cleaned) {
        let w_cm: f64 = caps[1].parse().ok()?;
        let h_cm: f64 = caps[2].parse().ok()?;
        let w_m = w_cm / 100.0;
        let h_m = h_cm / 100.0;
        if (0.8..=45.0).contains(&w_m) && (0.8..=45.0).contains(&h_m) {
            return Some(ParsedDimension {
                raw_text: caps[0].trim().to_string(),
                width_meters: w_m,
                height_meters: h_m,
            });
        }
    }
    None
}

/// Normalizes an OCR phrase to `(canonical_label, canonical_room_type)` if it represents a room.
pub fn classify_room_label(raw: &str) -> Option<(String, String)> {
    let clean: String = raw
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '#' && c != '/' && c != '-')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean.len() < 2 || clean.len() > 48 {
        return None;
    }
    let low = clean.to_ascii_lowercase();

    // Reject pure dimension lines
    if parse_architectural_dimensions(&clean).is_some()
        && !low
            .chars()
            .any(|c| c.is_ascii_alphabetic() && c != 'x' && c != 'm' && c != 'f' && c != 't')
    {
        return None;
    }

    let has_word = |kw: &str| -> bool {
        let pat = format!(r"(?i)\b{}\b", regex::escape(kw));
        Regex::new(&pat).map(|r| r.is_match(&low)).unwrap_or(false)
    };

    if (has_word("primary") || has_word("master"))
        && (has_word("bedroom") || has_word("bed") || has_word("suite") || has_word("br"))
    {
        return Some(("Primary Bedroom".to_string(), "primary_bedroom".to_string()));
    }
    if (has_word("primary") || has_word("master")) && (has_word("bath") || has_word("bathroom")) {
        return Some(("Primary Bath".to_string(), "primary_bath".to_string()));
    }
    if has_word("ensuite") {
        return Some(("Primary Bath".to_string(), "primary_bath".to_string()));
    }
    if has_word("living") || has_word("great room") || has_word("family room") {
        let lbl = if has_word("great") {
            "Great Room"
        } else if has_word("family") {
            "Family Room"
        } else {
            "Living Room"
        };
        return Some((lbl.to_string(), "living_room".to_string()));
    }
    if has_word("kitchen") || has_word("kitchenette") {
        return Some(("Kitchen".to_string(), "kitchen".to_string()));
    }
    if has_word("dining") || has_word("breakfast") {
        let lbl = if has_word("breakfast") {
            "Breakfast Nook"
        } else if has_word("area") {
            "Dining Area"
        } else {
            "Dining Room"
        };
        return Some((lbl.to_string(), "dining".to_string()));
    }
    if has_word("bedroom") || has_word("bed") || has_word("br") {
        // Preserve bedroom number if present ("Bedroom 2", "BR 3")
        for tok in clean.split_whitespace() {
            let t = tok.trim_start_matches('#');
            if t.len() == 1 && matches!(t, "1" | "2" | "3" | "4" | "5" | "6") {
                return Some((format!("Bedroom {t}"), "bedroom".to_string()));
            }
        }
        return Some(("Bedroom".to_string(), "bedroom".to_string()));
    }
    if has_word("bathroom") || has_word("bath") || has_word("powder") || has_word("wc") {
        let lbl = if has_word("half") || has_word("powder") {
            "Half Bath"
        } else if has_word("guest") {
            "Guest Bath"
        } else {
            "Bath"
        };
        return Some((lbl.to_string(), "bathroom".to_string()));
    }
    if has_word("patio") || has_word("deck") || has_word("terrace") || has_word("courtyard") {
        let lbl = if has_word("deck") {
            "Deck"
        } else if has_word("terrace") {
            "Terrace"
        } else {
            "Patio"
        };
        return Some((lbl.to_string(), "patio".to_string()));
    }
    if has_word("balcony") {
        return Some(("Balcony".to_string(), "balcony".to_string()));
    }
    if has_word("laundry") || has_word("utility") || has_word("mudroom") || low == "w/d" {
        return Some(("Laundry".to_string(), "laundry".to_string()));
    }
    if has_word("closet") || has_word("wic") || low == "w.i.c." {
        let lbl = if has_word("walk") || has_word("wic") {
            "Walk-In Closet"
        } else {
            "Closet"
        };
        return Some((lbl.to_string(), "closet".to_string()));
    }
    if has_word("garage") || has_word("carport") {
        return Some(("Garage".to_string(), "garage".to_string()));
    }
    if has_word("foyer")
        || has_word("entry")
        || has_word("entryway")
        || has_word("hallway")
        || has_word("hall")
    {
        let lbl = if has_word("foyer") {
            "Foyer"
        } else if has_word("entry") || has_word("entryway") {
            "Entry"
        } else {
            "Hallway"
        };
        return Some((lbl.to_string(), "hallway".to_string()));
    }
    if has_word("office") || has_word("study") {
        return Some(("Office".to_string(), "office".to_string()));
    }
    if has_word("den") || has_word("loft") {
        let lbl = if has_word("loft") { "Loft" } else { "Den" };
        return Some((lbl.to_string(), "den".to_string()));
    }
    if has_word("pantry") {
        return Some(("Pantry".to_string(), "kitchen".to_string()));
    }

    None
}

/// Parses `tesseract <input> stdout -l eng --psm 11 tsv` output into normalized word boxes.
pub fn parse_tesseract_tsv(tsv: &str, img_width: u32, img_height: u32) -> Vec<OcrWordBox> {
    if img_width == 0 || img_height == 0 {
        return Vec::new();
    }
    let wf = f64::from(img_width);
    let hf = f64::from(img_height);
    let mut out = Vec::new();
    for (idx, line) in tsv.lines().enumerate() {
        if idx == 0 && line.starts_with("level\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let level: i32 = cols[0].trim().parse().unwrap_or(0);
        if level != 5 {
            continue;
        }
        let text = cols[11].trim();
        if text.is_empty() {
            continue;
        }
        let block_num: i32 = cols[2].trim().parse().unwrap_or(0);
        let par_num: i32 = cols[3].trim().parse().unwrap_or(0);
        let line_num: i32 = cols[4].trim().parse().unwrap_or(0);
        let left: i32 = cols[6].trim().parse().unwrap_or(0);
        let top: i32 = cols[7].trim().parse().unwrap_or(0);
        let width: i32 = cols[8].trim().parse().unwrap_or(0);
        let height: i32 = cols[9].trim().parse().unwrap_or(0);
        let conf: f64 = cols[10].trim().parse().unwrap_or(-1.0);
        if conf < 15.0 || width <= 0 || height <= 0 {
            continue;
        }
        let u0 = (f64::from(left) / wf).clamp(0.0, 1.0);
        let v0 = (f64::from(top) / hf).clamp(0.0, 1.0);
        let u1 = (f64::from(left + width) / wf).clamp(0.0, 1.0);
        let v1 = (f64::from(top + height) / hf).clamp(0.0, 1.0);
        out.push(OcrWordBox {
            left,
            top,
            width,
            height,
            conf,
            text: text.to_string(),
            block_num,
            par_num,
            line_num,
            center_uv: [(u0 + u1) * 0.5, (v0 + v1) * 0.5],
            bbox_uv: [u0, v0, u1, v1],
        });
    }
    out
}

#[derive(Debug, Clone)]
struct OcrLineGroup {
    text: String,
    bbox_uv: [f64; 4],
    center_uv: [f64; 2],
    line_height_uv: f64,
}

/// Groups OCR word boxes into room seeds (`PRIMARY BEDROOM`, `LIVING ROOM`, `KITCHEN`, etc.)
/// and binds adjacent architectural dimension strings (`12' x 11'`, `14'-6" x 10'-2"`, `3.8m x 3.2m`).
pub fn group_ocr_words_into_seeds(
    words: &[OcrWordBox],
) -> (Vec<OcrRoomSeed>, Vec<ParsedDimension>) {
    if words.is_empty() {
        return (Vec::new(), Vec::new());
    }
    // 1. Sort top-to-bottom, left-to-right and cluster into horizontal line phrases
    let mut sorted = words.to_vec();
    sorted.sort_by(|a, b| {
        a.center_uv[1]
            .partial_cmp(&b.center_uv[1])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.bbox_uv[0]
                    .partial_cmp(&b.bbox_uv[0])
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let mut lines: Vec<Vec<OcrWordBox>> = Vec::new();
    for w in sorted {
        let w_h = (w.bbox_uv[3] - w.bbox_uv[1]).max(0.01);
        let mut placed = false;
        for line in lines.iter_mut().rev().take(8) {
            let last = line.last().unwrap();
            let same_tess_line = w.block_num == last.block_num
                && w.par_num == last.par_num
                && w.line_num == last.line_num
                && (w.center_uv[1] - last.center_uv[1]).abs() <= 0.035;
            let same_y = (w.center_uv[1] - last.center_uv[1]).abs()
                <= w_h.max(last.bbox_uv[3] - last.bbox_uv[1]) * 0.75;
            let close_x = (w.bbox_uv[0] - last.bbox_uv[2]).abs() <= w_h * 3.5;
            if (same_tess_line || same_y) && close_x {
                line.push(w.clone());
                placed = true;
                break;
            }
        }
        if !placed {
            lines.push(vec![w]);
        }
    }

    let mut line_groups: Vec<OcrLineGroup> = lines
        .into_iter()
        .map(|mut group| {
            group.sort_by(|a, b| {
                a.bbox_uv[0]
                    .partial_cmp(&b.bbox_uv[0])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let mut u0 = 1.0f64;
            let mut v0 = 1.0f64;
            let mut u1 = 0.0f64;
            let mut v1 = 0.0f64;
            let mut tokens = Vec::with_capacity(group.len());
            for item in &group {
                u0 = u0.min(item.bbox_uv[0]);
                v0 = v0.min(item.bbox_uv[1]);
                u1 = u1.max(item.bbox_uv[2]);
                v1 = v1.max(item.bbox_uv[3]);
                tokens.push(item.text.as_str());
            }
            OcrLineGroup {
                text: tokens.join(" "),
                bbox_uv: [u0, v0, u1, v1],
                center_uv: [(u0 + u1) * 0.5, (v0 + v1) * 0.5],
                line_height_uv: (v1 - v0).max(0.012),
            }
        })
        .collect();

    // 2. Merge stacked multi-line room names (e.g. "PRIMARY" above "BEDROOM", "LIVING" above "ROOM")
    let mut consumed = vec![false; line_groups.len()];
    let mut merged_lines: Vec<OcrLineGroup> = Vec::new();
    for i in 0..line_groups.len() {
        if consumed[i] {
            continue;
        }
        let cur = &line_groups[i];
        let mut combined = cur.clone();
        if parse_architectural_dimensions(&cur.text).is_none() {
            for j in (i + 1)..line_groups.len() {
                if consumed[j] {
                    continue;
                }
                let nxt = &line_groups[j];
                if parse_architectural_dimensions(&nxt.text).is_some() {
                    continue;
                }
                let dy = nxt.bbox_uv[1] - combined.bbox_uv[3];
                let dx = (nxt.center_uv[0] - combined.center_uv[0]).abs();
                if dy >= -0.01 && dy <= combined.line_height_uv * 1.4 && dx <= 0.09 {
                    let cand_text = format!("{} {}", combined.text, nxt.text);
                    if classify_room_label(&cand_text).is_some() {
                        consumed[j] = true;
                        combined.text = cand_text;
                        combined.bbox_uv = [
                            combined.bbox_uv[0].min(nxt.bbox_uv[0]),
                            combined.bbox_uv[1].min(nxt.bbox_uv[1]),
                            combined.bbox_uv[2].max(nxt.bbox_uv[2]),
                            combined.bbox_uv[3].max(nxt.bbox_uv[3]),
                        ];
                        combined.center_uv = [
                            (combined.bbox_uv[0] + combined.bbox_uv[2]) * 0.5,
                            (combined.bbox_uv[1] + combined.bbox_uv[3]) * 0.5,
                        ];
                        break;
                    }
                }
            }
        }
        merged_lines.push(combined);
    }
    line_groups = merged_lines;

    // 3. Extract room seeds and dimensions, then pair dimensions to nearest room label above/close by
    let mut seeds: Vec<OcrRoomSeed> = Vec::new();
    let mut dims: Vec<(ParsedDimension, [f64; 2])> = Vec::new();

    for lg in &line_groups {
        if let Some(dim) = parse_architectural_dimensions(&lg.text) {
            dims.push((dim.clone(), lg.center_uv));
            // Also check if the same line contains BOTH a room name and dimensions
            let without_dim = lg.text.replace(&dim.raw_text, "").trim().to_string();
            if let Some((label, room_type)) = classify_room_label(&without_dim) {
                seeds.push(OcrRoomSeed {
                    label,
                    room_type,
                    center_uv: lg.center_uv,
                    dimensions_text: Some(dim.raw_text.clone()),
                    width_meters: Some(dim.width_meters),
                    height_meters: Some(dim.height_meters),
                });
            }
            continue;
        }
        if let Some((label, room_type)) = classify_room_label(&lg.text) {
            seeds.push(OcrRoomSeed {
                label,
                room_type,
                center_uv: lg.center_uv,
                dimensions_text: None,
                width_meters: None,
                height_meters: None,
            });
        }
    }

    for (dim, dim_uv) in &dims {
        let mut best_idx: Option<usize> = None;
        let mut best_dist = f64::MAX;
        for (idx, s) in seeds.iter().enumerate() {
            if s.dimensions_text.is_some() {
                continue;
            }
            let dx = (dim_uv[0] - s.center_uv[0]).abs();
            let dy = dim_uv[1] - s.center_uv[1];
            if dx <= 0.14 && (-0.04..=0.11).contains(&dy) {
                let d = dx * dx + dy * dy;
                if d < best_dist {
                    best_dist = d;
                    best_idx = Some(idx);
                }
            }
        }
        if let Some(idx) = best_idx {
            seeds[idx].dimensions_text = Some(dim.raw_text.clone());
            seeds[idx].width_meters = Some(dim.width_meters);
            seeds[idx].height_meters = Some(dim.height_meters);
        }
    }

    let dim_list = dims.into_iter().map(|(d, _)| d).collect();
    (seeds, dim_list)
}

fn run_tesseract_tsv_on_ppm(img: &RgbImage, cfg: &FloorPlanOcrConfig) -> Vec<OcrWordBox> {
    if !probe_cli_available(&cfg.tesseract_bin, "--version") {
        return Vec::new();
    }
    let Ok(tmp) = TempDirGuard::create() else {
        return Vec::new();
    };
    let ppm_path = tmp.dir.join("plan.ppm");
    if std::fs::write(&ppm_path, encode_rgb_as_p6_ppm(img)).is_err() {
        return Vec::new();
    }
    let Some(ppm_str) = ppm_path.to_str() else {
        return Vec::new();
    };
    let Ok(_permit) = CLI_SEMAPHORE.acquire(cfg.timeout) else {
        return Vec::new();
    };
    let Ok(out) = run_command_with_timeout(
        &cfg.tesseract_bin,
        &[ppm_str, "stdout", "-l", "eng", "--psm", "11", "tsv"],
        None,
        cfg.timeout,
        MAX_CLI_STDOUT_BYTES,
    ) else {
        return Vec::new();
    };
    parse_tesseract_tsv(&String::from_utf8_lossy(&out), img.width, img.height)
}

// =================================================================================================
// Programmatic Wall, Doorway & Room Polygon Segmentation (with Open-Concept Geodesic Split)
// =================================================================================================

fn downscale_dark_preserving(img: &RgbImage, max_side: u32) -> (usize, usize, Vec<u8>) {
    let sw = img.width as usize;
    let sh = img.height as usize;
    let max_d = sw.max(sh);
    if max_d <= max_side as usize {
        let mut gray = Vec::with_capacity(sw * sh);
        for i in 0..sw * sh {
            let p = i * 3;
            let lum = (299u32 * u32::from(img.rgb[p])
                + 587 * u32::from(img.rgb[p + 1])
                + 114 * u32::from(img.rgb[p + 2]))
                / 1000;
            gray.push(lum as u8);
        }
        return (sw, sh, gray);
    }

    let scale = max_d as f64 / f64::from(max_side);
    let dw = ((sw as f64 / scale).round() as usize).max(32);
    let dh = ((sh as f64 / scale).round() as usize).max(32);
    let mut gray = vec![255u8; dw * dh];

    for dy in 0..dh {
        let sy0 = (dy * sh) / dh;
        let sy1 = (((dy + 1) * sh) / dh).max(sy0 + 1).min(sh);
        for dx in 0..dw {
            let sx0 = (dx * sw) / dw;
            let sx1 = (((dx + 1) * sw) / dw).max(sx0 + 1).min(sw);
            let mut min_l = 255u32;
            let mut sum_l = 0u32;
            let mut cnt = 0u32;
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let p = (sy * sw + sx) * 3;
                    let lum = (299u32 * u32::from(img.rgb[p])
                        + 587 * u32::from(img.rgb[p + 1])
                        + 114 * u32::from(img.rgb[p + 2]))
                        / 1000;
                    min_l = min_l.min(lum);
                    sum_l += lum;
                    cnt += 1;
                }
            }
            let mean_l = sum_l / cnt.max(1);
            // Blend minimum + mean so 1px architectural walls stay dark after scaling
            gray[dy * dw + dx] = ((min_l * 7 + mean_l * 3) / 10).min(255) as u8;
        }
    }
    (dw, dh, gray)
}

fn compute_otsu_threshold(gray: &[u8]) -> u8 {
    let mut hist = [0u64; 256];
    for &g in gray {
        hist[g as usize] += 1;
    }
    let total = gray.len() as f64;
    if total == 0.0 {
        return 140;
    }
    let mut sum_all = 0.0f64;
    for (i, &c) in hist.iter().enumerate() {
        sum_all += (i as f64) * (c as f64);
    }
    let mut sum_bg = 0.0f64;
    let mut w_bg = 0.0f64;
    let mut best_var = -1.0f64;
    let mut best_t = 140u8;

    for (t, &c) in hist.iter().enumerate() {
        w_bg += c as f64;
        if w_bg == 0.0 {
            continue;
        }
        let w_fg = total - w_bg;
        if w_fg == 0.0 {
            break;
        }
        sum_bg += (t as f64) * (c as f64);
        let mean_bg = sum_bg / w_bg;
        let mean_fg = (sum_all - sum_bg) / w_fg;
        let diff = mean_bg - mean_fg;
        let var_between = w_bg * w_fg * diff * diff;
        if var_between > best_var {
            best_var = var_between;
            best_t = t as u8;
        }
    }
    best_t.clamp(75, 195)
}

/// Suppresses OCR text strokes & tiny isolated furniture/letter symbols so text inside rooms
/// never creates spurious islands or fragments rooms.
fn suppress_text_and_micro_blobs(
    dark_mask: &mut [bool],
    w: usize,
    h: usize,
    ocr_words: &[OcrWordBox],
) {
    // 1. Identify connected components of dark_mask
    let mut visited = vec![false; w * h];
    let mut queue: VecDeque<usize> = VecDeque::new();
    let min_side = w.min(h);
    let min_wall_span = (min_side / 28).max(8);

    // Precompute expanded OCR word rectangles in working grid coords
    let ocr_rects: Vec<(usize, usize, usize, usize)> = ocr_words
        .iter()
        .map(|wb| {
            let x0 =
                ((wb.bbox_uv[0] * w as f64).floor() as isize - 2).clamp(0, w as isize - 1) as usize;
            let y0 =
                ((wb.bbox_uv[1] * h as f64).floor() as isize - 2).clamp(0, h as isize - 1) as usize;
            let x1 =
                ((wb.bbox_uv[2] * w as f64).ceil() as isize + 2).clamp(0, w as isize - 1) as usize;
            let y1 =
                ((wb.bbox_uv[3] * h as f64).ceil() as isize + 2).clamp(0, h as isize - 1) as usize;
            (x0, y0, x1, y1)
        })
        .collect();

    for start in 0..w * h {
        if !dark_mask[start] || visited[start] {
            continue;
        }
        visited[start] = true;
        queue.push_back(start);
        let mut comp = Vec::new();
        let mut min_x = w;
        let mut max_x = 0usize;
        let mut min_y = h;
        let mut max_y = 0usize;

        while let Some(idx) = queue.pop_front() {
            comp.push(idx);
            let x = idx % w;
            let y = idx / w;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            for dy in -1isize..=1 {
                for dx in -1isize..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = x as isize + dx;
                    let ny = y as isize + dy;
                    if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                        let nidx = (ny as usize) * w + (nx as usize);
                        if dark_mask[nidx] && !visited[nidx] {
                            visited[nidx] = true;
                            queue.push_back(nidx);
                        }
                    }
                }
            }
        }

        let bw = max_x - min_x + 1;
        let bh = max_y - min_y + 1;
        let max_span = bw.max(bh);
        let inside_ocr = ocr_rects.iter().any(|&(ox0, oy0, ox1, oy1)| {
            min_x >= ox0 && max_x <= ox1 && min_y >= oy0 && max_y <= oy1
        });
        // Erase if clearly inside an OCR word box (and not a long structural wall), OR tiny micro-blob
        let is_tiny = max_span < min_wall_span && comp.len() < (min_wall_span * min_wall_span) / 2;
        if (inside_ocr && max_span < (min_side / 8).max(24)) || is_tiny {
            for idx in comp {
                dark_mask[idx] = false;
            }
        }
    }
}

/// Runs horizontal + vertical directional morphological closing across narrow doorway gaps
/// (`~2.5%–4.5%` of plan width), filtering out wide 2D fills so narrow hallways never collapse,
/// and returns `(closed_wall_mask, doorway_bridge_mask)`.
fn close_doorway_gaps(wall_mask: &[bool], w: usize, h: usize) -> (Vec<bool>, Vec<bool>) {
    let max_dim = w.max(h);
    let r_gap = ((max_dim as f64 * 0.023).round() as usize).clamp(4, 22);
    let max_wall_thick = ((max_dim as f64 * 0.025).round() as usize).clamp(5, 18);
    let max_door_span = ((max_dim as f64 * 0.055).round() as usize).clamp(12, 48);

    // Tiny 3x3 close first to mend 1px anti-aliasing pinholes
    let mut base = vec![false; w * h];
    let mut dil3 = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            if wall_mask[y * w + x] {
                for dy in -1isize..=1 {
                    for dx in -1isize..=1 {
                        let nx = (x as isize + dx).clamp(0, w as isize - 1) as usize;
                        let ny = (y as isize + dy).clamp(0, h as isize - 1) as usize;
                        dil3[ny * w + nx] = true;
                    }
                }
            }
        }
    }
    for y in 0..h {
        for x in 0..w {
            let mut all = true;
            for dy in -1isize..=1 {
                for dx in -1isize..=1 {
                    let nx = (x as isize + dx).clamp(0, w as isize - 1) as usize;
                    let ny = (y as isize + dy).clamp(0, h as isize - 1) as usize;
                    if !dil3[ny * w + nx] {
                        all = false;
                        break;
                    }
                }
                if !all {
                    break;
                }
            }
            base[y * w + x] = wall_mask[y * w + x] || all;
        }
    }

    // 1D horizontal close: fills gaps along X without thickening walls along Y
    let mut h_dil = vec![false; w * h];
    for y in 0..h {
        let row = y * w;
        let mut last_wall: Option<usize> = None;
        for x in 0..w {
            if base[row + x] {
                last_wall = Some(x);
            }
            if let Some(lw) = last_wall {
                if x - lw <= r_gap {
                    h_dil[row + x] = true;
                }
            }
        }
        let mut next_wall: Option<usize> = None;
        for x in (0..w).rev() {
            if base[row + x] {
                next_wall = Some(x);
            }
            if let Some(nw) = next_wall {
                if nw - x <= r_gap {
                    h_dil[row + x] = true;
                }
            }
        }
    }
    let mut h_closed = vec![false; w * h];
    for y in 0..h {
        let row = y * w;
        let mut dist_left = vec![0usize; w];
        let mut run = 0usize;
        for x in 0..w {
            run = if h_dil[row + x] { run + 1 } else { 0 };
            dist_left[x] = run;
        }
        let mut run_r = 0usize;
        for x in (0..w).rev() {
            run_r = if h_dil[row + x] { run_r + 1 } else { 0 };
            if dist_left[x] > r_gap && run_r > r_gap {
                h_closed[row + x] = true;
            }
        }
    }

    // 1D vertical close: fills gaps along Y without thickening walls along X
    let mut v_dil = vec![false; w * h];
    for x in 0..w {
        let mut last_wall: Option<usize> = None;
        for y in 0..h {
            if base[y * w + x] {
                last_wall = Some(y);
            }
            if let Some(lw) = last_wall {
                if y - lw <= r_gap {
                    v_dil[y * w + x] = true;
                }
            }
        }
        let mut next_wall: Option<usize> = None;
        for y in (0..h).rev() {
            if base[y * w + x] {
                next_wall = Some(y);
            }
            if let Some(nw) = next_wall {
                if nw - y <= r_gap {
                    v_dil[y * w + x] = true;
                }
            }
        }
    }
    let mut v_closed = vec![false; w * h];
    for x in 0..w {
        let mut dist_up = vec![0usize; h];
        let mut run = 0usize;
        for y in 0..h {
            run = if v_dil[y * w + x] { run + 1 } else { 0 };
            dist_up[y] = run;
        }
        let mut run_d = 0usize;
        for y in (0..h).rev() {
            run_d = if v_dil[y * w + x] { run_d + 1 } else { 0 };
            if dist_up[y] > r_gap && run_d > r_gap {
                v_closed[y * w + x] = true;
            }
        }
    }

    // Retain ONLY thin wall-bridging components (rejecting accidental hallway/room fills)
    let mut raw_bridge = vec![false; w * h];
    for i in 0..w * h {
        if (h_closed[i] || v_closed[i]) && !base[i] {
            raw_bridge[i] = true;
        }
    }

    let mut bridge_mask = vec![false; w * h];
    let mut visited = vec![false; w * h];
    let mut queue = VecDeque::new();
    for start in 0..w * h {
        if !raw_bridge[start] || visited[start] {
            continue;
        }
        visited[start] = true;
        queue.push_back(start);
        let mut comp = Vec::new();
        let mut min_x = w;
        let mut max_x = 0usize;
        let mut min_y = h;
        let mut max_y = 0usize;
        while let Some(idx) = queue.pop_front() {
            comp.push(idx);
            let x = idx % w;
            let y = idx / w;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx < w && ny < h {
                    let nidx = ny * w + nx;
                    if raw_bridge[nidx] && !visited[nidx] {
                        visited[nidx] = true;
                        queue.push_back(nidx);
                    }
                }
            }
        }
        let bw = max_x - min_x + 1;
        let bh = max_y - min_y + 1;
        if bw.min(bh) <= max_wall_thick && bw.max(bh) <= max_door_span {
            for idx in comp {
                bridge_mask[idx] = true;
            }
        }
    }

    let mut closed = base;
    for i in 0..w * h {
        if bridge_mask[i] {
            closed[i] = true;
        }
    }
    (closed, bridge_mask)
}

/// Traces outer contour loops around a binary pixel region (`region_mask`) using directed
/// pixel-crack edges, returning the largest loop simplified via `geo::Simplify`.
fn extract_region_polygon_uv(region_mask: &[bool], w: usize, h: usize) -> Vec<[f64; 2]> {
    // Vertices lie on the integer corner grid (0..=w, 0..=h).
    // Encode a vertex (vx, vy) as `vy * (w + 1) + vx`.
    let stride = w + 1;
    let mut adj: HashMap<usize, Vec<(usize, u8)>> = HashMap::new(); // vertex -> [(next_vertex, dir)]
                                                                    // Directions: 0=Right (+x), 1=Down (+y), 2=Left (-x), 3=Up (-y)
    let mut add_edge = |vx0: usize, vy0: usize, vx1: usize, vy1: usize, dir: u8| {
        let a = vy0 * stride + vx0;
        let b = vy1 * stride + vx1;
        adj.entry(a).or_default().push((b, dir));
    };

    for y in 0..h {
        for x in 0..w {
            if !region_mask[y * w + x] {
                continue;
            }
            if y == 0 || !region_mask[(y - 1) * w + x] {
                add_edge(x, y, x + 1, y, 0);
            }
            if x + 1 >= w || !region_mask[y * w + (x + 1)] {
                add_edge(x + 1, y, x + 1, y + 1, 1);
            }
            if y + 1 >= h || !region_mask[(y + 1) * w + x] {
                add_edge(x + 1, y + 1, x, y + 1, 2);
            }
            if x == 0 || !region_mask[y * w + (x - 1)] {
                add_edge(x, y + 1, x, y, 3);
            }
        }
    }

    let mut best_ring: Vec<[f64; 2]> = Vec::new();
    let mut best_area = 0.0f64;
    let wf = w as f64;
    let hf = h as f64;

    let keys: Vec<usize> = adj.keys().copied().collect();
    for start_v in keys {
        loop {
            let next_opt = adj.get_mut(&start_v).and_then(|v| {
                if v.is_empty() {
                    None
                } else {
                    Some(v.remove(0))
                }
            });
            let Some((mut cur, mut last_dir)) = next_opt else {
                break;
            };
            let mut ring_verts = vec![start_v];
            let mut steps = 0usize;
            let max_steps = (w + h) * 8 + 64;
            while cur != start_v && steps < max_steps {
                ring_verts.push(cur);
                steps += 1;
                let Some(cands) = adj.get_mut(&cur) else {
                    break;
                };
                if cands.is_empty() {
                    break;
                }
                // Prefer right-most turn relative to incoming direction so loops never cross at corners
                let preferred_order = [
                    (last_dir + 1) % 4,
                    last_dir,
                    (last_dir + 3) % 4,
                    (last_dir + 2) % 4,
                ];
                let pick_pos = preferred_order
                    .iter()
                    .find_map(|&pd| cands.iter().position(|&(_, d)| d == pd))
                    .unwrap_or(0);
                let (nxt, ndir) = cands.remove(pick_pos);
                cur = nxt;
                last_dir = ndir;
            }
            if cur == start_v && ring_verts.len() >= 4 {
                let mut coords: Vec<Coord<f64>> = ring_verts
                    .iter()
                    .map(|&v| {
                        let vx = v % stride;
                        let vy = v / stride;
                        Coord {
                            x: (vx as f64 / wf).clamp(0.0, 1.0),
                            y: (vy as f64 / hf).clamp(0.0, 1.0),
                        }
                    })
                    .collect();
                coords.push(coords[0]);
                let poly = GeoPolygon::new(LineString::from(coords), vec![]);
                let area = poly.unsigned_area();
                if area > best_area {
                    best_area = area;
                    let simp = poly.simplify(0.007);
                    let pts: Vec<[f64; 2]> = simp
                        .exterior()
                        .0
                        .iter()
                        .map(|c| [round4(c.x.clamp(0.0, 1.0)), round4(c.y.clamp(0.0, 1.0))])
                        .collect();
                    let mut open = pts;
                    if open.len() >= 2 && open.first() == open.last() {
                        open.pop();
                    }
                    if open.len() >= 3 {
                        best_ring = open;
                    }
                }
            }
        }
    }

    best_ring
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn round3(v: f64) -> f64 {
    (v * 1_000.0).round() / 1_000.0
}

/// Zhang-Suen morphological thinning on `wall_mask` + BFS distance thickness + junction split +
/// `geo::Simplify` vector wall segments.
fn extract_wall_segments(
    wall_mask: &[bool],
    exterior_mask: &[bool],
    w: usize,
    h: usize,
) -> Vec<FloorPlanWall> {
    // 1. Distance-to-background transform (in pixels) for wall thickness measurement
    let mut dist = vec![u16::MAX; w * h];
    let mut q = VecDeque::new();
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if !wall_mask[idx] {
                dist[idx] = 0;
            } else {
                let touches_bg = x == 0
                    || y == 0
                    || x + 1 >= w
                    || y + 1 >= h
                    || !wall_mask[idx - 1]
                    || !wall_mask[idx + 1]
                    || !wall_mask[idx - w]
                    || !wall_mask[idx + w];
                if touches_bg {
                    dist[idx] = 1;
                    q.push_back(idx);
                }
            }
        }
    }
    while let Some(idx) = q.pop_front() {
        let d = dist[idx];
        let x = idx % w;
        let y = idx / w;
        for (nx, ny) in [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ] {
            if nx < w && ny < h {
                let nidx = ny * w + nx;
                if wall_mask[nidx] && dist[nidx] > d + 1 {
                    dist[nidx] = d + 1;
                    q.push_back(nidx);
                }
            }
        }
    }

    // 2. Active-pixel Zhang-Suen thinning
    let mut skel = wall_mask.to_vec();
    let mut active: Vec<usize> = (0..w * h).filter(|&i| skel[i]).collect();
    for _iter in 0..24 {
        let mut changed = false;
        for step in 0..2 {
            let mut to_clear = Vec::new();
            for &idx in &active {
                if !skel[idx] {
                    continue;
                }
                let x = idx % w;
                let y = idx / w;
                if x == 0 || y == 0 || x + 1 >= w || y + 1 >= h {
                    continue;
                }
                // P2..P9 clockwise starting at North
                let p2 = skel[(y - 1) * w + x] as u8;
                let p3 = skel[(y - 1) * w + (x + 1)] as u8;
                let p4 = skel[y * w + (x + 1)] as u8;
                let p5 = skel[(y + 1) * w + (x + 1)] as u8;
                let p6 = skel[(y + 1) * w + x] as u8;
                let p7 = skel[(y + 1) * w + (x - 1)] as u8;
                let p8 = skel[y * w + (x - 1)] as u8;
                let p9 = skel[(y - 1) * w + (x - 1)] as u8;
                let b = p2 + p3 + p4 + p5 + p6 + p7 + p8 + p9;
                if !(2..=6).contains(&b) {
                    continue;
                }
                let nbrs = [p2, p3, p4, p5, p6, p7, p8, p9, p2];
                let a: u8 = nbrs
                    .windows(2)
                    .map(|win| u8::from(win[0] == 0 && win[1] == 1))
                    .sum();
                if a != 1 {
                    continue;
                }
                let cond = if step == 0 {
                    (p2 * p4 * p6 == 0) && (p4 * p6 * p8 == 0)
                } else {
                    (p2 * p4 * p8 == 0) && (p2 * p6 * p8 == 0)
                };
                if cond {
                    to_clear.push(idx);
                }
            }
            if !to_clear.is_empty() {
                changed = true;
                for idx in to_clear {
                    skel[idx] = false;
                }
            }
        }
        active.retain(|&i| skel[i]);
        if !changed {
            break;
        }
    }

    // 3. Trace skeleton chains between endpoints/junctions and simplify into line segments
    let neighbors8 = |idx: usize| -> Vec<usize> {
        let x = idx % w;
        let y = idx / w;
        let mut out = Vec::new();
        for dy in -1isize..=1 {
            for dx in -1isize..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = x as isize + dx;
                let ny = y as isize + dy;
                if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                    let nidx = (ny as usize) * w + (nx as usize);
                    if skel[nidx] {
                        out.push(nidx);
                    }
                }
            }
        }
        out
    };

    let mut is_node = vec![false; w * h];
    for &idx in &active {
        let deg = neighbors8(idx).len();
        if deg != 2 {
            is_node[idx] = true;
        }
    }

    let mut visited_edge: HashSet<(usize, usize)> = HashSet::new();
    let edge_key = |a: usize, b: usize| if a < b { (a, b) } else { (b, a) };

    let mut chains: Vec<Vec<usize>> = Vec::new();
    for &start in &active {
        if !is_node[start] {
            continue;
        }
        for nxt in neighbors8(start) {
            if !visited_edge.insert(edge_key(start, nxt)) {
                continue;
            }
            let mut chain = vec![start, nxt];
            let mut prev = start;
            let mut cur = nxt;
            while !is_node[cur] {
                let nexts: Vec<usize> =
                    neighbors8(cur).into_iter().filter(|&n| n != prev).collect();
                let Some(next_px) = nexts.into_iter().next() else {
                    break;
                };
                if !visited_edge.insert(edge_key(cur, next_px)) {
                    break;
                }
                chain.push(next_px);
                prev = cur;
                cur = next_px;
            }
            chains.push(chain);
        }
    }
    // Also collect pure closed loops with zero degree!=2 nodes
    for &start in &active {
        let nbs = neighbors8(start);
        if nbs.len() == 2 && !visited_edge.contains(&edge_key(start, nbs[0])) {
            let mut chain = vec![start];
            let mut prev = start;
            let mut cur = nbs[0];
            visited_edge.insert(edge_key(start, cur));
            chain.push(cur);
            while cur != start {
                let next_opt = neighbors8(cur).into_iter().find(|&n| n != prev);
                let Some(next_px) = next_opt else { break };
                if !visited_edge.insert(edge_key(cur, next_px)) {
                    break;
                }
                chain.push(next_px);
                prev = cur;
                cur = next_px;
            }
            chains.push(chain);
        }
    }

    let wf = w as f64;
    let hf = h as f64;
    let max_dim = w.max(h) as f64;
    let mut walls: Vec<FloorPlanWall> = Vec::new();
    let mut wall_seq = 1usize;

    for chain in chains {
        if chain.len() < 3 {
            continue;
        }
        let coords: Vec<Coord<f64>> = chain
            .iter()
            .map(|&idx| Coord {
                x: ((idx % w) as f64 + 0.5) / wf,
                y: ((idx / w) as f64 + 0.5) / hf,
            })
            .collect();
        let ls = LineString::from(coords).simplify(0.009);
        let mut thick_samples: Vec<u16> = chain
            .iter()
            .map(|&idx| dist[idx])
            .filter(|&d| d > 0 && d < u16::MAX)
            .collect();
        thick_samples.sort_unstable();
        let med_half_px = thick_samples
            .get(thick_samples.len() / 2)
            .copied()
            .unwrap_or(2) as f64;
        let thickness_uv = ((med_half_px * 2.0) / max_dim).clamp(0.004, 0.04);

        for seg in ls.0.windows(2) {
            let a = [
                round4(seg[0].x.clamp(0.0, 1.0)),
                round4(seg[0].y.clamp(0.0, 1.0)),
            ];
            let b = [
                round4(seg[1].x.clamp(0.0, 1.0)),
                round4(seg[1].y.clamp(0.0, 1.0)),
            ];
            let du = b[0] - a[0];
            let dv = b[1] - a[1];
            let len_uv = (du * du + dv * dv).sqrt();
            if len_uv < 0.02 {
                continue;
            }
            // Check whether one side of midpoint touches EXTERIOR
            let mu = (a[0] + b[0]) * 0.5;
            let mv = (a[1] + b[1]) * 0.5;
            let nu = -dv / len_uv;
            let nv = du / len_uv;
            let probe_dist = (med_half_px + 3.0) / max_dim;
            let sample_ext = |sign: f64| -> bool {
                let sx = ((mu + nu * probe_dist * sign) * wf).round() as isize;
                let sy = ((mv + nv * probe_dist * sign) * hf).round() as isize;
                if sx < 0 || sy < 0 || (sx as usize) >= w || (sy as usize) >= h {
                    return true;
                }
                exterior_mask[(sy as usize) * w + (sx as usize)]
            };
            let ext_pos = sample_ext(1.0);
            let ext_neg = sample_ext(-1.0);
            let is_exterior = ext_pos ^ ext_neg;

            walls.push(FloorPlanWall {
                id: format!("wall-{wall_seq}"),
                start_uv: a,
                end_uv: b,
                thickness_uv: round4(thickness_uv),
                is_exterior,
            });
            wall_seq += 1;
        }
    }

    walls
}

/// Programmatically segments walls, doorways, and room polygons (including BFS geodesic
/// open-concept splits) from a decoded [`RgbImage`] and optional [`OcrWordBox`] anchors.
pub fn segment_floorplan_raster(
    img: &RgbImage,
    ocr_words: &[OcrWordBox],
    report_sqft: Option<f64>,
) -> FloorPlanParseResult {
    let heuristic = detect_floorplan_heuristic(img);
    let (ocr_seeds, _all_dims) = group_ocr_words_into_seeds(ocr_words);

    let (w, h, gray) = downscale_dark_preserving(img, WORKING_GRID_MAX_SIDE);
    let otsu = compute_otsu_threshold(&gray);
    let mut wall_mask: Vec<bool> = gray.iter().map(|&g| g <= otsu).collect();
    suppress_text_and_micro_blobs(&mut wall_mask, w, h, ocr_words);

    let (closed_walls, bridge_mask) = close_doorway_gaps(&wall_mask, w, h);

    // Flood-fill EXTERIOR starting from all open border pixels
    let mut exterior = vec![false; w * h];
    let mut q = VecDeque::new();
    for x in 0..w {
        for y in [0, h - 1] {
            let idx = y * w + x;
            if !closed_walls[idx] && !exterior[idx] {
                exterior[idx] = true;
                q.push_back(idx);
            }
        }
    }
    for y in 0..h {
        for x in [0, w - 1] {
            let idx = y * w + x;
            if !closed_walls[idx] && !exterior[idx] {
                exterior[idx] = true;
                q.push_back(idx);
            }
        }
    }
    while let Some(idx) = q.pop_front() {
        let x = idx % w;
        let y = idx / w;
        for (nx, ny) in [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ] {
            if nx < w && ny < h {
                let nidx = ny * w + nx;
                if !closed_walls[nidx] && !exterior[nidx] {
                    exterior[nidx] = true;
                    q.push_back(nidx);
                }
            }
        }
    }

    // Label interior connected components
    let mut comp_id = vec![0usize; w * h];
    let mut comp_pixels: Vec<Vec<usize>> = Vec::new();
    let min_room_area = ((w * h) / 400).max(48);

    for start in 0..w * h {
        if closed_walls[start] || exterior[start] || comp_id[start] != 0 {
            continue;
        }
        let cid = comp_pixels.len() + 1;
        comp_id[start] = cid;
        q.push_back(start);
        let mut pixels = Vec::new();
        while let Some(idx) = q.pop_front() {
            pixels.push(idx);
            let x = idx % w;
            let y = idx / w;
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx < w && ny < h {
                    let nidx = ny * w + nx;
                    if !closed_walls[nidx] && !exterior[nidx] && comp_id[nidx] == 0 {
                        comp_id[nidx] = cid;
                        q.push_back(nidx);
                    }
                }
            }
        }
        if pixels.len() >= min_room_area {
            comp_pixels.push(pixels);
        } else {
            for idx in pixels {
                comp_id[idx] = 0;
            }
        }
    }

    // Compact component IDs to 1..=K
    let mut final_comp_id = vec![0usize; w * h];
    for (new_idx, pixels) in comp_pixels.iter().enumerate() {
        let cid = new_idx + 1;
        for &p in pixels {
            final_comp_id[p] = cid;
        }
    }

    // Map each OCR seed to the nearest interior component pixel
    let wf = w as f64;
    let hf = h as f64;
    let search_r = ((w.min(h) as f64) * 0.04).round() as isize;
    let mut seeds_by_comp: HashMap<usize, Vec<(&OcrRoomSeed, usize)>> = HashMap::new();
    let mut exterior_seeds: Vec<&OcrRoomSeed> = Vec::new();

    for seed in &ocr_seeds {
        let sx = (seed.center_uv[0] * wf).round().clamp(0.0, wf - 1.0) as isize;
        let sy = (seed.center_uv[1] * hf).round().clamp(0.0, hf - 1.0) as isize;
        let mut found: Option<(usize, usize)> = None;
        let c0 = final_comp_id[(sy as usize) * w + (sx as usize)];
        if c0 > 0 {
            found = Some((c0, (sy as usize) * w + (sx as usize)));
        } else {
            let mut best_d2 = isize::MAX;
            for dy in -search_r..=search_r {
                for dx in -search_r..=search_r {
                    let nx = sx + dx;
                    let ny = sy + dy;
                    if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                        let nidx = (ny as usize) * w + (nx as usize);
                        let c = final_comp_id[nidx];
                        if c > 0 {
                            let d2 = dx * dx + dy * dy;
                            if d2 < best_d2 {
                                best_d2 = d2;
                                found = Some((c, nidx));
                            }
                        }
                    }
                }
            }
        }
        if let Some((cid, px)) = found {
            let list = seeds_by_comp.entry(cid).or_default();
            // Deduplicate identical roomType seeds right on top of each other (< 0.06 UV)
            let near_dup = list.iter().any(|(existing, _)| {
                existing.room_type == seed.room_type
                    && ((existing.center_uv[0] - seed.center_uv[0]).powi(2)
                        + (existing.center_uv[1] - seed.center_uv[1]).powi(2))
                        < 0.06 * 0.06
            });
            if !near_dup {
                list.push((seed, px));
            }
        } else {
            exterior_seeds.push(seed);
        }
    }

    // Partition each component -> room IDs (applying BFS geodesic split when >= 2 OCR seeds share one open component)
    let mut room_pixel_grid = vec![0usize; w * h];
    let mut rooms: Vec<FloorPlanRoom> = Vec::new();
    let mut room_seed_dims: Vec<Option<(f64, f64)>> = Vec::new();
    let mut unlabeled_counter = 1usize;

    for (cid_zero, pixels) in comp_pixels.iter().enumerate() {
        let cid = cid_zero + 1;
        let comp_seeds = seeds_by_comp.get(&cid);

        let sub_regions: Vec<(
            String,
            String,
            Option<String>,
            Option<(f64, f64)>,
            Vec<usize>,
        )> = match comp_seeds {
            None => {
                let lbl = format!("Room {unlabeled_counter}");
                unlabeled_counter += 1;
                vec![(lbl, "room".to_string(), None, None, pixels.clone())]
            }
            Some(list) if list.len() == 1 => {
                let (s, _) = list[0];
                let dim_pair = s.width_meters.zip(s.height_meters);
                vec![(
                    s.label.clone(),
                    s.room_type.clone(),
                    s.dimensions_text.clone(),
                    dim_pair,
                    pixels.clone(),
                )]
            }
            Some(list) => {
                // Multi-source BFS geodesic distance inside component `cid`
                let mut owner = vec![usize::MAX; w * h];
                let mut bfs = VecDeque::new();
                for (local_i, &(_, seed_px)) in list.iter().enumerate() {
                    owner[seed_px] = local_i;
                    bfs.push_back(seed_px);
                }
                while let Some(idx) = bfs.pop_front() {
                    let own = owner[idx];
                    let x = idx % w;
                    let y = idx / w;
                    for (nx, ny) in [
                        (x.wrapping_sub(1), y),
                        (x + 1, y),
                        (x, y.wrapping_sub(1)),
                        (x, y + 1),
                    ] {
                        if nx < w && ny < h {
                            let nidx = ny * w + nx;
                            if final_comp_id[nidx] == cid && owner[nidx] == usize::MAX {
                                owner[nidx] = own;
                                bfs.push_back(nidx);
                            }
                        }
                    }
                }
                let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); list.len()];
                for &p in pixels {
                    let o = owner[p];
                    if o < list.len() {
                        buckets[o].push(p);
                    }
                }
                list.iter()
                    .enumerate()
                    .filter_map(|(i, (s, _))| {
                        let b = std::mem::take(&mut buckets[i]);
                        if b.is_empty() {
                            None
                        } else {
                            Some((
                                s.label.clone(),
                                s.room_type.clone(),
                                s.dimensions_text.clone(),
                                s.width_meters.zip(s.height_meters),
                                b,
                            ))
                        }
                    })
                    .collect()
            }
        };

        for (label, room_type, dimensions_text, dim_pair, sub_px) in sub_regions {
            let rid_num = rooms.len() + 1;
            let mut reg_mask = vec![false; w * h];
            let mut sum_x = 0.0f64;
            let mut sum_y = 0.0f64;
            for &p in &sub_px {
                reg_mask[p] = true;
                room_pixel_grid[p] = rid_num;
                sum_x += (p % w) as f64 + 0.5;
                sum_y += (p / w) as f64 + 0.5;
            }
            let polygon_uv = extract_region_polygon_uv(&reg_mask, w, h);
            if polygon_uv.len() < 3 {
                for &p in &sub_px {
                    room_pixel_grid[p] = 0;
                }
                continue;
            }
            let n_px = sub_px.len().max(1) as f64;
            let mut cx = (sum_x / n_px) / wf;
            let mut cy = (sum_y / n_px) / hf;
            // Snap centroid inside region if concave L-shape placed mean outside mask
            let cx_i = (cx * wf).round().clamp(0.0, wf - 1.0) as usize;
            let cy_i = (cy * hf).round().clamp(0.0, hf - 1.0) as usize;
            if !reg_mask[cy_i * w + cx_i] {
                if let Some(&best_p) = sub_px.iter().min_by(|&&a, &&b| {
                    let da = ((a % w) as f64 + 0.5 - cx * wf).powi(2)
                        + ((a / w) as f64 + 0.5 - cy * hf).powi(2);
                    let db = ((b % w) as f64 + 0.5 - cx * wf).powi(2)
                        + ((b / w) as f64 + 0.5 - cy * hf).powi(2);
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                }) {
                    cx = ((best_p % w) as f64 + 0.5) / wf;
                    cy = ((best_p / w) as f64 + 0.5) / hf;
                }
            }

            rooms.push(FloorPlanRoom {
                id: format!("room-{rid_num}"),
                label,
                room_type,
                polygon_uv,
                centroid_uv: [round4(cx.clamp(0.0, 1.0)), round4(cy.clamp(0.0, 1.0))],
                dimensions_text,
            });
            room_seed_dims.push(dim_pair);
        }
    }

    // Handle any exterior outdoor OCR seeds (e.g. un-enclosed Patio/Balcony outside main walls)
    for seed in exterior_seeds {
        if matches!(seed.room_type.as_str(), "patio" | "balcony") {
            let rid_num = rooms.len() + 1;
            let [cu, cv] = seed.center_uv;
            let du = 0.07;
            let dv = 0.06;
            let u0 = (cu - du).clamp(0.0, 1.0);
            let v0 = (cv - dv).clamp(0.0, 1.0);
            let u1 = (cu + du).clamp(0.0, 1.0);
            let v1 = (cv + dv).clamp(0.0, 1.0);
            rooms.push(FloorPlanRoom {
                id: format!("room-{rid_num}"),
                label: seed.label.clone(),
                room_type: seed.room_type.clone(),
                polygon_uv: vec![
                    [round4(u0), round4(v0)],
                    [round4(u1), round4(v0)],
                    [round4(u1), round4(v1)],
                    [round4(u0), round4(v1)],
                ],
                centroid_uv: [round4(cu.clamp(0.0, 1.0)), round4(cv.clamp(0.0, 1.0))],
                dimensions_text: seed.dimensions_text.clone(),
            });
            room_seed_dims.push(seed.width_meters.zip(seed.height_meters));
        }
    }

    // Extract doorway openings from bridged wall gaps between adjacent rooms
    let doorways = extract_doorways_from_bridges(&bridge_mask, &room_pixel_grid, &rooms, w, h);

    // Extract vector wall segments
    let walls = extract_wall_segments(&wall_mask, &exterior, w, h);

    // Scale calibration: OCR dimensions -> estimated sqft -> schematic
    let (meters_per_uv_x, meters_per_uv_y, scale_confidence) =
        calibrate_scale(img.width, img.height, &rooms, &room_seed_dims, report_sqft);

    let labeled_rooms_count = rooms.iter().filter(|r| r.room_type != "room").count();
    let analysis_method = if !ocr_words.is_empty() && (!rooms.is_empty() || !walls.is_empty()) {
        "programmatic_cv_ocr".to_string()
    } else {
        "programmatic_cv".to_string()
    };

    FloorPlanParseResult {
        width_px: img.width,
        height_px: img.height,
        meters_per_uv_x,
        meters_per_uv_y,
        scale_confidence,
        analysis_method,
        heuristic: Some(heuristic),
        rooms,
        walls,
        doorways,
        ocr_words_count: ocr_words.len(),
        labeled_rooms_count,
    }
}

fn extract_doorways_from_bridges(
    bridge_mask: &[bool],
    room_pixel_grid: &[usize],
    rooms: &[FloorPlanRoom],
    w: usize,
    h: usize,
) -> Vec<FloorPlanDoorway> {
    let mut visited = vec![false; w * h];
    let mut q = VecDeque::new();
    let mut doorways = Vec::new();
    let wf = w as f64;
    let hf = h as f64;
    let max_probe = ((w.max(h) as f64) * 0.04).round().clamp(6.0, 28.0) as isize;
    let mut seen_pairs: HashSet<(String, String)> = HashSet::new();

    for start in 0..w * h {
        if !bridge_mask[start] || visited[start] {
            continue;
        }
        visited[start] = true;
        q.push_back(start);
        let mut min_x = w;
        let mut max_x = 0usize;
        let mut min_y = h;
        let mut max_y = 0usize;
        while let Some(idx) = q.pop_front() {
            let x = idx % w;
            let y = idx / w;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx < w && ny < h {
                    let nidx = ny * w + nx;
                    if bridge_mask[nidx] && !visited[nidx] {
                        visited[nidx] = true;
                        q.push_back(nidx);
                    }
                }
            }
        }

        let bw = max_x - min_x + 1;
        let bh = max_y - min_y + 1;
        if bw.max(bh) < 3 {
            continue;
        }
        let cx = ((min_x + max_x) as f64 * 0.5) as isize;
        let cy = ((min_y + max_y) as f64 * 0.5) as isize;

        let probe_room = |dx: isize, dy: isize| -> Option<String> {
            for step in 2..=max_probe {
                let px = cx + dx * step;
                let py = cy + dy * step;
                if px < 0 || py < 0 || (px as usize) >= w || (py as usize) >= h {
                    return None;
                }
                let rid = room_pixel_grid[(py as usize) * w + (px as usize)];
                if rid > 0 {
                    return rooms.get(rid - 1).map(|r| r.id.clone());
                }
            }
            None
        };

        let (start_uv, end_uv, room_a, room_b) = if bw >= bh {
            // Horizontal doorway gap -> rooms sit above and below
            let a = probe_room(0, -1);
            let b = probe_room(0, 1);
            (
                [round4(min_x as f64 / wf), round4((cy as f64 + 0.5) / hf)],
                [
                    round4((max_x + 1) as f64 / wf),
                    round4((cy as f64 + 0.5) / hf),
                ],
                a,
                b,
            )
        } else {
            // Vertical doorway gap -> rooms sit left and right
            let a = probe_room(-1, 0);
            let b = probe_room(1, 0);
            (
                [round4((cx as f64 + 0.5) / wf), round4(min_y as f64 / hf)],
                [
                    round4((cx as f64 + 0.5) / wf),
                    round4((max_y + 1) as f64 / hf),
                ],
                a,
                b,
            )
        };

        // Ensure room_a is Some when at least one side is an interior room, and skip same-room gaps
        let (ra, rb) = match (room_a, room_b) {
            (Some(a), Some(b)) if a != b => (Some(a), Some(b)),
            (Some(a), None) => (Some(a), None),
            (None, Some(b)) => (Some(b), None),
            _ => continue,
        };

        let pair_key = match (&ra, &rb) {
            (Some(a), Some(b)) => {
                if a < b {
                    (a.clone(), b.clone())
                } else {
                    (b.clone(), a.clone())
                }
            }
            (Some(a), None) => (a.clone(), String::new()),
            _ => continue,
        };
        if !seen_pairs.insert(pair_key) {
            continue;
        }

        doorways.push(FloorPlanDoorway {
            id: format!("door-{}", doorways.len() + 1),
            start_uv,
            end_uv,
            room_a: ra,
            room_b: rb,
        });
    }

    doorways
}

pub fn calibrate_scale(
    width_px: u32,
    height_px: u32,
    rooms: &[FloorPlanRoom],
    room_dims: &[Option<(f64, f64)>],
    report_sqft: Option<f64>,
) -> (Option<f64>, Option<f64>, String) {
    let aspect = if width_px > 0 && height_px > 0 {
        f64::from(width_px) / f64::from(height_px)
    } else {
        1.0
    };

    let mut m_per_uv_y_samples: Vec<f64> = Vec::new();
    for (room, dim_opt) in rooms.iter().zip(room_dims.iter()) {
        let Some((w_m, h_m)) = dim_opt else {
            continue;
        };
        if room.polygon_uv.len() < 3 {
            continue;
        }
        let mut min_u = 1.0f64;
        let mut max_u = 0.0f64;
        let mut min_v = 1.0f64;
        let mut max_v = 0.0f64;
        for &[u, v] in &room.polygon_uv {
            min_u = min_u.min(u);
            max_u = max_u.max(u);
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }
        let du = (max_u - min_u).max(0.02);
        let dv = (max_v - min_v).max(0.02);
        // Match physical width/height axes against polygon aspect ratio (isotropic pixels)
        let du_world_ratio = du * aspect / dv;
        let dim_ratio_ab = w_m / h_m;
        let dim_ratio_ba = h_m / w_m;
        let (dx_m, dy_m) =
            if (du_world_ratio - dim_ratio_ab).abs() <= (du_world_ratio - dim_ratio_ba).abs() {
                (*w_m, *h_m)
            } else {
                (*h_m, *w_m)
            };
        let y_scale_1 = dx_m / (du * aspect);
        let y_scale_2 = dy_m / dv;
        let y_scale = (y_scale_1 + y_scale_2) * 0.5;
        if y_scale.is_finite() && (2.0..=250.0).contains(&y_scale) {
            m_per_uv_y_samples.push(y_scale);
        }
    }

    if !m_per_uv_y_samples.is_empty() {
        m_per_uv_y_samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let med_y = m_per_uv_y_samples[m_per_uv_y_samples.len() / 2];
        let med_x = med_y * aspect;
        return (
            Some(round3(med_x)),
            Some(round3(med_y)),
            "ocr_dimensions".to_string(),
        );
    }

    if let Some(sqft) = report_sqft.filter(|s| s.is_finite() && (120.0..=50_000.0).contains(s)) {
        let mut total_uv_area = 0.0f64;
        for r in rooms {
            if r.polygon_uv.len() >= 3
                && !matches!(r.room_type.as_str(), "patio" | "balcony" | "garage")
            {
                let mut coords: Vec<Coord<f64>> =
                    r.polygon_uv.iter().map(|&[x, y]| Coord { x, y }).collect();
                coords.push(coords[0]);
                total_uv_area += GeoPolygon::new(LineString::from(coords), vec![]).unsigned_area();
            }
        }
        if total_uv_area >= 0.04 {
            let target_m2 = sqft * 0.092_903_04;
            let my = (target_m2 / (total_uv_area * aspect)).sqrt();
            let mx = my * aspect;
            if mx.is_finite() && my.is_finite() {
                return (
                    Some(round3(mx)),
                    Some(round3(my)),
                    "estimated_sqft".to_string(),
                );
            }
        }
    }

    (None, None, "schematic".to_string())
}

/// Full synchronous programmatic floor plan pipeline: decodes raw bytes (`P6`/`P5`/`P4`/PNG/PDF/JPEG/WebP),
/// runs `tesseract --psm 11 tsv` if available, segments walls/doorways/rooms with open-concept geodesic split,
/// and calibrates scale.
pub fn analyze_floorplan_bytes_programmatic(
    bytes: &[u8],
    width_hint: Option<u32>,
    height_hint: Option<u32>,
    report_sqft: Option<f64>,
    ocr_cfg: &FloorPlanOcrConfig,
) -> Result<FloorPlanParseResult> {
    let img = decode_floorplan_image(bytes, ocr_cfg)?;
    let ocr_words = run_tesseract_tsv_on_ppm(&img, ocr_cfg);
    let mut parsed = segment_floorplan_raster(&img, &ocr_words, report_sqft);
    if let (Some(wh), Some(hh)) = (
        width_hint.filter(|&v| v > 0),
        height_hint.filter(|&v| v > 0),
    ) {
        parsed.width_px = wh;
        parsed.height_px = hh;
        // Recompute scale with original image aspect if needed
        let empty_dims: Vec<Option<(f64, f64)>> = parsed
            .rooms
            .iter()
            .map(|r| {
                r.dimensions_text
                    .as_deref()
                    .and_then(parse_architectural_dimensions)
                    .map(|d| (d.width_meters, d.height_meters))
            })
            .collect();
        let (mx, my, conf) = calibrate_scale(wh, hh, &parsed.rooms, &empty_dims, report_sqft);
        parsed.meters_per_uv_x = mx;
        parsed.meters_per_uv_y = my;
        parsed.scale_confidence = conf;
    }
    Ok(parsed)
}

// =================================================================================================
// LLM Vision API Augmentation (Conditional Floor Plan Labeling + Photo-to-Room Placement)
// =================================================================================================

fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hex::encode(hasher.finalize())
}

fn prepare_llm_input_image_data_url(bytes: &[u8], mime_hint: Option<&str>) -> Option<String> {
    let mime = if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        mime_hint.filter(|m| matches!(*m, "image/jpeg" | "image/png" | "image/webp"))
    };
    if let Some(m) = mime {
        return Some(format!("data:{m};base64,{}", B64_STD.encode(bytes)));
    }
    // Transcode Netpbm/PDF raster to PNG in pure Rust so `/responses` input_image always succeeds
    if let Ok(rgb) = decode_floorplan_image(bytes, &FloorPlanOcrConfig::default()) {
        if let Ok(png) = encode_rgb_as_png(&rgb) {
            return Some(format!("data:image/png;base64,{}", B64_STD.encode(png)));
        }
    }
    None
}

async fn call_responses_json_schema(
    http: &HttpClient,
    env: &EnvConfig,
    cache: Option<&dyn LlmCacheBackend>,
    cache_key: &str,
    task_name: &str,
    schema_name: &str,
    schema: Value,
    instructions: &str,
    content_items: Vec<Value>,
) -> Result<Value> {
    if let Some(c) = cache {
        if let Some(hit) = c.get(cache_key).await {
            return Ok(hit);
        }
    }
    let mut opts = LlmCallOptions::new(
        "report_synthesis",
        schema_name,
        instructions,
        LlmInput::RawItems(vec![json!({
            "role": "user",
            "content": content_items
        })]),
        schema,
    )
    .with_extension_id("floorplan_photo_mapper_ai")
    .with_task(task_name)
    .with_profile("extraction_fast");
    opts.fallback_max_output_tokens = Some(2200);
    opts.timeout_ms = Some(45_000);
    opts.use_cache = false;

    let res = responses_json(http, env, opts).await?;
    if let Some(c) = cache {
        c.set(cache_key, res.data.clone()).await;
    }
    Ok(res.data)
}

/// Calls LLM Vision ONLY when programmatic OCR + segmentation yielded `< 2` labeled rooms.
pub async fn augment_floorplan_via_llm(
    http: &HttpClient,
    env: &EnvConfig,
    cache: Option<&dyn LlmCacheBackend>,
    fp_bytes: &[u8],
    fp_mime: Option<&str>,
    parsed: &mut FloorPlanParseResult,
    report_sqft: Option<f64>,
) -> Result<bool> {
    if !env.llm_configured() || parsed.labeled_rooms_count >= 2 {
        return Ok(false);
    }
    let Some(data_url) = prepare_llm_input_image_data_url(fp_bytes, fp_mime) else {
        return Ok(false);
    };
    let call_spec = resolve_llm_spec_for_call(
        env,
        Some("floorplan_photo_mapper_ai"),
        Some("floorplan_labeling"),
        Some("extraction_fast"),
    );
    let primary_model = call_spec
        .models
        .first()
        .map(|m| m.model.as_str())
        .unwrap_or("default");
    let fp_hash = sha256_hex(&[fp_bytes]);
    let existing_json = serde_json::to_string(&parsed.rooms).unwrap_or_default();
    let cache_key = format!(
        "fp-plan-v1:{}",
        sha256_hex(&[
            fp_hash.as_bytes(),
            existing_json.as_bytes(),
            primary_model.as_bytes()
        ])
    );

    let instructions = format!(
        "{IMMUTABLE_SYSTEM_PREAMBLE}\n\n\
         You analyze residential architectural floor plans to label rooms, room types, approximate normalized [0..1] polygons, and room dimensions.\n\
         STRICT BUILDING-ONLY & FAIR HOUSING RULE:\n\
         - Describe ONLY architectural rooms, dimensions, doors, and physical layout.\n\
         - NEVER mention or infer people, occupants, demographics, or protected traits.\n\
         - Leave dimensionsText null if not visibly printed on the plan."
    );

    let prompt = format!(
        "Analyze this residential floor plan ({}x{} px). Existing CV-detected unlabeled polygons: {}.\n\
         Return every distinct interior/attached room with normalized [u,v] coordinates in [0.0, 1.0] \
         (u=0 left, u=1 right, v=0 top, v=1 bottom). Keep existing room IDs when matching those regions, \
         or add missing rooms with ids like room-1, room-2.",
        parsed.width_px, parsed.height_px, existing_json
    );

    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["rooms"],
        "properties": {
            "rooms": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "label", "roomType", "centroidUv", "polygonUv", "dimensionsText"],
                    "properties": {
                        "id": { "type": "string" },
                        "label": { "type": "string" },
                        "roomType": { "type": "string" },
                        "centroidUv": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                        "polygonUv": {
                            "type": "array",
                            "items": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 }
                        },
                        "dimensionsText": { "type": ["string", "null"] }
                    }
                }
            }
        }
    });

    let val = call_responses_json_schema(
        http,
        env,
        cache,
        &cache_key,
        "floorplan_labeling",
        "floorplan_room_labeling",
        schema,
        &instructions,
        vec![
            json!({ "type": "input_image", "image_url": data_url }),
            json!({ "type": "input_text", "text": prompt }),
        ],
    )
    .await?;

    let Some(llm_rooms_arr) = val.get("rooms").and_then(Value::as_array) else {
        return Ok(false);
    };
    if llm_rooms_arr.is_empty() {
        return Ok(false);
    }

    let mut parsed_llm_rooms: Vec<FloorPlanRoom> = Vec::new();
    for (idx, item) in llm_rooms_arr.iter().enumerate() {
        let label = item
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Room")
            .chars()
            .take(60)
            .collect::<String>();
        let room_type = item
            .get("roomType")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("room")
            .to_ascii_lowercase();
        let cu = item
            .pointer("/centroidUv/0")
            .and_then(Value::as_f64)
            .unwrap_or(0.5)
            .clamp(0.0, 1.0);
        let cv = item
            .pointer("/centroidUv/1")
            .and_then(Value::as_f64)
            .unwrap_or(0.5)
            .clamp(0.0, 1.0);
        let poly: Vec<[f64; 2]> = item
            .get("polygonUv")
            .and_then(Value::as_array)
            .map(|pts| {
                pts.iter()
                    .filter_map(|p| {
                        let a = p.as_array()?;
                        let u = a.first()?.as_f64()?.clamp(0.0, 1.0);
                        let v = a.get(1)?.as_f64()?.clamp(0.0, 1.0);
                        Some([round4(u), round4(v)])
                    })
                    .collect()
            })
            .unwrap_or_default();
        let dims = item
            .get("dimensionsText")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(48).collect::<String>());
        parsed_llm_rooms.push(FloorPlanRoom {
            id: format!("room-{}", idx + 1),
            label,
            room_type,
            polygon_uv: poly,
            centroid_uv: [round4(cu), round4(cv)],
            dimensions_text: dims,
        });
    }

    if parsed.rooms.len() >= 2 {
        // Keep crisp CV polygons and enrich labels/dimensions from matching LLM centroids
        for r in &mut parsed.rooms {
            if r.room_type == "room" {
                if let Some(best) = parsed_llm_rooms.iter().min_by(|a, b| {
                    let da = (a.centroid_uv[0] - r.centroid_uv[0]).powi(2)
                        + (a.centroid_uv[1] - r.centroid_uv[1]).powi(2);
                    let db = (b.centroid_uv[0] - r.centroid_uv[0]).powi(2)
                        + (b.centroid_uv[1] - r.centroid_uv[1]).powi(2);
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                }) {
                    let d = ((best.centroid_uv[0] - r.centroid_uv[0]).powi(2)
                        + (best.centroid_uv[1] - r.centroid_uv[1]).powi(2))
                    .sqrt();
                    if d <= 0.22 {
                        r.label = best.label.clone();
                        r.room_type = best.room_type.clone();
                        if r.dimensions_text.is_none() {
                            r.dimensions_text = best.dimensions_text.clone();
                        }
                    }
                }
            }
        }
        parsed.analysis_method = "programmatic_plus_llm".to_string();
    } else {
        parsed.rooms = parsed_llm_rooms
            .into_iter()
            .filter(|r| r.polygon_uv.len() >= 3)
            .collect();
        parsed.analysis_method = "llm_vision".to_string();
    }

    let dim_pairs: Vec<Option<(f64, f64)>> = parsed
        .rooms
        .iter()
        .map(|r| {
            r.dimensions_text
                .as_deref()
                .and_then(parse_architectural_dimensions)
                .map(|d| (d.width_meters, d.height_meters))
        })
        .collect();
    let (mx, my, sc) = calibrate_scale(
        parsed.width_px,
        parsed.height_px,
        &parsed.rooms,
        &dim_pairs,
        report_sqft,
    );
    parsed.meters_per_uv_x = mx;
    parsed.meters_per_uv_y = my;
    parsed.scale_confidence = sc;
    parsed.labeled_rooms_count = parsed
        .rooms
        .iter()
        .filter(|r| r.room_type != "room")
        .count();

    Ok(true)
}

fn is_exterior_or_amenity_descriptor(
    photo: &PhotoCandidateDescriptor,
    rooms: &[FloorPlanRoom],
) -> bool {
    if photo.is_auto_aerial
        || matches!(
            photo.category.as_str(),
            "aerial" | "parcel" | "street" | "floorplan"
        )
    {
        return true;
    }
    let hay =
        format!("{} {} {}", photo.room_tag, photo.caption, photo.filename).to_ascii_lowercase();
    if hay.contains("community")
        || hay.contains("clubhouse")
        || hay.contains("pool")
        || hay.contains("hot tub")
        || hay.contains("gym")
        || hay.contains("fitness")
        || hay.contains("curb")
        || hay.contains("facade")
        || hay.contains("street")
        || hay.contains("aerial")
        || hay.contains("rooftop")
        || hay.contains("assessor")
        || hay.contains("topo")
        || hay.contains("neighborhood")
        || hay.contains("yard & patio")
        || hay.contains("front exterior")
    {
        return true;
    }
    if photo.category == "exterior" {
        let mentions_attached_room = (hay.contains("patio")
            && rooms.iter().any(|r| r.room_type == "patio"))
            || (hay.contains("balcony") && rooms.iter().any(|r| r.room_type == "balcony"))
            || (hay.contains("garage") && rooms.iter().any(|r| r.room_type == "garage"));
        return !mentions_attached_room;
    }
    false
}

fn infer_look_yaw_for_room(
    room: &FloorPlanRoom,
    doorways: &[FloorPlanDoorway],
    rooms: &[FloorPlanRoom],
) -> (Option<[f64; 2]>, f64, Vec<String>) {
    let mut visible = vec![room.id.clone()];
    // Aim camera from slightly inside the room toward connected doorway or opposite room centroid
    let connected_door = doorways.iter().find(|d| {
        d.room_a.as_deref() == Some(room.id.as_str())
            || d.room_b.as_deref() == Some(room.id.as_str())
    });
    if let Some(d) = connected_door {
        if let Some(other_id) = if d.room_a.as_deref() == Some(room.id.as_str()) {
            d.room_b.as_ref()
        } else {
            d.room_a.as_ref()
        } {
            if !visible.contains(other_id) {
                visible.push(other_id.clone());
            }
        }
        let door_mid = [
            (d.start_uv[0] + d.end_uv[0]) * 0.5,
            (d.start_uv[1] + d.end_uv[1]) * 0.5,
        ];
        let du = door_mid[0] - room.centroid_uv[0];
        let dv = door_mid[1] - room.centroid_uv[1];
        let yaw = du.atan2(-dv).to_degrees().rem_euclid(360.0);
        return (Some(room.centroid_uv), (yaw * 10.0).round() / 10.0, visible);
    }
    // Check adjacent open-concept room (closest centroid among different rooms)
    if let Some(adj) = rooms.iter().filter(|r| r.id != room.id).min_by(|a, b| {
        let da = (a.centroid_uv[0] - room.centroid_uv[0]).powi(2)
            + (a.centroid_uv[1] - room.centroid_uv[1]).powi(2);
        let db = (b.centroid_uv[0] - room.centroid_uv[0]).powi(2)
            + (b.centroid_uv[1] - room.centroid_uv[1]).powi(2);
        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
    }) {
        let du = adj.centroid_uv[0] - room.centroid_uv[0];
        let dv = adj.centroid_uv[1] - room.centroid_uv[1];
        let yaw = du.atan2(-dv).to_degrees().rem_euclid(360.0);
        return (Some(room.centroid_uv), (yaw * 10.0).round() / 10.0, visible);
    }
    (Some(room.centroid_uv), 0.0, visible)
}

/// Deterministically maps interior photos to segmented floor plan rooms via caption / roomTag / filename
/// matching (`source: "programmatic"`), omitting exterior/community items and leaving `primaryRoomId`
/// `None` when confidence `< 0.60`.
pub fn map_photos_programmatic(
    photos: &[PhotoCandidateDescriptor],
    rooms: &[FloorPlanRoom],
    doorways: &[FloorPlanDoorway],
) -> Vec<FloorPlanPhotoPlacement> {
    let mut out = Vec::new();
    for p in photos {
        if is_exterior_or_amenity_descriptor(p, rooms) {
            continue;
        }
        let hay = format!("{} {} {}", p.room_tag, p.caption, p.filename).to_ascii_lowercase();

        let mut scored: Vec<(&FloorPlanRoom, f64)> = Vec::new();
        for r in rooms {
            let rlabel = r.label.to_ascii_lowercase();
            let conf = if !rlabel.is_empty()
                && !rlabel.starts_with("room ")
                && hay.contains(&rlabel)
            {
                0.90
            } else {
                match r.room_type.as_str() {
                    "primary_bedroom" => {
                        if (hay.contains("primary") || hay.contains("master"))
                            && hay.contains("bed")
                        {
                            0.88
                        } else if hay.contains("bedroom") || hay.contains("suite") {
                            0.62
                        } else {
                            0.0
                        }
                    }
                    "bedroom" => {
                        if (hay.contains("primary") || hay.contains("master"))
                            && hay.contains("bed")
                        {
                            0.0
                        } else if hay.contains("bedroom") || hay.contains("guest room") {
                            0.78
                        } else {
                            0.0
                        }
                    }
                    "kitchen" => {
                        if hay.contains("kitchen")
                            || hay.contains("island")
                            || hay.contains("cabinets")
                            || hay.contains("range")
                        {
                            0.86
                        } else {
                            0.0
                        }
                    }
                    "living_room" => {
                        if hay.contains("living")
                            || hay.contains("great room")
                            || hay.contains("family room")
                            || hay.contains("fireplace")
                        {
                            0.85
                        } else {
                            0.0
                        }
                    }
                    "dining" => {
                        if hay.contains("dining") || hay.contains("breakfast") {
                            0.85
                        } else {
                            0.0
                        }
                    }
                    "primary_bath" => {
                        if (hay.contains("primary")
                            || hay.contains("master")
                            || hay.contains("ensuite"))
                            && hay.contains("bath")
                        {
                            0.86
                        } else if hay.contains("bath")
                            || hay.contains("shower")
                            || hay.contains("vanity")
                        {
                            0.64
                        } else {
                            0.0
                        }
                    }
                    "bathroom" => {
                        if hay.contains("bath")
                            || hay.contains("shower")
                            || hay.contains("vanity")
                            || hay.contains("tub")
                        {
                            0.80
                        } else {
                            0.0
                        }
                    }
                    "patio" => {
                        if hay.contains("patio") || hay.contains("deck") || hay.contains("terrace")
                        {
                            0.82
                        } else {
                            0.0
                        }
                    }
                    "balcony" => {
                        if hay.contains("balcony") {
                            0.82
                        } else {
                            0.0
                        }
                    }
                    "laundry" => {
                        if hay.contains("laundry")
                            || hay.contains("washer")
                            || hay.contains("utility")
                        {
                            0.82
                        } else {
                            0.0
                        }
                    }
                    "closet" => {
                        if hay.contains("closet") || hay.contains("wardrobe") {
                            0.78
                        } else {
                            0.0
                        }
                    }
                    "garage" => {
                        if hay.contains("garage") {
                            0.82
                        } else {
                            0.0
                        }
                    }
                    "hallway" => {
                        if hay.contains("foyer") || hay.contains("entry") || hay.contains("hall") {
                            0.76
                        } else {
                            0.0
                        }
                    }
                    "office" => {
                        if hay.contains("office") || hay.contains("study") {
                            0.80
                        } else {
                            0.0
                        }
                    }
                    "den" => {
                        if hay.contains("den") || hay.contains("loft") {
                            0.80
                        } else {
                            0.0
                        }
                    }
                    _ => 0.0,
                }
            };
            if conf > 0.0 {
                scored.push((r, conf));
            }
        }

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let best_opt = scored.first().copied();
        let ambiguous_tie = scored.len() >= 2
            && (scored[0].1 - scored[1].1).abs() < 0.05
            && scored[0].0.room_type == scored[1].0.room_type
            && scored[0].1 < 0.85;

        if let Some((best_room, conf)) = best_opt.filter(|&(_, c)| c >= 0.60 && !ambiguous_tie) {
            let (cam_uv, yaw_deg, visible_room_ids) =
                infer_look_yaw_for_room(best_room, doorways, rooms);
            out.push(FloorPlanPhotoPlacement {
                media_id: p.media_id.clone(),
                primary_room_id: Some(best_room.id.clone()),
                visible_room_ids,
                camera_uv: cam_uv,
                yaw_deg,
                fov_deg: 95.0,
                confidence: (conf * 100.0).round() / 100.0,
                source: "programmatic".to_string(),
            });
        } else {
            let low_conf = best_opt
                .map(|(_, c)| if ambiguous_tie { c.min(0.45) } else { c })
                .unwrap_or(0.0);
            out.push(FloorPlanPhotoPlacement {
                media_id: p.media_id.clone(),
                primary_room_id: None,
                visible_room_ids: Vec::new(),
                camera_uv: None,
                yaw_deg: 0.0,
                fov_deg: 95.0,
                confidence: (low_conf * 100.0).round() / 100.0,
                source: "programmatic".to_string(),
            });
        }
    }
    out
}

/// Maps property gallery photos onto segmented floor plan rooms using batched LLM Vision `/responses`
/// + `DbLlmCache` when configured and photo bytes are available, falling back cleanly to
/// [`map_photos_programmatic`].
pub async fn map_photos_to_floorplan_rooms(
    http: &HttpClient,
    env: &EnvConfig,
    cache: Option<&dyn LlmCacheBackend>,
    fp_bytes: &[u8],
    fp_mime: Option<&str>,
    rooms: &[FloorPlanRoom],
    doorways: &[FloorPlanDoorway],
    photos: &[PhotoCandidateDescriptor],
    use_llm: bool,
) -> Vec<FloorPlanPhotoPlacement> {
    if rooms.is_empty() {
        return Vec::new();
    }
    if !use_llm || !env.llm_configured() {
        return map_photos_programmatic(photos, rooms, doorways);
    }

    let Some(fp_data_url) = prepare_llm_input_image_data_url(fp_bytes, fp_mime) else {
        return map_photos_programmatic(photos, rooms, doorways);
    };

    let mut placements_by_id: HashMap<String, FloorPlanPhotoPlacement> = HashMap::new();
    let mut llm_batch_candidates: Vec<&PhotoCandidateDescriptor> = Vec::new();
    let mut no_bytes_candidates: Vec<PhotoCandidateDescriptor> = Vec::new();

    for p in photos {
        if is_exterior_or_amenity_descriptor(p, rooms) {
            continue;
        }
        if p.image_bytes.as_ref().is_some_and(|b| !b.is_empty()) {
            llm_batch_candidates.push(p);
        } else {
            no_bytes_candidates.push(p.clone());
        }
    }

    let valid_room_ids: HashSet<&str> = rooms.iter().map(|r| r.id.as_str()).collect();
    let rooms_brief: Vec<Value> = rooms
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "label": r.label,
                "roomType": r.room_type,
                "centroidUv": r.centroid_uv,
            })
        })
        .collect();
    let rooms_json_str = serde_json::to_string(&rooms_brief).unwrap_or_default();
    let fp_hash = sha256_hex(&[fp_bytes]);
    let call_spec = resolve_llm_spec_for_call(
        env,
        Some("floorplan_photo_mapper_ai"),
        Some("photo_room_mapping"),
        Some("extraction_fast"),
    );
    let primary_model = call_spec
        .models
        .first()
        .map(|m| m.model.as_str())
        .unwrap_or("default");

    let instructions = format!(
        "{IMMUTABLE_SYSTEM_PREAMBLE}\n\n\
         You match residential listing interior photos to a segmented 2D floor plan.\n\
         STRICT BUILDING-ONLY & FAIR HOUSING RULE:\n\
         - Describe ONLY architectural rooms, fixtures, finishes, and camera viewpoints.\n\
         - NEVER describe or infer people, faces, occupants, or demographics.\n\
         - Classify exterior/pool/clubhouse/community photos as `exterior_building` or `community_amenity`.\n\
         - If confidence is below 0.60, set `primaryRoomId` to null rather than guessing."
    );

    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["placements"],
        "properties": {
            "placements": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["mediaId", "sceneClass", "primaryRoomId", "visibleRoomIds", "cameraUv", "yawDeg", "fovDeg", "confidence"],
                    "properties": {
                        "mediaId": { "type": "string" },
                        "sceneClass": { "type": "string", "enum": ["interior_room", "exterior_building", "community_amenity"] },
                        "primaryRoomId": { "type": ["string", "null"] },
                        "visibleRoomIds": { "type": "array", "items": { "type": "string" } },
                        "cameraUv": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                        "yawDeg": { "type": "number" },
                        "fovDeg": { "type": "number" },
                        "confidence": { "type": "number" }
                    }
                }
            }
        }
    });

    for chunk in llm_batch_candidates.chunks(10) {
        let mut content_items = vec![json!({ "type": "input_image", "image_url": fp_data_url })];
        let mut photo_hashes = Vec::new();
        let mut labels_desc = Vec::new();
        let mut valid_chunk_ids: HashSet<&str> = HashSet::new();

        for (i, p) in chunk.iter().enumerate() {
            let Some(ref raw_b) = p.image_bytes else {
                continue;
            };
            let Some(p_data_url) = prepare_llm_input_image_data_url(raw_b, Some(&p.mime_type))
            else {
                no_bytes_candidates.push((*p).clone());
                continue;
            };
            photo_hashes.push(sha256_hex(&[raw_b]));
            valid_chunk_ids.insert(p.media_id.as_str());
            content_items.push(json!({ "type": "input_image", "image_url": p_data_url }));
            labels_desc.push(format!(
                "Image {} -> mediaId=\"{}\" roomTag=\"{}\" caption=\"{}\"",
                i + 2,
                p.media_id,
                p.room_tag,
                p.caption
            ));
        }
        if valid_chunk_ids.is_empty() {
            continue;
        }

        let prompt = format!(
            "Image 1 is the floor plan. Segmented rooms: {rooms_json_str}.\n\
             Images 2..{} are property photos:\n{}\n\
             For each photo mediaId, classify `sceneClass` (`interior_room`, `exterior_building`, or `community_amenity`), \
             `primaryRoomId` (exact room id or null if confidence < 0.60 or non-interior), `visibleRoomIds`, `cameraUv` [u,v] in [0..1], \
             `yawDeg` (0=up/-v, 90=right/+u, clockwise 0..360), `fovDeg` (55..120), and `confidence` (0..1).",
            content_items.len(),
            labels_desc.join("\n")
        );
        content_items.push(json!({ "type": "input_text", "text": prompt }));

        let joined_hashes = photo_hashes.join(",");
        let cache_key = format!(
            "fp-photos-v1:{}",
            sha256_hex(&[
                fp_hash.as_bytes(),
                rooms_json_str.as_bytes(),
                joined_hashes.as_bytes(),
                primary_model.as_bytes(),
            ])
        );

        match call_responses_json_schema(
            http,
            env,
            cache,
            &cache_key,
            "photo_room_mapping",
            "floorplan_photo_placements",
            schema.clone(),
            &instructions,
            content_items,
        )
        .await
        {
            Ok(resp_val) => {
                if let Some(arr) = resp_val.get("placements").and_then(Value::as_array) {
                    for row in arr {
                        let Some(mid) = row.get("mediaId").and_then(Value::as_str) else {
                            continue;
                        };
                        if !valid_chunk_ids.contains(mid) {
                            continue;
                        }
                        let scene_cls = row
                            .get("sceneClass")
                            .and_then(Value::as_str)
                            .unwrap_or("interior_room");
                        if matches!(scene_cls, "exterior_building" | "community_amenity") {
                            continue;
                        }
                        let conf = row
                            .get("confidence")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0)
                            .clamp(0.0, 1.0);
                        let raw_prim = row
                            .get("primaryRoomId")
                            .and_then(Value::as_str)
                            .filter(|id| valid_room_ids.contains(*id))
                            .map(str::to_string);

                        if conf < 0.60 || raw_prim.is_none() {
                            placements_by_id.insert(
                                mid.to_string(),
                                FloorPlanPhotoPlacement {
                                    media_id: mid.to_string(),
                                    primary_room_id: None,
                                    visible_room_ids: Vec::new(),
                                    camera_uv: None,
                                    yaw_deg: 0.0,
                                    fov_deg: 95.0,
                                    confidence: (conf * 100.0).round() / 100.0,
                                    source: "llm".to_string(),
                                },
                            );
                        } else {
                            let prim = raw_prim.unwrap();
                            let mut vis: Vec<String> = row
                                .get("visibleRoomIds")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(Value::as_str)
                                        .filter(|id| valid_room_ids.contains(*id))
                                        .map(str::to_string)
                                        .collect()
                                })
                                .unwrap_or_default();
                            if !vis.contains(&prim) {
                                vis.insert(0, prim.clone());
                            }
                            let cu = row
                                .pointer("/cameraUv/0")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.5)
                                .clamp(0.0, 1.0);
                            let cv = row
                                .pointer("/cameraUv/1")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.5)
                                .clamp(0.0, 1.0);
                            let yaw = row
                                .get("yawDeg")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0)
                                .rem_euclid(360.0);
                            let fov = row
                                .get("fovDeg")
                                .and_then(Value::as_f64)
                                .unwrap_or(95.0)
                                .clamp(45.0, 130.0);
                            placements_by_id.insert(
                                mid.to_string(),
                                FloorPlanPhotoPlacement {
                                    media_id: mid.to_string(),
                                    primary_room_id: Some(prim),
                                    visible_room_ids: vis,
                                    camera_uv: Some([round4(cu), round4(cv)]),
                                    yaw_deg: (yaw * 10.0).round() / 10.0,
                                    fov_deg: (fov * 10.0).round() / 10.0,
                                    confidence: (conf * 100.0).round() / 100.0,
                                    source: "llm".to_string(),
                                },
                            );
                        }
                    }
                }
                for p in chunk {
                    if !placements_by_id.contains_key(&p.media_id) {
                        // Only fallback if LLM didn't omit it as exterior_building
                        let omitted_as_ext = resp_val
                            .get("placements")
                            .and_then(Value::as_array)
                            .is_some_and(|arr| {
                                arr.iter().any(|r| {
                                    r.get("mediaId").and_then(Value::as_str)
                                        == Some(p.media_id.as_str())
                                })
                            });
                        if !omitted_as_ext {
                            no_bytes_candidates.push((*p).clone());
                        }
                    }
                }
            }
            Err(_) => {
                for p in chunk {
                    no_bytes_candidates.push((*p).clone());
                }
            }
        }
    }

    for prog in map_photos_programmatic(&no_bytes_candidates, rooms, doorways) {
        placements_by_id
            .entry(prog.media_id.clone())
            .or_insert(prog);
    }

    // Preserve original photo ordering
    photos
        .iter()
        .filter_map(|p| placements_by_id.remove(&p.media_id))
        .collect()
}
