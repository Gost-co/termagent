# TermAgent — Phase 2: Security & Correctness Hardening

**Branch:** `arena/2c06bb8d-termagent` (from v1.11.0, base 4b52fa6)
**Date:** 2026-12-30
**Status:** ✅ All findings fixed, build-verified, all checks green.

## Check results

| Check | Command | Result |
|-------|---------|--------|
| Format | `cargo fmt --check` | **exit 0** |
| Compile | `cargo check` | **exit 0** |
| Lint | `cargo clippy --all-targets --all-features --offline -- -D warnings` | **exit 0** |
| Tests | `cargo test --offline` | **138 passed, 0 failed** |
| Release build | `cargo build --release --offline` | **exit 0** (3,560,960 bytes) |
| Bench | `termagent bench examples/testpage.html /tmp/bigpage.html` | testpage 582→190 tok (67%), 0.5 ms; 226 KB synthetic page 59,058→4,620 tok (92%), 2.9 ms |

Tests were run in an offline sandbox against a vendored copy of the
dependency graph (crates.io unreachable); `Cargo.toml` is unchanged and
`Cargo.lock` is restored to the base-commit version in the final commit,
so a normal online build resolves identically.

## Findings

### 2.1 SSRF guard: range gaps, numeric host forms, DNS-rebinding TOCTOU — FIXED

`block_non_public` (default on in `serve`) only recognised a few dotted
ranges and validated the hostname's first resolution, leaving the
connection itself free to resolve elsewhere.

**Fix (`src/fetch.rs`):**
- Non-public table completed: CGNAT `100.64/10`, documentation ranges
  (v4 TEST-NETs, `2001:db8::/32`), `192.0.0/24`, `198.18/15`, `0/8`,
  `240/4`, multicast, v6 discard `100::/64`, benchmarking `2001:2::/48`,
  Teredo `2001::/32`, site-local `fec0::/10`, broadcast. Embedded-v4
  re-checks for v4-mapped, 6to4, NAT64 (both prefixes), and
  v4-compatible forms.
- `inet_aton` host forms recognised (`127.1`, `2130706433`,
  `0x7f000001`, octal parts) — these previously sailed past the guard
  into the resolver.
- IPv6 zone ids (`[fe80::1%25eth0]`) classified by address part.
- **DNS pinning:** when the guard is on, each fetch gets a ureq agent
  whose resolver rejects any non-public resolved address — the rebinding
  TOCTOU between check and connect is closed (fail-closed; connection
  pooling is sacrificed on guarded fetches).

**Test:** `ssrf_ranges_and_aton_forms`.

### 2.2 Cookie jar: foreign-domain planting, no expiry, non-atomic writes — FIXED

Any host could set cookies for any `Domain`, cookies never expired,
the jar grew without bound, and writes were in-place (a concurrent
reader could observe a torn file).

**Fix (`src/fetch.rs`):** RFC 6265 handling — `Domain` must
domain-match the setter or the cookie is rejected; absent `Domain` =
host-only; `Max-Age<=0` deletes; expired cookies filtered at
load/store; 512-cookie cap (oldest evicted); replacement keyed by
host+name+path; values with tab/CR/LF refused. Jar and cache metadata
are written atomically (tmp + rename, `0600`).

**Test:** `cookie_domain_and_host_only_rules`.

### 2.3 `--max-tokens` was approximate in four distinct ways — FIXED

Char-based cutting overshot ~4× on CJK (chars ≠ tokens); the first
chunk was exempt from the budget entirely; `--query`/`--section`/
budget-full kinds ignored the limit; the markdown header, links
appendix, and truncation footer were uncounted.

**Fix (`src/main.rs`, `src/util.rs`):** per-character token-cost model
mirroring `est_tokens` (CJK +0.9, punct +0.1) drives
`truncate_to_tokens`/`window_start_for_tokens`. The budget now bounds
the returned **content** for every kind: the `content` field measured
on its JSON-escaped form, or the whole printed body (title/URL header
reserved) in md/text. The md `Refs:` appendix and `[truncated]` footer
are capped to the remaining budget. Semantics are documented
in the README changelog. `window_around` lost its O(n²) shrink loops
in favour of token-cost walks.

**Tests:** `budget_mode_cjk_and_escape_overshoot`,
`truncate_to_tokens_respects_budget` (+ end-to-end CLI smoke: CJK page
at budget 50 → content est. 48; md body at budget 40 → est. 39).

### 2.4 Cache keys were 32-bit — FIXED

Body/meta/robots/diff filenames used 32-bit FNV-1a: birthday collisions
become likely around ~65k URLs in a long-lived cache.

**Fix (`src/util.rs`):** keys are now FNV-1a‖FNV-1 (128-bit output).
Existing cache files are orphaned (one-time miss, by design — recorded
here so nobody "fixes" the sudden cache emptiness).

### 2.5 Percent-decoding used form rules for embedded URLs — FIXED

`pct_decode` maps `+` to space (correct for form queries), but the
DuckDuckGo `uddg=` unwrap used it too, corrupting target URLs
containing literal `+`.

**Fix:** `pct_decode_strict` (no `+` rule) for embedded URLs; the
serve query parser keeps form semantics where they belong.

**Test:** `pct_decode_strict_keeps_plus`.

### 2.6 Character-reference and legacy-charset corners — FIXED

- Numeric references to surrogates/NUL/>U+10FFFF or overflowing the
  scan window passed through literally or as bogus scalars; C1
  references (`&#128;`…) were not mapped through windows-1252.
  Now: invalid → U+FFFD, C1 via the windows-1252 table, longer
  numeric window. **Test:** `entities_numeric_edges`.
- SJIS/EUC-JP bytes `0x5C`/`0x7E` decoded to ¥/‾; per WHATWG they are
  the ASCII `\`/`~`. **Test:** `sjis_backslash_is_ascii`.

### 2.7 Stacked `Content-Encoding` and a cache-poisoning gate — FIXED

Decoding only looked for the substring `deflate`, and the cache gate
accepted any header *containing* `gzip` — so `Content-Encoding: gzip,
br` cached raw compressed bytes as the body (served later as if plain).

**Fix (`src/fetch.rs`):** tokens are parsed and decoded in reverse
application order (gzip/deflate, each output-capped); a lone gzip
layer already stripped by ureq is recognised by magic bytes; unknown
codings and truncated streams fail closed (bytes untouched, junk
heuristic judges) and are **never cached**.

**Tests:** `content_encoding_tokens_parse`,
`content_encoding_single_and_stacked_decode`,
`content_encoding_truncated_and_unknown_fail_closed`.

### 2.8 robots.txt cache never expired; unbounded cached read — FIXED

A cached robots.txt was honoured forever, and read without a size cap.

**Fix:** 24 h TTL by mtime; reads capped at 64 KiB (same bound as the
network fetch) through the charset layer.

### 2.9 CSS hidden-content detection evadable — FIXED

`display:none !important` evaded matching (exact value compare);
off-screen detection required `position:absolute/fixed` (bare
`left:-9999px` SR-only patterns passed); `translateY` unchecked;
`<style>` selectors handled only tag/.class/#id compounds, and
declarations were re-parsed for every node (O(nodes × rules)).

**Fix (`src/extract.rs`):** `!important` stripped before comparison;
`left`/`top` ≤ −1000px and large negative margins hide unconditionally;
`translate()` x **and** y checked. Selectors gained descendant/child
combinators, attribute presence/equality, and pseudo-class stripping,
matched against a parent map built once per extraction. Hiding rules
are pre-filtered at collect time (declarations parsed once), and
`choose_main` now treats style-hidden subtrees as blocked so it cannot
select a main that renders empty. `aria-hidden` matching is
trim/case-insensitive; `role` checks use the first token.

**Tests:** `hidden_important_and_offscreen_variants`,
`hidden_descendant_and_attr_selectors` (+ 11 pre-existing hidden tests).

### 2.10 Nested-only `<li>` dropped its nested list — FIXED

An `<li>` containing only a `<ul>` rendered nothing — the nested items
were lost before rendering.

**Fix:** nested lists render even when the item has no own lines.
**Test:** `nested_only_list_item_keeps_children`.

### 2.11 REPL read lines without any bound — FIXED

The REPL command loop and paste mode used unbounded `read_line`: one
giant line allocates fully before any length check runs (paste's
`--max-bytes` guard ran *after* allocation).

**Fix (`src/main.rs`):** `read_repl_line` caps each line at
`--max-bytes` (min 1 KiB), truncates over-cap lines, and drains the
remainder in bounded 8 KiB chunks so it is never buffered or executed
piecemeal. Over-cap paste lines report an error and are discarded
while consumption continues to the `.` terminator.

**Test:** `repl_line_reader_caps_and_drains`.

### 2.12 `serve` JSON body: first-substring key lookup — FIXED

`json_value_str` found `"key"` anywhere in the body, so a pattern
inside a string value or a nested object shadowed the real top-level
member (wrong `url`/`fills` selected).

**Fix:** top-level member scan respecting string escapes and nesting,
comparing decoded keys (first duplicate wins); non-object bodies keep
the legacy substring fallback.

**Test:** `serve_json_top_level_lookup_ignores_nested_and_strings`.

### 2.13 PDF: whole-stream copy for a 2-byte probe — FIXED (perf)

`extract_pdf` latin1-copied every decoded content stream (up to the
16 MiB inflate cap) into a `String` just to test for `BT`.

**Fix:** byte-level substring search (`src/pdf.rs`). Behaviour
identical (latin1 is a byte bijection).

### 2.14 Documentation drift — FIXED

README claimed Version 1.7.0, 46 tests, and bench figures from an
older build; binary size was stated inconsistently as 2.9 MB and
3.6 MB. Updated to 1.11.0 / 138 tests / measured figures, and added
an “Unreleased changes (Phase 2 hardening)” changelog entry.

## Known limitations (reviewed, deliberately unchanged)

- **PDF object resolution is first-definition-wins** (`object_index`,
  indirect `/Length`): incrementally updated files that redefine an
  object resolve to the stale copy. The parser is heuristic (keyword
  scans over raw bytes); switching to last-wins would let stream bytes
  containing fake `N G obj` headers shadow real objects. Bounded and
  fail-soft (stream skipped), accepted for now.
- **CSS hiding** still cannot see external stylesheets or JS-applied
  styles (fundamental to a non-rendering extractor; already documented
  in `src/extract.rs`).
- **TUI width** counts characters, not terminal columns — wide (CJK)
  glyphs misalign cosmetically. No functional impact.
- **Bing result anchoring**: the `ancestors()` h2 check in `search.rs`
  reduces to “inside the result block”; harmless because the h2 link
  is the block's first anchor in practice.
- **Embedded-state miner** (`json_string_values`) does not combine
  `\uXXXX` surrogate pairs; astral characters in flight payloads may
  drop. Low impact (heuristic rescue path only).
- **`find_ci_from`** remains a naive O(n·m) substring search; fine at
  page scale, noted for completeness.

## Commits

| Commit | Summary |
|--------|---------|
| `e3b9868` | SSRF ranges/aton/DNS-pinning, RFC 6265 cookies, token-accurate budgets, CSS-hide strengthening, robots TTL (squashed recovery of the first three Phase-2 batches after a sandbox reset) |
| `7d53b8f` | Stacked Content-Encoding chain + fail-closed caching; robots cache TTL/cap |
| `4c48481` | Capped REPL line reads; byte-level `BT` probe in PDF streams |
| `fa0496f` | `serve` top-level JSON member lookup |
| final | README corrections, this report, `Cargo.lock` restored to base |
