/* Open Estate Drinking Water Origin, Supply Chain, Watershed & Principal Aquifer Widget.
 *
 * Standalone self-contained enhancer for `<section id="risk" class="sec">` (Climate & seismic):
 * 1. Renders `#oeWaterOriginPanel` showing concrete sourced drinking-water origin:
 *    - Primary drinking-water source classification (US EPA SDWIS)
 *    - Retail public water system supplier, PWSID, governance & service scale
 *    - Active direct source facilities (surface intakes, reservoirs, wells, springs, wholesale turnouts)
 *    - 1-hop traced upstream wholesale suppliers & their named reservoirs/rivers/aqueducts
 *    - Local USGS Watershed Boundary Dataset hierarchy (HUC-12 / HUC-8 / HUC-6)
 *    - Underlying USGS Ground Water Atlas Principal Aquifer
 * 2. Registers an optional off-by-default `USGS Watersheds (HUC-12)` map overlay chip on `#hzChips`.
 * 3. Strictly enforces data honesty: ONLY displays concrete sourced data and explicitly renders
 *    `Unknown` whenever public water-system, source-type, watershed, or aquifer provenance is absent.
 * 4. Uses report CSS custom properties, EN/中文/ES i18n, and `OpenEstateCore.isDisplayLinksEnabled()` gating.
 */
(function () {
  'use strict';
  if (typeof window === 'undefined' || typeof document === 'undefined') return;
  if (window.__OPEN_ESTATE_WATER_ORIGIN_INIT__) return;
  window.__OPEN_ESTATE_WATER_ORIGIN_INIT__ = true;

  var PANEL_ID = 'oeWaterOriginPanel';
  var STYLE_ID = 'oeWaterOriginCss';
  var CHIP_KEY = 'usgs-wbd-huc12';

  var st = {
    chipOn: false,
    activeLayer: null,
    boundMapInstance: null,
    rendering: false,
    riskObserver: null
  };

  function isNum(x) {
    return typeof x === 'number' && isFinite(x);
  }

  function curLang() {
    try {
      if (window.OpenEstateCore && typeof window.OpenEstateCore.langCode === 'function') {
        return window.OpenEstateCore.langCode();
      }
    } catch (e) {}
    try {
      if (typeof LANG === 'string' && LANG) {
        return LANG === 'zh' ? 'zh' : LANG === 'es' ? 'es' : 'en';
      }
    } catch (e2) {}
    var l = String((document.documentElement && document.documentElement.lang) || 'en').toLowerCase();
    return l.indexOf('zh') === 0 ? 'zh' : l.indexOf('es') === 0 ? 'es' : 'en';
  }

  function P(en, zh, es) {
    var l = curLang();
    return l === 'zh' ? (zh || en) : l === 'es' ? (es || en) : en;
  }

  function escH(s) {
    try {
      if (typeof esc === 'function') return esc(s);
    } catch (e) {}
    if (window.OpenEstateCore && typeof window.OpenEstateCore.esc === 'function') {
      return window.OpenEstateCore.esc(s);
    }
    return String(s == null ? '' : s).replace(/[&<>"']/g, function (c) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
    });
  }

  function fmtInt(n) {
    if (!isNum(n)) return '';
    try {
      return Math.round(n).toLocaleString(curLang() === 'zh' ? 'zh-CN' : curLang() === 'es' ? 'es-US' : 'en-US');
    } catch (e) {
      return String(Math.round(n));
    }
  }

  function getReport() {
    try {
      if (typeof R !== 'undefined' && R && typeof R === 'object') return R;
    } catch (e) {}
    if (window.OpenEstateCore && typeof window.OpenEstateCore.getRep === 'function') {
      return window.OpenEstateCore.getRep();
    }
    try {
      var el = document.getElementById('report-data');
      var txt = el && el.textContent;
      return txt ? JSON.parse(txt) : null;
    } catch (e2) {
      return null;
    }
  }

  function getWaterOriginData(rep) {
    try {
      if (typeof D === 'function') {
        var hz = D('hazards');
        if (hz && hz.waterOrigin && typeof hz.waterOrigin === 'object') return hz.waterOrigin;
      }
    } catch (e) {}
    if (window.OpenEstateCore && typeof window.OpenEstateCore.mod === 'function') {
      var m = window.OpenEstateCore.mod(rep, 'hazards');
      if (m && m.waterOrigin && typeof m.waterOrigin === 'object') return m.waterOrigin;
    }
    var hzMod = rep && rep.modules && rep.modules.hazards && rep.modules.hazards.data;
    if (hzMod && hzMod.waterOrigin && typeof hzMod.waterOrigin === 'object') return hzMod.waterOrigin;
    if (rep && rep.hazards && rep.hazards.waterOrigin && typeof rep.hazards.waterOrigin === 'object') {
      return rep.hazards.waterOrigin;
    }
    if (rep && rep.waterOrigin && typeof rep.waterOrigin === 'object') return rep.waterOrigin;
    var woMod = rep && rep.modules && rep.modules.waterOrigin && rep.modules.waterOrigin.data;
    if (woMod && typeof woMod === 'object') return woMod;
    return null;
  }

  function areRefLinksVisible() {
    try {
      if (window.OpenEstateCore && typeof window.OpenEstateCore.isDisplayLinksEnabled === 'function') {
        return Boolean(window.OpenEstateCore.isDisplayLinksEnabled());
      }
      if (typeof window.isDisplayLinksEnabled === 'function') {
        return Boolean(window.isDisplayLinksEnabled());
      }
      if (document.documentElement && document.documentElement.dataset) {
        if (document.documentElement.dataset.displayLinks === '1') return true;
        if (document.documentElement.dataset.displayLinks === '0') return false;
      }
      if (typeof document.cookie === 'string' && document.cookie) {
        return /(?:^|;\s*)display_link=1(?:;|$)/.test(document.cookie);
      }
    } catch (e) {}
    return false;
  }

  function renderRefLink(url, name, label, extId) {
    if (!areRefLinksVisible() || !url) return '';
    try {
      if (typeof factSourceLink === 'function') {
        return factSourceLink(
          { url: url, name: name, extensionId: extId || 'water_origin' },
          label || '↗',
          name,
          { section: 'risk', dataId: extId || 'water_origin' }
        );
      }
    } catch (e) {}
    var href = url;
    try {
      if (typeof window.toReferenceRedirectUrl === 'function') {
        href = window.toReferenceRedirectUrl(url, {
          dataId: extId || 'water_origin',
          section: 'risk',
          name: name
        }) || url;
      }
    } catch (e2) {}
    return '<a class="src-lnk" href="' + escH(href) + '" data-direct-url="' + escH(url) +
      '" target="_blank" rel="noopener noreferrer" title="' + escH(name || '') + '">' +
      escH(label || '↗') + '</a>';
  }

  function translateSourceLabel(raw) {
    if (!raw || raw === 'Unknown') {
      return P('Unknown', '未知', 'Desconocido');
    }
    var low = String(raw).toLowerCase();
    if (low === 'surface water') return P('Surface Water', '地表水', 'Agua superficial');
    if (low === 'purchased surface water') return P('Purchased Surface Water', '外购地表水', 'Agua superficial comprada');
    if (low === 'groundwater') return P('Groundwater', '地下水', 'Agua subterránea');
    if (low === 'purchased groundwater') return P('Purchased Groundwater', '外购地下水', 'Agua subterránea comprada');
    if (low.indexOf('purchased') >= 0 && low.indexOf('direct influence') >= 0) {
      return P('Purchased GUDI', '外购地表影响地下水 (GUDI)', 'GUDI comprada');
    }
    if (low.indexOf('direct influence') >= 0) {
      return P('Groundwater Under Surface Influence (GUDI)', '受地表水直接影响的地下水 (GUDI)', 'Agua subterránea bajo influencia superficial (GUDI)');
    }
    return String(raw);
  }

  function translateAvail(raw) {
    if (!raw) return '';
    var low = String(raw).toLowerCase();
    if (low.indexOf('permanent') >= 0) return P('Permanent', '常年主力', 'Permanente');
    if (low.indexOf('seasonal') >= 0) return P('Seasonal', '季节性', 'Estacional');
    if (low.indexOf('emergency') >= 0 || low.indexOf('standby') >= 0) return P('Emergency / Standby', '应急 / 备用', 'Emergencia / Reserva');
    if (low.indexOf('interim') >= 0) return P('Interim', '临时', 'Provisional');
    return String(raw);
  }

  function injectCss() {
    if (document.getElementById(STYLE_ID)) return;
    var css = [
      '#' + PANEL_ID + '{container-type:inline-size;margin:14px 0 12px}',
      '#riskWaterOriginMount #' + PANEL_ID + '{margin:0}',
      '#riskWaterOriginMount #' + PANEL_ID + ' .wo-card{background:var(--surface);border:1px solid var(--line);border-radius:12px;padding:12px 13px}',
      '#' + PANEL_ID + ' .wo-card{container-type:inline-size;background:var(--surface-2,var(--soft));border:1px solid var(--line);border-radius:14px;padding:13px 15px;min-width:0}',
      '#' + PANEL_ID + ' .wo-hdr{display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;margin-bottom:10px}',
      '#' + PANEL_ID + ' .wo-title{font-size:13.8px;font-weight:800;color:var(--ink);display:inline-flex;align-items:center;gap:6px;text-wrap:balance}',
      '#' + PANEL_ID + ' .wo-sub{font-size:11.5px;color:var(--muted);font-weight:600;display:inline-flex;align-items:center;gap:6px;flex-wrap:wrap}',
      '#' + PANEL_ID + ' .wo-kpis{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:8px;margin-bottom:10px}',
      '@media(max-width:960px){#' + PANEL_ID + ' .wo-kpis{grid-template-columns:repeat(2,minmax(0,1fr))}}',
      '@media(max-width:520px){#' + PANEL_ID + ' .wo-kpis{grid-template-columns:1fr}}',
      '#' + PANEL_ID + ' .wo-kpi{background:var(--surface);border:1px solid var(--line);border-radius:11px;padding:9px 11px;min-width:0;display:flex;flex-direction:column;gap:3px}',
      '#' + PANEL_ID + ' .wo-kpi .wk{font-size:10.8px;font-weight:700;color:var(--muted);text-transform:uppercase;letter-spacing:.35px;display:flex;align-items:center;justify-content:space-between;gap:4px}',
      '#' + PANEL_ID + ' .wo-kpi .wv{font-size:14.8px;font-weight:800;color:var(--ink);line-height:1.25;word-break:break-word}',
      '#' + PANEL_ID + ' .wo-kpi .wv.is-unk{color:var(--muted)}',
      '#' + PANEL_ID + ' .wo-kpi .wd{font-size:11.4px;color:var(--ink2);line-height:1.38;word-break:break-word;text-wrap:pretty}',
      '#' + PANEL_ID + ' .wo-detail-grid{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:10px;margin-top:8px}',
      '@media(max-width:820px){#' + PANEL_ID + ' .wo-detail-grid{grid-template-columns:1fr}}',
      '#' + PANEL_ID + ' .wo-box{background:var(--surface);border:1px solid var(--line);border-radius:11px;padding:10px 12px;min-width:0}',
      '#' + PANEL_ID + ' .wo-box-title{font-size:12px;font-weight:800;color:var(--ink);margin-bottom:6px;display:flex;align-items:center;justify-content:space-between;gap:6px;flex-wrap:wrap;text-wrap:balance}',
      '#' + PANEL_ID + ' .wo-pills{display:flex;flex-wrap:wrap;gap:5px;margin-bottom:7px}',
      '#' + PANEL_ID + ' .wo-pill{display:inline-flex;align-items:center;gap:4px;font-size:11.2px;font-weight:600;padding:3px 8px;border-radius:999px;background:var(--surface-2,var(--soft));border:1px solid var(--line);color:var(--ink2)}',
      '#' + PANEL_ID + ' .wo-src-list{list-style:none;margin:0;padding:0;display:flex;flex-direction:column;gap:4px}',
      '#' + PANEL_ID + ' .wo-src-list li{font-size:11.8px;color:var(--ink);display:flex;align-items:baseline;justify-content:space-between;gap:8px;padding:4px 0;border-bottom:1px dashed var(--line)}',
      '#' + PANEL_ID + ' .wo-src-list li:last-child{border-bottom:none;padding-bottom:0}',
      '#' + PANEL_ID + ' .wo-src-meta{font-size:11px;color:var(--muted);white-space:nowrap;flex-shrink:0}',
      '#' + PANEL_ID + ' .wo-wh-block{padding:6px 0;border-bottom:1px dashed var(--line)}',
      '#' + PANEL_ID + ' .wo-wh-block:last-child{border-bottom:none;padding-bottom:0}',
      '#' + PANEL_ID + ' .wo-wh-name{font-size:12.2px;font-weight:800;color:var(--ink);display:flex;align-items:center;gap:6px;flex-wrap:wrap;text-wrap:balance}',
      '#' + PANEL_ID + ' .wo-wh-meta{font-size:11.2px;color:var(--muted);margin:2px 0 5px}',
      '#' + PANEL_ID + ' .wo-tags{display:flex;flex-wrap:wrap;gap:5px;margin-top:4px}',
      '#' + PANEL_ID + ' .wo-tag{font-size:11px;font-weight:600;padding:2px 7px;border-radius:7px;background:var(--surface-2,var(--soft));border:1px solid var(--line);color:var(--ink2)}',
      '#' + PANEL_ID + ' .wo-callout{margin-top:9px;padding:8px 11px;border-radius:10px;background:var(--callz-bg);border:1px solid var(--callz-bd);color:var(--callz-fg);font-size:11.8px;line-height:1.45;text-wrap:pretty}',
      '#' + PANEL_ID + ' .wo-callout b{color:var(--ink);font-weight:700}',
      '#hzChips .oe-wo-chip{cursor:pointer;user-select:none}',
      '#hzChips .oe-wo-chip:focus-visible,#' + PANEL_ID + ' a.src-lnk:focus-visible{outline:2px solid var(--brand);outline-offset:2px}',
      '@container (max-width:780px){#' + PANEL_ID + ' .wo-kpis{grid-template-columns:repeat(2,minmax(0,1fr))}#' + PANEL_ID + ' .wo-detail-grid{grid-template-columns:1fr}}',
      '@container (max-width:440px){#' + PANEL_ID + ' .wo-kpis{grid-template-columns:1fr}}',
      '@media (prefers-reduced-motion:reduce){#hzChips .oe-wo-chip,#' + PANEL_ID + ' .wo-card,#' + PANEL_ID + ' .wo-kpi{transition:none}}',
      '@media (forced-colors:active){#' + PANEL_ID + ' .wo-card,#' + PANEL_ID + ' .wo-kpi,#' + PANEL_ID + ' .wo-box,#' + PANEL_ID + ' .wo-pill,#' + PANEL_ID + ' .wo-tag,#' + PANEL_ID + ' .wo-callout{border-color:CanvasText}#hzChips .oe-wo-chip.on{background:Highlight;color:HighlightText;border-color:Highlight}#hzChips .oe-wo-chip:focus-visible,#' + PANEL_ID + ' a.src-lnk:focus-visible{outline:2px solid Highlight;outline-offset:2px}}'
    ].join('\n');
    var style = document.createElement('style');
    style.id = STYLE_ID;
    style.textContent = css;
    (document.head || document.documentElement).appendChild(style);
  }

  function renderWaterOriginHtml(wo) {
    var unk = P('Unknown', '未知', 'Desconocido');
    var hasObj = Boolean(wo && typeof wo === 'object');
    var originStatus = hasObj ? String(wo.originStatus || 'unknown') : 'unknown';
    var supplierStatus = hasObj ? String(wo.supplierStatus || 'lookup_unavailable') : 'lookup_unavailable';
    var sup = hasObj && wo.supplier && typeof wo.supplier === 'object' ? wo.supplier : null;
    var ds = hasObj && wo.directSources && typeof wo.directSources === 'object' ? wo.directSources : null;
    var ws = hasObj && wo.watershed && typeof wo.watershed === 'object' ? wo.watershed : null;
    var aq = hasObj && wo.aquifer && typeof wo.aquifer === 'object' ? wo.aquifer : null;
    var ups = hasObj && Array.isArray(wo.upstreamWholesalers) ? wo.upstreamWholesalers : [];

    var statusPillCls = originStatus === 'verified' ? 'good' : originStatus === 'partial' ? 'watch' : 'mute';
    var statusPillText = originStatus === 'verified'
      ? P('EPA SDWIS · USGS Verified', 'EPA SDWIS · USGS 官方核实', 'Verificado EPA SDWIS · USGS')
      : originStatus === 'partial'
        ? P('Partial Public Record · Verify Locally', '部分公开数据 · 建议本地核实', 'Registro parcial · Verificar')
        : P('Origin Unknown · Verify Locally', '水源未知 · 请核实披露书', 'Origen desconocido · Verificar');

    // KPI 1: Primary water source
    var rawPrimary = hasObj && wo.primarySourceLabel ? String(wo.primarySourceLabel) : 'Unknown';
    var isPrimaryUnknown = !rawPrimary || rawPrimary === 'Unknown';
    var primaryDisplay = translateSourceLabel(rawPrimary);
    if (!isPrimaryUnknown && wo.primarySourceCode) {
      primaryDisplay += ' (' + String(wo.primarySourceCode) + ')';
    }
    var primaryDetail = '';
    if (!isPrimaryUnknown && wo.sourceMixSummary) {
      primaryDetail = String(wo.sourceMixSummary);
    } else if (!isPrimaryUnknown) {
      primaryDetail = P('Official EPA SDWIS primary water classification.', 'EPA SDWIS 官方主要水源分类。', 'Clasificación oficial de fuente EPA SDWIS.');
    } else if (supplierStatus === 'no_public_boundary') {
      primaryDetail = P(
        'No mapped public water-system boundary (possible private well or unmapped small system).',
        '无已测绘公共供水区边界（可能为私家井或小型未入库系统）。',
        'Sin límite público mapeado (posible pozo privado o sistema pequeño).'
      );
    } else if (supplierStatus === 'wholesale_only') {
      primaryDetail = P(
        'Only a wholesale district boundary overlaps; retail supplier unmapped.',
        '仅匹配到批发水务区边界，零售供水商未测绘。',
        'Solo distrito mayorista mapeado; proveedor minorista sin mapa.'
      );
    } else {
      primaryDetail = P(
        'Concrete EPA SDWIS source record unavailable; confirm via seller disclosure or CCR.',
        '暂无 EPA SDWIS 实测水源记录，请向卖家或水务局核实年度水质报告。',
        'Sin registro concreto EPA SDWIS; confirmar con vendedor o informe CCR.'
      );
    }

    // KPI 2: Retail supplier
    var supName = sup && sup.name ? String(sup.name) : unk;
    var supIsUnk = !sup || !sup.name;
    var supDetailParts = [];
    if (sup && sup.pwsid) supDetailParts.push('PWSID ' + String(sup.pwsid));
    if (sup && sup.ownerType) supDetailParts.push(String(sup.ownerType));
    if (sup && isNum(sup.populationServed) && sup.populationServed > 0) {
      supDetailParts.push(P(
        '~' + fmtInt(sup.populationServed) + ' served',
        '服务约 ' + fmtInt(sup.populationServed) + ' 人',
        '~' + fmtInt(sup.populationServed) + ' hab.'
      ));
    }
    var supDetail = supDetailParts.length
      ? supDetailParts.join(' · ')
      : P('No concrete retail supplier matched in EPA SDWIS.', 'EPA SDWIS 边界中未匹配零售供水商。', 'Sin proveedor minorista confirmado en EPA SDWIS.');
    var supRefLink = sup && sup.echoUrl
      ? renderRefLink(sup.echoUrl, 'US EPA ECHO SDWIS (' + (sup.pwsid || sup.name) + ')', 'SDWIS ↗', 'water_origin')
      : '';

    // KPI 3: Watershed (USGS WBD)
    var wsName = ws && (ws.subwatershedName || ws.subbasinName || ws.basinName)
      ? String(ws.subwatershedName || ws.subbasinName || ws.basinName)
      : unk;
    var wsIsUnk = !(ws && (ws.subwatershedName || ws.subbasinName || ws.basinName));
    var wsDetailParts = [];
    if (ws && ws.huc12) wsDetailParts.push('HUC-12 ' + String(ws.huc12));
    if (ws && ws.subbasinName && ws.subbasinName !== wsName) {
      wsDetailParts.push(String(ws.subbasinName) + ' ' + P('Subbasin', '子流域', 'Subcuenca'));
    }
    if (ws && ws.basinName && ws.basinName !== wsName) {
      wsDetailParts.push(String(ws.basinName) + ' ' + P('Basin', '流域', 'Cuenca'));
    }
    var wsDetail = wsDetailParts.length
      ? wsDetailParts.join(' · ')
      : P('USGS Watershed Boundary Dataset unavailable.', '暂无 USGS 流域边界数据。', 'Datos de cuenca USGS WBD no disponibles.');
    var wsRefLink = ws && ws.howIsMyWaterwayUrl
      ? renderRefLink(ws.howIsMyWaterwayUrl, "US EPA How's My Waterway (" + (ws.huc12 || '') + ')', 'WBD ↗', 'water_origin')
      : '';

    // KPI 4: Principal Aquifer (USGS)
    var aqMapped = Boolean(aq && aq.mapped && aq.name);
    var aqName = aqMapped ? String(aq.name) : unk;
    var aqDetail = aqMapped
      ? (aq.rockType ? String(aq.rockType) : P('Mapped USGS Principal Aquifer', 'USGS 官方主要含水层', 'Acuífero principal USGS mapeado'))
      : (aq && aq.checked
        ? P('Outside mapped USGS principal aquifers (local hydrogeology unmapped).', '不在 USGS 测绘主要含水层内（本地水文地质未收录）。', 'Fuera de los acuíferos principales mapeados por USGS.')
        : P('USGS Principal Aquifer lookup unavailable.', '暂无 USGS 含水层数据。', 'Consulta de acuífero USGS no disponible.'));

    // Detail Box 1: Active Direct Sources (EPA SDWIS facilities)
    var directHtml = '';
    if (ds && isNum(ds.totalActiveSources) && ds.totalActiveSources > 0) {
      var countPills = [];
      var swIntakes = Number(ds.surfaceIntakesCount || 0);
      var reservoirs = Number(ds.reservoirsCount || 0);
      var wells = Number(ds.wellsCount || 0);
      var permWells = Number(ds.permanentWellsCount || 0);
      var standbyWells = Number(ds.standbyWellsCount || 0);
      var springs = Number(ds.springsCount || 0);
      var whConns = Number(ds.wholesaleConnectionsCount || 0);
      var permWhConns = Number(ds.permanentWholesaleConnectionsCount || 0);

      if (swIntakes > 0) {
        countPills.push(P(
          swIntakes + ' surface intake' + (swIntakes === 1 ? '' : 's'),
          swIntakes + ' 处地表取水口',
          swIntakes + ' toma' + (swIntakes === 1 ? '' : 's') + ' superficial' + (swIntakes === 1 ? '' : 'es')
        ));
      }
      if (reservoirs > 0) {
        countPills.push(P(
          reservoirs + ' reservoir' + (reservoirs === 1 ? '' : 's'),
          reservoirs + ' 座水库',
          reservoirs + ' embalse' + (reservoirs === 1 ? '' : 's')
        ));
      }
      if (wells > 0) {
        var wellMeta = permWells > 0 && standbyWells > 0
          ? ' (' + permWells + ' ' + P('active', '常年', 'activos') + ', ' + standbyWells + ' ' + P('standby', '备用', 'reserva') + ')'
          : permWells > 0
            ? ' (' + permWells + ' ' + P('permanent', '常年', 'permanentes') + ')'
            : '';
        countPills.push(P(
          wells + ' groundwater well' + (wells === 1 ? '' : 's') + wellMeta,
          wells + ' 口地下水井' + wellMeta,
          wells + ' pozo' + (wells === 1 ? '' : 's') + ' subterráneo' + (wells === 1 ? '' : 's') + wellMeta
        ));
      }
      if (springs > 0) {
        countPills.push(P(springs + ' spring' + (springs === 1 ? '' : 's'), springs + ' 处天然泉源', springs + ' manantial' + (springs === 1 ? '' : 'es')));
      }
      if (whConns > 0) {
        var whMeta = permWhConns > 0 ? ' (' + permWhConns + ' ' + P('permanent', '常年', 'permanentes') + ')' : '';
        countPills.push(P(
          whConns + ' wholesale turnout' + (whConns === 1 ? '' : 's') + whMeta,
          whConns + ' 处批发输水接口' + whMeta,
          whConns + ' conexión' + (whConns === 1 ? '' : 'es') + ' mayorista' + (whConns === 1 ? '' : 's') + whMeta
        ));
      }

      var namedSurf = Array.isArray(ds.namedSurfaceSources) ? ds.namedSurfaceSources : [];
      var sampleWells = Array.isArray(ds.sampleWellNames) ? ds.sampleWellNames : [];

      var surfListHtml = '';
      if (namedSurf.length) {
        surfListHtml = '<ul class="wo-src-list">' + namedSurf.slice(0, 8).map(function (s) {
          var metaParts = [];
          if (s.facilityType) metaParts.push(String(s.facilityType));
          if (s.availability) metaParts.push(translateAvail(s.availability));
          if (s.filtration) metaParts.push(String(s.filtration));
          return '<li><span><b>' + escH(s.name) + '</b></span><span class="wo-src-meta">' + escH(metaParts.join(' · ')) + '</span></li>';
        }).join('') + '</ul>';
      } else if (sampleWells.length) {
        surfListHtml = '<div class="wo-tags">' + sampleWells.slice(0, 6).map(function (w) {
          return '<span class="wo-tag">' + escH(w) + '</span>';
        }).join('') + '</div>';
      }

      directHtml = '<div class="wo-box">' +
        '<div class="wo-box-title"><span>' + escH(P('Direct System Sources (EPA SDWIS)', '供水系统直属水源设施 (EPA SDWIS)', 'Fuentes directas del sistema (EPA SDWIS)')) + '</span>' +
        '<span class="wo-src-meta">' + escH(String(ds.totalActiveSources)) + ' ' + escH(P('active', '项活跃', 'activas')) + '</span></div>' +
        (countPills.length ? '<div class="wo-pills">' + countPills.map(function (t) { return '<span class="wo-pill">' + escH(t) + '</span>'; }).join('') + '</div>' : '') +
        surfListHtml +
        '</div>';
    }

    // Detail Box 2: Upstream Wholesale Suppliers & Traced Reservoirs / Aqueducts
    var upstreamHtml = '';
    var emergConns = (ds && Array.isArray(ds.wholesaleConnections) ? ds.wholesaleConnections : []).filter(function (c) {
      return c && c.availabilityCode !== 'P' && c.availabilityCode !== 'S';
    });
    if (ups.length || emergConns.length) {
      var blocksHtml = ups.map(function (u) {
        var uName = u && u.name ? String(u.name) : unk;
        var uLink = u && u.echoUrl
          ? renderRefLink(u.echoUrl, 'US EPA ECHO SDWIS (' + (u.pwsid || uName) + ')', 'SDWIS ↗', 'water_origin')
          : '';
        var uMeta = [];
        if (u && u.pwsid) uMeta.push(String(u.pwsid));
        if (u && u.relationship) uMeta.push(String(u.relationship));
        if (u && u.primarySourceLabel) uMeta.push(translateSourceLabel(u.primarySourceLabel));
        var uSources = u && Array.isArray(u.namedSources) ? u.namedSources : [];
        var uSec = u && Array.isArray(u.secondaryWholesalers) ? u.secondaryWholesalers : [];
        var tagsHtml = '';
        if (uSources.length) {
          tagsHtml = '<div class="wo-tags">' + uSources.slice(0, 8).map(function (src) {
            return '<span class="wo-tag" title="' + escH((src.facilityType || '') + (src.availability ? ' · ' + src.availability : '')) + '">' + escH(src.name) + '</span>';
          }).join('') + '</div>';
        }
        var secHtml = '';
        if (uSec.length) {
          secHtml = '<div class="wo-wh-meta" style="margin-top:5px">' +
            escH(P('Upstream intertie: ', '上游互联供水：', 'Interconexión mayorista: ')) +
            uSec.slice(0, 3).map(function (sc) {
              return escH(sc.sellerName || sc.sellerPwsid || '');
            }).join(', ') +
            '</div>';
        }
        return '<div class="wo-wh-block">' +
          '<div class="wo-wh-name">' + escH(uName) + ' ' + uLink + '</div>' +
          '<div class="wo-wh-meta">' + escH(uMeta.join(' · ')) + '</div>' +
          tagsHtml + secHtml +
          '</div>';
      }).join('');

      if (emergConns.length) {
        blocksHtml += '<div class="wo-wh-block"><div class="wo-wh-meta">' +
          escH(P('Emergency / standby interties: ', '应急 / 备用互联水务：', 'Interconexiones de emergencia: ')) +
          emergConns.slice(0, 4).map(function (c) {
            return escH(c.sellerName || c.sellerPwsid || '');
          }).join(', ') +
          '</div></div>';
      }

      upstreamHtml = '<div class="wo-box">' +
        '<div class="wo-box-title"><span>' + escH(P('Upstream Wholesale Supply & Reservoirs', '上游批发水务与源头水库 / 输水渠', 'Suministro mayorista y embalses de origen')) + '</span></div>' +
        blocksHtml +
        '</div>';
    }

    var detailSection = '';
    if (directHtml && upstreamHtml) {
      detailSection = '<div class="wo-detail-grid">' + directHtml + upstreamHtml + '</div>';
    } else if (directHtml || upstreamHtml) {
      detailSection = '<div style="margin-top:8px">' + (directHtml || upstreamHtml) + '</div>';
    }

    var notes = hasObj && Array.isArray(wo.provenanceNotes) && wo.provenanceNotes.length
      ? wo.provenanceNotes
      : [P(
        'No concrete US EPA SDWIS or USGS water-origin record was available for this report; water origin is reported as Unknown.',
        '当前报告暂未获取到 EPA SDWIS 或 USGS 实测饮用水源记录，水源信息标记为“未知”。',
        'No se encontró un registro concreto de EPA SDWIS o USGS para este informe; el origen del agua se reporta como Desconocido.'
      )];

    var hdrRef = hasObj && wo.referenceUrl
      ? renderRefLink(wo.referenceUrl, 'US EPA SDWIS / USGS Water Origin', 'EPA / USGS ↗', 'water_origin')
      : '';

    return '<div class="wo-card">' +
      '<div class="wo-hdr">' +
        '<div class="wo-title">💧 ' + escH(P('Origin of Water & Supply Sources', '饮用水来源与供水溯源', 'Origen del agua y fuentes de suministro')) + ' ' + hdrRef + '</div>' +
        '<div class="wo-sub"><span class="pill ' + statusPillCls + '">' + escH(statusPillText) + '</span></div>' +
      '</div>' +
      '<div class="wo-kpis">' +
        '<div class="wo-kpi">' +
          '<div class="wk"><span>' + escH(P('Primary Water Source', '主要饮用水源', 'Fuente principal')) + '</span></div>' +
          '<div class="wv' + (isPrimaryUnknown ? ' is-unk' : '') + '">' + escH(primaryDisplay) + '</div>' +
          '<div class="wd">' + escH(primaryDetail) + '</div>' +
        '</div>' +
        '<div class="wo-kpi">' +
          '<div class="wk"><span>' + escH(P('Water Supplier (PWS)', '供水机构 (PWS)', 'Proveedor de agua')) + '</span>' + supRefLink + '</div>' +
          '<div class="wv' + (supIsUnk ? ' is-unk' : '') + '">' + escH(supName) + '</div>' +
          '<div class="wd">' + escH(supDetail) + '</div>' +
        '</div>' +
        '<div class="wo-kpi">' +
          '<div class="wk"><span>' + escH(P('Local Watershed (USGS)', '所在流域 (USGS)', 'Cuenca local (USGS)')) + '</span>' + wsRefLink + '</div>' +
          '<div class="wv' + (wsIsUnk ? ' is-unk' : '') + '">' + escH(wsName) + '</div>' +
          '<div class="wd">' + escH(wsDetail) + '</div>' +
        '</div>' +
        '<div class="wo-kpi">' +
          '<div class="wk"><span>' + escH(P('Principal Aquifer (USGS)', '主要含水层 (USGS)', 'Acuífero principal (USGS)')) + '</span></div>' +
          '<div class="wv' + (!aqMapped ? ' is-unk' : '') + '">' + escH(aqName) + '</div>' +
          '<div class="wd">' + escH(aqDetail) + '</div>' +
        '</div>' +
      '</div>' +
      detailSection +
      '<div class="wo-callout"><b>' + escH(P('Source provenance: ', '数据来源说明：', 'Procedencia de datos: ')) + '</b>' +
        notes.map(escH).join(' ') +
      '</div>' +
    '</div>';
  }

  function makeWbdExportLayer() {
    if (typeof window.L === 'undefined') return null;
    try {
      if (typeof arcgisExport === 'function') {
        return arcgisExport(
          'https://hydro.nationalmap.gov/arcgis/rest/services/wbd/MapServer',
          '6',
          { opacity: 0.45, maxNativeZoom: 13, attribution: 'USGS National Map WBD (HUC-12)' }
        );
      }
    } catch (e) {}
    var hiDpi = typeof window !== 'undefined' && (window.devicePixelRatio || 1) > 1;
    var px = hiDpi ? 512 : 256;
    var dpi = hiDpi ? 192 : 96;
    var Layer = window.L.TileLayer.extend({
      getTileUrl: function (c) {
        var z = this._getZoomForUrl();
        var n = Math.pow(2, z);
        var o = Math.PI * 6378137;
        var res = (2 * o) / (256 * n);
        var x0 = -o + c.x * 256 * res;
        var y1 = o - c.y * 256 * res;
        return 'https://hydro.nationalmap.gov/arcgis/rest/services/wbd/MapServer/export?bbox=' +
          x0 + ',' + (y1 - 256 * res) + ',' + (x0 + 256 * res) + ',' + y1 +
          '&bboxSR=3857&imageSR=3857&size=' + px + ',' + px + '&dpi=' + dpi +
          '&format=png32&transparent=true&layers=show:6&f=image';
      }
    });
    return new Layer('', { opacity: 0.45, tileSize: 256, maxZoom: 21, maxNativeZoom: 13, attribution: 'USGS National Map WBD (HUC-12)' });
  }

  function mountWatershedMapChip(enabled) {
    var chipsEl = document.getElementById('hzChips');
    var mapEl = document.getElementById('hzMap');
    if (!chipsEl || !mapEl) return;
    var existing = chipsEl.querySelector('.oe-wo-chip[data-oe-wo-key="' + CHIP_KEY + '"]');
    if (!enabled) {
      if (existing) existing.remove();
      if (st.activeLayer && st.boundMapInstance) {
        try { st.boundMapInstance.removeLayer(st.activeLayer); } catch (e) {}
        st.activeLayer = null;
      }
      return;
    }
    var mapInst = mapEl._map || null;
    if (mapInst && st.boundMapInstance !== mapInst) {
      st.boundMapInstance = mapInst;
      st.activeLayer = null;
    }
    if (existing) return;

    var chip = document.createElement('button');
    chip.type = 'button';
    chip.className = 'chip oe-wo-chip' + (st.chipOn ? ' on' : '');
    chip.setAttribute('data-oe-wo-key', CHIP_KEY);
    chip.setAttribute('aria-pressed', st.chipOn ? 'true' : 'false');
    chip.innerHTML = '<i style="background:#0ea5e9"></i>' +
      escH(P('USGS Watersheds (HUC-12)', 'USGS 流域边界 (HUC-12)', 'Cuencas USGS (HUC-12)'));
    chip.addEventListener('click', function () {
      var m = mapEl._map || st.boundMapInstance;
      if (!m) return;
      st.boundMapInstance = m;
      st.chipOn = !st.chipOn;
      chip.classList.toggle('on', st.chipOn);
      chip.setAttribute('aria-pressed', st.chipOn ? 'true' : 'false');
      if (st.chipOn) {
        if (!st.activeLayer) st.activeLayer = makeWbdExportLayer();
        if (st.activeLayer && typeof m.addLayer === 'function') {
          try { m.addLayer(st.activeLayer); } catch (e) {}
        }
      } else if (st.activeLayer && typeof m.removeLayer === 'function') {
        try { m.removeLayer(st.activeLayer); } catch (e2) {}
      }
    });
    chipsEl.appendChild(chip);

    if (st.chipOn && mapInst) {
      if (!st.activeLayer) st.activeLayer = makeWbdExportLayer();
      if (st.activeLayer && typeof mapInst.addLayer === 'function') {
        try { mapInst.addLayer(st.activeLayer); } catch (e3) {}
      }
    }
  }

  function findMountContainer(riskSec) {
    if (!riskSec) return null;
    if (typeof riskSec.querySelector === 'function') {
      var slot = riskSec.querySelector('#riskWaterOriginMount');
      if (slot) return slot;
    }
    var byId = typeof document !== 'undefined' && typeof document.getElementById === 'function'
      ? document.getElementById('riskWaterOriginMount')
      : null;
    if (byId && (!riskSec.contains || riskSec.contains(byId))) return byId;
    return null;
  }

  function syncWaterCategoryVisibility(visible, wo) {
    try {
      var catEl = typeof document.getElementById === 'function' ? document.getElementById('riskCat_water') : null;
      if (catEl) catEl.hidden = !visible;
      var pillEl = typeof document.querySelector === 'function' ? document.querySelector('#riskCatNav [data-risk-pill="water"]') : null;
      if (pillEl) pillEl.hidden = !visible;
      if (!visible) {
        var catsWrap = typeof document.getElementById === 'function' ? document.getElementById('riskCatsWrap') : null;
        if (catsWrap && catsWrap.getAttribute('data-filter') === 'water') {
          catsWrap.setAttribute('data-filter', 'all');
          var allBtn = typeof document.querySelector === 'function' ? document.querySelector('#riskCatNav [data-risk-pill="all"]') : null;
          if (allBtn) allBtn.classList.add('on');
          if (pillEl) pillEl.classList.remove('on');
        }
      } else {
        var badgeEl = typeof document.getElementById === 'function' ? document.getElementById('riskCatWaterBadge') : null;
        if (badgeEl && wo && typeof wo === 'object') {
          var stStr = String(wo.originStatus || '').toLowerCase();
          var cls = stStr === 'verified' ? 'good' : stStr === 'partial' ? 'watch' : 'mute';
          var txt = stStr === 'verified'
            ? P('EPA · USGS Verified', 'EPA · USGS 已核实', 'Verificado EPA · USGS')
            : stStr === 'partial'
              ? P('Partial Record', '部分记录', 'Registro parcial')
              : P('Verify Locally', '待本地核实', 'Verificar');
          badgeEl.className = 'pill ' + cls;
          badgeEl.textContent = txt;
        }
      }
    } catch (e) {}
  }

  function findInsertionAnchor(riskSec) {
    var slot = findMountContainer(riskSec);
    if (slot) return slot;
    var rainSoil = document.getElementById('oeRainSoilPanel');
    if (rainSoil && rainSoil.parentNode === riskSec) {
      return rainSoil.nextSibling;
    }
    var subs = riskSec.querySelectorAll(':scope > .sub');
    for (var i = 0; i < subs.length; i++) {
      var txt = String(subs[i].textContent || '').toLowerCase();
      if (txt.indexOf('key findings') >= 0 || txt.indexOf('核心风险发现') >= 0 || txt.indexOf('hallazgos clave') >= 0) {
        return subs[i];
      }
    }
    return riskSec.querySelector(':scope > .more-flat') || riskSec.querySelector(':scope > .src-strip') || null;
  }

  function isDebugModeEnabled() {
    try {
      if (window.OpenEstateCore && typeof window.OpenEstateCore.isDebugModeEnabled === 'function') {
        return Boolean(window.OpenEstateCore.isDebugModeEnabled());
      }
      if (typeof window.isDebugModeEnabled === 'function') {
        return Boolean(window.isDebugModeEnabled());
      }
      if (typeof location !== 'undefined' && location.href) {
        var u = new URL(location.href, 'http://localhost');
        if (u.searchParams.has('debug')) {
          var q = String(u.searchParams.get('debug') || '').trim().toLowerCase();
          return q === '1' || q === 'true';
        }
      }
      if (document.documentElement && document.documentElement.getAttribute('data-debug') === '1') {
        return true;
      }
    } catch (e) {}
    return false;
  }

  function hasVerifiedWaterOriginData(wo) {
    if (!wo || typeof wo !== 'object') return false;
    var status = String(wo.originStatus || '').trim().toLowerCase();
    if (status === 'verified' || status === 'partial') return true;
    if (wo.primarySourceLabel && String(wo.primarySourceLabel).trim().toLowerCase() !== 'unknown') return true;
    if (wo.supplier && wo.supplier.name) return true;
    if (wo.watershed && (wo.watershed.subwatershedName || wo.watershed.subbasinName || wo.watershed.basinName)) return true;
    if (wo.aquifer && wo.aquifer.mapped && wo.aquifer.name) return true;
    return false;
  }

  function enhanceRiskSection() {
    if (st.rendering) return;
    var riskSec = document.getElementById('risk');
    if (!riskSec) return;

    injectCss();
    observeRiskSection(riskSec);

    var rep = getReport();
    var enabledMods = rep && rep.enabledModules;
    var hazardsMod = rep && rep.modules && rep.modules.hazards;
    var disabled = Boolean(
      (rep && rep.waterOriginDisabled === true) ||
      (Array.isArray(enabledMods) && enabledMods.indexOf('natural_hazards') < 0) ||
      (hazardsMod && hazardsMod.disabled === true)
    );

    if (disabled) {
      var prevDis = document.getElementById(PANEL_ID);
      if (prevDis) prevDis.remove();
      mountWatershedMapChip(false);
      syncWaterCategoryVisibility(false, null);
      return;
    }

    var wo = getWaterOriginData(rep);
    if (!hasVerifiedWaterOriginData(wo) && !isDebugModeEnabled()) {
      var prevUnv = document.getElementById(PANEL_ID);
      if (prevUnv) prevUnv.remove();
      mountWatershedMapChip(false);
      syncWaterCategoryVisibility(false, null);
      return;
    }

    st.rendering = true;
    try {
      mountWatershedMapChip(Boolean(wo && wo.watershed && wo.watershed.huc12));
      var prevPanel = document.getElementById(PANEL_ID);
      var panel = prevPanel || document.createElement('div');
      panel.id = PANEL_ID;
      panel.innerHTML = renderWaterOriginHtml(wo);

      var mountSlot = findMountContainer(riskSec);
      if (mountSlot) {
        if (panel.parentNode !== mountSlot) {
          mountSlot.appendChild(panel);
        }
      } else if (!prevPanel) {
        var anchor = findInsertionAnchor(riskSec);
        if (anchor && anchor.parentNode === riskSec) {
          riskSec.insertBefore(panel, anchor);
        } else {
          riskSec.appendChild(panel);
        }
      }
      syncWaterCategoryVisibility(true, wo);
    } finally {
      st.rendering = false;
    }
  }

  function observeRiskSection(riskSec) {
    if (st.riskObserver || typeof MutationObserver === 'undefined' || !riskSec) return;
    st.riskObserver = new MutationObserver(function (mutations) {
      if (st.rendering) return;
      for (var i = 0; i < mutations.length; i++) {
        if (mutations[i].type === 'childList' && !document.getElementById(PANEL_ID)) {
          enhanceRiskSection();
          break;
        }
      }
    });
    st.riskObserver.observe(riskSec, { childList: true });
  }

  function boot() {
    enhanceRiskSection();

    if (typeof MutationObserver !== 'undefined' && document.documentElement) {
      new MutationObserver(function (muts) {
        for (var i = 0; i < muts.length; i++) {
          var attr = muts[i].attributeName;
          if (attr === 'lang' || attr === 'data-display-links') {
            enhanceRiskSection();
          }
        }
      }).observe(document.documentElement, {
        attributes: true,
        attributeFilter: ['lang', 'data-display-links']
      });
    }
  }

  window.OpenEstateWaterOrigin = {
    mount: enhanceRiskSection,
    renderHtml: renderWaterOriginHtml,
    _state: st
  };

  try {
    if (document.readyState === 'loading' && document.addEventListener) {
      document.addEventListener('DOMContentLoaded', boot);
    } else {
      boot();
    }
  } catch (err) {
    if (window.console && console.warn) {
      console.warn('water_origin_widget: init failed', err);
    }
  }
})();
