/* Open Estate Interactive 2D Floor Plan Photo Mapper & 3D Walkthrough.
 * Runs right after assets/walkin_media.js without modifying template.html.
 * Programmatic Canvas 2D floor plan segmentation, SVG room mapper with animated camera frustums,
 * and Three.js 3D extruded dollhouse + street-level walk-inside viewpoint navigation.
 * Honors live OS prefers-color-scheme and strict data honesty (zero synthetic condition details).
 */
(function () {
  'use strict';
  if (typeof window === 'undefined' || typeof document === 'undefined') return;
  if (window.__OPEN_ESTATE_FLOORPLAN_WALKTHROUGH_INIT__) return;
  window.__OPEN_ESTATE_FLOORPLAN_WALKTHROUGH_INIT__ = true;

  var Core = window.OpenEstateCore || null;
  var WALL_HEIGHT_M = 2.65;
  var DOOR_LINTEL_M = 2.12;
  var EYE_HEIGHT_M = 1.52;

  /* ------------------------------------------------------------------ Core DOM & i18n Helpers */
  function byId(id) {
    return document.getElementById ? document.getElementById(id) : null;
  }
  function qAll(sel, root) {
    var ctx = root || document;
    if (!ctx || typeof ctx.querySelectorAll !== 'function') return [];
    try { return Array.prototype.slice.call(ctx.querySelectorAll(sel) || []); } catch (e) { return []; }
  }
  function isN(x) { return typeof x === 'number' && isFinite(x); }
  function clamp(v, lo, hi) { return Math.max(lo, Math.min(hi, v)); }
  function esc(s) {
    if (Core && typeof Core.esc === 'function') return Core.esc(s);
    return String(s == null ? '' : s).replace(/[&<>"']/g, function (c) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
    });
  }
  function curLang() {
    if (Core && typeof Core.langCode === 'function') return Core.langCode();
    var dl = String((document.documentElement && document.documentElement.lang) || 'en').toLowerCase();
    return dl.indexOf('zh') === 0 ? 'zh' : dl.indexOf('es') === 0 ? 'es' : 'en';
  }
  function L3(en, zh, es) {
    var l = curLang();
    return l === 'zh' ? (zh || en) : l === 'es' ? (es || en) : en;
  }
  function span3(en, zh, es) {
    return '<span data-en="' + esc(en) + '" data-zh="' + esc(zh || en) + '" data-es="' + esc(es || en) + '">' + esc(L3(en, zh, es)) + '</span>';
  }
  function getRep() {
    if (Core && typeof Core.getRep === 'function') return Core.getRep();
    if (window.__REPORT_DATA__ && typeof window.__REPORT_DATA__ === 'object') return window.__REPORT_DATA__;
    try {
      var el = byId('report-data');
      if (el && el.textContent) return JSON.parse(el.textContent);
    } catch (e) {}
    return null;
  }
  function resolveSlug() {
    var rep = getRep();
    var raw = (rep && rep.meta && rep.meta.slug) || '';
    if (!raw && typeof location !== 'undefined' && location.pathname) {
      var m = String(location.pathname).match(/\/r\/([a-z0-9][a-z0-9-]{2,140})/i);
      if (m) raw = m[1];
    }
    return String(raw || '').trim().toLowerCase().replace(/[^a-z0-9-]/g, '').slice(0, 145);
  }
  function isLiveHttpPage() {
    return typeof location !== 'undefined' && /^https?:$/i.test(location.protocol || '') && typeof fetch === 'function';
  }
  function isDarkSchemeActive() {
    if (typeof document !== 'undefined' && document.documentElement) {
      var dt = document.documentElement.getAttribute('data-theme');
      if (dt === 'dark') return true;
      if (dt === 'light') return false;
    }
    if (Core && typeof Core.systemColorScheme === 'function') {
      return Core.systemColorScheme() === 'dark';
    }
    try {
      return Boolean(window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches);
    } catch (e) {
      return false;
    }
  }
  function normalizeAngleDeg(a) {
    var r = a % 360;
    if (r < 0) r += 360;
    return r;
  }
  function shortestAngleDeltaDeg(fromDeg, toDeg) {
    var d = ((toDeg - fromDeg + 540) % 360) - 180;
    return d;
  }
  function degToRad(d) { return (d * Math.PI) / 180; }
  function radToDeg(r) { return (r * 180) / Math.PI; }

  /* ------------------------------------------------------------------ State */
  var st = {
    slug: '',
    active: false,            // true when Hero mode === 'floorplan'
    viewMode: '2d',           // '2d' | 'dollhouse' | 'walk'
    floorPlans: [],
    activeFpId: '',
    activeRoomId: '',
    activeMediaId: '',
    photoFilter: 'room',      // 'room' | 'all' | 'unmapped'
    editMode: false,
    editSubTool: 'pin',       // 'pin' | 'draw' | 'split'
    draftPolyUv: [],          // [[u,v], ...] while drawing/splitting
    dirtyEdits: false,
    savingEdits: false,
    analyzing: false,
    useLlm: true,
    selectedCandidateMediaId: '',
    statusMsg: '',
    statusErr: false,
    enhancing: false,
    stageRoot: null,
    isDark: false,
    frustumAnim: {
      curU: 0.5,
      curV: 0.5,
      curYaw: 0,
      curFov: 84,
      targetU: 0.5,
      targetV: 0.5,
      targetYaw: 0,
      targetFov: 84,
      visible: false,
      rafId: 0
    },
    dragPinState: null,       // { placementIdx, mode: 'move' | 'rotate' }
    engine3d: null
  };

  var ROOM_TYPE_PALETTE_LIGHT = {
    kitchen: { fill: 'rgba(13,148,136,0.18)', active: 'rgba(13,148,136,0.32)', stroke: '#0f766e', hex: 0xccfbf1 },
    living: { fill: 'rgba(2,132,199,0.16)', active: 'rgba(2,132,199,0.30)', stroke: '#0369a1', hex: 0xe0f2fe },
    dining: { fill: 'rgba(217,119,6,0.16)', active: 'rgba(217,119,6,0.30)', stroke: '#b45309', hex: 0xfef3c7 },
    bedroom: { fill: 'rgba(99,102,241,0.16)', active: 'rgba(99,102,241,0.30)', stroke: '#4338ca', hex: 0xe0e7ff },
    bathroom: { fill: 'rgba(6,182,212,0.17)', active: 'rgba(6,182,212,0.31)', stroke: '#0e7490', hex: 0xcffafe },
    patio: { fill: 'rgba(22,163,74,0.16)', active: 'rgba(22,163,74,0.30)', stroke: '#15803d', hex: 0xdcfce7 },
    laundry: { fill: 'rgba(100,116,139,0.16)', active: 'rgba(100,116,139,0.30)', stroke: '#475569', hex: 0xe2e8f0 },
    other: { fill: 'rgba(20,184,166,0.15)', active: 'rgba(15,118,110,0.29)', stroke: '#0f766e', hex: 0xf1f5f9 }
  };

  var ROOM_TYPE_PALETTE_DARK = {
    kitchen: { fill: 'rgba(45,212,191,0.20)', active: 'rgba(45,212,191,0.36)', stroke: '#5eead4', hex: 0x134e4a },
    living: { fill: 'rgba(56,189,248,0.19)', active: 'rgba(56,189,248,0.35)', stroke: '#7dd3fc', hex: 0x0c4a6e },
    dining: { fill: 'rgba(251,191,36,0.18)', active: 'rgba(251,191,36,0.34)', stroke: '#fcd34d', hex: 0x451a03 },
    bedroom: { fill: 'rgba(129,140,248,0.19)', active: 'rgba(129,140,248,0.35)', stroke: '#a5b4fc', hex: 0x1e1b4b },
    bathroom: { fill: 'rgba(34,211,238,0.19)', active: 'rgba(34,211,238,0.35)', stroke: '#67e8f9', hex: 0x164e63 },
    patio: { fill: 'rgba(74,222,128,0.18)', active: 'rgba(74,222,128,0.34)', stroke: '#86efac', hex: 0x14532d },
    laundry: { fill: 'rgba(148,163,184,0.18)', active: 'rgba(148,163,184,0.34)', stroke: '#cbd5e1', hex: 0x1e293b },
    other: { fill: 'rgba(45,212,191,0.18)', active: 'rgba(45,212,191,0.34)', stroke: '#2dd4bf', hex: 0x1e293b }
  };

  function classifyRoomPaletteKey(room) {
    var raw = String((room && (room.roomType || room.label)) || '').toLowerCase();
    if (/kitchen|cook|厨房|cocina/.test(raw)) return 'kitchen';
    if (/living|family|great|lounge|客厅|sala/.test(raw)) return 'living';
    if (/dining|breakfast|餐厅|comedor/.test(raw)) return 'dining';
    if (/bed|primary|suite|master|卧|dormitorio/.test(raw)) return 'bedroom';
    if (/bath|powder|shower|wc|卫|浴|baño/.test(raw)) return 'bathroom';
    if (/patio|balcon|deck|porch|yard|terrace|露台|阳台|庭院/.test(raw)) return 'patio';
    if (/laundry|utility|closet|hall|foyer|entry|garage|洗衣|衣帽|玄关|走廊/.test(raw)) return 'laundry';
    return 'other';
  }

  function roomColors(room, isDark) {
    var key = classifyRoomPaletteKey(room);
    var table = isDark ? ROOM_TYPE_PALETTE_DARK : ROOM_TYPE_PALETTE_LIGHT;
    return table[key] || table.other;
  }

  /* ------------------------------------------------------------------ Theme-Reactive CSS (Light & Dark) */
  function scopeDarkCss(rules) {
    function withPrefix(pfx) {
      return rules.map(function (rule) {
        var bi = rule.indexOf('{');
        if (bi < 0) return rule;
        var sels = rule.slice(0, bi).split(',').map(function (s) {
          var t = s.trim();
          return t ? (pfx + ' ' + t) : t;
        }).join(',');
        return sels + rule.slice(bi);
      }).join('\n');
    }
    return '@media (prefers-color-scheme: dark){\n' + withPrefix('html:not([data-theme="light"])') + '\n}\n' + withPrefix('html[data-theme="dark"]');
  }

  var FP_DARK_RULES = [
    '.fp-stage-shell{background:var(--surface,#111827);border-color:var(--line-strong,#334155);box-shadow:0 14px 36px -16px rgba(0,0,0,.68)}',
    '.fp-toolbar{background:var(--surface-2,#1e293b);border-bottom-color:var(--line-strong,#334155)}',
    '.fp-mode-group{background:var(--surface,#0f172a);border-color:var(--line-strong,#334155)}',
    '.fp-mode-btn{color:var(--ink2,#cbd5e1)}',
    '.fp-mode-btn:hover:not(.on){color:#5eead4;background:rgba(20,184,166,.12)}',
    '.fp-mode-btn.on{background:#0f766e;color:#fff;box-shadow:0 2px 8px rgba(0,0,0,.4)}',
    '.fp-pill-btn{background:var(--surface,#0f172a);border-color:var(--line-strong,#334155);color:var(--ink,#f1f5f9)}',
    '.fp-pill-btn:hover{border-color:#2dd4bf;color:#5eead4}',
    '.fp-pill-btn.active-edit{background:#0284c7;border-color:#38bdf8;color:#fff}',
    '.fp-banner{border-bottom-color:var(--line-strong,#334155);background:rgba(14,116,144,.18);color:#bae6fd}',
    '.fp-banner.err{background:rgba(220,38,38,.2);color:#fecaca}',
    '.fp-banner.ok{background:rgba(22,163,74,.2);color:#bbf7d0}',
    '.fp-split-grid{background:var(--surface,#111827)}',
    '.fp-plan-pane{background:linear-gradient(180deg,#0f172a 0%,#111827 100%);border-right-color:var(--line-strong,#334155);border-bottom-color:var(--line-strong,#334155)}',
    '.fp-canvas-frame{background:#f8fafc;border-color:#334155;box-shadow:0 10px 28px rgba(0,0,0,.48)}',
    '.fp-room-pill{background:rgba(15,23,42,.90);border-color:rgba(148,163,184,.45);color:#f8fafc;box-shadow:0 4px 12px rgba(0,0,0,.48)}',
    '.fp-room-pill:hover,.fp-room-pill.on{background:#0f766e;border-color:#5eead4;color:#fff}',
    '.fp-room-pill .fp-rp-dim{color:#cbd5e1}',
    '.fp-room-pill.on .fp-rp-dim{color:#ccfbf1}',
    '.fp-room-pill .fp-rp-cnt{background:rgba(45,212,191,.22);color:#5eead4}',
    '.fp-room-pill.on .fp-rp-cnt{background:rgba(255,255,255,.24);color:#fff}',
    '.fp-photo-pane{background:var(--surface,#111827);color:var(--ink,#f1f5f9)}',
    '.fp-pane-hdr{border-bottom-color:var(--line-strong,#334155);background:var(--surface-2,#1e293b)}',
    '.fp-room-chip{background:var(--surface,#0f172a);border-color:var(--line-strong,#334155);color:var(--ink2,#cbd5e1)}',
    '.fp-room-chip:hover{border-color:#2dd4bf;color:#5eead4}',
    '.fp-room-chip.on{background:rgba(20,184,166,.22);border-color:#14b8a6;color:#5eead4}',
    '.fp-photo-stage{background:#0b1120;border-bottom-color:var(--line-strong,#334155)}',
    '.fp-photo-nav{background:rgba(15,23,42,.86);border-color:rgba(71,85,105,.85);color:#f8fafc}',
    '.fp-photo-nav:hover{background:#0f766e;color:#fff}',
    '.fp-photo-meta{background:var(--surface,#111827);border-bottom-color:var(--line-strong,#334155)}',
    '.fp-photo-title{color:var(--ink,#f8fafc)}',
    '.fp-photo-sub{color:var(--muted,#94a3b8)}',
    '.fp-meta-badge{background:rgba(20,184,166,.18);color:#5eead4;border-color:rgba(45,212,191,.35)}',
    '.fp-thumb-strip{background:var(--surface,#111827)}',
    '.fp-thumb-btn{border-color:var(--line-strong,#334155);background:var(--surface-2,#1e293b)}',
    '.fp-thumb-btn.on{border-color:#2dd4bf;box-shadow:0 0 0 2px rgba(45,212,191,.32)}',
    '.fp-edit-drawer{background:var(--surface-2,#1e293b);border-top-color:var(--line-strong,#334155)}',
    '.fp-edit-drawer input,.fp-edit-drawer select{background:var(--surface,#0f172a);border-color:var(--line-strong,#334155);color:var(--ink,#f1f5f9)}',
    '.fp-3d-viewport{background:linear-gradient(180deg,#0b1120 0%,#111827 100%)}',
    '.fp-honesty-badge{background:rgba(15,23,42,.90);border-color:rgba(71,85,105,.85);color:#e2e8f0;box-shadow:0 6px 20px rgba(0,0,0,.45)}',
    '.fp-honesty-badge b{color:#5eead4}',
    '.fp-3d-room-tag{background:rgba(15,23,42,.88);border-color:rgba(94,234,212,.45);color:#f8fafc}',
    '.fp-3d-room-tag:hover,.fp-3d-room-tag.on{background:#0f766e;border-color:#fff;color:#fff}',
    '.fp-mini-radar{background:rgba(15,23,42,.90);border-color:rgba(71,85,105,.85);box-shadow:0 10px 28px rgba(0,0,0,.55)}',
    '.fp-mini-radar-hdr{color:#cbd5e1;border-bottom-color:rgba(51,65,85,.8)}',
    '.fp-walk-chevron{background:rgba(15,23,42,.90);border-color:#2dd4bf;color:#f8fafc;box-shadow:0 8px 24px rgba(0,0,0,.55)}',
    '.fp-walk-chevron:hover{background:#0f766e;border-color:#fff;color:#fff}',
    '.fp-walk-hud-bar{background:rgba(15,23,42,.90);border-color:rgba(71,85,105,.85);color:#f1f5f9}',
    '.fp-studio-wrap{background:linear-gradient(135deg,#0f172a 0%,#132a2e 100%)}',
    '.fp-studio-card{background:var(--surface,#111827);border-color:var(--line-strong,#334155);color:var(--ink,#f1f5f9)}',
    '.fp-studio-card h3{color:#f8fafc}',
    '.fp-studio-card p{color:#cbd5e1}',
    '.fp-cand-tile{background:var(--surface-2,#1e293b);border-color:var(--line-strong,#334155);color:#f1f5f9}',
    '.fp-cand-tile.on{border-color:#2dd4bf;background:rgba(20,184,166,.16)}',
    '.bento-fp-chip{border-color:rgba(45,212,191,.55);background:rgba(15,23,42,.88);color:#5eead4}'
  ];

  var FP_CSS = [
    '.bento-fp-chip{position:absolute;top:10px;right:10px;z-index:4;border:1px solid rgba(153,246,228,.9);background:rgba(255,255,255,.94);color:#0f766e;border-radius:999px;padding:3px 9px;font:800 10.8px var(--font,Inter,system-ui,sans-serif);cursor:pointer;box-shadow:0 3px 10px rgba(15,23,42,.16);backdrop-filter:blur(6px)}',
    '.bento-fp-chip:hover{background:#0f766e;color:#fff}',
    '.fp-stage-shell{container-type:inline-size;background:#fff;border:1px solid var(--line,#e2e8f0);border-radius:16px;overflow:hidden;box-shadow:0 10px 30px -16px rgba(15,23,42,.16);margin-bottom:6px}',
    '.fp-toolbar{display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;padding:9px 13px;background:#f8fafc;border-bottom:1px solid #e2e8f0}',
    '.fp-toolbar-left,.fp-toolbar-right{display:flex;align-items:center;gap:7px;flex-wrap:wrap}',
    '.fp-mode-group{display:inline-flex;align-items:center;gap:2px;padding:3px;border-radius:999px;background:#eef2f6;border:1px solid #cbd5e1}',
    '.fp-mode-btn{border:0;background:transparent;color:#334155;border-radius:999px;padding:5px 12px;font:700 11.8px var(--font,Inter,system-ui,sans-serif);cursor:pointer;transition:all .15s;white-space:nowrap}',
    '.fp-mode-btn:hover:not(.on){color:#0f766e;background:rgba(15,118,110,.08)}',
    '.fp-mode-btn.on{background:#0f766e;color:#fff;box-shadow:0 2px 6px rgba(15,23,42,.16)}',
    '.fp-pill-btn{display:inline-flex;align-items:center;gap:5px;border:1px solid #cbd5e1;background:#fff;color:#1e293b;border-radius:999px;padding:5px 11px;font:700 11.6px var(--font,Inter,system-ui,sans-serif);cursor:pointer;transition:all .15s;white-space:nowrap}',
    '.fp-pill-btn:hover{border-color:#0f766e;color:#0f766e}',
    '.fp-pill-btn:disabled{opacity:.55;cursor:not-allowed}',
    '.fp-pill-btn.active-edit{background:#0284c7;border-color:#0284c7;color:#fff}',
    '.fp-banner{display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;padding:7px 13px;font:600 12px var(--font,Inter,system-ui,sans-serif);background:#f0f9ff;color:#0369a1;border-bottom:1px solid #bae6fd}',
    '.fp-banner.err{background:#fef2f2;color:#b91c1c;border-bottom-color:#fecaca}',
    '.fp-banner.ok{background:#f0fdf4;color:#166534;border-bottom-color:#bbf7d0}',
    '.fp-split-grid{display:grid;grid-template-columns:minmax(0,1.32fr) minmax(300px,1fr);min-height:430px;background:#fff}',
    '.fp-plan-pane{position:relative;display:flex;flex-direction:column;align-items:center;justify-content:center;padding:14px;background:linear-gradient(180deg,#f8fafc 0%,#f1f5f9 100%);border-right:1px solid #e2e8f0;overflow:hidden}',
    '.fp-canvas-frame{position:relative;width:100%;max-width:660px;max-height:430px;margin:auto;border-radius:12px;overflow:hidden;background:#fff;border:1px solid #cbd5e1;box-shadow:0 8px 24px -10px rgba(15,23,42,.15);user-select:none}',
    '.fp-plan-img{width:100%;height:100%;display:block;object-fit:fill;pointer-events:none}',
    '.fp-plan-svg{position:absolute;inset:0;width:100%;height:100%;display:block}',
    '.fp-room-poly{cursor:pointer;transition:fill .16s ease,stroke-width .16s ease}',
    '.fp-room-poly:hover{stroke-width:4.5}',
    '.fp-door-tick{stroke:#0f766e;stroke-width:3.2;stroke-dasharray:6 4;opacity:.65;pointer-events:none}',
    '.fp-cam-puck{cursor:pointer}',
    '.fp-labels-layer{position:absolute;inset:0;pointer-events:none;overflow:hidden}',
    '.fp-room-pill{position:absolute;transform:translate(-50%,-50%);pointer-events:auto;display:inline-flex;align-items:center;gap:4px;background:rgba(255,255,255,.93);border:1px solid rgba(148,163,184,.65);color:#0f172a;border-radius:999px;padding:2.5px 8px;font:700 10.5px/1.2 var(--font,Inter,system-ui,sans-serif);cursor:pointer;box-shadow:0 3px 10px rgba(15,23,42,.14);backdrop-filter:blur(6px);transition:all .14s ease;white-space:nowrap;max-width:175px}',
    '.fp-room-pill:hover,.fp-room-pill.on{background:#0f766e;border-color:#0f766e;color:#fff;transform:translate(-50%,-50%) scale(1.05);z-index:4}',
    '.fp-room-pill .fp-rp-dim{font-weight:600;font-size:9.8px;color:#475569}',
    '.fp-room-pill.on .fp-rp-dim{color:#ccfbf1}',
    '.fp-room-pill .fp-rp-cnt{display:inline-flex;align-items:center;justify-content:center;min-width:16px;height:16px;padding:0 4px;border-radius:999px;background:#ccfbf1;color:#0f766e;font-size:10px;font-weight:800}',
    '.fp-room-pill.on .fp-rp-cnt{background:rgba(255,255,255,.24);color:#fff}',
    '.fp-plan-foot{display:flex;align-items:center;justify-content:space-between;gap:8px;width:100%;max-width:660px;margin-top:8px;font:600 11.2px var(--font,Inter,system-ui,sans-serif);color:#64748b;flex-wrap:wrap}',
    '.fp-photo-pane{display:flex;flex-direction:column;min-width:0;background:#fff}',
    '.fp-pane-hdr{padding:9px 12px;background:#f8fafc;border-bottom:1px solid #e2e8f0;display:flex;flex-direction:column;gap:7px}',
    '.fp-room-chips{display:flex;align-items:center;gap:5px;overflow-x:auto;padding-bottom:2px;scrollbar-width:thin}',
    '.fp-room-chip{border:1px solid #cbd5e1;background:#fff;color:#334155;border-radius:999px;padding:4px 10px;font:700 11.2px var(--font,Inter,system-ui,sans-serif);cursor:pointer;white-space:nowrap;flex:0 0 auto;transition:all .14s}',
    '.fp-room-chip:hover{border-color:#0f766e;color:#0f766e}',
    '.fp-room-chip.on{background:#f0fdfa;border-color:#0f766e;color:#0f766e}',
    '.fp-photo-stage{position:relative;width:100%;aspect-ratio:16 / 10;min-height:205px;max-height:265px;background:#f1f5f9;border-bottom:1px solid #e2e8f0;overflow:hidden;display:flex;align-items:center;justify-content:center}',
    '.fp-photo-stage img{width:100%;height:100%;object-fit:cover;display:block;cursor:pointer}',
    '.fp-photo-nav{position:absolute;top:50%;transform:translateY(-50%);z-index:3;width:32px;height:32px;border-radius:999px;border:1px solid rgba(203,213,225,.9);background:rgba(255,255,255,.92);color:#0f172a;font:800 16px/1 var(--font,Inter,system-ui,sans-serif);cursor:pointer;display:grid;place-items:center;box-shadow:0 4px 12px rgba(15,23,42,.18)}',
    '.fp-photo-nav:hover{background:#0f766e;color:#fff;border-color:#0f766e}',
    '.fp-photo-nav.prev{left:9px}',
    '.fp-photo-nav.next{right:9px}',
    '.fp-photo-actions-overlay{position:absolute;right:9px;bottom:9px;z-index:3;display:flex;gap:5px;flex-wrap:wrap}',
    '.fp-photo-meta{padding:9px 12px;border-bottom:1px solid #e2e8f0;display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap}',
    '.fp-photo-title{font:800 13px/1.25 var(--font,Inter,system-ui,sans-serif);color:#0f172a}',
    '.fp-photo-sub{font:500 11.4px/1.35 var(--font,Inter,system-ui,sans-serif);color:#64748b}',
    '.fp-meta-badge{display:inline-flex;align-items:center;gap:4px;border:1px solid #99f6e4;background:#f0fdfa;color:#0f766e;border-radius:999px;padding:2px 8px;font:700 10.6px var(--font,Inter,system-ui,sans-serif)}',
    '.fp-thumb-strip{display:grid;grid-template-columns:repeat(auto-fill,minmax(74px,1fr));gap:7px;padding:10px 12px;overflow-y:auto;max-height:145px}',
    '.fp-thumb-btn{position:relative;padding:0;border:2px solid #e2e8f0;border-radius:8px;overflow:hidden;aspect-ratio:4 / 3;background:#f8fafc;cursor:pointer}',
    '.fp-thumb-btn img{width:100%;height:100%;object-fit:cover;display:block}',
    '.fp-thumb-btn.on{border-color:#0f766e;box-shadow:0 0 0 2px rgba(15,118,110,.2)}',
    '.fp-edit-drawer{padding:10px 12px;background:#f8fafc;border-top:1px solid #e2e8f0;display:flex;flex-direction:column;gap:8px;margin-top:auto}',
    '.fp-edit-row{display:flex;align-items:center;gap:6px;flex-wrap:wrap}',
    '.fp-edit-drawer input,.fp-edit-drawer select{border:1px solid #cbd5e1;background:#fff;color:#0f172a;border-radius:8px;padding:5px 8px;font:600 11.8px var(--font,Inter,system-ui,sans-serif)}',
    /* Mode B: 3D Dollhouse & Street-Level Walk-Inside Stage */
    '.fp-3d-viewport{position:relative;width:100%;aspect-ratio:16 / 9.4;min-height:420px;max-height:540px;background:linear-gradient(180deg,#f8fafc 0%,#e2e8f0 100%);overflow:hidden;user-select:none;touch-action:none}',
    '.fp-stage-shell:fullscreen .fp-3d-viewport{max-height:none;height:calc(100vh - 52px);height:calc(100dvh - 52px)}',
    '.fp-3d-canvas{width:100%;height:100%;display:block}',
    '.fp-walk-photo-layer{position:absolute;inset:0;z-index:3;pointer-events:none;opacity:0;transition:opacity .26s ease;display:flex;align-items:center;justify-content:center;overflow:hidden}',
    '.fp-walk-photo-layer.settled{opacity:1}',
    '.fp-walk-photo-layer img{width:108%;height:108%;max-width:none;object-fit:cover;transition:transform .08s linear;will-change:transform}',
    '.fp-honesty-badge{position:absolute;top:12px;left:12px;z-index:7;display:inline-flex;align-items:center;gap:6px;max-width:calc(100% - 24px);background:rgba(255,255,255,.92);border:1px solid rgba(203,213,225,.95);color:#1e293b;border-radius:999px;padding:5px 12px;font:600 11.3px/1.25 var(--font,Inter,system-ui,sans-serif);backdrop-filter:blur(8px);box-shadow:0 6px 18px rgba(15,23,42,.12)}',
    '.fp-honesty-badge b{color:#0f766e;font-weight:800}',
    '.fp-3d-labels-layer{position:absolute;inset:0;z-index:5;pointer-events:none;overflow:hidden}',
    '.fp-3d-room-tag{position:absolute;transform:translate(-50%,-50%);pointer-events:auto;border:1px solid rgba(15,118,110,.55);background:rgba(255,255,255,.92);color:#0f172a;border-radius:999px;padding:4px 10px;font:700 11.2px var(--font,Inter,system-ui,sans-serif);cursor:pointer;box-shadow:0 4px 14px rgba(15,23,42,.16);backdrop-filter:blur(6px);white-space:nowrap;transition:transform .14s,background .14s}',
    '.fp-3d-room-tag:hover,.fp-3d-room-tag.on{background:#0f766e;color:#fff;border-color:#fff;transform:translate(-50%,-50%) scale(1.06)}',
    '.fp-walk-chevrons{position:absolute;inset:0;z-index:6;pointer-events:none;overflow:hidden}',
    '.fp-walk-chevron{position:absolute;transform:translate(-50%,-50%);pointer-events:auto;display:inline-flex;align-items:center;gap:6px;border:1.5px solid #0f766e;background:rgba(255,255,255,.94);color:#0f172a;border-radius:999px;padding:7px 14px;font:800 12px var(--font,Inter,system-ui,sans-serif);cursor:pointer;box-shadow:0 10px 24px -4px rgba(15,23,42,.28);backdrop-filter:blur(8px);transition:transform .14s,background .14s;white-space:nowrap}',
    '.fp-walk-chevron:hover{background:#0f766e;color:#fff;border-color:#fff;transform:translate(-50%,-50%) scale(1.07)}',
    '.fp-mini-radar{position:absolute;left:12px;bottom:12px;z-index:7;width:168px;background:rgba(255,255,255,.93);border:1px solid rgba(203,213,225,.95);border-radius:13px;overflow:hidden;backdrop-filter:blur(8px);box-shadow:0 10px 26px rgba(15,23,42,.18)}',
    '.fp-mini-radar-hdr{display:flex;align-items:center;justify-content:space-between;padding:5px 8px;font:800 10.2px var(--font,Inter,system-ui,sans-serif);color:#334155;border-bottom:1px solid #e2e8f0}',
    '.fp-mini-radar svg{width:100%;height:112px;display:block}',
    '.fp-walk-hud-bar{position:absolute;right:12px;bottom:12px;z-index:7;display:flex;align-items:center;gap:6px;flex-wrap:wrap;background:rgba(255,255,255,.93);border:1px solid rgba(203,213,225,.95);color:#0f172a;border-radius:999px;padding:5px 10px;backdrop-filter:blur(8px);box-shadow:0 6px 18px rgba(15,23,42,.15)}',
    /* Empty / Auto-Map Studio */
    '.fp-studio-wrap{padding:22px;background:linear-gradient(135deg,#f8fafc 0%,#f0fdfa 100%);display:flex;justify-content:center}',
    '.fp-studio-card{max-width:740px;width:100%;background:#fff;border:1px solid #cbd5e1;border-radius:16px;padding:20px 22px;box-shadow:0 12px 32px -16px rgba(15,23,42,.14)}',
    '.fp-studio-card h3{margin:6px 0;font:800 18.5px/1.25 var(--font,Inter,system-ui,sans-serif);color:#0f172a}',
    '.fp-studio-card p{margin:0 0 14px;font:400 13px/1.55 var(--font,Inter,system-ui,sans-serif);color:#475569}',
    '.fp-cand-grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(132px,1fr));gap:9px;margin:10px 0 14px;max-height:210px;overflow-y:auto}',
    '.fp-cand-tile{border:2px solid #e2e8f0;background:#f8fafc;color:#0f172a;border-radius:10px;padding:5px;cursor:pointer;text-align:left;transition:all .14s}',
    '.fp-cand-tile img{width:100%;height:78px;object-fit:cover;border-radius:6px;display:block;background:#e2e8f0;margin-bottom:4px}',
    '.fp-cand-tile.on{border-color:#0f766e;background:#f0fdfa}',
    '.fp-cand-lbl{font:700 11px/1.2 var(--font,Inter,system-ui,sans-serif);overflow:hidden;text-overflow:ellipsis;white-space:nowrap;display:block}',
    '@container (max-width:760px){.fp-split-grid{grid-template-columns:1fr;min-height:0}.fp-plan-pane{border-right:0;border-bottom:1px solid #e2e8f0;padding:12px}.fp-canvas-frame{max-height:310px}.fp-photo-stage{max-height:225px}}',
    '@media (max-width:860px){.fp-split-grid{grid-template-columns:1fr}.fp-plan-pane{border-right:0;border-bottom:1px solid #e2e8f0}.fp-mini-radar{width:132px}.fp-mini-radar svg{height:88px}}',
    '.fp-stage-shell :is(button,input,select):focus-visible,.bento-fp-chip:focus-visible{outline:2px solid #0f766e;outline-offset:2px}',
    '@media (prefers-reduced-motion: reduce){.fp-mode-btn,.fp-pill-btn,.fp-room-poly,.fp-room-pill,.fp-room-chip,.fp-walk-photo-layer,.fp-walk-photo-layer img,.fp-3d-room-tag,.fp-walk-chevron,.fp-cand-tile{transition:none}.fp-room-pill:hover,.fp-room-pill.on,.fp-3d-room-tag:hover,.fp-3d-room-tag.on,.fp-walk-chevron:hover{transform:translate(-50%,-50%)}}',
    '@media (forced-colors: active){.fp-stage-shell,.fp-honesty-badge,.fp-mini-radar,.fp-walk-hud-bar,.fp-studio-card{border:1px solid CanvasText}.fp-mode-btn.on,.fp-room-pill.on,.fp-room-chip.on,.fp-thumb-btn.on,.fp-3d-room-tag.on,.fp-cand-tile.on{border:2px solid Highlight}.fp-stage-shell :is(button,input,select):focus-visible,.bento-fp-chip:focus-visible{outline:2px solid Highlight;outline-offset:2px}}',
    scopeDarkCss(FP_DARK_RULES)
  ].join('\n');

  function injectStyles() {
    if (byId('floorplan-walkthrough-css')) return;
    var el = document.createElement('style');
    el.id = 'floorplan-walkthrough-css';
    el.textContent = FP_CSS;
    var host = document.head || document.body;
    if (host && host.appendChild) host.appendChild(el);
  }

  /* ------------------------------------------------------------------ Geometry & Polygon Utilities */
  function pointInPolygonUv(u, v, poly) {
    if (!Array.isArray(poly) || poly.length < 3) return false;
    var inside = false;
    for (var i = 0, j = poly.length - 1; i < poly.length; j = i++) {
      var xi = poly[i][0], yi = poly[i][1];
      var xj = poly[j][0], yj = poly[j][1];
      var intersect = ((yi > v) !== (yj > v)) && (u < ((xj - xi) * (v - yi)) / ((yj - yi) || 1e-9) + xi);
      if (intersect) inside = !inside;
    }
    return inside;
  }

  function polygonCentroidUv(poly) {
    if (!Array.isArray(poly) || !poly.length) return [0.5, 0.5];
    var area2 = 0, cx = 0, cy = 0;
    for (var i = 0, n = poly.length; i < n; i++) {
      var p0 = poly[i], p1 = poly[(i + 1) % n];
      var cross = p0[0] * p1[1] - p1[0] * p0[1];
      area2 += cross;
      cx += (p0[0] + p1[0]) * cross;
      cy += (p0[1] + p1[1]) * cross;
    }
    if (Math.abs(area2) > 1e-6) {
      return [
        clamp(Math.round((cx / (3 * area2)) * 10000) / 10000, 0.01, 0.99),
        clamp(Math.round((cy / (3 * area2)) * 10000) / 10000, 0.01, 0.99)
      ];
    }
    var sx = 0, sy = 0;
    for (var k = 0; k < poly.length; k++) { sx += poly[k][0]; sy += poly[k][1]; }
    return [
      clamp(Math.round((sx / poly.length) * 10000) / 10000, 0.01, 0.99),
      clamp(Math.round((sy / poly.length) * 10000) / 10000, 0.01, 0.99)
    ];
  }

  function simplifyPolygonRdp(pts, eps) {
    if (!pts || pts.length <= 4) return pts ? pts.slice() : [];
    function perpDist(pt, a, b) {
      var dx = b[0] - a[0], dy = b[1] - a[1];
      var lenSq = dx * dx + dy * dy;
      if (lenSq < 1e-12) return Math.hypot(pt[0] - a[0], pt[1] - a[1]);
      var t = clamp(((pt[0] - a[0]) * dx + (pt[1] - a[1]) * dy) / lenSq, 0, 1);
      return Math.hypot(pt[0] - (a[0] + t * dx), pt[1] - (a[1] + t * dy));
    }
    function rdpSlice(arr) {
      if (arr.length <= 2) return arr.slice();
      var maxD = 0, maxIdx = 0;
      var first = arr[0], last = arr[arr.length - 1];
      for (var i = 1; i < arr.length - 1; i++) {
        var d = perpDist(arr[i], first, last);
        if (d > maxD) { maxD = d; maxIdx = i; }
      }
      if (maxD > eps && maxIdx > 0) {
        var left = rdpSlice(arr.slice(0, maxIdx + 1));
        var right = rdpSlice(arr.slice(maxIdx));
        return left.slice(0, left.length - 1).concat(right);
      }
      return [first, last];
    }
    var half = Math.floor(pts.length / 2);
    var segA = rdpSlice(pts.slice(0, half + 1));
    var segB = rdpSlice(pts.slice(half).concat([pts[0]]));
    var merged = segA.slice(0, segA.length - 1).concat(segB.slice(0, segB.length - 1));
    return merged.length >= 3 ? merged : pts.slice(0, 4);
  }

  function splitPolygonByLine(poly, aUv, bUv) {
    if (!Array.isArray(poly) || poly.length < 3) return null;
    var dx = bUv[0] - aUv[0], dy = bUv[1] - aUv[1];
    if (Math.hypot(dx, dy) < 0.015) return null;
    function sideOf(p) { return dx * (p[1] - aUv[1]) - dy * (p[0] - aUv[0]); }
    var polyPos = [], polyNeg = [];
    for (var i = 0, n = poly.length; i < n; i++) {
      var cur = poly[i], nxt = poly[(i + 1) % n];
      var sCur = sideOf(cur), sNxt = sideOf(nxt);
      if (sCur >= -1e-7) polyPos.push(cur);
      if (sCur <= 1e-7) polyNeg.push(cur);
      if ((sCur > 1e-7 && sNxt < -1e-7) || (sCur < -1e-7 && sNxt > 1e-7)) {
        var t = sCur / (sCur - sNxt);
        var hit = [
          Math.round((cur[0] + t * (nxt[0] - cur[0])) * 10000) / 10000,
          Math.round((cur[1] + t * (nxt[1] - cur[1])) * 10000) / 10000
        ];
        polyPos.push(hit);
        polyNeg.push(hit);
      }
    }
    if (polyPos.length >= 3 && polyNeg.length >= 3) {
      return [polyPos, polyNeg];
    }
    return null;
  }

  /* ------------------------------------------------------------------ Client-Side Programmatic Floor Plan Parser */
  function parseRasterPixelsProgrammatic(rgba, w, h, origW, origH) {
    var total = w * h;
    var lum = new Uint8Array(total);
    var sat = new Uint8Array(total);
    var hist = new Uint32Array(256);

    for (var i = 0; i < total; i++) {
      var p = i * 4;
      var a = rgba[p + 3];
      var r = a < 25 ? 255 : rgba[p];
      var g = a < 25 ? 255 : rgba[p + 1];
      var b = a < 25 ? 255 : rgba[p + 2];
      var y = (77 * r + 150 * g + 29 * b) >> 8;
      var mx = Math.max(r, g, b), mn = Math.min(r, g, b);
      lum[i] = y;
      sat[i] = mx - mn;
      hist[y]++;
    }

    // Otsu global threshold clamped to architectural ink range
    var sumAll = 0;
    for (var t = 0; t < 256; t++) sumAll += t * hist[t];
    var sumB = 0, wB = 0, bestVar = -1, otsu = 165;
    for (var k = 0; k < 256; k++) {
      wB += hist[k];
      if (wB === 0) continue;
      var wF = total - wB;
      if (wF === 0) break;
      sumB += k * hist[k];
      var mB = sumB / wB;
      var mF = (sumAll - sumB) / wF;
      var between = wB * wF * (mB - mF) * (mB - mF);
      if (between > bestVar) { bestVar = between; otsu = k; }
    }
    var globalThresh = clamp(otsu, 95, 205);

    // 2D Integral image for fast O(1) adaptive window mean
    var stride = w + 1;
    var integral = new Float64Array((w + 1) * (h + 1));
    for (var yy = 0; yy < h; yy++) {
      var rowSum = 0;
      for (var xx = 0; xx < w; xx++) {
        rowSum += lum[yy * w + xx];
        integral[(yy + 1) * stride + (xx + 1)] = integral[yy * stride + (xx + 1)] + rowSum;
      }
    }

    var winR = clamp(Math.round(Math.min(w, h) / 16), 6, 18);
    var rawDark = new Uint8Array(total);
    for (var ry = 0; ry < h; ry++) {
      var y0 = Math.max(0, ry - winR), y1 = Math.min(h, ry + winR + 1);
      for (var rx = 0; rx < w; rx++) {
        var x0 = Math.max(0, rx - winR), x1 = Math.min(w, rx + winR + 1);
        var area = (x1 - x0) * (y1 - y0);
        var localMean = (integral[y1 * stride + x1] - integral[y0 * stride + x1] - integral[y1 * stride + x0] + integral[y0 * stride + x0]) / area;
        var idx = ry * w + rx;
        if (sat[idx] < 105 && (lum[idx] < globalThresh && lum[idx] < localMean - 14)) {
          rawDark[idx] = 1;
        }
      }
    }

    // Filter out small isolated text glyphs & furniture icons so only continuous architectural walls remain
    var visitedDark = new Uint8Array(total);
    var wallMask = new Uint8Array(total);
    var bfsQ = new Int32Array(total);
    var minWallSpan = Math.max(9, Math.round(Math.min(w, h) * 0.055));

    for (var sIdx = 0; sIdx < total; sIdx++) {
      if (!rawDark[sIdx] || visitedDark[sIdx]) continue;
      var qHead = 0, qTail = 0;
      bfsQ[qTail++] = sIdx;
      visitedDark[sIdx] = 1;
      var minX = w, maxX = 0, minY = h, maxY = 0;
      while (qHead < qTail) {
        var cur = bfsQ[qHead++];
        var cx = cur % w, cy = (cur / w) | 0;
        if (cx < minX) minX = cx;
        if (cx > maxX) maxX = cx;
        if (cy < minY) minY = cy;
        if (cy > maxY) maxY = cy;
        var nbs = [cur - 1, cur + 1, cur - w, cur + w, cur - w - 1, cur - w + 1, cur + w - 1, cur + w + 1];
        for (var ni = 0; ni < 8; ni++) {
          var nb = nbs[ni];
          if (nb < 0 || nb >= total || visitedDark[nb] || !rawDark[nb]) continue;
          var nx = nb % w;
          if (Math.abs(nx - cx) > 1) continue;
          visitedDark[nb] = 1;
          bfsQ[qTail++] = nb;
        }
      }
      var span = (maxX - minX + 1) + (maxY - minY + 1);
      if (span >= minWallSpan || qTail >= 26) {
        for (var m = 0; m < qTail; m++) wallMask[bfsQ[m]] = 1;
      }
    }

    // Morphological doorway gap closing: separable dilation + erosion + collinear gap bridge
    var closeR = clamp(Math.round(Math.min(w, h) * 0.024), 3, 9);
    function boxDilate(src, rad) {
      var tmp = new Uint8Array(total);
      var out = new Uint8Array(total);
      for (var py = 0; py < h; py++) {
        var rowOff = py * w;
        for (var px = 0; px < w; px++) {
          var hit = 0;
          var a0 = Math.max(0, px - rad), a1 = Math.min(w - 1, px + rad);
          for (var j = a0; j <= a1; j++) { if (src[rowOff + j]) { hit = 1; break; } }
          tmp[rowOff + px] = hit;
        }
      }
      for (var qx = 0; qx < w; qx++) {
        for (var qy = 0; qy < h; qy++) {
          var vHit = 0;
          var b0 = Math.max(0, qy - rad), b1 = Math.min(h - 1, qy + rad);
          for (var jj = b0; jj <= b1; jj++) { if (tmp[jj * w + qx]) { vHit = 1; break; } }
          out[qy * w + qx] = vHit;
        }
      }
      return out;
    }
    function boxErode(src, rad) {
      var tmp = new Uint8Array(total);
      var out = new Uint8Array(total);
      for (var py = 0; py < h; py++) {
        var rowOff = py * w;
        for (var px = 0; px < w; px++) {
          var all = 1;
          if (px - rad < 0 || px + rad >= w) {
            all = src[rowOff + px];
          } else {
            for (var j = px - rad; j <= px + rad; j++) { if (!src[rowOff + j]) { all = 0; break; } }
          }
          tmp[rowOff + px] = all;
        }
      }
      for (var qx = 0; qx < w; qx++) {
        for (var qy = 0; qy < h; qy++) {
          var vAll = 1;
          if (qy - rad < 0 || qy + rad >= h) {
            vAll = tmp[qy * w + qx];
          } else {
            for (var jj = qy - rad; jj <= qy + rad; jj++) { if (!tmp[jj * w + qx]) { vAll = 0; break; } }
          }
          out[qy * w + qx] = vAll;
        }
      }
      return out;
    }

    var closedWall = boxErode(boxDilate(wallMask, closeR), closeR);
    for (var wi = 0; wi < total; wi++) { if (wallMask[wi]) closedWall[wi] = 1; }

    // Bridge collinear horizontal & vertical doorway openings between aligned wall stubs
    var maxDoorPxX = clamp(Math.round(w * 0.135), 8, 48);
    var maxDoorPxY = clamp(Math.round(h * 0.135), 8, 48);
    var minStubPx = Math.max(4, Math.round(closeR * 0.9));
    for (var hy = 1; hy < h - 1; hy++) {
      var rOff = hy * w;
      var hx = 0;
      while (hx < w) {
        if (closedWall[rOff + hx]) { hx++; continue; }
        var gapStart = hx;
        while (hx < w && !closedWall[rOff + hx]) hx++;
        var gapLen = hx - gapStart;
        if (gapStart >= minStubPx && hx + minStubPx <= w && gapLen > 0 && gapLen <= maxDoorPxX) {
          var leftSolid = 0, rightSolid = 0;
          for (var ls = 1; ls <= minStubPx; ls++) {
            var lx = gapStart - ls;
            if (wallMask[rOff + lx] || wallMask[(hy - 1) * w + lx] || wallMask[(hy + 1) * w + lx]) leftSolid++;
          }
          for (var rs = 0; rs < minStubPx; rs++) {
            var rx2 = hx + rs;
            if (wallMask[rOff + rx2] || wallMask[(hy - 1) * w + rx2] || wallMask[(hy + 1) * w + rx2]) rightSolid++;
          }
          if (leftSolid >= minStubPx - 1 && rightSolid >= minStubPx - 1) {
            for (var fillX = gapStart; fillX < hx; fillX++) closedWall[rOff + fillX] = 1;
          }
        }
      }
    }
    for (var vx = 1; vx < w - 1; vx++) {
      var vy = 0;
      while (vy < h) {
        if (closedWall[vy * w + vx]) { vy++; continue; }
        var vStart = vy;
        while (vy < h && !closedWall[vy * w + vx]) vy++;
        var vLen = vy - vStart;
        if (vStart >= minStubPx && vy + minStubPx <= h && vLen > 0 && vLen <= maxDoorPxY) {
          var topSolid = 0, botSolid = 0;
          for (var ts = 1; ts <= minStubPx; ts++) {
            var ty2 = vStart - ts;
            if (wallMask[ty2 * w + vx] || wallMask[ty2 * w + vx - 1] || wallMask[ty2 * w + vx + 1]) topSolid++;
          }
          for (var bs = 0; bs < minStubPx; bs++) {
            var by2 = vy + bs;
            if (wallMask[by2 * w + vx] || wallMask[by2 * w + vx - 1] || wallMask[by2 * w + vx + 1]) botSolid++;
          }
          if (topSolid >= minStubPx - 1 && botSolid >= minStubPx - 1) {
            for (var fillY = vStart; fillY < vy; fillY++) closedWall[fillY * w + vx] = 1;
          }
        }
      }
    }

    // Border exterior flood-fill on closedWall
    var exterior = new Uint8Array(total);
    var extHead = 0, extTail = 0;
    for (var bx = 0; bx < w; bx++) {
      if (!closedWall[bx]) { exterior[bx] = 1; bfsQ[extTail++] = bx; }
      var botIdx = (h - 1) * w + bx;
      if (!closedWall[botIdx] && !exterior[botIdx]) { exterior[botIdx] = 1; bfsQ[extTail++] = botIdx; }
    }
    for (var by = 0; by < h; by++) {
      var lIdx = by * w, rIdx = by * w + (w - 1);
      if (!closedWall[lIdx] && !exterior[lIdx]) { exterior[lIdx] = 1; bfsQ[extTail++] = lIdx; }
      if (!closedWall[rIdx] && !exterior[rIdx]) { exterior[rIdx] = 1; bfsQ[extTail++] = rIdx; }
    }
    while (extHead < extTail) {
      var ec = bfsQ[extHead++];
      var ecx = ec % w, ecy = (ec / w) | 0;
      if (ecx > 0 && !closedWall[ec - 1] && !exterior[ec - 1]) { exterior[ec - 1] = 1; bfsQ[extTail++] = ec - 1; }
      if (ecx + 1 < w && !closedWall[ec + 1] && !exterior[ec + 1]) { exterior[ec + 1] = 1; bfsQ[extTail++] = ec + 1; }
      if (ecy > 0 && !closedWall[ec - w] && !exterior[ec - w]) { exterior[ec - w] = 1; bfsQ[extTail++] = ec - w; }
      if (ecy + 1 < h && !closedWall[ec + w] && !exterior[ec + w]) { exterior[ec + w] = 1; bfsQ[extTail++] = ec + w; }
    }

    // Connected interior room components
    var compGrid = new Int32Array(total);
    var rawComps = [];
    var minRoomArea = Math.max(36, Math.round(total * 0.011));
    var nextLabel = 1;

    for (var ci = 0; ci < total; ci++) {
      if (closedWall[ci] || exterior[ci] || compGrid[ci] !== 0) continue;
      var cHead = 0, cTail = 0;
      bfsQ[cTail++] = ci;
      compGrid[ci] = nextLabel;
      var sumX = 0, sumY = 0;
      var cMinX = w, cMaxX = 0, cMinY = h, cMaxY = 0;
      while (cHead < cTail) {
        var cc = bfsQ[cHead++];
        var ccx = cc % w, ccy = (cc / w) | 0;
        sumX += ccx; sumY += ccy;
        if (ccx < cMinX) cMinX = ccx;
        if (ccx > cMaxX) cMaxX = ccx;
        if (ccy < cMinY) cMinY = ccy;
        if (ccy > cMaxY) cMaxY = ccy;
        if (ccx > 0 && !closedWall[cc - 1] && !exterior[cc - 1] && compGrid[cc - 1] === 0) { compGrid[cc - 1] = nextLabel; bfsQ[cTail++] = cc - 1; }
        if (ccx + 1 < w && !closedWall[cc + 1] && !exterior[cc + 1] && compGrid[cc + 1] === 0) { compGrid[cc + 1] = nextLabel; bfsQ[cTail++] = cc + 1; }
        if (ccy > 0 && !closedWall[cc - w] && !exterior[cc - w] && compGrid[cc - w] === 0) { compGrid[cc - w] = nextLabel; bfsQ[cTail++] = cc - w; }
        if (ccy + 1 < h && !closedWall[cc + w] && !exterior[cc + w] && compGrid[cc + w] === 0) { compGrid[cc + w] = nextLabel; bfsQ[cTail++] = cc + w; }
      }
      if (cTail >= minRoomArea && cTail < total * 0.90) {
        rawComps.push({
          rawLabel: nextLabel,
          area: cTail,
          cx: sumX / cTail,
          cy: sumY / cTail,
          minX: cMinX,
          maxX: cMaxX,
          minY: cMinY,
          maxY: cMaxY
        });
      }
      nextLabel++;
    }

    rawComps.sort(function (a, b) { return b.area - a.area; });
    rawComps = rawComps.slice(0, 18);

    // Remap kept room labels to 1..N and trace outer boundary contours (Moore-Neighbor trace + RDP)
    var labelRemap = {};
    rawComps.forEach(function (rc, idx) { labelRemap[rc.rawLabel] = idx + 1; });
    var roomGrid = new Int32Array(total);
    for (var gi = 0; gi < total; gi++) {
      var rl = labelRemap[compGrid[gi]] || 0;
      roomGrid[gi] = rl;
    }

    // Expand roomGrid up to closeR steps into non-wallMask pixels so polygons hug inner wall faces
    for (var step = 0; step < closeR; step++) {
      var nextGrid = new Int32Array(roomGrid);
      for (var gy = 1; gy < h - 1; gy++) {
        for (var gx = 1; gx < w - 1; gx++) {
          var gIdx = gy * w + gx;
          if (roomGrid[gIdx] !== 0 || wallMask[gIdx] || exterior[gIdx]) continue;
          var nbVal = roomGrid[gIdx - 1] || roomGrid[gIdx + 1] || roomGrid[gIdx - w] || roomGrid[gIdx + w];
          if (nbVal > 0) nextGrid[gIdx] = nbVal;
        }
      }
      roomGrid = nextGrid;
    }

    function traceRoomContourUv(roomNum, rc) {
      var startX = -1, startY = -1;
      for (var ty = Math.max(0, rc.minY - closeR); ty <= Math.min(h - 1, rc.maxY + closeR); ty++) {
        for (var tx = Math.max(0, rc.minX - closeR); tx <= Math.min(w - 1, rc.maxX + closeR); tx++) {
          if (roomGrid[ty * w + tx] === roomNum) { startX = tx; startY = ty; break; }
        }
        if (startX >= 0) break;
      }
      if (startX < 0) {
        return [
          [rc.minX / w, rc.minY / h],
          [(rc.maxX + 1) / w, rc.minY / h],
          [(rc.maxX + 1) / w, (rc.maxY + 1) / h],
          [rc.minX / w, (rc.maxY + 1) / h]
        ];
      }

      // Clockwise 8-neighbor offsets starting from West
      var dirs = [[-1, 0], [-1, -1], [0, -1], [1, -1], [1, 0], [1, 1], [0, 1], [-1, 1]];
      var contour = [];
      var curX = startX, curY = startY, backDir = 0;
      var maxIter = (w + h) * 6;
      for (var it = 0; it < maxIter; it++) {
        contour.push([
          clamp(Math.round(((curX + 0.5) / w) * 10000) / 10000, 0, 1),
          clamp(Math.round(((curY + 0.5) / h) * 10000) / 10000, 0, 1)
        ]);
        var foundNext = false;
        for (var d = 0; d < 8; d++) {
          var dirIdx = (backDir + 1 + d) % 8;
          var nx = curX + dirs[dirIdx][0];
          var ny = curY + dirs[dirIdx][1];
          if (nx >= 0 && nx < w && ny >= 0 && ny < h && roomGrid[ny * w + nx] === roomNum) {
            curX = nx;
            curY = ny;
            backDir = (dirIdx + 4) % 8;
            foundNext = true;
            break;
          }
        }
        if (!foundNext || (curX === startX && curY === startY && contour.length > 4)) break;
      }
      var simplified = simplifyPolygonRdp(contour, 0.0065);
      if (simplified.length < 3) {
        return [
          [rc.minX / w, rc.minY / h],
          [(rc.maxX + 1) / w, rc.minY / h],
          [(rc.maxX + 1) / w, (rc.maxY + 1) / h],
          [rc.minX / w, (rc.maxY + 1) / h]
        ];
      }
      return simplified;
    }

    var rooms = rawComps.map(function (rc, idx) {
      var rNum = idx + 1;
      var polyUv = traceRoomContourUv(rNum, rc);
      var centUv = [
        clamp(Math.round(((rc.cx + 0.5) / w) * 10000) / 10000, 0.01, 0.99),
        clamp(Math.round(((rc.cy + 0.5) / h) * 10000) / 10000, 0.01, 0.99)
      ];
      if (!pointInPolygonUv(centUv[0], centUv[1], polyUv)) {
        centUv = polygonCentroidUv(polyUv);
      }
      return {
        id: 'r' + rNum,
        label: L3('Section ' + rNum, '分区 ' + rNum, 'Zona ' + rNum),
        roomType: 'room',
        polygonUv: polyUv,
        centroidUv: centUv,
        dimensionsText: ''
      };
    });

    // Extract doorway openings where closedWall bridged an open wallMask gap between two rooms (or exterior entry)
    var doorways = [];
    var bridgeVisited = new Uint8Array(total);
    var dSeq = 1;
    for (var bi = 0; bi < total; bi++) {
      if (!closedWall[bi] || wallMask[bi] || bridgeVisited[bi]) continue;
      var bHead = 0, bTail = 0;
      bfsQ[bTail++] = bi;
      bridgeVisited[bi] = 1;
      var touchRooms = {};
      var touchExt = false;
      var bMinX = w, bMaxX = 0, bMinY = h, bMaxY = 0;
      while (bHead < bTail) {
        var bc = bfsQ[bHead++];
        var bcx = bc % w, bcy = (bc / w) | 0;
        if (bcx < bMinX) bMinX = bcx;
        if (bcx > bMaxX) bMaxX = bcx;
        if (bcy < bMinY) bMinY = bcy;
        if (bcy > bMaxY) bMaxY = bcy;
        var adj = [bc - 1, bc + 1, bc - w, bc + w];
        for (var ai = 0; ai < 4; ai++) {
          var an = adj[ai];
          if (an < 0 || an >= total) continue;
          if (Math.abs((an % w) - bcx) > 1) continue;
          if (roomGrid[an] > 0) touchRooms['r' + roomGrid[an]] = (touchRooms['r' + roomGrid[an]] || 0) + 1;
          if (exterior[an]) touchExt = true;
          if (closedWall[an] && !wallMask[an] && !bridgeVisited[an]) {
            bridgeVisited[an] = 1;
            bfsQ[bTail++] = an;
          }
        }
      }
      var rKeys = Object.keys(touchRooms).sort(function (ka, kb) { return touchRooms[kb] - touchRooms[ka]; });
      if (rKeys.length >= 2 || (rKeys.length === 1 && touchExt && bTail >= 4)) {
        var spanX = bMaxX - bMinX + 1, spanY = bMaxY - bMinY + 1;
        var sUv, eUv;
        if (spanX >= spanY) {
          var midV = ((bMinY + bMaxY + 1) * 0.5) / h;
          sUv = [bMinX / w, midV];
          eUv = [(bMaxX + 1) / w, midV];
        } else {
          var midU = ((bMinX + bMaxX + 1) * 0.5) / w;
          sUv = [midU, bMinY / h];
          eUv = [midU, (bMaxY + 1) / h];
        }
        var dLenUv = Math.hypot(eUv[0] - sUv[0], eUv[1] - sUv[1]);
        if (dLenUv >= 0.018 && dLenUv <= 0.22 && doorways.length < 32) {
          doorways.push({
            id: 'd' + (dSeq++),
            startUv: [Math.round(sUv[0] * 10000) / 10000, Math.round(sUv[1] * 10000) / 10000],
            endUv: [Math.round(eUv[0] * 10000) / 10000, Math.round(eUv[1] * 10000) / 10000],
            roomA: rKeys[0],
            roomB: rKeys[1] || 'exterior'
          });
        }
      }
    }

    // Extract architectural wall segments from polygon edges + exterior classification
    var walls = deriveWallsFromRooms(rooms, exterior, w, h);

    return {
      widthPx: origW || w,
      heightPx: origH || h,
      rooms: rooms,
      walls: walls,
      doorways: doorways
    };
  }

  function deriveWallsFromRooms(rooms, exteriorMask, gridW, gridH) {
    var segs = [];
    var wSeq = 1;
    function quantKey(a, b) {
      var ax = Math.round(a[0] * 120), ay = Math.round(a[1] * 120);
      var bx = Math.round(b[0] * 120), by = Math.round(b[1] * 120);
      return (ax < bx || (ax === bx && ay <= by))
        ? (ax + ',' + ay + ':' + bx + ',' + by)
        : (bx + ',' + by + ':' + ax + ',' + ay);
    }
    var seen = {};
    (rooms || []).forEach(function (rm) {
      var poly = rm && rm.polygonUv;
      if (!Array.isArray(poly) || poly.length < 3) return;
      for (var i = 0; i < poly.length; i++) {
        var p0 = poly[i], p1 = poly[(i + 1) % poly.length];
        var len = Math.hypot(p1[0] - p0[0], p1[1] - p0[1]);
        if (len < 0.02) continue;
        var k = quantKey(p0, p1);
        if (seen[k]) {
          seen[k].shared = true;
          seen[k].isExterior = false;
          continue;
        }
        var isExt = true;
        if (exteriorMask && gridW > 0 && gridH > 0) {
          var mx = clamp(Math.round(((p0[0] + p1[0]) * 0.5) * gridW), 0, gridW - 1);
          var my = clamp(Math.round(((p0[1] + p1[1]) * 0.5) * gridH), 0, gridH - 1);
          var nx = -(p1[1] - p0[1]) / len, ny = (p1[0] - p0[0]) / len;
          var hitExt = false;
          for (var step = -5; step <= 5; step += 2) {
            var sx = clamp(Math.round(mx + nx * step), 0, gridW - 1);
            var sy = clamp(Math.round(my + ny * step), 0, gridH - 1);
            if (exteriorMask[sy * gridW + sx]) { hitExt = true; break; }
          }
          isExt = hitExt;
        }
        var entry = {
          id: 'w' + (wSeq++),
          startUv: [p0[0], p0[1]],
          endUv: [p1[0], p1[1]],
          thicknessUv: isExt ? 0.014 : 0.010,
          isExterior: isExt
        };
        seen[k] = entry;
        segs.push(entry);
      }
    });
    return segs.slice(0, 96);
  }

  function analyzeFloorPlanImageProgrammatic(imageUrl) {
    return new Promise(function (resolve, reject) {
      if (!imageUrl) { reject(new Error('Missing floor plan image URL')); return; }
      var img = new Image();
      img.crossOrigin = 'anonymous';
      img.onload = function () {
        try {
          var origW = img.naturalWidth || img.width || 800;
          var origH = img.naturalHeight || img.height || 600;
          var maxDim = 320;
          var scale = Math.min(1, maxDim / Math.max(origW, origH, 1));
          var w = Math.max(64, Math.round(origW * scale));
          var h = Math.max(64, Math.round(origH * scale));
          var cvs = document.createElement('canvas');
          cvs.width = w;
          cvs.height = h;
          var ctx = cvs.getContext('2d', { willReadFrequently: true });
          ctx.fillStyle = '#ffffff';
          ctx.fillRect(0, 0, w, h);
          ctx.drawImage(img, 0, 0, w, h);
          var imgData = ctx.getImageData(0, 0, w, h);
          var geom = parseRasterPixelsProgrammatic(imgData.data, w, h, origW, origH);
          resolve(geom);
        } catch (err) {
          reject(err);
        }
      };
      img.onerror = function () {
        reject(new Error('Could not load floor plan image pixels'));
      };
      img.src = imageUrl;
    });
  }

  /* ------------------------------------------------------------------ Deterministic Client Photo Matcher */
  function matchPhotosProgrammatic(rooms, photos, fpMediaId) {
    if (!Array.isArray(rooms) || !rooms.length || !Array.isArray(photos)) return [];
    var placements = [];
    var perRoomCount = {};

    function normWords(s) {
      return String(s || '').toLowerCase().replace(/[^a-z0-9\u4e00-\u9fa5]+/g, ' ').trim();
    }

    photos.forEach(function (ph) {
      if (!ph || !ph.id || ph.id === fpMediaId) return;
      var cat = String(ph.category || '').toLowerCase();
      if (cat === 'floorplan' || cat === 'aerial') return;
      var text = normWords((ph.roomTag || '') + ' ' + (ph.caption || ''));
      if (!text || /\b(exterior|front yard|street|curb|satellite|aerial|pool|clubhouse)\b/.test(text)) return;

      var bestRoom = null, bestScore = 0;
      rooms.forEach(function (rm) {
        var rLbl = normWords(rm.label);
        var rKey = classifyRoomPaletteKey(rm);
        var pKey = classifyRoomPaletteKey({ label: text, roomType: text });
        var score = 0;
        if (rLbl && text.indexOf(rLbl) >= 0) score = 0.90;
        else if (rLbl && rLbl.indexOf(text) >= 0 && text.length >= 4) score = 0.84;
        else if (rKey !== 'other' && rKey === pKey) score = 0.76;
        if (score > bestScore) { bestScore = score; bestRoom = rm; }
      });

      if (bestRoom && bestScore >= 0.60) {
        var idxInRoom = perRoomCount[bestRoom.id] || 0;
        perRoomCount[bestRoom.id] = idxInRoom + 1;
        var cent = bestRoom.centroidUv || [0.5, 0.5];
        var angleStep = (idxInRoom * 115 + 35) % 360;
        var offsetR = idxInRoom === 0 ? 0.0 : 0.025;
        var camU = clamp(cent[0] - Math.sin(degToRad(angleStep)) * offsetR, 0.03, 0.97);
        var camV = clamp(cent[1] + Math.cos(degToRad(angleStep)) * offsetR, 0.03, 0.97);
        placements.push({
          mediaId: ph.id,
          primaryRoomId: bestRoom.id,
          visibleRoomIds: [bestRoom.id],
          cameraUv: [Math.round(camU * 10000) / 10000, Math.round(camV * 10000) / 10000],
          yawDeg: angleStep,
          fovDeg: ph.isPano360 ? 100 : 84,
          confidence: bestScore,
          source: 'programmatic'
        });
      }
    });
    return placements;
  }

  /* ------------------------------------------------------------------ Data Access & Backend API Sync */
  function allGalleryItems() {
    var wm = window.OpenEstateWalkinMedia;
    if (wm && typeof wm.getPhotos === 'function') {
      var list = wm.getPhotos();
      if (Array.isArray(list) && list.length) return list;
    }
    var rep = getRep();
    var pm = (rep && rep.propertyMedia && Array.isArray(rep.propertyMedia.items)) ? rep.propertyMedia.items : [];
    return pm.slice();
  }

  function isFloorplanCandidateItem(it) {
    if (!it) return false;
    var cat = String(it.category || '').toLowerCase();
    if (cat === 'floorplan') return true;
    var txt = String((it.roomTag || '') + ' ' + (it.caption || '') + ' ' + (it.url || '')).toLowerCase();
    return /floor[\s_-]*plan|blueprint|\bplat\b|户型|plano de planta/.test(txt);
  }

  function activeFloorPlan() {
    if (!st.floorPlans.length) return null;
    for (var i = 0; i < st.floorPlans.length; i++) {
      if (st.floorPlans[i].id === st.activeFpId) return st.floorPlans[i];
    }
    st.activeFpId = st.floorPlans[0].id;
    return st.floorPlans[0];
  }

  function normalizeFloorPlanEntry(fp, idx) {
    if (!fp || typeof fp !== 'object') return null;
    var rooms = Array.isArray(fp.rooms) ? fp.rooms.map(function (r, rIdx) {
      var poly = Array.isArray(r.polygonUv) ? r.polygonUv : [];
      var cent = (Array.isArray(r.centroidUv) && r.centroidUv.length >= 2) ? r.centroidUv : polygonCentroidUv(poly);
      return {
        id: String(r.id || ('r' + (rIdx + 1))),
        label: String(r.label || ('Section ' + (rIdx + 1))),
        roomType: String(r.roomType || 'room'),
        polygonUv: poly,
        centroidUv: [Number(cent[0] || 0.5), Number(cent[1] || 0.5)],
        dimensionsText: String(r.dimensionsText || '')
      };
    }) : [];
    var walls = Array.isArray(fp.walls) && fp.walls.length
      ? fp.walls
      : deriveWallsFromRooms(rooms, null, 0, 0);
    var doorways = Array.isArray(fp.doorways) ? fp.doorways : [];
    var placements = Array.isArray(fp.photoPlacements) ? fp.photoPlacements.filter(function (pp) {
      return pp && pp.mediaId && (!isN(pp.confidence) || pp.confidence >= 0.60 || pp.source === 'manual');
    }).map(function (pp) {
      var cuv = (Array.isArray(pp.cameraUv) && pp.cameraUv.length >= 2) ? pp.cameraUv : [0.5, 0.5];
      return {
        mediaId: String(pp.mediaId),
        primaryRoomId: pp.primaryRoomId ? String(pp.primaryRoomId) : '',
        visibleRoomIds: Array.isArray(pp.visibleRoomIds) ? pp.visibleRoomIds.slice() : [],
        cameraUv: [clamp(Number(cuv[0] || 0.5), 0, 1), clamp(Number(cuv[1] || 0.5), 0, 1)],
        yawDeg: normalizeAngleDeg(Number(pp.yawDeg || 0)),
        fovDeg: clamp(Number(pp.fovDeg || 84), 45, 125),
        confidence: isN(pp.confidence) ? pp.confidence : 0.85,
        source: String(pp.source || 'programmatic')
      };
    }) : [];

    var wPx = Math.max(100, Number(fp.widthPx || 1000));
    var hPx = Math.max(100, Number(fp.heightPx || 750));
    return {
      id: String(fp.id || ('fp-' + ((idx || 0) + 1))),
      mediaId: String(fp.mediaId || ''),
      imageUrl: String(fp.imageUrl || ''),
      title: String(fp.title || L3('Level ' + ((fp.levelIndex || 0) + 1) + ' Floor Plan', '第 ' + ((fp.levelIndex || 0) + 1) + ' 层户型图', 'Plano Nivel ' + ((fp.levelIndex || 0) + 1))),
      levelIndex: Number(fp.levelIndex || 0),
      widthPx: wPx,
      heightPx: hPx,
      metersPerUvX: Number(fp.metersPerUvX || 0),
      metersPerUvY: Number(fp.metersPerUvY || 0),
      scaleConfidence: String(fp.scaleConfidence || 'schematic'),
      analysisMethod: String(fp.analysisMethod || 'programmatic'),
      rooms: rooms,
      walls: walls,
      doorways: doorways,
      photoPlacements: placements,
      updatedAt: fp.updatedAt || ''
    };
  }

  function adoptFloorPlansList(rawList) {
    if (!Array.isArray(rawList)) return;
    var normalized = [];
    rawList.forEach(function (entry, i) {
      var clean = normalizeFloorPlanEntry(entry, i);
      if (clean && clean.imageUrl) normalized.push(clean);
    });
    st.floorPlans = normalized;
    var fp = activeFloorPlan();
    if (fp) {
      ensureSelectionDefaults(fp);
    }
    syncTabBadge();
    decorateFloorplanBentoTiles();
    if (st.active) {
      renderFloorplanStage();
    }
  }

  function ensureSelectionDefaults(fp) {
    if (!fp) return;
    var hasActiveRoom = fp.rooms.some(function (r) { return r.id === st.activeRoomId; });
    if (!hasActiveRoom) {
      var firstWithPhotos = null;
      for (var i = 0; i < fp.rooms.length; i++) {
        var rid = fp.rooms[i].id;
        if (fp.photoPlacements.some(function (p) { return p.primaryRoomId === rid; })) {
          firstWithPhotos = rid;
          break;
        }
      }
      st.activeRoomId = firstWithPhotos || (fp.rooms[0] ? fp.rooms[0].id : '');
    }
    var roomPhotos = placementsForRoom(fp, st.activeRoomId);
    if (roomPhotos.length) {
      if (!roomPhotos.some(function (p) { return p.mediaId === st.activeMediaId; })) {
        st.activeMediaId = roomPhotos[0].mediaId;
      }
    } else if (fp.photoPlacements.length && !fp.photoPlacements.some(function (p) { return p.mediaId === st.activeMediaId; })) {
      st.activeMediaId = fp.photoPlacements[0].mediaId;
    }
    syncFrustumTargetFromActivePhoto(fp, false);
  }

  function syncFromEmbeddedReport() {
    var rep = getRep();
    if (!rep) return;
    var embedded = (rep.propertyMedia && Array.isArray(rep.propertyMedia.floorPlans) && rep.propertyMedia.floorPlans) ||
      (Array.isArray(rep.floorPlans) && rep.floorPlans) ||
      null;
    if (embedded && embedded.length && !st.floorPlans.length) {
      adoptFloorPlansList(embedded);
    }
  }

  function fetchFloorPlansFromServer() {
    if (!st.slug || !isLiveHttpPage()) return Promise.resolve(null);
    return fetch('/api/media/' + encodeURIComponent(st.slug), {
      headers: { Accept: 'application/json' },
      credentials: 'same-origin',
      cache: 'no-store'
    })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (j) {
        if (j && Array.isArray(j.floorPlans)) {
          adoptFloorPlansList(j.floorPlans);
          return j;
        }
        return fetch('/api/media/' + encodeURIComponent(st.slug) + '/manifest', {
          headers: { Accept: 'application/json' },
          credentials: 'same-origin',
          cache: 'no-store'
        }).then(function (r2) { return r2.ok ? r2.json() : null; }).then(function (j2) {
          if (j2 && Array.isArray(j2.floorPlans)) {
            adoptFloorPlansList(j2.floorPlans);
          }
          return j2;
        });
      })
      .catch(function () { return null; });
  }

  function triggerAnalyzeAndMap(mediaIdOverride) {
    if (st.analyzing) return Promise.resolve(null);
    var items = allGalleryItems();
    var targetMediaId = mediaIdOverride || st.selectedCandidateMediaId || '';
    var mediaItem = null;
    for (var i = 0; i < items.length; i++) {
      if (items[i] && items[i].id === targetMediaId) { mediaItem = items[i]; break; }
    }
    if (!mediaItem) {
      for (var k = 0; k < items.length; k++) {
        if (isFloorplanCandidateItem(items[k])) { mediaItem = items[k]; targetMediaId = mediaItem.id; break; }
      }
    }
    if (!mediaItem && items.length) {
      mediaItem = items[0];
      targetMediaId = mediaItem.id;
    }
    if (!mediaItem) {
      st.statusErr = true;
      st.statusMsg = L3('Upload a floor plan image first to analyze room sections.', '请先上传一张户型平面图再执行分区解析。', 'Suba primero un plano de planta para analizar las zonas.');
      renderFloorplanStage();
      return Promise.resolve(null);
    }

    st.analyzing = true;
    st.statusErr = false;
    st.statusMsg = L3('Parsing floor plan walls, doorways & room sections…', '正在通过几何视觉解析墙体、门洞与房间分区…', 'Analizando muros, puertas y zonas del plano…');
    renderFloorplanStage();

    var imgSrc = mediaItem.url || mediaItem.thumbUrl || '';
    return analyzeFloorPlanImageProgrammatic(imgSrc)
      .catch(function () { return null; })
      .then(function (clientGeom) {
        if (!st.slug || !isLiveHttpPage()) {
          var localRooms = (clientGeom && clientGeom.rooms && clientGeom.rooms.length) ? clientGeom.rooms : [
            { id: 'r1', label: 'Section 1', roomType: 'room', polygonUv: [[0.06, 0.08], [0.52, 0.08], [0.52, 0.92], [0.06, 0.92]], centroidUv: [0.29, 0.50], dimensionsText: '' },
            { id: 'r2', label: 'Section 2', roomType: 'room', polygonUv: [[0.52, 0.08], [0.94, 0.08], [0.94, 0.92], [0.52, 0.92]], centroidUv: [0.73, 0.50], dimensionsText: '' }
          ];
          var localEntry = normalizeFloorPlanEntry({
            id: 'fp-local-' + Date.now(),
            mediaId: targetMediaId,
            imageUrl: imgSrc,
            title: mediaItem.roomTag || L3('Floor Plan', '户型平面图', 'Plano de Planta'),
            levelIndex: 0,
            widthPx: (clientGeom && clientGeom.widthPx) || mediaItem.width || 1000,
            heightPx: (clientGeom && clientGeom.heightPx) || mediaItem.height || 750,
            metersPerUvX: 0,
            metersPerUvY: 0,
            scaleConfidence: 'schematic',
            analysisMethod: 'programmatic_client',
            rooms: localRooms,
            walls: (clientGeom && clientGeom.walls) || [],
            doorways: (clientGeom && clientGeom.doorways) || [],
            photoPlacements: matchPhotosProgrammatic(localRooms, items, targetMediaId)
          }, 0);
          st.analyzing = false;
          st.activeFpId = localEntry.id;
          st.statusErr = false;
          st.statusMsg = L3('Parsed ' + localEntry.rooms.length + ' interactive floor plan sections.', '已解析出 ' + localEntry.rooms.length + ' 个可交互房间分区。', 'Se analizaron ' + localEntry.rooms.length + ' zonas interactivas.');
          adoptFloorPlansList([localEntry].concat(st.floorPlans));
          return localEntry;
        }

        var payload = {
          mediaId: targetMediaId,
          useLlm: Boolean(st.useLlm)
        };
        if (clientGeom && Array.isArray(clientGeom.rooms) && clientGeom.rooms.length) {
          payload.clientGeometry = clientGeom;
        }

        return fetch('/api/media/' + encodeURIComponent(st.slug) + '/floorplan/analyze', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
          credentials: 'same-origin',
          body: JSON.stringify(payload)
        })
          .then(function (r) { return r.json().then(function (j) { return { ok: r.ok, body: j }; }); })
          .then(function (res) {
            st.analyzing = false;
            if (res.ok && res.body && res.body.ok && res.body.floorPlan) {
              var list = Array.isArray(res.body.floorPlans) ? res.body.floorPlans : [res.body.floorPlan];
              st.activeFpId = res.body.floorPlan.id;
              st.statusErr = false;
              st.statusMsg = L3(
                'Mapped ' + (res.body.floorPlan.rooms ? res.body.floorPlan.rooms.length : 0) + ' sections & ' + (res.body.floorPlan.photoPlacements ? res.body.floorPlan.photoPlacements.length : 0) + ' interior photos.',
                '已完成 ' + (res.body.floorPlan.rooms ? res.body.floorPlan.rooms.length : 0) + ' 个房间分区与 ' + (res.body.floorPlan.photoPlacements ? res.body.floorPlan.photoPlacements.length : 0) + ' 张室内实拍配准。',
                'Se mapearon ' + (res.body.floorPlan.rooms ? res.body.floorPlan.rooms.length : 0) + ' zonas y ' + (res.body.floorPlan.photoPlacements ? res.body.floorPlan.photoPlacements.length : 0) + ' fotos interiores.'
              );
              adoptFloorPlansList(list);
              return res.body.floorPlan;
            }
            // Fallback to immediate programmatic client geometry if server route is unavailable
            if (clientGeom && clientGeom.rooms && clientGeom.rooms.length) {
              var fallbackEntry = normalizeFloorPlanEntry({
                id: 'fp-prog-' + Date.now(),
                mediaId: targetMediaId,
                imageUrl: imgSrc,
                title: mediaItem.roomTag || L3('Floor Plan', '户型平面图', 'Plano de Planta'),
                levelIndex: 0,
                widthPx: clientGeom.widthPx,
                heightPx: clientGeom.heightPx,
                scaleConfidence: 'schematic',
                analysisMethod: 'programmatic_client',
                rooms: clientGeom.rooms,
                walls: clientGeom.walls,
                doorways: clientGeom.doorways,
                photoPlacements: matchPhotosProgrammatic(clientGeom.rooms, items, targetMediaId)
              }, 0);
              st.activeFpId = fallbackEntry.id;
              st.statusErr = false;
              st.statusMsg = L3('Programmatic layout segmentation ready.', '平面图几何分区已就绪。', 'Segmentación geométrica lista.');
              adoptFloorPlansList([fallbackEntry].concat(st.floorPlans));
              return fallbackEntry;
            }
            st.statusErr = true;
            st.statusMsg = (res.body && res.body.error) || L3('Could not analyze floor plan image.', '无法解析该户型平面图。', 'No se pudo analizar el plano.');
            renderFloorplanStage();
            return null;
          })
          .catch(function () {
            st.analyzing = false;
            if (clientGeom && clientGeom.rooms && clientGeom.rooms.length) {
              var offlineFp = normalizeFloorPlanEntry({
                id: 'fp-prog-' + Date.now(),
                mediaId: targetMediaId,
                imageUrl: imgSrc,
                title: mediaItem.roomTag || L3('Floor Plan', '户型平面图', 'Plano de Planta'),
                levelIndex: 0,
                widthPx: clientGeom.widthPx,
                heightPx: clientGeom.heightPx,
                scaleConfidence: 'schematic',
                analysisMethod: 'programmatic_client',
                rooms: clientGeom.rooms,
                walls: clientGeom.walls,
                doorways: clientGeom.doorways,
                photoPlacements: matchPhotosProgrammatic(clientGeom.rooms, items, targetMediaId)
              }, 0);
              st.activeFpId = offlineFp.id;
              adoptFloorPlansList([offlineFp].concat(st.floorPlans));
              return offlineFp;
            }
            st.statusErr = true;
            st.statusMsg = L3('Network error during floor plan analysis.', '解析户型图时网络异常。', 'Error de red al analizar el plano.');
            renderFloorplanStage();
            return null;
          });
      });
  }

  function saveFloorPlanEdits() {
    var fp = activeFloorPlan();
    if (!fp || st.savingEdits) return;
    if (!st.slug || !isLiveHttpPage()) {
      st.dirtyEdits = false;
      st.statusErr = false;
      st.statusMsg = L3('Saved pin & section updates.', '已更新机位与房间分区。', 'Posiciones y zonas actualizadas.');
      renderFloorplanStage();
      return;
    }
    st.savingEdits = true;
    renderFloorplanStage();
    fetch('/api/media/' + encodeURIComponent(st.slug) + '/floorplan/' + encodeURIComponent(fp.id), {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
      credentials: 'same-origin',
      body: JSON.stringify({
        title: fp.title,
        rooms: fp.rooms,
        walls: fp.walls,
        doorways: fp.doorways,
        photoPlacements: fp.photoPlacements
      })
    })
      .then(function (r) { return r.json().then(function (j) { return { ok: r.ok, body: j }; }); })
      .then(function (res) {
        st.savingEdits = false;
        if (res.ok && res.body && res.body.ok && res.body.floorPlan) {
          var updated = normalizeFloorPlanEntry(res.body.floorPlan, 0);
          st.floorPlans = st.floorPlans.map(function (x) { return x.id === fp.id ? updated : x; });
          st.dirtyEdits = false;
          st.statusErr = false;
          st.statusMsg = L3('Saved floor plan pins & room sections.', '已保存平面图机位与房间分区。', 'Pines y zonas guardados.');
        } else {
          st.statusErr = true;
          st.statusMsg = (res.body && res.body.error) || L3('Could not save floor plan edits.', '保存失败。', 'No se pudo guardar.');
        }
        renderFloorplanStage();
      })
      .catch(function () {
        st.savingEdits = false;
        st.statusErr = true;
        st.statusMsg = L3('Network error while saving floor plan.', '保存时网络异常。', 'Error de red al guardar.');
        renderFloorplanStage();
      });
  }

  function deleteActiveFloorPlan() {
    var fp = activeFloorPlan();
    if (!fp) return;
    if (!st.slug || !isLiveHttpPage()) {
      st.floorPlans = st.floorPlans.filter(function (x) { return x.id !== fp.id; });
      st.activeFpId = st.floorPlans[0] ? st.floorPlans[0].id : '';
      renderFloorplanStage();
      return;
    }
    fetch('/api/media/' + encodeURIComponent(st.slug) + '/floorplan/' + encodeURIComponent(fp.id), {
      method: 'DELETE',
      headers: { Accept: 'application/json' },
      credentials: 'same-origin'
    })
      .then(function () {
        st.floorPlans = st.floorPlans.filter(function (x) { return x.id !== fp.id; });
        st.activeFpId = st.floorPlans[0] ? st.floorPlans[0].id : '';
        st.editMode = false;
        st.statusMsg = '';
        syncTabBadge();
        renderFloorplanStage();
      })
      .catch(function () {});
  }

  /* ------------------------------------------------------------------ Room & Photo Helpers */
  function placementsForRoom(fp, roomId) {
    if (!fp || !Array.isArray(fp.photoPlacements)) return [];
    if (!roomId) return fp.photoPlacements.slice();
    var primary = fp.photoPlacements.filter(function (p) { return p.primaryRoomId === roomId; });
    var secondary = fp.photoPlacements.filter(function (p) {
      return p.primaryRoomId !== roomId && Array.isArray(p.visibleRoomIds) && p.visibleRoomIds.indexOf(roomId) >= 0;
    });
    return primary.concat(secondary);
  }

  function unmappedGalleryPhotos(fp) {
    var items = allGalleryItems();
    var mapped = {};
    if (fp && Array.isArray(fp.photoPlacements)) {
      fp.photoPlacements.forEach(function (p) { if (p && p.mediaId) mapped[p.mediaId] = 1; });
    }
    return items.filter(function (it) {
      if (!it || !it.id) return false;
      if (fp && it.id === fp.mediaId) return false;
      var cat = String(it.category || '').toLowerCase();
      if (cat === 'floorplan' || cat === 'aerial') return false;
      return !mapped[it.id];
    });
  }

  function findGalleryItemById(mediaId) {
    var items = allGalleryItems();
    for (var i = 0; i < items.length; i++) {
      if (items[i] && items[i].id === mediaId) return items[i];
    }
    return null;
  }

  function findPlacementForMedia(fp, mediaId) {
    if (!fp || !mediaId) return null;
    for (var i = 0; i < fp.photoPlacements.length; i++) {
      if (fp.photoPlacements[i].mediaId === mediaId) return fp.photoPlacements[i];
    }
    return null;
  }

  /* ------------------------------------------------------------------ 2D Animated Camera Frustum Cone */
  function buildFrustumSvgPath(u, v, yawDeg, fovDeg, radiusSvg) {
    var cx = u * 1000, cy = v * 1000;
    var halfFov = clamp((fovDeg || 84) * 0.5, 18, 65);
    var r = radiusSvg || 155;
    var startA = yawDeg - halfFov;
    var endA = yawDeg + halfFov;
    var steps = 10;
    var d = 'M ' + cx.toFixed(1) + ' ' + cy.toFixed(1);
    for (var i = 0; i <= steps; i++) {
      var a = degToRad(startA + ((endA - startA) * i) / steps);
      var px = cx + Math.sin(a) * r;
      var py = cy - Math.cos(a) * r;
      d += ' L ' + px.toFixed(1) + ' ' + py.toFixed(1);
    }
    d += ' Z';
    return d;
  }

  function applyFrustumDomImmediate() {
    var fa = st.frustumAnim;
    var grp = byId('fpFrustumGroup');
    if (!grp) return;
    if (!fa.visible) {
      grp.style.display = 'none';
      return;
    }
    grp.style.display = '';
    var pathEl = byId('fpFrustumPath');
    var axisEl = byId('fpFrustumAxis');
    var dotEl = byId('fpFrustumDot');
    var cx = fa.curU * 1000, cy = fa.curV * 1000;
    var rad = degToRad(fa.curYaw);
    var tipX = cx + Math.sin(rad) * 105;
    var tipY = cy - Math.cos(rad) * 105;
    if (pathEl) pathEl.setAttribute('d', buildFrustumSvgPath(fa.curU, fa.curV, fa.curYaw, fa.curFov, 165));
    if (axisEl) {
      axisEl.setAttribute('x1', cx.toFixed(1));
      axisEl.setAttribute('y1', cy.toFixed(1));
      axisEl.setAttribute('x2', tipX.toFixed(1));
      axisEl.setAttribute('y2', tipY.toFixed(1));
    }
    if (dotEl) {
      dotEl.setAttribute('cx', cx.toFixed(1));
      dotEl.setAttribute('cy', cy.toFixed(1));
    }
  }

  function syncFrustumTargetFromActivePhoto(fp, animate) {
    var fa = st.frustumAnim;
    var pl = findPlacementForMedia(fp, st.activeMediaId);
    if (!pl) {
      fa.visible = false;
      applyFrustumDomImmediate();
      return;
    }
    fa.visible = true;
    fa.targetU = pl.cameraUv[0];
    fa.targetV = pl.cameraUv[1];
    fa.targetYaw = pl.yawDeg;
    fa.targetFov = pl.fovDeg || 84;
    if (!animate) {
      fa.curU = fa.targetU;
      fa.curV = fa.targetV;
      fa.curYaw = fa.targetYaw;
      fa.curFov = fa.targetFov;
      applyFrustumDomImmediate();
      return;
    }
    if (fa.rafId) return;
    fa.rafId = window.requestAnimationFrame(function tickFrustum() {
      fa.rafId = 0;
      var du = fa.targetU - fa.curU;
      var dv = fa.targetV - fa.curV;
      var dyaw = shortestAngleDeltaDeg(fa.curYaw, fa.targetYaw);
      var dfov = fa.targetFov - fa.curFov;
      if (Math.hypot(du, dv) > 0.0015 || Math.abs(dyaw) > 0.35 || Math.abs(dfov) > 0.35) {
        fa.curU += du * 0.26;
        fa.curV += dv * 0.26;
        fa.curYaw = normalizeAngleDeg(fa.curYaw + dyaw * 0.26);
        fa.curFov += dfov * 0.26;
        applyFrustumDomImmediate();
        fa.rafId = window.requestAnimationFrame(tickFrustum);
      } else {
        fa.curU = fa.targetU;
        fa.curV = fa.targetV;
        fa.curYaw = fa.targetYaw;
        fa.curFov = fa.targetFov;
        applyFrustumDomImmediate();
      }
    });
  }

  /* ------------------------------------------------------------------ Hero Media Switcher & Stage Mounting */
  function floorplanBadgeCount() {
    if (st.floorPlans.length > 0) return st.floorPlans.length;
    var items = allGalleryItems();
    var cands = 0;
    items.forEach(function (it) { if (isFloorplanCandidateItem(it)) cands++; });
    return cands;
  }

  function ensureStageRoot() {
    if (st.stageRoot) return st.stageRoot;
    var el = document.createElement('div');
    el.id = 'heroFloorplanStage';
    el.className = 'fp-stage-shell hero-parked';
    st.stageRoot = el;
    return el;
  }

  function syncTabBadge() {
    var tab = byId('mediaTabFloorplan');
    if (!tab) return;
    var cnt = floorplanBadgeCount();
    var badge = byId('floorplanTabCount');
    if (cnt > 0) {
      if (badge) badge.textContent = String(cnt);
      else {
        var b = document.createElement('span');
        b.className = 'wk-tab-badge';
        b.id = 'floorplanTabCount';
        b.textContent = String(cnt);
        tab.appendChild(b);
      }
    } else if (badge && badge.parentNode) {
      badge.parentNode.removeChild(badge);
    }
  }

  function decorateFloorplanBentoTiles() {
    var bento = byId('photoBentoGrid');
    var items = allGalleryItems();
    if (!bento || !items.length) return;
    qAll('.bento-tile[data-photo-idx]', bento).forEach(function (tile) {
      if (tile.querySelector('.bento-fp-chip')) return;
      var idx = +(tile.getAttribute('data-photo-idx') || 0);
      var item = items[idx];
      if (item && isFloorplanCandidateItem(item)) {
        var chip = document.createElement('button');
        chip.type = 'button';
        chip.className = 'bento-fp-chip';
        chip.innerHTML = '📐 ' + span3('Interactive Plan', '交互式户型图', 'Plano Interactivo');
        chip.addEventListener('click', function (ev) {
          ev.stopPropagation();
          openFloorplanMode({ mediaId: item.id });
        });
        tile.appendChild(chip);
      }
    });
  }

  function enhanceHeroSwitcherDom() {
    if (st.enhancing) return;
    var mount = byId('heroMediaBento');
    var switcher = byId('heroMediaSwitcher');
    if (!mount || !switcher) return;

    st.enhancing = true;
    try {
      var tabsRow = switcher.querySelector('.hm-tabs');
      if (tabsRow && !byId('mediaTabFloorplan')) {
        var cnt = floorplanBadgeCount();
        var btn = document.createElement('button');
        btn.type = 'button';
        btn.id = 'mediaTabFloorplan';
        btn.className = 'hm-tab' + (st.active ? ' on' : '');
        btn.setAttribute('data-media-mode', 'floorplan');
        btn.innerHTML =
          '📐 ' + span3('Floor Plan', '户型图导览', 'Plano 2D/3D') +
          (cnt > 0 ? '<span class="wk-tab-badge" id="floorplanTabCount">' + cnt + '</span>' : '');

        var refNode = byId('mediaTabWalkin') || byId('mediaTab3d') || byId('mediaTabSlides') || null;
        if (refNode && refNode.parentNode === tabsRow) {
          tabsRow.insertBefore(btn, refNode);
        } else {
          tabsRow.appendChild(btn);
        }

        btn.addEventListener('click', function (ev) {
          ev.stopPropagation();
          openFloorplanMode();
        });
      } else {
        syncTabBadge();
      }

      var stageEl = ensureStageRoot();
      if (stageEl.parentNode !== mount) {
        mount.appendChild(stageEl);
      }
      stageEl.classList.toggle('hero-parked', !st.active);
      decorateFloorplanBentoTiles();
    } finally {
      st.enhancing = false;
    }
  }

  function openFloorplanMode(opts) {
    var options = opts || {};
    if (options.viewMode === '2d' || options.viewMode === 'dollhouse' || options.viewMode === 'walk') {
      st.viewMode = options.viewMode;
    }
    if (options.fpId) st.activeFpId = options.fpId;
    if (options.roomId) st.activeRoomId = options.roomId;
    if (options.mediaId) st.selectedCandidateMediaId = options.mediaId;

    st.active = true;
    var wm = window.OpenEstateWalkinMedia;
    if (wm && typeof wm.setHeroMode === 'function') {
      wm.setHeroMode('floorplan');
    } else {
      var gal = byId('gallery'), bento = byId('photoBentoGrid'), wk = byId('heroWalkinStage');
      if (gal && gal.classList) gal.classList.add('hero-parked');
      if (bento && bento.classList) bento.classList.add('hero-parked');
      if (wk && wk.classList) wk.classList.add('hero-parked');
      var stage = ensureStageRoot();
      stage.classList.remove('hero-parked');
      qAll('#heroMediaSwitcher [data-media-mode]').forEach(function (b) {
        b.classList.toggle('on', b.getAttribute('data-media-mode') === 'floorplan');
      });
    }
    renderFloorplanStage();
  }

  /* ------------------------------------------------------------------ Mode B: Three.js 3D Dollhouse & Walk-Inside Engine */
  function resolvePlanDimensionsMeters(fp) {
    var aspect = (fp.heightPx || 750) / Math.max(1, fp.widthPx || 1000);
    if (fp.metersPerUvX > 1.5 && fp.metersPerUvX < 120 && fp.metersPerUvY > 1.5 && fp.metersPerUvY < 120) {
      return { spanX: fp.metersPerUvX, spanZ: fp.metersPerUvY };
    }
    var rep = getRep();
    var sqft = Number((rep && rep.facts && (rep.facts.livingAreaSqft || rep.facts.sqft)) || 0);
    if (sqft > 250 && sqft < 25000) {
      var totalSqM = sqft * 0.092903;
      var estSpanX = Math.sqrt((totalSqM * 1.28) / Math.max(0.35, aspect));
      return { spanX: clamp(estSpanX, 7.5, 36), spanZ: clamp(estSpanX * aspect, 6.0, 36) };
    }
    var baseSpanX = 12.6;
    return { spanX: baseSpanX, spanZ: clamp(baseSpanX * aspect, 6.5, 24) };
  }

  function buildWalkNavigationGraph(fp, dims) {
    function uvToXZ(uv) {
      return {
        x: (uv[0] - 0.5) * dims.spanX,
        z: (uv[1] - 0.5) * dims.spanZ
      };
    }

    var nodes = [];
    var byIdMap = {};
    var adj = {};

    function addNode(n) {
      nodes.push(n);
      byIdMap[n.id] = n;
      adj[n.id] = [];
    }
    function linkNodes(aId, bId, extraWeight) {
      var a = byIdMap[aId], b = byIdMap[bId];
      if (!a || !b || aId === bId) return;
      var dist = Math.hypot(a.x - b.x, a.z - b.z) + (extraWeight || 0);
      if (!adj[aId].some(function (e) { return e.to === bId; })) adj[aId].push({ to: bId, cost: dist });
      if (!adj[bId].some(function (e) { return e.to === aId; })) adj[bId].push({ to: aId, cost: dist });
    }

    fp.rooms.forEach(function (rm) {
      var p = uvToXZ(rm.centroidUv || [0.5, 0.5]);
      addNode({
        id: 'room:' + rm.id,
        kind: 'room',
        roomId: rm.id,
        label: rm.label,
        uv: rm.centroidUv || [0.5, 0.5],
        x: p.x,
        z: p.z,
        yawDeg: 0,
        fovDeg: 84,
        mediaId: ''
      });
    });

    fp.photoPlacements.forEach(function (pl, idx) {
      var p = uvToXZ(pl.cameraUv);
      var roomObj = null;
      for (var i = 0; i < fp.rooms.length; i++) {
        if (fp.rooms[i].id === pl.primaryRoomId) { roomObj = fp.rooms[i]; break; }
      }
      var nId = 'photo:' + pl.mediaId + ':' + idx;
      addNode({
        id: nId,
        kind: 'photo',
        roomId: pl.primaryRoomId || '',
        label: roomObj ? roomObj.label : L3('Viewpoint ' + (idx + 1), '机位 ' + (idx + 1), 'Vista ' + (idx + 1)),
        uv: pl.cameraUv,
        x: p.x,
        z: p.z,
        yawDeg: pl.yawDeg,
        fovDeg: pl.fovDeg || 84,
        mediaId: pl.mediaId
      });
      if (pl.primaryRoomId && byIdMap['room:' + pl.primaryRoomId]) {
        linkNodes(nId, 'room:' + pl.primaryRoomId, 0);
      }
    });

    // Connect viewpoints within the same room
    for (var i = 0; i < nodes.length; i++) {
      for (var j = i + 1; j < nodes.length; j++) {
        if (nodes[i].roomId && nodes[i].roomId === nodes[j].roomId) {
          linkNodes(nodes[i].id, nodes[j].id, 0);
        }
      }
    }

    // Connect rooms across doorways
    fp.doorways.forEach(function (dw, dIdx) {
      var midUv = [(dw.startUv[0] + dw.endUv[0]) * 0.5, (dw.startUv[1] + dw.endUv[1]) * 0.5];
      var p = uvToXZ(midUv);
      var dId = 'door:' + (dw.id || dIdx);
      addNode({
        id: dId,
        kind: 'door',
        roomId: dw.roomA || '',
        roomB: dw.roomB || '',
        label: L3('Doorway', '门洞通道', 'Puerta'),
        uv: midUv,
        x: p.x,
        z: p.z,
        yawDeg: 0,
        fovDeg: 84,
        mediaId: ''
      });
      if (dw.roomA && byIdMap['room:' + dw.roomA]) linkNodes(dId, 'room:' + dw.roomA, 0);
      if (dw.roomB && byIdMap['room:' + dw.roomB]) linkNodes(dId, 'room:' + dw.roomB, 0);
      // Also link nearby photo nodes in roomA / roomB directly to doorway for natural walking arcs
      nodes.forEach(function (nd) {
        if (nd.kind === 'photo' && (nd.roomId === dw.roomA || nd.roomId === dw.roomB)) {
          linkNodes(dId, nd.id, 0.15);
        }
      });
    });

    // Ensure graph connectivity across open-concept rooms that share polygon boundaries without narrow doorways
    var roomNodes = nodes.filter(function (n) { return n.kind === 'room'; });
    for (var ra = 0; ra < roomNodes.length; ra++) {
      for (var rb = ra + 1; rb < roomNodes.length; rb++) {
        var rmA = fp.rooms[ra], rmB = fp.rooms[rb];
        if (!rmA || !rmB) continue;
        var minVertDist = Infinity;
        for (var va = 0; va < rmA.polygonUv.length; va++) {
          for (var vb = 0; vb < rmB.polygonUv.length; vb++) {
            var dUv = Math.hypot(rmA.polygonUv[va][0] - rmB.polygonUv[vb][0], rmA.polygonUv[va][1] - rmB.polygonUv[vb][1]);
            if (dUv < minVertDist) minVertDist = dUv;
          }
        }
        if (minVertDist < 0.045) {
          linkNodes(roomNodes[ra].id, roomNodes[rb].id, 0.4);
        }
      }
    }

    function shortestPath(startId, goalId) {
      if (!byIdMap[startId] || !byIdMap[goalId]) return goalId && byIdMap[goalId] ? [byIdMap[goalId]] : [];
      if (startId === goalId) return [byIdMap[goalId]];

      var gScore = {}, fScore = {}, cameFrom = {}, openSet = [startId], closed = {};
      gScore[startId] = 0;
      var goal = byIdMap[goalId];
      fScore[startId] = Math.hypot(byIdMap[startId].x - goal.x, byIdMap[startId].z - goal.z);

      while (openSet.length) {
        openSet.sort(function (a, b) { return (fScore[a] || 1e9) - (fScore[b] || 1e9); });
        var cur = openSet.shift();
        if (cur === goalId) {
          var path = [byIdMap[cur]];
          while (cameFrom[cur]) {
            cur = cameFrom[cur];
            path.unshift(byIdMap[cur]);
          }
          return path;
        }
        closed[cur] = 1;
        (adj[cur] || []).forEach(function (edge) {
          if (closed[edge.to]) return;
          var tentative = (gScore[cur] || 0) + edge.cost;
          if (gScore[edge.to] === undefined || tentative < gScore[edge.to]) {
            cameFrom[edge.to] = cur;
            gScore[edge.to] = tentative;
            var nb = byIdMap[edge.to];
            fScore[edge.to] = tentative + Math.hypot(nb.x - goal.x, nb.z - goal.z);
            if (openSet.indexOf(edge.to) === -1) openSet.push(edge.to);
          }
        });
      }
      return [byIdMap[startId], byIdMap[goalId]];
    }

    return {
      nodes: nodes,
      byId: byIdMap,
      adj: adj,
      shortestPath: shortestPath
    };
  }

  function createWalkthrough3DEngine(THREE, dom, fp) {
    var viewport = dom.viewport;
    var canvas = dom.canvas;
    var photoLayer = dom.photoLayer;
    var photoImg = dom.photoImg;
    var labelsLayer = dom.labelsLayer;
    var chevronsLayer = dom.chevronsLayer;
    var radarConeEl = dom.radarConeEl;
    var radarDotEl = dom.radarDotEl;

    var dims = resolvePlanDimensionsMeters(fp);
    var navGraph = buildWalkNavigationGraph(fp, dims);
    var maxSpan = Math.max(dims.spanX, dims.spanZ);

    var renderer = new THREE.WebGLRenderer({
      canvas: canvas,
      antialias: true,
      alpha: false,
      preserveDrawingBuffer: true
    });
    renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
    if ('outputColorSpace' in renderer && THREE.SRGBColorSpace) {
      renderer.outputColorSpace = THREE.SRGBColorSpace;
    }

    var scene = new THREE.Scene();
    var camera = new THREE.PerspectiveCamera(52, 1.6, 0.08, 180);

    var hemiLight = new THREE.HemisphereLight(0xffffff, 0xcbd5e1, 1.05);
    hemiLight.position.set(0, 18, 0);
    scene.add(hemiLight);

    var sunLight = new THREE.DirectionalLight(0xfffbeb, 0.92);
    sunLight.position.set(maxSpan * 0.85, 16, maxSpan * 0.95);
    scene.add(sunLight);

    var fillLight = new THREE.DirectionalLight(0xe0f2fe, 0.38);
    fillLight.position.set(-maxSpan * 0.7, 10, -maxSpan * 0.8);
    scene.add(fillLight);

    var basePlateGeom = new THREE.PlaneGeometry(dims.spanX * 1.45, dims.spanZ * 1.45);
    basePlateGeom.rotateX(-Math.PI / 2);
    var basePlateMat = new THREE.MeshStandardMaterial({ roughness: 0.95, metalness: 0.02 });
    var basePlate = new THREE.Mesh(basePlateGeom, basePlateMat);
    basePlate.position.y = -0.02;
    scene.add(basePlate);

    var gridHelper = new THREE.GridHelper(Math.ceil(maxSpan * 1.45), 18, 0x94a3b8, 0xe2e8f0);
    gridHelper.position.y = -0.012;
    scene.add(gridHelper);

    var wallMatExterior = new THREE.MeshStandardMaterial({ roughness: 0.82, metalness: 0.05, side: THREE.DoubleSide });
    var wallMatInterior = new THREE.MeshStandardMaterial({ roughness: 0.86, metalness: 0.03, side: THREE.DoubleSide });
    var wallCapMat = new THREE.MeshStandardMaterial({ roughness: 0.72, metalness: 0.08 });

    var pickables = [];
    var roomFloorEntries = [];
    var puckEntries = [];

    // 1. Extruded Room Floor Meshes & Outlines
    fp.rooms.forEach(function (rm) {
      var poly = rm.polygonUv;
      if (!Array.isArray(poly) || poly.length < 3) return;
      var pts2d = poly.map(function (uv) {
        return new THREE.Vector2((uv[0] - 0.5) * dims.spanX, (uv[1] - 0.5) * dims.spanZ);
      });
      var tris = THREE.ShapeUtils.triangulateShape(pts2d, []);
      if (!tris.length) return;
      var positions = [];
      for (var t = 0; t < tris.length; t++) {
        var ia = tris[t][0], ib = tris[t][1], ic = tris[t][2];
        // Reverse winding when mapping 2D (x, z) onto Y-up XZ plane so normal points +Y
        positions.push(
          pts2d[ia].x, 0.012, pts2d[ia].y,
          pts2d[ic].x, 0.012, pts2d[ic].y,
          pts2d[ib].x, 0.012, pts2d[ib].y
        );
      }
      var fGeom = new THREE.BufferGeometry();
      fGeom.setAttribute('position', new THREE.Float32BufferAttribute(positions, 3));
      fGeom.computeVertexNormals();
      var fMat = new THREE.MeshStandardMaterial({
        roughness: 0.88,
        metalness: 0.02,
        side: THREE.DoubleSide
      });
      var fMesh = new THREE.Mesh(fGeom, fMat);
      fMesh.userData = { kind: 'roomFloor', roomId: rm.id };
      scene.add(fMesh);
      pickables.push(fMesh);

      var loopPts = pts2d.concat([pts2d[0]]).map(function (v) { return new THREE.Vector3(v.x, 0.022, v.y); });
      var lineGeom = new THREE.BufferGeometry().setFromPoints(loopPts);
      var lineMat = new THREE.LineBasicMaterial({ color: 0x0f766e, transparent: true, opacity: 0.55 });
      scene.add(new THREE.Line(lineGeom, lineMat));

      roomFloorEntries.push({ room: rm, mesh: fMesh, mat: fMat, lineMat: lineMat });
    });

    // 2. Extruded 3D Architectural Clay Walls with Real Doorway Cutouts & Lintel Headers
    function addWallSpanBox(x0, z0, x1, z1, yBottom, yTop, thickM, isExt) {
      var len = Math.hypot(x1 - x0, z1 - z0);
      var h = yTop - yBottom;
      if (len < 0.04 || h < 0.04) return;
      var geom = new THREE.BoxGeometry(len, h, thickM);
      var mesh = new THREE.Mesh(geom, isExt ? wallMatExterior : wallMatInterior);
      mesh.position.set((x0 + x1) * 0.5, yBottom + h * 0.5, (z0 + z1) * 0.5);
      mesh.rotation.y = -Math.atan2(z1 - z0, x1 - x0);
      scene.add(mesh);

      if (yTop >= WALL_HEIGHT_M - 0.02) {
        var capGeom = new THREE.BoxGeometry(len + 0.01, 0.035, thickM + 0.015);
        var capMesh = new THREE.Mesh(capGeom, wallCapMat);
        capMesh.position.set((x0 + x1) * 0.5, yTop + 0.018, (z0 + z1) * 0.5);
        capMesh.rotation.y = -Math.atan2(z1 - z0, x1 - x0);
        scene.add(capMesh);
      }
    }

    (fp.walls || []).forEach(function (w) {
      var ax = (w.startUv[0] - 0.5) * dims.spanX, az = (w.startUv[1] - 0.5) * dims.spanZ;
      var bx = (w.endUv[0] - 0.5) * dims.spanX, bz = (w.endUv[1] - 0.5) * dims.spanZ;
      var wLen = Math.hypot(bx - ax, bz - az);
      if (wLen < 0.08) return;
      var ux = (bx - ax) / wLen, uz = (bz - az) / wLen;
      var thick = clamp((w.thicknessUv || 0.012) * maxSpan, 0.11, 0.24);

      // Project all doorways onto this wall segment to cut pass-through portals
      var cuts = [];
      (fp.doorways || []).forEach(function (dw) {
        var d0x = (dw.startUv[0] - 0.5) * dims.spanX, d0z = (dw.startUv[1] - 0.5) * dims.spanZ;
        var d1x = (dw.endUv[0] - 0.5) * dims.spanX, d1z = (dw.endUv[1] - 0.5) * dims.spanZ;
        var mx = (d0x + d1x) * 0.5, mz = (d0z + d1z) * 0.5;
        var projT = (mx - ax) * ux + (mz - az) * uz;
        var perp = Math.abs((mx - ax) * (-uz) + (mz - az) * ux);
        var dSpan = clamp(Math.hypot(d1x - d0x, d1z - d0z), 0.78, 1.85);
        if (perp < 0.52 && projT > -0.2 && projT < wLen + 0.2) {
          var c0 = clamp(projT - dSpan * 0.5, 0, wLen);
          var c1 = clamp(projT + dSpan * 0.5, 0, wLen);
          if (c1 - c0 >= 0.35) cuts.push([c0, c1]);
        }
      });

      cuts.sort(function (a, b) { return a[0] - b[0]; });
      var mergedCuts = [];
      cuts.forEach(function (c) {
        if (!mergedCuts.length || c[0] > mergedCuts[mergedCuts.length - 1][1] + 0.05) {
          mergedCuts.push([c[0], c[1]]);
        } else {
          mergedCuts[mergedCuts.length - 1][1] = Math.max(mergedCuts[mergedCuts.length - 1][1], c[1]);
        }
      });

      var cursor = 0;
      mergedCuts.forEach(function (cut) {
        if (cut[0] - cursor > 0.06) {
          addWallSpanBox(ax + ux * cursor, az + uz * cursor, ax + ux * cut[0], az + uz * cut[0], 0, WALL_HEIGHT_M, thick, w.isExterior);
        }
        // Overhead doorway lintel beam above 2.12m
        addWallSpanBox(ax + ux * cut[0], az + uz * cut[0], ax + ux * cut[1], az + uz * cut[1], DOOR_LINTEL_M, WALL_HEIGHT_M, thick, w.isExterior);
        cursor = cut[1];
      });
      if (wLen - cursor > 0.06) {
        addWallSpanBox(ax + ux * cursor, az + uz * cursor, bx, bz, 0, WALL_HEIGHT_M, thick, w.isExterior);
      }
    });

    // 3. Interactive Glowing Floor Pucks & Directional Heading Chevrons
    var chevronShape = new THREE.Shape();
    chevronShape.moveTo(0, 0.44);
    chevronShape.lineTo(0.20, 0.16);
    chevronShape.lineTo(0.09, 0.16);
    chevronShape.lineTo(0.09, 0.04);
    chevronShape.lineTo(-0.09, 0.04);
    chevronShape.lineTo(-0.09, 0.16);
    chevronShape.lineTo(-0.20, 0.16);
    chevronShape.closePath();
    var chevronGeom = new THREE.ShapeGeometry(chevronShape);
    chevronGeom.rotateX(-Math.PI / 2);

    navGraph.nodes.forEach(function (nd) {
      if (nd.kind === 'door') return;
      var isPhoto = nd.kind === 'photo';
      var puckGrp = new THREE.Group();
      puckGrp.position.set(nd.x, 0.032, nd.z);

      var outerR = isPhoto ? 0.34 : 0.22;
      var innerR = isPhoto ? 0.21 : 0.14;
      var ringGeom = new THREE.RingGeometry(innerR, outerR, 32);
      ringGeom.rotateX(-Math.PI / 2);
      var ringMat = new THREE.MeshBasicMaterial({
        color: isPhoto ? 0x14b8a6 : 0x64748b,
        side: THREE.DoubleSide,
        transparent: true,
        opacity: isPhoto ? 0.92 : 0.60
      });
      var ringMesh = new THREE.Mesh(ringGeom, ringMat);
      puckGrp.add(ringMesh);

      var discGeom = new THREE.CircleGeometry(innerR * 0.85, 24);
      discGeom.rotateX(-Math.PI / 2);
      var discMat = new THREE.MeshBasicMaterial({
        color: isPhoto ? 0xffffff : 0xe2e8f0,
        transparent: true,
        opacity: 0.92
      });
      var discMesh = new THREE.Mesh(discGeom, discMat);
      discMesh.position.y = 0.003;
      discMesh.userData = { kind: 'puck', nodeId: nd.id };
      puckGrp.add(discMesh);
      pickables.push(discMesh);

      if (isPhoto) {
        var chevMat = new THREE.MeshBasicMaterial({ color: 0x0f766e, side: THREE.DoubleSide });
        var chevMesh = new THREE.Mesh(chevronGeom, chevMat);
        chevMesh.position.y = 0.008;
        // chevronShape +Y after rotateX(-PI/2) points along -Z (yawDeg = 0°), rotate around Y by -yawDeg
        chevMesh.rotation.y = -degToRad(nd.yawDeg);
        puckGrp.add(chevMesh);
      }

      scene.add(puckGrp);
      puckEntries.push({ node: nd, group: puckGrp, ringMat: ringMat, discMat: discMat });
    });

    // 4. Calibrated 3D Perspective Photo Portal Plane (used during travel tweens & spatial peek)
    var portalMat = new THREE.MeshBasicMaterial({
      color: 0xffffff,
      transparent: true,
      opacity: 0,
      depthWrite: false,
      side: THREE.DoubleSide
    });
    var portalGeom = new THREE.PlaneGeometry(1, 1);
    var portalMesh = new THREE.Mesh(portalGeom, portalMat);
    portalMesh.visible = false;
    scene.add(portalMesh);
    var portalTexCache = {};

    function loadPortalTexture(url) {
      if (!url) return Promise.resolve(null);
      if (portalTexCache[url]) return Promise.resolve(portalTexCache[url]);
      return new Promise(function (resolve) {
        var img = new Image();
        img.crossOrigin = 'anonymous';
        img.onload = function () {
          if (ctrl.disposed) { resolve(null); return; }
          var tex = new THREE.Texture(img);
          if (THREE.SRGBColorSpace) tex.colorSpace = THREE.SRGBColorSpace;
          tex.minFilter = THREE.LinearFilter;
          tex.magFilter = THREE.LinearFilter;
          tex.generateMipmaps = false;
          tex.needsUpdate = true;
          portalTexCache[url] = tex;
          resolve(tex);
        };
        img.onerror = function () { resolve(null); };
        img.src = url;
      });
    }

    var ctrl = {
      mode: st.viewMode === 'walk' ? 'walk' : 'dollhouse',
      orbitAzimuth: degToRad(28),
      orbitPolar: degToRad(46),
      orbitDist: maxSpan * 1.26,
      orbitTarget: new THREE.Vector3(0, 0.65, 0),
      activeNodeId: '',
      walkPos: new THREE.Vector3(0, EYE_HEIGHT_M, 0),
      walkYaw: 0,
      walkPitch: 0,
      walkFov: 78,
      baseYaw: 0,
      settledOnPhoto: false,
      tween: null, // { startMs, durMs, fromPos, waypoints, toYaw, fromYaw, fromFov, toFov, destNode }
      dragging: false,
      downX: 0,
      downY: 0,
      lastX: 0,
      lastY: 0,
      movedPx: 0,
      rafId: 0,
      disposed: false
    };

    function findInitialWalkNode() {
      if (st.activeMediaId) {
        for (var i = 0; i < navGraph.nodes.length; i++) {
          if (navGraph.nodes[i].mediaId === st.activeMediaId) return navGraph.nodes[i];
        }
      }
      if (st.activeRoomId && navGraph.byId['room:' + st.activeRoomId]) {
        var rPhotos = navGraph.nodes.filter(function (n) { return n.kind === 'photo' && n.roomId === st.activeRoomId; });
        return rPhotos[0] || navGraph.byId['room:' + st.activeRoomId];
      }
      var anyPhoto = navGraph.nodes.filter(function (n) { return n.kind === 'photo'; })[0];
      return anyPhoto || navGraph.nodes[0] || null;
    }

    function applyThemeColors(dark) {
      scene.background = new THREE.Color(dark ? 0x0b1120 : 0xf1f5f9);
      basePlateMat.color.setHex(dark ? 0x0f172a : 0xf8fafc);
      wallMatExterior.color.setHex(dark ? 0x334155 : 0xe2e8f0);
      wallMatInterior.color.setHex(dark ? 0x283548 : 0xf1f5f9);
      wallCapMat.color.setHex(dark ? 0x64748b : 0x94a3b8);
      hemiLight.color.setHex(dark ? 0xe2e8f0 : 0xffffff);
      hemiLight.groundColor.setHex(dark ? 0x0f172a : 0xcbd5e1);
      hemiLight.intensity = dark ? 0.92 : 1.08;
      sunLight.intensity = dark ? 0.85 : 0.95;
      if (gridHelper.material) {
        gridHelper.material.opacity = dark ? 0.24 : 0.45;
        gridHelper.material.transparent = true;
      }
      roomFloorEntries.forEach(function (re) {
        var rc = roomColors(re.room, dark);
        re.mat.color.setHex(rc.hex);
        re.lineMat.color.setStyle(rc.stroke);
      });
    }

    function syncSize() {
      if (ctrl.disposed || !viewport) return;
      var w = Math.max(260, viewport.clientWidth || 720);
      var h = Math.max(220, viewport.clientHeight || 440);
      camera.aspect = w / h;
      camera.updateProjectionMatrix();
      renderer.setSize(w, h, false);
    }

    function lookVectorFromYawPitch(yawDeg, pitchDeg, out) {
      var ry = degToRad(yawDeg), rp = degToRad(pitchDeg);
      out.set(
        Math.sin(ry) * Math.cos(rp),
        Math.sin(rp),
        -Math.cos(ry) * Math.cos(rp)
      );
      return out;
    }

    function positionPortalPlaneAtPose(posVec, yawDeg, fovDeg, imgAspect) {
      var dPortal = 2.15;
      var dir = lookVectorFromYawPitch(yawDeg, 0, new THREE.Vector3());
      portalMesh.position.copy(posVec).addScaledVector(dir, dPortal);
      portalMesh.rotation.set(0, -degToRad(yawDeg), 0);
      var hSpan = 2 * dPortal * Math.tan(degToRad(fovDeg * 0.5));
      var wSpan = hSpan * (imgAspect || camera.aspect || 1.5);
      portalMesh.scale.set(wSpan, hSpan, 1);
    }

    function updateProjectedOverlays() {
      var w = Math.max(1, viewport.clientWidth || 720);
      var h = Math.max(1, viewport.clientHeight || 440);

      // 1. 3D Room Labels in Dollhouse mode
      if (labelsLayer) {
        if (ctrl.mode !== 'dollhouse' || ctrl.tween) {
          labelsLayer.style.display = 'none';
        } else {
          labelsLayer.style.display = '';
          qAll('.fp-3d-room-tag', labelsLayer).forEach(function (tag) {
            var rid = tag.getAttribute('data-3d-room');
            var rNode = navGraph.byId['room:' + rid];
            if (!rNode) { tag.style.display = 'none'; return; }
            var worldV = new THREE.Vector3(rNode.x, WALL_HEIGHT_M * 0.55, rNode.z);
            worldV.project(camera);
            if (worldV.z > 1) { tag.style.display = 'none'; return; }
            var sx = (worldV.x * 0.5 + 0.5) * w;
            var sy = (-worldV.y * 0.5 + 0.5) * h;
            tag.style.display = 'inline-flex';
            tag.style.left = sx.toFixed(1) + 'px';
            tag.style.top = sy.toFixed(1) + 'px';
            tag.classList.toggle('on', rid === st.activeRoomId);
          });
        }
      }

      // 2. Corner Mini-Floorplan Radar Dot & Viewing Cone
      var curU = clamp(ctrl.walkPos.x / dims.spanX + 0.5, 0.02, 0.98);
      var curV = clamp(ctrl.walkPos.z / dims.spanZ + 0.5, 0.02, 0.98);
      if (ctrl.mode === 'dollhouse' && !ctrl.tween) {
        if (radarConeEl) radarConeEl.style.display = 'none';
        if (radarDotEl) radarDotEl.style.display = 'none';
      } else {
        if (radarConeEl) {
          radarConeEl.style.display = '';
          radarConeEl.setAttribute('d', buildFrustumSvgPath(curU, curV, ctrl.walkYaw, ctrl.walkFov, 210));
        }
        if (radarDotEl) {
          radarDotEl.style.display = '';
          radarDotEl.setAttribute('cx', (curU * 1000).toFixed(1));
          radarDotEl.setAttribute('cy', (curV * 1000).toFixed(1));
        }
      }

      // 3. Authentic sharp photo settle + subtle pan/zoom vs 3D wall peek
      if (photoLayer && photoImg) {
        var yawOffset = shortestAngleDeltaDeg(ctrl.baseYaw, ctrl.walkYaw);
        var withinPhotoCone = ctrl.settledOnPhoto && ctrl.mode === 'walk' && !ctrl.tween && Math.abs(yawOffset) <= 26 && Math.abs(ctrl.walkPitch) <= 20;
        photoLayer.classList.toggle('settled', withinPhotoCone);
        if (withinPhotoCone) {
          var txPct = clamp(-yawOffset * 0.32, -8, 8);
          var tyPct = clamp(ctrl.walkPitch * 0.32, -6, 6);
          var zoomScale = clamp(78 / Math.max(45, ctrl.walkFov), 1.0, 1.45);
          photoImg.style.transform = 'translate(' + txPct.toFixed(2) + '%, ' + tyPct.toFixed(2) + '%) scale(' + zoomScale.toFixed(3) + ')';
        }
      }

      // 4. Street-Level Floor Navigation Chevrons in Walk mode
      if (chevronsLayer) {
        if (ctrl.mode !== 'walk' || ctrl.tween) {
          chevronsLayer.replaceChildren();
        } else {
          renderWalkChevrons(w, h);
        }
      }
    }

    function renderWalkChevrons(vpW, vpH) {
      var curNode = navGraph.byId[ctrl.activeNodeId];
      if (!curNode || !chevronsLayer) return;

      // Gather candidate neighbor destinations (direct photo viewpoints + adjacent room viewpoints via doorways)
      var candidates = [];
      var seenDest = {};
      navGraph.nodes.forEach(function (nd) {
        if (nd.id === curNode.id || nd.kind === 'door') return;
        if (nd.kind === 'room' && navGraph.nodes.some(function (p) { return p.kind === 'photo' && p.roomId === nd.roomId; })) {
          return;
        }
        var path = navGraph.shortestPath(curNode.id, nd.id);
        if (!path || path.length < 2 || path.length > 4) return;
        var nextHop = path[1];
        var dist = Math.hypot(nd.x - curNode.x, nd.z - curNode.z);
        var key = nd.roomId + ':' + (nd.mediaId || 'c');
        if (seenDest[key]) return;
        seenDest[key] = 1;
        candidates.push({ dest: nd, stepPt: nextHop, dist: dist, hops: path.length - 1 });
      });

      candidates.sort(function (a, b) { return a.dist - b.dist; });
      candidates = candidates.slice(0, 5);

      var camDir = lookVectorFromYawPitch(ctrl.walkYaw, ctrl.walkPitch, new THREE.Vector3());
      var html = '';
      candidates.forEach(function (cand) {
        var targetX = cand.stepPt.x, targetZ = cand.stepPt.z;
        var dx = targetX - ctrl.walkPos.x, dz = targetZ - ctrl.walkPos.z;
        var stepLen = Math.hypot(dx, dz) || 1;
        var clampDist = clamp(stepLen, 1.3, 3.2);
        var worldPt = new THREE.Vector3(
          ctrl.walkPos.x + (dx / stepLen) * clampDist,
          0.18,
          ctrl.walkPos.z + (dz / stepLen) * clampDist
        );
        var toVec = worldPt.clone().sub(ctrl.walkPos).normalize();
        if (toVec.dot(camDir) < 0.14) return;
        worldPt.project(camera);
        if (worldPt.z > 1) return;
        var sx = clamp((worldPt.x * 0.5 + 0.5) * vpW, 86, vpW - 86);
        var sy = clamp((-worldPt.y * 0.5 + 0.5) * vpH, vpH * 0.44, vpH - 64);
        if (sx < 235 && sy > vpH - 172) sx = Math.min(vpW - 86, 245);
        if (sx > vpW - 235 && sy > vpH - 76) sy = Math.max(vpH * 0.42, vpH - 84);
        var prefix = cand.dest.roomId !== curNode.roomId ? '🚪 ' : '↑ ';
        html += '<button type="button" class="fp-walk-chevron" data-walk-node="' + esc(cand.dest.id) + '" style="left:' + sx.toFixed(1) + 'px;top:' + sy.toFixed(1) + 'px">' +
          prefix + esc(cand.dest.label) +
        '</button>';
      });
      chevronsLayer.innerHTML = html;
      qAll('[data-walk-node]', chevronsLayer).forEach(function (btn) {
        btn.onclick = function (ev) {
          ev.stopPropagation();
          var nid = btn.getAttribute('data-walk-node');
          if (nid) navigateToNode(nid, true);
        };
      });
    }

    function renderOnce() {
      if (ctrl.disposed) return;
      if (ctrl.mode === 'dollhouse' && !ctrl.tween) {
        camera.fov = 48;
        camera.updateProjectionMatrix();
        var sinP = Math.sin(ctrl.orbitPolar), cosP = Math.cos(ctrl.orbitPolar);
        camera.position.set(
          ctrl.orbitTarget.x + ctrl.orbitDist * sinP * Math.sin(ctrl.orbitAzimuth),
          ctrl.orbitTarget.y + ctrl.orbitDist * cosP,
          ctrl.orbitTarget.z + ctrl.orbitDist * sinP * Math.cos(ctrl.orbitAzimuth)
        );
        camera.lookAt(ctrl.orbitTarget);
      } else {
        camera.fov = ctrl.walkFov;
        camera.updateProjectionMatrix();
        camera.position.copy(ctrl.walkPos);
        var lookDir = lookVectorFromYawPitch(ctrl.walkYaw, ctrl.walkPitch, new THREE.Vector3());
        camera.lookAt(ctrl.walkPos.clone().add(lookDir));
      }
      camera.updateMatrixWorld();

      // Highlight active puck
      puckEntries.forEach(function (pe) {
        var isCur = pe.node.id === ctrl.activeNodeId;
        pe.group.visible = !(isCur && ctrl.mode === 'walk' && !ctrl.tween);
        var sc = isCur ? 1.24 : 1.0;
        pe.group.scale.set(sc, sc, sc);
      });

      renderer.render(scene, camera);
      updateProjectedOverlays();
    }

    function samplePolylineAt(pts, t) {
      if (pts.length === 1) return pts[0].clone();
      var segLens = [], totalLen = 0;
      for (var i = 0; i < pts.length - 1; i++) {
        var d = pts[i].distanceTo(pts[i + 1]);
        segLens.push(d);
        totalLen += d;
      }
      if (totalLen < 1e-5) return pts[pts.length - 1].clone();
      var targetD = clamp(t, 0, 1) * totalLen;
      var acc = 0;
      for (var k = 0; k < segLens.length; k++) {
        if (acc + segLens[k] >= targetD || k === segLens.length - 1) {
          var localT = segLens[k] > 1e-5 ? (targetD - acc) / segLens[k] : 1;
          return pts[k].clone().lerp(pts[k + 1], clamp(localT, 0, 1));
        }
        acc += segLens[k];
      }
      return pts[pts.length - 1].clone();
    }

    function scheduleTick() {
      if (ctrl.disposed || ctrl.rafId) return;
      ctrl.rafId = window.requestAnimationFrame(function step(nowMs) {
        ctrl.rafId = 0;
        if (ctrl.disposed) return;
        if (ctrl.tween) {
          var tw = ctrl.tween;
          var rawT = clamp((nowMs - tw.startMs) / tw.durMs, 0, 1);
          // Smooth cubic ease-in-out
          var ease = rawT < 0.5 ? 4 * rawT * rawT * rawT : 1 - Math.pow(-2 * rawT + 2, 3) / 2;

          ctrl.walkPos.copy(samplePolylineAt(tw.waypoints, ease));
          var yawDelta = shortestAngleDeltaDeg(tw.fromYaw, tw.toYaw);
          ctrl.walkYaw = normalizeAngleDeg(tw.fromYaw + yawDelta * ease);
          ctrl.walkPitch = tw.fromPitch + (tw.toPitch - tw.fromPitch) * ease;
          ctrl.walkFov = tw.fromFov + (tw.toFov - tw.fromFov) * ease;

          if (portalMesh.visible) {
            portalMat.opacity = tw.fadeOutPortal ? (1 - ease) * 0.85 : clamp((ease - 0.25) / 0.75, 0, 0.96);
          }

          renderOnce();
          if (rawT < 1) {
            scheduleTick();
          } else {
            var finishedDest = tw.destNode;
            var finishedMode = tw.targetMode;
            ctrl.tween = null;
            ctrl.mode = finishedMode;
            if (finishedMode === 'walk' && finishedDest) {
              ctrl.settledOnPhoto = Boolean(finishedDest.mediaId);
              portalMat.opacity = finishedDest.mediaId ? 0.95 : 0;
              portalMesh.visible = Boolean(finishedDest.mediaId);
            } else {
              ctrl.settledOnPhoto = false;
              portalMesh.visible = false;
            }
            renderOnce();
          }
        } else {
          renderOnce();
        }
      });
    }

    function prepareAuthenticPhotoDom(destNode) {
      if (!destNode || !destNode.mediaId) {
        portalMesh.visible = false;
        if (photoImg) photoImg.removeAttribute('src');
        return;
      }
      var mediaItem = findGalleryItemById(destNode.mediaId);
      var url = mediaItem ? (mediaItem.url || mediaItem.thumbUrl) : '';
      if (photoImg && url) {
        photoImg.src = url;
        photoImg.alt = destNode.label || '';
      }
      var destVec = new THREE.Vector3(destNode.x, EYE_HEIGHT_M, destNode.z);
      var aspect = (mediaItem && mediaItem.width && mediaItem.height) ? (mediaItem.width / mediaItem.height) : 1.5;
      positionPortalPlaneAtPose(destVec, destNode.yawDeg, 78, aspect);
      loadPortalTexture(url).then(function (tex) {
        if (ctrl.disposed || !tex) return;
        portalMat.map = tex;
        portalMat.needsUpdate = true;
        portalMesh.visible = true;
        renderOnce();
      });
    }

    function navigateToNode(nodeId, animate) {
      var dest = navGraph.byId[nodeId];
      if (!dest) return;

      // Sync global active room & media state
      if (dest.roomId) st.activeRoomId = dest.roomId;
      if (dest.mediaId) st.activeMediaId = dest.mediaId;
      syncFrustumTargetFromActivePhoto(fp, false);

      var prevNodeId = ctrl.activeNodeId;
      ctrl.activeNodeId = dest.id;
      st.viewMode = 'walk';
      syncToolbarModeButtons();

      var targetYaw = dest.kind === 'photo'
        ? dest.yawDeg
        : (prevNodeId && navGraph.byId[prevNodeId]
            ? normalizeAngleDeg(radToDeg(Math.atan2(dest.x - navGraph.byId[prevNodeId].x, -(dest.z - navGraph.byId[prevNodeId].z))))
            : 0);
      ctrl.baseYaw = targetYaw;
      ctrl.settledOnPhoto = false;
      prepareAuthenticPhotoDom(dest);

      var destVec = new THREE.Vector3(dest.x, EYE_HEIGHT_M, dest.z);
      if (!animate) {
        ctrl.mode = 'walk';
        ctrl.tween = null;
        ctrl.walkPos.copy(destVec);
        ctrl.walkYaw = targetYaw;
        ctrl.walkPitch = 0;
        ctrl.walkFov = 78;
        ctrl.settledOnPhoto = Boolean(dest.mediaId);
        portalMesh.visible = Boolean(dest.mediaId);
        portalMat.opacity = dest.mediaId ? 0.95 : 0;
        renderOnce();
        return;
      }

      var waypoints = [];
      var startYaw = ctrl.walkYaw;
      var startPitch = ctrl.walkPitch;
      var startFov = ctrl.walkFov;

      if (ctrl.mode === 'dollhouse') {
        var camPos = camera.position.clone();
        waypoints = [camPos, destVec];
        startYaw = normalizeAngleDeg(radToDeg(Math.atan2(ctrl.orbitTarget.x - camPos.x, -(ctrl.orbitTarget.z - camPos.z))));
        startPitch = -28;
        startFov = 48;
      } else if (prevNodeId && prevNodeId !== dest.id) {
        var pathNodes = navGraph.shortestPath(prevNodeId, dest.id);
        waypoints = [ctrl.walkPos.clone()];
        for (var p = 1; p < pathNodes.length; p++) {
          waypoints.push(new THREE.Vector3(pathNodes[p].x, EYE_HEIGHT_M, pathNodes[p].z));
        }
      } else {
        waypoints = [ctrl.walkPos.clone(), destVec];
      }

      var durMs = waypoints.length > 2 ? 720 : 520;
      ctrl.mode = 'walk';
      ctrl.tween = {
        startMs: performance.now(),
        durMs: durMs,
        waypoints: waypoints,
        fromYaw: startYaw,
        toYaw: targetYaw,
        fromPitch: startPitch,
        toPitch: 0,
        fromFov: startFov,
        toFov: 78,
        destNode: dest,
        targetMode: 'walk',
        fadeOutPortal: false
      };
      scheduleTick();
    }

    function zoomOutToDollhouse(animate) {
      st.viewMode = 'dollhouse';
      syncToolbarModeButtons();
      ctrl.settledOnPhoto = false;
      if (!animate || ctrl.mode === 'dollhouse') {
        ctrl.mode = 'dollhouse';
        ctrl.tween = null;
        portalMesh.visible = false;
        renderOnce();
        return;
      }
      var sinP = Math.sin(ctrl.orbitPolar), cosP = Math.cos(ctrl.orbitPolar);
      var orbitPos = new THREE.Vector3(
        ctrl.orbitTarget.x + ctrl.orbitDist * sinP * Math.sin(ctrl.orbitAzimuth),
        ctrl.orbitTarget.y + ctrl.orbitDist * cosP,
        ctrl.orbitTarget.z + ctrl.orbitDist * sinP * Math.cos(ctrl.orbitAzimuth)
      );
      var toOrbitYaw = normalizeAngleDeg(radToDeg(Math.atan2(ctrl.orbitTarget.x - orbitPos.x, -(ctrl.orbitTarget.z - orbitPos.z))));
      ctrl.tween = {
        startMs: performance.now(),
        durMs: 520,
        waypoints: [ctrl.walkPos.clone(), orbitPos],
        fromYaw: ctrl.walkYaw,
        toYaw: toOrbitYaw,
        fromPitch: ctrl.walkPitch,
        toPitch: -32,
        fromFov: ctrl.walkFov,
        toFov: 48,
        destNode: null,
        targetMode: 'dollhouse',
        fadeOutPortal: true
      };
      scheduleTick();
    }

    function stepForwardInCone(sign) {
      if (ctrl.mode !== 'walk') return;
      var cur = navGraph.byId[ctrl.activeNodeId];
      if (!cur) return;
      var headingYaw = sign < 0 ? normalizeAngleDeg(ctrl.walkYaw + 180) : ctrl.walkYaw;
      var dirX = Math.sin(degToRad(headingYaw)), dirZ = -Math.cos(degToRad(headingYaw));
      var bestId = '', bestScore = -1e9;
      navGraph.nodes.forEach(function (nd) {
        if (nd.id === cur.id || nd.kind === 'door') return;
        var dx = nd.x - cur.x, dz = nd.z - cur.z;
        var dist = Math.hypot(dx, dz);
        if (dist < 0.2 || dist > maxSpan * 0.75) return;
        var align = (dx * dirX + dz * dirZ) / dist;
        if (align < 0.25) return;
        var score = align * 3.0 - dist * 0.35 + (nd.kind === 'photo' ? 0.35 : 0);
        if (score > bestScore) { bestScore = score; bestId = nd.id; }
      });
      if (bestId) navigateToNode(bestId, true);
    }

    // Raycast click on 3D floor pucks & room floors
    var raycaster = new THREE.Raycaster();
    var ndc = new THREE.Vector2();

    viewport.addEventListener('pointerdown', function (ev) {
      if (ev.target && ev.target.closest && ev.target.closest('.fp-walk-chevron,.fp-3d-room-tag,.fp-mini-radar,.fp-walk-hud-bar,.fp-honesty-badge')) return;
      ctrl.dragging = true;
      ctrl.downX = ctrl.lastX = ev.clientX;
      ctrl.downY = ctrl.lastY = ev.clientY;
      ctrl.movedPx = 0;
      if (viewport.setPointerCapture) {
        try { viewport.setPointerCapture(ev.pointerId); } catch (e) {}
      }
    });

    viewport.addEventListener('pointermove', function (ev) {
      if (!ctrl.dragging) return;
      var dx = ev.clientX - ctrl.lastX;
      var dy = ev.clientY - ctrl.lastY;
      ctrl.lastX = ev.clientX;
      ctrl.lastY = ev.clientY;
      ctrl.movedPx += Math.hypot(dx, dy);
      if (ctrl.tween) return;

      if (ctrl.mode === 'dollhouse') {
        ctrl.orbitAzimuth -= dx * 0.0075;
        ctrl.orbitPolar = clamp(ctrl.orbitPolar - dy * 0.0065, degToRad(16), degToRad(76));
        renderOnce();
      } else {
        ctrl.walkYaw = normalizeAngleDeg(ctrl.walkYaw - dx * 0.16);
        ctrl.walkPitch = clamp(ctrl.walkPitch + dy * 0.14, -45, 45);
        renderOnce();
      }
    });

    function onPointerEnd(ev) {
      if (!ctrl.dragging) return;
      var wasClick = ctrl.movedPx < 6;
      ctrl.dragging = false;
      if (!wasClick || ctrl.tween) return;

      var rect = viewport.getBoundingClientRect();
      ndc.x = ((ev.clientX - rect.left) / Math.max(1, rect.width)) * 2 - 1;
      ndc.y = -((ev.clientY - rect.top) / Math.max(1, rect.height)) * 2 + 1;
      raycaster.setFromCamera(ndc, camera);
      var hits = raycaster.intersectObjects(pickables, false);
      if (!hits.length) return;

      // Prefer puck hit over floor hit
      var puckHit = null, floorHit = null;
      for (var i = 0; i < hits.length; i++) {
        var ud = hits[i].object && hits[i].object.userData;
        if (ud && ud.kind === 'puck' && !puckHit) puckHit = ud;
        if (ud && ud.kind === 'roomFloor' && !floorHit) floorHit = ud;
      }
      if (puckHit && puckHit.nodeId) {
        navigateToNode(puckHit.nodeId, true);
      } else if (floorHit && floorHit.roomId) {
        var roomPhotos = navGraph.nodes.filter(function (n) { return n.kind === 'photo' && n.roomId === floorHit.roomId; });
        var targetId = roomPhotos[0] ? roomPhotos[0].id : ('room:' + floorHit.roomId);
        navigateToNode(targetId, true);
      }
    }

    viewport.addEventListener('pointerup', onPointerEnd);
    viewport.addEventListener('pointercancel', onPointerEnd);

    viewport.addEventListener('wheel', function (ev) {
      if (ev.target && ev.target.closest && ev.target.closest('.fp-mini-radar')) return;
      ev.preventDefault();
      if (ctrl.mode === 'dollhouse') {
        ctrl.orbitDist = clamp(ctrl.orbitDist + (ev.deltaY > 0 ? 1.1 : -1.1), maxSpan * 0.55, maxSpan * 2.5);
      } else {
        ctrl.walkFov = clamp(ctrl.walkFov + (ev.deltaY > 0 ? 4.5 : -4.5), 46, 98);
      }
      renderOnce();
    }, { passive: false });

    var ro = null;
    if (typeof ResizeObserver !== 'undefined') {
      ro = new ResizeObserver(function () {
        syncSize();
        renderOnce();
      });
      ro.observe(viewport);
    }

    applyThemeColors(st.isDark);
    syncSize();
    var initNode = findInitialWalkNode();
    if (ctrl.mode === 'walk' && initNode) {
      navigateToNode(initNode.id, false);
    } else {
      if (initNode) ctrl.activeNodeId = initNode.id;
      renderOnce();
    }

    return {
      setViewMode: function (nextMode) {
        if (nextMode === 'dollhouse') {
          zoomOutToDollhouse(true);
        } else if (nextMode === 'walk') {
          var target = ctrl.activeNodeId && navGraph.byId[ctrl.activeNodeId] ? navGraph.byId[ctrl.activeNodeId] : findInitialWalkNode();
          if (target) navigateToNode(target.id, true);
        }
      },
      jumpToRoom: function (roomId) {
        var rPhotos = navGraph.nodes.filter(function (n) { return n.kind === 'photo' && n.roomId === roomId; });
        var destId = rPhotos[0] ? rPhotos[0].id : ('room:' + roomId);
        navigateToNode(destId, true);
      },
      stepForward: function (sign) { stepForwardInCone(sign); },
      turnBy: function (deg) {
        if (ctrl.mode === 'walk') {
          ctrl.walkYaw = normalizeAngleDeg(ctrl.walkYaw + deg);
          renderOnce();
        } else {
          ctrl.orbitAzimuth += degToRad(deg);
          renderOnce();
        }
      },
      updateTheme: function (dark) {
        applyThemeColors(dark);
        renderOnce();
      },
      resize: function () {
        syncSize();
        renderOnce();
      },
      dispose: function () {
        ctrl.disposed = true;
        if (ctrl.rafId) window.cancelAnimationFrame(ctrl.rafId);
        if (ro) ro.disconnect();
        Object.keys(portalTexCache).forEach(function (k) {
          try { portalTexCache[k].dispose(); } catch (e) {}
        });
        try { renderer.dispose(); } catch (e2) {}
      }
    };
  }

  function destroy3DEngine() {
    if (st.engine3d) {
      try { st.engine3d.dispose(); } catch (e) {}
      st.engine3d = null;
    }
  }

  function syncToolbarModeButtons() {
    var root = ensureStageRoot();
    qAll('[data-fp-view]', root).forEach(function (b) {
      b.classList.toggle('on', b.getAttribute('data-fp-view') === st.viewMode);
    });
  }

  /* ------------------------------------------------------------------ Stage Rendering (Studio / 2D Plan / 3D Walkthrough) */
  function renderFloorplanStage() {
    var root = ensureStageRoot();
    st.isDark = isDarkSchemeActive();
    var fp = activeFloorPlan();

    if (st.viewMode === '2d' || !fp) {
      destroy3DEngine();
    }

    if (!fp) {
      renderEmptyStudio(root);
      return;
    }

    ensureSelectionDefaults(fp);

    var levelSelectHtml = st.floorPlans.length > 1
      ? '<select id="fpLevelSelect" class="fp-pill-btn" aria-label="Select Floor Level">' +
          st.floorPlans.map(function (entry) {
            return '<option value="' + esc(entry.id) + '"' + (entry.id === fp.id ? ' selected' : '') + '>' + esc(entry.title) + '</option>';
          }).join('') +
        '</select>'
      : '<span class="wk-room-title-pill">📐 ' + esc(fp.title) + '</span>';

    var toolbarHtml =
      '<div class="fp-toolbar" id="fpStageToolbar">' +
        '<div class="fp-toolbar-left">' +
          '<div class="fp-mode-group" id="fpModeToggle" role="tablist">' +
            '<button type="button" class="fp-mode-btn' + (st.viewMode === '2d' ? ' on' : '') + '" data-fp-view="2d">📐 ' + span3('2D Plan', '二维平面图', 'Plano 2D') + '</button>' +
            '<button type="button" class="fp-mode-btn' + (st.viewMode === 'dollhouse' ? ' on' : '') + '" data-fp-view="dollhouse">🧊 ' + span3('3D Dollhouse', '三维沙盘模型', 'Maqueta 3D') + '</button>' +
            '<button type="button" class="fp-mode-btn' + (st.viewMode === 'walk' ? ' on' : '') + '" data-fp-view="walk">🚶 ' + span3('Walk Inside', '第一人称漫步', 'Caminar Dentro') + '</button>' +
          '</div>' +
          levelSelectHtml +
        '</div>' +
        '<div class="fp-toolbar-right">' +
          (st.viewMode === '2d'
            ? '<button type="button" class="fp-pill-btn' + (st.editMode ? ' active-edit' : '') + '" id="fpEditPinsBtn">📍 ' + span3(st.editMode ? 'Done Editing' : 'Map / Edit Pins', st.editMode ? '退出编辑' : '标注 / 编辑机位', st.editMode ? 'Listo' : 'Editar Pines') + '</button>'
            : '') +
          '<button type="button" class="fp-pill-btn" id="fpReanalyzeBtn"' + (st.analyzing ? ' disabled' : '') + '>✨ ' + span3(st.analyzing ? 'Analyzing…' : 'Analyze & Map Photos', st.analyzing ? '解析中…' : '自动解析配准', st.analyzing ? 'Analizando…' : 'Analizar y Mapear') + '</button>' +
          '<button type="button" class="wk-upload-pill" id="fpUploadBtn">＋ ' + span3('Upload', '上传', 'Subir') + '</button>' +
          '<button type="button" class="fp-pill-btn" id="fpFullscreenBtn" title="Fullscreen">⛶</button>' +
        '</div>' +
      '</div>';

    var bannerHtml = st.statusMsg
      ? '<div class="fp-banner ' + (st.statusErr ? 'err' : 'ok') + '">' +
          '<span>' + esc(st.statusMsg) + '</span>' +
          '<button type="button" class="fp-pill-btn" id="fpDismissMsgBtn" style="padding:2px 8px;font-size:11px">✕</button>' +
        '</div>'
      : '';

    if (st.viewMode === 'dollhouse' || st.viewMode === 'walk') {
      // Reuse live WebGL context if switching between dollhouse <-> walk on same floor plan
      if (st.engine3d && byId('fp3dCanvas') && root.getAttribute('data-3d-fp') === fp.id) {
        var hdrSlot = root.querySelector('.fp-hdr-slot');
        if (hdrSlot) hdrSlot.innerHTML = toolbarHtml + bannerHtml;
        bindToolbarEvents(root, fp);
        st.engine3d.setViewMode(st.viewMode);
        return;
      }
      destroy3DEngine();
      root.setAttribute('data-3d-fp', fp.id);
      render3DStage(root, fp, toolbarHtml + bannerHtml);
      return;
    }

    root.removeAttribute('data-3d-fp');
    render2DSplitStage(root, fp, toolbarHtml + bannerHtml);
  }

  function renderEmptyStudio(root) {
    var items = allGalleryItems();
    var cands = items.toSorted(function (a, b) {
      return (isFloorplanCandidateItem(b) ? 1 : 0) - (isFloorplanCandidateItem(a) ? 1 : 0);
    });
    if (!st.selectedCandidateMediaId && cands.length) {
      st.selectedCandidateMediaId = cands[0].id;
    }

    var candGridHtml = cands.length
      ? '<div style="margin-top:10px">' +
          '<div style="font:700 12px var(--font,Inter,system-ui,sans-serif);margin-bottom:6px">' + span3('Or select an existing gallery image as the floor plan:', '或从现有房源相册中选择一张平面图进行解析：', 'O elija una imagen existente de la galería como plano:') + '</div>' +
          '<div class="fp-cand-grid">' +
            cands.slice(0, 16).map(function (it) {
              var isSel = it.id === st.selectedCandidateMediaId;
              return '<button type="button" class="fp-cand-tile' + (isSel ? ' on' : '') + '" data-fp-cand="' + esc(it.id) + '">' +
                '<img src="' + esc(it.thumbUrl || it.url) + '" alt="' + esc(it.roomTag || it.caption || 'Floor plan candidate') + '" loading="lazy" decoding="async">' +
                '<span class="fp-cand-lbl">' + (isFloorplanCandidateItem(it) ? '📐 ' : '') + esc(it.roomTag || it.caption || 'Gallery Image') + '</span>' +
              '</button>';
            }).join('') +
          '</div>' +
        '</div>'
      : '';

    var msgHtml = st.statusMsg
      ? '<div class="fp-banner ' + (st.statusErr ? 'err' : 'ok') + '" style="border-radius:10px;margin-bottom:12px">' + esc(st.statusMsg) + '</div>'
      : '';

    root.innerHTML =
      '<div class="fp-toolbar">' +
        '<div class="fp-toolbar-left">' +
          '<span class="wk-room-title-pill">📐 ' + span3('Interactive 2D Floor Plan & 3D Walkthrough Studio', '交互式二维户型图与三维实景漫步工作台', 'Estudio de Plano 2D y Recorrido 3D') + '</span>' +
        '</div>' +
        '<div class="fp-toolbar-right">' +
          '<button type="button" class="wk-upload-pill" id="fpUploadBtn">＋ ' + span3('Upload Floor Plan & Photos', '上传户型图与实拍', 'Subir Plano y Fotos') + '</button>' +
        '</div>' +
      '</div>' +
      '<div class="fp-studio-wrap">' +
        '<div class="fp-studio-card">' +
          msgHtml +
          '<span class="wk-empty-eyebrow">' + span3('Interactive Floor Plan + Authentic Photo Views', '几何墙体自动分割 · 真实房源实拍视点', 'Plano Interactivo + Fotos Verificadas') + '</span>' +
          '<h3>' + span3('Map Interior Photos to Clickable Floor Plan Sections & Walk Inside in 3D', '将室内照片映射至可点击户型分区，并开启第一人称三维漫步', 'Mapee fotos interiores en zonas clicables del plano y camine en 3D') + '</h3>' +
          '<p>' + span3(
            'Upload a 2D floor plan image (and interior room photos) or pick a floor plan from the gallery below. Walls, doorways, and room polygons are segmented programmatically, mapped to room photos, and extruded into a schematic 3D walkthrough.',
            '上传一张二维户型平面图（及室内房间照片），或从下方相册选取户型图。系统将自动识别墙体、门洞与房间多边形，配准实拍机位朝向，并构建可漫步的示意性三维空间。',
            'Suba un plano 2D (y fotos interiores) o seleccione uno de la galería. Los muros, puertas y habitaciones se segmentan automáticamente para explorar fotos por habitación y caminar en 3D.'
          ) + '</p>' +
          '<div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap">' +
            '<button type="button" class="wk-pri-btn" id="fpStudioUploadBtn">📐 ' + span3('Upload Floor Plan / Photos', '上传户型平面图 / 照片', 'Subir Plano / Fotos') + '</button>' +
            (cands.length
              ? '<button type="button" class="wk-sec-btn" id="fpAnalyzeBtn"' + (st.analyzing ? ' disabled' : '') + '>✨ ' + span3(st.analyzing ? 'Analyzing Floor Plan…' : 'Analyze & Map Photos', st.analyzing ? '正在解析平面图…' : '解析平面图并匹配照片', st.analyzing ? 'Analizando…' : 'Analizar y Mapear Fotos') + '</button>' +
                '<label class="wk-q-chk" style="margin-left:4px"><input type="checkbox" id="fpUseLlmChk"' + (st.useLlm ? ' checked' : '') + '> ' + span3('Auto-align photo angles when available', '启用自动机位朝向配准（若可用）', 'Alinear ángulos de fotos automáticamente cuando esté disponible') + '</label>'
              : '') +
          '</div>' +
          candGridHtml +
        '</div>' +
      '</div>';

    var up1 = byId('fpUploadBtn'), up2 = byId('fpStudioUploadBtn');
    var openFpUpload = function () {
      if (window.OpenEstateWalkinMedia && typeof window.OpenEstateWalkinMedia.openUpload === 'function') {
        window.OpenEstateWalkinMedia.openUpload({ defaultCategory: 'floorplan' });
      }
    };
    if (up1) up1.onclick = openFpUpload;
    if (up2) up2.onclick = openFpUpload;

    var llmChk = byId('fpUseLlmChk');
    if (llmChk) {
      llmChk.onchange = function () { st.useLlm = Boolean(llmChk.checked); };
    }
    qAll('[data-fp-cand]', root).forEach(function (tile) {
      tile.onclick = function () {
        st.selectedCandidateMediaId = tile.getAttribute('data-fp-cand') || '';
        renderEmptyStudio(root);
      };
    });
    var anBtn = byId('fpAnalyzeBtn');
    if (anBtn) {
      anBtn.onclick = function () { triggerAnalyzeAndMap(st.selectedCandidateMediaId); };
    }
  }

  function render2DSplitStage(root, fp, headerHtml) {
    var activeRoom = null;
    for (var i = 0; i < fp.rooms.length; i++) {
      if (fp.rooms[i].id === st.activeRoomId) { activeRoom = fp.rooms[i]; break; }
    }

    var roomCounts = {};
    fp.rooms.forEach(function (r) { roomCounts[r.id] = placementsForRoom(fp, r.id).length; });
    var unmapped = unmappedGalleryPhotos(fp);

    var displayedPhotos = [];
    if (st.photoFilter === 'unmapped') {
      displayedPhotos = unmapped.map(function (it) { return { mediaId: it.id, item: it, placement: null }; });
    } else if (st.photoFilter === 'all') {
      displayedPhotos = fp.photoPlacements.map(function (pl) {
        return { mediaId: pl.mediaId, item: findGalleryItemById(pl.mediaId), placement: pl };
      }).filter(function (x) { return Boolean(x.item); });
    } else {
      displayedPhotos = placementsForRoom(fp, st.activeRoomId).map(function (pl) {
        return { mediaId: pl.mediaId, item: findGalleryItemById(pl.mediaId), placement: pl };
      }).filter(function (x) { return Boolean(x.item); });
    }

    if (displayedPhotos.length && !displayedPhotos.some(function (d) { return d.mediaId === st.activeMediaId; })) {
      st.activeMediaId = displayedPhotos[0].mediaId;
    }

    var activePhotoEntry = null;
    for (var dIdx = 0; dIdx < displayedPhotos.length; dIdx++) {
      if (displayedPhotos[dIdx].mediaId === st.activeMediaId) { activePhotoEntry = displayedPhotos[dIdx]; break; }
    }

    // SVG Room Polygons, Doorways, Camera Pucks, and Draft Polygon
    var polysSvg = fp.rooms.map(function (rm) {
      var cols = roomColors(rm, st.isDark);
      var isSel = rm.id === st.activeRoomId && st.photoFilter === 'room';
      var ptsAttr = (rm.polygonUv || []).map(function (uv) {
        return (uv[0] * 1000).toFixed(1) + ',' + (uv[1] * 1000).toFixed(1);
      }).join(' ');
      return '<polygon class="fp-room-poly" data-room-id="' + esc(rm.id) + '" points="' + ptsAttr + '" fill="' + (isSel ? cols.active : cols.fill) + '" stroke="' + cols.stroke + '" stroke-width="' + (isSel ? '3.6' : '2.1') + '" stroke-linejoin="round"></polygon>';
    }).join('');

    var doorsSvg = (fp.doorways || []).map(function (dw) {
      return '<line class="fp-door-tick" x1="' + (dw.startUv[0] * 1000).toFixed(1) + '" y1="' + (dw.startUv[1] * 1000).toFixed(1) + '" x2="' + (dw.endUv[0] * 1000).toFixed(1) + '" y2="' + (dw.endUv[1] * 1000).toFixed(1) + '"></line>';
    }).join('');

    var pucksSvg = fp.photoPlacements.map(function (pl, idx) {
      var cx = pl.cameraUv[0] * 1000, cy = pl.cameraUv[1] * 1000;
      var isCur = pl.mediaId === st.activeMediaId;
      var rad = degToRad(pl.yawDeg);
      var hx = cx + Math.sin(rad) * 34, hy = cy - Math.cos(rad) * 34;
      var rotHandle = st.editMode
        ? '<line x1="' + cx.toFixed(1) + '" y1="' + cy.toFixed(1) + '" x2="' + hx.toFixed(1) + '" y2="' + hy.toFixed(1) + '" stroke="#0284c7" stroke-width="3"></line>' +
          '<circle cx="' + hx.toFixed(1) + '" cy="' + hy.toFixed(1) + '" r="8" fill="#0284c7" stroke="#fff" stroke-width="2" data-puck-rot="' + idx + '" style="cursor:grab"></circle>'
        : '';
      return '<g class="fp-cam-puck" data-puck-idx="' + idx + '" data-puck-media="' + esc(pl.mediaId) + '">' +
        rotHandle +
        '<circle cx="' + cx.toFixed(1) + '" cy="' + cy.toFixed(1) + '" r="' + (isCur ? '12.5' : '9.5') + '" fill="' + (isCur ? '#0f766e' : '#ffffff') + '" stroke="' + (isCur ? '#ffffff' : '#0f766e') + '" stroke-width="2.8"></circle>' +
      '</g>';
    }).join('');

    var draftSvg = '';
    if (st.editMode && st.draftPolyUv.length) {
      var dPts = st.draftPolyUv.map(function (uv) { return (uv[0] * 1000).toFixed(1) + ',' + (uv[1] * 1000).toFixed(1); }).join(' ');
      draftSvg = '<polyline points="' + dPts + '" fill="rgba(2,132,199,0.18)" stroke="#0284c7" stroke-width="3" stroke-dasharray="7 4"></polyline>' +
        st.draftPolyUv.map(function (uv) {
          return '<circle cx="' + (uv[0] * 1000).toFixed(1) + '" cy="' + (uv[1] * 1000).toFixed(1) + '" r="6.5" fill="#0284c7" stroke="#fff" stroke-width="2"></circle>';
        }).join('');
    }

    var labelsHtml = fp.rooms.map(function (rm) {
      var isSel = rm.id === st.activeRoomId && st.photoFilter === 'room';
      var cnt = roomCounts[rm.id] || 0;
      var cent = rm.centroidUv || [0.5, 0.5];
      var leftPct = clamp(cent[0] * 100, 14, 86);
      var topPct = clamp(cent[1] * 100, 10, 90);
      return '<button type="button" class="fp-room-pill' + (isSel ? ' on' : '') + '" data-room-pill="' + esc(rm.id) + '" style="left:' + leftPct.toFixed(2) + '%;top:' + topPct.toFixed(2) + '%">' +
        '<span>' + esc(rm.label) + '</span>' +
        (rm.dimensionsText ? '<span class="fp-rp-dim">' + esc(rm.dimensionsText) + '</span>' : '') +
        (cnt > 0 ? '<span class="fp-rp-cnt">' + cnt + '</span>' : '') +
      '</button>';
    }).join('');

    var scaleNote = fp.scaleConfidence === 'ocr_dimensions'
      ? L3('Scale calibrated from room dimensions', '比例已由户型尺寸文字标定', 'Escala calibrada por dimensiones')
      : (fp.scaleConfidence === 'estimated_sqft'
          ? L3('Scale estimated from living area', '比例依据建筑面积估算', 'Escala estimada por superficie')
          : L3('Schematic layout proportions', '示意性平面几何比例', 'Proporciones esquemáticas'));

    var editBannerHtml = st.editMode
      ? '<div class="fp-banner">' +
          '<span>🎯 ' + (
            st.editSubTool === 'draw'
              ? span3('Click 3+ corners on the floor plan to outline a new section, then click Finish Section.', '在平面图上依次点击 3 个以上角点绘制新分区，完成后点击“完成绘制”。', 'Haga clic en 3+ esquinas del plano para crear una zona.')
              : st.editSubTool === 'split'
                ? span3('Click 2 points across the selected section to split an open-plan area in two.', '在当前选中分区两侧各点一下（共 2 点）即可切分开放式空间。', 'Haga clic en 2 puntos para dividir la zona seleccionada.')
                : span3('Select any photo on the right, then click/drag on the floor plan to place its camera pin & drag the blue tip to aim.', '先在右侧点选照片，再点击或拖动平面图放置相机机位，拖动蓝色圆点旋转朝向。', 'Seleccione una foto y haga clic o arrastre en el plano para situar y orientar la cámara.')
          ) + '</span>' +
        '</div>'
      : '';

    var photoStageHtml = '';
    if (activePhotoEntry && activePhotoEntry.item) {
      var pItem = activePhotoEntry.item;
      var plObj = activePhotoEntry.placement;
      var visLabels = [];
      if (plObj && Array.isArray(plObj.visibleRoomIds)) {
        plObj.visibleRoomIds.forEach(function (vid) {
          if (vid === plObj.primaryRoomId) return;
          var vr = fp.rooms.filter(function (x) { return x.id === vid; })[0];
          if (vr) visLabels.push(vr.label);
        });
      }
      photoStageHtml =
        '<div class="fp-photo-stage">' +
          '<img id="fpActivePhotoImg" src="' + esc(pItem.url || pItem.thumbUrl) + '" alt="' + esc(pItem.roomTag || pItem.caption || 'Interior room photo') + '" decoding="async">' +
          (displayedPhotos.length > 1
            ? '<button type="button" class="fp-photo-nav prev" id="fpPrevPhotoBtn" aria-label="Previous photo">‹</button>' +
              '<button type="button" class="fp-photo-nav next" id="fpNextPhotoBtn" aria-label="Next photo">›</button>'
            : '') +
          '<div class="fp-photo-actions-overlay">' +
            (plObj
              ? '<button type="button" class="fp-pill-btn" id="fpJumpWalkBtn" style="padding:4px 10px;font-size:11px">🚶 ' + span3('Walk Here in 3D', '在此开启三维漫步', 'Caminar aquí en 3D') + '</button>'
              : '') +
            (pItem.isPano360
              ? '<button type="button" class="fp-pill-btn" id="fpJumpPanoBtn" style="padding:4px 10px;font-size:11px">🌐 360°</button>'
              : '') +
            '<button type="button" class="fp-pill-btn" id="fpOpenLightboxBtn" style="padding:4px 9px;font-size:11px" title="Expand photo">⤢</button>' +
          '</div>' +
        '</div>' +
        '<div class="fp-photo-meta">' +
          '<div>' +
            '<div class="fp-photo-title">' + esc((activeRoom && st.photoFilter === 'room') ? activeRoom.label : (pItem.roomTag || L3('Interior Photo', '室内实拍', 'Foto Interior'))) + '</div>' +
            '<div class="fp-photo-sub">' +
              esc(pItem.caption || pItem.sourceName || '') +
              (visLabels.length ? ' · ' + esc(L3('Also sees: ', '同时可见：', 'También ve: ') + visLabels.join(', ')) : '') +
            '</div>' +
          '</div>' +
          (plObj
            ? '<span class="fp-meta-badge">🧭 ' + Math.round(plObj.yawDeg) + '° · ' + Math.round(plObj.fovDeg || 84) + '° FOV</span>'
            : '<span class="fp-meta-badge">' + span3('Unmapped — click floor plan in Edit Mode', '未配准 — 编辑模式下点击平面图放置', 'Sin mapear') + '</span>') +
        '</div>';
    } else {
      photoStageHtml =
        '<div class="fp-photo-stage" style="flex-direction:column;gap:8px;padding:18px;text-align:center">' +
          '<div style="font:700 13px var(--font,Inter,system-ui,sans-serif);color:#64748b">' +
            (st.photoFilter === 'unmapped'
              ? span3('All interior gallery photos are mapped to floor plan sections.', '所有室内实拍照片均已配准至房间分区。', 'Todas las fotos interiores están mapeadas.')
              : span3('No interior photos mapped to this section yet.', '该房间分区暂未关联室内实拍照片。', 'Aún no hay fotos asociadas a esta zona.')) +
          '</div>' +
          '<div style="display:flex;gap:6px;flex-wrap:wrap;justify-content:center">' +
            (unmapped.length
              ? '<button type="button" class="fp-pill-btn" id="fpEmptyPinUnmappedBtn">📍 ' + span3('Pin Unmapped Photos (' + unmapped.length + ')', '标注未归类照片 (' + unmapped.length + ')', 'Ubicar fotos (' + unmapped.length + ')') + '</button>'
              : '') +
            '<button type="button" class="fp-pill-btn" id="fpEmptyEnter3dBtn">🧊 ' + span3('View in 3D Dollhouse', '查看三维沙盘', 'Ver Maqueta 3D') + '</button>' +
          '</div>' +
        '</div>';
    }

    var thumbsHtml = displayedPhotos.length
      ? '<div class="fp-thumb-strip">' +
          displayedPhotos.map(function (dp) {
            var isCur = dp.mediaId === st.activeMediaId;
            return '<button type="button" class="fp-thumb-btn' + (isCur ? ' on' : '') + '" data-fp-thumb="' + esc(dp.mediaId) + '">' +
              '<img src="' + esc(dp.item.thumbUrl || dp.item.url) + '" alt="' + esc(dp.item.roomTag || dp.item.caption || 'Room photo thumbnail') + '" loading="lazy" decoding="async">' +
            '</button>';
          }).join('') +
        '</div>'
      : '';

    var editDrawerHtml = '';
    if (st.editMode) {
      editDrawerHtml =
        '<div class="fp-edit-drawer" id="fpEditDrawer">' +
          '<div class="fp-edit-row">' +
            '<button type="button" class="fp-pill-btn' + (st.editSubTool === 'pin' ? ' active-edit' : '') + '" data-edit-tool="pin">📍 ' + span3('Pin / Aim Photo', '放置/旋转机位', 'Ubicar Cámara') + '</button>' +
            '<button type="button" class="fp-pill-btn' + (st.editSubTool === 'draw' ? ' active-edit' : '') + '" data-edit-tool="draw">✏️ ' + span3('Draw Section', '绘制新分区', 'Dibujar Zona') + '</button>' +
            (activeRoom ? '<button type="button" class="fp-pill-btn' + (st.editSubTool === 'split' ? ' active-edit' : '') + '" data-edit-tool="split">✂️ ' + span3('Split Section', '切分分区', 'Dividir Zona') + '</button>' : '') +
            (st.editSubTool === 'draw' && st.draftPolyUv.length >= 3
              ? '<button type="button" class="wk-pri-btn" id="fpFinishPolyBtn" style="padding:5px 11px;font-size:11.4px">✓ ' + span3('Finish Section', '完成绘制', 'Terminar Zona') + '</button>'
              : '') +
          '</div>' +
          (activeRoom
            ? '<div class="fp-edit-row">' +
                '<input type="text" id="fpRenameInput" value="' + esc(activeRoom.label) + '" maxlength="48" style="flex:1 1 130px" aria-label="Section name">' +
                '<select id="fpRoomTypeSelect" aria-label="Section type">' +
                  ['kitchen', 'living', 'dining', 'bedroom', 'bathroom', 'patio', 'laundry', 'other'].map(function (rt) {
                    return '<option value="' + rt + '"' + (classifyRoomPaletteKey(activeRoom) === rt ? ' selected' : '') + '>' + rt + '</option>';
                  }).join('') +
                '</select>' +
                '<button type="button" class="fp-pill-btn" id="fpApplyRenameBtn">' + span3('Rename', '重命名', 'Renombrar') + '</button>' +
              '</div>'
            : '') +
          '<div class="fp-edit-row" style="justify-content:space-between">' +
            '<button type="button" class="fp-pill-btn" id="fpDeleteFpBtn" style="color:#b91c1c">' + span3('Remove Plan', '移除户型图', 'Quitar Plano') + '</button>' +
            '<button type="button" class="wk-pri-btn" id="fpSaveEditsBtn" style="padding:6px 14px;font-size:12px"' + (st.savingEdits ? ' disabled' : '') + '>' +
              span3(st.savingEdits ? 'Saving…' : 'Save Floor Plan Map', st.savingEdits ? '保存中…' : '保存分区与机位', st.savingEdits ? 'Guardando…' : 'Guardar Mapa') +
            '</button>' +
          '</div>' +
        '</div>';
    }

    var aspectRatioCss = (fp.widthPx || 1000) + ' / ' + (fp.heightPx || 750);

    root.innerHTML =
      '<div class="fp-hdr-slot">' + headerHtml + editBannerHtml + '</div>' +
      '<div class="fp-split-grid">' +
        '<div class="fp-plan-pane">' +
          '<div class="fp-canvas-frame" id="fpCanvasFrame" style="aspect-ratio:' + aspectRatioCss + '">' +
            '<img class="fp-plan-img" src="' + esc(fp.imageUrl) + '" alt="' + esc(fp.title || 'Property floor plan') + '" decoding="async">' +
            '<svg class="fp-plan-svg" id="fpPlanSvg" viewBox="0 0 1000 1000" preserveAspectRatio="none">' +
              '<defs>' +
                '<radialGradient id="fpFrustumGrad" cx="50%" cy="50%" r="65%">' +
                  '<stop offset="0%" stop-color="#14b8a6" stop-opacity="0.46"></stop>' +
                  '<stop offset="100%" stop-color="#14b8a6" stop-opacity="0.03"></stop>' +
                '</radialGradient>' +
              '</defs>' +
              polysSvg +
              doorsSvg +
              '<g id="fpFrustumGroup" style="pointer-events:none">' +
                '<path id="fpFrustumPath" fill="url(#fpFrustumGrad)" stroke="#0f766e" stroke-width="2.2" stroke-opacity="0.75"></path>' +
                '<line id="fpFrustumAxis" stroke="#0f766e" stroke-width="2.4" stroke-dasharray="6 4"></line>' +
                '<circle id="fpFrustumDot" r="6" fill="#0f766e" stroke="#ffffff" stroke-width="2"></circle>' +
              '</g>' +
              pucksSvg +
              draftSvg +
            '</svg>' +
            '<div class="fp-labels-layer">' + labelsHtml + '</div>' +
          '</div>' +
          '<div class="fp-plan-foot">' +
            '<span>📐 ' + esc(scaleNote) + ' · ' + fp.rooms.length + ' ' + esc(L3('sections', '个分区', 'zonas')) + '</span>' +
            '<span>' + span3('Click any room section to view its photos · Click 3D Dollhouse or Walk Inside above', '点击任意房间查看实拍照片 · 点击上方“三维沙盘”或“第一人称漫步”进入三维空间', 'Haga clic en cualquier habitación para ver sus fotos o explore en 3D arriba') + '</span>' +
          '</div>' +
        '</div>' +
        '<div class="fp-photo-pane">' +
          '<div class="fp-pane-hdr">' +
            '<div class="fp-room-chips">' +
              fp.rooms.map(function (rm) {
                var isOn = st.photoFilter === 'room' && rm.id === st.activeRoomId;
                var c = roomCounts[rm.id] || 0;
                return '<button type="button" class="fp-room-chip' + (isOn ? ' on' : '') + '" data-room-chip="' + esc(rm.id) + '">' + esc(rm.label) + (c ? ' (' + c + ')' : '') + '</button>';
              }).join('') +
              '<button type="button" class="fp-room-chip' + (st.photoFilter === 'all' ? ' on' : '') + '" data-filter-chip="all">' + span3('All Mapped (' + fp.photoPlacements.length + ')', '全部已配准 (' + fp.photoPlacements.length + ')', 'Mapeadas (' + fp.photoPlacements.length + ')') + '</button>' +
              (unmapped.length || st.editMode
                ? '<button type="button" class="fp-room-chip' + (st.photoFilter === 'unmapped' ? ' on' : '') + '" data-filter-chip="unmapped">' + span3('Unmapped (' + unmapped.length + ')', '未归类 (' + unmapped.length + ')', 'Sin mapear (' + unmapped.length + ')') + '</button>'
                : '') +
            '</div>' +
          '</div>' +
          photoStageHtml +
          thumbsHtml +
          editDrawerHtml +
        '</div>' +
      '</div>';

    applyFrustumDomImmediate();
    bindToolbarEvents(root, fp);
    bind2DPlanEvents(root, fp, displayedPhotos);
  }

  function bindToolbarEvents(root, fp) {
    qAll('[data-fp-view]', root).forEach(function (btn) {
      btn.onclick = function () {
        var nextV = btn.getAttribute('data-fp-view') || '2d';
        if (nextV === st.viewMode) return;
        st.viewMode = nextV;
        renderFloorplanStage();
      };
    });

    var lvlSel = byId('fpLevelSelect');
    if (lvlSel) {
      lvlSel.onchange = function () {
        st.activeFpId = lvlSel.value;
        st.activeRoomId = '';
        renderFloorplanStage();
      };
    }

    var editBtn = byId('fpEditPinsBtn');
    if (editBtn) {
      editBtn.onclick = function () {
        st.editMode = !st.editMode;
        st.draftPolyUv = [];
        renderFloorplanStage();
      };
    }

    var reBtn = byId('fpReanalyzeBtn');
    if (reBtn) {
      reBtn.onclick = function () { triggerAnalyzeAndMap(fp ? fp.mediaId : ''); };
    }

    var upBtn = byId('fpUploadBtn');
    if (upBtn) {
      upBtn.onclick = function () {
        if (window.OpenEstateWalkinMedia && typeof window.OpenEstateWalkinMedia.openUpload === 'function') {
          window.OpenEstateWalkinMedia.openUpload({ defaultCategory: 'floorplan' });
        }
      };
    }

    var fsBtn = byId('fpFullscreenBtn');
    if (fsBtn) {
      fsBtn.onclick = function () {
        if (document.fullscreenElement) {
          if (document.exitFullscreen) document.exitFullscreen();
        } else if (root.requestFullscreen) {
          root.requestFullscreen().catch(function () {});
        }
      };
    }

    var disBtn = byId('fpDismissMsgBtn');
    if (disBtn) {
      disBtn.onclick = function () {
        st.statusMsg = '';
        renderFloorplanStage();
      };
    }
  }

  function bind2DPlanEvents(root, fp, displayedPhotos) {
    function selectRoom(rid) {
      st.activeRoomId = rid;
      st.photoFilter = 'room';
      var rPhotos = placementsForRoom(fp, rid);
      if (rPhotos.length) {
        st.activeMediaId = rPhotos[0].mediaId;
      }
      renderFloorplanStage();
      syncFrustumTargetFromActivePhoto(fp, true);
    }

    qAll('[data-room-id]', root).forEach(function (poly) {
      poly.addEventListener('click', function (ev) {
        if (st.editMode && (st.editSubTool === 'draw' || st.editSubTool === 'split' || st.editSubTool === 'pin')) return;
        ev.stopPropagation();
        selectRoom(poly.getAttribute('data-room-id') || '');
      });
    });

    qAll('[data-room-pill]', root).forEach(function (pill) {
      pill.onclick = function (ev) {
        ev.stopPropagation();
        selectRoom(pill.getAttribute('data-room-pill') || '');
      };
    });

    qAll('[data-room-chip]', root).forEach(function (chip) {
      chip.onclick = function () { selectRoom(chip.getAttribute('data-room-chip') || ''); };
    });

    qAll('[data-filter-chip]', root).forEach(function (fc) {
      fc.onclick = function () {
        st.photoFilter = fc.getAttribute('data-filter-chip') || 'all';
        renderFloorplanStage();
      };
    });

    qAll('[data-fp-thumb]', root).forEach(function (tb) {
      tb.onclick = function () {
        var mid = tb.getAttribute('data-fp-thumb') || '';
        if (!mid) return;
        st.activeMediaId = mid;
        var pl = findPlacementForMedia(fp, mid);
        if (pl && pl.primaryRoomId && st.photoFilter === 'all') {
          st.activeRoomId = pl.primaryRoomId;
        }
        renderFloorplanStage();
        syncFrustumTargetFromActivePhoto(fp, true);
      };
    });

    function cyclePhoto(delta) {
      if (!displayedPhotos.length) return;
      var curIdx = 0;
      for (var i = 0; i < displayedPhotos.length; i++) {
        if (displayedPhotos[i].mediaId === st.activeMediaId) { curIdx = i; break; }
      }
      var nextIdx = (curIdx + delta + displayedPhotos.length) % displayedPhotos.length;
      st.activeMediaId = displayedPhotos[nextIdx].mediaId;
      renderFloorplanStage();
      syncFrustumTargetFromActivePhoto(fp, true);
    }

    var prevBtn = byId('fpPrevPhotoBtn'), nextBtn = byId('fpNextPhotoBtn');
    if (prevBtn) prevBtn.onclick = function (ev) { ev.stopPropagation(); cyclePhoto(-1); };
    if (nextBtn) nextBtn.onclick = function (ev) { ev.stopPropagation(); cyclePhoto(1); };

    var activeImg = byId('fpActivePhotoImg');
    if (activeImg) {
      activeImg.onclick = function () {
        if (displayedPhotos.length > 1) cyclePhoto(1);
      };
    }

    var lbBtn = byId('fpOpenLightboxBtn');
    if (lbBtn) {
      lbBtn.onclick = function (ev) {
        ev.stopPropagation();
        if (window.OpenEstateWalkinMedia && typeof window.OpenEstateWalkinMedia.openLightboxForMediaId === 'function') {
          window.OpenEstateWalkinMedia.openLightboxForMediaId(st.activeMediaId);
        }
      };
    }

    var jumpWalk = byId('fpJumpWalkBtn');
    if (jumpWalk) {
      jumpWalk.onclick = function (ev) {
        ev.stopPropagation();
        st.viewMode = 'walk';
        renderFloorplanStage();
      };
    }

    var jumpPano = byId('fpJumpPanoBtn');
    if (jumpPano) {
      jumpPano.onclick = function (ev) {
        ev.stopPropagation();
        if (window.OpenEstateWalkinMedia && typeof window.OpenEstateWalkinMedia.openWalkin === 'function') {
          st.active = false;
          window.OpenEstateWalkinMedia.openWalkin(st.activeMediaId);
        }
      };
    }

    var emptyPinBtn = byId('fpEmptyPinUnmappedBtn');
    if (emptyPinBtn) {
      emptyPinBtn.onclick = function () {
        st.editMode = true;
        st.editSubTool = 'pin';
        st.photoFilter = 'unmapped';
        renderFloorplanStage();
      };
    }

    var empty3dBtn = byId('fpEmptyEnter3dBtn');
    if (empty3dBtn) {
      empty3dBtn.onclick = function () {
        st.viewMode = 'dollhouse';
        renderFloorplanStage();
      };
    }

    // Camera puck clicks & interactive Pin / Edit drag-and-rotate
    var svgEl = byId('fpPlanSvg');
    function clientToPlanUv(ev) {
      if (!svgEl) return [0.5, 0.5];
      var rect = svgEl.getBoundingClientRect();
      return [
        clamp(Math.round(((ev.clientX - rect.left) / Math.max(1, rect.width)) * 10000) / 10000, 0.01, 0.99),
        clamp(Math.round(((ev.clientY - rect.top) / Math.max(1, rect.height)) * 10000) / 10000, 0.01, 0.99)
      ];
    }
    function roomContainingUv(u, v) {
      for (var i = 0; i < fp.rooms.length; i++) {
        if (pointInPolygonUv(u, v, fp.rooms[i].polygonUv)) return fp.rooms[i].id;
      }
      return st.activeRoomId || (fp.rooms[0] ? fp.rooms[0].id : '');
    }

    qAll('[data-puck-idx]', root).forEach(function (puckEl) {
      puckEl.addEventListener('click', function (ev) {
        if (st.editMode) return;
        ev.stopPropagation();
        var mid = puckEl.getAttribute('data-puck-media') || '';
        var pl = findPlacementForMedia(fp, mid);
        if (pl) {
          st.activeMediaId = mid;
          if (pl.primaryRoomId) st.activeRoomId = pl.primaryRoomId;
          st.photoFilter = 'room';
          renderFloorplanStage();
          syncFrustumTargetFromActivePhoto(fp, true);
        }
      });
    });

    if (st.editMode && svgEl) {
      svgEl.addEventListener('pointerdown', function (ev) {
        var rotAttr = ev.target && ev.target.getAttribute ? ev.target.getAttribute('data-puck-rot') : null;
        if (rotAttr !== null && rotAttr !== '') {
          ev.stopPropagation();
          st.dragPinState = { placementIdx: +rotAttr, mode: 'rotate' };
          return;
        }
        var puckGrp = ev.target && ev.target.closest ? ev.target.closest('[data-puck-idx]') : null;
        if (puckGrp && st.editSubTool === 'pin') {
          ev.stopPropagation();
          var pIdx = +(puckGrp.getAttribute('data-puck-idx') || 0);
          if (fp.photoPlacements[pIdx]) st.activeMediaId = fp.photoPlacements[pIdx].mediaId;
          st.dragPinState = { placementIdx: pIdx, mode: 'move' };
          return;
        }

        var uv = clientToPlanUv(ev);
        if (st.editSubTool === 'draw') {
          st.draftPolyUv.push(uv);
          renderFloorplanStage();
          return;
        }
        if (st.editSubTool === 'split') {
          st.draftPolyUv.push(uv);
          if (st.draftPolyUv.length >= 2) {
            var targetRm = fp.rooms.filter(function (r) { return r.id === st.activeRoomId; })[0];
            var halves = targetRm ? splitPolygonByLine(targetRm.polygonUv, st.draftPolyUv[0], st.draftPolyUv[1]) : null;
            st.draftPolyUv = [];
            if (halves) {
              targetRm.polygonUv = halves[0];
              targetRm.centroidUv = polygonCentroidUv(halves[0]);
              var newId = 'r' + (fp.rooms.length + 1) + '_' + (Date.now() % 1000);
              fp.rooms.push({
                id: newId,
                label: targetRm.label + ' B',
                roomType: targetRm.roomType,
                polygonUv: halves[1],
                centroidUv: polygonCentroidUv(halves[1]),
                dimensionsText: ''
              });
              fp.walls = deriveWallsFromRooms(fp.rooms, null, 0, 0);
              st.dirtyEdits = true;
              st.editSubTool = 'pin';
            }
          }
          renderFloorplanStage();
          return;
        }

        // Place or move camera pin for st.activeMediaId
        if (st.editSubTool === 'pin' && st.activeMediaId) {
          var hitRoomId = roomContainingUv(uv[0], uv[1]);
          var existingIdx = -1;
          for (var k = 0; k < fp.photoPlacements.length; k++) {
            if (fp.photoPlacements[k].mediaId === st.activeMediaId) { existingIdx = k; break; }
          }
          if (existingIdx >= 0) {
            fp.photoPlacements[existingIdx].cameraUv = uv;
            fp.photoPlacements[existingIdx].primaryRoomId = hitRoomId;
            fp.photoPlacements[existingIdx].source = 'manual';
            st.dragPinState = { placementIdx: existingIdx, mode: 'move' };
          } else {
            fp.photoPlacements.push({
              mediaId: st.activeMediaId,
              primaryRoomId: hitRoomId,
              visibleRoomIds: hitRoomId ? [hitRoomId] : [],
              cameraUv: uv,
              yawDeg: 0,
              fovDeg: 84,
              confidence: 1.0,
              source: 'manual'
            });
            if (hitRoomId) st.activeRoomId = hitRoomId;
            st.photoFilter = 'room';
          }
          st.dirtyEdits = true;
          syncFrustumTargetFromActivePhoto(fp, false);
          renderFloorplanStage();
        }
      });

      svgEl.addEventListener('pointermove', function (ev) {
        if (!st.dragPinState) return;
        var pl = fp.photoPlacements[st.dragPinState.placementIdx];
        if (!pl) return;
        var uv = clientToPlanUv(ev);
        if (st.dragPinState.mode === 'move') {
          pl.cameraUv = uv;
          pl.primaryRoomId = roomContainingUv(uv[0], uv[1]);
          pl.source = 'manual';
        } else if (st.dragPinState.mode === 'rotate') {
          var dx = uv[0] - pl.cameraUv[0], dy = uv[1] - pl.cameraUv[1];
          pl.yawDeg = normalizeAngleDeg(Math.round(radToDeg(Math.atan2(dx, -dy))));
          pl.source = 'manual';
        }
        st.dirtyEdits = true;
        syncFrustumTargetFromActivePhoto(fp, false);
      });

      var endDrag = function () {
        if (st.dragPinState) {
          st.dragPinState = null;
          renderFloorplanStage();
        }
      };
      svgEl.addEventListener('pointerup', endDrag);
      svgEl.addEventListener('pointercancel', endDrag);
    }

    qAll('[data-edit-tool]', root).forEach(function (b) {
      b.onclick = function () {
        st.editSubTool = b.getAttribute('data-edit-tool') || 'pin';
        st.draftPolyUv = [];
        renderFloorplanStage();
      };
    });

    var finPoly = byId('fpFinishPolyBtn');
    if (finPoly) {
      finPoly.onclick = function () {
        if (st.draftPolyUv.length >= 3) {
          var polyCopy = st.draftPolyUv.slice();
          st.draftPolyUv = [];
          var nid = 'r' + (fp.rooms.length + 1) + '_' + (Date.now() % 1000);
          fp.rooms.push({
            id: nid,
            label: L3('Section ' + (fp.rooms.length + 1), '分区 ' + (fp.rooms.length + 1), 'Zona ' + (fp.rooms.length + 1)),
            roomType: 'room',
            polygonUv: polyCopy,
            centroidUv: polygonCentroidUv(polyCopy),
            dimensionsText: ''
          });
          fp.walls = deriveWallsFromRooms(fp.rooms, null, 0, 0);
          st.activeRoomId = nid;
          st.editSubTool = 'pin';
          st.dirtyEdits = true;
          renderFloorplanStage();
        }
      };
    }

    var renBtn = byId('fpApplyRenameBtn');
    if (renBtn) {
      renBtn.onclick = function () {
        var inp = byId('fpRenameInput'), sel = byId('fpRoomTypeSelect');
        var rm = fp.rooms.filter(function (r) { return r.id === st.activeRoomId; })[0];
        if (rm && inp && inp.value.trim()) {
          rm.label = inp.value.trim().slice(0, 48);
          if (sel) rm.roomType = sel.value;
          st.dirtyEdits = true;
          renderFloorplanStage();
        }
      };
    }

    var saveBtn = byId('fpSaveEditsBtn');
    if (saveBtn) saveBtn.onclick = saveFloorPlanEdits;
    var delBtn = byId('fpDeleteFpBtn');
    if (delBtn) delBtn.onclick = deleteActiveFloorPlan;
  }

  function render3DStage(root, fp, headerHtml) {
    var radarPolys = fp.rooms.map(function (rm) {
      var cols = roomColors(rm, st.isDark);
      var pts = (rm.polygonUv || []).map(function (uv) {
        return (uv[0] * 1000).toFixed(1) + ',' + (uv[1] * 1000).toFixed(1);
      }).join(' ');
      return '<polygon data-radar-room="' + esc(rm.id) + '" points="' + pts + '" fill="' + cols.fill + '" stroke="' + cols.stroke + '" stroke-width="14" style="cursor:pointer"></polygon>';
    }).join('');

    var roomTags3d = fp.rooms.map(function (rm) {
      return '<button type="button" class="fp-3d-room-tag" data-3d-room="' + esc(rm.id) + '">' + esc(rm.label) + '</button>';
    }).join('');

    root.innerHTML =
      '<div class="fp-hdr-slot">' + headerHtml + '</div>' +
      '<div class="fp-3d-viewport" id="fp3dViewport">' +
        '<canvas class="fp-3d-canvas" id="fp3dCanvas"></canvas>' +
        '<div class="fp-walk-photo-layer" id="fpWalkAuthenticPhotoLayer">' +
          '<img id="fpWalkAuthenticPhotoImg" alt="" decoding="async">' +
        '</div>' +
        '<div class="fp-honesty-badge" id="fpSchematicBadge">' +
          '<b>ⓘ</b> ' +
          span3(
            'Schematic 3D from 2D floor plan — authentic photos shown at viewpoints',
            '基于二维平面图的示意性三维空间 — 各视点均展示真实房源照片',
            'Esquema 3D derivado del plano 2D — fotos auténticas en cada punto de vista'
          ) +
        '</div>' +
        '<div class="fp-3d-labels-layer" id="fp3dLabelsLayer">' + roomTags3d + '</div>' +
        '<div class="fp-walk-chevrons" id="fpWalkChevronsLayer"></div>' +
        '<div class="fp-mini-radar" id="fpMiniRadar">' +
          '<div class="fp-mini-radar-hdr">' +
            '<span>' + span3('Floor Radar', '平面雷达', 'Radar') + '</span>' +
            '<button type="button" class="wk-hud-btn" id="fpRadarDollhouseBtn" style="height:20px;font-size:10.5px;padding:0 6px" title="Overhead 3D Dollhouse">🧊 3D</button>' +
          '</div>' +
          '<svg viewBox="0 0 1000 1000" preserveAspectRatio="xMidYMid meet">' +
            radarPolys +
            '<path id="fpRadarCone" fill="rgba(20,184,166,0.42)" stroke="#14b8a6" stroke-width="16" style="pointer-events:none;display:none"></path>' +
            '<circle id="fpRadarDot" r="34" fill="#0f766e" stroke="#ffffff" stroke-width="14" style="pointer-events:none;display:none"></circle>' +
          '</svg>' +
        '</div>' +
        '<div class="fp-walk-hud-bar">' +
          '<button type="button" class="wk-hud-btn" id="fpStepBackBtn" title="Step back">↓</button>' +
          '<button type="button" class="wk-hud-btn" id="fpStepFwdBtn" title="Step forward">↑</button>' +
          '<button type="button" class="wk-hud-btn" id="fpTurnLeftBtn" title="Turn left">↺</button>' +
          '<button type="button" class="wk-hud-btn" id="fpTurnRightBtn" title="Turn right">↻</button>' +
          '<button type="button" class="wk-hud-btn" id="fpDollhouseEscapeBtn" style="font-size:11.5px;padding:0 9px">🧊 ' + span3('Dollhouse', '三维全景', 'Maqueta') + '</button>' +
        '</div>' +
        '<div class="wk-loading" id="fp3dLoadingBox">' + span3('Building 3D extruded floor plan…', '正在构建三维挤出户型空间…', 'Construyendo modelo 3D del plano…') + '</div>' +
      '</div>';

    bindToolbarEvents(root, fp);

    var ensureThreeFn = (window.OpenEstateWalkinMedia && typeof window.OpenEstateWalkinMedia.ensureThree === 'function')
      ? window.OpenEstateWalkinMedia.ensureThree
      : (Core && typeof Core.loadThreeJs === 'function' ? function () { return Core.loadThreeJs(); } : null);

    if (!ensureThreeFn) {
      var lb0 = byId('fp3dLoadingBox');
      if (lb0) lb0.textContent = L3('3D engine unavailable.', '三维引擎不可用。', 'Motor 3D no disponible.');
      return;
    }

    ensureThreeFn().then(function (THREE) {
      var vp = byId('fp3dViewport'), cvs = byId('fp3dCanvas');
      if (!vp || !cvs) return;
      var lb = byId('fp3dLoadingBox');
      if (lb) lb.style.display = 'none';

      st.engine3d = createWalkthrough3DEngine(THREE, {
        viewport: vp,
        canvas: cvs,
        photoLayer: byId('fpWalkAuthenticPhotoLayer'),
        photoImg: byId('fpWalkAuthenticPhotoImg'),
        labelsLayer: byId('fp3dLabelsLayer'),
        chevronsLayer: byId('fpWalkChevronsLayer'),
        radarConeEl: byId('fpRadarCone'),
        radarDotEl: byId('fpRadarDot')
      }, fp);

      qAll('[data-3d-room]', root).forEach(function (tag) {
        tag.onclick = function (ev) {
          ev.stopPropagation();
          var rid = tag.getAttribute('data-3d-room');
          if (rid && st.engine3d) st.engine3d.jumpToRoom(rid);
        };
      });
      qAll('[data-radar-room]', root).forEach(function (poly) {
        poly.addEventListener('click', function (ev) {
          ev.stopPropagation();
          var rid = poly.getAttribute('data-radar-room');
          if (rid && st.engine3d) st.engine3d.jumpToRoom(rid);
        });
      });
      var dhBtn1 = byId('fpRadarDollhouseBtn'), dhBtn2 = byId('fpDollhouseEscapeBtn');
      if (dhBtn1) dhBtn1.onclick = function () { if (st.engine3d) st.engine3d.setViewMode('dollhouse'); };
      if (dhBtn2) dhBtn2.onclick = function () { if (st.engine3d) st.engine3d.setViewMode('dollhouse'); };
      var fwdBtn = byId('fpStepFwdBtn'), backBtn = byId('fpStepBackBtn');
      if (fwdBtn) fwdBtn.onclick = function () { if (st.engine3d) st.engine3d.stepForward(1); };
      if (backBtn) backBtn.onclick = function () { if (st.engine3d) st.engine3d.stepForward(-1); };
      var tlBtn = byId('fpTurnLeftBtn'), trBtn = byId('fpTurnRightBtn');
      if (tlBtn) tlBtn.onclick = function () { if (st.engine3d) st.engine3d.turnBy(-28); };
      if (trBtn) trBtn.onclick = function () { if (st.engine3d) st.engine3d.turnBy(28); };
    }).catch(function () {
      var lb = byId('fp3dLoadingBox');
      if (lb) lb.textContent = L3('Interactive 3D walkthrough is not supported in this browser.', '当前浏览器暂不支持 3D 三维漫步。', 'El recorrido 3D interactivo no es compatible con este navegador.');
    });
  }

  /* ------------------------------------------------------------------ Boot, Theme Watchers & Keyboard Shortcuts */
  function onThemeChange() {
    var dark = isDarkSchemeActive();
    if (dark === st.isDark) return;
    st.isDark = dark;
    if (st.engine3d) {
      st.engine3d.updateTheme(dark);
    }
    if (st.active && st.viewMode === '2d') {
      renderFloorplanStage();
    }
  }

  function bootFloorplanWalkthrough() {
    injectStyles();
    st.slug = resolveSlug();
    st.isDark = isDarkSchemeActive();
    syncFromEmbeddedReport();
    enhanceHeroSwitcherDom();

    // Live OS color scheme listener per public/AGENTS.md
    if (Core && typeof Core.onSystemColorSchemeChange === 'function') {
      Core.onSystemColorSchemeChange(onThemeChange);
    } else if (typeof window.matchMedia === 'function') {
      try {
        var mq = window.matchMedia('(prefers-color-scheme: dark)');
        if (mq && typeof mq.addEventListener === 'function') {
          mq.addEventListener('change', onThemeChange);
        }
      } catch (e) {}
    }

    // Observe #heroMediaBento re-renders & html lang / data-theme mutations
    var bentoMount = byId('heroMediaBento');
    if (typeof MutationObserver !== 'undefined' && bentoMount) {
      new MutationObserver(function () {
        if (st.enhancing) return;
        if (!byId('mediaTabFloorplan') || (st.stageRoot && st.stageRoot.parentNode !== bentoMount)) {
          enhanceHeroSwitcherDom();
        }
      }).observe(bentoMount, { childList: true });
    }

    if (typeof MutationObserver !== 'undefined' && document.documentElement && document.documentElement.nodeType === 1) {
      new MutationObserver(function (muts) {
        for (var i = 0; i < muts.length; i++) {
          if (muts[i].attributeName === 'data-theme') onThemeChange();
          if (muts[i].attributeName === 'lang' && st.active) renderFloorplanStage();
        }
      }).observe(document.documentElement, { attributes: true, attributeFilter: ['lang', 'data-theme'] });
    }

    // Sync with OpenEstateWalkinMedia mode & manifest events
    window.addEventListener('oe:hero-media-mode', function (ev) {
      var mode = ev && ev.detail && ev.detail.mode;
      var wasActive = st.active;
      st.active = (mode === 'floorplan');
      var stage = ensureStageRoot();
      stage.classList.toggle('hero-parked', !st.active);
      var tab = byId('mediaTabFloorplan');
      if (tab) tab.classList.toggle('on', st.active);
      if (st.active && !wasActive) {
        renderFloorplanStage();
      } else if (!st.active && wasActive) {
        destroy3DEngine();
      }
    });

    if (window.OpenEstateWalkinMedia && typeof window.OpenEstateWalkinMedia.onManifestUpdate === 'function') {
      window.OpenEstateWalkinMedia.onManifestUpdate(function (mf) {
        if (mf && Array.isArray(mf.floorPlans)) {
          adoptFloorPlansList(mf.floorPlans);
        } else {
          syncTabBadge();
          decorateFloorplanBentoTiles();
        }
      });
    }

    document.addEventListener('keydown', function (ev) {
      if (!st.active || !st.engine3d) return;
      var tag = ev.target && ev.target.tagName ? ev.target.tagName.toLowerCase() : '';
      if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
      if (ev.key === 'Escape' && st.viewMode === 'walk') {
        st.engine3d.setViewMode('dollhouse');
      } else if (ev.key === 'ArrowUp' || ev.key === 'w' || ev.key === 'W') {
        ev.preventDefault();
        st.engine3d.stepForward(1);
      } else if (ev.key === 'ArrowDown' || ev.key === 's' || ev.key === 'S') {
        ev.preventDefault();
        st.engine3d.stepForward(-1);
      } else if (ev.key === 'ArrowLeft' || ev.key === 'a' || ev.key === 'A') {
        ev.preventDefault();
        st.engine3d.turnBy(-24);
      } else if (ev.key === 'ArrowRight' || ev.key === 'd' || ev.key === 'D') {
        ev.preventDefault();
        st.engine3d.turnBy(24);
      }
    });

    document.addEventListener('fullscreenchange', function () {
      if (st.engine3d) st.engine3d.resize();
    });

    fetchFloorPlansFromServer();
  }

  window.OpenEstateFloorplan = {
    openFloorplan: openFloorplanMode,
    analyzeAndMap: triggerAnalyzeAndMap,
    parseImageProgrammatic: analyzeFloorPlanImageProgrammatic,
    parseRasterPixelsProgrammatic: parseRasterPixelsProgrammatic,
    getState: function () {
      return {
        active: st.active,
        viewMode: st.viewMode,
        floorPlans: st.floorPlans.slice(),
        activeFpId: st.activeFpId,
        activeRoomId: st.activeRoomId,
        activeMediaId: st.activeMediaId
      };
    },
    setFloorPlans: adoptFloorPlansList,
    onFloorplanUploaded: function (mediaId) {
      st.selectedCandidateMediaId = mediaId;
      openFloorplanMode({ mediaId: mediaId });
      triggerAnalyzeAndMap(mediaId);
    }
  };

  if (document.readyState === 'loading' && document.addEventListener) {
    document.addEventListener('DOMContentLoaded', bootFloorplanWalkthrough);
  } else {
    bootFloorplanWalkthrough();
  }
})();
