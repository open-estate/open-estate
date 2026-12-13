// Regression tests for:
//   Task A: "Photo URLs (one per line)" condition triage form visibility (light & dark mode),
//           prefill, multi-line URL parsing/preview/removal, language-switch preservation,
//           and live POST /api/condition-score summary tile refresh.
//   Task B: Always-visible Redfin / Zillow / Open House links in the house title (#overview .ovh),
//           NOT gated behind ?debug=true or ?display_link=1, with EN/中文/ES labels and
//           strict preservation of real URLs and open-house schedules (never fabricated).

mod common;

use open_estate::db::DbStore;
use open_estate::guardrails::HttpDefenseShield;
use open_estate::property::mls::build_open_house_value;
use open_estate::search::sync::seed_reports_from_dir;
use open_estate::shared::{EnvConfig, HttpClient};
use open_estate::web::render::{normalize_stored_report, render_report_html, sanitize_report_for_html};
use open_estate::web::server::{build_router, AppState};
use open_estate::web::summary::summarize_report;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use tokio::net::TcpListener;
use uuid::Uuid;

const SLUG_WITH_OPEN_HOUSE: &str = "243-e-synthgrove-ave-4-campbell-ca-95008";
const SLUG_NO_OPEN_HOUSE: &str = "712-synthridge-way-sunnyvale-ca-94087";
const SLUG_PORTAL_LINKS_ARRAY: &str = "850-synthcedar-dr-cupertino-ca-95014";

fn build_active_listing_report() -> Value {
    let mut rep = common::synth_report_for_slug(common::SYNTH_PRIMARY_SLUG);
    rep["meta"]["slug"] = json!(SLUG_WITH_OPEN_HOUSE);
    rep["meta"]["displayAddress"] = json!("243 E Synthgrove Ave #4, Campbell, CA 95008");
    rep["meta"]["address"] = json!("243 E Synthgrove Ave #4, Campbell, CA 95008");
    rep["meta"]["input"] = json!("243 E Synthgrove Ave #4, Campbell, CA 95008");
    rep["meta"]["inputAddress"] = json!("243 E Synthgrove Ave #4, Campbell, CA 95008");
    if let Some(gobj) = rep["geo"].as_object_mut() {
        gobj.insert(
            "displayAddress".into(),
            json!("243 E Synthgrove Ave #4, Campbell, CA 95008"),
        );
        gobj.insert(
            "input".into(),
            json!("243 E Synthgrove Ave #4, Campbell, CA 95008"),
        );
        gobj.insert(
            "matchedAddress".into(),
            json!("243 E Synthgrove Ave #4, Campbell, CA 95008"),
        );
        gobj.insert("street".into(), json!("243 E Synthgrove Ave #4"));
        gobj.insert("city".into(), json!("Campbell"));
        gobj.insert("state".into(), json!("CA"));
        gobj.insert("zip".into(), json!("95008"));
    }
    if let Some(fobj) = rep["facts"].as_object_mut() {
        fobj.remove("zillowUrl");
        fobj.remove("zpid");
        fobj.remove("portalLinks");
    }
    if let Some(cr) = rep["facts"]["countyRecords"].as_object_mut() {
        cr.remove("portalCrosswalk");
    }
    if let Some(pm) = rep["propertyMedia"].as_object_mut() {
        pm.remove("externalGalleryLinks");
    }
    rep["facts"]["status"] = json!("Active");
    rep["facts"]["redfinUrl"] =
        json!("https://www.redfin.com/CA/Campbell/243-E-Synthgrove-Ave-95008/unit-4/home/990001");
    let real_oh = build_open_house_value(
        Some("November-22-2026 01:00 PM"),
        Some("November-22-2026 04:00 PM"),
        Some("https://www.redfin.com/CA/Campbell/243-E-Synthgrove-Ave-95008/unit-4/home/990001"),
        None,
    )
    .expect("build_open_house_value should emit real scheduleText shape");
    rep["facts"]["mlsListing"] = json!({
        "status": "Active",
        "listPrice": 599888,
        "daysOnMarket": 77,
        "hoaMonthly": 566,
        "mlsNumber": "SYNTHMLS973",
        "url": "https://www.redfin.com/CA/Campbell/243-E-Synthgrove-Ave-95008/unit-4/home/990001",
        "openHouse": real_oh.clone(),
        "photos": [
            "https://ssl.cdn-redfin.com/photo/8/bigphoto/973/SYNTHMLS973_0.jpg",
            "https://ssl.cdn-redfin.com/photo/8/bigphoto/973/SYNTHMLS973_1.jpg"
        ]
    });
    rep["facts"]["openHouse"] = real_oh;
    rep["facts"]["photos"] = json!([
        "https://ssl.cdn-redfin.com/photo/8/bigphoto/973/SYNTHMLS973_0.jpg",
        "https://ssl.cdn-redfin.com/photo/8/bigphoto/973/SYNTHMLS973_1.jpg"
    ]);
    rep["engagement"] = json!({
        "inAppLikes": 3,
        "hotnessLabel": "Warm",
        "hotnessScore": 72,
        "platforms": [
            {
                "id": "redfin",
                "url": "https://www.redfin.com/CA/Campbell/243-E-Synthgrove-Ave-95008/unit-4/home/990001"
            },
            {
                "id": "zillow",
                "url": "https://www.zillow.com/homes/243-E-Synthgrove-Ave-4-Campbell-CA-95008_rb/"
            }
        ]
    });
    rep["summary"] = summarize_report(&rep);
    normalize_stored_report(&mut rep);
    rep
}

fn build_off_market_report() -> Value {
    let mut rep = common::synth_report_for_slug(common::SYNTH_SECONDARY_SLUG);
    rep["meta"]["slug"] = json!(SLUG_NO_OPEN_HOUSE);
    rep["meta"]["displayAddress"] = json!("712 Synthridge Way, Sunnyvale, CA 94087");
    rep["meta"]["address"] = json!("712 Synthridge Way, Sunnyvale, CA 94087");
    rep["meta"]["input"] = json!("712 Synthridge Way, Sunnyvale, CA 94087");
    rep["meta"]["inputAddress"] = json!("712 Synthridge Way, Sunnyvale, CA 94087");
    if let Some(gobj) = rep["geo"].as_object_mut() {
        gobj.insert(
            "displayAddress".into(),
            json!("712 Synthridge Way, Sunnyvale, CA 94087"),
        );
        gobj.insert(
            "input".into(),
            json!("712 Synthridge Way, Sunnyvale, CA 94087"),
        );
        gobj.insert(
            "matchedAddress".into(),
            json!("712 Synthridge Way, Sunnyvale, CA 94087"),
        );
        gobj.insert("street".into(), json!("712 Synthridge Way"));
        gobj.insert("city".into(), json!("Sunnyvale"));
        gobj.insert("state".into(), json!("CA"));
        gobj.insert("zip".into(), json!("94087"));
    }
    rep["facts"]["status"] = json!("Off market");
    rep["facts"]["zillowUrl"] =
        json!("https://www.zillow.com/homedetails/712-Synthridge-Way-Sunnyvale-CA-94087/19560001_zpid/");
    if let Some(fobj) = rep["facts"].as_object_mut() {
        fobj.remove("openHouse");
        fobj.remove("openHouses");
        fobj.remove("openHouseUrl");
        fobj.remove("virtualOpenHouseUrl");
        fobj.remove("photos");
        fobj.remove("redfinUrl");
        fobj.remove("mlsListing");
        fobj.remove("portalLinks");
        fobj.remove("sources");
    }
    if let Some(cr) = rep["facts"]["countyRecords"].as_object_mut() {
        cr.remove("portalCrosswalk");
    }
    if let Some(pm) = rep["propertyMedia"].as_object_mut() {
        pm.remove("externalGalleryLinks");
    }
    if let Some(robj) = rep.as_object_mut() {
        robj.remove("openHouse");
        robj.remove("listing");
        robj.remove("engagement");
    }
    rep["summary"] = summarize_report(&rep);
    normalize_stored_report(&mut rep);
    rep
}

fn build_portal_links_array_report() -> Value {
    let mut rep = common::synth_report_for_slug(common::SYNTH_SECONDARY_SLUG);
    rep["meta"]["slug"] = json!(SLUG_PORTAL_LINKS_ARRAY);
    rep["meta"]["displayAddress"] = json!("850 Synthcedar Dr, Cupertino, CA 95014");
    rep["meta"]["address"] = json!("850 Synthcedar Dr, Cupertino, CA 95014");
    rep["meta"]["input"] = json!("850 Synthcedar Dr, Cupertino, CA 95014");
    rep["meta"]["inputAddress"] = json!("850 Synthcedar Dr, Cupertino, CA 95014");
    if let Some(gobj) = rep["geo"].as_object_mut() {
        gobj.insert(
            "displayAddress".into(),
            json!("850 Synthcedar Dr, Cupertino, CA 95014"),
        );
        gobj.insert("input".into(), json!("850 Synthcedar Dr, Cupertino, CA 95014"));
        gobj.insert(
            "matchedAddress".into(),
            json!("850 Synthcedar Dr, Cupertino, CA 95014"),
        );
        gobj.insert("street".into(), json!("850 Synthcedar Dr"));
        gobj.insert("city".into(), json!("Cupertino"));
        gobj.insert("state".into(), json!("CA"));
        gobj.insert("zip".into(), json!("95014"));
    }
    if let Some(fobj) = rep["facts"].as_object_mut() {
        fobj.remove("redfinUrl");
        fobj.remove("zillowUrl");
        fobj.remove("zpid");
        fobj.remove("mlsListing");
        fobj.remove("openHouse");
        fobj.remove("openHouses");
        fobj.remove("sources");
        // Array shape emitted by cloud/src/listings.rs
        fobj.insert(
            "portalLinks".into(),
            json!([
                {
                    "label": "Public Listing Archive",
                    "url": "https://www.redfin.com/CA/Cupertino/850-Synthcedar-Dr-95014/home/12345678"
                },
                {
                    "label": "Public Portal",
                    "url": "https://www.zillow.com/homedetails/850-Synthcedar-Dr-Cupertino-CA-95014/19881234_zpid/"
                }
            ]),
        );
    }
    if let Some(cr) = rep["facts"]["countyRecords"].as_object_mut() {
        cr.remove("portalCrosswalk");
    }
    if let Some(pm) = rep["propertyMedia"].as_object_mut() {
        pm.remove("externalGalleryLinks");
    }
    if let Some(robj) = rep.as_object_mut() {
        robj.remove("openHouse");
        robj.remove("listing");
        robj.remove("engagement");
    }
    rep["summary"] = summarize_report(&rep);
    normalize_stored_report(&mut rep);
    rep
}

struct LivePortalTestServer {
    base_url: String,
    temp_dir: PathBuf,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl LivePortalTestServer {
    async fn start_seeded() -> Self {
        let temp_dir = std::env::temp_dir().join(format!(
            "openestate-photos-hero-links-test-{}",
            Uuid::new_v4()
        ));
        let reports_dir = temp_dir.join("reports");
        for (slug, rep) in [
            (SLUG_WITH_OPEN_HOUSE, build_active_listing_report()),
            (SLUG_NO_OPEN_HOUSE, build_off_market_report()),
            (SLUG_PORTAL_LINKS_ARRAY, build_portal_links_array_report()),
        ] {
            let sub = reports_dir.join(slug);
            std::fs::create_dir_all(&sub).expect("create seeded slug dir");
            std::fs::write(
                sub.join("report.json"),
                serde_json::to_string(&rep).expect("serialize report"),
            )
            .expect("write report.json");
        }

        let db_path = temp_dir.join("test.sqlite");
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
            ("SYNC_INTERVAL_MIN".to_string(), "0".to_string()),
        ]));

        let http = HttpClient::offline_loopback_only(Some(temp_dir.join("http_cache")));
        let db = DbStore::connect(&env).await.expect("connect sqlite");
        db.ensure_schema().await.expect("ensure schema");
        seed_reports_from_dir(&db, &reports_dir)
            .await
            .expect("seed reports");

        let state = AppState::with_components(
            env,
            http,
            db,
            HttpDefenseShield::default(),
            reports_dir,
            None,
        );
        let router = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local_addr");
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
            temp_dir,
            shutdown_tx: Some(shutdown_tx),
        }
    }
}

impl Drop for LivePortalTestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

#[test]
fn sanitize_report_preserves_hero_portal_and_open_house_urls() {
    let rep = build_active_listing_report();
    let sanitized = sanitize_report_for_html(&rep);
    assert_eq!(
        sanitized.pointer("/facts/redfinUrl").and_then(Value::as_str),
        Some("https://www.redfin.com/CA/Campbell/243-E-Synthgrove-Ave-95008/unit-4/home/990001")
    );
    assert_eq!(
        sanitized
            .pointer("/facts/openHouse/scheduleText")
            .and_then(Value::as_str),
        Some("Nov 22, 1:00 PM–4:00 PM")
    );
    assert_eq!(
        sanitized
            .pointer("/facts/openHouse/url")
            .and_then(Value::as_str),
        Some("https://www.redfin.com/CA/Campbell/243-E-Synthgrove-Ave-95008/unit-4/home/990001")
    );
    assert_eq!(
        sanitized
            .pointer("/facts/photos/0")
            .and_then(Value::as_str),
        Some("https://ssl.cdn-redfin.com/photo/8/bigphoto/973/SYNTHMLS973_0.jpg")
    );

    let off = build_off_market_report();
    let sanitized_off = sanitize_report_for_html(&off);
    assert_eq!(
        sanitized_off
            .pointer("/facts/zillowUrl")
            .and_then(Value::as_str),
        Some("https://www.zillow.com/homedetails/712-Synthridge-Way-Sunnyvale-CA-94087/19560001_zpid/")
    );
    assert!(sanitized_off.pointer("/facts/openHouse").is_none());

    // Render HTML and verify inline scripts parse cleanly
    let html = render_report_html(&rep);
    assert!(html.contains("hero-listing-links"));
    assert!(html.contains("cond-triage-panel"));
    assert!(html.contains("condPhotosPreview"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn photos_input_and_always_visible_hero_links_e2e_chromium() {
    let srv = LivePortalTestServer::start_seeded().await;
    let script_path = srv.temp_dir.join("verify_photos_and_hero_links.mjs");

    let script = r#"
import { createRequire } from 'node:module';
const require = createRequire(import.meta.url);
let playwright;
const modPath = process.env.PLAYWRIGHT_MODULE_PATH || 'playwright';
try {
  playwright = require(modPath);
} catch (e) {
  console.log('SKIP playwright not installed:', e.message);
  process.exit(0);
}

const baseUrl = process.env.BASE_URL;
const activeSlug = process.env.ACTIVE_SLUG;
const offSlug = process.env.OFF_SLUG;

const browser = await playwright.chromium.launch({ headless: true });

try {
  // ---------------------------------------------------------------------------
  // 1. Active listing with Open House in DARK MODE and ?display_link=0 (non-debug!)
  // ---------------------------------------------------------------------------
  const darkCtx = await browser.newContext({
    viewport: { width: 1440, height: 900 },
    colorScheme: 'dark',
    userAgent: 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36',
  });
  const page = await darkCtx.newPage();
  const pageErrors = [];
  page.on('pageerror', (err) => pageErrors.push(String(err)));
  await page.route('https://**/*', (route) => route.abort());
  await page.route('http://example.com/**', (route) => route.abort());

  await page.goto(`${baseUrl}/r/${activeSlug}/?display_link=0&density=full#risk`, {
    waitUntil: 'domcontentloaded',
  });
  await page.waitForSelector('#overview .ovh h1');
  await page.waitForSelector('#condition');

  // Verify Task B: Hero links ALWAYS visible even when display_link=0 (not limited to debug!)
  const heroDark = await page.evaluate(() => {
    const displayLinksAttr = document.documentElement.getAttribute('data-display-links');
    const enabledFn = typeof window.isDisplayLinksEnabled === 'function' ? window.isDisplayLinksEnabled() : null;
    const container = document.getElementById('heroListingLinks');
    const pills = Array.from(document.querySelectorAll('#heroListingLinks .hero-portal-lnk')).map((el) => {
      const cs = getComputedStyle(el);
      const r = el.getBoundingClientRect();
      return {
        tag: el.tagName,
        portal: el.getAttribute('data-hero-portal') || '',
        text: (el.textContent || '').trim(),
        href: el.getAttribute('href') || '',
        display: cs.display,
        visibility: cs.visibility,
        width: Math.round(r.width),
        height: Math.round(r.height),
      };
    });
    const refCol = document.querySelector('#more .oe-ref-col');
    const srcsAnchors = document.querySelectorAll('#more .srcs a').length;
    return {
      displayLinksAttr,
      enabledFn,
      hasContainer: Boolean(container),
      pills,
      refColDisplay: refCol ? getComputedStyle(refCol).display : null,
      srcsAnchors,
    };
  });

  // Verify Task B localization (EN -> 中文 -> ES)
  const heroI18n = {};
  for (const lang of ['en', 'zh', 'es']) {
    await page.click(`#langSwitch button[data-lang="${lang}"]`);
    await page.waitForTimeout(30);
    heroI18n[lang] = await page.evaluate(() => {
      const oh = document.querySelector('#heroListingLinks [data-hero-portal="oh"]');
      return oh ? (oh.textContent || '').trim() : '';
    });
  }
  await page.click('#langSwitch button[data-lang="en"]');
  await page.waitForTimeout(30);

  // Verify Task A: Open Risk card + Condition details in DARK mode
  await page.evaluate(() => {
    window.OpenEstateWorkspace?.toggleQuestionCard?.('risk', true);
    const det = document.querySelector('#condition details');
    if (det) det.open = true;
  });
  await page.waitForTimeout(60);

  const condDark = await page.evaluate(() => {
    const panel = document.querySelector('#condition .cond-triage-panel');
    const photosTa = document.getElementById('condPhotosIn');
    const remarksTa = document.getElementById('condRemarksIn');
    const photosLbl = document.querySelector('label[for="condPhotosIn"]');
    const remarksLbl = document.querySelector('label[for="condRemarksIn"]');
    const countTxt = document.getElementById('condPhotosCount')?.textContent?.trim() || '';
    const prevCards = Array.from(document.querySelectorAll('#condPhotosPreview .cond-photo-card')).map((c) => {
      const img = c.querySelector('img.cond-photo-thumb');
      return {
        src: img?.getAttribute('src') || '',
        referrerPolicy: img?.getAttribute('referrerpolicy') || '',
        host: c.querySelector('.cond-photo-host')?.textContent?.trim() || '',
      };
    });
    const pCs = panel ? getComputedStyle(panel) : null;
    const tCs = photosTa ? getComputedStyle(photosTa) : null;
    const rCs = remarksTa ? getComputedStyle(remarksTa) : null;
    const pRect = photosTa ? photosTa.getBoundingClientRect() : null;
    const rRect = remarksTa ? remarksTa.getBoundingClientRect() : null;
    return {
      panelBg: pCs?.backgroundColor || '',
      taBg: tCs?.backgroundColor || '',
      taBorder: tCs?.borderTopColor || '',
      taColor: tCs?.color || '',
      remBorder: rCs?.borderTopColor || '',
      photosHeight: pRect ? Math.round(pRect.height) : 0,
      remarksHeight: rRect ? Math.round(rRect.height) : 0,
      hasPhotosLabelFor: Boolean(photosLbl),
      hasRemarksLabelFor: Boolean(remarksLbl),
      hasPlaceholder: Boolean(photosTa?.placeholder && remarksTa?.placeholder),
      prefilledValue: photosTa?.value || '',
      countTxt,
      prevCards,
    };
  });

  // Type multi-line URLs (including one invalid line & one http:// line) and verify preview + warning + language persistence + remove button
  await page.fill('#condPhotosIn', [
    'https://example.com/photo-kitchen.jpg',
    'http://example.com/legacy-bath.jpg',
    'not-a-valid-url',
  ].join('\n'));
  await page.waitForFunction(() => {
    const fbs = Array.from(document.querySelectorAll('#condPhotosPreview .cond-photo-fallback'));
    return fbs.length === 2 && fbs.every((el) => !el.hidden && getComputedStyle(el).display !== 'none');
  }, null, { timeout: 5000 });
  const afterInput = await page.evaluate(() => ({
    cardCount: document.querySelectorAll('#condPhotosPreview .cond-photo-card').length,
    fallbackVisibleCount: Array.from(document.querySelectorAll('#condPhotosPreview .cond-photo-fallback')).filter((el) => !el.hidden && getComputedStyle(el).display !== 'none').length,
    brokenImgsHidden: Array.from(document.querySelectorAll('#condPhotosPreview img.cond-photo-thumb')).every((img) => getComputedStyle(img).display === 'none'),
    warnText: document.querySelector('#condPhotosPreview .cond-photo-warn')?.textContent?.trim() || '',
    countText: document.getElementById('condPhotosCount')?.textContent?.trim() || '',
  }));

  // Switch to 中文 and back to EN: textarea content must persist!
  await page.click('#langSwitch button[data-lang="zh"]');
  await page.waitForTimeout(40);
  await page.evaluate(() => {
    const det = document.querySelector('#condition details');
    if (det) det.open = true;
  });
  const persistedZh = await page.evaluate(() => document.getElementById('condPhotosIn')?.value || '');
  await page.click('#langSwitch button[data-lang="en"]');
  await page.waitForTimeout(40);
  await page.evaluate(() => {
    const det = document.querySelector('#condition details');
    if (det) det.open = true;
  });

  // Remove the second preview card via × button
  await page.click('#condPhotosPreview .cond-photo-rm >> nth=1');
  await page.waitForTimeout(30);
  const afterRemove = await page.evaluate(() => ({
    value: document.getElementById('condPhotosIn')?.value || '',
    cardCount: document.querySelectorAll('#condPhotosPreview .cond-photo-card').length,
  }));

  // Submit real POST /api/condition-score with remarks & verify #condSummaryWrap updates in-place while textarea remains intact
  await page.fill('#condRemarksIn', 'Completely remodeled 2024 kitchen with quartz counters, new roof, new HVAC, and new copper plumbing.');
  await page.uncheck('#condUseVision');
  await page.click('#condRunBtn');
  try {
    await page.waitForFunction(() => {
      const out = document.getElementById('condLiveOut');
      const st = document.getElementById('condRunSt');
      return (out && out.textContent && out.textContent.includes('/100'))
        || (st && st.textContent && st.textContent.includes('Error:'));
    }, null, { timeout: 10000 });
  } catch (err) {
    const diag = await page.evaluate(() => ({
      st: document.getElementById('condRunSt')?.textContent,
      out: document.getElementById('condLiveOut')?.innerHTML,
      btnDisabled: document.getElementById('condRunBtn')?.disabled,
    }));
    console.error('COND_RUN_DIAG:', JSON.stringify({ diag, pageErrors }));
    throw err;
  }
  const afterScore = await page.evaluate(() => ({
    statusText: document.getElementById('condRunSt')?.textContent?.trim() || '',
    liveOutText: document.getElementById('condLiveOut')?.textContent?.trim() || '',
    summaryText: document.getElementById('condSummaryWrap')?.textContent?.trim() || '',
    photosStillIntact: document.getElementById('condPhotosIn')?.value || '',
  }));

  await darkCtx.close();

  // ---------------------------------------------------------------------------
  // 2. Light mode + Off-market report WITHOUT Open House + Mobile 390px overflow check
  // ---------------------------------------------------------------------------
  const lightCtx = await browser.newContext({
    viewport: { width: 1440, height: 900 },
    colorScheme: 'light',
  });
  const page2 = await lightCtx.newPage();
  page2.on('pageerror', (err) => pageErrors.push(String(err)));
  await page2.route('https://**/*', (route) => route.abort());

  await page2.goto(`${baseUrl}/r/${offSlug}/?display_link=0&density=full`, {
    waitUntil: 'domcontentloaded',
  });
  await page2.waitForSelector('#overview .ovh h1');
  await page2.evaluate(() => {
    window.OpenEstateWorkspace?.toggleQuestionCard?.('risk', true);
    const det = document.querySelector('#condition details');
    if (det) det.open = true;
  });
  await page2.waitForTimeout(40);

  const offHeroLight = await page2.evaluate(() => {
    const pills = Array.from(document.querySelectorAll('#heroListingLinks .hero-portal-lnk')).map((el) => ({
      portal: el.getAttribute('data-hero-portal') || '',
      href: el.getAttribute('href') || '',
      text: (el.textContent || '').trim(),
      visible: getComputedStyle(el).display !== 'none',
    }));
    const panel = document.querySelector('#condition .cond-triage-panel');
    const ta = document.getElementById('condPhotosIn');
    return {
      pills,
      panelBg: panel ? getComputedStyle(panel).backgroundColor : '',
      taBg: ta ? getComputedStyle(ta).backgroundColor : '',
      taBorder: ta ? getComputedStyle(ta).borderTopColor : '',
      taValue: ta?.value || '',
    };
  });

  // 2B. Array-shaped facts.portalLinks (as emitted by cloud/src/listings.rs)
  const portalArrSlug = process.env.PORTAL_ARR_SLUG;
  await page2.goto(`${baseUrl}/r/${portalArrSlug}/?display_link=0`, { waitUntil: 'domcontentloaded' });
  await page2.waitForSelector('#heroListingLinks');
  await page2.waitForTimeout(40);
  const portalArrHero = await page2.evaluate(() =>
    Array.from(document.querySelectorAll('#heroListingLinks a.hero-portal-lnk')).map((a) => ({
      portal: a.getAttribute('data-hero-portal') || '',
      href: a.getAttribute('href') || '',
    }))
  );

  // Mobile 390px overflow check + verify ?display_link=1 preserves direct hero portal hrefs
  await page2.setViewportSize({ width: 390, height: 844 });
  await page2.goto(`${baseUrl}/r/${activeSlug}/?display_link=1`, { waitUntil: 'domcontentloaded' });
  await page2.waitForSelector('#heroListingLinks');
  await page2.waitForTimeout(40);
  const mobileOverflow = await page2.evaluate(() => {
    const html = document.documentElement;
    const hrefs = Array.from(document.querySelectorAll('#heroListingLinks a.hero-portal-lnk')).map((a) => a.getAttribute('href') || '');
    return {
      horizOverflow: html.scrollWidth > window.innerWidth + 1,
      scrollWidth: html.scrollWidth,
      innerWidth: window.innerWidth,
      pillCount: document.querySelectorAll('#heroListingLinks .hero-portal-lnk').length,
      hrefs,
    };
  });

  await lightCtx.close();

  console.log('PHOTOS_HERO_JSON ' + JSON.stringify({
    pageErrors,
    heroDark,
    heroI18n,
    condDark,
    afterInput,
    persistedZh,
    afterRemove,
    afterScore,
    offHeroLight,
    portalArrHero,
    mobileOverflow,
  }));
} finally {
  await browser.close();
}
"#;

    std::fs::write(&script_path, script).expect("write verification script");

    let mut cmd = std::process::Command::new("node");
    cmd.arg(&script_path)
        .env("BASE_URL", &srv.base_url)
        .env("ACTIVE_SLUG", SLUG_WITH_OPEN_HOUSE)
        .env("OFF_SLUG", SLUG_NO_OPEN_HOUSE)
        .env("PORTAL_ARR_SLUG", SLUG_PORTAL_LINKS_ARRAY);
    if let Ok(p) = std::env::var("PLAYWRIGHT_MODULE_PATH") {
        cmd.env("PLAYWRIGHT_MODULE_PATH", p);
    }

    let out = cmd.output().expect("run node playwright script");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "Playwright photos/hero-links verification failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    if stdout.lines().any(|l| l.starts_with("SKIP ")) {
        eprintln!("Skipping Chromium assertions: {stdout}");
        return;
    }

    let line = stdout
        .lines()
        .find(|l| l.starts_with("PHOTOS_HERO_JSON "))
        .unwrap_or_else(|| panic!("Missing PHOTOS_HERO_JSON output:\n{stdout}\n{stderr}"));
    let res: Value = serde_json::from_str(&line["PHOTOS_HERO_JSON ".len()..]).unwrap();

    // 0. Zero runtime JS errors
    assert_eq!(res["pageErrors"], json!([]), "Expected zero page errors");

    // 1. Task B: Hero links ALWAYS visible even with ?display_link=0
    let hd = &res["heroDark"];
    assert_eq!(hd["displayLinksAttr"], json!("0"));
    assert_eq!(hd["enabledFn"], json!(false));
    assert_eq!(hd["hasContainer"], json!(true));
    assert_eq!(
        hd["srcsAnchors"],
        json!(0),
        "Reference source links must remain suppressed when display_link=0"
    );
    if !hd["refColDisplay"].is_null() {
        assert_eq!(hd["refColDisplay"], json!("none"));
    }

    let pills = hd["pills"].as_array().expect("hero pills array");
    assert_eq!(
        pills.len(),
        3,
        "Active listing with open house must display Redfin, Zillow, and Open House pills: {pills:?}"
    );
    let rf = pills.iter().find(|p| p["portal"] == "rf").expect("Redfin pill");
    assert_eq!(
        rf["href"],
        json!("https://www.redfin.com/CA/Campbell/243-E-Synthgrove-Ave-95008/unit-4/home/990001")
    );
    assert!(rf["width"].as_i64().unwrap_or(0) > 40 && rf["height"].as_i64().unwrap_or(0) >= 20);

    let zl = pills.iter().find(|p| p["portal"] == "zl").expect("Zillow pill");
    assert_eq!(
        zl["href"],
        json!("https://www.zillow.com/homes/243-E-Synthgrove-Ave-4-Campbell-CA-95008_rb/")
    );
    assert!(zl["width"].as_i64().unwrap_or(0) > 40 && zl["height"].as_i64().unwrap_or(0) >= 20);

    let oh = pills
        .iter()
        .find(|p| p["portal"] == "oh")
        .expect("Open House pill");
    assert_eq!(oh["tag"], json!("A"));
    let oh_txt = oh["text"].as_str().unwrap_or("");
    assert!(
        oh_txt.contains("Nov 22, 1:00 PM–4:00 PM") && !oh_txt.contains("November-22-2026"),
        "Open House pill must render formatted scheduleText from build_open_house_value (not raw CSV timestamps): {oh:?}"
    );
    assert_eq!(
        oh["href"],
        json!("https://www.redfin.com/CA/Campbell/243-E-Synthgrove-Ave-95008/unit-4/home/990001")
    );

    // Task B i18n: EN / 中文 / ES Open House label
    assert!(res["heroI18n"]["en"]
        .as_str()
        .unwrap_or("")
        .contains("Open House"));
    assert!(res["heroI18n"]["zh"]
        .as_str()
        .unwrap_or("")
        .contains("开放日"));
    assert!(res["heroI18n"]["es"]
        .as_str()
        .unwrap_or("")
        .contains("Casa abierta"));

    // Task B negative case: Off-market report without Open House must NOT fabricate an Open House pill,
    // and must use direct zillowUrl + non-fabricated Redfin search URL.
    let off_pills = res["offHeroLight"]["pills"]
        .as_array()
        .expect("off-market hero pills");
    assert_eq!(
        off_pills.len(),
        2,
        "Off-market listing without openHouse must show only Redfin + Zillow (no fabricated Open House): {off_pills:?}"
    );
    let off_zl = off_pills
        .iter()
        .find(|p| p["portal"] == "zl")
        .expect("off-market Zillow pill");
    assert_eq!(
        off_zl["href"],
        json!("https://www.zillow.com/homedetails/712-Synthridge-Way-Sunnyvale-CA-94087/19560001_zpid/")
    );
    let off_rf = off_pills
        .iter()
        .find(|p| p["portal"] == "rf")
        .expect("off-market Redfin pill");
    assert!(
        off_rf["href"]
            .as_str()
            .unwrap_or("")
            .starts_with("https://www.redfin.com/search?q="),
        "Without direct Redfin ID, must link to Redfin search (never fabricated /home/<id>): {off_rf:?}"
    );

    // 2. Task A: Dark mode textarea contrast/visibility, labels, placeholders, prefill, preview, persistence, live score
    let cd = &res["condDark"];
    assert_ne!(
        cd["panelBg"], cd["taBg"],
        "Dark mode textarea background must be distinct from panel background: {cd:?}"
    );
    assert_ne!(
        cd["taBg"], cd["taBorder"],
        "Dark mode textarea border must be distinct from textarea background: {cd:?}"
    );
    assert_eq!(cd["hasPhotosLabelFor"], json!(true));
    assert_eq!(cd["hasRemarksLabelFor"], json!(true));
    assert_eq!(cd["hasPlaceholder"], json!(true));
    assert!(
        (cd["photosHeight"].as_i64().unwrap_or(0) - cd["remarksHeight"].as_i64().unwrap_or(0))
            .abs()
            <= 2,
        "Photo URLs and remarks textareas must align in height: {cd:?}"
    );
    assert!(
        cd["prefilledValue"]
            .as_str()
            .unwrap_or("")
            .contains("SYNTHMLS973_0.jpg")
            && cd["prefilledValue"]
                .as_str()
                .unwrap_or("")
                .contains("SYNTHMLS973_1.jpg"),
        "Photo URLs textarea must pre-fill known listing photos: {cd:?}"
    );
    let prev_cards = cd["prevCards"].as_array().expect("preview cards");
    assert_eq!(prev_cards.len(), 2);
    assert_eq!(prev_cards[0]["referrerPolicy"], json!("no-referrer"));

    // Multi-line validation warnings + graceful broken-hotlink fallback card
    assert_eq!(res["afterInput"]["cardCount"], json!(2));
    assert_eq!(
        res["afterInput"]["fallbackVisibleCount"],
        json!(2),
        "Blocked/unreachable image URLs must display clean fallback cards instead of broken img icons: {:?}",
        res["afterInput"]
    );
    assert_eq!(
        res["afterInput"]["brokenImgsHidden"],
        json!(true),
        "Failed preview <img> elements must be hidden via display:none when fallback is shown"
    );
    assert!(
        res["afterInput"]["warnText"]
            .as_str()
            .unwrap_or("")
            .contains("1 line(s) ignored")
            && res["afterInput"]["warnText"]
                .as_str()
                .unwrap_or("")
                .contains("https://"),
        "Expected invalid-line and non-HTTPS warnings: {:?}",
        res["afterInput"]
    );

    // Language switch preserves user-entered photo URLs
    assert!(
        res["persistedZh"]
            .as_str()
            .unwrap_or("")
            .contains("https://example.com/photo-kitchen.jpg"),
        "Switching language must not wipe user-entered photo URLs"
    );

    // Remove button strips exact URL line
    assert_eq!(res["afterRemove"]["cardCount"], json!(1));
    assert!(!res["afterRemove"]["value"]
        .as_str()
        .unwrap_or("")
        .contains("legacy-bath.jpg"));

    // Real POST /api/condition-score updates summary tiles in-place without wiping textarea
    assert!(
        res["afterScore"]["statusText"]
            .as_str()
            .unwrap_or("")
            .contains("Updated"),
        "Expected Updated status from /api/condition-score, got: {:?}",
        res["afterScore"]
    );
    assert!(res["afterScore"]["summaryText"]
        .as_str()
        .unwrap_or("")
        .contains("/100"));
    assert!(res["afterScore"]["photosStillIntact"]
        .as_str()
        .unwrap_or("")
        .contains("photo-kitchen.jpg"));

    // Light mode contrast check too
    assert_ne!(
        res["offHeroLight"]["panelBg"],
        res["offHeroLight"]["taBg"],
        "Light mode textarea surface should contrast against panel background"
    );

    // Task B array-shaped facts.portalLinks (cloud/src/listings.rs contract)
    let arr_pills = res["portalArrHero"]
        .as_array()
        .expect("portalArrHero array");
    let arr_rf = arr_pills
        .iter()
        .find(|p| p["portal"] == "rf")
        .expect("portalLinks array Redfin pill");
    assert_eq!(
        arr_rf["href"],
        json!("https://www.redfin.com/CA/Cupertino/850-Synthcedar-Dr-95014/home/12345678")
    );
    let arr_zl = arr_pills
        .iter()
        .find(|p| p["portal"] == "zl")
        .expect("portalLinks array Zillow pill");
    assert_eq!(
        arr_zl["href"],
        json!("https://www.zillow.com/homedetails/850-Synthcedar-Dr-Cupertino-CA-95014/19881234_zpid/")
    );

    // Mobile 390px zero horizontal overflow
    assert_eq!(
        res["mobileOverflow"]["horizOverflow"],
        json!(false),
        "Mobile 390px must have zero horizontal overflow with hero portal links: {:?}",
        res["mobileOverflow"]
    );
    assert_eq!(res["mobileOverflow"]["pillCount"], json!(3));
    let dl1_hrefs = res["mobileOverflow"]["hrefs"]
        .as_array()
        .expect("display_link=1 hero hrefs");
    assert!(
        dl1_hrefs
            .iter()
            .all(|h| h.as_str().unwrap_or("").starts_with("https://")),
        "Even under ?display_link=1, hero portal links must stay direct https:// URLs: {dl1_hrefs:?}"
    );
}
