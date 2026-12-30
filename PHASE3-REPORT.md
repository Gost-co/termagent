# TermAgent — Phase 3: Serve HTTP strictness, fetch hardening, resource bounds

**Branch:** `arena/2c06bb8d-termagent` (from v1.11.0, base 4b52fa6)
**Date:** 2026-12-30
**Status:** ✅ All P0–P3 items fixed, build-verified, all checks green.

## Check results

| Check | Command | Result |
|-------|---------|--------|
| Format | `cargo fmt --check` | **exit 0** |
| Compile | `cargo check` | **exit 0** |
| Lint | `cargo clippy --all-targets --all-features --offline -- -D warnings` | **exit 0** |
| Tests | `cargo test --offline` | **149 passed, 0 failed** |
| Release build | `cargo build --release --offline` | **exit 0** (3,548,560 bytes) |
| Bench | `termagent bench examples/testpage.html /tmp/bigpage.html` | testpage 582→190 tok (67%), 0.146 ms; 226 KB synthetic page 59,058→4,620 tok (92%), 2.838 ms |

Tests were run in an offline sandbox against a vendored copy of the
dependency graph (crates.io unreachable); `Cargo.toml` is unchanged and
`Cargo.lock` is restored to the base-commit version in the final commit,
so a normal online build resolves identically. Bench figures are unchanged
from Phase 2, confirming the modularization (items 15) was
behavior-preserving.

## Findings

### 3.1 Serve token comparison was case-insensitive in practice — FIXED (P0-1)

The Stage 1.2 design compared serve tokens case-sensitively, but the
request-header parser lowercased each **entire header line** (`h.trim()
.to_ascii_lowercase()`) before extracting values. A token configured as
`AbC` therefore also accepted `abc` — the case-sensitive compare compared
already-lowercased strings. Headers are now split on the first `:` with
only the header **name** lowercased; values keep their casing (host names
are case-normalized at their comparison sites, as DNS requires). The
`Bearer` scheme stays case-insensitive (RFC 7235), and the value compare
is constant-time (`ct_eq`). Covered by unit tests and live-socket tests
(mixed-case header names and values, both auth headers).

### 3.2 Serve HTTP robustness: lengths, chunking, short bodies, params — FIXED (P0-2, P1-7)

- **Reason phrases**: `http_response` now sends `403 Forbidden`,
  `411 Length Required`, and `501 Not Implemented` instead of labelling
  every unknown code `200 OK`.
- **Content-Length**: unparsable or conflicting duplicate values are a
  400; identical duplicates are accepted (the old parser silently took
  the last value, `unwrap_or(0)` on garbage).
- **Chunked bodies** are rejected with 501 instead of being silently
  dropped (the request was previously processed with an empty body).
- **Short bodies**: a body read that hits EOF/error before
  `Content-Length` bytes now answers 400 instead of processing a
  zero-padded buffer as if complete.
- **Remote parameter clamps** (serve mode only): `timeout` ≤ 300 s,
  `max_bytes` ≤ 32 MiB, `chunk_size` ≤ 100,000, so one client cannot pin
  a worker or force unbounded allocation. Operator CLI values unchanged.
- `0.0.0.0` removed from the loopback-host alias set (it is a bind
  address, not a peer name); the startup line now prints the **actual**
  bound address from `listener.local_addr()`, so `--port 0` works with
  Host validation against the real port; the token is generated (or
  refused) **before** binding/announcing.
- **Connection cap** uses an explicit CAS reservation loop plus an RAII
  guard (`ConnGuard`) — a panicking worker can no longer leak its slot.
- **Token generation** is OS-CSPRNG-only (`/dev/urandom`): when
  unavailable, serve refuses to start rather than falling back to a
  predictable time/pid-derived token. Supply `--serve-token` on
  platforms without it.
- `MAXHTTP_BODY` renamed to `MAX_HTTP_BODY`.

### 3.3 Serve JSON bodies are now strictly parsed — FIXED (P0-3)

POST JSON bodies were mined with a hand-rolled top-level-member scanner
(Phase 2) which still had a legacy substring fallback for non-object
bodies and tolerated malformed input. Extraction now uses the strict
parser (`extract::parse_json_strict`, sharing the JSON-LD `JVal`):
invalid JSON, trailing garbage, repeated/trailing commas, and non-object
top levels are a **400**; fields are merged by parsed key, so a `"url"`
forged inside a string value or nested object cannot shadow the real
parameter. The old substring helpers were deleted. Regression tests:
strict-reject table, forged-key immunity (unit + live socket), and the
historical acceptance matrix (numbers-or-numeric-strings, booleans,
nested `fills` object) preserved.

### 3.4 SSRF ranges and DNS pinning — VERIFIED complete (P0-4)

The Phase 2 implementation already covered every range named in the
audit (`100.64/10`, `192.0.0/24`, `192.0.2/24`, `198.18/15`, `224/4`,
`240/4`, NAT64 `64:ff9b::/96`, 6to4 `2002::/16`, documentation
`2001:db8::/32`, plus Teredo/discard/benchmarking/site-local and
embedded-v4 rechecks) and pinned validated addresses through the ureq
resolver, robots fetching included. This phase adds an explicit
boundary-table test (every required range blocked at representative
addresses; CGNAT-adjacent public addresses still allowed) to lock the
coverage in.

### 3.5 Cookie jar TSV injection via Path/Domain — FIXED (P0-5)

`name`/`value` were control-checked, but the `Path=` and `Domain=`
attributes were not: a crafted `Path` containing a tab/newline would be
written verbatim into the tab-separated jar, forging rows. Any control
character in value/path/domain now drops the offending attribute (path →
default `/`) and a tainted **value** refuses the cookie whole. Phase 2
already provided host-only vs domain cookies with case-insensitive host
matching and atomic `0600` tmp+rename writes; tests now cover injection
attempts and mixed-case hosts end to end.

### 3.6 Cache-meta line forgery via CR/LF — FIXED (P0-6)

`write_meta` interpolated server-controlled values (ETag,
Last-Modified, Content-Type, final URL) into a line-based format
unsanitised: a hostile ETag containing `\n` could forge extra meta
fields. All values now pass through `meta_send_safe` (CR/LF stripped);
the one-value-per-line invariant is enforced at write time. Atomic
tmp+rename writes were already in place from Phase 2.

### 3.7 CSS hidden-content gaps — FIXED (P1-8)

- An unterminated `/*` comment sent `parse_style_rules` into an infinite
  loop (inner break re-entered the skip loop); it now returns the rules
  parsed so far.
- New hide signals: `clip: rect(0,0,0,0)`, `clip-path: inset(100%)`
  (and `inset(50%)`), `text-indent ≤ -1000px`, `color: transparent`,
  and huge **positive** off-screen offsets (`left/top/margin/translate`
  ≥ 10000px), complementing the negative-offset rules.
- Braces inside quoted strings (`content:"}"`, `[attr="{"]`) no longer
  terminate blocks early — the scanner is string-aware.
- `display:none !important`, uppercase tag selectors (`DIV {…}`), and
  the pre-filtering of hiding rules (collect once, match per node) were
  already handled/tested; regression tests added for all new cases.

### 3.8 robots.txt, redirects, and body forwarding — FIXED (P1-9)

- **Cross-origin redirect robots re-check**: only the first hop's origin
  was checked against robots.txt; a redirect to a different origin now
  re-checks `robots_allows` for the new origin (24 h TTL cache from
  Phase 2 applies). Same-origin hops are not re-checked (no extra
  fetch).
- **307/308 cross-origin POST bodies** are still forwarded: this is the
  HTTP-correct behaviour (307/308 promise method/body preservation) and
  the request body here is a form submission the operator explicitly
  triggered; the redirect target was already validated for scheme and
  SSRF. Documented rather than changed — see Known limitations.
- Removed an unnecessary `buf.clone()` in `FetchResult` construction.

### 3.9 PDF cumulative inflation cap — FIXED (P2-10)

Per-stream caps existed (16 MiB flate, 32 MiB run-length, 64 MiB LZW),
but a many-stream document could inflate far beyond its on-disk size in
aggregate. All decoders now charge against one document-wide budget
(`MAX_CUMULATIVE_INFLATED`, 128 MiB) threaded through object-stream
expansion, font CMaps, and content streams; exhaustion fails that stream
honestly (treated like an undecodable stream), never silently truncates.

### 3.10 Body-read deadline threads — FIXED (P2-11)

`read_until` spawned one OS thread per body read, reporting over a
channel; on timeout the thread stayed blocked in `read` until the socket
timeout fired, so a slow-loris peer could accumulate stranded threads
under serve/crawl. Reads are now synchronous (`try_read`): the ureq
stream already carries the agent read timeout (≤ `timeout_secs`), which
bounds any single blocking read, and the deadline is a backstop checked
between reads. No thread is ever spawned for body I/O.

### 3.11 Serve `/crawl` buffering bound — FIXED (P2-12)

`/crawl` buffered the entire NDJSON stream in memory with no time bound.
Serve mode now caps buffered output at 4 MiB (further lines stop the
crawl; a `{"error":"crawl output truncated …"}` marker line is appended)
and passes a 120 s overall deadline into `crawl_core` (checked between
levels; a timeout marker is appended). The CLI crawl streams to stdout
and is unchanged.

### 3.12 `fill=` escaping — FIXED (P2-13)

`fill=C1:val1,C2:val2` splits on commas/colons with no way to express a
literal separator in a value. Backslash escapes are now honoured
(`\,`, `\:`, `\\`) in both the pair split and the ref/value split,
everything else kept literal. `MAXHTTP_BODY` → `MAX_HTTP_BODY` (see 3.2).

### 3.13 Repository hygiene and modularization — DONE (P3-14, P3-15)

- The committed dynamic binary `./termagent` (glibc-linked, stale) was
  removed from the repo root and `/termagent` added to `.gitignore`.
- Behavior-preserving modularization in three separate commits:
  serve HTTP API → `src/serve.rs`, REPL → `src/repl.rs`, CSS
  hidden-content detection → `src/css.rs`. `src/main.rs` keeps CLI
  dispatch and the fetch/render pipeline; cross-module items are
  `pub(crate)`. The full test suite and bench figures are unchanged
  across the moves (149 tests, same token savings), which is the
  equivalence evidence.

### 3.14 Documentation drift — FIXED (P3-16)

- `STAGE1-REPORT.md` §1.2 now carries a Phase 3 correction: the
  case-sensitive token comparison described there was undermined by
  whole-line header lowercasing until §3.1 fixed it.
- `TODO.md` updated (Stage 2/3 checklists completed, branch header).
- `README.md`: binary size and test counts updated, Phase 3 changelog
  added, serve-token generation described accurately.
- This report records the exact verification outputs.

## Known limitations (reviewed, deliberately unchanged)

- **307/308 cross-origin POST forwarding** (§3.8): preserved per HTTP
  semantics; form bodies in this tool are operator-built submissions,
  and scheme/SSRF re-validation applies to every hop.
- **Crawl deadline granularity** (§3.11): the 120 s deadline is checked
  between crawl levels, so a single level of slow fetches can overrun it
  by at most one level's duration (each fetch itself is bounded by
  `--timeout`, clamped to 300 s in serve mode).
- **`try_read` deadline** (§3.10): the wall-clock deadline is checked
  between socket reads; a single in-flight read is bounded by the agent
  socket timeout instead. No threads are stranded either way.
- **JSON number leniency**: the shared `JVal` parser accepts some
  non-standard number spellings (`+1`, `.5`) inherited from JSON-LD
  mining. For serve params these fail downstream numeric parsing just
  like any other invalid value (400 from `params_from_query`); tightening
  the shared parser would risk JSON-LD extraction regressions.
- **Token compare timing**: `ct_eq` is constant-time per byte for equal
  lengths; the length difference itself is folded into the accumulator
  (serve tokens are fixed-length hex in practice).
- Carried over from Phase 2: PDF first-definition-wins object resolution,
  CSS-hide blind to external/JS styles, TUI char-width cosmetic issue,
  redundant `ancestors()` h2 check in search, naive `find_ci_from`.

## Commits

| Commit | What |
|--------|------|
| `5d02f9c` | Batch A–C: robots re-check, cookie TSV hardening, meta CR/LF strip, thread-free reads, CSS hide additions, PDF cumulative cap |
| `79be919` | Batch D: serve token casing + constant-time compare, strict JSON, Content-Length/chunked/short-body rejection, clamps, crawl cap/deadline, CSPRNG-or-refuse token, CAS+RAII connections, bound port |
| `41e2bc5` | Remove committed `./termagent` binary; gitignore `/termagent` |
| `3b45d37` | Modularize (1/3): `src/serve.rs` |
| `51d7d8a` | Modularize (2/3): `src/repl.rs` |
| `416152b` | Modularize (3/3): `src/css.rs` |
| (final) | Docs: PHASE3-REPORT, README/TODO/STAGE1 updates; `Cargo.lock` restored to base |
