// ==UserScript==
// @name         Game Jolt Fangame Scraper (backlog tracker)
// @namespace    http://tampermonkey.net/
// @version      2.2
// @description  Auto-scrolls Game Jolt game grids and exports rich JSON (title, creator, URL, followers, dates, status, description) for the FNAF backlog importer.
// @match        https://gamejolt.com/games*
// @match        https://gamejolt.com/search*
// @run-at       document-start
// @grant        none
// ==/UserScript==

(function () {
    'use strict';

    // Set to false if the site ever misbehaves: the script then only reads the grid cards
    // (title, URL, creator) and skips capturing the site's JSON (followers, dates, status, description).
    const CAPTURE_API = true;

    // Scroll speed presets. interval = ms between scroll steps, jump = viewport heights per step
    // ('bottom' = straight to the end of the page), idleMs = how long with no new games before we call it done.
    const SPEEDS = {
        normal: { label: 'Normal (gentle)', interval: 900, jump: 0.75, smooth: true,  idleMs: 13000 },
        fast:   { label: 'Fast',            interval: 350, jump: 1.6,  smooth: false, idleMs: 9000 },
        turbo:  { label: 'Turbo (max)',     interval: 150, jump: 'bottom', smooth: false, idleMs: 8000 },
    };
    let speedKey = 'fast';

    // ---------------------------------------------------------------------
    // State
    // ---------------------------------------------------------------------
    const api = new Map();      // key -> trimmed game object captured from the site's own JSON responses
    const dom = new Map();      // key -> {title, href, creator} from the visible grid cards
    const domSeen = new Set();  // ids/slugs of games that really appeared in the grid
    const rawSamples = [];      // first few untrimmed API game objects, for debugging field names
    let running = false, timer = null, lastCount = 0, lastGrowthAt = 0, startedAt = 0, lastLoadMoreAt = 0;
    const scannedCards = new WeakSet(); // cards already read, so each pass only touches new ones

    // ---------------------------------------------------------------------
    // 1) Capture the JSON the page loads anyway (richest + most reliable data)
    // ---------------------------------------------------------------------
    const GAME_HINTS = ['developer', 'development_status', 'posted_on', 'published_on', 'follower_count', 'compatibility', 'img_thumbnail'];

    function looksLikeGame(o) {
        return o && typeof o === 'object' && !Array.isArray(o) &&
            typeof o.title === 'string' && typeof o.slug === 'string' &&
            (typeof o.id === 'number' || /^\d+$/.test(String(o.id))) &&
            GAME_HINTS.some((k) => k in o);
    }

    function trimGame(o) {
        const out = {};
        for (const [k, v] of Object.entries(o)) {
            if (v === null || ['number', 'boolean'].includes(typeof v)) out[k] = v;
            else if (typeof v === 'string') out[k] = v.length > 6000 ? v.slice(0, 6000) : v;
        }
        if (o.developer && typeof o.developer === 'object') {
            const d = o.developer;
            out.developer = { id: d.id, username: d.username, display_name: d.display_name, name: d.name };
        }
        if (Array.isArray(o.tags)) out.tags = o.tags.map((t) => (typeof t === 'object' && t ? (t.tag || t.name || '') : String(t))).filter(Boolean);
        if (o.compatibility && typeof o.compatibility === 'object') {
            out.compatibility = {};
            for (const [k, v] of Object.entries(o.compatibility)) if (typeof v !== 'object') out.compatibility[k] = v;
        }
        out._src = 'api';
        return out;
    }

    function harvest(node, depth = 0, seen = new Set()) {
        if (!node || typeof node !== 'object' || depth > 9 || seen.has(node)) return;
        seen.add(node);
        if (looksLikeGame(node)) {
            const key = String(node.id);
            if (!api.has(key)) {
                api.set(key, trimGame(node));
                if (rawSamples.length < 3) {
                    try { rawSamples.push(JSON.stringify(node).slice(0, 20000)); } catch (e) { /* ignore */ }
                }
            }
        }
        for (const v of Array.isArray(node) ? node : Object.values(node)) {
            if (v && typeof v === 'object') harvest(v, depth + 1, seen);
        }
    }

    const origFetch = CAPTURE_API ? window.fetch : null;
    if (origFetch) {
        window.fetch = function (...args) {
            const p = origFetch.apply(this, args);
            p.then((r) => {
                try {
                    if ((r.headers.get('content-type') || '').includes('json')) r.clone().json().then((j) => { harvest(j); syncUI(); }).catch(() => {});
                } catch (e) { /* never break the page */ }
            }).catch(() => {});
            return p;
        };
    }
    if (CAPTURE_API) {
        const origSend = XMLHttpRequest.prototype.send;
        XMLHttpRequest.prototype.send = function (...args) {
            try {
                this.addEventListener('load', () => {
                    try {
                        let j = null;
                        if (this.responseType === 'json') j = this.response;
                        else if (this.responseType === '' || this.responseType === 'text') j = JSON.parse(this.responseText);
                        if (j) { harvest(j); syncUI(); }
                    } catch (e) { /* not JSON, ignore */ }
                });
            } catch (e) { /* never break the page */ }
            return origSend.apply(this, args);
        };
    }

    // ---------------------------------------------------------------------
    // 2) Read the visible grid cards (proves which games are in THIS listing)
    // ---------------------------------------------------------------------
    function scanDom() {
        for (const card of document.querySelectorAll('._game-grid-item')) {
            if (scannedCards.has(card)) continue;
            const titleEl = card.querySelector('._title');
            const link = card.querySelector('a.game-thumbnail') || card.querySelector('a[href*="/games/"]');
            if (!titleEl || !link) continue;
            const href = link.getAttribute('href') || '';
            const m = href.match(/\/games\/([^/?#]+)\/(\d+)/);
            const title = (titleEl.getAttribute('title') || titleEl.textContent || '').trim();
            if (!title) continue;
            scannedCards.add(card);
            const creatorEl = card.querySelector('._developer, ._author, a[href^="/@"]');
            const key = m ? m[2] : href || title.toLowerCase();
            if (m) { domSeen.add(m[2]); domSeen.add(m[1]); }
            if (!dom.has(key)) {
                dom.set(key, {
                    id: m ? Number(m[2]) : null, slug: m ? m[1] : '', title, href,
                    creator: creatorEl ? (creatorEl.textContent || '').trim().replace(/^@/, '') : '', _src: 'dom',
                });
            }
        }
    }

    function clickLoadMore() {
        if (Date.now() - lastLoadMoreAt < 700) return false;
        for (const btn of document.querySelectorAll('button, a.button')) {
            const t = (btn.textContent || '').trim().toLowerCase();
            if ((t === 'load more' || t.includes('load more games')) && btn.offsetParent !== null && !btn.disabled) {
                btn.click();
                lastLoadMoreAt = Date.now();
                return true;
            }
        }
        return false;
    }

    // ---------------------------------------------------------------------
    // 3) Export
    // ---------------------------------------------------------------------
    function buildExport() {
        scanDom();
        const useDomFilter = domSeen.size > 0;
        const games = [];
        const used = new Set();
        for (const g of api.values()) {
            if (useDomFilter && !(domSeen.has(String(g.id)) || domSeen.has(g.slug))) continue; // sidebar/featured games
            games.push(g);
            used.add(String(g.id));
        }
        for (const [key, d] of dom) if (!used.has(String(d.id || key))) games.push(d); // grid cards the API capture missed
        return {
            scraped_at: new Date().toISOString(),
            source_url: location.href,
            api_games_captured: api.size,
            dom_cards_seen: dom.size,
            dom_filter_applied: useDomFilter,
            games,
            samples: rawSamples,
        };
    }

    function download(name, obj) {
        const blob = new Blob([JSON.stringify(obj, null, 1)], { type: 'application/json' });
        const a = document.createElement('a');
        a.href = URL.createObjectURL(blob);
        a.download = name;
        document.body.appendChild(a);
        a.click();
        a.remove();
        setTimeout(() => URL.revokeObjectURL(a.href), 4000);
    }

    // ---------------------------------------------------------------------
    // 4) UI + scrolling
    // ---------------------------------------------------------------------
    let host, root, panel, statEl, msgEl, toggleBtn;

    function setText(el, t) { if (el && el.textContent !== t) el.textContent = t; }

    function syncUI() { setText(statEl, `grid ${dom.size} | api ${api.size}`); }

    function setMsg(t) { setText(msgEl, t); }

    function buildPanel() {
        // Lives in a Shadow DOM on <html>, outside <body>: the page's own scripts/CSS can't touch it,
        // and our MutationObserver (which watches <body>) can never see our own updates.
        host = document.createElement('div');
        host.id = 'gjs-host';
        root = host.attachShadow({ mode: 'open' });
        panel = document.createElement('div');
        Object.assign(panel.style, {
            position: 'fixed', bottom: '18px', right: '18px', width: '300px', background: '#191b1f', color: '#f0f0f0',
            border: '1px solid #3c4048', borderRadius: '10px', boxShadow: '0 10px 28px rgba(0,0,0,.55)', padding: '12px',
            zIndex: '999999', fontFamily: 'system-ui, Segoe UI, Roboto, sans-serif', fontSize: '13px',
        });
        panel.innerHTML = `
            <div style="display:flex;justify-content:space-between;margin-bottom:8px;">
                <strong style="color:#ccff00;">GJ Fangame Scraper</strong>
                <span id="gjs-stat" style="color:#9aa0a6;font-size:12px;">grid 0 | api 0</span>
            </div>
            <div style="display:flex;gap:6px;margin-bottom:6px;">
                <button id="gjs-toggle" style="flex:1;padding:6px;border:none;border-radius:6px;background:#2f7f6f;color:#fff;font-weight:600;cursor:pointer;">Start</button>
                <button id="gjs-dl" style="flex:1;padding:6px;border:none;border-radius:6px;background:#3a3f4b;color:#fff;font-weight:600;cursor:pointer;">Download JSON</button>
            </div>
            <div style="display:flex;gap:6px;margin-bottom:6px;">
                <button id="gjs-sample" style="flex:1;padding:5px;border:none;border-radius:6px;background:#2d3139;color:#cfd3da;cursor:pointer;">Download sample (debug)</button>
                <button id="gjs-clear" style="padding:5px 10px;border:none;border-radius:6px;background:#3a2729;color:#f3a6ad;cursor:pointer;">Clear</button>
            </div>
            <div style="display:flex;align-items:center;gap:6px;margin-bottom:6px;font-size:12px;color:#cfd3da;">
                Speed
                <select id="gjs-speed" style="flex:1;padding:4px;border-radius:6px;border:1px solid #3c4048;background:#111317;color:#f0f0f0;">
                    ${Object.entries(SPEEDS).map(([k, v]) => `<option value="${k}"${k === speedKey ? ' selected' : ''}>${v.label}</option>`).join('')}
                </select>
            </div>
            <div id="gjs-msg" style="font-size:11.5px;color:#9aa0a6;min-height:30px;">Open the filtered fnaf list, press Start, and leave the tab visible.</div>`;
        root.appendChild(panel);
        document.documentElement.appendChild(host);
        statEl = panel.querySelector('#gjs-stat');
        msgEl = panel.querySelector('#gjs-msg');
        toggleBtn = panel.querySelector('#gjs-toggle');

        toggleBtn.onclick = () => (running ? stop('Stopped.') : start());
        panel.querySelector('#gjs-speed').onchange = (e) => {
            speedKey = e.target.value;
            if (running) { clearInterval(timer); timer = setInterval(tick, SPEEDS[speedKey].interval); }
        };
        panel.querySelector('#gjs-dl').onclick = () => {
            const e = buildExport();
            download(`gj_scrape_${new Date().toISOString().slice(0, 10)}.json`, e);
            setMsg(`Saved ${e.games.length} games` + (e.dom_filter_applied ? '' : ' (grid selectors found nothing: API data unfiltered, check for non-fnaf games)'));
        };
        panel.querySelector('#gjs-sample').onclick = () => {
            download('gj_sample.json', { api_samples: rawSamples.map((s) => JSON.parse(s)), dom_sample: Array.from(dom.values()).slice(0, 3) });
            setMsg('Sample saved - send it over if fields look wrong.');
        };
        panel.querySelector('#gjs-clear').onclick = () => { api.clear(); dom.clear(); domSeen.clear(); rawSamples.length = 0; syncUI(); setMsg('Cleared.'); };
        syncUI();
    }

    function pageHeight() { return Math.max(document.body ? document.body.scrollHeight : 0, document.documentElement.scrollHeight); }

    function tick() {
        if (!running) return;
        const sp = SPEEDS[speedKey];
        const now = Date.now();
        scanDom();
        clickLoadMore();
        syncUI();
        if (dom.size !== lastCount) { lastCount = dom.size; lastGrowthAt = now; }
        const atBottom = window.innerHeight + window.scrollY >= pageHeight() - 250;
        if (now - lastGrowthAt > sp.idleMs && atBottom) {
            const secs = Math.round((now - startedAt) / 1000);
            let msg = `Reached the end: ${dom.size} games in ${secs}s. Press Download JSON.`;
            if (api.size - dom.size > 25) msg += ` Note: the site sent ${api.size} games but only ${dom.size} cards were seen. Some may have been skipped, so re-run on Normal speed.`;
            stop(msg);
            return;
        }
        const top = sp.jump === 'bottom' ? pageHeight() : window.scrollY + Math.max(450, Math.floor(window.innerHeight * sp.jump));
        window.scrollTo({ top, behavior: sp.smooth ? 'smooth' : 'auto' });
    }

    function start() {
        running = true;
        startedAt = lastGrowthAt = Date.now();
        lastCount = dom.size;
        toggleBtn.textContent = 'Stop'; toggleBtn.style.background = '#b83b44';
        setMsg('Scrolling... (keep this tab in the foreground)');
        timer = setInterval(tick, SPEEDS[speedKey].interval);
    }

    function stop(msg) {
        running = false;
        toggleBtn.textContent = 'Start'; toggleBtn.style.background = '#2f7f6f';
        if (timer) clearInterval(timer);
        scanDom(); syncUI();
        setMsg(msg || 'Stopped.');
    }

    let scanTimer = null;
    function scheduleScan() {
        if (scanTimer) return;
        scanTimer = setTimeout(() => { scanTimer = null; try { scanDom(); syncUI(); } catch (e) { /* ignore */ } }, 400);
    }

    function init() {
        try {
            buildPanel();
            new MutationObserver(scheduleScan).observe(document.body || document.documentElement, { childList: true, subtree: true });
            scanDom();
        } catch (e) {
            console.error('[GJ scraper] init failed, page left untouched:', e);
        }
    }
    if (document.body) init();
    else document.addEventListener('DOMContentLoaded', init);
})();
