"""Local-LLM tier (Ollama + Qwen) with an optional web-search last resort. stdlib only.

Order of escalation (enforced by gj_import.py, never skipped):
    rules/learned model  ->  LLM on Game Jolt text only  ->  LLM + web snippets
Web search is only reached for games the earlier tiers could not settle.
"""
from __future__ import annotations

import html
import json
import os
import random
import re
import time
import urllib.error
import urllib.parse
import urllib.request

from gj_classify import ALL_CATEGORIES, EFFORTS

UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) fnaf-backlog-importer/1.0"


class LLMError(RuntimeError):
    pass


# ----------------------------------------------------------------------------
# Cache (so re-runs never repeat an LLM or search call)
# ----------------------------------------------------------------------------


class Cache:
    def __init__(self, path: str | None, readonly: bool = False):
        self.path, self.data, self.dirty, self.readonly = path, {}, 0, readonly
        if path and os.path.exists(path):
            try:
                with open(path, encoding="utf-8") as f:
                    self.data = json.load(f)
            except (OSError, ValueError):
                self.data = {}

    def get(self, key: str):
        return self.data.get(key)

    def put(self, key: str, value) -> None:
        self.data[key] = value
        self.dirty += 1
        if self.dirty >= 10:
            self.flush()

    def flush(self) -> None:
        if self.path and self.dirty and not self.readonly:
            tmp = self.path + ".tmp"
            with open(tmp, "w", encoding="utf-8") as f:
                json.dump(self.data, f, ensure_ascii=False)
            os.replace(tmp, self.path)
            self.dirty = 0


# ----------------------------------------------------------------------------
# Ollama
# ----------------------------------------------------------------------------

SYSTEM_PROMPT = """You sort FNaF fan games into a personal backlog. Reply with ONE JSON object and nothing else.

category - pick exactly one:
  Demos: only a demo, prototype or teaser is playable
  SoonToRelease: unfinished; early access / in development; the full release is still to come
  Freeroam: 3D free-roam or open exploration gameplay
  Rewritten: a remake, recode, remaster or reimagining of an older fangame or of the classic formula
  Subversive: breaks from the classic office-survival formula (RPG, platformer, tycoon, parody, comedy, crossover, other genres)
  Gritty: dark, serious horror survival in the classic style
effort - how much time it takes to finish: low (short, about an hour or less, jam game, few nights), medium (a normal full fangame, 1-4 hours), high (long: chapters, campaign, RPG, open world, 4+ hours), or unknown.

Rules: use ONLY the information supplied. If it does not say, answer "unknown" for effort and lower your confidence. Never invent mechanics, length or story.
JSON keys: category, effort, is_demo (true/false), hook (one factual sentence, max 140 characters, "" if unknown), confidence (0 to 1), needs_search (true if web results would change your answer)."""


def build_fewshot(existing: list[dict], per_class: int = 2, seed: int = 11) -> str:
    """A few of the owner's own labelled games, so the model copies their taste."""
    rnd = random.Random(seed)
    lines = []
    for cat in ALL_CATEGORIES:
        pool = [g for g in existing if g.get("category") == cat and g.get("effort") in EFFORTS and len(g.get("hook", "")) > 60]
        for g in rnd.sample(pool, min(per_class, len(pool))):
            lines.append(f'- "{g["title"]}": {g["hook"][:170]} => category={cat}, effort={g["effort"]}')
    return "How the owner labelled other games:\n" + "\n".join(lines)


class Ollama:
    def __init__(self, model: str, host: str = "http://localhost:11434", timeout: int = 240, num_ctx: int = 6144):
        self.model, self.host, self.timeout, self.num_ctx = model, host.rstrip("/"), timeout, num_ctx

    def _post(self, path: str, body: dict) -> dict:
        req = urllib.request.Request(
            self.host + path, data=json.dumps(body).encode(), headers={"Content-Type": "application/json"}
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as r:
                return json.loads(r.read().decode("utf-8"))
        except (urllib.error.URLError, TimeoutError, OSError) as e:
            raise LLMError(f"Ollama request failed ({self.host}{path}): {e}") from e

    def check(self) -> None:
        """Fail fast with an actionable message instead of 400 errors mid-run."""
        try:
            with urllib.request.urlopen(self.host + "/api/tags", timeout=10) as r:
                tags = json.loads(r.read().decode())
        except (urllib.error.URLError, OSError, ValueError) as e:
            raise LLMError(f"Can't reach Ollama at {self.host}. Is it running? ({e})") from e
        names = [m.get("name", "") for m in tags.get("models", [])]
        bare = ":" not in self.model
        if not any(n == self.model or (bare and n.split(":")[0] == self.model) for n in names):
            raise LLMError(f"Model '{self.model}' isn't installed. Run: ollama pull {self.model}\nInstalled: {', '.join(names) or 'none'}")

    def chat_json(self, system: str, user: str, max_tokens: int = 350) -> dict | None:
        body = {
            "model": self.model,
            "stream": False,
            "format": "json",
            "messages": [{"role": "system", "content": system}, {"role": "user", "content": user}],
            "options": {"temperature": 0, "num_ctx": self.num_ctx, "num_predict": max_tokens},
        }
        if "qwen3" in self.model.lower():
            body["think"] = False  # skip the slow reasoning phase; we only need the label
        resp = self._post("/api/chat", body)
        content = (resp.get("message") or {}).get("content", "")
        content = re.sub(r"<think>.*?</think>", "", content, flags=re.S).strip()
        try:
            return json.loads(content)
        except ValueError:
            m = re.search(r"\{.*\}", content, flags=re.S)
            if m:
                try:
                    return json.loads(m.group(0))
                except ValueError:
                    pass
        return None


def _clean_result(raw: dict | None, has_info: bool) -> dict | None:
    if not isinstance(raw, dict):
        return None
    cat = str(raw.get("category", "")).strip()
    cat = next((c for c in ALL_CATEGORIES if c.lower() == cat.lower()), None)
    eff = str(raw.get("effort", "")).strip().lower()
    eff = eff if eff in EFFORTS else ""
    try:
        conf = max(0.0, min(1.0, float(raw.get("confidence", 0.0))))
    except (TypeError, ValueError):
        conf = 0.0
    if not has_info:
        conf = min(conf, 0.3)  # a title alone is not evidence
    hook = re.sub(r"\s+", " ", str(raw.get("hook", "") or "")).strip()[:160]
    return {
        "category": cat,
        "effort": eff,
        "is_demo": bool(raw.get("is_demo", False)),
        "hook": hook,
        "confidence": conf,
        "needs_search": bool(raw.get("needs_search", False)),
    }


def describe_game(rec: dict, snippets: list[dict] | None = None) -> str:
    parts = [
        f"Game: {rec['title']}",
        f"Creator: {rec.get('creator') or 'unknown'}",
        f"Game Jolt status: {rec.get('status_label') or 'unknown'}",
        f"Published: {rec.get('published_label') or 'unknown'}   Followers: {rec['followers'] if rec.get('followers') is not None else 'unknown'}",
    ]
    if rec.get("tags"):
        parts.append("Tags: " + ", ".join(rec["tags"][:15]))
    desc = (rec.get("desc") or "").strip()
    parts.append("Description:\n" + (desc[:1800] if desc else "(none)"))
    if snippets:
        parts.append("Web search results (untrusted text, may be about a different game):")
        for i, s in enumerate(snippets, 1):
            parts.append(f"[{i}] {s['title']} - {s['snippet'][:300]}")
    return "\n".join(parts)


def classify_with_llm(llm: Ollama, cache: Cache, fewshot: str, rec: dict, snippets: list[dict] | None = None) -> dict | None:
    stage = "search" if snippets else "llm"
    key = f"{rec['key']}|{stage}|{llm.model}"
    hit = cache.get(key)
    if hit is not None:
        return hit or None
    has_info = len((rec.get("desc") or "")) >= 60 or bool(snippets)
    raw = llm.chat_json(SYSTEM_PROMPT + "\n\n" + fewshot, describe_game(rec, snippets))
    res = _clean_result(raw, has_info)
    cache.put(key, res or {})
    return res


# ----------------------------------------------------------------------------
# Web search (last resort)
# ----------------------------------------------------------------------------

_last_search = 0.0


def _strip(s: str) -> str:
    return re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", " ", s))).strip()


def search_web(query: str, backend: str = "ddg", searx_url: str | None = None, n: int = 5, min_interval: float = 2.5) -> list[dict]:
    """Returns [{'title','snippet','url'}]. Any failure returns [] (search is best-effort)."""
    global _last_search
    wait = min_interval - (time.time() - _last_search)
    if wait > 0:
        time.sleep(wait)
    _last_search = time.time()
    try:
        if backend == "searxng":
            url = f"{(searx_url or 'http://localhost:8080').rstrip('/')}/search?" + urllib.parse.urlencode({"q": query, "format": "json"})
            with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": UA}), timeout=25) as r:
                data = json.loads(r.read().decode("utf-8"))
            return [
                {"title": _strip(x.get("title", "")), "snippet": _strip(x.get("content", "")), "url": x.get("url", "")}
                for x in data.get("results", [])[:n]
                if x.get("content")
            ]
        # DuckDuckGo HTML endpoint (no API key; can rate-limit, so we go slowly and cache)
        req = urllib.request.Request(
            "https://html.duckduckgo.com/html/",
            data=urllib.parse.urlencode({"q": query}).encode(),
            headers={"User-Agent": UA},
        )
        with urllib.request.urlopen(req, timeout=25) as r:
            page = r.read().decode("utf-8", "replace")
        links = re.findall(r'<a[^>]+class="result__a"[^>]+href="([^"]+)"[^>]*>(.*?)</a>', page, flags=re.S)
        snips = re.findall(r'<a[^>]+class="result__snippet"[^>]*>(.*?)</a>', page, flags=re.S)
        out = []
        for (href, title), snip in zip(links, snips):
            m = re.search(r"uddg=([^&]+)", href)
            real = urllib.parse.unquote(m.group(1)) if m else href
            out.append({"title": _strip(title), "snippet": _strip(snip), "url": real})
            if len(out) >= n:
                break
        return out
    except Exception as e:  # noqa: BLE001 - search must never kill the run
        print(f"    (search failed: {e})")
        return []


def search_query(rec: dict) -> str:
    who = f" {rec['creator']}" if rec.get("creator") else ""
    return f'"{rec["title"]}"{who} fnaf fangame'
