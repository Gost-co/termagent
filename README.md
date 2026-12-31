# TermAgent — lightweight browser for AI agents

**[🌐 Landing page → gost-co.github.io/termagent](https://gost-co.github.io/termagent/)** · **[⬇ Download v2.1.0](https://github.com/Gost-co/termagent/releases/latest)**

**TermAgent is a lightweight browser for AI agents and LLM agents** — a
terminal browser, web scraper, search engine and MCP server in a single
3.6 MB Rust binary. It is a fast, lightweight alternative to headless
Chrome, Playwright and Selenium for AI agent web access: **no Chromium,
no JavaScript engine, no browser automation stack** — just token-efficient
markdown/JSON extraction for LLM agents (Claude, GPT, Cursor, Cline, …).

> **Keywords:** lightweight browser for AI agents · browser for AI agents ·
> browser for LLM agents · AI agent browser · terminal browser · CLI browser
> for AI agents · headless browser alternative · agent tools · MCP server ·
> web scraper for LLMs · token-efficient web extraction

## What it does

TermAgent `fetch`es a URL, parses the HTML with **its own parser written for
this project**, strips everything an agent does not need (scripts, styles,
navbars, footers, forms-as-prose, hidden widgets), and returns the meaningful
content as compact markdown or structured JSON — in token-budgeted chunks,
with stable link/control reference IDs, page diffs, and a measured
`saved_pct` token saving on every response.

For agents it is a deterministic JSON tool (token budgets, `--section` /
`--tables-only` slicing, single-line `--compact` JSON, diffs, stable refs);
for humans the same binary has a full-screen terminal UI (`termagent view`).
A bounded-parallel crawler and a threaded local HTTP API are built in.
On top sits a **sourcing pipeline** for agents: the *sourcing agent* (`source`)
searches the web, opens the top hits **in parallel**, and returns query
excerpts under one total token budget — search engine and browser fused into
a single minimum-token call.
Pages can also be **pasted** (stdin / file / clipboard / API body) and
extracted through the same pipeline with no fetch at all.

There is **no Chromium, no WebKit, no Servo, no JavaScript engine, and no
headless-browser automation** anywhere in this project. The only borrowed
open-source component is [`ureq`](https://github.com/algesten/ureq) (+ its
rustls TLS stack) used purely as an HTTP/TLS *transport* — the modem, not the
browser. Everything browser-like is original code in `src/` (see layout below).
Images, fonts, CSS and scripts are never downloaded; that is most of why it is
fast.

> Binary name: `termagent` · Version: 2.1.0 · JSON schema: `1` · License: MIT

---

## Measured results (this repo, Dec 2026, sandbox VM)

| Target | Raw HTML est. tokens | Returned | Saving |
|---|---|---|---|
| `examples/testpage.html` | 582 | 190 | 67% |
| https://www.rust-lang.org | 4,614 | 756 | 83% |
| Wikipedia “Rust (programming language)” | 270,927 | 21,310 (full) / **377 tokens total** for `--outline-only` | 92% |

Local parse + extract of the test page: **~0.5 ms** (`termagent bench`). An
end-to-end live fetch of the 1.09 MB Wikipedia page took ~180 ms in the
build sandbox — network-bound; extraction itself is tens of ms and never
the bottleneck. The release binary is **3.6 MB** (3,595,760 bytes, stripped).

### Token cost measured with a real BPE tokenizer (cl100k_base, this sandbox)

| Target | Raw HTML | Trafilatura (plain text) | TermAgent readable JSON | TermAgent MIN (default piped) | MIN + `--no-links` | MIN recon (`--outline-only`) |
|---|---|---|---|---|---|---|
| Wikipedia “Rust” (1.09 MB) | 354,176 | 20,288 | 51,677 | 43,473 | **23,349** | **377** |
| https://www.rust-lang.org | 5,112 | 540 | 1,622* | **1,198** | — | **184** |
| https://example.com | 151 | 28 | 183* | **64** | — | — |
| `examples/testpage.html` | 633 | 164 | 640* | — | — | — |

\* Previous version's compact-readable response. Trafilatura is the strongest
free extractor but emits plain text with **no links and no structure** (that
link-stripping is its main saving), takes ~420 ms on the Wikipedia page, and
needs a ~120 MB Python install. TermAgent MIN+`--no-links` lands within 15%
of Trafilatura's token count while keeping headings/tables, and does the
extraction in tens of ms inside a 3.6 MB (3,595,760-byte) binary. With links enabled (MIN
default), link URLs are prefix-compressed (`lb`) and refs stay clickable.
Full rendering engines (Servo, Ladybird, Blink…) additionally cost 100 MB–GB
binaries and GBs of RAM to produce *pixels* an agent cannot read at all.

---

## Install / build

Prerequisites: a Rust toolchain (developed on rustc 1.85; dependency versions
in `Cargo.lock` are pinned to build on older-from-2024 toolchains).

```bash
git clone https://github.com/Gost-co/termagent.git
cd termagent
cargo build --release            # ~1–2 min first time (TLS stack), seconds after
cp target/release/termagent ~/bin/
```

Maximum speed on the machine that will run it:

```bash
RUSTFLAGS="-C target-cpu=native" cargo build --release
```

Prebuilt binaries are attached to [GitHub Releases](../../releases) cut
from version tags — no Rust toolchain needed: Linux x86-64 (glibc binary,
plus a **static musl** tarball the installer prefers), macOS arm64, and a
`SHA256SUMS` file covering every asset. CI also uploads a Linux binary
artifact on every push/PR. One-line install (verifies the checksum and
refuses installation if `SHA256SUMS` or the asset entry is missing):
`curl -fsSL https://raw.githubusercontent.com/Gost-co/termagent/main/install.sh | sh`
— or run `./install.sh` from a clone — installs into `~/.local/bin`.

No other runtime dependencies. JavaScript is never executed, so there is no
browser engine to install.

## Quickstart

```bash
# 0. Search first: the sourcing engine (~66 tokens per result, R1 = first hit)
termagent search rust programming --max-results 5
termagent search rust --open 1 --max-tokens 1500   # search + open hit 1 in ONE call

# 0b. Sourcing agent: search + parallel-open top hits + query excerpts, ONE budget
termagent source rust async traits --top 3 --max-tokens 2000

# 1. Recon: headings only (~100 tokens on most pages)
termagent fetch https://example.com --json --outline-only

# 2. Read within a token budget (auto when stdout is piped: JSON)
termagent fetch https://example.com --json --max-tokens 1500

# 3. Or page through a long article chunk by chunk (chunk size ~1000 tokens)
termagent fetch https://example.com --json --chunk 1
termagent fetch https://example.com --json --chunk 2

# 4. Jump straight to what matters
termagent fetch https://example.com --json --query "price"

# 4b. Slice instead of skimming: one section, tables only, single-line JSON
termagent fetch https://example.com --json --section "Benchmarks"
termagent fetch https://example.com --json --tables-only
termagent fetch https://example.com --json --compact --max-tokens 300

# 5. Re-check a page later: only changed lines are returned
termagent fetch https://example.com --json --diff

# 6. Human-readable markdown in a terminal (default when on a TTY)
termagent fetch https://example.com --md

# 6b. Humans: full-screen TUI (TTY only; piped => plain-markdown fallback)
termagent view https://example.com        # j/k scroll, Tab+Enter links, / search, ? help, q quit
termagent view ./local/page.html          # local files work too (--base URL fixes relative links)

# 7. Offline: parse a saved page / stdin
termagent parse page.html --json
termagent bench https://example.com page.html

# 8. Paste: extract HTML/markdown from stdin, a file, or the clipboard (no fetch)
curl -s https://example.com | termagent paste --json --max-tokens 1500
termagent paste --clipboard --json --compact
```

## Agent protocol (the important part)

TermAgent is designed so an agent never has to guess. Deterministic output,
versioned schema, stable IDs, explicit budgets:

* **Auto-format:** JSON when stdout is piped (agent), markdown when a TTY
  (human). Force with `--json` / `--md` / `--text`.
* **Recon first, read second:** `--outline-only` (headings),
  `--links-only` (link table), then `--max-tokens N`, `--chunk K`, or
  `--query STR` for the actual reading. Each mode ships only the link refs
  actually used by the returned text (`links_in_page` / `controls_in_page`
  give the full counts).
* **Every JSON response reports:** `est_tokens` (returned content, calibrated ≈BPE count),
  `full_est_tokens`, `raw_est_tokens`, `saved_pct`, `ms`, `from_cache`,
  `chunks`, `truncated`, `redirects`, `section_found`, `main` (why this subtree was chosen), `outline[]`,
  `links[]`, `controls[]`, `hints[]`, `content`.
* **Refs:** output markdown contains `[L12]` link refs resolved in `links[]`
  and control refs `C3` described in `controls[]`. URLs are not repeated
  inline (that alone saves many tokens on link-heavy pages).
* **Interact without a browser:**
  `--click L3` follows a link; `--fill C1=ada@example.com --submit C4`
  fills and submits a form (GET or POST, selects/checkboxes handled).
  Hidden-field values are never exposed (`value:"[hidden]"`) but are
  submitted normally; `--fill C3=false` unchecks a checkbox/radio. File inputs on multipart forms take `--fill C2=@path/to/file`.
* **Efficiency modes:** `--diff` returns only changed lines vs. the previous
  fetch (LCS diff, snapshot stored in the cache dir); repeated boilerplate
  lines are emitted at most twice.
* **Slice, don't skim:** `--section HEADING` returns only the section under a
  heading (`section_found:false` + the available headings when it misses);
  repeat `--section A --section B` to slice several headings from **one**
  fetch (min format `ss:[[names],foundCount]`);
  `--tables-only` returns only table lines; `--tables-json` returns them as
  typed JSON arrays (`[[[cell, …], …], …]`); `--structured-only` reduces the
  page to its embedded schema.org JSON-LD — typed records (FAQ q/a pairs,
  Article headline/author/body, Product offers/ratings, Event,
  BreadcrumbList) as compact JSON; `--compact` emits single-line JSON
  (fewest possible tokens).
* **Honest JS-shell signaling:** when extracted static text is thin
  (<400 chars) but the `<script>` footprint is heavy (inline bytes,
  external bundles, or an empty `#root`/`#app` mount) and no embedded data
  was rescued, a `possible JS-rendered page` hint fires — instead of
  silently returning nav-only text.
* **Real sessions:** `--jar NAME` selects a named cookie jar persisted
  across runs (CLI flag, REPL `jar`/`login`/`logout`/`save-session`, serve
  `jar=` param), unlocking authenticated multi-step flows without the
  REPL; cookies persist per host even under `--no-cache`.
* **Paste, don't fetch:** `termagent paste [--clipboard]` (or `fetch --stdin`)
  runs piped HTML/markdown through the identical pipeline — budgets, chunks,
  sections, compact JSON — with zero network. Via the API: `POST /fetch`
  with `Content-Type: text/html` and the source as the body. In the REPL,
  `paste` reads lines until a lone `.`.
* **Minimum-token wire format (default when piped):** `{"v":2,"f":…,"c":…}`
  — single-letter keys, documented defaults omitted, link URLs compressed
  against a shared `lb` prefix, tables as TSV; `--no-links` drops refs and
  the link table entirely; `--full-json` forces the readable schema.
* **Search, don't guess URLs:** `termagent search <words>` returns min-token
  results (`k:"e"`, ~66 tok/result); `--open N` chains search→fetch in one
  call carrying all fetch flags (`--max-tokens`, `--chunk`, …). `site:`
  operators work inside the query.
* **Source, don't chain calls:** `termagent source <words> --top 3
  --max-tokens 2000` runs the whole sourcing pipeline (search → parallel
  fetch → query excerpts) and returns one budget-capped answer (`k:"u"`).
* **Caching:** responses are cached with `ETag`/`Last-Modified` revalidation,
  robots.txt is respected (per-origin, cached), cookies persist per host.
  `--no-cache` disables; cache lives in `$XDG_CACHE_HOME/termagent` or
  `~/.cache/termagent` (override: `--cache-dir`, env `XDG_CACHE_HOME`).
* **Errors are data:** network/HTTP failures still produce one JSON object
  `{"schema":1,"error":"..."}` on stdout (exit code 1); HTTP error pages are
  returned as content with their real `status`.

### Interactive REPL

```bash
termagent repl https://example.com
```

Commands: `open <url>`, `text`, `md`, `json`, `outline`, `links`, `controls`,
`chunk <n>`, `find <q>`, `section <heading>`, `tables`, `view`, `click <L#>`,
`fill <C#> <value>`, `submit <C#>`, `back`, `forward`, `reload`, `parse <file>`,
`cache-clear`, `search <words> [--open N]`, `source <words> [--top N]`, `help`, `quit`.
Piped stdin works too (scripted agent sessions).

### Crawl a site map cheaply

```bash
termagent crawl https://example.com --depth 1 --max-pages 20 --query rust --filter '*rust*'
# JSONL, parallel, same-host by default; frontier prioritizes same-domain
# pages and --query hits in URL/anchor text; --filter GLOB (repeatable)
# restricts discovered URLs; every line carries outline headings
```

One compact JSON line per page: title, outline heads, link count, est. tokens.
Discovery walks **every** anchor in each document (nav/header included), so
hub pages are mapped properly; fetching uses bounded parallelism (8 pooled
workers, stable input order). Use `--any-host` to follow off-origin links.
Point it at a `sitemap.xml` and it walks the listed URLs instead. `--query X`
adds a per-page `matches` count to each JSONL line.

### Local HTTP API for agents

```bash
termagent serve --host 127.0.0.1 --port 8787
curl 'http://127.0.0.1:8787/fetch?url=https%3A%2F%2Fexample.com&format=json&max_tokens=1500'
curl http://127.0.0.1:8787/health
```

Routes: `GET /health`, `GET|POST /fetch?url=…&format=json|md|text&max_tokens=&chunk=&query=&section=&tables_only=&compact=&diff=&full=&links_only=&outline_only=&click=&submit=&fill=C1:value`. `GET /search?q=...&max=N&open=R#` runs the search pipeline (opens hit R# when
given); `GET /source?q=...&top=N&max_tokens=N` runs the full sourcing
pipeline under one token budget. `GET /crawl?url=…&depth=&max_pages=&query=&filter=GLOB&jar=` returns the crawl JSONL (same rules as the CLI; token auth applies). The server is threaded (one thread per connection). POST bodies may be form-encoded **or JSON**: `{"url":"…","max_tokens":1500,"fills":{"C1":"x"}}` or **pasted page HTML** (`Content-Type: text/html` body, query params still apply). **Keep the default localhost binding.** If you must expose it: `--serve-token <t>` requires `Authorization: Bearer <t>` (or `X-Termagent-Token: <t>`) on every request; if no token is supplied a random one is generated from the OS CSPRNG
(`/dev/urandom`) and printed to stderr; if no OS randomness is available the
server refuses to start rather than fall back to a predictable token. The token is compared **case-sensitively**. The server rejects requests with an unexpected `Host` header (Host-header injection / DNS-rebinding at the HTTP layer) and cross-site `Origin` headers. Serve mode refuses to fetch any host that resolves to a non-public address — loopback, private, link-local (cloud metadata, 169.254.0.0/16), unique-local IPv6 and unspecified — including IPv4-mapped IPv6, and re-checks on every redirect; `--serve-allow-private` opts back in. The serve API never reads local files: `@`-prefixed `fill` values (the CLI file-upload shorthand) are rejected on every route. Cookies live in the cache dir (the cookie file is `0600`) — still treat that directory as sensitive on shared machines.

### MCP server (Claude Desktop, Cursor, Cline, …)

`termagent mcp` speaks the Model Context Protocol over stdio (JSON-RPC 2.0,
newline-delimited; protocol versions `2025-06-18`, `2025-03-26`,
`2024-11-05`, auto-negotiated). Point any MCP client at it:

```json
{"mcpServers": {"termagent": {"command": "termagent", "args": ["mcp"]}}}
```

Tools (all output compact JSON; every URL argument passes the same
validation/clamping matrix as `serve`, and `@`-prefixed `fills` values for
local file uploads are refused):

| Tool | Arguments | Notes |
|---|---|---|
| `fetch` | `url` **or** `html` (pasted HTML/markdown), `max_tokens`, `section`, `query`, `chunk`, `chunk_size`, `outline_only`, `links_only`, `tables_only`, `no_links`, `format`, `compact`, `min`, `diff`, `no_cache`, `no_images`, `click`, `submit`, `fills`, `jar`, `base` | The workhorse. Call `outline_only` first (~100 tokens) then read one section. |
| `search` | `query` (required), `max` (1–20, default 8), `open` (1–20), `max_tokens`, `engine` (`ddg`/`bing`/`marginalia`) | `open=N` opens result R# in the same call. |
| `source` | `query` (required), `top` (1–5, default 3), `max_tokens` (total budget, default 2000) | Search + open top hits under one budget. |
| `crawl` | `url` (required), `depth` (0–5, default 1; `0` = seed only), `max_pages` (1–200, default 10), `query`, `filter` (glob), `max_tokens`, `outline_only`, `no_links` | One compact JSON line per page. |
| `links` | `url` **or** `html` | L# refs + anchor text only, no content. |
| `batch_fetch` | `urls` (1–10, required), `max_tokens`, `query`, `outline_only`, `no_links` | Parallel; budget is per URL. |

A `resources/read` of `termagent://guide` returns a short usage
cheat-sheet, and two `prompts` (`research`, `summarize_url`) are offered.
The server is user-launched, so the serve-mode SSRF guard is **off by
default**; pass `--block-private` to refuse non-public hosts (loopback,
private, link-local, …). Full flag details live in `termagent help`.

## Command reference

```
termagent fetch <url> [options]     the browser
termagent view <url|file.html>      full-screen TUI for humans (markdown fallback when piped)
termagent parse <file.html|->       same extraction, offline (--base URL for relative links)
termagent paste [file] [--clipboard]  extract pasted source from stdin/file/clipboard (no fetch)
termagent repl [url]                interactive session
termagent crawl <url> --depth N     parallel site map (JSONL)
termagent search <words> [--open N] web search, min-token results (one-call open)
termagent source <words> [--top N]  sourcing agent: parallel top hits + excerpts under one budget
termagent bench <url-or-file...>    ms + raw→content tokens + saved %
termagent serve [--host H --port P] local agent HTTP API
termagent cheatsheet                one-page learn card for agents
```

Fetch flags: `--json|--md|--text`, `--max-tokens N|--budget N`, `--chunk K`,
`--chunk-size T` (default 1000), `--query STR`, `--section HEADING`,
`--tables-only`, `--compact`, `--diff`, `--outline-only`,
`--links-only`, `--click L#`, `--fill C#=v` (repeatable), `--submit C#`,
`--full`, `--stdin|--clipboard`, `--min`, `--full-json`, `--no-links`, `--inline-links|--no-inline-links` (default: `[L#]` refs),
`--no-images`, `--no-cache`, `--ignore-robots`, `--timeout S` (20),
`--max-bytes N` (8 MiB), `--fail` (exit 1 on HTTP ≥400), `--cache-dir DIR`,
`--user-agent UA`, `-o/--output FILE`.
Search flags: `--engine auto|ddg|bing|marginalia`, `--page N` (best-effort),
`--max-results N`, `--open N`; source flag: `--top N`.

## Unreleased changes (Phase 2 hardening)

Security/correctness pass over the fetch, budget, extraction, serve, and
REPL paths (138 tests green at the time; 170 after the current audit — see below):

- **SSRF guard**: full non-public range table (CGNAT, documentation,
  benchmarking, Teredo, 6to4/NAT64/v4-mapped embedded-address checks,
  `inet_aton` numeric forms like `2130706433`/`0x7f000001`, IPv6 zone
  ids), and DNS pinning — with `--serve-allow-private` off (the default
  in `serve`), resolved addresses are validated inside the resolver, so
  a rebinding hostname cannot reach a private address.
- **Cookies**: RFC 6265 `Domain` validation (a host can no longer plant
  cookies for foreign domains), host-only vs domain cookies, `Max-Age`
  expiry/deletion, 512-cookie cap, atomic `0600` jar writes.
- **`--max-tokens` is now enforced token-accurately** for every content
  kind (was: a character cut overshooting ~4× on CJK, the first chunk
  exempt from the budget, and the budget silently ignored with
  `--query`/`--section`). Markdown/text headers, the links appendix,
  and the truncation footer count against the budget; JSON content is
  measured on its escaped form.
- **Stacked `Content-Encoding`** (`gzip, deflate`) decodes in reverse
  application order; unknown codings and truncated streams fail closed
  and are never cached. robots.txt cache entries expire after 24 h and
  reads are capped at 64 KiB.
- **Hidden-content detection**: `!important` no longer evades
  `display:none` matching; bare off-screen offsets and `translateY`
  count as hidden; `<style>` selectors now support descendant/child
  combinators, attribute selectors, and pseudo-class stripping (style
  rules are pre-filtered to hiding rules only).
- **`serve` JSON bodies** are read by top-level member lookup, so a
  `"key"` pattern inside a string value or nested object can no longer
  shadow the real parameter.
- **REPL input** is read with a hard byte cap (over-long lines are
  truncated and drained, never buffered whole or executed piecemeal).
- Cache keys are 128-bit (FNV-1a ‖ FNV-1): existing on-disk cache files
  are orphaned on upgrade (one-time miss, by design).

## Unreleased changes (Phase 3 audit)

Follow-up audit of the serve HTTP layer, fetch redirects, CSS hiding, and
resource bounds (170 tests green):

- **Serve token casing (security fix)**: request headers are split on the
  first `:` and only the header NAME is lowercased — token values keep
  their casing, so `AbC` and `abc` are different tokens again. (Whole-line
  lowercasing had silently accepted wrong-case tokens since Stage 1.2.)
  Token comparison is constant-time.
- **Serve request strictness**: conflicting/unparsable `Content-Length`
  → 400, chunked bodies → 501 (never silently dropped), short bodies →
  400, and JSON bodies are fully parsed — invalid JSON is a 400, and a
  `"url"` forged inside a string value or nested object can no longer
  shadow a real parameter. Remote `timeout`/`max_bytes`/`chunk_size` are
  clamped, and `/crawl` output is byte-capped (4 MiB) with a 120 s
  deadline. Proper reason phrases (403/411/501) are sent.
- **Fetch**: robots.txt is re-checked when a redirect crosses origins;
  cookie `Path=`/`Domain=` values with control characters are rejected
  (no TSV jar forgery); cache-meta values have CR/LF stripped; body
  reads no longer spawn a thread per fetch.
- **CSS hidden-content**: `clip: rect(0,0,0,0)`, `clip-path: inset(100%)`,
  `text-indent ≤ -1000px`, `color: transparent`, and huge positive
  off-screen offsets now hide; braces inside quoted strings and
  unterminated comments no longer corrupt rule parsing.
- **CSS hidden-content (2.1.0 hardening)**: `height`/`max-height`/`width`
  at zero with `overflow:hidden`/`clip`, `transform:scale(0)` and
  `scale3d` with a zero factor, the standalone `translate:` property,
  `filter:opacity(0)`, transparent colors written as `rgba(…,0)` /
  `hsla(…,0%,0)` / `#00000000`, `clip:rect(0px,0px,0px,0px)` with units,
  `visibility:collapse`, and `clip-path:circle(0)` now hide too. Zero
  boxes without clipping, percentage sizes, `opacity:0.5`, `scale(0.5)`
  and `circle(40%)` stay visible.
- **PDF**: a document-wide 128 MiB cumulative inflation budget bounds
  total decoded bytes across all streams (per-stream caps unchanged).
- Prebuilt binaries are not committed to the repository, and the code was
  modularized without behaviour change:
  `src/serve.rs`, `src/repl.rs`, `src/css.rs`.

## v1.11.0 changes

Four-loop debug/hardening pass (each loop: hunt → fix → test → resolve;
95 tests, ~2,000 fuzz cases, protocol/serve/REPL/form batteries clean):

- **Encrypted PDFs open** when the Standard handler (R2–R4) has an empty
  user password — the common owner-password case. RC4 and AES-128
  (AESV2) streams decrypt (MD5/RC4/AES written from spec in `pdf.rs`);
  real user passwords and R5/R6 are still reported as encrypted.
- **Deflate** Content-Encoding is inflated (zlib/raw, output-capped);
  `--timeout` is now a total fetch deadline (drip-feed proof, robots.txt
  included). Unknown-encoded/binary bodies are reported as such instead
  of feeding junk to the extractor.
- **Charset corners closed**: Big5 non-BMP extensions, JIS X 0212
  (EUC-JP + ISO-2022-JP), cp949 extension syllables (EUC-KR labels decode
  as windows-949, like browsers), and an ISO-2022-KR decoder.
- **SIGPIPE**: the process dies quietly on broken pipes instead of
  aborting inside `eprintln!` when stderr/stdout closes early
  (`| head`, closed descriptors under supervisors).

## v1.10.0 changes

Debug + robustness round (mutation fuzz, protocol-edge and hostile-input
batteries; 89 tests green, fuzz-clean):

- **Bug fixes**: table `rowspan` cells are carried into every spanned row
  (markdown and `--tables-json` stay rectangular); the HTTP cache path
  honors `--max-bytes` (a 304/cache hit previously returned the full
  body); `--max-tokens 0` emits an empty budgeted result instead of the
  first chunk.
- **PDF depth**: ASCII85Decode, RunLengthDecode and LZWDecode (incl.
  `/EarlyChange 0`, abbreviations, and chains like ASCII85→Flate) join
  FlateDecode; font dictionaries inside object streams (`/ObjStm`) are
  resolved, so modern compressed PDFs keep their ToUnicode mappings.
  Encrypted PDFs are detected and reported as encrypted.
- **Legacy encodings decoded natively** (`src/codecs.rs`): Shift_JIS,
  EUC-JP, ISO-2022-JP, EUC-KR (KS X 1001), GBK/GB2312, Big5,
  windows-1250…1258, KOI8-R. Precedence: BOM > HTTP header > `<meta>`;
  a valid-UTF-8 body wins over a legacy declaration (mislabel rescue).
  Rare corners (GB18030 four-byte, JIS X 0212, cp949-only syllables,
  Big5 non-BMP extensions, ISO-2022-KR) degrade to replacement chars.
- **Serve hardening**: request/header lines capped at 8 KiB (HTTP 400),
  at most 256 headers per request, at most 64 concurrent connections
  (503 beyond), and a startup warning when binding a non-localhost
  address without `--serve-token`.

## v1.7.0 changes

- **JS shells rescued**: pages whose visible text is thin but which embed
  their data (`__NEXT_DATA__`, ld+json, hydration payloads, `<noscript>`)
  are mined from scratch (`main_tag:"embedded-data"`) instead of returning
  near-empty content. No JavaScript is executed.
- **Second search engine**: Bing (`--engine bing`; `auto` chains DuckDuckGo
  HTML → DDG lite → Bing) with `--page N` pagination (best-effort: engines
  may ignore offsets for stateless clients). Bing `ck/a` redirect URLs are
  unwrapped from scratch.
- **Multi-engine fallback**: `auto` now ends with Marginalia (independent
  index, `--engine marginalia`) and falls through on transport errors too,
  not just HTTP/empty results; the final error names each engine's outcome
  (e.g. `tried ddg-html: …, bing: http 429, marginalia: …`).
- **Real content handling**: PDF text extraction (FlateDecode streams),
  JSON APIs minified to one line, generic XML extracted as text, SVG
  text/labels, raster images described by format/dimensions header.
- **Forms completed**: `multipart/form-data` submissions with file uploads
  (`--fill C2=@path/to/file`) and JSON-enctype bodies; `enctype` exposed in
  controls (readable field; optional 11th min-format element).
- **Calibrated estimator**: `est_tokens` now weights punctuation and CJK
  (validated against cl100k_base: ~-5% wiki markdown, ~-13% JSON/URLs,
  ~-4% CJK, ~+13% prose/code — vs -79%..+37% for flat chars/4).

## v1.6.0 changes

- **Sourcing agent** (`source` command): search once, fetch the top hits in
  parallel (4 workers), and return query excerpts under **one total token
  budget** (`--max-tokens`, water-filled across sources so no hit starves).
  Pipeline: sourcing agent (search) → sourcing engine (parallel fetch) →
  browser (extract/excerpt) → one min-JSON answer (`k:"u"`). Also via
  `GET /source` and the REPL.
- Search min kind code is now `e` (engine) — `s` already meant *section*.
- Speed: page plain-text is computed lazily (only `--text` renders it);
  JSON-path extraction skips that pass entirely.

## v1.5.0 changes

- **Web search for agents** (`search` command): `termagent search <words>`
  returns min-token results (`{"v":2,"k":"e",…}`, ~660 cl100k tokens for 10
  hits); `--open N` searches and opens hit N in one call. DuckDuckGo
  HTML/lite endpoints parsed by TermAgent's own parser — no API key, no new
  dependencies. Also in the REPL (`search … --open N`) and API (`GET /search`).
- Search snippets capped at 200 chars; results deduplicated, ads filtered.

## v1.4.0 changes

- **Feeds**: RSS (`<item>`) and Atom (`<entry>`) documents extract to lean
  item lists (title, summary, resolvable `[L#]` link) in fetch/paste/crawl/serve;
  readable JSON shows `"mt":"feed"`.
- **Sitemap crawl**: `crawl <sitemap.xml>` walks every `<loc>`; `--query`
  annotates each page with a match count.
- **TUI mouse**: wheel scrolls, click selects a link on that line,
  double-click follows it; footer shows `~N tok · -P%` for the open page.
- **Fixes**: `--fail` honours min-format statuses; `bench` exits 1 when a
  target fails; stdout is broken-pipe safe (no panic under `head`);
  REPL `view` after `paste` explains itself; pathologically deep nesting
  flattens instead of dropping content; min format drops link text when the
  link already appears inline in `c`.

## Minimum-token format (default for agents)

Whenever stdout is piped (or via the API, or with `--min`), JSON uses the
minimum-token wire format instead of the readable schema:

```json
{"v":2,"f":"<final_url>","ti":"<title>","k":"f","et":21268,"ft":21310,"rt":270927,"sp":92,
 "lb":"https://en.wikipedia.org/wiki/","li":[["L1","Rust (programming language)"]],
 "c":"<content with TSV tables>"}
```

Keys: `v` format version (2), `f` final URL, `st` status (only if ≠200),
`ti` title, `de` description (both only if nonempty), `k` kind code
(`f` full · `b` budget · `c` chunk · `q` find · `d` diff · `s` section ·
`t` tables · `o` outline · `l` links · `e` search · `u` source), `et` returned-content tokens,
`ft` full-content tokens (only if ≠et), `rt` raw tokens, `sp` saved %
(only if ≠0), `cf:1` cached (only if true), `rd` redirects (only if >0),
`ch` chunk count (only if ≠1), `cn` chunk №, `m` matches, `dc:1` changed,
`s:[name,found0/1]`, `tb` tables, `dd` dropped-dup-lines, `lb` shared link
prefix (prepend to `li` URLs that don't start with `http`), `li` links as
`[id,url]` or `[id,text,url]`, `lp` total links when trimmed, `co` controls
as `[id,kind,name,label,value,0/1,options,method,action,form]`, `cp` total
controls when trimmed, `h` hints, `i` interactions, `c` content.
`--full-json` (or a TTY) produces the readable schema-1 JSON instead;
errors always use readable `{"schema":1,"error":…}`.

## FAQ — lightweight browser for AI agents

**Is TermAgent a browser for AI agents?**
Yes. TermAgent is a lightweight browser built for AI agents and LLM agents:
the `fetch` command opens any URL from the terminal, extracts the readable
page content and returns compact markdown, text or JSON sized for a token
budget. It also has a full-screen terminal browser UI (`termagent view`)
for humans.

**How is it different from headless Chrome, Playwright, Selenium or
browser-use?**
Those drive a real rendering engine that is 100–300 MB and needs hundreds of
MB of RAM. TermAgent has no Chromium, no WebKit and no JavaScript engine at
all; it downloads only the HTML document (no images, fonts, CSS or scripts)
and extracts the content with its own parser. The binary is 3.6 MB and
extraction takes milliseconds. The trade-off is explicit: JavaScript-only
pages are reported as thin content instead of being rendered.

**Is it lightweight?**
It is designed to be: a single 3.6 MB Rust binary with no runtime
dependencies, one `fetch` per page, no browser to install and no daemon to
keep alive.

**Does it work with Claude, Cursor, Cline or other MCP clients?**
Yes — `termagent mcp` is a stdio Model Context Protocol server with six
tools (`fetch`, `search`, `source`, `crawl`, `links`, `batch_fetch`). There
is also a local HTTP API (`termagent serve`) for any other agent framework.

**Does it need Node.js or a browser download?**
No. One binary, no Node, no npm, no browser install. Download it with the
one-line installer or build it with `cargo build --release`.

**Can it search the web, not just open pages?**
Yes. `termagent search "<words>"` runs the built-in search pipeline, and
`termagent source "<words>" --top 3` searches, opens the top hits in
parallel and returns excerpts under one token budget.

**Is it free and open source?**
MIT license, source on GitHub at
[Gost-co/termagent](https://github.com/Gost-co/termagent).

## How it compares (why not just embed an engine?)

| Approach | What you get | Cost |
|---|---|---|
| Full engines (Blink/WebKit/Gecko; experimental Servo, Ladybird/LibWeb) | Complete rendering + JS | 100 MB–GB binaries, GBs of RAM (Servo: ~175 MB stripped binary in a cited headless setup; Ladybird: ~2.8 GB across ~25 processes for five tabs in cited tests) |
| Classic terminal browsers (Lynx, w3m, ELinks, Links, Chawan) | Human-oriented text browsing / dump modes | No agent protocol: no token budgets, stable refs, diffs, or JSON API |
| Remote/embedded-browser TUIs (Browsh, Brow6el) | Real Firefox/Chromium rendering in a terminal | A full browser process per page; pixels and screenshots, not tokens |
| **TermAgent** | Agent-native extraction: budgets, sections, refs, diffs, crawl, search, sourcing, API | **3.6 MB (3,595,760 bytes, stripped) binary, ms-scale extraction, no JS by design** |

TermAgent deliberately does *not* render the visual web. It extracts the
*readable* web — the static substance agents actually consume — orders of
magnitude cheaper than any rendering engine, and exposes it in a form
designed for machines. If a page's substance only exists after JavaScript,
TermAgent will tell you the extraction is thin rather than burn seconds
and megabytes finding out.

## Honest limitations

* **No JavaScript execution.** Pure client-side rendering (data fetched by
  XHR after load) still extracts thin — there is deliberately no JS engine.
  SSR/hydrated shells are covered instead: when visible text is thin,
  embedded app state (`__NEXT_DATA__`, Next.js flight payloads, ld+json, `<noscript>`, hydration
  payloads) is mined and returned as `embedded-data` content. Check
  `--full` and `--query` before concluding a page is empty.
* Search engines: DuckDuckGo (HTML/lite), Bing, and Marginalia via
  `--engine` (`auto` chains DDG HTML → lite → Bing → Marginalia, falling
  through on transport errors, HTTP errors, and empty parses).
  `--page N` is best-effort — engines may ignore offsets for stateless
  clients, so refining the query usually beats paging. Heavy automated
  use can be rate-limited (clean JSON error, exit 1). `site:` operators
  work inside the query (Marginalia's index is small/niche by design).
* PDFs: text-layer extraction with `ToUnicode` CMap decoding (CID fonts
  included), `/Length`-aware stream slicing, Flate/ASCII85/RunLength/LZW
  stream filters (incl. chains), fonts resolved from object streams, and
  control-char cleanup — no layout, no scanned/image-only PDFs.
  Encrypted PDFs with an empty user password (Standard R2–R4, RC4 or
  AES-128 streams) open transparently; real passwords and AES-256
  (R5/R6) are reported honestly in content.
  Images are described by format/dimensions, never rendered; SVG yields
  its text/labels. JSON APIs are minified to a single line.
* Encodings: UTF-8/16 (BOM-aware), windows-125x, KOI8-R, Shift_JIS,
  EUC-JP, ISO-2022-JP, EUC-KR, GBK/GB2312 and Big5 are decoded natively.
  The HTTP header charset beats `<meta charset>`; a body that is valid
  UTF-8 wins over a legacy declaration. One corner degrades to
  replacement chars: GB18030 four-byte sequences (the two-byte GBK range
  decodes fully). JIS X 0212, cp949 extensions and Big5 non-BMP
  extensions are included.
* Forms: GET (query), POST urlencoded / `multipart/form-data` (file uploads
  via `--fill C#=@path`) / JSON-enctype. Every `Set-Cookie` header per response is
  stored (cookie file `0600`); complicated multi-step flows belong in the REPL. Transport is
  HTTP/1.1 only — servers fall back to it happily, and an HTTP/2 stack
  would break the size budget by design.
* `robots.txt` uses per-agent group rules (exact `termagent` group beats `*`
  regardless of order; longest prefix wins; Allow wins ties) and is enforced
  for GET and POST alike.
* When piped/API (or with `--min`), JSON uses the minimum-token wire format
  (`"v":2`, single-letter keys, link-prefix compression, TSV tables);
  `--full-json` (or a TTY) gives the readable schema. `controls[]` ships
  only in full fetches (`cp`/`controls_in_page` always report the count).
* `est_tokens` is a calibrated estimator (punctuation- and CJK-aware,
  ~±15% vs cl100k_base depending on content type) — budgeting guidance,
  not an exact BPE count; leave headroom on huge pages.
* `--full` renders the whole body including nav/footer/aside and landmark
  roles, but still drops scripts and invisible (`hidden`/`display:none`)
  subtrees.

## Project layout (all original code except the noted transport)

```
src/main.rs     CLI, fetch/paste orchestration, search/source pipeline, crawler, bench, JSON assembly
src/serve.rs    local HTTP API server, request validation, and response framing
src/repl.rs     scripted interactive REPL and capped input handling
src/css.rs      CSS hiding-rule parsing and conservative selector evaluation
src/html.rs     HTML tokenizer + tree builder (arena, single pass, auto-close rules)
src/extract.rs  main-content scoring, markdown reduction, control extraction,
                chunking, LCS diff, in-page search
src/fetch.rs    manual redirects, conditional-request cache, robots.txt,
                cookie jar, charset decoding (via ureq/rustls transport only)
src/search.rs   web search: DuckDuckGo html/lite parsing, redirect unwrapping (from scratch)
src/pdf.rs      PDF text extraction (streams, Flate/ASCII85/RunLength/LZW filters, ObjStm, text operators)
src/codecs.rs   generated legacy-encoding tables (JIS X 0208, KS X 1001, GBK, Big5, windows-125x)
src/tui.rs      full-screen `view` TUI (raw ANSI + termios raw mode, from scratch)
src/util.rs     URL resolution, entity decoding, JSON writer, percent-encoding
examples/testpage.html   hand-made fixture page (nav/article/table/form)
skills/agent.md          one-read learn card you can drop into an agent's context
```

## Tests

```bash
cargo test        # 170 tests (169 unit + 1 loopback REPL integration): URL resolution (incl. query-only/userinfo),
                  # entities, charset sniffing, truncated UTF-8, robots
                  # specificity, SSRF range/aton/DNS-pinning rules, cookie
                  # Domain/host-only/Max-Age rules, stacked Content-Encoding
                  # (incl. truncation fail-closed), token-budget accuracy
                  # (CJK/escape overshoot), CSS hidden-content detection
                  # (inline + style rules, combinators/attribute selectors),
                  # chunking, section/table slicing, LCS diff, parser
                  # auto-close + raw-text boundaries, form controls
                  # (hidden masking, per-form grouping), colspan tables, paste detection,
                  # min wire format, TSV conversion, dominant link prefix, search parsing,
                  # source budget allocation/windowing, PDF extraction,
                  # embedded-state mining, multipart bodies, calibrated estimator,
                  # serve auth/Host/Origin/@fill rules, REPL capped line reads and
                  # loopback post-submit password redaction
```

## License

MIT — see `LICENSE`. The `ureq`/rustls transport dependencies are MIT/Apache-2.0.
