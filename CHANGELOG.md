# Changelog

All notable changes to TermAgent. Versions follow [SemVer](https://semver.org/).
GitHub Releases are cut from `v*` tags by `.github/workflows/release.yml`.

## [2.1.0] — unreleased (merged to main; tag not yet cut)

> Note on version lineage: the published GitHub release is **v2.00.0**
> (main @ a85e4f2). The next release will be **v2.1.0** — do not confuse
> the three-part `2.00.0` tag with the two-part `2.0.0` metadata stamped
> on that release's binary; the 2.1.0 bump makes `--version`, Cargo.toml
> and the tag agree again.

Independent audit & upgrade pass. See `AUDIT-2026-12-30.md` and
`BENCHMARKS-2026-12-30.md` for evidence, numbers, and limitations.

### Added
- **MCP server** — `termagent mcp`: stdio JSON-RPC 2.0 Model Context
  Protocol server (protocol versions 2025-06-18 / 2025-03-26 /
  2024-11-05, auto-negotiated). Tools: `fetch` (URL or pasted `html`;
  full option matrix), `search` (`open=N`), `source`, `crawl`, `links`,
  `batch_fetch` (≤10 URLs, parallel). Resources: `termagent://guide`.
  Prompts: `research`, `summarize_url`. `--block-private` enables the
  serve SSRF guard. 10 unit tests + live stdio verification.
- `bench_compare.py` — repeatable competitive benchmark against
  trafilatura using real cl100k_base token counts (tiktoken). Fixed URL
  corpus, cached raw HTML (`--reuse-raw`), `--variance N` timed samples
  (median + range), dated JSON output (`--out`).
- `AUDIT-2026-12-30.md`, `BENCHMARKS-2026-12-30.md`.

### Fixed
- **Build on the documented minimum toolchain (rustc 1.85):** `src/pdf.rs`
  used the unstable `usize::is_multiple_of` (E0658 on 1.85.1); replaced
  with modulo checks. The repo as tagged v2.0.0 did not compile there.
- **`--no-links` leaked icon-anchor URLs into prose** (e.g. the same
  `play.rust-lang.org` URL 200+ times on docs.rs-style pages). The
  extractor now drops URLs and link refs for anchors without text and
  skips the link table entirely in pure-text mode. Measured (cl100k):
  Rust `std::vec::Vec` docs 78,789 → 66,420 tokens; Hacker News 4,993
  → 1,157 (below trafilatura's 1,487).
- **Bing SERP titles glued with the site URL** (`rust-lang.org` +
  `https://doc.rust-lang.org › …`): `parse_bing` preferred the first
  unwrappable anchor, which modern Bing markup makes the `a.tilk`
  site-icon link. Now `h2` title anchors win and `tilk` is skipped.
  Regression tests included.
- **Hidden-text filter bypasses (14 confirmed leaks on 2.1.0-rc):**
  `height:0;overflow:hidden` / `max-height:0;overflow:hidden` boxes,
  `transform:scale(0)` (incl. `scale3d`), standalone `translate:` values,
  `filter:opacity(0)`, `color:rgba(…,0)` / `hsla(…,0%,0)` / `#00000000`,
  `clip:rect(0px,0px,0px,0px)` with units, `visibility:collapse`, and
  `clip-path:circle(0)`. All now stripped; visible look-alikes
  (`height:0` without clipping, `height:50%`, `opacity:0.5`,
  `scale(0.5)`, `circle(40%)`) are kept. Regression tests included.

### Changed
- `termagent help` / short help document `termagent mcp`.
- README: MCP section rewritten as a tool/argument table with accurate
  defaults and limits; `termagent mcp` listed in the command reference.

### Tests
- 189 unit + 1 integration test, all green (was 169 at v2.0.0; +5 css
  filter unit tests, +2 extraction tests).
- New: 10 MCP tests, 2 Bing-parsing regressions, 1 `--no-links` regression.

### Known limitations (unchanged)
- No JavaScript execution; client-only rendered content is out of scope
  by design. `cargo fmt`/`clippy` gates run in CI only (not runnable in
  the audit sandbox).

## [2.0.0] — 2026-12-30

- Version bump to 2.0.0 (Cargo.toml, USER_AGENT, `--version`).
- Prior hardening phases (see STAGE1-REPORT.md, PHASE2-REPORT.md,
  PHASE3-REPORT.md): serve-mode auth/SSRF/strict-HTTP, cookie handling,
  CSS-based hidden-content stripping, PDF deflate caps, token-accurate
  budgets, and 149 tests at that point.

## [1.11.0] — earlier

- See README "v1.11.0 changes" and git history.
