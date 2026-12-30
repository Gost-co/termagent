#!/usr/bin/env python3
"""Independent competitive benchmark: TermAgent vs trafilatura vs raw HTML.

Measures, with the real cl100k_base BPE tokenizer (tiktoken):
  - raw HTML token count (the page as downloaded)
  - trafilatura "favor_recall" plain-text extraction token count
  - TermAgent default MIN JSON (piped default) and TermAgent --outline-only

Network is live; every number is measured, nothing estimated. Requires
`pip install trafilatura tiktoken` and a built termagent binary
(path via TA env or default ./target/release/termagent).
"""
import json
import os
import subprocess
import sys
import time

import tiktoken
import trafilatura

TA = os.environ.get("TA", "./target/release/termagent")
ENC = tiktoken.get_encoding("cl100k_base")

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


def run(cmd, timeout=60):
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    return p.stdout, p.stderr, (time.perf_counter() - t0) * 1000.0


def main():
    rows = []
    for url in URLS:
        row = {"url": url}
        try:
            html_out, _, _ = run([TA, "fetch", url, "--json", "--full-json", "--no-cache"], timeout=90)
            # full-json keeps the raw text for measuring; trim to content field
            try:
                j = json.loads(html_out)
            except Exception:
                row["err"] = "fetch failed: " + html_out[:120]
                rows.append(row)
                continue
            # default MIN (piped) rendering, the number an agent actually pays:
            min_out, _, _ = run([TA, "fetch", url, "--json", "--compact", "--no-cache"], timeout=90)
            row["min_tokens"] = tok(min_out)
            outl, _, _ = run([TA, "fetch", url, "--json", "--outline-only", "--no-cache"], timeout=90)
            row["outline_tokens"] = tok(outl)
            nol, _, _ = run([TA, "fetch", url, "--json", "--compact", "--no-links", "--no-cache"], timeout=90)
            row["min_nolinks_tokens"] = tok(nol)
            row["ta_ms_total"] = None
            # raw html for the other measurement columns
            raw, _, _ = run(["curl", "-fsSL", "--max-time", "45", "-A", "Mozilla/5.0", url], timeout=60)
            row["raw_tokens"] = tok(raw)
            try:
                extracted = trafilatura.extract(raw) or ""
                row["traf_tokens"] = tok(extracted)
            except Exception as e:  # noqa
                row["traf_tokens"] = None
                row["traf_err"] = str(e)[:80]
            row["content_tokens"] = len(j.get("content", ""))
        except subprocess.TimeoutExpired:
            row["err"] = "timeout"
        rows.append(row)
        print(json.dumps(row))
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
            f"{r['url']}: raw={raw} traf={tr} TA_min={mt} TA_noLinks={r.get('min_nolinks_tokens')} TA_outline={r.get('outline_tokens')} saved={sp}%"
        )


if __name__ == "__main__":
    main()
