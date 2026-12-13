//! Integration & unit test suite for Open Estate's programmatic-first 2D Floor Plan Parser,
//! RESO >12 floor plan retention, photo-to-room placement honesty, and `/api/media/:slug/floorplan/*`
//! HTTP endpoints (`open_estate::property::floorplan` + `open_estate::web::media_api`).

mod common;

use base64::Engine as _;
use open_estate::db::DbStore;
use open_estate::guardrails::HttpDefenseShield;
use open_estate::property::floorplan::{
    decode_png_rgb, detect_floorplan_heuristic, encode_rgb_as_p6_ppm, encode_rgb_as_png,
    group_ocr_words_into_seeds, map_photos_programmatic, parse_architectural_dimensions,
    parse_netpbm_rgb, parse_tesseract_tsv, segment_floorplan_raster, PhotoCandidateDescriptor,
    RgbImage,
};
use open_estate::property::media::build_deterministic_property_media;
use open_estate::property::mls::extract_reso_media_and_docs;
use open_estate::shared::{EnvConfig, HttpClient};
use open_estate::web::server::{build_router, AppState};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::TcpListener;
use uuid::Uuid;

struct FloorplanTestServer {
    base_url: String,
    state: AppState,
    temp_dir: PathBuf,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl FloorplanTestServer {
    async fn start() -> Self {
        let temp_dir = std::env::temp_dir().join(format!("oe-fp-test-{}", Uuid::new_v4()));
        let reports_dir = temp_dir.join("reports");
        let data_dir = temp_dir.join("data");
        std::fs::create_dir_all(&reports_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = temp_dir.join("fp_test.sqlite");

        let env = EnvConfig::from_map(HashMap::from([
            (
                "SQLITE_DB_PATH".to_string(),
                db_path.to_string_lossy().into_owned(),
            ),
            (
                "SQLITE_PATH".to_string(),
                db_path.to_string_lossy().into_owned(),
            ),
            (
                "REPORTS_DIR".to_string(),
                reports_dir.to_string_lossy().into_owned(),
            ),
            (
                "DATA_DIR".to_string(),
                data_dir.to_string_lossy().into_owned(),
            ),
            ("SYNC_INTERVAL_MIN".to_string(), "0".to_string()),
        ]));

        let http = HttpClient::offline_loopback_only(None);
        let db = DbStore::connect(&env).await.unwrap();
        db.ensure_schema().await.unwrap();

        let state = AppState::with_components(
            env,
            http,
            db,
            HttpDefenseShield::default(),
            reports_dir,
            Some(data_dir),
        );
        let router = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });

        Self {
            base_url,
            state,
            temp_dir,
            shutdown_tx: Some(shutdown_tx),
        }
    }
}

impl Drop for FloorplanTestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

fn fill_rect(img: &mut RgbImage, x0: usize, y0: usize, x1: usize, y1: usize, rgb: [u8; 3]) {
    let w = img.width as usize;
    let h = img.height as usize;
    for y in y0.min(h)..y1.min(h) {
        for x in x0.min(w)..x1.min(w) {
            let idx = (y * w + x) * 3;
            img.rgb[idx] = rgb[0];
            img.rgb[idx + 1] = rgb[1];
            img.rgb[idx + 2] = rgb[2];
        }
    }
}

/// Generates a synthetic 640x480 architectural floor plan raster with:
/// - Top open-concept wing (Kitchen on left + Living Room on right, NO dividing wall)
/// - Bottom-left Primary Bedroom (connected via 22px doorway gap at top wall)
/// - Bottom-right Bath (connected via 22px doorway gaps to top Living Room & left Primary Bedroom)
fn build_synthetic_architectural_floorplan() -> RgbImage {
    let w = 640u32;
    let h = 480u32;
    let mut img = RgbImage {
        width: w,
        height: h,
        rgb: vec![252u8; (w * h * 3) as usize],
    };
    let ink = [18u8, 20u8, 24u8];
    let white = [252u8, 252u8, 252u8];

    // Exterior perimeter walls (x=60..580, y=50..430), 7px thick
    fill_rect(&mut img, 60, 50, 580, 57, ink); // Top
    fill_rect(&mut img, 60, 423, 580, 430, ink); // Bottom
    fill_rect(&mut img, 60, 50, 67, 430, ink); // Left
    fill_rect(&mut img, 573, 50, 580, 430, ink); // Right

    // Horizontal middle wall splitting open-concept upper floor from bottom bedrooms/bath
    fill_rect(&mut img, 60, 236, 580, 243, ink);
    // Vertical wall splitting bottom-left Primary Bedroom from bottom-right Bath
    fill_rect(&mut img, 326, 236, 333, 430, ink);

    // Cut 22px doorway gaps (~3.4% of 640px width):
    // 1. Kitchen <-> Primary Bedroom doorway at x=180..202, y=236..243
    fill_rect(&mut img, 180, 234, 202, 245, white);
    // 2. Living Room <-> Bath doorway at x=440..462, y=236..243
    fill_rect(&mut img, 440, 234, 462, 245, white);
    // 3. Primary Bedroom <-> Bath doorway at x=326..333, y=320..342
    fill_rect(&mut img, 324, 320, 335, 342, white);

    img
}

fn synthetic_tsv_for_floorplan() -> String {
    // Columns: level page_num block_num par_num line_num word_num left top width height conf text
    [
        "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext",
        "5\t1\t1\t1\t1\t1\t130\t120\t72\t18\t94.5\tKITCHEN",
        "5\t1\t1\t1\t2\t1\t125\t145\t24\t14\t92.0\t12'",
        "5\t1\t1\t1\t2\t2\t153\t145\t10\t14\t91.0\tx",
        "5\t1\t1\t1\t2\t3\t168\t145\t24\t14\t92.0\t11'",
        "5\t1\t2\t1\t1\t1\t410\t120\t60\t18\t93.0\tLIVING",
        "5\t1\t2\t1\t1\t2\t475\t120\t52\t18\t93.0\tROOM",
        "5\t1\t2\t1\t2\t1\t420\t145\t36\t14\t90.0\t3.8m",
        "5\t1\t2\t1\t2\t2\t460\t145\t10\t14\t90.0\tx",
        "5\t1\t2\t1\t2\t3\t474\t145\t36\t14\t90.0\t3.2m",
        "5\t1\t3\t1\t1\t1\t140\t300\t70\t18\t92.0\tPRIMARY",
        "5\t1\t3\t1\t2\t1\t138\t324\t84\t18\t91.5\tBEDROOM",
        "5\t1\t3\t1\t3\t1\t132\t350\t46\t14\t89.0\t14'-6\"",
        "5\t1\t3\t1\t3\t2\t182\t350\t10\t14\t89.0\tx",
        "5\t1\t3\t1\t3\t3\t196\t350\t46\t14\t89.0\t10'-2\"",
        "5\t1\t4\t1\t1\t1\t430\t318\t48\t18\t95.0\tBATH",
    ]
    .join("\n")
}

#[test]
fn programmatic_png_and_ppm_decoding_plus_heuristic_detector() {
    let fp_img = build_synthetic_architectural_floorplan();

    // P6 PPM round-trip
    let ppm = encode_rgb_as_p6_ppm(&fp_img);
    let decoded_ppm = parse_netpbm_rgb(&ppm).expect("decode P6 PPM");
    assert_eq!(decoded_ppm.width, 640);
    assert_eq!(decoded_ppm.height, 480);
    assert_eq!(decoded_ppm.rgb, fp_img.rgb);

    // Pure-Rust PNG round-trip via flate2
    let png = encode_rgb_as_png(&fp_img).expect("encode PNG");
    let decoded_png = decode_png_rgb(&png).expect("decode PNG");
    assert_eq!(decoded_png.width, 640);
    assert_eq!(decoded_png.height, 480);
    assert_eq!(decoded_png.rgb, fp_img.rgb);

    // Heuristic detector accepts crisp white-paper line-art floor plan
    let fp_score = detect_floorplan_heuristic(&fp_img);
    assert!(
        fp_score.is_floorplan,
        "expected synthetic floor plan to pass heuristic detector: {fp_score:?}"
    );
    assert!(fp_score.white_bg_ratio >= 0.70);
    assert!(fp_score.low_saturation_ratio >= 0.90);

    // Heuristic detector rejects saturated natural color gradient photo
    let mut scenic = RgbImage {
        width: 320,
        height: 240,
        rgb: vec![0u8; 320 * 240 * 3],
    };
    for y in 0..240usize {
        for x in 0..320usize {
            let idx = (y * 320 + x) * 3;
            scenic.rgb[idx] = ((x * 200) / 320 + 30) as u8;
            scenic.rgb[idx + 1] = ((y * 180) / 240 + 40) as u8;
            scenic.rgb[idx + 2] = (220usize.saturating_sub((y * 160) / 240)) as u8;
        }
    }
    let photo_score = detect_floorplan_heuristic(&scenic);
    assert!(
        !photo_score.is_floorplan,
        "saturated gradient photo must NOT trigger floor plan heuristic: {photo_score:?}"
    );
}

#[test]
fn ocr_tsv_parsing_dimensions_and_open_concept_geodesic_split() {
    let fp_img = build_synthetic_architectural_floorplan();
    let tsv = synthetic_tsv_for_floorplan();
    let words = parse_tesseract_tsv(&tsv, fp_img.width, fp_img.height);
    assert_eq!(words.len(), 15);

    let (seeds, dims) = group_ocr_words_into_seeds(&words);
    assert_eq!(dims.len(), 3);
    assert_eq!(seeds.len(), 4, "expected 4 grouped OCR room seeds: {seeds:?}");

    let prim_seed = seeds
        .iter()
        .find(|s| s.room_type == "primary_bedroom")
        .expect("Primary Bedroom seed merged across stacked lines");
    assert_eq!(prim_seed.label, "Primary Bedroom");
    assert_eq!(prim_seed.dimensions_text.as_deref(), Some("14'-6\" x 10'-2\""));

    let dim_ft = parse_architectural_dimensions("14'-6\" x 10'-2\"").unwrap();
    assert!((dim_ft.width_meters - 4.4196).abs() < 0.02);
    assert!((dim_ft.height_meters - 3.0988).abs() < 0.02);

    // Run programmatic CV + open-concept BFS geodesic split
    let parsed = segment_floorplan_raster(&fp_img, &words, Some(1140.0));
    assert_eq!(parsed.analysis_method, "programmatic_cv_ocr");
    assert_eq!(parsed.scale_confidence, "ocr_dimensions");
    assert!(parsed.meters_per_uv_x.unwrap() > parsed.meters_per_uv_y.unwrap());

    assert_eq!(
        parsed.rooms.len(),
        4,
        "expected Kitchen + Living (geodesic split) + Primary Bedroom + Bath, got {:?}",
        parsed.rooms
    );
    let kitchen = parsed
        .rooms
        .iter()
        .find(|r| r.room_type == "kitchen")
        .expect("Kitchen room");
    let living = parsed
        .rooms
        .iter()
        .find(|r| r.room_type == "living_room")
        .expect("Living Room");
    let primary = parsed
        .rooms
        .iter()
        .find(|r| r.room_type == "primary_bedroom")
        .expect("Primary Bedroom");
    let bath = parsed
        .rooms
        .iter()
        .find(|r| r.room_type == "bathroom")
        .expect("Bath");

    // Open-concept geodesic split must keep Kitchen in left half and Living in right half
    assert!(kitchen.centroid_uv[0] < 0.45, "kitchen centroid: {:?}", kitchen.centroid_uv);
    assert!(living.centroid_uv[0] > 0.55, "living centroid: {:?}", living.centroid_uv);
    assert!(primary.centroid_uv[1] > 0.50);
    assert!(bath.centroid_uv[0] > 0.50 && bath.centroid_uv[1] > 0.50);

    for r in &parsed.rooms {
        assert!(r.polygon_uv.len() >= 3, "room {} polygon too small", r.label);
        for &[u, v] in &r.polygon_uv {
            assert!((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v));
        }
    }

    assert!(
        parsed.walls.iter().any(|w| w.is_exterior) && parsed.walls.iter().any(|w| !w.is_exterior),
        "expected both exterior and interior wall segments: {:?}",
        parsed.walls
    );
    assert!(
        parsed.doorways.len() >= 2,
        "expected >= 2 bridged doorway gaps detected, got {:?}",
        parsed.doorways
    );

    // Without OCR dimensions, sqft calibration -> "estimated_sqft"; without sqft -> "schematic"
    let no_ocr_sqft = segment_floorplan_raster(&fp_img, &[], Some(1140.0));
    assert_eq!(no_ocr_sqft.scale_confidence, "estimated_sqft");
    assert!(no_ocr_sqft.meters_per_uv_x.is_some());

    let schematic = segment_floorplan_raster(&fp_img, &[], None);
    assert_eq!(schematic.scale_confidence, "schematic");
    assert_eq!(schematic.meters_per_uv_x, None);
    assert_eq!(schematic.meters_per_uv_y, None);
}

#[test]
fn programmatic_photo_to_room_mapping_and_confidence_honesty() {
    let fp_img = build_synthetic_architectural_floorplan();
    let words = parse_tesseract_tsv(&synthetic_tsv_for_floorplan(), fp_img.width, fp_img.height);
    let parsed = segment_floorplan_raster(&fp_img, &words, Some(1140.0));

    let candidates = vec![
        PhotoCandidateDescriptor {
            media_id: "p-kitchen".to_string(),
            category: "staging".to_string(),
            room_tag: "Kitchen".to_string(),
            caption: "Quartz kitchen island with stainless appliances".to_string(),
            filename: "kitchen.png".to_string(),
            mime_type: "image/png".to_string(),
            is_uploaded: true,
            is_auto_aerial: false,
            image_bytes: None,
        },
        PhotoCandidateDescriptor {
            media_id: "p-ambiguous".to_string(),
            category: "staging".to_string(),
            room_tag: "Listing Gallery #8".to_string(),
            caption: "Architectural interior detail".to_string(),
            filename: "gallery_8.png".to_string(),
            mime_type: "image/png".to_string(),
            is_uploaded: true,
            is_auto_aerial: false,
            image_bytes: None,
        },
        PhotoCandidateDescriptor {
            media_id: "p-community-pool".to_string(),
            category: "exterior".to_string(),
            room_tag: "Community Pool".to_string(),
            caption: "HOA swimming pool and clubhouse".to_string(),
            filename: "pool.png".to_string(),
            mime_type: "image/png".to_string(),
            is_uploaded: true,
            is_auto_aerial: false,
            image_bytes: None,
        },
        PhotoCandidateDescriptor {
            media_id: "scv-ortho-2025-rooftop".to_string(),
            category: "aerial".to_string(),
            room_tag: "House Rooftop".to_string(),
            caption: "Overhead ortho".to_string(),
            filename: String::new(),
            mime_type: "image/jpeg".to_string(),
            is_uploaded: false,
            is_auto_aerial: true,
            image_bytes: None,
        },
    ];

    let placements = map_photos_programmatic(&candidates, &parsed.rooms, &parsed.doorways);
    assert_eq!(
        placements.len(),
        2,
        "exterior/community/aerial photos must be omitted: {placements:?}"
    );

    let k_place = placements
        .iter()
        .find(|p| p.media_id == "p-kitchen")
        .expect("kitchen placement");
    assert_eq!(k_place.source, "programmatic");
    assert!(k_place.confidence >= 0.60);
    assert!(k_place.primary_room_id.is_some());
    assert!(k_place.camera_uv.is_some());

    let unmapped = placements
        .iter()
        .find(|p| p.media_id == "p-ambiguous")
        .expect("ambiguous photo kept unmapped");
    assert_eq!(unmapped.primary_room_id, None);
    assert_eq!(unmapped.camera_uv, None);
    assert!(unmapped.confidence < 0.60);
}

#[test]
fn reso_over_12_media_preserves_floor_plan_and_metadata() {
    let mut media_arr = Vec::new();
    for i in 1..=35 {
        media_arr.push(json!({
            "MediaURL": format!("https://idx-feed.mlsgrid-example.org/media/ML9000_{i}.jpg"),
            "MediaCategory": "Photo",
            "ShortDescription": if i == 2 { "Remodeled Kitchen" } else { "Interior Photo" },
            "Order": i,
        }));
    }
    media_arr.push(json!({
        "MediaURL": "https://idx-feed.mlsgrid-example.org/media/ML9000_floorplan.png",
        "MediaCategory": "Floor Plan",
        "ShortDescription": "Main Level Condo Floor Plan",
        "Order": 36,
    }));

    let reso_prop = json!({
        "ListingId": "ML9000",
        "Media": media_arr,
    });
    let (photos, structured_media, _docs) = extract_reso_media_and_docs(&reso_prop);
    assert_eq!(photos.len(), 36, "RESO must retain >12 up to 48 media items");
    assert_eq!(structured_media.len(), 36);
    assert_eq!(structured_media[35]["MediaCategory"], json!("Floor Plan"));
    assert_eq!(structured_media[35]["category"], json!("floorplan"));
    assert_eq!(
        structured_media[35]["ShortDescription"],
        json!("Main Level Condo Floor Plan")
    );
    assert_eq!(structured_media[35]["Order"], json!(36));

    // Also verify media.rs `build_deterministic_property_media` preserves the 36th Floor Plan item
    let mut rep = common::synth_report_primary();
    if let Some(obj) = rep.as_object_mut() {
        obj.remove("propertyMedia");
    }
    rep["facts"]["mlsListing"] = json!({
        "photos": photos,
        "media": structured_media,
    });
    let pm = build_deterministic_property_media(&rep);
    let fp_item = pm
        .items
        .iter()
        .find(|it| it.url.ends_with("ML9000_floorplan.png"))
        .expect("floor plan retained past 24-item cap in propertyMedia");
    assert_eq!(fp_item.category, "floorplan");
    assert_eq!(fp_item.room_tag, "Floor Plan");
}

#[tokio::test]
async fn http_floorplan_analyze_put_delete_and_manifest_roundtrip() {
    let srv = FloorplanTestServer::start().await;
    let slug = common::SYNTH_SECONDARY_SLUG;
    let rep = common::synth_report_for_slug(slug);
    srv.state
        .db
        .put_cached_report(slug, &rep, None)
        .await
        .unwrap();

    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .no_proxy()
        .build()
        .unwrap();

    // 1. Upload floor plan PNG with category "floorplan"
    let fp_img = build_synthetic_architectural_floorplan();
    let fp_png = encode_rgb_as_png(&fp_img).unwrap();
    let up_fp = client
        .post(format!("{}/api/media/{slug}/upload", srv.base_url))
        .header("Origin", &srv.base_url)
        .json(&json!({
            "filename": "unit_floor_plan.png",
            "dataBase64": format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&fp_png)),
            "roomTag": "Main Level Floor Plan",
            "category": "floorplan",
            "isPano360": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(up_fp.status(), reqwest::StatusCode::OK);
    let up_fp_json: Value = up_fp.json().await.unwrap();
    assert_eq!(up_fp_json["item"]["category"], json!("floorplan"));
    let fp_media_id = up_fp_json["item"]["id"].as_str().unwrap().to_string();

    // Upload interior kitchen photo
    let small_png = encode_rgb_as_png(&RgbImage {
        width: 80,
        height: 60,
        rgb: vec![180u8; 80 * 60 * 3],
    })
    .unwrap();
    let up_kit = client
        .post(format!("{}/api/media/{slug}/upload", srv.base_url))
        .header("Origin", &srv.base_url)
        .json(&json!({
            "filename": "kitchen_island.png",
            "dataBase64": base64::engine::general_purpose::STANDARD.encode(&small_png),
            "roomTag": "Kitchen",
            "caption": "Remodeled Kitchen Island",
            "category": "staging"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(up_kit.status(), reqwest::StatusCode::OK);
    let kit_id = up_kit.json::<Value>().await.unwrap()["item"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Analyze floor plan via POST /api/media/:slug/floorplan/analyze
    // Pass labeled clientGeometry so labels work even in environments without tesseract binary,
    // while server programmatic CV still extracts exact polygons/walls/doorways!
    let analyze_resp = client
        .post(format!("{}/api/media/{slug}/floorplan/analyze", srv.base_url))
        .header("Origin", &srv.base_url)
        .json(&json!({
            "mediaId": fp_media_id,
            "useLlm": false,
            "title": "Main Residence Plan",
            "levelIndex": 0,
            "clientGeometry": {
                "widthPx": 640,
                "heightPx": 480,
                "rooms": [
                    {
                        "id": "c-top",
                        "label": "Kitchen",
                        "roomType": "kitchen",
                        "polygonUv": [[0.1, 0.1], [0.9, 0.1], [0.9, 0.48], [0.1, 0.48]],
                        "centroidUv": [0.5, 0.29],
                        "dimensionsText": "20' x 12'"
                    },
                    {
                        "id": "c-bed",
                        "label": "Primary Bedroom",
                        "roomType": "primary_bedroom",
                        "polygonUv": [[0.1, 0.51], [0.5, 0.51], [0.5, 0.88], [0.1, 0.88]],
                        "centroidUv": [0.3, 0.7],
                        "dimensionsText": "14'-6\" x 10'-2\""
                    },
                    {
                        "id": "c-bath",
                        "label": "Bath",
                        "roomType": "bathroom",
                        "polygonUv": [[0.52, 0.51], [0.9, 0.51], [0.9, 0.88], [0.52, 0.88]],
                        "centroidUv": [0.7, 0.7],
                        "dimensionsText": null
                    }
                ]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(analyze_resp.status(), reqwest::StatusCode::OK);
    let analyze_json: Value = analyze_resp.json().await.unwrap();
    assert_eq!(analyze_json["ok"], json!(true));
    let fp_entry = &analyze_json["floorPlan"];
    let fp_id = fp_entry["id"].as_str().unwrap().to_string();
    assert_eq!(fp_entry["mediaId"], json!(fp_media_id));
    assert_eq!(fp_entry["title"], json!("Main Residence Plan"));
    assert_eq!(fp_entry["widthPx"], json!(640));
    assert_eq!(fp_entry["heightPx"], json!(480));
    assert!(!fp_entry["rooms"].as_array().unwrap().is_empty());
    assert!(!fp_entry["walls"].as_array().unwrap().is_empty());
    assert!(!fp_entry["doorways"].as_array().unwrap().is_empty());

    let placements = fp_entry["photoPlacements"].as_array().unwrap();
    let kit_p = placements
        .iter()
        .find(|p| p["mediaId"] == json!(kit_id))
        .expect("kitchen photo mapped in photoPlacements");
    assert_eq!(kit_p["source"], json!("programmatic"));
    assert!(kit_p["primaryRoomId"].as_str().is_some());

    // 3. GET /api/media/:slug/manifest AND GET /api/media/:slug expose floorPlans[]
    for ep in [
        format!("{}/api/media/{slug}/manifest", srv.base_url),
        format!("{}/api/media/{slug}", srv.base_url),
    ] {
        let mf: Value = client.get(ep).send().await.unwrap().json().await.unwrap();
        assert_eq!(mf["ok"], json!(true));
        assert_eq!(mf["floorPlans"].as_array().unwrap().len(), 1);
        assert_eq!(mf["floorPlans"][0]["id"], json!(fp_id));
    }

    // 4. PUT /api/media/:slug/floorplan/:fp_id updates & validates bounds
    let bad_bounds = client
        .put(format!(
            "{}/api/media/{slug}/floorplan/{fp_id}",
            srv.base_url
        ))
        .header("Origin", &srv.base_url)
        .json(&json!({
            "photoPlacements": [{
                "mediaId": kit_id,
                "primaryRoomId": "room-1",
                "visibleRoomIds": ["room-1"],
                "cameraUv": [1.25, 0.5],
                "yawDeg": 45.0,
                "fovDeg": 90.0,
                "confidence": 1.0,
                "source": "manual"
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_bounds.status(), reqwest::StatusCode::BAD_REQUEST);

    let bad_id = client
        .put(format!(
            "{}/api/media/{slug}/floorplan/{fp_id}",
            srv.base_url
        ))
        .header("Origin", &srv.base_url)
        .json(&json!({
            "photoPlacements": [{
                "mediaId": "bad/id!",
                "primaryRoomId": "room-1",
                "visibleRoomIds": ["room-1"],
                "cameraUv": [0.5, 0.5],
                "yawDeg": 45.0,
                "fovDeg": 90.0,
                "confidence": 1.0,
                "source": "manual"
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), reqwest::StatusCode::BAD_REQUEST);

    let put_ok = client
        .put(format!(
            "{}/api/media/{slug}/floorplan/{fp_id}",
            srv.base_url
        ))
        .header("Origin", &srv.base_url)
        .json(&json!({
            "title": "Updated Main Level Plan",
            "photoPlacements": [{
                "mediaId": kit_id,
                "primaryRoomId": "room-1",
                "visibleRoomIds": ["room-1"],
                "cameraUv": [0.42, 0.25],
                "yawDeg": 120.0,
                "fovDeg": 100.0,
                "confidence": 1.0,
                "source": "manual"
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_ok.status(), reqwest::StatusCode::OK);
    let put_json: Value = put_ok.json().await.unwrap();
    assert_eq!(put_json["floorPlan"]["title"], json!("Updated Main Level Plan"));
    assert_eq!(
        put_json["floorPlan"]["photoPlacements"][0]["cameraUv"],
        json!([0.42, 0.25])
    );

    // 5. DELETE /api/media/:slug/floorplan/:fp_id
    let del_ok = client
        .delete(format!(
            "{}/api/media/{slug}/floorplan/{fp_id}",
            srv.base_url
        ))
        .header("Origin", &srv.base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(del_ok.status(), reqwest::StatusCode::OK);

    let mf_after: Value = client
        .get(format!("{}/api/media/{slug}/manifest", srv.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(mf_after["floorPlans"].as_array().unwrap().is_empty());

    let del_missing = client
        .delete(format!(
            "{}/api/media/{slug}/floorplan/{fp_id}",
            srv.base_url
        ))
        .header("Origin", &srv.base_url)
        .send()
        .await
        .unwrap();
    assert_eq!(del_missing.status(), reqwest::StatusCode::NOT_FOUND);
}
