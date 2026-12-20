#!/usr/bin/env python3
"""Import scraped Game Jolt FNaF games into the backlog tracker's games.json.

Typical runs (Python 3.9+, no pip installs):

  # 0. see how trustworthy the learned parts are on YOUR existing labels
  python gj_import.py --eval --games ..\\games.json

  # 1. check what the userscript captured (field coverage, status split, niche count)
  python gj_import.py gj_scrape.json --games ..\\games.json --dry-run

  # 2. rules + learned model only (fast, offline)
  python gj_import.py gj_scrape.json --games ..\\games.json

  # 3. add the local LLM for what the cheap tiers can't settle
  python gj_import.py gj_scrape.json --games ..\\games.json --llm qwen2.5:7b-instruct

  # 4. ...and let it web-search ONLY for games still unsettled after step 3
  python gj_import.py gj_scrape.json --games ..\\games.json --llm qwen2.5:7b-instruct --search ddg

Getting the games into the app: the app downloads games.json from your GitHub repo (main branch) on every
launch and adds any game whose id it doesn't have. So: copy games.updated.json over games.json, commit, push,
restart the app. No rebuild needed. (Don't run the exe with --export-games afterwards: it rewrites games.json
from the compiled-in list and would drop imported games.)

Outputs (existing games are never modified):
  games.updated.json   games.json + newly added games (exact same schema/formatting)
  games_niche.json     low-follower holding tier (never loaded by the app; see note in README/chat)
  gj_review.csv        every decision with confidence + reasons; sort by needs_review
  gj_cache.json        LLM/search answers so re-runs are free and resumable
"""
from __future__ import annotations

import argparse
import csv
import difflib
import html
import json
import os
import random
import re
import shutil
import sys
import time
import unicodedata
import urllib.error
import urllib.request
from collections import Counter
from datetime import datetime, timezone

import gj_classify as C
import gj_llm as L

CAT_REVIEW_BELOW = 0.5
EFFORT_FALLBACK_BELOW = 0.5
LLM_TRUST = 0.6


# ----------------------------------------------------------------------------
# Normalising whatever the userscript captured
# ----------------------------------------------------------------------------


def _walk_text(o):
    if isinstance(o, dict):
        if isinstance(o.get("text"), str):
            yield o["text"]
        for k, v in o.items():
            if k != "text":
                yield from _walk_text(v)
    elif isinstance(o, list):
        for v in o:
            yield from _walk_text(v)


def plain_text(v) -> str:
    """Handles plain text, HTML, and Game Jolt's JSON content documents."""
    if v is None:
        return ""
    if isinstance(v, (dict, list)):
        return re.sub(r"\s+", " ", " ".join(_walk_text(v))).strip()
    s = str(v).strip()
    if s[:1] in "[{":
        try:
            return plain_text(json.loads(s))
        except ValueError:
            pass
    s = html.unescape(re.sub(r"<[^>]+>", " ", s))
    s = re.sub(r"[*_`#>]+", " ", s)  # markdown noise
    return re.sub(r"\s+", " ", s).strip()


def first_of(d: dict, *keys):
    for k in keys:
        if d.get(k) not in (None, "", [], {}):
            return d[k]
    return None


def parse_ts(v) -> int | None:
    """-> epoch milliseconds."""
    if v is None or v == "":
        return None
    try:
        x = float(v)
        return int(x if x > 1e11 else x * 1000)
    except (TypeError, ValueError):
        pass
    try:
        return int(datetime.fromisoformat(str(v).replace("Z", "+00:00")).timestamp() * 1000)
    except ValueError:
        return None


def parse_status(v) -> str | None:
    if v is None:
        return None
    s = str(v).strip().lower()
    if s in ("1", "finished", "complete", "completed", "stable", "released"):
        return "finished"
    if s in ("2", "wip", "early access", "early_access", "earlyaccess", "in development"):
        return "wip"
    if s in ("3", "canceled", "cancelled"):
        return "canceled"
    return None


def to_int(v) -> int | None:
    try:
        return int(v)
    except (TypeError, ValueError):
        return None


def normalize(raw: dict, ignore_status: bool) -> dict | None:
    title = str(first_of(raw, "title", "name") or "").strip()
    if not title:
        return None
    dev = raw.get("developer") if isinstance(raw.get("developer"), dict) else {}
    creator = str(
        first_of(dev, "display_name", "name", "username")
        or first_of(raw, "creator", "developer_name", "author")
        or ""
    ).strip()
    gid = to_int(raw.get("id"))
    slug = str(raw.get("slug") or "").strip()
    href = str(raw.get("url") or raw.get("href") or "")
    m = re.search(r"/games/([^/?#]+)/(\d+)", href)
    if m:
        slug = slug or m.group(1)
        gid = gid or int(m.group(2))
    if href.startswith("/"):
        href = "https://gamejolt.com" + href
    url = href.split("?")[0] if href else ""
    if not url and slug and gid:
        url = f"https://gamejolt.com/games/{slug}/{gid}"

    tags = raw.get("tags") or []
    tags = [str(t.get("tag") or t.get("name") or "") if isinstance(t, dict) else str(t) for t in tags]
    tags = [t for t in tags if t]

    desc = plain_text(first_of(raw, "description_markdown", "description_content", "description_compiled", "description"))
    status = None if ignore_status else parse_status(first_of(raw, "development_status", "status"))
    pub = parse_ts(first_of(raw, "published_on", "posted_on", "added_on", "created_on"))
    upd = parse_ts(first_of(raw, "updated_on", "modified_on"))
    return {
        "key": f"gj:{gid or slug or title.lower()}",
        "gid": gid,
        "slug": slug,
        "title": title,
        "creator": creator,
        "url": url,
        "followers": to_int(first_of(raw, "follower_count", "followers", "followers_count")),
        "likes": to_int(first_of(raw, "like_count", "likes")),
        "comments": to_int(first_of(raw, "comment_count", "comments")),
        "published": pub,
        "updated": upd,
        "dev_status": status,
        "status_label": {"finished": "Complete", "wip": "Early Access"}.get(status or "", ""),
        "published_label": datetime.fromtimestamp(pub / 1000, timezone.utc).strftime("%Y-%m-%d") if pub else "",
        "desc": desc,
        "tags": tags,
    }


_RE_CANCELED = re.compile(r"\bcancell?ed\b", re.I)
_RE_JOKE = re.compile(r"[\[(]\s*joke\s*[\])]|\b(joke\s+game|shitpost|april\s+fools?)\b", re.I)


def is_canceled_or_joke(r: dict) -> bool:
    """True when canceled, or explicitly marked joke/shitpost with < 50 followers."""
    if r.get("dev_status") == "canceled":
        return True
    title = r.get("title") or ""
    if _RE_CANCELED.search(title):
        return True
    if _RE_JOKE.search(title) and (r.get("followers") or 0) < 50:
        return True
    return False


def is_non_english_only(r: dict) -> bool:
    """True when the title is in another language with no English title/description."""
    title = r.get("title") or ""
    desc = r.get("desc") or ""
    non_latin = sum(1 for ch in title if ord(ch) > 0x024F and ch.isalpha())
    latin_title_words = re.findall(r"[A-Za-z]{3,}", title)
    latin_desc_words = re.findall(r"[A-Za-z]{3,}", desc)
    if len(latin_desc_words) >= 5:
        return False
    if non_latin > 0:
        return len(latin_title_words) < 2
    low = title.lower()
    if any(p in low for p in ("cinco noches", "una noche", "noites com", "fünf nächte", "cinq nuits", "cinque notti", "pięć nocy")):
        return True
    return False


def load_scrape(path: str, ignore_status: bool) -> tuple[list[dict], dict]:
    with open(path, encoding="utf-8") as f:
        data = json.load(f)
    meta = {}
    raws = data
    if isinstance(data, dict):
        meta = {k: v for k, v in data.items() if k not in ("games", "samples")}
        raws = data.get("games", [])
    recs, seen = [], set()
    for r in raws:
        n = normalize(r, ignore_status)
        if n and n["key"] not in seen:
            seen.add(n["key"])
            recs.append(n)
    return recs, meta


def probe(recs: list[dict], meta: dict, args) -> None:
    n = len(recs)
    print(f"\n== Scrape summary: {n} unique games ==")
    if meta:
        print("   userscript meta:", {k: meta[k] for k in list(meta)[:6]})
    for f in ("creator", "url", "followers", "likes", "published", "updated", "dev_status", "desc", "tags"):
        have = sum(1 for r in recs if r[f] not in (None, "", []))
        print(f"   {f:<11} present on {have / max(1, n):6.1%}")
    st = Counter(r["dev_status"] or "unknown" for r in recs)
    print("   Game Jolt status:", dict(st))
    if n and (st.get("wip", 0) / n > 0.9 or st.get("unknown", 0) / n > 0.9):
        print("   !! Almost everything has the same/unknown status. If that looks wrong, re-run with --ignore-status")
        print("      (status then comes from text only) and send me one record from the 'Download sample' button.")
    fol = sorted(r["followers"] for r in recs if r["followers"] is not None)
    if fol:
        pct = lambda p: fol[min(len(fol) - 1, int(p * len(fol)))]
        print(f"   followers: median {pct(.5)}, p25 {pct(.25)}, p75 {pct(.75)}, max {fol[-1]}")
    now = time.time() * 1000
    niche = sum(
        C.niche_decision(
            _engagement(r)[0],
            (now - r["published"]) / 86_400_000 if r["published"] else None,
            args.niche_base,
            args.grace_days,
        )[0]
        for r in recs
    )
    print(f"   would be NICHE at --niche-base {args.niche_base} / --grace-days {args.grace_days}: {niche} ({niche / max(1, n):.0%})")


def _engagement(r: dict) -> tuple[int | None, str]:
    if r["followers"] is not None:
        return r["followers"], "followers"
    if r["likes"] is not None:
        return r["likes"], "likes"
    return None, "none"


# ----------------------------------------------------------------------------
# Dedupe against the existing backlog
# ----------------------------------------------------------------------------


def norm(s: str) -> str:
    s = unicodedata.normalize("NFKD", s or "").encode("ascii", "ignore").decode()
    s = re.sub(r"[^a-z0-9]+", "", s.lower().replace("&", "and"))
    return s.replace("fivenightsatfreddys", "fnaf").replace("fivenightsatfreddy", "fnaf")


_NUMS = re.compile(r"\b(\d+|[ivx]{2,4})\b", re.I)


def number_tokens(title: str) -> frozenset:
    """Sequel markers (2, 3, II, IV...). Titles differing in these are different games."""
    return frozenset(t.lower() for t in _NUMS.findall(title or ""))


def gj_id(url: str | None) -> str | None:
    m = re.search(r"gamejolt\.com/games/[^/]+/(\d+)", url or "")
    return m.group(1) if m else None


class Index:
    def __init__(self, games: list[dict]):
        self.ids = {g["id"] for g in games}
        self.urls = {(g.get("direct_url") or "").rstrip("/").lower() for g in games if g.get("direct_url")}
        self.gjids = {gj_id(g.get("direct_url")) for g in games} - {None}
        self.by_title: dict[str, list[dict]] = {}
        self.by_creator: dict[str, list[tuple[str, dict]]] = {}
        for g in games:
            self.by_title.setdefault(norm(g["title"]), []).append(g)
            if g.get("creator") and g["creator"].lower() not in ("unknown", "n/a"):
                self.by_creator.setdefault(norm(g["creator"]), []).append((norm(g["title"]), g))

    @staticmethod
    def _creators_match(a: str, b: str) -> bool | None:
        a, b = norm(a), norm(b)
        if not a or not b or a == "unknown" or b == "unknown":
            return None
        if a == b or a in b or b in a:
            return True
        if len(a) >= 8 and len(b) >= 8 and a[:8] == b[:8]:
            return None  # e.g. "JDBRYANTdev" vs "JDBRYANT / Bloody Fungi": probably the same person
        return False

    def check(self, r: dict) -> tuple[str, str] | None:
        """-> ('duplicate'|'possible_duplicate', existing title) or None."""
        if r["url"] and r["url"].rstrip("/").lower() in self.urls:
            return "duplicate", "same URL"
        if r["gid"] and str(r["gid"]) in self.gjids:
            return "duplicate", "same Game Jolt id"
        nt = norm(r["title"])
        for g in self.by_title.get(nt, []):
            same = self._creators_match(r["creator"], g.get("creator", ""))
            if same:
                return "duplicate", f"same title+creator as '{g['title']}'"
            if same is None:
                return "possible_duplicate", f"same title as '{g['title']}', creator unknown on one side"
        my_nums = number_tokens(r["title"])
        for t2, g in self.by_creator.get(norm(r["creator"]), []):
            if number_tokens(g["title"]) != my_nums:
                continue
            if difflib.SequenceMatcher(None, nt, t2).ratio() >= 0.93:
                return "possible_duplicate", f"near-identical title by same creator: '{g['title']}'"
        return None


def make_id(r: dict, taken: set[str]) -> str:
    base = re.sub(r"[^a-z0-9]+", "-", (r["slug"] or unicodedata.normalize("NFKD", r["title"]).encode("ascii", "ignore").decode()).lower()).strip("-") or "game"
    cand = base
    if cand in taken and r["gid"]:
        cand = f"{base}-{r['gid']}"
    n = 2
    while cand in taken:
        cand = f"{base}-{n}"
        n += 1
    taken.add(cand)
    return cand


# ----------------------------------------------------------------------------
# One game through the tiers
# ----------------------------------------------------------------------------


def first_sentence(desc: str, limit: int = 140) -> str:
    if not desc:
        return ""
    s = re.split(r"(?<=[.!?])\s+", desc.strip(), maxsplit=1)[0]
    return s if len(s) <= limit else s[: limit - 1].rstrip() + "…"


def release_label(r: dict, is_demo: bool) -> str:
    year = r["published_label"][:4] if r["published_label"] else ""
    word = "Demo" if is_demo else ("Early Access" if r["dev_status"] == "wip" else "Released")
    return f"{word} ({year})" if year else word


class Ctx:
    def __init__(self, args, model, llm, cache, fewshot):
        self.args, self.model, self.llm, self.cache, self.fewshot = args, model, llm, cache, fewshot
        self.n_llm = self.n_search = 0


_last_gj_fetch = 0.0


def fetch_gj_description(gid: int, cache: L.Cache, delay: float = 0.35) -> str:
    """Fetch and cache a game's plain-text description from Game Jolt's public endpoint."""
    global _last_gj_fetch
    ckey = f"gj:{gid}|desc"
    cached = cache.get(ckey)
    if cached is not None:
        return cached
    wait = delay - (time.time() - _last_gj_fetch)
    if wait > 0:
        time.sleep(wait)
    _last_gj_fetch = time.time()
    url = f"https://gamejolt.com/site-api/web/discover/games/{gid}"
    req = urllib.request.Request(url, headers={"User-Agent": L.UA})
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        game = (data.get("payload") or {}).get("game") or {}
        desc = plain_text(first_of(game, "description_markdown", "description_content", "description_compiled", "description"))
        cache.put(ckey, desc)
        return desc
    except urllib.error.HTTPError as e:
        if e.code == 404:
            cache.put(ckey, "")
        else:
            print(f"    (Game Jolt fetch HTTP {e.code} for {gid})")
        return ""
    except Exception as e:  # noqa: BLE001
        print(f"    (Game Jolt fetch failed for {gid}: {e})")
        return ""


def classify_game(r: dict, cx: Ctx) -> dict:
    a = cx.args
    now = time.time() * 1000
    age = (now - r["published"]) / 86_400_000 if r["published"] else None
    eng, eng_name = _engagement(r)
    niche, why = C.niche_decision(eng, age, a.niche_base, a.grace_days)
    why = f"{why} [{eng_name}]"

    if niche:
        return {
            "category": "Niche", "cat_conf": 1.0, "effort": "", "eff_conf": 1.0,
            "is_demo": False, "hook": first_sentence(r["desc"]), "tier": "niche",
            "reasons": ["niche: " + why], "niche": True, "niche_why": why,
        }

    if a.fetch_desc and not r["desc"] and r["gid"]:
        r["desc"] = fetch_gj_description(r["gid"], cx.cache, a.fetch_delay)

    p = C.predict(cx.model, r["title"], r["desc"], r["tags"], r["dev_status"])
    out = {
        "category": p.category, "cat_conf": p.category_conf, "effort": p.effort, "eff_conf": p.effort_conf,
        "is_demo": p.is_demo, "hook": "", "tier": "", "reasons": list(p.reasons), "niche": False, "niche_why": why,
    }

    # SoonToRelease / Demos / Freeroam only ever come from text+status rules; the other three from the learned model
    out["tier"] = "rules" if p.category in ("SoonToRelease", "Demos", "Freeroam") else "model"

    def unsettled() -> bool:
        return out["cat_conf"] < C.CAT_ACCEPT or out["eff_conf"] < C.EFFORT_ACCEPT

    def merge(res: dict | None, label: str) -> None:
        if not res or res["confidence"] < LLM_TRUST:
            return
        took = False
        if res["category"] and out["cat_conf"] < C.CAT_ACCEPT:
            out["category"], out["cat_conf"], took = res["category"], res["confidence"], True
        if res["effort"] and out["eff_conf"] < C.EFFORT_ACCEPT:
            out["effort"], out["eff_conf"], took = res["effort"], res["confidence"], True
        if res["is_demo"]:
            out["is_demo"] = True
        if res["hook"]:
            out["hook"] = res["hook"]
        if took:
            out["tier"] = label
            out["reasons"].append(f"{label}: {res['category']}/{res['effort'] or '?'} ({res['confidence']:.2f})")

    # Tier 3: local LLM, Game Jolt text only
    if unsettled() and cx.llm and not p.thin and (a.max_llm is None or cx.n_llm < a.max_llm):
        cx.n_llm += 1
        merge(L.classify_with_llm(cx.llm, cx.cache, cx.fewshot, r), "llm")

    # Tier 4: web search, strictly last resort (still unsettled after everything above)
    if unsettled() and cx.llm and a.search and (a.max_search is None or cx.n_search < a.max_search):
        ckey = f"{r['key']}|snippets"
        snips = cx.cache.get(ckey)
        if snips is None:
            cx.n_search += 1
            snips = L.search_web(L.search_query(r), a.search, a.searxng_url, min_interval=a.search_delay)
            cx.cache.put(ckey, snips)
        if snips:
            merge(L.classify_with_llm(cx.llm, cx.cache, cx.fewshot, r, snips), "llm+search")
        else:
            out["reasons"].append("search found nothing usable")

    # Fallbacks
    if out["eff_conf"] < EFFORT_FALLBACK_BELOW:
        out["effort"] = a.default_effort
        out["reasons"].append(f"effort unknown -> '{a.default_effort}'")
    out["needs_review"] = out["cat_conf"] < CAT_REVIEW_BELOW or (p.thin and out["tier"] not in ("llm", "llm+search", "rules"))
    return out


def build_entry(r: dict, o: dict, taken: set[str]) -> dict:
    hook = o["hook"] or first_sentence(r["desc"]) or "No description on Game Jolt."
    return {
        "id": make_id(r, taken),
        "title": r["title"],
        "creator": r["creator"] or "Unknown",
        "platform": "Game Jolt",
        "release": release_label(r, o["is_demo"]),
        "category": o["category"],
        "youtubers": [],
        "hook": hook,
        "status": "Todo",
        "priority": False,
        "priority_rank": 0,
        "is_demo": bool(o["is_demo"]),
        "direct_url": r["url"] or None,
        "effort": o["effort"],
    }


# ----------------------------------------------------------------------------
# Commands
# ----------------------------------------------------------------------------


def dump_json(path: str, obj) -> None:
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(json.dumps(obj, indent=2, ensure_ascii=False))  # matches your games.json byte-for-byte


def eval_llm(args, games: list[dict]) -> None:
    labelled = [g for g in games if g.get("category") in C.ALL_CATEGORIES and g.get("effort") in C.EFFORTS and len(g.get("hook", "")) > 60]
    sample = random.Random(3).sample(labelled, min(args.eval_llm, len(labelled)))
    ids = {g["id"] for g in sample}
    llm = L.Ollama(args.llm or "qwen2.5:7b-instruct", args.ollama, num_ctx=args.num_ctx)
    llm.check()
    cache = L.Cache(args.cache)
    fewshot = L.build_fewshot([g for g in games if g["id"] not in ids])  # no answer leakage
    hit_c = hit_e = n = 0
    for g in sample:
        rec = {"key": f"eval|{g['id']}", "title": g["title"], "creator": g.get("creator"), "desc": g["hook"], "tags": []}
        res = L.classify_with_llm(llm, cache, fewshot, rec)
        if not res:
            continue
        n += 1
        hit_c += res["category"] == g["category"]
        hit_e += res["effort"] == g["effort"]
        print(f"  {g['title'][:40]:<40} you: {g['category']}/{g['effort']:<6} model: {res['category']}/{res['effort'] or '?'} ({res['confidence']:.2f})")
    cache.flush()
    if n:
        print(f"\nLLM agrees with your labels: category {hit_c / n:.1%}, effort {hit_e / n:.1%} (n={n}).")
        print("Compare with the learned model from --eval before deciding how much to lean on the LLM.")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("scrape", nargs="?", help="JSON downloaded from the userscript")
    ap.add_argument("--games", default="games.json")
    ap.add_argument("--out", default="games.updated.json")
    ap.add_argument("--in-place", action="store_true", help="overwrite --games (writes games.json.bak first)")
    ap.add_argument("--niche-out", default="games_niche.json")
    ap.add_argument("--state", help="fnaf_backlog_state.json (also checked for duplicates: custom games you added in the app)")
    ap.add_argument("--review", default="gj_review.csv")
    ap.add_argument("--cache", default="gj_cache.json")
    ap.add_argument("--niche-base", type=int, default=10, help="followers a game needs after a year to not be niche")
    ap.add_argument("--grace-days", type=int, default=45, help="games younger than this are never niche")
    ap.add_argument("--default-effort", default="", choices=["", "low", "medium", "high"])
    ap.add_argument("--ignore-status", action="store_true", help="don't trust Game Jolt's development_status field")
    ap.add_argument("--fetch-desc", action="store_true", help="fetch missing descriptions directly from Game Jolt's API (cached)")
    ap.add_argument("--fetch-delay", type=float, default=0.35, help="seconds between Game Jolt description fetches")
    ap.add_argument("--limit", type=int, help="only process the first N new games (testing)")
    ap.add_argument("--dry-run", action="store_true", help="report only; write nothing")
    g = ap.add_argument_group("local LLM")
    g.add_argument("--llm", metavar="MODEL", help="Ollama model, e.g. qwen2.5:7b-instruct or qwen3:8b")
    g.add_argument("--ollama", default="http://localhost:11434")
    g.add_argument("--num-ctx", type=int, default=6144)
    g.add_argument("--max-llm", type=int)
    g.add_argument("--search", choices=["ddg", "searxng"], help="enable web search as the LAST resort (needs --llm)")
    g.add_argument("--searxng-url", default="http://localhost:8080")
    g.add_argument("--max-search", type=int)
    g.add_argument("--search-delay", type=float, default=2.5, help="seconds between searches (be polite to DuckDuckGo)")
    e = ap.add_argument_group("evaluation")
    e.add_argument("--eval", action="store_true", help="back-test rules + learned model against your labels")
    e.add_argument("--eval-llm", type=int, metavar="N", help="check the LLM against N of your labelled games")
    args = ap.parse_args()

    with open(args.games, encoding="utf-8") as f:
        games = json.load(f)
    model = C.Model().fit(games)
    print(f"Loaded {len(games)} existing games; learned from {model.trained_on[0]} style labels and {model.trained_on[1]} effort labels.")

    if args.eval:
        print("\n" + C.backtest(games))
    if args.eval_llm:
        print()
        eval_llm(args, games)
    if not args.scrape:
        return 0
    if args.search and not args.llm:
        ap.error("--search needs --llm (the model reads the search results)")

    recs, meta = load_scrape(args.scrape, args.ignore_status)
    probe(recs, meta, args)
    before = len(recs)
    recs = [r for r in recs if not is_canceled_or_joke(r) and not is_non_english_only(r)]
    skipped_lang = before - len(recs)
    if skipped_lang:
        print(f"   filtered out {skipped_lang} canceled / joke / non-English-only games.")

    known = list(games)
    state_path = args.state or os.path.join(os.path.dirname(os.path.abspath(args.games)), "target", "release", "fnaf_backlog_state.json")
    if os.path.exists(state_path):
        with open(state_path, encoding="utf-8") as f:
            st = json.load(f)
        have = {g["id"] for g in games}
        extra = [g for g in st.get("games", []) if g["id"] not in have]
        known += extra
        print(f"Also checking duplicates against {len(extra)} games that only exist in your app's state file ({state_path}).")
    elif args.state:
        ap.error(f"--state file not found: {args.state}")
    else:
        print("!! No state file found, so custom games you added inside the app can't be checked for duplicates.")
        print("   Pass --state <path>\\fnaf_backlog_state.json (it sits next to the exe).")
    idx = Index(known)
    fresh, dups = [], []
    for r in recs:
        hit = idx.check(r)
        (dups if hit else fresh).append((r, hit))
    fresh = [r for r, _ in fresh]
    print(f"\n{len(fresh)} new games, {sum(1 for _, h in dups if h[0] == 'duplicate')} already in your backlog, "
          f"{sum(1 for _, h in dups if h[0] == 'possible_duplicate')} possible duplicates (listed in the review file, not added).")
    fresh.sort(key=lambda r: -(_engagement(r)[0] or 0))
    if args.limit:
        fresh = fresh[: args.limit]

    llm = cache = None
    fewshot = ""
    cache = L.Cache(args.cache, readonly=args.dry_run)  # dry runs reuse answers but never write
    if args.llm:
        llm = L.Ollama(args.llm, args.ollama, num_ctx=args.num_ctx)
        llm.check()
        fewshot = L.build_fewshot(games)
        print(f"LLM tier on: {args.llm}" + (f"; web search last-resort via {args.search}" if args.search else "; web search off"))
    cx = Ctx(args, model, llm, cache, fewshot)

    added, niche_games, rows = [], [], []
    taken = set(idx.ids)
    try:
        for i, r in enumerate(fresh, 1):
            o = classify_game(r, cx)
            entry = build_entry(r, o, taken)
            (niche_games if o["niche"] else added).append(entry)
            rows.append({
                "outcome": "niche" if o["niche"] else "added", "needs_review": o.get("needs_review", False),
                "id": entry["id"], "title": r["title"], "creator": r["creator"], "followers": r["followers"],
                "published": r["published_label"], "url": r["url"], "category": entry["category"], "effort": entry["effort"],
                "cat_conf": f"{o['cat_conf']:.2f}", "eff_conf": f"{o['eff_conf']:.2f}", "tier": o["tier"],
                "reasons": " | ".join(o["reasons"]),
            })
            print(f"[{i}/{len(fresh)}] {r['title'][:46]:<46} -> {entry['category']:<13} {entry['effort'] or '-':<6} ({o['tier']})")
    except KeyboardInterrupt:
        print("\nInterrupted - saving what was processed so far (the cache keeps LLM/search answers for next time).")
    finally:
        cache.flush()

    for r, hit in dups:
        if hit:
            rows.append({"outcome": hit[0], "needs_review": hit[0] == "possible_duplicate", "title": r["title"], "creator": r["creator"],
                         "followers": r["followers"], "published": r["published_label"], "url": r["url"], "reasons": hit[1]})

    # ---- summary ----
    print("\n== Result ==")
    print(f"added {len(added)}, niche holding tier {len(niche_games)}")
    print("category:", dict(Counter(e["category"] for e in added)))
    print("effort:  ", dict(Counter(e["effort"] or "(blank)" for e in added)))
    print("decided by:", dict(Counter(row["tier"] for row in rows if row["outcome"] == "added")))
    print(f"LLM lookups {cx.n_llm}, web searches {cx.n_search}, needs review: {sum(1 for row in rows if row['needs_review'])}")

    if args.dry_run:
        print("(dry run: nothing written)")
        return 0

    new_main = games + added  # niche games never go in: the app rejects the WHOLE catalog if any category is unknown
    out_path = args.games if args.in_place else args.out
    if args.in_place:
        shutil.copyfile(args.games, args.games + ".bak")
    dump_json(out_path, new_main)
    if niche_games:
        dump_json(args.niche_out, niche_games)
    cols = ["outcome", "needs_review", "id", "title", "creator", "followers", "published", "url", "category", "effort", "cat_conf", "eff_conf", "tier", "reasons"]
    with open(args.review, "w", encoding="utf-8-sig", newline="") as f:
        w = csv.DictWriter(f, fieldnames=cols)
        w.writeheader()
        w.writerows(rows)
    print(f"\nwrote {out_path}" + (f", {args.niche_out}" if niche_games else "") + f", {args.review}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
