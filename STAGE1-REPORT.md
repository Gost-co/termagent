# TermAgent — Stage 1: Critical Security Fixes

**Branch:** `security-fixes-stage1` (from v1.11.0, HEAD 48b76b5)
**Date:** 2026-12-29
**Status:** ✅ All findings fixed, build-verified, all checks green.

## Check results

| Check | Command | Result |
|-------|---------|--------|
| Format | `cargo fmt --check` | **exit 0** |
| Compile | `cargo check` | **exit 0** |
| Lint | `cargo clippy --all-targets --all-features -- -D warnings` | **exit 0** |
| Tests | `cargo test` | **116 passed, 0 failed** |

## Findings

### 1.1 Local-file read via `@<path>` fill values — FIXED

The serve API accepted a fill value of `@/etc/passwd` (or any local path) and
uploaded/read that file into a form submission. A remote caller could therefore
use the serve endpoint to exfiltrate local files.

**Fix (`src/main.rs`, `params_from_query`):** Any fill value whose text starts
with `@` is rejected with a 400 on every serve route — GET query, POST form
body, and JSON body (`fill__<ref>` pairs). The CLI `--fill C1=@/path` upload
path is preserved (it is a local-user feature, not a remote one).

**Test:** `serve_fill_at_prefix_rejected`.

### 1.2 Serve-mode hardening (token / Host / Origin / POST-only submit) — FIXED

The serve HTTP server accepted unauthenticated requests, did not validate the
Host header, did not validate the Origin header (allowing cross-site requests),
and allowed form submission via GET.

**Fix (`src/main.rs`):**
- **Token (always required):** `run_serve` generates a 64-hex-char token if the
  user did not pass `--serve-token`. `serve_token_ok` compares case-sensitively;
  the `Bearer` scheme keyword is matched case-insensitively.
  > **Phase 3 correction (2026-12-30):** the case-sensitive comparison above
  > was undermined in practice — the header parser lowercased entire header
  > lines, values included, so wrong-case tokens were silently accepted.
  > Fixed in Phase 3: only header names are lowercased, values keep their
  > casing, and the comparison is constant-time (`src/serve.rs`). See
  > PHASE3-REPORT.md §3.1. Token generation is also now CSPRNG-or-refuse
  > (no predictable time/pid fallback).
- **Host header:** `host_header_ok` validates the Host header matches the
  bound address/port; rejects with **400** otherwise.
- **Origin header:** `origin_ok` rejects cross-site Origins with **403**
  (serve is HTTP-only, so the scheme must be `http`; absent Origin is allowed
  for same-machine agents).
- **POST-only form submission:** A GET `/fetch?submit=C#` is rejected with
  **405** (`{"error":"submit requires POST"}`) — form submission is
  state-changing (it POSTs data to a remote site) and must never be triggered
  by a GET.

**Tests:** `serve_token_check` (existing, extended), plus the Stage-1.1/1.2
module.

### 1.3 SSRF: non-public address blocking — FIXED

`fetch.rs` could be directed at loopback, private, link-local, or other
non-public IPs (cloud metadata endpoints, localhost services) via the `url`
parameter, both at fetch start and on every redirect hop (DNS-rebinding).

**Fix (`src/fetch.rs`):**
- `FetchOpts.block_non_public` (default **false** for the CLI; enabled by
  `run_serve` unless `--serve-allow-private`).
- `ip_is_non_public` / `host_is_non_public` classify:
  - IPv4 loopback `127.0.0.0/8`, private `10/8`, `172.16/12`, `192.168/16`,
    link-local `169.254.0.0/16`, unspecified `0.0.0.0`
  - IPv6 loopback `::1`, unique-local `fc00::/7`, link-local `fe80::/10`,
    unspecified `::`
  - IPv4-mapped IPv6 (`::ffff:a.b.c.d`) whose v4 is blocked above
  - IPv4 multicast/broadcast and IPv6 multicast/special ranges are left
    alone (not SSRF targets; blocking risks false positives).
- Checked at **fetch start** and on **every redirect hop**.
- Opt-out flag: `--serve-allow-private` (alias `--serve-allow-linklocal`).

**Tests:** `non_public_hosts_detected`, `ip_non_public_classification`.

### 1.4 Hidden-content hiding (opacity:0, font-size:0, off-screen) — FIXED

Pages could hide text/links with inline `style="opacity:0"`,
`style="font-size:0"`, or off-screen positioning, causing the extractor to
emit hidden content that a downstream reader would never see (or that leaks
content the page author intended to be invisible).

**Fix (`src/extract.rs`):**
- `declarations_hide` inspects an element's inline `style` and returns true if
  `opacity:0`, `font-size:0`, `font-size:0px`, or off-screen positioning
  (`position:absolute`/`fixed` with negative/out-of-range `left`/`top`,
  `transform: translate(...)` off-screen). `opacity:0.5` etc. are **not**
  hidden.
- `<style>` block rules: `collect_style_rules` parses `selector { … }` rules;
  `selector_matches` checks a rule against the target element;
  `style_rule_hidden` applies the hiding declarations from the first matching
  rule. Rules are read from `#text` child nodes.
- `Renderer.skip()` consults `style_rule_hidden`; `extract` populates
  `Renderer.style_rules` via `collect_style_rules(doc)`.

**Documented limitations (not detected):**
- External stylesheets (`<link rel=stylesheet>`)
- JavaScript-applied styles
- `<meta http-equiv="refresh">` redirect hiding
- SVG / canvas content
- Complex descendant / pseudo-class selectors

**Tests:** Stage-1.4 tests in `extract.rs` `integration_tests`.

### Bonus: Stack-overflow DoS on deep nesting — FIXED (prerequisite)

`render_list` and `collect_controls::visit` recursed on deeply nested HTML,
crashing the process with a stack overflow (the pre-existing
`deep_nesting_flattens` test failed with SIGABRT). Both now carry depth guards
capped at **200**, and the test passes.

## Files changed

| File | Change |
|------|--------|
| `src/main.rs` | Token gen/check, Host+Origin validation, POST-only submit, `@`-fill rejection, clippy fixes |
| `src/fetch.rs` | `block_non_public`, `ip_is_non_public`/`host_is_non_public`, start+redirect checks, doc lint fix |
| `src/extract.rs` | CSS-hide detection (inline + `<style>`), depth guards, clippy fixes |
| `src/{codecs,html,pdf,search,tui,util}.rs` | Formatted + clippy fixes (codecs.rs arrays via `#[rustfmt::skip]`) |
| `rustfmt.toml` | `max_width=100`, `reorder_imports=false`, `reorder_modules=false` |
| `README.md` | Serve help text + serve-security paragraph |
| `TODO.md` | Stage-1 items checked |
| `STAGE1-REPORT.md` | This report |

## How to run the checks

```sh
cd /home/user/termagent
export PATH="$HOME/.cargo/bin:$PATH"
export XDG_CONFIG_HOME=/tmp/xdg-cfg   # /home/user/.config is a root-owned file
cargo fmt --check
cargo check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```
