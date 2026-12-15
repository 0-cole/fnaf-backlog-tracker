// ==UserScript==
// @name         Game Jolt Title Grabber
// @namespace    http://tampermonkey.net/
// @version      1.0
// @description  Auto-scrolls Game Jolt game grids and collects unique game titles into a copyable list.
// @match        https://gamejolt.com/games*
// @match        https://gamejolt.com/search*
// @grant        none
// ==/UserScript==

(function () {
    'use strict';

    // Map<key, title> preserves insertion order and avoids duplicates even if DOM recycles.
    const collected = new Map();
    let running = false;
    let scrollTimer = null;

    // --- UI Setup ---
    const panel = document.createElement('div');
    panel.id = 'gj-title-grabber-panel';
    Object.assign(panel.style, {
        position: 'fixed',
        bottom: '18px',
        right: '18px',
        width: '320px',
        background: '#191b1f',
        color: '#f0f0f0',
        border: '1px solid #3c4048',
        borderRadius: '10px',
        boxShadow: '0 10px 28px rgba(0, 0, 0, 0.55)',
        padding: '12px',
        zIndex: '999999',
        fontFamily: 'system-ui, -apple-system, Segoe UI, Roboto, sans-serif',
        fontSize: '13px',
    });

    panel.innerHTML = `
        <div style="display:flex;align-items:center;justify-content:space-between;margin-bottom:8px;">
            <strong style="font-size:13px;color:#ccff00;">GJ Title Grabber</strong>
            <span id="gj-tg-count" style="font-size:12px;color:#9aa0a6;">0 titles</span>
        </div>
        <div style="display:flex;gap:6px;margin-bottom:8px;">
            <button id="gj-tg-toggle" style="flex:1;padding:6px 10px;border:none;border-radius:6px;background:#2f7f6f;color:#fff;font-weight:600;cursor:pointer;">
                Start
            </button>
            <button id="gj-tg-copy" style="flex:1;padding:6px 10px;border:none;border-radius:6px;background:#3a3f4b;color:#fff;font-weight:600;cursor:pointer;">
                Copy All
            </button>
            <button id="gj-tg-clear" style="padding:6px 10px;border:none;border-radius:6px;background:#3a2729;color:#f3a6ad;font-weight:600;cursor:pointer;">
                Clear
            </button>
        </div>
        <textarea id="gj-tg-output" readonly placeholder="Click Start to scroll & grab game titles..."
            style="width:100%;height:170px;box-sizing:border-box;background:#111317;color:#e6e6e6;border:1px solid #2d3139;border-radius:6px;padding:8px;font-family:Consolas,monospace;font-size:11.5px;resize:vertical;"></textarea>
    `;

    document.body.appendChild(panel);

    const countEl = document.getElementById('gj-tg-count');
    const toggleBtn = document.getElementById('gj-tg-toggle');
    const copyBtn = document.getElementById('gj-tg-copy');
    const clearBtn = document.getElementById('gj-tg-clear');
    const outputEl = document.getElementById('gj-tg-output');

    function syncUI() {
        const titles = Array.from(collected.values());
        countEl.textContent = `${titles.length} title${titles.length === 1 ? '' : 's'}`;
        outputEl.value = titles.join('\n');
        outputEl.scrollTop = outputEl.scrollHeight;
    }

    function scanVisibleGames() {
        const cards = document.querySelectorAll('._game-grid-item');
        let added = false;

        for (const card of cards) {
            const titleEl = card.querySelector('._title');
            if (!titleEl) continue;

            const title = (titleEl.getAttribute('title') || titleEl.textContent || '').trim();
            if (!title) continue;

            const linkEl = card.querySelector('a.game-thumbnail');
            const key = (linkEl && linkEl.getAttribute('href')) || title.toLowerCase();

            if (!collected.has(key)) {
                collected.set(key, title);
                added = true;
            }
        }

        if (added) {
            syncUI();
        }
    }

    function clickLoadMoreIfPresent() {
        const buttons = document.querySelectorAll('button, a.button');
        for (const btn of buttons) {
            const text = (btn.textContent || '').trim().toLowerCase();
            if (text === 'load more' || text.includes('load more games')) {
                if (btn.offsetParent !== null && !btn.disabled) {
                    btn.click();
                    return true;
                }
            }
        }
        return false;
    }

    function stepScroll() {
        if (!running) return;
        scanVisibleGames();
        clickLoadMoreIfPresent();

        // Scroll down ~75% of viewport height so lazy-loaded thumbnails/cards trigger reliably.
        window.scrollBy({
            top: Math.max(450, Math.floor(window.innerHeight * 0.75)),
            behavior: 'smooth',
        });
    }

    function start() {
        if (running) return;
        running = true;
        toggleBtn.textContent = 'Stop';
        toggleBtn.style.background = '#b83b44';
        scanVisibleGames();
        scrollTimer = setInterval(stepScroll, 900);
    }

    function stop() {
        running = false;
        toggleBtn.textContent = 'Start';
        toggleBtn.style.background = '#2f7f6f';
        if (scrollTimer) {
            clearInterval(scrollTimer);
            scrollTimer = null;
        }
        scanVisibleGames();
    }

    toggleBtn.addEventListener('click', () => {
        if (running) stop();
        else start();
    });

    copyBtn.addEventListener('click', async () => {
        scanVisibleGames();
        const text = outputEl.value;
        if (!text) return;

        try {
            await navigator.clipboard.writeText(text);
        } catch {
            outputEl.select();
            document.execCommand('copy');
        }

        const prev = copyBtn.textContent;
        copyBtn.textContent = 'Copied!';
        setTimeout(() => {
            copyBtn.textContent = prev;
        }, 1200);
    });

    clearBtn.addEventListener('click', () => {
        collected.clear();
        syncUI();
    });

    // Also watch for DOM changes in case you scroll manually or switch tabs.
    const observer = new MutationObserver(() => {
        scanVisibleGames();
    });
    observer.observe(document.body, { childList: true, subtree: true });

    // Initial scan of whatever is already on screen.
    scanVisibleGames();
})();
