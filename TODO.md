# TermAgent Improvement — TODO checklist

Branch: `security-fixes-stage1` (started from v1.11.0, HEAD 48b76b5)

## Prerequisite fix (blocked cargo test)
- [x] Fix stack-overflow DoS on deep nesting (extract.rs render_list/render_list_item + collect_controls::visit depth guards). `deep_nesting_flattens` now passes.

## Stage 1: Critical security fixes
- [x] 1.1 Serve API must never read local files: reject fill values starting with `@` in every route (GET, POST form, JSON). CLI uploads keep working.
- [x] 1.2 Require a token in serve mode (generate random if not set). Compare case-sensitively. Reject unexpected Host headers and cross-site Origins. Allow form submission only by POST.
- [x] 1.3 Serve mode: block loopback, private, link-local, unique-local, unspecified addresses (incl. IPv4-mapped IPv6). Check IP actually used on every redirect (DNS rebinding). Explicit opt-in flag.
- [x] 1.4 Remove content hidden with opacity:0, font-size:0, off-screen positioning (inline styles + simple <style> rules). Keep opacity:0.5 etc. Document limitations.
- [x] Run all checks: cargo fmt --check, cargo check, cargo test, cargo clippy --all-targets --all-features -- -D warnings — all pass (fmt exit 0, check exit 0, clippy exit 0, 116 tests pass / 0 fail). Clippy `-D warnings` required fixing ~39 pre-existing lints across pdf.rs/search.rs/util.rs/tui.rs/main.rs/extract.rs/fetch.rs; rustfmt.toml + `#[rustfmt::skip]` on codecs.rs arrays make `cargo fmt --check` exit 0.

## Stage 2: Full audit
(todo)

## Stage 3: Cleanup
(todo)

## Stage 4: Extraction quality
(todo)

## Stage 5: Networking, search and crawling
(todo)

## Stage 6: Token efficiency
(todo)

## Stage 7: Optional browser fallback
(todo)

## Stage 8: MCP server
(todo)

## Stage 9: Testing and benchmarks
(todo)

## Stage 10: Documentation
(todo)
