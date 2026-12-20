"""Classification helpers for the Game Jolt importer (stdlib only).

Tiers implemented here (the LLM tier lives in gj_llm.py):
  * niche gate   - low followers *relative to age* -> holding tier, not sorted
  * rules        - demo / early-access / free-roam / remake signals from text
  * learned NB   - tiny naive Bayes trained on YOUR existing games.json labels
                   (category style: Rewritten/Subversive/Gritty, and effort)
"""
from __future__ import annotations

import math
import random
import re
from collections import Counter
from dataclasses import dataclass, field

STYLE_CLASSES = ("Rewritten", "Subversive", "Gritty")
EFFORTS = ("low", "medium", "high")
ALL_CATEGORIES = ("Rewritten", "Subversive", "Gritty", "Demos", "SoonToRelease", "Freeroam")

# ----------------------------------------------------------------------------
# Text helpers
# ----------------------------------------------------------------------------

_STOP = set(
    """a an the and or of to in on at for with by from as is are was were be been this that
    it its into over under your you their his her they them we our i not no but if then than
    so such can will just more most other some any all one two three also only new game games
    fnaf fnaw fangame fangames fan five nights night freddy freddys freddy's fazbear fazbears
    fazbear's play player players made make makes based inspired series part""".split()
)
_WORD = re.compile(r"[a-z0-9']+")


def _stem(w: str) -> str:
    if w.endswith("ies") and len(w) > 5:
        return w[:-3] + "y"
    if w.endswith("ing") and len(w) > 5:
        return w[:-3]
    if w.endswith("ed") and len(w) > 4:
        return w[:-2]
    if w.endswith("s") and not w.endswith("ss") and len(w) > 3:
        return w[:-1]
    return w


def tokens(text: str) -> list[str]:
    ws = [w.strip("'") for w in _WORD.findall((text or "").lower())]
    ws = [_stem(w) for w in ws if len(w) > 2 and w not in _STOP]
    return ws + [a + "_" + b for a, b in zip(ws, ws[1:])]


# ----------------------------------------------------------------------------
# Rule signals
# ----------------------------------------------------------------------------

RE_DEMO_TITLE = re.compile(r"\b(demo|teaser|prototype|playtest)\b", re.I)
RE_DEMO_DESC = re.compile(
    r"\b(this|the|a|free|playable|early|short)\s+demo\b|\bdemo\s+(version|build|release)\b|"
    r"\bdemo\s+(of|for)\b",
    re.I,
)
RE_WIP_TEXT = re.compile(
    r"\b(early access|work[- ]in[- ]progress|wip|in development|under development|coming soon|"
    r"unfinished|alpha|pre[- ]alpha)\b",
    re.I,
)
RE_FREEROAM = re.compile(
    r"free[\s-]?roam|open[\s-]world|3d explor|explor(e|ation)\b[^.]{0,30}\b(world|map|pizzeria|building|3d)",
    re.I,
)
RE_REMAKE = re.compile(
    r"\b(remake|remaster(ed)?|recode[d]?|recoded|reimagin\w*|re-imagin\w*|rewrite|rewritten|"
    r"redux|revamp\w*|rebuilt|ground[- ]up)\b",
    re.I,
)

@dataclass
class Signals:
    is_demo: bool = False
    demo_conf: float = 0.0
    wip: bool = False
    wip_conf: float = 0.0
    freeroam: bool = False
    remake: bool = False
    reasons: list[str] = field(default_factory=list)


def rule_signals(title: str, desc: str, dev_status: str | None) -> Signals:
    """dev_status: 'finished' | 'wip' | None(unknown)."""
    s = Signals()
    head = (desc or "")[:700]
    if RE_DEMO_TITLE.search(title or ""):
        s.is_demo, s.demo_conf = True, 0.9
        s.reasons.append("title says demo/teaser/prototype")
    elif RE_DEMO_DESC.search(head):
        s.is_demo, s.demo_conf = True, 0.7
        s.reasons.append("description mentions a demo")

    if dev_status == "wip":
        s.wip, s.wip_conf = True, 0.9
        s.reasons.append("Game Jolt marks it Early Access/WIP")
    elif dev_status is None and (RE_WIP_TEXT.search(title or "") or RE_WIP_TEXT.search(head)):
        s.wip, s.wip_conf = True, 0.55
        s.reasons.append("text suggests in-development (status unknown)")

    if RE_FREEROAM.search(f"{title}. {desc or ''}"[:1500]):
        s.freeroam = True
        s.reasons.append("free-roam wording")
    if RE_REMAKE.search(f"{title}. {head}"):
        s.remake = True
        s.reasons.append("remake/recode wording")

    return s


# ----------------------------------------------------------------------------
# Tiny naive Bayes (trained on the user's own labels)
# ----------------------------------------------------------------------------


class NB:
    def __init__(self, alpha: float = 0.35, min_df: int = 2, temperature: float = 3.0):
        self.alpha, self.min_df, self.temperature = alpha, min_df, temperature
        self.classes: list[str] = []
        self.vocab: set[str] = set()

    def fit(self, docs: list[list[str]], labels: list[str]) -> "NB":
        self.classes = sorted(set(labels))
        df = Counter()
        for d in docs:
            df.update(set(d))
        self.vocab = {t for t, c in df.items() if c >= self.min_df}
        self.prior = {c: math.log(labels.count(c) / len(labels)) for c in self.classes}
        self.cnt = {c: Counter() for c in self.classes}
        self.tot = {c: 0 for c in self.classes}
        for d, y in zip(docs, labels):
            for t in set(d):
                if t in self.vocab:
                    self.cnt[y][t] += 1
                    self.tot[y] += 1
        self.V = max(1, len(self.vocab))
        return self

    def proba(self, doc: list[str]) -> dict[str, float]:
        feats = {t for t in doc if t in self.vocab}
        logp = {}
        for c in self.classes:
            lp = 0.0
            denom = self.tot[c] + self.alpha * self.V
            for t in feats:
                lp += math.log((self.cnt[c][t] + self.alpha) / denom)
            # temperature flattens NB's usual overconfidence
            logp[c] = self.prior[c] + lp / self.temperature
        m = max(logp.values())
        ex = {c: math.exp(v - m) for c, v in logp.items()}
        z = sum(ex.values())
        return {c: v / z for c, v in ex.items()}

    def predict(self, doc: list[str]) -> tuple[str, float]:
        p = self.proba(doc)
        c = max(p, key=p.get)
        return c, p[c]


def _doc(title: str, text: str, extra: list[str] | None = None) -> list[str]:
    return tokens(f"{title}. {text}") + (extra or [])


def _effort_extras(category: str, is_demo: bool) -> list[str]:
    ex = [f"__cat_{category}"]
    if is_demo:
        ex.append("__demo")
    return ex


class Model:
    """Style (Rewritten/Subversive/Gritty) + effort models trained on games.json."""

    def __init__(self):
        self.style = NB()
        self.effort = NB()
        self.trained_on = (0, 0)

    def fit(self, games: list[dict]) -> "Model":
        sd, sl, ed, el = [], [], [], []
        for g in games:
            text = g.get("hook") or ""
            if not text:
                continue
            if g.get("category") in STYLE_CLASSES:
                sd.append(_doc(g["title"], text))
                sl.append(g["category"])
            if g.get("effort") in EFFORTS:
                ed.append(_doc(g["title"], text, _effort_extras(g.get("category", ""), bool(g.get("is_demo")))))
                el.append(g["effort"])
        self.style.fit(sd, sl)
        self.effort.fit(ed, el)
        self.trained_on = (len(sd), len(ed))
        return self

    def style_of(self, title: str, text: str) -> tuple[str, float]:
        return self.style.predict(_doc(title, text))

    def effort_of(self, title: str, text: str, category: str, is_demo: bool) -> tuple[str, float]:
        return self.effort.predict(_doc(title, text, _effort_extras(category, is_demo)))


# ----------------------------------------------------------------------------
# Full rules+model prediction for one game
# ----------------------------------------------------------------------------


@dataclass
class Prediction:
    category: str
    category_conf: float
    effort: str  # "" when unknown
    effort_conf: float
    is_demo: bool
    thin: bool
    reasons: list[str]


MIN_TEXT_CHARS = 60  # below this the text is too thin for the models to be trusted
CAT_ACCEPT = 0.60  # category confidence needed to skip the LLM tier
EFFORT_ACCEPT = 0.70  # effort confidence needed to skip the LLM tier


def predict(model: Model, title: str, desc: str, tags: list[str], dev_status: str | None) -> Prediction:
    text = " ".join([desc or "", " ".join(tags or [])]).strip()
    sig = rule_signals(title, desc or "", dev_status)
    reasons = list(sig.reasons)
    thin = len(text) < MIN_TEXT_CHARS
    if thin:
        reasons.append("very little descriptive text")

    # --- category ---------------------------------------------------------
    if sig.wip:
        cat, cconf = "SoonToRelease", sig.wip_conf
    elif sig.is_demo:
        cat, cconf = "Demos", sig.demo_conf
    elif sig.freeroam:
        cat, cconf = "Freeroam", 0.75
    else:
        cat, cconf = model.style_of(title, text)
        if thin:
            cconf = min(cconf, 0.35)
        if sig.remake:
            if cat == "Rewritten":
                cconf = max(cconf, 0.8)
            else:  # explicit remake wording beats a lukewarm model guess
                cat, cconf = ("Rewritten", 0.7) if cconf < 0.6 else (cat, cconf)
            reasons.append("style: remake wording")
        else:
            reasons.append(f"style: learned from your labels ({cconf:.2f})")

    # --- effort -----------------------------------------------------------
    eff, econf = model.effort_of(title, text, cat, sig.is_demo)
    if thin:
        econf = min(econf, 0.35)
    return Prediction(cat, cconf, eff, econf, sig.is_demo, thin, reasons)


# ----------------------------------------------------------------------------
# Niche gate
# ----------------------------------------------------------------------------


def niche_decision(
    followers: int | None,
    age_days: float | None,
    base: int = 10,
    grace_days: int = 45,
) -> tuple[bool, str]:
    """Low followers only count against a game once it has had time to collect some.

    * unknown followers or age  -> never niche (we simply don't know)
    * younger than grace_days   -> never niche (too new to judge)
    * otherwise the follower bar scales linearly with age up to `base` at 1 year.
    """
    if followers is None:
        return False, "no follower data"
    if age_days is None:
        return (followers < base // 2), f"{followers} followers, unknown age"
    if age_days < grace_days:
        return False, f"new ({int(age_days)}d old), too early to call niche"
    needed = base * min(1.0, age_days / 365.0)
    if followers < needed:
        return True, f"{followers} followers < {needed:.1f} needed at {int(age_days)}d old"
    return False, f"{followers} followers >= {needed:.1f} at {int(age_days)}d old"


# ----------------------------------------------------------------------------
# Back-test against the user's own labels
# ----------------------------------------------------------------------------


def backtest(games: list[dict], folds: int = 5, seed: int = 7) -> str:
    """K-fold CV of the learned parts + rule precision/recall against existing labels."""
    rnd = random.Random(seed)
    pool = [g for g in games if g.get("hook")]
    rnd.shuffle(pool)
    out: list[str] = []

    style_rows, eff_rows = [], []
    for k in range(folds):
        test = pool[k::folds]
        train = [g for i, g in enumerate(pool) if i % folds != k]
        m = Model().fit(train)
        for g in test:
            if g["category"] in STYLE_CLASSES:
                p, c = m.style_of(g["title"], g["hook"])
                style_rows.append((p == g["category"], c))
            if g.get("effort") in EFFORTS:
                p, c = m.effort_of(g["title"], g["hook"], g["category"], bool(g.get("is_demo")))
                eff_rows.append((p == g["effort"], c))

    def table(name: str, rows: list[tuple[bool, float]], baseline: float):
        acc = sum(r[0] for r in rows) / len(rows)
        out.append(f"{name}: n={len(rows)}  accuracy={acc:.1%}  (always-majority baseline {baseline:.1%})")
        for th in (0.4, 0.5, 0.6, 0.7, 0.8):
            sel = [r for r in rows if r[1] >= th]
            if sel:
                out.append(
                    f"   conf>={th:.1f}: covers {len(sel) / len(rows):5.1%}  accuracy {sum(r[0] for r in sel) / len(sel):5.1%}"
                )

    sc = Counter(g["category"] for g in pool if g["category"] in STYLE_CLASSES)
    ec = Counter(g["effort"] for g in pool if g.get("effort") in EFFORTS)
    table("Style (Rewritten/Subversive/Gritty)", style_rows, max(sc.values()) / sum(sc.values()))
    table("Effort (low/medium/high)", eff_rows, max(ec.values()) / sum(ec.values()))

    # rule signal quality
    tp = fp = fn = 0
    for g in pool:
        got = bool(RE_DEMO_TITLE.search(g["title"]) or RE_DEMO_DESC.search(g["hook"][:700]))
        want = bool(g.get("is_demo"))
        tp += got and want
        fp += got and not want
        fn += (not got) and want
    out.append(f"Demo rule vs is_demo: precision {tp / max(1, tp + fp):.1%}, recall {tp / max(1, tp + fn):.1%}")
    tp = fp = fn = 0
    for g in pool:
        got = bool(RE_FREEROAM.search(f"{g['title']}. {g['hook']}"))
        want = g["category"] == "Freeroam"
        tp += got and want
        fp += got and not want
        fn += (not got) and want
    out.append(f"Free-roam rule vs Freeroam: precision {tp / max(1, tp + fp):.1%}, recall {tp / max(1, tp + fn):.1%}")
    tp = fp = 0
    for g in pool:
        if g["category"] in STYLE_CLASSES and RE_REMAKE.search(f"{g['title']}. {g['hook']}"):
            tp += g["category"] == "Rewritten"
            fp += g["category"] != "Rewritten"
    out.append(f"Remake wording -> Rewritten: precision {tp / max(1, tp + fp):.1%} (n={tp + fp})")
    return "\n".join(out)
