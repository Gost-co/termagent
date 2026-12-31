//! `mcp` mode: a Model Context Protocol server over stdio.
//!
//! Speaks MCP 2025-06-18 and earlier (protocol negotiation), newline-
//! delimited JSON-RPC 2.0 on stdin/stdout: `initialize`, `notifications/*`
//! (ignored), `ping`, `tools/list`, `tools/call`, `resources/list`,
//! `resources/read`, `prompts/list`, and JSON-RPC error objects for
//! malformed input. Nothing is ever written to stdout except protocol
//! messages (logs go to stderr).
//!
//! Tools wrap the same pipeline as `serve`, with the same parameter
//! matrix (`serve::serve_json_into_query` + `serve::params_from_query`):
//! `fetch` (URL or pasted HTML), `search`, `source`, `crawl`, `links`,
//! `batch_fetch`. All remote string arguments are passed to
//! `params_from_query`, so serve's validation and clamping apply
//! unchanged (timeout 1–300, max_bytes ≤ 32 MB, depth ≤ 5, jar name
//! validation, `@`-file fills refused...). Note: a local stdio MCP server
//! is user-launched, so it does NOT enable the serve SSRF guard unless
//! `--block-private` is passed on the command line.

use super::{
    build_sources, crawl_core, execute_fetch, gather_sources, render_output, render_search,
    render_source, search_results, source_page, Cli, FetchParams, SCHEMA, VERSION,
};
use crate::extract::JVal;
use crate::serve::{params_from_query, serve_json_into_query};
use crate::util::{est_tokens, json_str};
use std::collections::HashMap;
use std::io::{BufRead, Write};

pub(crate) const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "TermAgent turns any URL (or pasted HTML) into compact, \
token-budgeted markdown/text/JSON for agents: no browser, no JavaScript execution. \
Typical flow: call fetch with outline_only=true for a cheap table of contents \
(~100 tokens), then fetch again with section=\"...\" or max_tokens to read the \
relevant part. Link refs ([L1], [L2]) returned by fetch can be passed to its \
click argument; the links tool lists every link on a page. search finds URLs, \
source searches AND opens the top hits under one budget, crawl walks a site, \
batch_fetch opens several URLs at once.";

fn tool_text(id: &str, name: &str, desc: &str, schema: &str, read_only: bool) -> String {
    format!(
        "{{\"name\":{},\"description\":{},\"inputSchema\":{},\"annotations\":{{\"title\":{},\"readOnlyHint\":{},\"openWorldHint\":true}}}}",
        json_str(name),
        json_str(desc),
        schema,
        json_str(id),
        read_only
    )
}

fn tools_json() -> String {
    let fetch_schema = r#"{"type":"object","properties":{"url":{"type":"string","description":"URL to fetch (http/https)"},"max_tokens":{"type":"integer","minimum":1,"description":"Token budget for the returned content"},"section":{"type":"string","description":"Only the section(s) under this heading (comma-separated for several)"},"query":{"type":"string","description":"Return only excerpts matching these words"},"chunk":{"type":"integer","minimum":1,"description":"1-based page number of the content split into ~1000-token chunks"},"chunk_size":{"type":"integer","minimum":0,"maximum":100000},"format":{"type":"string","enum":["json","md","text"],"description":"Output format (default json)"},"outline_only":{"type":"boolean","description":"Return only the heading outline — cheap recon"},"links_only":{"type":"boolean","description":"Return only the link list"},"tables_only":{"type":"boolean","description":"Return only tables"},"no_links":{"type":"boolean","description":"Strip link markers and URL list for minimal tokens"},"compact":{"type":"boolean","description":"Single-line minimal JSON (default true in MCP)"},"min":{"type":"boolean","description":"Minimum-token rendering"},"diff":{"type":"boolean","description":"Only changes versus the cached previous fetch of this URL"},"no_cache":{"type":"boolean","description":"Bypass the local page cache"},"no_images":{"type":"boolean","description":"Omit image text hints"},"click":{"type":"string","description":"Link ref (L#) from a previous call to follow"},"submit":{"type":"string","description":"Form control ref (C#) to submit"},"fills":{"type":"object","description":"Form values keyed by control ref, e.g. {\"C1\":\"term\"}","additionalProperties":{"type":"string"}},"jar":{"type":"string","description":"Named cookie jar"},"base":{"type":"string","description":"Base URL used to resolve relative links (for pasted HTML)"},"html":{"type":"string","description":"Pasted HTML/markdown to extract instead of fetching a URL"}},"anyOf":[{"required":["url"]},{"required":["html"]}]}"#;
    let search_schema = r#"{"type":"object","properties":{"query":{"type":"string","description":"Search words"},"max":{"type":"integer","minimum":1,"maximum":20,"description":"Max results (default 8)"},"open":{"type":"integer","minimum":1,"maximum":20,"description":"Also open result R# and return its content"},"max_tokens":{"type":"integer","minimum":1,"description":"Token budget when opening a result"},"engine":{"type":"string","enum":["ddg","bing","marginalia"],"description":"Force one engine"}},"required":["query"]}"#;
    let source_schema = r#"{"type":"object","properties":{"query":{"type":"string","description":"Search words"},"top":{"type":"integer","minimum":1,"maximum":5,"description":"How many top hits to open (default 3)"},"max_tokens":{"type":"integer","minimum":1,"description":"Total token budget across sources (default 2000)"}},"required":["query"]}"#;
    let crawl_schema = r#"{"type":"object","properties":{"url":{"type":"string","description":"Seed URL"},"depth":{"type":"integer","minimum":0,"maximum":5,"description":"Link depth from the seed (default 1; 0 = the seed only)"},"max_pages":{"type":"integer","minimum":1,"maximum":200,"description":"Max pages (default 10)"},"query":{"type":"string","description":"Prefer links matching these words"},"filter":{"type":"string","description":"Only follow URLs matching this glob"},"max_tokens":{"type":"integer","minimum":1,"description":"Per-page token budget"},"outline_only":{"type":"boolean"},"no_links":{"type":"boolean"}},"required":["url"]}"#;
    let links_schema = r#"{"type":"object","properties":{"url":{"type":"string","description":"URL or pasted HTML to list links from"},"html":{"type":"string","description":"Pasted HTML to list links from"}},"anyOf":[{"required":["url"]},{"required":["html"]}]}"#;
    let batch_schema = r#"{"type":"object","properties":{"urls":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":10,"description":"URLs to open in parallel (max 10)"},"max_tokens":{"type":"integer","minimum":1,"description":"Token budget per URL"},"query":{"type":"string","description":"Excerpts matching these words from each page"},"outline_only":{"type":"boolean"},"no_links":{"type":"boolean"}},"required":["urls"]}"#;

    let tools = [
        tool_text(
            "Fetch page",
            "fetch",
            "Fetch a URL (or extract pasted HTML) and return compact token-budgeted content. JSON keys are abbreviated: f=url, ti=title, de=description, k=kind, et=estimated tokens returned, rt=raw token count, sp=saved %, c=content, li=links, h=hints, st=status, cp=controls, ch=chunk count.",
            fetch_schema,
            true,
        ),
        tool_text(
            "Web search",
            "search",
            "Search the web (DuckDuckGo/Bing/Marginalia fallback chain) and return ranked results (R1..Rn) with title/url/snippet. Pass open=N to also fetch result N in the same call.",
            search_schema,
            true,
        ),
        tool_text(
            "Search and read sources",
            "source",
            "Search the web, open the top hits IN PARALLEL, and return query-relevant excerpts under one total token budget — search engine + browser in a single minimum-token call.",
            source_schema,
            true,
        ),
        tool_text(
            "Crawl a site",
            "crawl",
            "Breadth-first crawl from a seed URL up to depth/max_pages, returning one compact JSON line per page. Prefers same-domain links and query matches.",
            crawl_schema,
            true,
        ),
        tool_text(
            "List links",
            "links",
            "List every link on a page (or pasted HTML) as L# refs with URL and anchor text, without returning the page content.",
            links_schema,
            true,
        ),
        tool_text(
            "Fetch several URLs",
            "batch_fetch",
            "Fetch up to 10 URLs in parallel and return one compact result per URL, each under its own max_tokens budget.",
            batch_schema,
            true,
        ),
    ];
    format!("[{}]", tools.join(","))
}

fn prompts_json() -> String {
    let prompts = [
        (
            "research",
            "Search the web for a topic and read the top sources under one token budget.",
            "topic",
        ),
        (
            "summarize_url",
            "Fetch a URL and produce a faithful summary: outline_only first, then read the relevant sections.",
            "url",
        ),
    ];
    let mut out = Vec::new();
    for (name, desc, arg) in prompts {
        out.push(format!(
            "{{\"name\":{},\"description\":{},\"arguments\":[{{\"name\":{},\"description\":{},\"required\":true}}]}}",
            json_str(name),
            json_str(desc),
            json_str(arg),
            json_str("what to look up or summarize")
        ));
    }
    format!("[{}]", out.join(","))
}

fn protocol_version() -> &'static str {
    SUPPORTED_PROTOCOLS[0]
}

/// Extract the `protocolVersion` from initialize params, if present.
fn client_protocol(params: &JVal) -> Option<String> {
    if let JVal::Obj(o) = params {
        for (k, v) in o {
            if k == "protocolVersion" {
                if let JVal::Str(s) = v {
                    return Some(s.clone());
                }
            }
        }
    }
    None
}

/// Build a validated FetchParams from an MCP arguments object, using the
/// same matrix as the HTTP API: JSON object -> query map (with string/
/// number/bool coercion and nested `fills`), then `params_from_query`
/// (clamping + validation), then the operator's base params.
fn params_from_args(base: &FetchParams, args: &JVal) -> Result<FetchParams, String> {
    let mut query: HashMap<String, String> = HashMap::new();
    match args {
        JVal::Obj(_) => {
            let mut buf = String::new();
            jval_to_string(args, &mut buf);
            serve_json_into_query(&buf, &mut query)?;
        }
        JVal::Null => {}
        _ => return Err("bad request: arguments must be an object".to_string()),
    }
    let mut p = params_from_query(base, &query)?;
    p.format = "json".into();
    p.compact = true;
    Ok(p)
}

fn jval_to_string(v: &JVal, out: &mut String) {
    match v {
        JVal::Null => out.push_str("null"),
        JVal::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JVal::Num(n) => out.push_str(n),
        JVal::Str(s) => out.push_str(&json_str(s)),
        JVal::Arr(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                jval_to_string(x, out);
            }
            out.push(']');
        }
        JVal::Obj(o) => {
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&json_str(k));
                out.push(':');
                jval_to_string(x, out);
            }
            out.push('}');
        }
    }
}

fn arg_str<'a>(args: &'a JVal, key: &str) -> Option<&'a str> {
    if let JVal::Obj(o) = args {
        for (k, v) in o {
            if k == key {
                if let JVal::Str(s) = v {
                    return Some(s.as_str());
                }
            }
        }
    }
    None
}

fn arg_usize(args: &JVal, key: &str) -> Option<usize> {
    if let JVal::Obj(o) = args {
        for (k, v) in o {
            if k == key {
                match v {
                    JVal::Num(n) => return n.parse::<usize>().ok(),
                    JVal::Str(s) => return s.trim().parse::<usize>().ok(),
                    _ => return None,
                }
            }
        }
    }
    None
}

fn arg_str_list(args: &JVal, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let JVal::Obj(o) = args {
        for (k, v) in o {
            if k == key {
                if let JVal::Arr(a) = v {
                    for x in a {
                        if let JVal::Str(s) = x {
                            out.push(s.clone());
                        }
                    }
                }
            }
        }
    }
    out
}

fn tool_ok(payload: &str) -> String {
    format!(
        "{{\"content\":[{{\"type\":\"text\",\"text\":{}}}],\"isError\":false}}",
        json_str(payload)
    )
}

fn tool_err(payload: &str) -> String {
    format!(
        "{{\"content\":[{{\"type\":\"text\",\"text\":{}}}],\"isError\":true}}",
        json_str(payload)
    )
}

fn err_json(msg: &str) -> String {
    format!(
        "{{\"schema\":{},\"tool\":\"termagent\",\"error\":{}}}",
        SCHEMA,
        json_str(msg)
    )
}

/// Run one tool. Returns the tool result object JSON or an Err string
/// (which becomes an isError result — never a protocol error).
fn call_tool(base: &FetchParams, cli: &Cli, name: &str, args: &JVal) -> Result<String, String> {
    match name {
        "fetch" => {
            if let Some(html) = arg_str(args, "html") {
                if html.len() > base.max_bytes {
                    return Err(format!(
                        "bad request: html is {} bytes, over max_bytes {}",
                        html.len(),
                        base.max_bytes
                    ));
                }
                let mut p = params_from_args(base, args)?;
                let bas = arg_str(args, "base")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "https://local.invalid/".to_string());
                let (res, page) = source_page(html, &bas, &p, "paste");
                p.url = "paste".to_string();
                render_output(&p, &res, &page, &[]).map(|o| tool_ok(&o))
            } else {
                let p = params_from_args(base, args)?;
                if p.url.is_empty() {
                    return Err("bad request: fetch needs a url (or html) argument".to_string());
                }
                execute_fetch(&p).map(|o| tool_ok(&o))
            }
        }
        "search" => {
            let q = arg_str(args, "query")
                .map(|s| s.to_string())
                .or_else(|| arg_str(args, "q").map(|s| s.to_string()))
                .unwrap_or_default();
            if q.trim().is_empty() {
                return Err("bad request: search needs a query".to_string());
            }
            let max = arg_usize(args, "max").unwrap_or(8).clamp(1, 20);
            let engine = arg_str(args, "engine").unwrap_or("").to_string();
            let open = arg_usize(args, "open");
            let mut p = base.clone();
            p.format = "json".into();
            let hits = search_results(&p, &q, max, &engine, 1)?;
            if let Some(rank) = open {
                if rank == 0 || rank > hits.len() {
                    return Err(format!(
                        "bad request: open={} out of range ({} results)",
                        rank,
                        hits.len()
                    ));
                }
                let mut fp = p.clone();
                fp.url = hits[rank - 1].url.clone();
                fp.max_tokens = arg_usize(args, "max_tokens").or(Some(2000));
                fp.compact = true;
                fp.min = true;
                let page_out = execute_fetch(&fp)?;
                return Ok(tool_ok(&format!(
                    "{{\"q\":{},\"results\":{},\"opened\":{},\"page\":{}}}",
                    json_str(&q),
                    search_results_json(&q, &hits),
                    rank,
                    page_out
                )));
            }
            let rendered = render_search(&p, &q, &hits);
            Ok(tool_ok(&rendered))
        }
        "source" => {
            let q = arg_str(args, "query")
                .map(|s| s.to_string())
                .or_else(|| arg_str(args, "q").map(|s| s.to_string()))
                .unwrap_or_default();
            if q.trim().is_empty() {
                return Err("bad request: source needs a query".to_string());
            }
            let top = arg_usize(args, "top").unwrap_or(cli.source_top).clamp(1, 5);
            let budget = arg_usize(args, "max_tokens")
                .or(base.max_tokens)
                .unwrap_or(2000);
            let mut p = base.clone();
            p.format = "json".into();
            let (pages, failed) = gather_sources(&p, &q, top)?;
            let items = build_sources(&q, pages, budget);
            if items.is_empty() {
                return Err(format!("no readable content from sources for {:?}", q));
            }
            Ok(tool_ok(&render_source(&p, &q, &items, failed)))
        }
        "crawl" => {
            let url = arg_str(args, "url")
                .map(|s| s.to_string())
                .unwrap_or_default();
            if url.is_empty() {
                return Err("bad request: crawl needs a url".to_string());
            }
            let mut p = params_from_args(base, args)?;
            p.url = url.clone();
            // depth/max_pages come from params_from_args (clamped <= 5 /
            // <= 200); unset depth keeps the pipeline default (1).
            let deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(120));
            let mut lines: Vec<String> = Vec::new();
            crawl_core(&p, &url, deadline, &mut |line: &str| {
                if lines.len() >= 200 || lines.iter().map(|l| l.len()).sum::<usize>() > 512 * 1024 {
                    return false;
                }
                lines.push(line.to_string());
                true
            });
            Ok(tool_ok(&format!(
                "{{\"url\":{},\"pages\":{},\"lines\":[{}]}}",
                json_str(&url),
                lines.len(),
                lines
                    .iter()
                    .map(|l| json_str(l))
                    .collect::<Vec<_>>()
                    .join(",")
            )))
        }
        "links" => {
            let mut p = params_from_args(base, args)?;
            if let Some(html) = arg_str(args, "html") {
                let bas = arg_str(args, "base")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "https://local.invalid/".to_string());
                let (res, page) = source_page(html, &bas, &p, "paste");
                p.url = "paste".to_string();
                let mut lv = p.clone();
                lv.links_only = true;
                lv.format = "json".into();
                return render_output(&lv, &res, &page, &[]).map(|o| tool_ok(&o));
            }
            if p.url.is_empty() {
                return Err("bad request: links needs a url (or html) argument".to_string());
            }
            p.links_only = true;
            execute_fetch(&p).map(|o| tool_ok(&o))
        }
        "batch_fetch" => {
            let urls = arg_str_list(args, "urls");
            if urls.is_empty() {
                return Err("bad request: batch_fetch needs a non-empty urls array".to_string());
            }
            if urls.len() > 10 {
                return Err("bad request: batch_fetch takes at most 10 urls".to_string());
            }
            let mut base_args_obj: Vec<(String, JVal)> = Vec::new();
            // Build per-URL params from the shared arguments minus urls.
            if let JVal::Obj(o) = args {
                for (k, v) in o {
                    if k != "urls" {
                        base_args_obj.push((k.clone(), v.clone()));
                    }
                }
            }
            let shared = JVal::Obj(base_args_obj);
            let budget_each = arg_usize(args, "max_tokens");
            let n = urls.len();
            let next = std::sync::atomic::AtomicUsize::new(0);
            let slots: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>> =
                std::sync::Arc::new(std::sync::Mutex::new(vec![None; n]));
            std::thread::scope(|scope| {
                let workers = n.clamp(1, 4);
                for _ in 0..workers {
                    let slots = slots.clone();
                    let urls = &urls;
                    let shared = &shared;
                    let next = &next;
                    scope.spawn(move || loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if i >= n {
                            break;
                        }
                        let mut p = match params_from_args(base, shared) {
                            Ok(p) => p,
                            Err(e) => {
                                if let Ok(mut s) = slots.lock() {
                                    s[i] = Some(err_json(&e));
                                }
                                continue;
                            }
                        };
                        p.url = urls[i].clone();
                        if let Some(b) = budget_each {
                            p.max_tokens = Some(b);
                        }
                        let out = match execute_fetch(&p) {
                            Ok(o) => o,
                            Err(e) => err_json(&e),
                        };
                        if let Ok(mut s) = slots.lock() {
                            s[i] = Some(out);
                        }
                    });
                }
            });
            let slots = slots.lock().map(|s| s.clone()).unwrap_or_default();
            let pages: Vec<String> = slots
                .into_iter()
                .map(|o| o.unwrap_or_else(|| err_json("internal: missing result")))
                .collect();
            Ok(tool_ok(&format!(
                "{{\"n\":{},\"pages\":[{}],\"et\":{}}}",
                n,
                pages.join(","),
                pages.iter().map(|p| est_tokens(p)).sum::<usize>()
            )))
        }
        other => Err(format!("unknown tool: {}", other)),
    }
}

fn search_results_json(q: &str, hits: &[crate::search::SearchResult]) -> String {
    let mut items = Vec::new();
    for (i, r) in hits.iter().enumerate() {
        items.push(format!(
            "{{\"r\":{},\"ti\":{},\"u\":{},\"s\":{}}}",
            i + 1,
            json_str(&r.title),
            json_str(&r.url),
            json_str(&r.snippet)
        ));
    }
    format!(
        "{{\"q\":{},\"results\":[{}]}}",
        json_str(q),
        items.join(",")
    )
}

/// Handle one JSON-RPC message. Returns the response object (or None for
/// notifications). `base` carries operator defaults + possible SSRF flag.
fn handle_message(base: &FetchParams, cli: &Cli, msg: &JVal) -> Option<String> {
    let obj = match msg {
        JVal::Obj(o) => o,
        _ => {
            return Some(
                "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32600,\"message\":\"Invalid Request: not a JSON object\"}}".to_string(),
            )
        }
    };
    let get = |k: &str| obj.iter().find(|(kk, _)| kk == k).map(|(_, v)| v);
    let id = match get("id") {
        Some(v @ (JVal::Str(_) | JVal::Num(_))) => {
            let mut s = String::new();
            jval_to_string(v, &mut s);
            s
        }
        Some(JVal::Null) | None => "null".to_string(),
        Some(_) => "null".to_string(),
    };
    let method = match get("method") {
        Some(JVal::Str(m)) => m.clone(),
        _ => {
            return Some(format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":-32600,\"message\":\"Invalid Request: missing method\"}}}}",
                id
            ))
        }
    };
    // Notifications (no id) get no response at all.
    let is_notification = !obj.iter().any(|(k, _)| k == "id");
    let params = get("params").cloned().unwrap_or(JVal::Null);
    if is_notification {
        return None;
    }
    let result = match method.as_str() {
        "initialize" => {
            // Echo the client's version when we speak it; otherwise
            // answer with our newest supported revision (per MCP
            // lifecycle rules the client decides whether to continue).
            let proto = match client_protocol(&params) {
                Some(p) if SUPPORTED_PROTOCOLS.contains(&p.as_str()) => p,
                _ => protocol_version().to_string(),
            };
            format!(
                "{{\"protocolVersion\":{},\"capabilities\":{{\"tools\":{{\"listChanged\":false}},\"resources\":{{}},\"prompts\":{{}}}},\"serverInfo\":{{\"name\":\"termagent\",\"version\":{}}},\"instructions\":{}}}",
                json_str(&proto),
                json_str(VERSION),
                json_str(INSTRUCTIONS)
            )
        }
        "ping" => "{}".to_string(),
        "tools/list" => format!("{{\"tools\":{}}}", tools_json()),
        "resources/list" => format!(
            "{{\"resources\":[{{\"uri\":\"termagent://guide\",\"name\":\"TermAgent usage guide\",\"description\":{},\"mimeType\":\"text/markdown\"}}]}}",
            json_str(INSTRUCTIONS)
        ),
        "resources/templates/list" => "{\"resourceTemplates\":[]}".to_string(),
        "prompts/list" => format!("{{\"prompts\":{}}}", prompts_json()),
        "resources/read" => {
            let uri = match &params {
                JVal::Obj(o) => o
                    .iter()
                    .find(|(k, _)| k == "uri")
                    .and_then(|(_, v)| match v {
                        JVal::Str(s) => Some(s.clone()),
                        _ => None,
                    })
                    .unwrap_or_default(),
                _ => String::new(),
            };
            if uri == "termagent://guide" {
                format!(
                    "{{\"contents\":[{{\"uri\":\"termagent://guide\",\"mimeType\":\"text/markdown\",\"text\":{}}}]}}",
                    json_str(INSTRUCTIONS)
                )
            } else {
                return Some(format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":-32002,\"message\":{}}}}}",
                    id,
                    json_str(&format!("Resource not found: {}", uri))
                ));
            }
        }
        "resources/subscribe" | "resources/unsubscribe" => "{}".to_string(),
        "tools/call" => {
            let (name, args) = match &params {
                JVal::Obj(o) => {
                    let name = o
                        .iter()
                        .find(|(k, _)| k == "name")
                        .and_then(|(_, v)| match v {
                            JVal::Str(s) => Some(s.clone()),
                            _ => None,
                        });
                    let args = o
                        .iter()
                        .find(|(k, _)| k == "arguments")
                        .map(|(_, v)| v.clone())
                        .unwrap_or(JVal::Null);
                    match name {
                        Some(n) => (n, args),
                        None => {
                            return Some(format!(
                                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":-32602,\"message\":\"Invalid params: tools/call needs a name\"}}}}",
                                id
                            ))
                        }
                    }
                }
                _ => {
                    return Some(format!(
                        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":-32602,\"message\":\"Invalid params: tools/call needs params\"}}}}",
                        id
                    ))
                }
            };
            match call_tool(base, cli, &name, &args) {
                Ok(payload) => payload,
                Err(e) => tool_err(&err_json(&e)),
            }
        }
        other => {
            return Some(format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":-32601,\"message\":{}}}}}",
                id,
                json_str(&format!("Method not found: {}", other))
            ))
        }
    };
    Some(format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{}}}",
        id, result
    ))
}

pub(crate) fn run_mcp(cli: &Cli) -> i32 {
    let mut base = cli.params.clone();
    base.format = "json".into();
    base.compact = true;
    if cli.mcp_block_private {
        base.block_non_public = true;
    }
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let reader = stdin.lock();
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg = match crate::extract::parse_json_strict(&line) {
            Some(v) => v,
            None => {
                let _ = writeln!(
                    stdout,
                    "{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":-32700,\"message\":\"Parse error: line is not valid JSON\"}}}}"
                );
                let _ = stdout.flush();
                continue;
            }
        };
        if let Some(resp) = handle_message(&base, cli, &msg) {
            let _ = writeln!(stdout, "{}", resp);
            let _ = stdout.flush();
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> FetchParams {
        FetchParams::default()
    }

    fn cli() -> Cli {
        Cli {
            cmd: "mcp".into(),
            positional: vec![],
            params: FetchParams::default(),
            port: 8787,
            host: "127.0.0.1".into(),
            base: None,
            output: None,
            stdin: false,
            clipboard: false,
            search_max: 10,
            search_open: None,
            source_top: 3,
            search_engine: String::new(),
            search_page: 1,
            serve_token: None,
            serve_allow_private: false,
            mcp_block_private: false,
        }
    }

    fn msg(s: &str) -> String {
        let v = crate::extract::parse_json_strict(s).expect("test json");
        handle_message(&base(), &cli(), &v).unwrap_or_else(|| "<none>".into())
    }

    #[test]
    fn mcp_initialize_negotiates() {
        let r = msg(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        );
        assert!(r.contains("\"protocolVersion\":\"2024-11-05\""), "{}", r);
        assert!(r.contains("\"tools\""));
        // Unknown protocol falls back to the newest supported.
        let r = msg(
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        );
        assert!(r.contains(SUPPORTED_PROTOCOLS[0]), "{}", r);
    }

    #[test]
    fn mcp_notification_gets_no_response() {
        let v = crate::extract::parse_json_strict(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .unwrap();
        assert!(handle_message(&base(), &cli(), &v).is_none());
    }

    #[test]
    fn mcp_tools_list_has_expected_tools() {
        let r = msg(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#);
        for t in ["fetch", "search", "source", "crawl", "links", "batch_fetch"] {
            assert!(r.contains(&format!("\"name\":\"{}\"", t)), "missing {}", t);
        }
        assert!(r.contains("inputSchema"));
    }

    #[test]
    fn mcp_parse_error_and_unknown_method() {
        let v = crate::extract::parse_json_strict(r#"{"jsonrpc":"2.0","id":4,"method":"bogus"}"#);
        let r = handle_message(&base(), &cli(), &v.unwrap()).unwrap();
        assert!(r.contains("-32601"), "{}", r);
        let r = msg(r#"{"id":5}"#);
        assert!(r.contains("-32600"), "{}", r);
    }

    #[test]
    fn mcp_fetch_html_extracts() {
        let r = msg(
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"fetch","arguments":{"html":"<html><head><title>T</title></head><body><article><h1>Hi</h1><p>Body text here.</p></article></body></html>","max_tokens":200}}}"#,
        );
        assert!(r.contains("\"isError\":false"), "{}", r);
        assert!(r.contains("Body text here"), "{}", r);
    }

    #[test]
    fn mcp_fetch_requires_url_or_html() {
        let r = msg(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"fetch","arguments":{}}}"#,
        );
        assert!(r.contains("\"isError\":true"), "{}", r);
        assert!(r.contains("url"), "{}", r);
    }

    #[test]
    fn mcp_unknown_tool_is_tool_error_not_protocol_error() {
        let r = msg(
            r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
        );
        assert!(r.contains("\"isError\":true"), "{}", r);
        assert!(!r.contains("-32601"), "{}", r);
    }

    #[test]
    fn mcp_resources_and_prompts() {
        let r = msg(r#"{"jsonrpc":"2.0","id":9,"method":"resources/list"}"#);
        assert!(r.contains("termagent://guide"), "{}", r);
        let r = msg(
            r#"{"jsonrpc":"2.0","id":10,"method":"resources/read","params":{"uri":"termagent://guide"}}"#,
        );
        assert!(r.contains("contents"), "{}", r);
        let r = msg(
            r#"{"jsonrpc":"2.0","id":11,"method":"resources/read","params":{"uri":"termagent://nope"}}"#,
        );
        assert!(r.contains("-32002"), "{}", r);
        let r = msg(r#"{"jsonrpc":"2.0","id":12,"method":"prompts/list"}"#);
        assert!(r.contains("\"prompts\""), "{}", r);
    }

    #[test]
    fn mcp_fill_file_reference_is_refused() {
        // Same hard rule as serve: no local-file fills from a remote caller.
        let r = msg(
            r#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"fetch","arguments":{"html":"<form><input name=q id=q><input type=submit value=go></form>","fills":{"C1":"@/etc/passwd"}}}}"#,
        );
        assert!(r.contains("\"isError\":true"), "{}", r);
        assert!(r.contains("local file"), "{}", r);
    }

    #[test]
    fn mcp_search_requires_query() {
        let r = msg(
            r#"{"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"search","arguments":{}}}"#,
        );
        assert!(r.contains("\"isError\":true"), "{}", r);
    }
}
