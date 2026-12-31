# TermAgent 2.1.0 — Release Notes (prepared, not yet published)

**Status: release candidate on branch `arena/upgrade-audit` — not pushed, not tagged on the remote, not published.**
Cut from `main` @ `a85e4f2` (v2.0.0). Prepared 2026-12-30.

## Headline

- **`termagent mcp`** — first-class MCP server (stdio, JSON-RPC 2.0) so Claude Desktop, Cursor, Cline, Zed and other MCP clients can use TermAgent natively: 6 tools (`fetch`, `search`, `source`, `crawl`, `links`, `batch_fetch`), a `termagent://guide` resource, 2 prompts. Same validation/clamping matrix as the HTTP `serve` API (including the `@`-file fill refusal); `--block-private` opts into the resolver-pinned SSRF guard.
- **Build fixed on the documented minimum toolchain**: v2.0.0 as tagged does not compile on rustc 1.85.1 (`usize::is_multiple_of` is unstable there). Fixed; builds and 183 tests green.
- **Two real-world output-quality fixes** found by benchmarking and live testing:
  - `--no-links` no longer leaks icon-anchor URLs into prose (Rust docs pages shrink 78,789 → 66,420 cl100k tokens; Hacker News 4,993 → 1,157, now below trafilatura's 1,487 with structure kept).
  - Bing search titles are no longer glued with the site URL (`rust-lang.org` + `https://doc.rust-lang.org › …`) — `parse_bing` now prefers the `h2` title link over Bing's `a.tilk` site-icon anchor.

## Verification summary (all run in the audit sandbox, 2026-12-30)

| Check | Result |
|---|---|
| `cargo test --all` | **182 unit + 1 integration = 183 passed, 0 failed** (2.1 s) |
| `cargo check` | clean, 0 warnings |
| `cargo build --release` | OK — 3,824,192 bytes stripped (was 3,758,656 at 2.0.0; +66 KB for MCP) |
| Live fetch/parse/PDF/search/crawl/serve probes | all pass (see AUDIT-2026-12-30.md §2) |
| MCP live stdio session | initialize → tools/list → fetch(url) → fetch(html) → search → source → batch_fetch → parse-error path: all correct |
| `cargo fmt --check` / `cargo clippy -D warnings` | **not runnable in the audit sandbox** (components absent); CI (`.github/workflows/ci.yml`) still gates them on push |

## Benchmarks (real cl100k_base tokens, tiktoken; 9 live URLs)

See `BENCHMARKS-2026-12-30.md`. Highlights vs v2.0.0 baseline of the same session:
- Wikipedia "Rust": MIN 39,130 → **`--no-links` 23,323** tok (raw 354,181; trafilatura 20,288).
- news.ycombinator.com: MIN 4,939 → `--no-links` **1,157** (trafilatura 1,487) — TermAgent now below trafilatura while keeping structure.
- `doc.rust-lang.org std::vec::Vec`: `--no-links` 78,789 → **66,420**.
- Outline recon stays 40–530 tok on ordinary pages (1–3% of raw).

## Upgrade / breaking changes

- None to the CLI or JSON schema (schema stays 1, `--version` now reports 2.1.0).
- `ExtractOpts` (internal API) gains a `no_links` field; no public API.
- New flag: `--block-private` (only meaningful for `mcp`).

## Release checklist before publishing

1. [ ] Push `arena/upgrade-audit` and open PR into `main` (requires owner authorization — not done).
2. [ ] CI: `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --release --locked`, `sh tests/install.sh` (must pass on GitHub runners — not verifiable in this sandbox).
3. [ ] Merge, then tag `v2.1.0`; `.github/workflows/release.yml` builds Linux glibc, Linux musl, macOS arm64 + `SHA256SUMS`.
4. [ ] Verify `install.sh` against the new release.
   Optionally: bump `Cargo.toml` version to 2.1.0 **in the merge commit** so `--version` and tags agree.
