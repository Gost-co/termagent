//! MCP (Model Context Protocol) server over stdio, so agents can plug
//! TermAgent in natively instead of shelling out to the CLI: an MCP
//! host (Claude Code, Claude Desktop, Cursor, ...) launches
//! `termagent mcp` and speaks newline-delimited JSON-RPC 2.0 to it.
//!
//! Transport notes: stdout carries ONLY JSON-RPC messages (one per
//! line); diagnostics go to stderr. Requests are handled sequentially
//! (a fetch is a blocking network call anyway).
//!
//! Tools: `fetch_url` (fetch + extract one page), `parse_html`
//! (extract HTML the caller already has, no network), `search_web`
//! (optionally opening a result inline) and `source_search` (search +
//! parallel-open top hits under one token budget). All of them funnel
//! into the same pipeline as the CLI/`serve` modes, so output formats,
//! budgets, hidden-text filtering and error shapes match exactly.
//! Tool results carry the JSON payload twice: as a text content block
//! (readable by every client) and as `structuredContent` (newer
//! clients). Execution failures are reported as `isError: true`
//! results; protocol-level problems as JSON-RPC errors.

use crate::fetch::{make_agent, Request};
use crate::util::json_str;
use crate::{build_sources, execute_fetch, fetch_page, gather_sources, render_output, render_search, render_source, search_results, source_page, FetchParams, SCHEMA, VERSION};
use std::io::{BufRead, Write};

const SUPPORTED_PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL: &str = "2025-03-26";
const INSTRUCTIONS: &str = "TermAgent extracts the readable web as token-budgeted JSON: recon with outline_only, then read with max_tokens/query/section/chunk. Link refs [L#] resolve via links[]; form controls have C# ids. Hidden text is filtered and JavaScript is never executed.";

// ------------------------------------------------------------------ JSON

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_usize(&self) -> Option<usize> {
        match self {
            Json::Num(raw) => raw.parse::<f64>().ok().filter(|n| *n >= 0.0).map(|n| n as usize),
            Json::Str(s) => s.trim().parse::<usize>().ok(),
            _ => None,
        }
    }
    fn serialize(&self) -> String {
        match self {
            Json::Null => "null".to_string(),
            Json::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Json::Num(raw) => raw.clone(),
            Json::Str(s) => json_str(s),
            Json::Arr(a) => format!("[{}]", a.iter().map(|v| v.serialize()).collect::<Vec<_>>().join(",")),
            Json::Obj(m) => format!(
                "{{{}}}",
                m.iter().map(|(k, v)| format!("{}:{}", json_str(k), v.serialize())).collect::<Vec<_>>().join(",")
            ),
        }
    }
}

struct JsonParser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

fn parse_json(text: &str) -> Result<Json, String> {
    let mut p = JsonParser { s: text, b: text.as_bytes(), i: 0 };
    p.skip_ws();
    let v = p.value(0)?;
    p.skip_ws();
    if p.i < p.b.len() {
        return Err(format!("trailing characters at byte {}", p.i));
    }
    Ok(v)
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > 200 {
            return Err("nesting too deep".to_string());
        }
        if self.i >= self.b.len() {
            return Err("unexpected end of input".to_string());
        }
        match self.b[self.i] {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => Ok(Json::Str(self.string()?)),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            c => Err(format!("unexpected byte {:?} at {}", c as char, self.i)),
        }
    }
    fn literal(&mut self, lit: &str, v: Json) -> Result<Json, String> {
        if self.s[self.i..].starts_with(lit) {
            self.i += lit.len();
            Ok(v)
        } else {
            Err(format!("invalid literal at {}", self.i))
        }
    }
    fn number(&mut self) -> Result<Json, String> {
        let start = self.i;
        while self.i < self.b.len() && matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
            self.i += 1;
        }
        let raw = &self.s[start..self.i];
        if raw.parse::<f64>().is_err() {
            return Err(format!("invalid number {:?} at {}", raw, start));
        }
        Ok(Json::Num(raw.to_string()))
    }
    fn hex4(&mut self) -> Result<u32, String> {
        if self.i + 4 > self.b.len() {
            return Err("truncated \\u escape".to_string());
        }
        let h = &self.s[self.i..self.i + 4];
        let v = u32::from_str_radix(h, 16).map_err(|_| format!("invalid \\u escape {:?}", h))?;
        self.i += 4;
        Ok(v)
    }
    fn string(&mut self) -> Result<String, String> {
        // assumes current byte is '"'
        self.i += 1;
        let mut out = String::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            match c {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.i += 1;
                    if self.i >= self.b.len() {
                        return Err("truncated escape".to_string());
                    }
                    let e = self.b[self.i] as char;
                    self.i += 1;
                    match e {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{0008}'),
                        'f' => out.push('\u{000C}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let hi = self.hex4()?;
                            if (0xD800..0xDC00).contains(&hi) {
                                // high surrogate: expect a following \uXXXX low surrogate
                                if self.i + 1 < self.b.len() && self.b[self.i] == b'\\' && self.b[self.i + 1] == b'u' {
                                    self.i += 2;
                                    let lo = self.hex4()?;
                                    let cp = 0x10000 + ((hi - 0xD800) << 10) + lo.saturating_sub(0xDC00);
                                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                } else {
                                    out.push('\u{FFFD}');
                                }
                            } else {
                                out.push(char::from_u32(hi).unwrap_or('\u{FFFD}'));
                            }
                        }
                        _ => return Err(format!("invalid escape \\{} at {}", e, self.i)),
                    }
                }
                _ => {
                    let ch = self.s[self.i..].chars().next().ok_or("truncated string")?;
                    out.push(ch);
                    self.i += ch.len_utf8();
                }
            }
        }
        Err("unterminated string".to_string())
    }
    fn array(&mut self, depth: usize) -> Result<Json, String> {
        self.i += 1; // '['
        let mut out = Vec::new();
        self.skip_ws();
        if self.i < self.b.len() && self.b[self.i] == b']' {
            self.i += 1;
            return Ok(Json::Arr(out));
        }
        loop {
            self.skip_ws();
            out.push(self.value(depth + 1)?);
            self.skip_ws();
            if self.i >= self.b.len() {
                return Err("unterminated array".to_string());
            }
            match self.b[self.i] {
                b',' => self.i += 1,
                b']' => {
                    self.i += 1;
                    return Ok(Json::Arr(out));
                }
                _ => return Err(format!("expected ',' or ']' at {}", self.i)),
            }
        }
    }
    fn object(&mut self, depth: usize) -> Result<Json, String> {
        self.i += 1; // '{'
        let mut out = Vec::new();
        self.skip_ws();
        if self.i < self.b.len() && self.b[self.i] == b'}' {
            self.i += 1;
            return Ok(Json::Obj(out));
        }
        loop {
            self.skip_ws();
            if self.i >= self.b.len() || self.b[self.i] != b'"' {
                return Err(format!("expected object key at {}", self.i));
            }
            let key = self.string()?;
            self.skip_ws();
            if self.i >= self.b.len() || self.b[self.i] != b':' {
                return Err(format!("expected ':' at {}", self.i));
            }
            self.i += 1;
            self.skip_ws();
            let val = self.value(depth + 1)?;
            out.push((key, val));
            self.skip_ws();
            if self.i >= self.b.len() {
                return Err("unterminated object".to_string());
            }
            match self.b[self.i] {
                b',' => self.i += 1,
                b'}' => {
                    self.i += 1;
                    return Ok(Json::Obj(out));
                }
                _ => return Err(format!("expected ',' or '}}' at {}", self.i)),
            }
        }
    }
}

// ------------------------------------------------------------- tool specs

const FETCH_PROPS: &str = r#""max_tokens":{"type":"integer","minimum":1,"description":"Token budget for returned content (chunk-aligned). Omit for the full page."},"outline_only":{"type":"boolean","description":"Headings only (~100 tokens). The recon step."},"links_only":{"type":"boolean","description":"Link table only, no page text."},"query":{"type":"string","description":"Return only excerpts around matches for this text."},"section":{"type":"string","description":"Return only the section under this heading."},"tables_only":{"type":"boolean","description":"Return only table lines."},"chunk":{"type":"integer","minimum":1,"description":"1-based chunk index."},"chunk_size":{"type":"integer","minimum":1,"default":1000,"description":"Tokens per chunk."},"full":{"type":"boolean","description":"Render the whole body including nav/footer chrome. Hidden subtrees are still dropped."},"diff":{"type":"boolean","description":"Only lines changed since the last fetch of this URL (per-URL diff cache)."},"no_links":{"type":"boolean","description":"Drop [L#] link refs and the link table (cheapest pure-text reading)."},"min":{"type":"boolean","description":"Minimum-token wire format instead of readable JSON (default: readable)."},"compact":{"type":"boolean","description":"Single-line compact JSON."},"structured_only":{"type":"boolean","description":"Return JSON-LD structured records only."},"tables_json":{"type":"boolean","description":"Include tables as JSON arrays (tables_data)."},"timeout":{"type":"integer","minimum":1,"description":"Fetch timeout in seconds (default 20)."},"no_cache":{"type":"boolean","description":"Bypass the conditional-request cache."}"#;

fn tools_list_json() -> String {
    let mut s = String::from(r#"{"tools":["#);
    s.push_str(r#"{"name":"fetch_url","description":"Fetch a URL and extract its readable content as JSON: title, markdown (links as [L#] refs resolved in links[]), outline, form controls (C# ids), token counts and saved_pct. Hidden text (display:none, aria-hidden, ...) is filtered; JavaScript is never executed. Workflow: recon with outline_only, then read with max_tokens, query, section or chunk.","inputSchema":{"type":"object","properties":{"url":{"type":"string","description":"The URL to fetch."},"#);
    s.push_str(FETCH_PROPS);
    s.push_str(r#"},"required":["url"],"additionalProperties":false}},"#);
    s.push_str(r#"{"name":"parse_html","description":"Extract readable content from HTML or markdown the caller already has (no network fetch), through the same pipeline as fetch_url. base_url resolves relative links.","inputSchema":{"type":"object","properties":{"html":{"type":"string","description":"HTML (or markdown/plain text) to extract."},"base_url":{"type":"string","description":"Base URL for resolving relative links. Default https://local.invalid/."},"#);
    s.push_str(FETCH_PROPS);
    s.push_str(r#"},"required":["html"],"additionalProperties":false}},"#);
    s.push_str(r#"{"name":"search_web","description":"Search the web and return lean results (ids R1..Rn). Pass open=N (1-based) to additionally fetch result N in the same call.","inputSchema":{"type":"object","properties":{"query":{"type":"string","description":"Search words (site: operators work)."},"max_results":{"type":"integer","minimum":1,"maximum":20,"default":5},"open":{"type":"integer","minimum":1,"description":"1-based result index to fetch and return instead of the list."},"engine":{"type":"string","enum":["auto","ddg","bing","marginalia"],"description":"Search engine (default auto)."},"min":{"type":"boolean","description":"Minimum-token wire format instead of readable JSON."}},"required":["query"],"additionalProperties":false}},"#);
    s.push_str(r#"{"name":"source_search","description":"Sourcing agent in one call: search the query, open the top N hits in parallel, and return matching excerpts under one total token budget.","inputSchema":{"type":"object","properties":{"query":{"type":"string","description":"Search words."},"top":{"type":"integer","minimum":1,"maximum":5,"default":3,"description":"How many top hits to open."},"max_tokens":{"type":"integer","minimum":1,"default":2000,"description":"Total token budget across all sources."},"min":{"type":"boolean","description":"Minimum-token wire format instead of readable JSON."}},"required":["query"],"additionalProperties":false}}"#);
    s.push_str("]}");
    s
}

// ------------------------------------------------------------- arguments

enum CallOutcome {
    Text(String),
    ToolError(String),
    InvalidParams(String),
}

fn arg_bool(args: &Json, key: &str) -> Result<bool, String> {
    match args.get(key) {
        None => Ok(false),
        Some(v) => v.as_bool().ok_or_else(|| format!("argument {:?} must be a boolean", key)),
    }
}

fn arg_usize(args: &Json, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v.as_usize().map(Some).ok_or_else(|| format!("argument {:?} must be a non-negative integer", key)),
    }
}

fn arg_string(args: &Json, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v.as_str().map(|s| Some(s.to_string())).ok_or_else(|| format!("argument {:?} must be a string", key)),
    }
}

/// Fetch/parse options shared by fetch_url and parse_html. Output is
/// always JSON: readable schema by default, min wire format with
/// `"min": true` (the CLI's piped default).
fn params_from_args(args: &Json) -> Result<FetchParams, String> {
    let mut p = FetchParams::default();
    p.format = "json".to_string();
    p.min = arg_bool(args, "min")?;
    p.full_json = !p.min;
    p.compact = arg_bool(args, "compact")?;
    p.tables_only = arg_bool(args, "tables_only")?;
    p.structured_only = arg_bool(args, "structured_only")?;
    p.tables_json = arg_bool(args, "tables_json")?;
    p.no_links = arg_bool(args, "no_links")?;
    p.diff = arg_bool(args, "diff")?;
    p.full = arg_bool(args, "full")?;
    p.links_only = arg_bool(args, "links_only")?;
    p.outline_only = arg_bool(args, "outline_only")?;
    p.no_cache = arg_bool(args, "no_cache")?;
    p.max_tokens = arg_usize(args, "max_tokens")?;
    p.chunk = arg_usize(args, "chunk")?;
    if let Some(n) = arg_usize(args, "chunk_size")? {
        if n == 0 {
            return Err("argument \"chunk_size\" must be >= 1".to_string());
        }
        p.chunk_size = n;
    }
    if let Some(n) = arg_usize(args, "timeout")? {
        p.timeout = n.max(1) as u64;
    }
    p.query = arg_string(args, "query")?;
    if let Some(sec) = arg_string(args, "section")? {
        p.sections.push(sec);
    }
    Ok(p)
}

fn error_text(url: &str, e: &str) -> String {
    format!(
        "{{\"schema\":{},\"tool\":\"termagent\",\"url\":{},\"error\":{}}}",
        SCHEMA,
        json_str(url),
        json_str(e)
    )
}

fn tool_fetch_url(args: &Json) -> CallOutcome {
    let url = match arg_string(args, "url") {
        Ok(Some(u)) if !u.trim().is_empty() => u,
        Ok(_) => return CallOutcome::InvalidParams("fetch_url: missing required string argument \"url\"".to_string()),
        Err(e) => return CallOutcome::InvalidParams(format!("fetch_url: {}", e)),
    };
    let mut params = match params_from_args(args) {
        Ok(p) => p,
        Err(e) => return CallOutcome::InvalidParams(format!("fetch_url: {}", e)),
    };
    params.url = url;
    match execute_fetch(&params) {
        Ok(out) => CallOutcome::Text(out),
        Err(e) => CallOutcome::ToolError(error_text(&params.url, &e)),
    }
}

fn tool_parse_html(args: &Json) -> CallOutcome {
    let html = match arg_string(args, "html").or_else(|_| arg_string(args, "content")) {
        Ok(Some(h)) => h,
        Ok(None) => {
            return CallOutcome::InvalidParams(
                "parse_html: missing required string argument \"html\"".to_string(),
            )
        }
        Err(e) => return CallOutcome::InvalidParams(format!("parse_html: {}", e)),
    };
    let mut params = match params_from_args(args) {
        Ok(p) => p,
        Err(e) => return CallOutcome::InvalidParams(format!("parse_html: {}", e)),
    };
    let base = match arg_string(args, "base_url").or_else(|_| arg_string(args, "base")) {
        Ok(Some(b)) => b,
        Ok(None) => "https://local.invalid/".to_string(),
        Err(e) => return CallOutcome::InvalidParams(format!("parse_html: {}", e)),
    };
    params.base = Some(base.clone());
    let (res, page) = source_page(&html, &base, &params, "paste");
    match render_output(&params, &res, &page, &[]) {
        Ok(out) => CallOutcome::Text(out),
        Err(e) => CallOutcome::ToolError(error_text("paste", &e)),
    }
}

fn base_search_params(args: &Json) -> Result<FetchParams, String> {
    let mut p = FetchParams::default();
    p.format = "json".to_string();
    p.min = arg_bool(args, "min")?;
    p.full_json = !p.min;
    Ok(p)
}

fn tool_search_web(args: &Json) -> CallOutcome {
    let query = match arg_string(args, "query") {
        Ok(Some(q)) if !q.trim().is_empty() => q,
        Ok(_) => return CallOutcome::InvalidParams("search_web: missing required string argument \"query\"".to_string()),
        Err(e) => return CallOutcome::InvalidParams(format!("search_web: {}", e)),
    };
    let params = match base_search_params(args) {
        Ok(p) => p,
        Err(e) => return CallOutcome::InvalidParams(format!("search_web: {}", e)),
    };
    let max = arg_usize(args, "max_results").ok().flatten().unwrap_or(5).clamp(1, 20);
    let engine = arg_string(args, "engine").ok().flatten().unwrap_or_default();
    let results = match search_results(&params, &query, max, &engine, 1) {
        Ok(r) => r,
        Err(e) => return CallOutcome::ToolError(error_text("", &e)),
    };
    if let Ok(Some(n)) = arg_usize(args, "open") {
        if n == 0 || n > results.len() {
            return CallOutcome::ToolError(error_text("", &format!("open {} out of range ({} results)", n, results.len())));
        }
        let mut p2 = params.clone();
        p2.url = results[n - 1].url.clone();
        let agent = make_agent(p2.timeout);
        return match fetch_page(&agent, &p2.url.clone(), &p2, &Request::get()) {
            Ok((res, page)) => match render_output(&p2, &res, &page, &[]) {
                Ok(out) => CallOutcome::Text(out),
                Err(e) => CallOutcome::ToolError(error_text(&p2.url, &e)),
            },
            Err(e) => CallOutcome::ToolError(error_text(&p2.url, &e)),
        };
    }
    CallOutcome::Text(render_search(&params, &query, &results))
}

fn tool_source_search(args: &Json) -> CallOutcome {
    let query = match arg_string(args, "query") {
        Ok(Some(q)) if !q.trim().is_empty() => q,
        Ok(_) => return CallOutcome::InvalidParams("source_search: missing required string argument \"query\"".to_string()),
        Err(e) => return CallOutcome::InvalidParams(format!("source_search: {}", e)),
    };
    let params = match base_search_params(args) {
        Ok(p) => p,
        Err(e) => return CallOutcome::InvalidParams(format!("source_search: {}", e)),
    };
    let top = arg_usize(args, "top").ok().flatten().unwrap_or(3).clamp(1, 5);
    let budget = arg_usize(args, "max_tokens").ok().flatten().unwrap_or(2000);
    match gather_sources(&params, &query, top) {
        Ok((pages, failed)) => {
            let items = build_sources(&query, pages, budget);
            if items.is_empty() {
                CallOutcome::ToolError(error_text("", &format!("no readable content from sources for {:?}", query)))
            } else {
                CallOutcome::Text(render_source(&params, &query, &items, failed))
            }
        }
        Err(e) => CallOutcome::ToolError(error_text("", &e)),
    }
}

// ------------------------------------------------------------ RPC plumbing

fn result_response(id: &Json, result_json: &str) -> String {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{}}}", id.serialize(), result_json)
}

fn error_response(id: &Json, code: i64, message: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":{},\"message\":{}}}}}",
        id.serialize(),
        code,
        json_str(message)
    )
}

fn tool_result_json(text: &str, is_error: bool) -> String {
    let mut s = format!("{{\"content\":[{{\"type\":\"text\",\"text\":{}}}]", json_str(text));
    if !is_error {
        if let Ok(v) = parse_json(text) {
            if matches!(v, Json::Obj(_)) {
                s.push_str(&format!(",\"structuredContent\":{}", v.serialize()));
            }
        }
    }
    s.push_str(if is_error { ",\"isError\":true}" } else { ",\"isError\":false}" });
    s
}

fn initialize_result(params: Option<&Json>) -> String {
    let client = params.and_then(|p| p.get("protocolVersion")).and_then(|v| v.as_str()).unwrap_or("");
    let version = if SUPPORTED_PROTOCOLS.contains(&client) { client } else { DEFAULT_PROTOCOL };
    format!(
        "{{\"protocolVersion\":{},\"capabilities\":{{\"tools\":{{\"listChanged\":false}}}},\"serverInfo\":{{\"name\":\"termagent\",\"title\":\"TermAgent\",\"version\":{}}},\"instructions\":{}}}",
        json_str(version),
        json_str(VERSION),
        json_str(INSTRUCTIONS)
    )
}

fn handle_object(obj: &Json) -> Vec<String> {
    let id = obj.get("id").cloned();
    let method = obj.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
    if method.is_empty() {
        return match &id {
            Some(idv) => vec![error_response(idv, -32600, "Invalid Request: missing method")],
            None => Vec::new(),
        };
    }
    let id = match id {
        Some(v) => v,
        None => return Vec::new(), // notification: never respond
    };
    let params = obj.get("params");
    match method.as_str() {
        "initialize" => vec![result_response(&id, &initialize_result(params))],
        "ping" => vec![result_response(&id, "{}")],
        "tools/list" => vec![result_response(&id, &tools_list_json())],
        "tools/call" => {
            let empty = Json::Obj(Vec::new());
            let params = params.unwrap_or(&empty);
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let args = params.get("arguments").unwrap_or(&empty);
            let outcome = match name {
                "fetch_url" => tool_fetch_url(args),
                "parse_html" => tool_parse_html(args),
                "search_web" => tool_search_web(args),
                "source_search" => tool_source_search(args),
                _ => {
                    return vec![error_response(
                        &id,
                        -32602,
                        &format!("Unknown tool: {:?}. Available: fetch_url, parse_html, search_web, source_search", name),
                    )]
                }
            };
            match outcome {
                CallOutcome::Text(t) => vec![result_response(&id, &tool_result_json(&t, false))],
                CallOutcome::ToolError(t) => vec![result_response(&id, &tool_result_json(&t, true))],
                CallOutcome::InvalidParams(m) => vec![error_response(&id, -32602, &m)],
            }
        }
        "resources/list" => vec![result_response(&id, r#"{"resources":[]}"#)],
        "resources/templates/list" => vec![result_response(&id, r#"{"resourceTemplates":[]}"#)],
        "prompts/list" => vec![result_response(&id, r#"{"prompts":[]}"#)],
        "logging/setLevel" => vec![result_response(&id, "{}")],
        other => vec![error_response(&id, -32601, &format!("Method not found: {}", other))],
    }
}

fn handle_value(v: &Json) -> Vec<String> {
    match v {
        Json::Arr(items) => items.iter().flat_map(handle_value).collect(),
        Json::Obj(_) => handle_object(v),
        _ => vec![error_response(&Json::Null, -32600, "Invalid Request: expected an object")],
    }
}

fn handle_line(line: &str) -> Vec<String> {
    match parse_json(line) {
        Ok(v) => handle_value(&v),
        Err(_) => vec![error_response(&Json::Null, -32700, "Parse error")],
    }
}

/// MCP server loop: newline-delimited JSON-RPC over stdio until EOF.
pub fn run() -> i32 {
    eprintln!("termagent {} MCP server ready (stdio)", VERSION);
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = std::io::stdout().lock();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF: the host hung up
            Ok(_) => {}
            Err(_) => break,
        }
        if line.trim().is_empty() {
            continue;
        }
        for resp in handle_line(line.trim()) {
            if stdout.write_all(resp.as_bytes()).is_err() || stdout.write_all(b"\n").is_err() || stdout.flush().is_err() {
                return 1;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, method: &str, params: &str) -> String {
        let line = format!(r#"{{"jsonrpc":"2.0","id":{},"method":{},"params":{}}}"#, id, json_str(method), params);
        let out = handle_line(&line);
        assert_eq!(out.len(), 1, "line: {}", line);
        out[0].clone()
    }

    #[test]
    fn json_parser_basics() {
        let v = parse_json(r#"{"a":[1,-2.5e3,true,null,"x\nA"],"b":{}}"#).unwrap();
        assert_eq!(v.get("a").unwrap().serialize(), r#"[1,-2.5e3,true,null,"x\nA"]"#);
        assert_eq!(parse_json(r#""\uD83D\uDE00""#).unwrap().as_str(), Some("😀"));
        assert!(parse_json("{").is_err());
        assert!(parse_json(r#"{"a":}"#).is_err());
        assert!(parse_json(&"[".repeat(500)).is_err()); // depth cap, no stack overflow
    }

    #[test]
    fn initialize_negotiates_protocol() {
        let r = call("1", "initialize", r#"{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}"#);
        assert!(r.contains(r#""protocolVersion":"2024-11-05""#), "{}", r);
        assert!(r.contains(r#""name":"termagent""#));
        let r = call(r#""abc""#, "initialize", r#"{"protocolVersion":"2999-01-01"}"#);
        assert!(r.contains(r#""id":"abc""#), "{}", r);
        assert!(r.contains(r#""protocolVersion":"2025-03-26""#), "{}", r);
    }

    #[test]
    fn notifications_get_no_response() {
        let out = handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        assert!(out.is_empty());
        let out = handle_line(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#);
        assert!(out.is_empty());
    }

    #[test]
    fn ping_tools_list_and_unknown_method() {
        assert!(call("7", "ping", "{}").contains(r#""result":{}"#));
        let r = call("2", "tools/list", "{}");
        for tool in ["fetch_url", "parse_html", "search_web", "source_search"] {
            assert!(r.contains(tool), "missing {} in {}", tool, r);
        }
        assert!(parse_json(&r).is_ok(), "tools/list response must be valid JSON");
        let r = call("3", "no/such/method", "{}");
        assert!(r.contains(r#""code":-32601"#), "{}", r);
        let r = handle_line("this is not json");
        assert_eq!(r.len(), 1);
        assert!(r[0].contains(r#""code":-32700"#), "{}", r[0]);
    }

    #[test]
    fn tools_call_validation_errors() {
        // missing required arguments: protocol errors, no network touched
        let r = call("1", "tools/call", r#"{"name":"fetch_url","arguments":{}}"#);
        assert!(r.contains(r#""code":-32602"#), "{}", r);
        let r = call("1", "tools/call", r#"{"name":"search_web","arguments":{"query":"  "}}"#);
        assert!(r.contains(r#""code":-32602"#), "{}", r);
        let r = call("1", "tools/call", r#"{"name":"nope_tool","arguments":{}}"#);
        assert!(r.contains(r#""code":-32602"#), "{}", r);
        let r = call("1", "tools/call", r#"{"name":"fetch_url","arguments":{"url":42}}"#);
        assert!(r.contains(r#""code":-32602"#), "{}", r);
    }

    #[test]
    fn tools_call_parse_html_offline() {
        let args = r#"{"name":"parse_html","arguments":{"html":"<html><head><title>T</title></head><body><article><h1>Head</h1><p>Visible body text with enough words to extract properly here.</p><p style=\"display:none\">SECRET hidden</p></article></body></html>"}}"#;
        let r = call("9", "tools/call", args);
        assert!(r.contains(r#""isError":false"#), "{}", r);
        assert!(r.contains("Visible body text"), "{}", r);
        assert!(r.contains("structuredContent"), "{}", r);
        assert!(!r.contains("SECRET hidden"), "{}", r);
        assert!(parse_json(&r).is_ok(), "response must be valid JSON");
    }
}
