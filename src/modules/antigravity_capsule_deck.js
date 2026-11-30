(() => {
  const OWNER = __AGYKIT_OWNER__;
  const HASH = __AGYKIT_HASH__;
  const BINDING = '__agyKitBridge';

  if (globalThis.__agyKitDeck && globalThis.__agyKitDeck.owner > OWNER) {
    return 'superseded';
  }
  if (globalThis.__agyKitDeck) {
    try { globalThis.__agyKitDeck.dispose(); } catch {}
  }

  let latestData = null;
  let latestPath = '';
  let disposed = false;
  let openPanel = null;
  let switchingAccountId = null;
  let switchClickedAt = 0;
  let switchGuardTimer = null;
  let lastHandledNoticeSeq = 0;
  let lastHeartbeatAt = Date.now();
  const HEARTBEAT_TIMEOUT_MS = 8000;

  // 差量更新 DOM，避免定时刷新整块重建节点导致列表滚动重置与悬停闪烁
  const setHtml = (el, html) => {
    if (!el || el.__akHtml === html) return false;
    el.__akHtml = html;
    el.innerHTML = html;
    return true;
  };
  const setText = (el, text) => {
    if (!el) return;
    const next = String(text ?? '');
    if (el.textContent !== next) el.textContent = next;
  };

  const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => (
    { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]
  ));

  const callBridge = (payload) => {
    try {
      const fn = globalThis[BINDING];
      if (typeof fn === 'function') {
        fn(JSON.stringify(payload));
        return true;
      }
    } catch {}
    return false;
  };

  function clearSwitchingState() {
    switchingAccountId = null;
    switchClickedAt = 0;
    if (switchGuardTimer) {
      clearTimeout(switchGuardTimer);
      switchGuardTimer = null;
    }
  }

  function detectHostDark() {
    const html = document.documentElement;
    const body = document.body;
    const checkAttrs = (el) => {
      if (!el) return null;
      if (el.classList && el.classList.contains('dark')) return true;
      if (el.classList && el.classList.contains('light')) return false;
      const dt = (el.getAttribute('data-theme') || el.getAttribute('data-color-scheme') || '').toLowerCase();
      if (dt.includes('dark')) return true;
      if (dt.includes('light')) return false;
      return null;
    };
    const byAttr = checkAttrs(html) ?? checkAttrs(body);
    if (byAttr !== null) return byAttr;
    try {
      const target = body || html;
      if (target) {
        const bg = getComputedStyle(target).backgroundColor || '';
        const m = bg.match(/rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)(?:\s*,\s*([\d.]+))?\s*\)/i);
        if (m && (m[4] === undefined || Number(m[4]) > 0.1)) {
          const lum = 0.299 * Number(m[1]) + 0.587 * Number(m[2]) + 0.114 * Number(m[3]);
          return lum < 128;
        }
      }
    } catch {}
    return Boolean(window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches);
  }

  function findFooterLeft() {
    let best = null;
    let bestW = 0;
    for (const el of document.querySelectorAll('.agy-composer-footer > div:first-child')) {
      try {
        if (typeof el.checkVisibility === 'function' && !el.checkVisibility({ opacityProperty: true, visibilityProperty: true })) {
          continue;
        }
      } catch {}
      const r = el.getBoundingClientRect();
      if (r.width <= 0 || r.height <= 0) continue;
      if (Math.min(r.bottom, window.innerHeight) <= Math.max(r.top, 0)) continue;
      const w = Math.min(r.right, window.innerWidth) - Math.max(r.left, 0);
      if (w > bestW) {
        best = el;
        bestW = w;
      }
    }
    return best;
  }

  function readSelectedModelText(footerLeft) {
    if (!footerLeft) return '';
    const parts = [];
    for (const child of footerLeft.children) {
      if (child.id === 'agykit-capsule-host') continue;
      const t = (child.textContent || '').trim();
      if (t) parts.push(t);
    }
    return parts.join(' ').toLowerCase();
  }

  function matchQuotaGroup(groups, modelText) {
    if (!Array.isArray(groups) || groups.length === 0) return null;
    const text = (modelText || '').toLowerCase();
    const score = (g) => {
      const name = (g.displayName || '').toLowerCase();
      const desc = (g.description || '').toLowerCase();
      if ((text.includes('claude') || text.includes('sonnet') || text.includes('opus') || text.includes('gpt'))
        && (name.includes('claude') || name.includes('3p') || desc.includes('claude'))) return 95;
      if ((text.includes('gemini') || text.includes('neon') || text.includes('carbon')
        || text.includes('hydrogen') || text.includes('argon') || text.includes('orchestrator')
        || text.includes('flash'))
        && (name.includes('gemini') || desc.includes('gemini'))) return 90;
      return 0;
    };
    let best = null;
    let bestScore = 0;
    for (const g of groups) {
      const s = score(g);
      if (s > bestScore) {
        bestScore = s;
        best = g;
      }
    }
    return best || groups[0];
  }

  const STYLE_TEXT = `
    #ak-strip, #ak-strip * { box-sizing: border-box; }
    #ak-strip {
      --ak-surface: #FFFFFF;
      --ak-surface-subtle: #F8F9FA;
      --ak-hover: #F1F3F4;
      --ak-border: #E8EAED;
      --ak-text: #202124;
      --ak-text-sec: #5F6368;
      --ak-text-muted: #80868B;
      --ak-selected-bg: #EDF4FE;
      --ak-selected-border: #D2E3FC;
      --ak-accent: #1A73E8;
      --ak-cap-bg: #F8F9FA;
      --ak-cap-border: #E8EAED;
      --ak-cap-sel-bg: #FFFFFF;
      --ak-cap-sel-border: #D2E3FC;
      --ak-cap-dep-bg: #FFF7F6;
      --ak-cap-dep-border: #F6AEA9;
      --ak-track: #E4E6E9;
      --ak-track-empty: #FCE8E6;
      --ak-ok-wk: #9BC396;
      --ak-ok-5h: #4D8B46;
      --ak-warn-wk: #E6B87A;
      --ak-warn-5h: #D98218;
      --ak-low-wk: #EA8D86;
      --ak-low-5h: #D93025;
      --ak-ok-bg: #EBF5EA;
      --ak-ok-border: #C6DFC3;
      --ak-ok-text: #4D8B46;
      --ak-err-bg: #FCE8E6;
      --ak-err-border: #F6AEA9;
      --ak-err-text: #D93025;
      --ak-warn-text: #D98218;
      --ak-shadow: 0 8px 24px rgba(32, 33, 36, 0.14), 0 2px 6px rgba(32, 33, 36, 0.08);
      --ak-tip-shadow: 0 4px 12px rgba(32, 33, 36, 0.14);

      display: inline-flex;
      align-items: center;
      flex-shrink: 0;
      gap: 2px;
      margin-left: 6px;
      margin-right: 4px;
      font-size: 12px;
      font-family: "Microsoft YaHei UI", "Microsoft YaHei", system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      color: var(--ak-text-sec);
      user-select: none;
      position: relative;
      line-height: 1.25;
      -webkit-font-smoothing: antialiased;
    }
    #ak-strip[data-theme="dark"] {
      --ak-surface: #1E1F22;
      --ak-surface-subtle: #25262B;
      --ak-hover: #2B2D33;
      --ak-border: #33353A;
      --ak-text: #E8EAED;
      --ak-text-sec: #9AA0A6;
      --ak-text-muted: #757B82;
      --ak-selected-bg: rgba(138, 180, 248, 0.14);
      --ak-selected-border: rgba(138, 180, 248, 0.38);
      --ak-accent: #8AB4F8;
      --ak-cap-bg: #25262B;
      --ak-cap-border: #33353A;
      --ak-cap-sel-bg: #1A2230;
      --ak-cap-sel-border: rgba(138, 180, 248, 0.38);
      --ak-cap-dep-bg: rgba(242, 139, 130, 0.12);
      --ak-cap-dep-border: rgba(242, 139, 130, 0.45);
      --ak-track: #35373D;
      --ak-track-empty: rgba(242, 139, 130, 0.22);
      --ak-ok-wk: #5C8D58;
      --ak-ok-5h: #81C995;
      --ak-warn-wk: #9E7843;
      --ak-warn-5h: #F5B041;
      --ak-low-wk: #A54B46;
      --ak-low-5h: #F28B82;
      --ak-ok-bg: rgba(129, 201, 149, 0.16);
      --ak-ok-border: rgba(129, 201, 149, 0.34);
      --ak-ok-text: #81C995;
      --ak-err-bg: rgba(242, 139, 130, 0.16);
      --ak-err-border: rgba(242, 139, 130, 0.38);
      --ak-err-text: #F28B82;
      --ak-warn-text: #F5B041;
      --ak-shadow: 0 8px 24px rgba(0, 0, 0, 0.42), 0 2px 6px rgba(0, 0, 0, 0.24);
      --ak-tip-shadow: 0 4px 14px rgba(0, 0, 0, 0.36);
    }

    #ak-strip .ak-grp {
      position: relative;
      display: inline-flex;
      align-items: center;
    }
    #ak-strip .ak-grp[hidden] { display: none; }
    #ak-strip .ak-pill {
      position: relative;
      display: inline-flex;
      align-items: center;
      gap: 4px;
      padding: 3px 6px;
      border-radius: 6px;
      background: transparent;
      border: none;
      color: inherit;
      font: inherit;
      white-space: nowrap;
      cursor: pointer;
      transition: background 0.14s ease, color 0.14s ease;
    }
    #ak-strip .ak-grp:hover > .ak-pill,
    #ak-strip .ak-grp[data-pinned="true"] > .ak-pill {
      background: var(--ak-hover);
      color: var(--ak-text);
    }
    #ak-strip .ak-gear-btn { padding: 3px 5px; }
    #ak-strip .ak-pill-compact { gap: 2.5px; }
    #ak-strip .ak-compact-ico {
      font-size: 11px;
      line-height: 1;
      display: inline-flex;
      align-items: center;
    }
    #ak-strip .ak-val {
      font-weight: 500;
      font-variant-numeric: tabular-nums;
    }
    #ak-strip .ak-warn { color: var(--ak-warn-text) !important; }
    #ak-strip .ak-crit { color: var(--ak-err-text) !important; }
    #ak-strip .ak-muted { color: var(--ak-text-sec); }

    #ak-strip [data-tip]::after {
      content: attr(data-tip);
      position: absolute;
      bottom: calc(100% + 6px);
      left: 50%;
      transform: translate(-50%, 2px);
      padding: 3px 7px;
      border-radius: 6px;
      background: var(--ak-surface);
      border: 1px solid var(--ak-border);
      box-shadow: var(--ak-tip-shadow);
      color: var(--ak-text);
      font-size: 11px;
      font-weight: 500;
      line-height: 1.3;
      white-space: nowrap;
      pointer-events: none;
      z-index: 999999;
      opacity: 0;
      visibility: hidden;
      transition: opacity 0.14s ease 0s, transform 0.14s ease 0s, visibility 0s linear 0.14s;
    }
    #ak-strip [data-tip]:hover::after {
      opacity: 1;
      visibility: visible;
      transform: translate(-50%, 0);
      transition-delay: 0.2s, 0.2s, 0.2s;
    }
    #ak-strip .ak-grp[data-pinned="true"] [data-tip]::after {
      opacity: 0 !important;
      visibility: hidden !important;
      transition-delay: 0s !important;
    }

    #ak-strip .ak-badge {
      font-size: 10px;
      font-weight: 600;
      padding: 1px 5px;
      border-radius: 4px;
      line-height: 1.25;
      letter-spacing: 0.01em;
      flex-shrink: 0;
      border: 1px solid transparent;
    }
    #ak-strip .ak-badge-ok {
      background: var(--ak-ok-bg);
      border-color: var(--ak-ok-border);
      color: var(--ak-ok-text);
    }
    #ak-strip .ak-badge-err {
      background: var(--ak-err-bg);
      border-color: var(--ak-err-border);
      color: var(--ak-err-text);
    }

    #ak-strip .ak-rot-bar {
      display: inline-flex;
      align-items: center;
      gap: 4px;
      padding: 2px 6px;
      border-radius: 6px;
      background: var(--ak-err-bg);
      border: 1px solid var(--ak-err-border);
      color: var(--ak-err-text);
      font-size: 11px;
      font-weight: 500;
      white-space: nowrap;
    }
    #ak-strip .ak-notice-ok {
      background: var(--ak-ok-bg);
      border-color: var(--ak-ok-border);
      color: var(--ak-ok-text);
    }

    /* 弹出面板支持窄视口自动右对齐防溢出 */
    #ak-strip .ak-pop {
      position: absolute;
      bottom: calc(100% + 8px);
      left: 0;
      width: 232px;
      background: var(--ak-surface);
      border: 1px solid var(--ak-border);
      border-radius: 10px;
      padding: 7px 8px;
      box-shadow: var(--ak-shadow);
      z-index: 999999;
      color: var(--ak-text);
      font-size: 12px;
      line-height: 1.4;
    }
    #ak-strip .ak-pop[data-align-right="true"] {
      left: auto;
      right: 0;
    }

    #ak-strip .ak-acc-hover-pop {
      opacity: 0;
      visibility: hidden;
      pointer-events: none;
      transform: translateY(2px);
      transition: opacity 0.14s ease 0s, transform 0.14s ease 0s, visibility 0s linear 0.14s;
    }
    #ak-strip .ak-grp[data-grp="account"]:not([data-pinned="true"]):hover .ak-acc-hover-pop {
      opacity: 1;
      visibility: visible;
      transform: translateY(0);
      transition-delay: 0.2s, 0.2s, 0.2s;
    }
    #ak-strip .ak-q-row {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      padding: 2px 2px;
      font-size: 11.5px;
      font-variant-numeric: tabular-nums;
    }

    #ak-strip .ak-click-pop {
      display: none;
      pointer-events: auto;
    }
    #ak-strip .ak-grp[data-pinned="true"] > .ak-click-pop { display: block; }
    #ak-strip .ak-info-pop {
      width: max-content;
      min-width: 152px;
      max-width: 232px;
      padding: 6px 9px;
    }
    #ak-strip .ak-acc-top {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 6px;
      padding: 1px 2px 6px;
      margin-bottom: 4px;
      border-bottom: 1px solid var(--ak-border);
      font-size: 11.5px;
    }
    #ak-strip .ak-acc-title {
      font-weight: 600;
      color: var(--ak-text);
    }
    #ak-strip .ak-acc-sub {
      font-size: 10px;
      color: var(--ak-text-muted);
    }

    #ak-strip .ak-acc-list {
      max-height: 256px;
      overflow-y: auto;
      overscroll-behavior: contain;
      display: flex;
      flex-direction: column;
      gap: 3px;
    }
    #ak-strip .ak-acc-list::-webkit-scrollbar { width: 4px; }
    #ak-strip .ak-acc-list::-webkit-scrollbar-track { background: transparent; }
    #ak-strip .ak-acc-list::-webkit-scrollbar-thumb {
      background: rgba(128, 134, 139, 0.32);
      border-radius: 999px;
    }

    #ak-strip .ak-acc-item {
      display: flex;
      flex-direction: column;
      gap: 4px;
      width: 100%;
      padding: 5px 6px;
      border-radius: 7px;
      border: 1px solid transparent;
      background: transparent;
      color: var(--ak-text);
      font: inherit;
      text-align: left;
      cursor: pointer;
      transition: background 0.12s ease, border-color 0.12s ease;
    }
    #ak-strip .ak-acc-item:hover { background: var(--ak-hover); }
    #ak-strip .ak-acc-item[data-current="true"] {
      background: var(--ak-selected-bg);
      border-color: var(--ak-selected-border);
      cursor: default;
    }
    #ak-strip .ak-acc-item[data-abnormal="true"] {
      opacity: 0.72;
    }

    #ak-strip .ak-acc-row1 {
      display: flex;
      align-items: center;
      gap: 6px;
      min-width: 0;
      width: 100%;
    }
    #ak-strip .ak-acc-mark {
      width: 11px;
      height: 12px;
      display: inline-flex;
      align-items: center;
      justify-content: center;
      flex-shrink: 0;
    }
    #ak-strip .ak-acc-dot {
      width: 7px;
      height: 7px;
      border-radius: 50%;
      border: 1.5px solid var(--ak-text-muted);
      background: transparent;
      transition: border-color 0.12s ease, background 0.12s ease;
    }
    #ak-strip .ak-acc-item:hover .ak-acc-dot {
      border-color: var(--ak-text-sec);
    }
    #ak-strip .ak-acc-item[data-current="true"] .ak-acc-dot {
      border-color: var(--ak-accent);
      background: var(--ak-accent);
    }
    #ak-strip .ak-acc-email {
      flex: 1;
      min-width: 0;
      font-size: 11.5px;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }
    #ak-strip .ak-acc-prefix { font-weight: 500; color: var(--ak-text); }
    #ak-strip .ak-acc-domain { font-weight: 400; color: var(--ak-text-muted); }
    #ak-strip .ak-acc-switching {
      flex-shrink: 0;
      font-size: 10px;
      font-weight: 600;
      color: var(--ak-accent);
      white-space: nowrap;
    }

    #ak-strip .ak-acc-row2 {
      display: grid;
      grid-template-columns: calc(66.6667% - 8.33px) calc(33.3333% + 2.33px);
      gap: 6px;
      padding-left: 17px;
      width: 100%;
    }
    #ak-strip .ak-q-col {
      display: flex;
      align-items: center;
      gap: 4px;
      min-width: 0;
    }
    #ak-strip .ak-q-lbl {
      flex-shrink: 0;
      width: 9px;
      font-size: 10px;
      font-weight: 600;
      line-height: 1;
      color: var(--ak-text-sec);
      text-align: center;
    }
    #ak-strip .ak-q-cap {
      flex: 1;
      min-width: 0;
      display: flex;
      flex-direction: column;
      gap: 2.5px;
      padding: 3px 4px;
      border-radius: 5px;
      background: var(--ak-cap-bg);
      border: 1px solid var(--ak-cap-border);
      transition: background 0.12s ease, border-color 0.12s ease;
    }
    #ak-strip .ak-acc-item[data-current="true"] .ak-q-cap {
      background: var(--ak-cap-sel-bg);
      border-color: var(--ak-cap-sel-border);
    }
    #ak-strip .ak-acc-item .ak-q-col.is-depleted .ak-q-cap {
      background: var(--ak-cap-dep-bg);
      border-color: var(--ak-cap-dep-border);
    }
    #ak-strip .ak-q-col.is-depleted .ak-q-lbl { color: var(--ak-err-text); }
    #ak-strip .ak-q-track {
      position: relative;
      display: block;
      width: 100%;
      border-radius: 999px;
      background: var(--ak-track);
      overflow: hidden;
    }
    #ak-strip .ak-q-track-wk { height: 2.5px; }
    #ak-strip .ak-q-track-5h { height: 4px; }
    #ak-strip .ak-q-track.is-empty { background: var(--ak-track-empty); }
    #ak-strip .ak-q-fill {
      display: block;
      height: 100%;
      border-radius: 999px;
    }
    #ak-strip .ak-q-fill-wk-ok { background: var(--ak-ok-wk); }
    #ak-strip .ak-q-fill-5h-ok { background: var(--ak-ok-5h); }
    #ak-strip .ak-q-fill-wk-warn { background: var(--ak-warn-wk); }
    #ak-strip .ak-q-fill-5h-warn { background: var(--ak-warn-5h); }
    #ak-strip .ak-q-fill-wk-low { background: var(--ak-low-wk); }
    #ak-strip .ak-q-fill-5h-low { background: var(--ak-low-5h); }

    #ak-strip .ak-float-tip {
      position: absolute;
      left: 0;
      top: 0;
      padding: 3px 7px;
      border-radius: 6px;
      background: var(--ak-surface);
      border: 1px solid var(--ak-border);
      box-shadow: var(--ak-tip-shadow);
      color: var(--ak-text);
      font-size: 11px;
      font-weight: 500;
      font-variant-numeric: tabular-nums;
      line-height: 1.3;
      white-space: nowrap;
      pointer-events: none;
      z-index: 1000000;
      opacity: 0;
      visibility: hidden;
      transform: translateY(2px);
      transition: opacity 0.12s ease, transform 0.12s ease, visibility 0s linear 0.12s;
    }
    #ak-strip .ak-float-tip.is-show {
      opacity: 1;
      visibility: visible;
      transform: translateY(0);
      transition: opacity 0.12s ease, transform 0.12s ease, visibility 0s linear 0s;
    }

    #ak-strip.ak-w1 .ak-acc-badge { display: none; }
    #ak-strip.ak-w2 [data-grp="tps"] { display: none; }
    #ak-strip.ak-w3 [data-grp="compact"] { display: none; }
    #ak-strip.ak-w4 .ak-acc-name { display: none; }
    #ak-strip.ak-w5 [data-grp="quota"] { display: none; }
    #ak-strip.ak-w6 [data-grp="ctx"] { display: none; }
    #ak-strip.ak-w7 { display: none !important; }
  `;

  function hideFloatTip(strip) {
    const tipEl = strip?.querySelector('[data-slot="accFloatTip"]');
    if (tipEl) tipEl.classList.remove('is-show');
  }

  function clampPopoverPosition(popEl) {
    if (!popEl) return;
    popEl.removeAttribute('data-align-right');
    const rect = popEl.getBoundingClientRect();
    if (rect.width > 0 && rect.right > window.innerWidth - 8) {
      popEl.setAttribute('data-align-right', 'true');
    }
  }

  function getOrCreateRoot(footerLeft) {
    let host = document.getElementById('agykit-capsule-host');
    if (host && host.parentElement !== footerLeft) {
      footerLeft.appendChild(host);
    }
    if (!host) {
      host = document.createElement('div');
      host.id = 'agykit-capsule-host';
      host.style.display = 'contents';
      const shadow = host.attachShadow({ mode: 'open' });
      const style = document.createElement('style');
      style.textContent = STYLE_TEXT;
      const strip = document.createElement('div');
      strip.id = 'ak-strip';
      strip.innerHTML = `
        <div class="ak-grp" data-grp="compact">
          <button type="button" class="ak-pill ak-pill-compact" data-act="toggle_pop" data-pop="compact" data-tip="上下文压缩">
            <span class="ak-compact-ico" aria-hidden="true">🗜</span>
            <span class="ak-val" data-slot="compactVal">0</span>
          </button>
          <div class="ak-pop ak-info-pop ak-click-pop" data-slot="compactPop"></div>
        </div>
        <div class="ak-grp" data-grp="ctx">
          <button type="button" class="ak-pill" data-act="toggle_pop" data-pop="ctx" data-tip="上下文">
            <span class="ak-val" data-slot="ctxVal">0%</span>
          </button>
          <div class="ak-pop ak-info-pop ak-click-pop" data-slot="ctxPop"></div>
        </div>
        <div class="ak-grp" data-grp="quota">
          <button type="button" class="ak-pill" data-act="toggle_pop" data-pop="quota" data-tip="额度">
            <span class="ak-val" data-slot="quotaVal">--%</span>
          </button>
          <div class="ak-pop ak-info-pop ak-click-pop" data-slot="quotaPop"></div>
        </div>
        <div class="ak-grp" data-grp="tps">
          <button type="button" class="ak-pill" data-act="toggle_pop" data-pop="tps" data-tip="实时速率">
            <span class="ak-val" data-slot="tpsVal">-- tok/s</span>
          </button>
          <div class="ak-pop ak-info-pop ak-click-pop" data-slot="tpsPop"></div>
        </div>
        <div class="ak-grp" data-grp="rotate" hidden>
          <div class="ak-rot-bar" data-slot="rotBar"></div>
        </div>
        <div class="ak-grp" data-grp="account">
          <button type="button" class="ak-pill" data-act="toggle_pop" data-pop="account" data-slot="accPill"></button>
          <div class="ak-pop ak-acc-hover-pop" data-slot="accQuotaHover"></div>
          <div class="ak-pop ak-click-pop" data-slot="accPop">
            <div class="ak-acc-top">
              <span class="ak-acc-title" data-slot="accHeader">账号列表 (0)</span>
              <span class="ak-acc-sub">点击一键切换</span>
            </div>
            <div class="ak-acc-list" data-slot="accList"></div>
            <div class="ak-float-tip" data-slot="accFloatTip"></div>
          </div>
        </div>
        <div class="ak-grp" data-grp="gear">
          <button type="button" class="ak-pill ak-gear-btn" data-act="open_main" data-tip="打开控制面板" aria-label="打开控制面板">
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" style="display:block">
              <circle cx="12" cy="12" r="3"/>
              <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/>
            </svg>
          </button>
        </div>
      `;
      shadow.appendChild(style);
      shadow.appendChild(strip);

      const accGrpEl = strip.querySelector('[data-grp="account"]');
      const accHoverEl = strip.querySelector('[data-slot="accQuotaHover"]');
      if (accGrpEl && accHoverEl) {
        accGrpEl.addEventListener('mouseenter', () => clampPopoverPosition(accHoverEl));
      }

      const accListEl = strip.querySelector('[data-slot="accList"]');
      const accPopEl = strip.querySelector('[data-slot="accPop"]');
      const floatTipEl = strip.querySelector('[data-slot="accFloatTip"]');
      if (accListEl) {
        accListEl.addEventListener('wheel', (ev) => {
          ev.stopPropagation();
        }, { passive: true });
        accListEl.addEventListener('scroll', () => {
          hideFloatTip(strip);
        }, { passive: true });

        accListEl.addEventListener('mouseover', (ev) => {
          const cap = ev.target && ev.target.closest ? ev.target.closest('.ak-q-cap[data-qtip]') : null;
          if (!cap || !accPopEl || !floatTipEl) return;
          const tipText = cap.getAttribute('data-qtip') || '';
          if (!tipText) return;
          const popRect = accPopEl.getBoundingClientRect();
          const capRect = cap.getBoundingClientRect();
          floatTipEl.textContent = tipText;
          floatTipEl.classList.add('is-show');
          const tipW = floatTipEl.offsetWidth || 120;
          const tipH = floatTipEl.offsetHeight || 22;
          const centerX = capRect.left - popRect.left + capRect.width / 2;
          const clampedLeft = Math.max(4, Math.min(popRect.width - tipW - 4, centerX - tipW / 2));
          const top = capRect.top - popRect.top - tipH - 6;
          floatTipEl.style.left = `${Math.round(clampedLeft)}px`;
          floatTipEl.style.top = `${Math.round(top)}px`;
        });
        accListEl.addEventListener('mouseout', (ev) => {
          const cap = ev.target && ev.target.closest ? ev.target.closest('.ak-q-cap[data-qtip]') : null;
          if (!cap) return;
          const next = ev.relatedTarget && ev.relatedTarget.closest ? ev.relatedTarget.closest('.ak-q-cap[data-qtip]') : null;
          if (next !== cap) hideFloatTip(strip);
        });
        accListEl.addEventListener('mouseleave', () => hideFloatTip(strip));
      }

      strip.addEventListener('click', (ev) => {
        const btn = ev.target.closest('[data-act]');
        if (!btn) return;
        ev.stopPropagation();
        const act = btn.getAttribute('data-act');
        if (act === 'toggle_pop') {
          const target = btn.getAttribute('data-pop');
          openPanel = openPanel === target ? null : target;
          hideFloatTip(strip);
          applyPinnedState(strip);
        } else if (act === 'switch') {
          const accId = btn.getAttribute('data-id');
          if (!accId || btn.getAttribute('data-current') === 'true' || switchingAccountId || latestData?.switching) return;
          switchingAccountId = accId;
          switchClickedAt = Date.now();
          hideFloatTip(strip);
          const dispatched = callBridge({ action: 'switch_account', accountId: accId });
          if (!dispatched) {
            clearSwitchingState();
            return;
          }
          if (switchGuardTimer) clearTimeout(switchGuardTimer);
          switchGuardTimer = setTimeout(() => {
            if (switchingAccountId === accId && !latestData?.switching) {
              clearSwitchingState();
              render();
            }
          }, 20000);
          render();
        } else if (act === 'open_main') {
          openPanel = null;
          hideFloatTip(strip);
          applyPinnedState(strip);
          callBridge({ action: 'open_main_window' });
        }
      });

      footerLeft.appendChild(host);
    }
    return host.shadowRoot.getElementById('ak-strip');
  }

  function applyPinnedState(strip) {
    if (!strip) return;
    for (const grp of strip.querySelectorAll('.ak-grp[data-grp]')) {
      const name = grp.getAttribute('data-grp');
      if (openPanel && name === openPanel) {
        grp.setAttribute('data-pinned', 'true');
        const clickPop = grp.querySelector(':scope > .ak-click-pop');
        clampPopoverPosition(clickPop);
      } else {
        grp.removeAttribute('data-pinned');
      }
    }
    if (openPanel !== 'account') hideFloatTip(strip);
  }

  function applyResponsiveClasses(strip, footerLeft) {
    if (!strip || !footerLeft) return;
    const footer = footerLeft.closest('.agy-composer-footer');
    if (!footer) return;
    const footerRect = footer.getBoundingClientRect();
    const rightSibling = footer.children[1];
    const rightWidth = rightSibling ? rightSibling.getBoundingClientRect().width : 80;
    const avail = footerRect.width - rightWidth - 180;
    for (let i = 1; i <= 7; i++) strip.classList.remove('ak-w' + i);
    const thresholds = [
      [350, 1], [300, 2], [250, 3], [195, 4], [145, 5], [100, 6], [55, 7]
    ];
    for (const [minW, lvl] of thresholds) {
      if (avail < minW) strip.classList.add('ak-w' + lvl);
    }
  }

  function formatTokens(n) {
    const val = Number(n) || 0;
    if (val <= 0) return '0';
    if (val < 1000) return String(Math.round(val));
    if (val < 1_000_000) return `${Math.round(val / 1000)}K`;
    const m = val / 1_000_000;
    return `${m.toFixed(m >= 10 ? 1 : 2).replace(/\.?0+$/, '')}M`;
  }

  function badgeClass(verified) {
    return verified === false ? 'ak-badge ak-badge-err' : 'ak-badge ak-badge-ok';
  }

  function pctClass(pct) {
    if (pct <= 20) return 'ak-crit';
    if (pct <= 50) return 'ak-warn';
    return '';
  }

  function splitEmail(email) {
    const raw = String(email || '');
    const at = raw.indexOf('@');
    if (at <= 0) return { prefix: raw, domain: '' };
    return { prefix: raw.slice(0, at), domain: raw.slice(at) };
  }

  function barTone(pct) {
    if (pct > 50) return 'ok';
    if (pct >= 21) return 'warn';
    return 'low';
  }

  function renderQuotaCol(letter, wk, h5, tipText) {
    const wkVal = typeof wk === 'number' ? Math.max(0, Math.min(100, Math.round(wk))) : null;
    const h5Val = typeof h5 === 'number' ? Math.max(0, Math.min(100, Math.round(h5))) : null;
    const depleted = wkVal === 0 || h5Val === 0;
    const tip = (tipText && String(tipText).trim()) || '暂无额度数据';

    const renderTrack = (val, kind) => {
      const emptyCls = val === 0 ? ' is-empty' : '';
      const fillHtml = val !== null && val > 0
        ? `<span class="ak-q-fill ak-q-fill-${kind}-${barTone(val)}" style="width:${val}%"></span>`
        : '';
      return `<span class="ak-q-track ak-q-track-${kind}${emptyCls}">${fillHtml}</span>`;
    };

    return `<span class="ak-q-col${depleted ? ' is-depleted' : ''}">
      <span class="ak-q-lbl">${letter}</span>
      <span class="ak-q-cap" data-qtip="${esc(tip)}">
        ${renderTrack(wkVal, 'wk')}
        ${renderTrack(h5Val, '5h')}
      </span>
    </span>`;
  }

  function render() {
    if (disposed || !latestData) return;
    const footerLeft = findFooterLeft();
    if (!footerLeft) return;
    const strip = getOrCreateRoot(footerLeft);
    const nextTheme = detectHostDark() ? 'dark' : 'light';
    if (strip.getAttribute('data-theme') !== nextTheme) {
      strip.setAttribute('data-theme', nextTheme);
    }
    const d = latestData;
    const slot = (name) => strip.querySelector(`[data-slot="${name}"]`);

    // 1. 上下文压缩胶囊
    const compactCount = Math.max(0, Math.round(Number(d.compactCount) || 0));
    const totalCtx = Number(d.totalContextTokens) || 0;
    setText(slot('compactVal'), String(compactCount));
    setHtml(slot('compactPop'), `
      <div class="ak-q-row">
        <span class="ak-muted">上下文总量</span>
        <span style="font-weight:600">${esc(formatTokens(totalCtx))}</span>
      </div>
    `);

    // 2. 上下文已用百分比
    const ctx = Number(d.contextTokens) || 0;
    const maxCtx = Number(d.maxContextTokens) || 0;
    const usedPct = maxCtx > 0 ? Math.min(100, Math.round((ctx / maxCtx) * 100)) : 0;
    const ctxValEl = slot('ctxVal');
    setText(ctxValEl, `${usedPct}%`);
    const nextCtxCls = 'ak-val' + (usedPct >= 90 ? ' ak-crit' : usedPct >= 75 ? ' ak-warn' : '');
    if (ctxValEl.className !== nextCtxCls) ctxValEl.className = nextCtxCls;
    const ctxUsageText = `${formatTokens(ctx)}/${maxCtx > 0 ? formatTokens(maxCtx) : '--'}`;
    setHtml(slot('ctxPop'), `
      <div class="ak-q-row">
        <span class="ak-muted">当前用量</span>
        <span style="font-weight:600">${esc(ctxUsageText)}</span>
      </div>
    `);

    // 3. 当前选中模型额度余量百分比
    const groups = Array.isArray(d.quotaGroups) ? d.quotaGroups : [];
    const modelText = readSelectedModelText(footerLeft);
    const activeGroup = matchQuotaGroup(groups, modelText);
    const quotaGrpEl = strip.querySelector('[data-grp="quota"]');
    const quotaValEl = slot('quotaVal');

    if (!activeGroup) {
      quotaGrpEl.hidden = true;
    } else {
      const buckets = activeGroup.buckets || [];
      const b5h = buckets.find((b) => b.window === '5h');
      const bWk = buckets.find((b) => b.window === 'weekly');
      const targetBucket = b5h || bWk || buckets[0] || null;
      if (!targetBucket) {
        quotaGrpEl.hidden = true;
      } else {
        quotaGrpEl.hidden = false;
        const pct = Math.floor((Number(targetBucket.remainingFraction) || 0) * 100 + 1e-6);
        setText(quotaValEl, `${pct}%`);
        const nextQuotaCls = 'ak-val' + (pct <= 20 ? ' ak-crit' : pct <= 50 ? ' ak-warn' : '');
        if (quotaValEl.className !== nextQuotaCls) quotaValEl.className = nextQuotaCls;
      }
    }

    const findGroup = (kw) => groups.find((g) => (g.displayName || '').toLowerCase().includes(kw)) || null;
    const render5hRow = (label, grp) => {
      const b5h = grp?.buckets?.find((b) => b.window === '5h');
      if (!b5h) {
        return `<div class="ak-q-row"><span class="ak-muted">${esc(label)} 5h</span><span style="font-weight:600">--</span></div>`;
      }
      const p = Math.floor((Number(b5h.remainingFraction) || 0) * 100 + 1e-6);
      const summary = b5h.summary || `${p}%`;
      return `<div class="ak-q-row"><span class="ak-muted">${esc(label)}</span><span class="${pctClass(p)}" style="font-weight:600">${esc(summary)}</span></div>`;
    };
    setHtml(slot('quotaPop'), render5hRow('Gemini', findGroup('gemini')) + render5hRow('Claude', findGroup('claude')));

    // 4. 实时速率
    const lastTps = Number(d.lastTps) || 0;
    const avgTps1h = Number(d.avgTps1h) || 0;
    setText(slot('tpsVal'), lastTps > 0 ? `${lastTps.toFixed(1)} tok/s` : '-- tok/s');
    setHtml(slot('tpsPop'), `
      <div class="ak-q-row">
        <span class="ak-muted">近1h均速</span>
        <span style="font-weight:600">${avgTps1h > 0 ? `${avgTps1h.toFixed(1)} tok/s` : '-- tok/s'}</span>
      </div>
    `);

    // 5. 账号胶囊与切号状态提示
    const accounts = Array.isArray(d.accounts) ? d.accounts : [];
    const currentAcc = accounts.find((a) => a.isCurrent) || accounts[0] || null;

    const rotGrpEl = strip.querySelector('[data-grp="rotate"]');
    const rotBarEl = slot('rotBar');
    if (d.switchNotice && d.switchNotice.text) {
      rotGrpEl.hidden = false;
      rotBarEl.className = d.switchNotice.ok ? 'ak-rot-bar ak-notice-ok' : 'ak-rot-bar';
      setHtml(rotBarEl, `<span>${esc(d.switchNotice.text)}</span>`);
    } else {
      rotGrpEl.hidden = true;
    }

    const accPrefix = currentAcc ? splitEmail(currentAcc.email).prefix : '未配置账号';
    const accBadge = currentAcc ? currentAcc.badge : 'Free';
    const accVerified = currentAcc ? currentAcc.badgeVerified !== false : true;

    setHtml(slot('accPill'), `
      <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" style="flex-shrink:0">
        <circle cx="8" cy="5.5" r="2.8"/>
        <path d="M2.8 13.5c.8-2.4 2.8-3.7 5.2-3.7s4.4 1.3 5.2 3.7"/>
      </svg>
      <span class="ak-val ak-acc-name" style="max-width:96px;overflow:hidden;text-overflow:ellipsis">${esc(accPrefix)}</span>
      ${currentAcc ? `<span class="ak-acc-badge ${badgeClass(accVerified)}">${esc(accBadge)}</span>` : ''}
    `);

    // 账号胶囊悬停浮层：准确区分周桶与 5h 桶标签（含“已重置”与倒计时）
    let hoverQuotaHtml = '';
    if (groups.length > 0) {
      hoverQuotaHtml = groups.map((g) => {
        const buckets = g.buckets || [];
        const bWk = buckets.find((b) => b.window === 'weekly');
        const b5h = buckets.find((b) => b.window === '5h');
        const chosen = bWk || b5h || buckets[0] || null;
        let valHtml = '--';
        if (chosen) {
          const p = Math.floor((Number(chosen.remainingFraction) || 0) * 100 + 1e-6);
          const text = chosen.summary || `${chosen.window === '5h' ? '5h' : 'Week'} ${p}%`;
          valHtml = `<span class="${pctClass(p)}">${esc(text)}</span>`;
        }
        return `<div class="ak-q-row">
          <span class="ak-muted">${esc(g.displayName)}</span>
          <span style="font-weight:600">${valHtml}</span>
        </div>`;
      }).join('');
    } else if (currentAcc) {
      const gTip = currentAcc.geminiTip || '--';
      const cTip = currentAcc.claudeTip || '--';
      hoverQuotaHtml = `
        <div class="ak-q-row"><span class="ak-muted">Gemini</span><span style="font-weight:600">${esc(gTip)}</span></div>
        <div class="ak-q-row"><span class="ak-muted">Claude</span><span style="font-weight:600">${esc(cTip)}</span></div>
      `;
    } else {
      hoverQuotaHtml = `<div class="ak-q-row"><span class="ak-muted">暂无额度数据</span></div>`;
    }
    setHtml(slot('accQuotaHover'), hoverQuotaHtml);

    // 账号列表
    const accListHtml = accounts.length === 0
      ? `<div class="ak-muted" style="padding:10px 6px;text-align:center">尚未添加账号</div>`
      : accounts.map((a) => {
          const isCur = Boolean(a.isCurrent);
          const isSw = switchingAccountId === a.id;
          const isAbnormal = a.healthState === 'abnormal';
          const { prefix, domain } = splitEmail(a.email);
          return `<button type="button" class="ak-acc-item" data-act="switch" data-id="${esc(a.id)}" data-current="${isCur ? 'true' : 'false'}" data-abnormal="${isAbnormal ? 'true' : 'false'}">
            <div class="ak-acc-row1">
              <span class="ak-acc-mark" aria-hidden="true"><span class="ak-acc-dot"></span></span>
              <span class="ak-acc-email"><span class="ak-acc-prefix">${esc(prefix)}</span>${domain ? `<span class="ak-acc-domain">${esc(domain)}</span>` : ''}</span>
              ${isSw
                ? '<span class="ak-acc-switching">切换中...</span>'
                : `<span class="${badgeClass(a.badgeVerified !== false)}">${esc(a.badge)}</span>`}
            </div>
            <div class="ak-acc-row2">
              ${renderQuotaCol('G', a.geminiWeeklyPct, a.gemini5hPct, a.geminiTip)}
              ${renderQuotaCol('C', a.claudeWeeklyPct, a.claude5hPct, a.claudeTip)}
            </div>
          </button>`;
        }).join('');

    setText(slot('accHeader'), `账号列表 (${accounts.length})`);
    const accListEl = slot('accList');
    if (accListEl && accListEl.__akHtml !== accListHtml) {
      const prevScroll = accListEl.scrollTop;
      hideFloatTip(strip);
      setHtml(accListEl, accListHtml);
      accListEl.scrollTop = prevScroll;
    }

    applyPinnedState(strip);
    applyResponsiveClasses(strip, footerLeft);
  }

  const onOutsideClick = (ev) => {
    const host = document.getElementById('agykit-capsule-host');
    if (host && ev.composedPath && ev.composedPath().includes(host)) return;
    if (openPanel) {
      openPanel = null;
      const strip = host?.shadowRoot?.getElementById('ak-strip');
      applyPinnedState(strip);
    }
  };
  const onKeyDown = (ev) => {
    if (ev.key === 'Escape' && openPanel) {
      ev.preventDefault();
      ev.stopPropagation();
      openPanel = null;
      const host = document.getElementById('agykit-capsule-host');
      applyPinnedState(host?.shadowRoot?.getElementById('ak-strip'));
    }
  };
  document.addEventListener('click', onOutsideClick, true);
  document.addEventListener('keydown', onKeyDown, true);

  const timer = setInterval(() => {
    if (disposed) return;
    // 守护进程心跳失联自毁看门狗：AgyKit 退出或被强杀超过 8 秒自动无痕卸载胶囊，杜绝僵尸 DOM 残留
    if (Date.now() - lastHeartbeatAt > HEARTBEAT_TIMEOUT_MS) {
      api.dispose();
      return;
    }
    if (!latestData) return;
    if (location.pathname !== latestPath) return;
    render();
  }, 1000);

  const api = {
    owner: OWNER,
    hash: HASH,
    touch(caller) {
      if (caller < OWNER) return 'superseded';
      if (caller !== OWNER || disposed) return false;
      lastHeartbeatAt = Date.now();
      return true;
    },
    readState(caller) {
      if (caller < OWNER) return 'superseded';
      lastHeartbeatAt = Date.now();
      return {
        owner: OWNER,
        hash: HASH,
        path: location.pathname,
        search: location.search,
        hasFooter: Boolean(findFooterLeft()),
      };
    },
    apply(nextData, path, caller) {
      if (caller < OWNER) return 'superseded';
      if (caller !== OWNER || disposed || path !== location.pathname) return false;
      lastHeartbeatAt = Date.now();
      const inGraceWindow = switchClickedAt > 0 && Date.now() - switchClickedAt < 1500;
      if (switchingAccountId && !inGraceWindow && (nextData?.switching === false || nextData?.accounts?.some((a) => a.id === switchingAccountId && a.isCurrent))) {
        clearSwitchingState();
      }
      if (nextData?.switchNotice?.seq && nextData.switchNotice.seq !== lastHandledNoticeSeq) {
        lastHandledNoticeSeq = nextData.switchNotice.seq;
        clearSwitchingState();
        if (nextData.switchNotice.ok && openPanel === 'account') {
          openPanel = null;
        }
      }
      latestData = nextData;
      latestPath = path;
      render();
      return true;
    },
    dispose() {
      if (disposed) return;
      disposed = true;
      clearInterval(timer);
      clearSwitchingState();
      document.removeEventListener('click', onOutsideClick, true);
      document.removeEventListener('keydown', onKeyDown, true);
      const host = document.getElementById('agykit-capsule-host');
      if (host) host.remove();
      if (globalThis.__agyKitDeck === api) {
        delete globalThis.__agyKitDeck;
      }
    },
  };

  globalThis.__agyKitDeck = api;
  return true;
})();
