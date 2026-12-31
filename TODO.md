# TermAgent Improvement — TODO checklist

Branch: `arena/2c06bb8d-termagent` (started from v1.11.0, base 4b52fa6)

## Prerequisite fix (blocked cargo test)
- [x] Fix stack-overflow DoS on deep nesting (extract.rs render_list/render_list_item + collect_controls::visit depth guards). `deep_nesting_flattens` now passes.

## Stage 1: Critical security fixes
- [x] 1.1 Serve API must never read local files: reject fill values starting with `@` in every route (GET, POST form, JSON). CLI uploads keep working.
- [x] 1.2 Require a token in serve mode (generate random if not set). Compare case-sensitively. Reject unexpected Host headers and cross-site Origins. Allow form submission only by POST. (Case-sensitive *effect* restored in Phase 3 — see below.)
- [x] 1.3 Serve mode: block loopback, private, link-local, unique-local, unspecified addresses (incl. IPv4-mapped IPv6). Check IP actually used on every redirect (DNS rebinding). Explicit opt-in flag.
- [x] 1.4 Remove content hidden with opacity:0, font-size:0, off-screen positioning (inline styles + simple <style> rules). Keep opacity:0.5 etc. Document limitations.
- [x] Run all checks: cargo fmt --check, cargo check, cargo test, cargo clippy --all-targets --all-features -- -D warnings — all pass (fmt exit 0, check exit 0, clippy exit 0, 116 tests pass / 0 fail). Clippy `-D warnings` required fixing ~39 pre-existing lints across pdf.rs/search.rs/util.rs/tui.rs/main.rs/extract.rs/fetch.rs; rustfmt.toml + `#[rustfmt::skip]` on codecs.rs arrays make `cargo fmt --check` exit 0.

## Stage 2: Full audit — DONE (see PHASE2-REPORT.md)
- [x] SSRF range table + DNS pinning; RFC 6265 cookies + atomic writes; token-accurate --max-tokens; stacked Content-Encoding; robots TTL; CSS-hide strengthening; REPL input caps; serve JSON top-level lookup; PDF byte-level BT probe. 138 tests.

## Stage 3: Phase 3 audit (P0–P3) — DONE (see PHASE3-REPORT.md)
- [x] P0: serve token casing fix (name-only header lowercasing, constant-time compare); strict serve JSON parsing; cookie TSV hardening (Path/Domain); cache-meta CR/LF strip; SSRF table boundary tests.
- [x] P1: Content-Length/chunked/short-body rejection + reason phrases; remote param clamps; CAS+RAII connection slots; CSPRNG-or-refuse tokens; actual bound port; CSS clip/clip-path/text-indent/transparent/positive-offscreen + quoted-brace & unclosed-comment fixes; robots re-check on cross-origin redirect.
- [x] P2: PDF cumulative inflation cap (128 MiB); thread-free body reads; /crawl byte cap + deadline; MAX_HTTP_BODY rename; fill= escapes.
- [x] P3: removed committed ./termagent binary (+gitignore); modularized src/serve.rs, src/repl.rs, src/css.rs (separate commits, behavior-preserving); docs updated (PHASE3-REPORT.md, README, STAGE1 correction). 149 tests, clippy/fmt clean, release binary 3,548,560 bytes.

## Stage 4: Extraction quality
(todo)

## Stage 5: Networking, search and crawling
(todo)

## Stage 6: Token efficiency
(todo)

## Stage 7: Optional browser fallback
(todo)

## Stage 8: MCP server — DONE (see AUDIT-2026-12-30.md)
- [x] `termagent mcp`: stdio JSON-RPC 2.0 MCP server (init negotiation, tools/list, tools/call, resources, prompts); tools fetch/search/source/crawl/links/batch_fetch; args through serve's validation matrix; 10 tests. **Verified live over stdio; 180 tests total.**

## Stage 9: Testing and benchmarks
(todo)

## Stage 10: Documentation
(todo)
