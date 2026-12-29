# TermAgent — a from-scratch terminal browser built only for AI agents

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
Pages can also be **pasted** (stdin / file / clipboard / API body) and
extracted through the same pipeline with no fetch at all.

There is **no Chromium, no WebKit, no Servo, no JavaScript engine, and no
headless-browser automation** anywhere in this project. The only borrowed
open-source component is [`ureq`](https://github.com/alemaire002/ureq) (+ its
rustls TLS stack) used purely as an HTTP/TLS *transport* — the modem, not the
browser. Everything browser-like is original code in `src/` (see layout below).
Images, fonts, CSS and scripts are never downloaded; that is most of why it is
fast.

> Binary name: `termagent` · Version: 1.2.0 · JSON schema: `1` · License: MIT

---

## Why Rust, not Blood?

You asked: *"Blood is said to be faster than Rust — if that's right, build it
in Blood; if it's wrong, build it in Rust."* The evidence says the claim is
only partly right, and wrong where it matters most for a browser:

| | Blood | Rust | Winner |
|---|---|---|---|
| Runtime peak (same game, M2 Pro) | 14,311 uncapped FPS | 20,719 uncapped FPS | **Rust (+45%)** |
| Simulation steps/sec | 1,232,843 | 1,253,005 | Rust |
| Fresh release build | 7.67 s | 15.21 s | Blood (2×) |
| Incremental release rebuild | 1.48 s | 10.53 s | Blood (7×) |
| TLS / cryptography | **unaudited — "do not use in production"** | mature (rustls/WebPKI) | Rust |
| Maturity | early pre-alpha, no compatibility before 1.0 | stable ecosystem | Rust |

Sources: <https://cellcog.ai/blog/is-blood-faster-than-rust/> ·
<https://github.com/anomalyco/blood>

Blood currently wins on *compile/check speed*, Rust on *runtime speed*, and —
decisively for software that parses hostile network input and terminates TLS —
Blood's own documentation warns its TLS/crypto are unaudited. So TermAgent is
written in **Rust**, compiled with `lto="fat"`, `codegen-units=1`,
`opt-level=3`. For parity with Blood's default AVX2, build with
`RUSTFLAGS="-C target-cpu=native"` (see Install).

## Measured results (this repo, Dec 2026, sandbox VM)

| Target | Raw HTML est. tokens | Returned | Saving |
|---|---|---|---|
| `examples/testpage.html` | 533 | 179 | 66% |
| https://www.rust-lang.org | 4,614 | 756 | 83% |
| Wikipedia “Rust (programming language)” | 270,927 | 21,310 (full) / **1,691 bytes total** for `--outline-only` | 92% |

Local parse + extract of the test page: **~2 ms** (`termagent bench`). An
end-to-end live fetch of the 1.09 MB Wikipedia page took ~180 ms in the
build sandbox — network-bound; extraction itself is tens of ms and never
the bottleneck. The release binary is **2.7 MB** (2,742,848 bytes, stripped).

### Token cost vs. raw HTML and plain-text dumps (measured, this sandbox)

Tokens ≈ chars/4 (TermAgent's own estimator). "Dump" = a naive visible-text
extraction (stdlib HTML parser, script/style removed) — the token profile of
a `lynx -dump`/`w3m -dump`-style tool, which keeps nav/ads/footer text and
destroys heading/table/link structure.

| Target | Raw HTML | Full-text dump | TermAgent main content | TermAgent recon response (`--outline-only`, whole JSON) |
|---|---|---|---|---|
| `examples/testpage.html` | 533 | 199 | **179** | — |
| https://example.com | 145 | 43 | **39** | 326 bytes (~82 tok) |
| https://www.rust-lang.org | 4,614 | 883 | **756** | 957 bytes (~240 tok) |
| Wikipedia “Rust” (1.09 MB) | 270,927 | 20,411 | 21,310* | **1,691 bytes (~423 tok)** |

\* On this one table-heavy page the structure-preserving markdown is ~5%
larger than a flat text dump — the dump loses table structure, heading
levels, and resolvable link refs. The agent win compounds in budgeted modes:
recon/section/query/chunk responses spend only the tokens the task needs
(e.g. the whole 1 MB page maps in ~423 tokens; a 500-token budget response
including its link table is 7,656 bytes). Full rendering engines (Servo,
Ladybird, Blink…) additionally cost 100 MB–GB binaries and GBs of RAM to
produce *pixels* an agent cannot read at all.

---

## Install / build

Prerequisites: a Rust toolchain (developed on rustc 1.85; dependency versions
in `Cargo.lock` are pinned to build on older-from-2024 toolchains).

```bash
cd agent-term-browser
cargo build --release            # ~1–2 min first time (TLS stack), seconds after
cp target/release/termagent ~/bin/   # or use the prebuilt ./termagent (Linux x86-64)
```

Maximum speed on the machine that will run it:

```bash
RUSTFLAGS="-C target-cpu=native" cargo build --release
```

No other runtime dependencies. JavaScript is never executed, so there is no
browser engine to install.

## Quickstart

```bash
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
* **Every JSON response reports:** `est_tokens` (returned content, ≈chars/4),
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
  submitted normally; `--fill C3=false` unchecks a checkbox/radio.
* **Efficiency modes:** `--diff` returns only changed lines vs. the previous
  fetch (LCS diff, snapshot stored in the cache dir); repeated boilerplate
  lines are emitted at most twice.
* **Slice, don't skim:** `--section HEADING` returns only the section under a
  heading (`section_found:false` + the available headings when it misses);
  `--tables-only` returns only table lines; `--compact` emits single-line
  JSON (fewest possible tokens).
* **Paste, don't fetch:** `termagent paste [--clipboard]` (or `fetch --stdin`)
  runs piped HTML/markdown through the identical pipeline — budgets, chunks,
  sections, compact JSON — with zero network. Via the API: `POST /fetch`
  with `Content-Type: text/html` and the source as the body. In the REPL,
  `paste` reads lines until a lone `.`.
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
`cache-clear`, `help`, `quit`.
Piped stdin works too (scripted agent sessions).

### Crawl a site map cheaply

```bash
termagent crawl https://example.com --depth 1 --max-pages 20   # JSONL, parallel, same-host by default
```

One compact JSON line per page: title, outline heads, link count, est. tokens.
Discovery walks **every** anchor in each document (nav/header included), so
hub pages are mapped properly; fetching uses bounded parallelism (8 pooled
workers, stable input order). Use `--any-host` to follow off-origin links.

### Local HTTP API for agents

```bash
termagent serve --host 127.0.0.1 --port 8787
curl 'http://127.0.0.1:8787/fetch?url=https%3A%2F%2Fexample.com&format=json&max_tokens=1500'
curl http://127.0.0.1:8787/health
```

Routes: `GET /health`, `GET|POST /fetch?url=…&format=json|md|text&max_tokens=&chunk=&query=&section=&tables_only=&compact=&diff=&full=&links_only=&outline_only=&click=&submit=&fill=C1:value`. The server is threaded (one thread per connection). POST bodies may be form-encoded **or JSON**: `{"url":"…","max_tokens":1500,"fills":{"C1":"x"}}` or **pasted page HTML** (`Content-Type: text/html` body, query params still apply). **Keep the default localhost binding.** Exposing `serve` publicly turns it into an open SSRF proxy; if you must expose it, put it behind your own auth/reverse proxy. Cookies are stored as plain text in the cache dir — treat that directory as sensitive on shared machines.

## Command reference

```
termagent fetch <url> [options]     the browser
termagent view <url|file.html>      full-screen TUI for humans (markdown fallback when piped)
termagent parse <file.html|->       same extraction, offline (--base URL for relative links)
termagent paste [file] [--clipboard]  extract pasted source from stdin/file/clipboard (no fetch)
termagent repl [url]                interactive session
termagent crawl <url> --depth N     parallel site map (JSONL)
termagent bench <url-or-file...>    ms + raw→content tokens + saved %
termagent serve [--host H --port P] local agent HTTP API
termagent cheatsheet                one-page learn card for agents
```

Fetch flags: `--json|--md|--text`, `--max-tokens N|--budget N`, `--chunk K`,
`--chunk-size T` (default 1000), `--query STR`, `--section HEADING`,
`--tables-only`, `--compact`, `--diff`, `--outline-only`,
`--links-only`, `--click L#`, `--fill C#=v` (repeatable), `--submit C#`,
`--full`, `--stdin|--clipboard`, `--inline-links|--no-inline-links` (default: `[L#]` refs),
`--no-images`, `--no-cache`, `--ignore-robots`, `--timeout S` (20),
`--max-bytes N` (8 MiB), `--fail` (exit 1 on HTTP ≥400), `--cache-dir DIR`,
`--user-agent UA`, `-o/--output FILE`.

## How it compares (why not just embed an engine?)

| Approach | What you get | Cost |
|---|---|---|
| Full engines (Blink/WebKit/Gecko; experimental Servo, Ladybird/LibWeb) | Complete rendering + JS | 100 MB–GB binaries, GBs of RAM (Servo: ~175 MB stripped binary in a cited headless setup; Ladybird: ~2.8 GB across ~25 processes for five tabs in cited tests) |
| Classic terminal browsers (Lynx, w3m, ELinks, Links, Chawan) | Human-oriented text browsing / dump modes | No agent protocol: no token budgets, stable refs, diffs, or JSON API |
| Remote/embedded-browser TUIs (Browsh, Brow6el) | Real Firefox/Chromium rendering in a terminal | A full browser process per page; pixels and screenshots, not tokens |
| **TermAgent** | Agent-native extraction: budgets, sections, refs, diffs, crawl, API | **2.7 MB binary, ms-scale extraction, no JS by design** |

TermAgent deliberately does *not* render the visual web. It extracts the
*readable* web — the static substance agents actually consume — orders of
magnitude cheaper than any rendering engine, and exposes it in a form
designed for machines. If a page's substance only exists after JavaScript,
TermAgent will tell you the extraction is thin rather than burn seconds
and megabytes finding out.

## Honest limitations

* **No JavaScript.** Pages whose substance is rendered by JS will extract as
  thin/empty. This is a deliberate speed/security trade-off: for agent
  reading, static content is the overwhelming majority of value. Check
  `--full` and `--query` before concluding a page is empty.
* Text/JSON/XML API responses pass through raw; true binary formats (PDF,
  images) are not rendered.
* Forms: GET/POST `application/x-www-form-urlencoded` only; one `Set-Cookie`
  per response is stored; complicated multi-step flows belong in the REPL.
* `robots.txt` uses per-agent group rules (exact `termagent` group beats `*`
  regardless of order; longest prefix wins; Allow wins ties) and is enforced
  for GET and POST alike.
* Compact/minimal JSON omits redundant fields (`final_url` when equal to
  `url`, empty `description`, `format`, `bytes`/`ms`, `main`, and `outline[]`
  when the headings are already in `content`); `controls[]` ships only in
  full fetches (`controls_in_page` always reports the count).
* `--full` renders the whole body including nav/footer/aside and landmark
  roles, but still drops scripts and invisible (`hidden`/`display:none`)
  subtrees.
* Token estimates are the deterministic heuristic `ceil(chars/4)` for the
  returned content — good for budgeting, not an exact tokenizer count.
* Only the first `Set-Cookie` header per response is kept, HTTP/1.1 only.

## Project layout (all original code except the noted transport)

```
src/main.rs     CLI, REPL, crawler, bench, local API server, JSON assembly
src/html.rs     HTML tokenizer + tree builder (arena, single pass, auto-close rules)
src/extract.rs  main-content scoring, markdown reduction, control extraction,
                chunking, LCS diff, in-page search
src/fetch.rs    manual redirects, conditional-request cache, robots.txt,
                cookie jar, charset decoding (via ureq/rustls transport only)
src/tui.rs      full-screen `view` TUI (raw ANSI + termios raw mode, from scratch)
src/util.rs     URL resolution, entity decoding, JSON writer, percent-encoding
examples/testpage.html   hand-made fixture page (nav/article/table/form)
skills/agent.md          one-read learn card you can drop into an agent's context
```

## Tests

```bash
cargo test        # 19 tests: URL resolution (incl. query-only/userinfo),
                  # entities, charset sniffing, truncated UTF-8, robots
                  # specificity, chunking, section/table slicing, LCS diff,
                  # parser auto-close + raw-text boundaries, form controls
                  # (hidden masking, per-form grouping), colspan tables, paste detection
```

## License

MIT — see `LICENSE`. The `ureq`/rustls transport dependencies are MIT/Apache-2.0.
