#!/usr/bin/env python3
"""Repeatable competitive benchmark: TermAgent vs trafilatura vs raw HTML.

Measures, with the real cl100k_base BPE tokenizer (tiktoken):
  - raw HTML token count (the page as downloaded)
  - trafilatura default extraction token count
  - TermAgent default MIN JSON, --no-links, and --outline-only

Repeatability contract:
  * URL corpus is fixed below (edit URLS to change it).
  * Each URL's raw HTML is downloaded once and cached under
    $TA_BENCH_CACHE (default ./.bench-cache) — later runs reuse it, so
    token counts are byte-for-byte comparable across runs.
  * Token counts are deterministic. Wall-clock ms is the only noisy
    column; pass --variance N (default 1) to take N timed samples per
    URL and report the median plus spread as ms_range [lo-hi].
  * Results are written to --out (default bench-results-<date>.json)
    and also printed as a summary table.

Requires: pip install trafilatura tiktoken, a built termagent binary
(TA env or default ./target/release/termagent), and curl for the raw HTML
download (the original HTML is also used as tiktoken's input, uncached
network variance would otherwise drift the raw-token column).

Usage:
    python3 bench_compare.py                       # benchmark, save dated JSON
    python3 bench_compare.py --variance 3          # 3 timed samples per URL
    python3 bench_compare.py --reuse-raw           # offline re-run from cache
    python3 bench_compare.py --out results.json    # explicit output path
"""
import argparse
import datetime
import json
import os
import statistics
import subprocess
import sys
import time

import tiktoken
import trafilatura

TA = os.environ.get("TA", "./target/release/termagent")
ENC = tiktoken.get_encoding("cl100k_base")
CACHE_DIR = os.environ.get("TA_BENCH_CACHE", ".bench-cache")

URLS = [
    "https://example.com",
    "https://www.rust-lang.org",
    "https://en.wikipedia.org/wiki/Rust_(programming_language)",
    "https://doc.rust-lang.org/std/vec/struct.Vec.html",
    "https://news.ycombinator.com",
    "https://blog.rust-lang.org/",
    "https://developer.mozilla.org/en-US/docs/Web/JavaScript",
    "https://go.dev/",
    "https://www.python.org/",
]


def tok(s: str) -> int:
    return len(ENC.encode(s))


def run(cmd, timeout=90):
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    return p.stdout, p.stderr, (time.perf_counter() - t0) * 1000.0


def cached_raw(url: str, reuse: bool = False) -> str:
    """Download raw HTML once, then reuse the cached bytes."""
    os.makedirs(CACHE_DIR, exist_ok=True)
    name = "".join(c if c.isalnum() else "_" for c in url)[:120] + ".html"
    path = os.path.join(CACHE_DIR, name)
    if os.path.exists(path):
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            return f.read()
    if reuse:
        raise FileNotFoundError(f"no cached HTML for {url} (run once online first)")
    raw, _, _ = run(["curl", "-fsSL", "--max-time", "45", "-A", "Mozilla/5.0", url], timeout=60)
    with open(path, "w", encoding="utf-8") as f:
        f.write(raw)
    return raw


def bench_url(url: str, variance: int, reuse_raw: bool) -> dict:
    row = {"url": url}
    # Raw HTML + trafilatura reference column (deterministic from cache).
    raw = cached_raw(url, reuse=reuse_raw)
    row["raw_tokens"] = tok(raw)
    try:
        row["traf_tokens"] = tok(trafilatura.extract(raw) or "")
    except Exception as e:  # noqa: BLE001 - third-party extractor
        row["traf_tokens"] = None
        row["traf_err"] = str(e)[:80]

    # TermAgent columns. No --no-cache here: the page cache makes repeated
    # runs hit the same snapshot instead of drifting with the live site.
    # Warm-up fetch first: a cold fetch emits `"cf"` (from_cache) only on
    # the second, cached call, which shifts the token count by ~4 tokens
    # between a cold and a warm run. Warm-up removes that drift.
    warm, err, _ = run([TA, "fetch", url, "--json", "--compact"], timeout=90)
    if not warm.strip():
        row["err"] = (err or "empty output")[:160]
        return row
    samples = []
    for _ in range(max(1, variance)):
        out, err, ms = run([TA, "fetch", url, "--json", "--compact"], timeout=90)
        samples.append(ms)
        if not out.strip():
            row["err"] = (err or "empty output")[:160]
            return row
    row["min_tokens"] = tok(out)
    row["ta_ms_median"] = round(statistics.median(samples), 1)
    row["ta_ms_range"] = [round(min(samples), 1), round(max(samples), 1)]

    nol, _, _ = run([TA, "fetch", url, "--json", "--compact", "--no-links"], timeout=90)
    row["min_nolinks_tokens"] = tok(nol)
    outl, _, _ = run([TA, "fetch", url, "--json", "--outline-only"], timeout=90)
    row["outline_tokens"] = tok(outl)
    return row


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--variance", type=int, default=1, help="timed samples per URL (median reported)")
    ap.add_argument("--out", default=None, help="output JSON path (default bench-results-<date>.json)")
    ap.add_argument("--reuse-raw", action="store_true", help="reuse cached raw HTML only (offline re-run)")
    args = ap.parse_args()

    out_path = args.out or f"bench-results-{datetime.date.today().isoformat()}.json"
    rows = []
    for url in URLS:
        try:
            row = bench_url(url, args.variance, args.reuse_raw)
        except subprocess.TimeoutExpired:
            row = {"url": url, "err": "timeout"}
        except FileNotFoundError as e:
            row = {"url": url, "err": str(e)}
        rows.append(row)
        print(json.dumps(row), flush=True)

    report = {
        "date": datetime.date.today().isoformat(),
        "termagent_version": subprocess.run([TA, "--version"], capture_output=True, text=True).stdout.strip(),
        "tokenizer": "cl100k_base",
        "variance_samples": args.variance,
        "raw_cache": CACHE_DIR,
        "urls": rows,
    }
    with open(out_path, "w", encoding="utf-8") as f:
        json.dump(report, f, indent=2)

    print("SUMMARY")
    for r in rows:
        if "err" in r:
            print(f"{r['url']}: ERROR {r['err']}")
            continue
        raw = r.get("raw_tokens") or 0
        mt = r.get("min_tokens") or 0
        tr = r.get("traf_tokens")
        sp = round(100 * (1 - mt / raw), 1) if raw else "?"
        print(
            f"{r['url']}: raw={raw} traf={tr} TA_min={mt} "
            f"TA_noLinks={r.get('min_nolinks_tokens')} TA_outline={r.get('outline_tokens')} saved={sp}%"
        )
    print(f"saved: {out_path}")
    failed = any("err" in r for r in rows)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
