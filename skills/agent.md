# TermAgent skill card — give this file to an AI agent

`termagent` is a text-only terminal browser built for AI agents. No JavaScript,
no pixels, no screenshots. It fetches a page, extracts the meaningful content
as compact markdown/JSON, and reports exactly how many tokens it saved.

## Workflow (always recon → read)

```bash
termagent fetch URL --json --outline-only      # 1. headings only, cheapest recon
termagent fetch URL --json --links-only        #    or: link table only
termagent fetch URL --json --max-tokens 1500   # 2. read within a token budget
termagent fetch URL --json --chunk 2           #    or page chunk-by-chunk (1-based; "chunks" field = total)
termagent fetch URL --json --query "price"     #    or jump to excerpts around a term
termagent fetch URL --json --section "Bench"   #    or one heading's section (section_found tells you)
termagent fetch URL --json --section "A" --section "B"  #    several headings, ONE fetch (min "ss":[[names],found])
termagent fetch URL --json --jar work            #    named cookie session jar (persisted logins; REPL: jar/login/logout/save-session)
termagent fetch URL --json --tables-only       #    or just the data tables (--tables-json for typed JSON arrays)
termagent fetch URL --json --structured-only     #    or: only the page's schema.org JSON-LD records
termagent fetch URL --json --compact           #    single-line JSON: fewest tokens possible
# DEFAULT piped/API JSON is MIN format {"v":2,...} (schema below). Cheapest full read: add --no-links.
<page-html> | termagent paste --json --max-tokens 1500   # paste source instead of fetching (also: paste --clipboard; REPL paste; POST /fetch text/html)
termagent fetch URL --json --diff              # 3. later: only changed lines vs previous fetch
```

Stdout piped ⇒ JSON automatically. TTY ⇒ markdown. Force with `--json`/`--md`/`--text`.

## JSON contract (schema 1)

Fields: `url`, `final_url`, `status`, `redirects`, `title`, `description`, `est_tokens`
(returned content, calibrated ≈BPE), `full_est_tokens`, `raw_est_tokens`, `saved_pct`,
`bytes`, `ms`, `from_cache`, `chunks`, `chunk`, `truncated`, `main`,
`outline[]`, `links[]`, `links_in_page`, `controls[]`, `controls_in_page`,
`content`, optional `hints[]`, `interactions[]`, `matches`, `changed`, `section_found`, `structured` (only when the page carries JSON-LD), `tables_data` (typed table arrays, when present).
Errors: `{"schema":1,"error":"..."}` and exit code 1 (always readable).
MIN format (default when piped): `{"v":2,"f":final_url,"c":content,...}` single-letter keys; defaults omitted (st only if !=200, cf=1 only if cached, rd only if >0, ch only if !=1, ft only if !=et, sp only if !=0, ti/de only if nonempty). k codes: f,b,c,q,d,s,t,o,l = full,budget,chunk,find,diff,section,tables,outline,links. li=[[id,url]|[id,text,url]] with urls stripped of the shared "lb" prefix (prepend lb unless url starts with http). co=[[id,kind,name,label,value,0/1,options,method,action,form]]. c tables = TSV (header first, no separator). lp/cp = totals when lists are trimmed. --full-json forces the readable schema above. In recon/chunk/find modes
`links[]`/`outline[]` are trimmed to what the returned content actually uses.

## References and interaction

Content markdown contains links as `[L3]`; resolve in `links[]` (`{id,text,url}`).
Form controls are listed in `controls[]` as `C1`, `C2`, … with
`kind,name,label,value,checked,options,method,action`. Hidden fields show
`value:"[hidden]"` (submitted for real, never leaked). `--fill C3=false` unchecks. `controls[]` ships only in full fetches; `controls_in_page` always counts them.

```bash
termagent fetch URL --json --click L3                              # follow a link
termagent fetch URL --json --fill C1=ada@ex.com --submit C4        # fill + submit (GET or POST)
termagent repl URL     # interactive: open/text/md/json/outline/links/controls/chunk/find/section/tables/view/click/fill/submit/back/forward/reload/quit
termagent view URL     # humans: full-screen TUI on a TTY; piped => plain markdown (safe for agents)
```

Feeds: RSS/Atom URLs extract like pages (items as `##` headings, `[L#]` refs; readable JSON `"mt":"feed"`).
Search the web: termagent search rust programming language --max-results 5   (min JSON, "k":"e", R1 = first hit; ~66 tok/result)
                termagent search rust --open 1 --max-tokens 1500          (search + open hit 1 in ONE call)
                Engines: --engine auto|ddg|bing|marginalia (auto = DDG HTML -> lite -> Bing -> Marginalia, falls through on transport/HTTP errors and empty parses; final error lists per-engine outcomes); --page N best-effort (engines may ignore offsets statelessly). Supports site: operators in the query. REPL: search words --open N. API: GET /search?q=...&open=N.
Sourcing agent (best one-call research): termagent source rust async traits --top 3 --max-tokens 2000
  (searches, opens top hits in parallel, returns query excerpts under ONE budget; min JSON "k":"u", et = total content tokens). API: GET /source?q=...&top=3&max_tokens=2000.
Other content: PDFs extract as text (mt=pdf; Flate/ASCII85/RunLength/LZW filters, object-stream fonts; empty-user-password encrypted PDFs open (R2-R4 RC4/AES); passworded/scanned reported honestly); legacy charsets decoded natively (Shift_JIS, EUC-JP, ISO-2022-JP, EUC-KR, GBK, Big5, windows-125x, KOI8-R; valid UTF-8 beats a legacy label); JSON APIs minified one-line; generic XML/SVG as text; images described by format/dimensions only. JS shells (SSR/hydrated) are rescued from embedded data when visible text is thin (mt:embedded-data). Forms: multipart file upload via --fill C2=@path; JSON-enctype supported. est_tokens is a calibrated estimator (~±15% vs real BPE), not exact.

## Bigger jobs

```bash
termagent crawl URL --depth 1 --max-pages 20 [--query TERM] [--filter GLOB]  # JSONL site map, parallel (nav links included), same-host (add --any-host); frontier prioritizes same-domain + query hits; each line carries outline headings
termagent crawl URL/sitemap.xml --depth 1 --max-pages 50 --query TERM  # sitemap walk + per-page matches count
termagent serve --port 8787 [--serve-token T]  # threaded API: GET/POST /fetch?url=...&format=json&max_tokens=1500&jar=NAME (POST JSON body ok), GET /crawl?url=...&depth=1&max_pages=20&filter=GLOB (NDJSON), GET /health; token auth recommended before exposing
termagent parse saved.html --json              # offline extraction (--base URL fixes relative links)
termagent bench URL file.html                  # ms + raw→extracted tokens + saved %
termagent mcp                                    # MCP server (stdio) for MCP hosts: fetch_url / parse_html / search_web / source_search tools, same pipeline
```

## Rules & expectations

- Deterministic per (URL, options): refs are stable; re-running cheap modes is fine (ETag cache, `from_cache`).
- robots.txt respected by default; `--ignore-robots` overrides. `--no-cache`, `--timeout`, `--max-bytes`, `--full` (include nav/footer/aside), `--inline-links` (full URLs instead of `[L#]`), `--compact`, `--min` (default piped wire format), `--full-json` (readable schema), `--no-links` (drop refs+link table), `--fail` (exit 1 on HTTP ≥400) modify behaviour.
- Static HTML only: JS-rendered substance will be missing. If extraction looks empty, try `--full`, then `--query`, before concluding.
- `serve` binds localhost by default. If exposed: `--serve-token <t>` (Bearer auth built in); link-local/metadata addresses are refused unless `--serve-allow-linklocal`. Cookies live in `~/.cache/termagent` (cookie file is `0600`).
- Plain-text / JSON / XML endpoints pass through raw as `content`.
- Hidden text is filtered in every mode (incl. `--full`): `hidden` attr, `aria-hidden`, display/visibility/opacity/font-size/transparent/off-screen/clipped inline + internal-stylesheet rules, `hidden`/`d-none`/`sr-only`-style utility classes, hidden table rows/cells, controls in hidden forms, closed `<details>` bodies. Linked external CSS is never fetched, so CSS-only hiding there is invisible to the extractor.
