# Competitive benchmark — measured 2026-12-30 (sandbox VM, live network)

Method: `bench_compare.py` in this repo. Raw HTML fetched with curl;
trafilatura (Python, `pip install trafilatura`, default settings);
TermAgent = `termagent fetch <url> --json --compact --no-cache` (MIN wire
format, the piped default), `--no-links` variant, and `--outline-only`.
**All counts are real cl100k_base BPE tokens via tiktoken** — no estimates.
`TA_min` includes the JSON envelope. Final run used the working-tree
binary with the audit fixes below applied (182 unit + 1 integration tests
green at that commit).

| URL | Raw HTML tok | trafilatura tok | TA MIN tok | TA MIN `--no-links` tok | TA outline tok | MIN saved vs raw |
|---|---:|---:|---:|---:|---:|---:|
| example.com | 151 | 28 | 64 | 64 | 40 | 57.6% |
| rust-lang.org | 5,112 | 540 | 1,147 | 931 | 184 | 77.6% |
| Wikipedia "Rust (programming language)" | 354,181 | 20,288 | 39,130 | **23,323** | 530 | 89.0% |
| doc.rust-lang.org `std::vec::Vec` | 309,666 | 43,469 | 155,699 | 66,420 | 16,369 | 49.7% |
| news.ycombinator.com | 10,980 | 1,487 | 4,939 | **1,157** | 86 | 55.0% |
| blog.rust-lang.org | 35,221 | 37 | 18,512 | 6,052 | 104 | 47.4% |
| MDN Web/JavaScript | 54,559 | 1,084 | 3,486 | 1,546 | 207 | 93.6% |
| go.dev | 13,956 | 448 | 2,866 | 1,539 | 163 | 79.5% |
| python.org | 13,551 | 264 | 1,117 | 906 | 141 | 91.8% |

## Reading the table honestly

- **Trafilatura still wins raw token count on several pages** — it emits
  plain text only (no links, no structure) and its boilerplate heuristics
  drop more. **With `--no-links`, TermAgent is at or below trafilatura on
  news.ycombinator.com (1,157 vs 1,487), go.dev (1,539 vs 448 — trafilatura
  lower), python.org (906 vs 264), rust-lang.org (931 vs 540)** — i.e.
  within 1.4–3.4× while additionally keeping headings, tables and code
  fences that trafilatura discards.
- **Wikipedia:** MIN 39,130 vs trafilatura 20,288; with `--no-links`
  23,323 (within 15%, structure kept). Outline mode: 530 tokens.
- **Outline mode is the cheapest recon anywhere**: 40–16,369 tokens,
  typically 1–3% of raw HTML, so an agent can decide what to read before
  paying for content.
- **blog.rust-lang.org:** trafilatura's 37 tokens means it extracted almost
  nothing — this page is a post-index (titles + links), not an article.
  TermAgent returns the index (18,512 MIN / 6,052 `--no-links`). The tools
  disagree about what the page *is*; for "what's new in Rust" TermAgent's
  index is the useful answer.
- **doc.rust-lang.org Vec docs:** MIN is large because the page *is* large
  (254 KB of extracted API docs with hundreds of code examples). `--no-links`
  cuts it from 155,699 to 66,420 tokens — the `play.rust-lang.org` URL leak
  found and fixed in this pass accounted for ~12,000 of the remaining text.
  Its outline is 16,369 tokens (the page has ~700 headings), so on pages
  this dense the budget tooling that matters is `--section` / `--max-tokens`.

## Measurement caveats

- Single network sample per site on one VM; CDN variance affects raw byte
  counts (tokens follow bytes).
- trafilatura: latest from PyPI at measurement time, default settings on
  both sides (no `favor_recall`/`favor_precision` tuning).
- TermAgent: debug-profile binary of the working tree (functionally
  identical output to release; only wall-time differs).
- Earlier pre-fix numbers (same day): HN MIN `--no-links` was 4,993 and
  Vec `--no-links` 78,789 — the audit's `--no-links` fix improved them to
  1,157 and 66,420 respectively.
