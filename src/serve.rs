//! `serve` mode: a small threaded HTTP API exposing the fetch / search /
//! source / crawl pipeline to agents over TCP. Token-authenticated
//! (case-sensitive bearer token), Host/Origin validated, and SSRF-guarded
//! by default (`block_non_public`; `--serve-allow-private` opts back in).
//! Request bodies are strict: Content-Length validated, chunked refused,
//! JSON bodies fully parsed (never substring-mined).

use super::{
    build_sources, crawl_core, execute_fetch, gather_sources, looks_like_html, render_output,
    render_search, render_source, search_results, source_page, Cli, FetchParams, SCHEMA, VERSION,
};
use crate::fetch::validate_jar_name;
use crate::util::{json_str, pct_decode};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

// ---------------------------------------------------------------- serve

fn parse_query(qs: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        m.insert(pct_decode(k), pct_decode(v));
    }
    m
}

fn query_flag(q: &HashMap<String, String>, key: &str) -> bool {
    match q.get(key) {
        None => false,
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
    }
}

fn query_usize(q: &HashMap<String, String>, key: &str) -> Result<Option<usize>, String> {
    match q.get(key) {
        None => Ok(None),
        Some(v) => v
            .trim()
            .parse::<usize>()
            .map(Some)
            .map_err(|_| format!("bad request: {} must be a non-negative integer", key)),
    }
}

/// Split a `fill=` value on UNESCAPED commas, keeping escape sequences
/// intact for `unescape_fill` (the colon split happens on the raw pair,
/// where an escaped `\:` in the value part is preserved by the same
/// scan: the FIRST unescaped ':' separates ref from value).
fn split_fill_pairs(v: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    for c in v.chars() {
        if escaped {
            cur.push('\\');
            cur.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == ',' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    if escaped {
        cur.push('\\');
    }
    out.push(cur);
    out
}

/// Split "Ref:value" on the first UNESCAPED ':' (a ref never contains
/// one; values may, escaped). Returns the whole string when none found.
/// (Kept tiny on purpose; see split_fill_pairs.)
fn fill_split_once(pair: &str) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (idx, c) in pair.char_indices() {
        match c {
            '\\' => escaped = !escaped,
            ':' if !escaped => return Some((&pair[..idx], &pair[idx + 1..])),
            _ => escaped = false,
        }
    }
    None
}

/// Resolve fill escapes: `\,` -> `,`, `\:` -> `:`, `\\` -> `\`.
/// A backslash before any other character is kept literally.
fn unescape_fill(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(n @ (',' | ':' | '\\')) => out.push(n),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn params_from_query(
    base: &FetchParams,
    q: &HashMap<String, String>,
) -> Result<FetchParams, String> {
    let mut p = base.clone();
    if let Some(u) = q.get("url") {
        p.url = u.clone();
    }
    if let Some(f) = q.get("format") {
        p.format = f.clone();
    } else if p.format.is_empty() {
        p.format = "json".into();
    }
    p.max_tokens = query_usize(q, "max_tokens")?;
    p.chunk = query_usize(q, "chunk")?;
    // Serve mode: remotely supplied resource knobs are clamped so one
    // client cannot pin a worker (huge timeout), force unbounded memory
    // (max_bytes), or wedge chunking (chunk_size=1 over a huge page
    // yields millions of chunks). Operator CLI values are untouched —
    // this map only carries remote input.
    if let Some(n) = query_usize(q, "chunk_size")? {
        // 0 keeps its downstream meaning ("default 1000"); other values
        // clamp to [1, 100_000].
        p.chunk_size = if n == 0 { 0 } else { n.clamp(1, 100_000) };
    }
    if let Some(n) = query_usize(q, "timeout")? {
        p.timeout = (n as u64).clamp(1, 300);
    }
    if let Some(n) = query_usize(q, "max_bytes")? {
        p.max_bytes = n.clamp(1, 32 * 1024 * 1024);
    }
    if let Some(n) = query_usize(q, "depth")? {
        p.depth = n.min(5);
    }
    if let Some(n) = query_usize(q, "max_pages")? {
        p.max_pages = n.clamp(1, 200);
    }
    if let Some(v) = q.get("query") {
        p.query = Some(v.clone());
    }
    if q.contains_key("min") {
        p.min = query_flag(q, "min");
    }
    if q.contains_key("full_json") {
        p.full_json = query_flag(q, "full_json");
    }
    if q.contains_key("no_links") {
        p.no_links = query_flag(q, "no_links");
    }
    if let Some(v) = q.get("base") {
        p.base = Some(v.clone());
    }
    if let Some(v) = q.get("section") {
        // Comma-separated list mirrors repeated --section flags.
        p.sections = v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(v) = q.get("jar") {
        if v.is_empty() || v == "default" {
            p.jar = None;
        } else {
            p.jar = Some(v.clone());
        }
    }
    if let Some(name) = p.jar.as_deref() {
        validate_jar_name(name).map_err(|e| format!("bad request: {}", e))?;
    }
    p.tables_only = query_flag(q, "tables_only");
    if q.contains_key("compact") {
        p.compact = query_flag(q, "compact");
    } else if p.format == "json" {
        // API JSON defaults to minimum-token compact form.
        p.compact = true;
    }
    p.diff = query_flag(q, "diff");
    p.full = query_flag(q, "full");
    p.links_only = query_flag(q, "links_only");
    p.outline_only = query_flag(q, "outline_only");
    p.no_cache = query_flag(q, "no_cache");
    p.ignore_robots = query_flag(q, "ignore_robots");
    p.inline_links = query_flag(q, "inline_links");
    if query_flag(q, "no_images") {
        p.include_images = false;
    }
    if let Some(v) = q.get("click") {
        p.click = Some(v.clone());
    }
    if let Some(v) = q.get("submit") {
        p.submit = Some(v.clone());
    }
    if let Some(v) = q.get("fill") {
        // fill=C1:value,C2:value (comma separated, colon split).
        // A backslash escapes the separators (\, \: \\) so values may
        // contain literal commas/colons: fill=C1:a\,b\:c,C2:x.
        for pair in split_fill_pairs(v) {
            if let Some((k, val)) = fill_split_once(&pair) {
                p.fills.push((unescape_fill(k.trim()), unescape_fill(val)));
            }
        }
    }
    // JSON-body fills arrive as fill__<ref> keys (see handle_client)
    for (k, v) in q {
        if let Some(id) = k.strip_prefix("fill__") {
            p.fills.push((id.to_string(), v.clone()));
        }
    }
    // Stage 1.1: the serve API must never read local files. A fill value
    // starting with '@' is the CLI file-upload shorthand (build_form_submission
    // reads the file at that path). Reject it on every serve route (GET query,
    // POST form, JSON body) so a remote caller cannot use the serve API to
    // exfiltrate local files. CLI --fill keeps the '@path' upload behaviour.
    if let Some((id, _val)) = p.fills.iter().find(|(_, v)| v.starts_with('@')) {
        return Err(format!(
            "bad request: fill {} references a local file ('@'-prefixed value) which the serve API refuses; upload files via the CLI only",
            id
        ));
    }
    if p.full_json {
        // Explicit readable schema beats the API compact-by-default.
        p.compact = false;
    }
    Ok(p)
}

// ------------------------------------------------------------ strict JSON body reading (for POST /fetch)

/// Merge a JSON request body into the query map. The body must be
/// exactly one JSON object (`extract::parse_json_strict`): invalid JSON,
/// trailing garbage, repeated commas, or a non-object top level are an
/// error (caller answers 400). Fields keep the historical acceptance
/// matrix — strings for string params, numbers-or-numeric-strings for
/// numeric params, booleans-or-boolean-strings for flags, and a nested
/// "fills" object of string values (`fill__<ref>` keys). Lookup is by
/// parsed key, so a `"url"` inside a string value or a nested object can
/// never shadow the real top-level member.
pub(crate) fn serve_json_into_query(
    body: &str,
    query: &mut HashMap<String, String>,
) -> Result<(), String> {
    use crate::extract::JVal;
    let parsed =
        crate::extract::parse_json_strict(body).ok_or_else(|| "invalid JSON body".to_string())?;
    let obj = match &parsed {
        JVal::Obj(m) => m,
        _ => return Err("JSON body must be an object".to_string()),
    };
    let get = |key: &str| obj.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    for key in [
        "url", "format", "query", "section", "click", "submit", "fill", "q", "engine", "jar",
        "filter",
    ] {
        if let Some(JVal::Str(v)) = get(key) {
            query.entry(key.to_string()).or_insert_with(|| v.clone());
        }
    }
    for key in [
        "max_tokens",
        "chunk",
        "chunk_size",
        "timeout",
        "max_bytes",
        "max",
        "open",
        "top",
        "page",
        "depth",
        "max_pages",
    ] {
        // Accept numbers or numeric strings ("chunk":"999" ≡ ?chunk=999).
        let v = match get(key) {
            Some(JVal::Num(n)) => Some(n.clone()),
            Some(JVal::Str(s)) => Some(s.clone()),
            _ => None,
        };
        if let Some(v) = v {
            query.entry(key.to_string()).or_insert(v);
        }
    }
    for key in [
        "diff",
        "full",
        "links_only",
        "outline_only",
        "no_cache",
        "ignore_robots",
        "inline_links",
        "no_images",
        "compact",
        "tables_only",
        "min",
        "full_json",
        "no_links",
        "structured_only",
        "tables_json",
    ] {
        let v = match get(key) {
            Some(JVal::Bool(b)) => Some(b.to_string()),
            Some(JVal::Str(s)) => Some(s.clone()),
            _ => None,
        };
        if let Some(v) = v {
            query.entry(key.to_string()).or_insert(v);
        }
    }
    if let Some(JVal::Obj(fills)) = get("fills") {
        for (k, v) in fills {
            if let JVal::Str(sv) = v {
                query
                    .entry(format!("fill__{}", k))
                    .or_insert_with(|| sv.clone());
            }
        }
    }
    Ok(())
}

/// Map internal error strings to HTTP status: client errors (bad params,
/// invalid URL, unsupported scheme) are 400, everything else 502.
pub(crate) fn serve_error_code(e: &str) -> u16 {
    if e.starts_with("bad request:")
        || e.starts_with("invalid URL")
        || e.starts_with("unsupported scheme")
        || e.starts_with("missing ")
    {
        400
    } else {
        502
    }
}

fn http_response(code: u16, ctype: &str, body: &str) -> String {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        405 => "Method Not Allowed",
        403 => "Forbidden",
        404 => "Not Found",
        411 => "Length Required",
        413 => "Payload Too Large",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        code,
        reason,
        ctype,
        body.len(),
        body
    )
}

fn ndjson_body(lines: &[String]) -> String {
    let mut body = lines.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    body
}

const MAX_HTTP_BODY: usize = 1_000_000;
const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
#[cfg(test)]
const HEADER_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(not(test))]
const HEADER_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

/// Constant-time byte equality for token comparison: no early exit on
/// the first mismatching byte (length difference is folded into the
/// accumulator; serve tokens are fixed-length hex in practice).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u32;
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = if i < a.len() { a[i] } else { 0 };
        let y = if i < b.len() { b[i] } else { 0 };
        diff |= (x ^ y) as u32;
    }
    diff == 0
}

/// `serve` auth: when a token is configured, require it as
/// `Authorization: Bearer <t>` or `X-Termagent-Token: <t>`. The header
/// parser preserves value casing; only header NAMES are lowercased.
pub(crate) fn serve_token_ok(auth: &str, xtok: &str, expected: &str) -> bool {
    // The Authorization scheme "Bearer" is case-insensitive (RFC 7235),
    // but the token VALUE is compared case-sensitively (Stage 1.2 — it is
    // never lowercased, so "AbC" and "abc" are different tokens), in
    // constant time.
    let bearer = auth
        .split_once(' ')
        .and_then(|(scheme, rest)| {
            if scheme.eq_ignore_ascii_case("bearer") {
                Some(rest.trim())
            } else {
                None
            }
        })
        .unwrap_or("");
    (!bearer.is_empty() && ct_eq(bearer.as_bytes(), expected.as_bytes()))
        || (!xtok.trim().is_empty() && ct_eq(xtok.trim().as_bytes(), expected.as_bytes()))
}

/// Split a Host header value into (host, port). Handles IPv6 literals in
/// brackets (`[::1]:8787`) and a bare host with no port.
pub(crate) fn split_host_port(host_header: &str) -> (String, Option<u16>) {
    let h = host_header.trim();
    if let Some(rest) = h.strip_prefix('[') {
        // IPv6 literal: [addr] or [addr]:port
        if let Some(bracket_end) = rest.find(']') {
            let addr = &rest[..bracket_end];
            let after = &rest[bracket_end + 1..];
            let port = if let Some(p) = after.strip_prefix(':') {
                p.parse::<u16>().ok()
            } else {
                None
            };
            return (addr.to_string(), port);
        }
    }
    if let Some((h, p)) = h.rsplit_once(':') {
        // Only treat the last colon as host:port if the part after it is
        // a pure number (a bare IPv6 has no port and contains many colons).
        if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) {
            return (h.to_string(), p.parse::<u16>().ok());
        }
    }
    (h.to_string(), None)
}

/// True when a loopback host name/address is equivalent to the bound host.
/// Used to accept the common loopback aliases (127.0.0.1 / localhost / ::1)
/// regardless of which one the server was bound to.
fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Validate the Host header against the address the server is bound to.
/// Accepts the bound host (with its port) and, when the bound host is a
/// loopback address, the other loopback aliases. Rejects anything else —
/// this stops Host-header injection / DNS-rebinding at the HTTP layer.
pub(crate) fn host_header_ok(host_header: &str, bound_host: &str, bound_port: u16) -> bool {
    if host_header.trim().is_empty() {
        return false;
    }
    // Hostnames are case-insensitive (RFC 4343); header values otherwise
    // keep their casing (serve tokens are case-sensitive).
    let host_header = host_header.trim().to_ascii_lowercase();
    let bound_host = bound_host.trim().to_ascii_lowercase();
    let host_header = host_header.as_str();
    let bound_host = bound_host.as_str();
    let (h, port) = split_host_port(host_header);
    // A missing port means the default HTTP port (80).
    let port_ok = match port {
        Some(p) => p == bound_port,
        None => bound_port == 80,
    };
    if !port_ok {
        return false;
    }
    if h == bound_host {
        return true;
    }
    // Loopback alias equivalence: bound to one loopback name, client used
    // another (all resolve to the same local interface).
    if is_loopback_host(bound_host) && is_loopback_host(&h) {
        return true;
    }
    false
}

/// Validate a cross-site Origin header. Returns true when the Origin is
/// absent (non-browser client such as curl — allowed) or when it is
/// same-origin with the request's Host header (same scheme, host and port).
pub(crate) fn origin_ok(origin: &str, host_header: &str) -> bool {
    let origin = origin.trim();
    if origin.is_empty() {
        return true; // no Origin: not a browser cross-site request
    }
    // Origin = scheme://host[:port][/path...]
    let (scheme, without_scheme) = match origin.split_once("://") {
        Some((s, rest)) => (s.to_ascii_lowercase(), rest),
        None => return false,
    };
    // Serve mode is HTTP-only; an Origin on a different scheme is cross-origin.
    if scheme != "http" {
        return false;
    }
    let authority = without_scheme.split('/').next().unwrap_or("");
    let (oh, op) = split_host_port(authority);
    let (hh, hp) = split_host_port(host_header);
    oh.eq_ignore_ascii_case(&hh) && op == hp
}

/// Read one HTTP line with a hard cap (bytes). `Ok(None)` is a clean EOF;
/// `Err` is an I/O or UTF-8 decoding error and must not be confused with
/// the end of the header block. An overlong line yields the sentinel
/// "\u{1}TOO-LONG" so callers can answer 400 instead of buffering unbounded
/// attacker input.
fn arm_header_read(
    stream: &TcpStream,
    reader: &BufReader<TcpStream>,
    deadline: std::time::Instant,
) -> bool {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return false;
    }
    stream.set_read_timeout(Some(remaining)).is_ok()
        && reader.get_ref().set_read_timeout(Some(remaining)).is_ok()
}

fn read_line_capped(
    reader: &mut BufReader<TcpStream>,
    cap: u64,
) -> Result<Option<String>, std::io::Error> {
    let mut s = String::new();
    match reader.by_ref().take(cap).read_line(&mut s) {
        Ok(0) => Ok(None),
        Ok(_) => {
            if (s.len() as u64) >= cap && !s.ends_with('\n') {
                Ok(Some("\u{1}TOO-LONG".to_string()))
            } else {
                Ok(Some(s))
            }
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn handle_client(
    mut stream: TcpStream,
    base_params: FetchParams,
    bound_host: &str,
    bound_port: u16,
) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let header_deadline = std::time::Instant::now() + HEADER_READ_DEADLINE;
    if !arm_header_read(&stream, &reader, header_deadline) {
        let _ = stream.write_all(
            http_response(
                400,
                "application/json",
                "{\"error\":\"header read deadline exceeded\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let request_line = match read_line_capped(&mut reader, 8192) {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(_) => {
            let _ = stream.write_all(
                http_response(400, "application/json", "{\"error\":\"bad request\"}").as_bytes(),
            );
            return;
        }
    };
    if request_line == "\u{1}TOO-LONG" {
        let _ = stream.write_all(
            http_response(400, "application/json", "{\"error\":\"header too large\"}").as_bytes(),
        );
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        let _ = stream.write_all(
            http_response(400, "application/json", "{\"error\":\"bad request\"}").as_bytes(),
        );
        return;
    }
    let method = parts[0].to_string();
    let target = parts[1].to_string();
    let mut content_length: Option<usize> = None;
    let mut content_length_bad = false;
    let mut transfer_encoding_bad = false;
    let mut header_count: usize = 0;
    let mut content_type_hdr = String::new();
    let mut auth_hdr = String::new();
    let mut token_hdr = String::new();
    let mut host_hdr = String::new();
    let mut host_seen = false;
    let mut duplicate_host = false;
    let mut origin_hdr = String::new();
    loop {
        if !arm_header_read(&stream, &reader, header_deadline) {
            let _ = stream.write_all(
                http_response(
                    400,
                    "application/json",
                    "{\"error\":\"header read deadline exceeded\"}",
                )
                .as_bytes(),
            );
            return;
        }
        match read_line_capped(&mut reader, 8192) {
            Ok(None) => {
                let _ = stream.write_all(
                    http_response(400, "application/json", "{\"error\":\"bad request\"}")
                        .as_bytes(),
                );
                return;
            }
            Err(_) => {
                let _ = stream.write_all(
                    http_response(400, "application/json", "{\"error\":\"bad request\"}")
                        .as_bytes(),
                );
                return;
            }
            Ok(Some(h)) => {
                if h == "\u{1}TOO-LONG" {
                    let _ = stream.write_all(
                        http_response(400, "application/json", "{\"error\":\"header too large\"}")
                            .as_bytes(),
                    );
                    return;
                }
                let line = h.trim();
                if line.is_empty() {
                    break;
                }
                header_count += 1;
                if header_count > 256 {
                    let _ = stream.write_all(
                        http_response(400, "application/json", "{\"error\":\"too many headers\"}")
                            .as_bytes(),
                    );
                    return;
                }
                // Split on the FIRST ':': lowercase the header NAME only.
                // Values keep their original casing — the serve token is
                // compared case-sensitively, and lowercasing whole lines
                // (the old behaviour) silently accepted wrong-case tokens.
                // Host values are case-normalized at their comparison
                // sites (host_header_ok / origin_ok).
                let (name, value) = match line.split_once(':') {
                    Some((n, v)) => (n.trim().to_ascii_lowercase(), v.trim()),
                    None => {
                        let _ = stream.write_all(
                            http_response(400, "application/json", "{\"error\":\"bad request\"}")
                                .as_bytes(),
                        );
                        return;
                    }
                };
                match name.as_str() {
                    "content-length" => match value.parse::<usize>() {
                        Ok(n) => match content_length {
                            None => content_length = Some(n),
                            Some(prev) if prev != n => content_length_bad = true,
                            _ => {} // identical duplicate: harmless
                        },
                        Err(_) => content_length_bad = true,
                    },
                    "transfer-encoding" => {
                        if !value.eq_ignore_ascii_case("identity") {
                            transfer_encoding_bad = true;
                        }
                    }
                    "content-type" => content_type_hdr = value.to_string(),
                    "authorization" => auth_hdr = value.to_string(),
                    "x-termagent-token" => token_hdr = value.to_string(),
                    "host" => {
                        if host_seen {
                            duplicate_host = true;
                        } else {
                            host_seen = true;
                            host_hdr = value.to_string();
                        }
                    }
                    "origin" => origin_hdr = value.to_string(),
                    _ => {}
                }
            }
        }
    }
    // Header time is over; body reads receive a fresh I/O timeout rather
    // than inheriting the (possibly nearly expired) header budget.
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = reader.get_ref().set_read_timeout(Some(IO_TIMEOUT));
    if duplicate_host {
        let _ = stream.write_all(
            http_response(
                400,
                "application/json",
                "{\"error\":\"bad request: duplicate Host header\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if transfer_encoding_bad {
        // Only identity framing is supported. Reject every other coding,
        // not just the commonly seen chunked value.
        let _ = stream.write_all(
            http_response(
                501,
                "application/json",
                "{\"error\":\"transfer encoding not supported; send Content-Length\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if content_length_bad {
        let _ = stream.write_all(
            http_response(
                400,
                "application/json",
                "{\"error\":\"bad request: invalid or conflicting Content-Length\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let content_length: usize = content_length.unwrap_or(0);
    if let Some(tok) = base_params.serve_token.as_deref() {
        if !serve_token_ok(&auth_hdr, &token_hdr, tok) {
            let _ = stream.write_all(http_response(401, "application/json", "{\"error\":\"unauthorized: pass Authorization: Bearer <token> or X-Termagent-Token: <token>\"}").as_bytes());
            return;
        }
    }
    // Stage 1.2: validate Host and Origin. A missing/foreign Host (Host-header
    // injection, DNS-rebinding at the HTTP layer) or a cross-site Origin
    // (browser CSRF-style request) is rejected. Non-browser clients that send
    // no Origin are allowed.
    if !host_header_ok(&host_hdr, bound_host, bound_port) {
        let _ = stream.write_all(
            http_response(
                400,
                "application/json",
                "{\"error\":\"bad request: unexpected Host header\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if !origin_ok(&origin_hdr, &host_hdr) {
        let _ = stream.write_all(
            http_response(
                403,
                "application/json",
                "{\"error\":\"forbidden: cross-site Origin not allowed\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if method != "GET" && method != "POST" {
        let _ = stream.write_all(
            http_response(
                405,
                "application/json",
                "{\"error\":\"method not allowed\"}",
            )
            .as_bytes(),
        );
        return;
    }
    if content_length > MAX_HTTP_BODY {
        let _ = stream.write_all(
            http_response(
                413,
                "application/json",
                "{\"error\":\"request body too large\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
        let _ = stream.write_all(
            http_response(
                400,
                "application/json",
                "{\"error\":\"failed reading request body\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let body_str = String::from_utf8_lossy(&body_bytes).into_owned();

    let (path, qs) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };
    let mut query = parse_query(&qs);
    let mut paste_source: Option<String> = None;
    if method == "POST" && !body_str.is_empty() {
        let trimmed = body_str.trim_start();
        if trimmed.starts_with('<')
            || (content_type_hdr.to_ascii_lowercase().contains("text/html")
                && looks_like_html(&body_str))
        {
            // Pasted page source (agent paste API): extract like `paste`.
            paste_source = Some(body_str.clone());
        } else if trimmed.starts_with('{') {
            // JSON body: strict-parse the whole document and merge the
            // known fields by parsed key. Invalid JSON (or a non-object
            // top level) is a 400 — never a substring guess.
            if let Err(e) = serve_json_into_query(&body_str, &mut query) {
                let _ = stream.write_all(
                    http_response(
                        400,
                        "application/json",
                        &format!("{{\"error\":{}}}", json_str(&e)),
                    )
                    .as_bytes(),
                );
                return;
            }
        } else {
            for (k, v) in parse_query(&body_str) {
                query.entry(k).or_insert(v);
            }
        }
    }
    // Form submission is state-changing (it POSTs data to a remote site);
    // a GET request must never trigger it. Reject GET /fetch with submit=<ref>.
    if method == "GET" && query.contains_key("submit") {
        let _ = stream.write_all(
            http_response(
                405,
                "application/json",
                "{\"error\":\"submit requires POST\"}",
            )
            .as_bytes(),
        );
        return;
    }
    let (code, ctype, resp_body): (u16, &str, String) = if path == "/health" {
        (
            200,
            "application/json",
            format!(
                "{{\"ok\":true,\"tool\":\"termagent\",\"schema\":{},\"version\":\"{}\"}}",
                SCHEMA, VERSION
            ),
        )
    } else if path == "/" {
        (
            200,
            "text/plain; charset=utf-8",
            "termagent — terminal browser for AI agents\n\nGET /health\nGET /fetch?url=<url>&format=json|md|text&max_tokens=<n>&chunk=<k>&query=<text>&section=<heading>&tables_only=1&diff=1&compact=1&min=1&full_json=1&no_links=1&links_only=1&outline_only=1&click=<L#>&submit=<C#>&fill=C1:value\nPOST /fetch (form body, JSON {\"url\":...}, or pasted HTML via Content-Type: text/html)\nGET /search?q=<words>&max=<n>&open=<R#>\nGET /source?q=<words>&top=<n>&max_tokens=<n>\n".to_string(),
        )
    } else if path == "/fetch" && paste_source.is_some() {
        let src = paste_source.as_deref().unwrap_or("");
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(p) => {
                let base = p
                    .base
                    .clone()
                    .unwrap_or_else(|| "https://local.invalid/".to_string());
                let (res, page) = source_page(src, &base, &p, "paste");
                let mut rp = p.clone();
                rp.url = "paste".to_string();
                match render_output(&rp, &res, &page, &[]) {
                    Ok(out) => {
                        let ct = if rp.format == "json" {
                            "application/json"
                        } else if rp.format == "text" {
                            "text/plain; charset=utf-8"
                        } else {
                            "text/markdown; charset=utf-8"
                        };
                        (200, ct, out)
                    }
                    Err(e) => (
                        serve_error_code(&e),
                        "application/json",
                        format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
                    ),
                }
            }
        }
    } else if path == "/fetch" {
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(p) => {
                if p.url.is_empty() {
                    (
                        400,
                        "application/json",
                        "{\"error\":\"missing url\"}".to_string(),
                    )
                } else {
                    match execute_fetch(&p) {
                        Ok(out) => {
                            let ct = if p.format == "json" {
                                "application/json"
                            } else if p.format == "text" {
                                "text/plain; charset=utf-8"
                            } else {
                                "text/markdown; charset=utf-8"
                            };
                            (200, ct, out)
                        }
                        Err(e) => {
                            let code = serve_error_code(&e);
                            (
                                code,
                                "application/json",
                                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
                            )
                        }
                    }
                }
            }
        }
    } else if path == "/search" {
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(p) => {
                let q = query.get("q").cloned().unwrap_or_default();
                if q.is_empty() {
                    (
                        400,
                        "application/json",
                        "{\"schema\":1,\"error\":\"missing q\"}".to_string(),
                    )
                } else {
                    let max: usize = query
                        .get("max")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(10)
                        .clamp(1, 20);
                    match search_results(
                        &p,
                        &q,
                        max,
                        query.get("engine").map(|s| s.as_str()).unwrap_or(""),
                        query.get("page").and_then(|v| v.parse().ok()).unwrap_or(1),
                    ) {
                        Err(e) => (
                            serve_error_code(&e),
                            "application/json",
                            format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
                        ),
                        Ok(results) => {
                            let open_raw = query.get("open");
                            let open_n = open_raw.and_then(|v| v.parse::<usize>().ok());
                            let open_bad = open_raw.is_some() && open_n.is_none();
                            let ct = if p.format == "text" {
                                "text/plain; charset=utf-8"
                            } else if p.format == "md" {
                                "text/markdown; charset=utf-8"
                            } else {
                                "application/json"
                            };
                            if open_bad
                                || open_n.map(|n| n == 0 || n > results.len()).unwrap_or(false)
                            {
                                (400, "application/json", format!("{{\"schema\":{},\"error\":\"open out of range ({} results)\"}}", SCHEMA, results.len()))
                            } else if let Some(n) = open_n {
                                let mut p2 = p.clone();
                                p2.url = results[n - 1].url.clone();
                                match execute_fetch(&p2) {
                                    Ok(out) => (200, ct, out),
                                    Err(e) => (
                                        serve_error_code(&e),
                                        "application/json",
                                        format!(
                                            "{{\"schema\":{},\"error\":{}}}",
                                            SCHEMA,
                                            json_str(&e)
                                        ),
                                    ),
                                }
                            } else {
                                (200, ct, render_search(&p, &q, &results))
                            }
                        }
                    }
                }
            }
        }
    } else if path == "/source" {
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(p) => {
                let q = query.get("q").cloned().unwrap_or_default();
                if q.is_empty() {
                    (
                        400,
                        "application/json",
                        "{\"schema\":1,\"error\":\"missing q\"}".to_string(),
                    )
                } else {
                    let top: usize = query
                        .get("top")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(3)
                        .clamp(1, 5);
                    let budget = p.max_tokens.unwrap_or(2000);
                    match gather_sources(&p, &q, top) {
                        Err(e) => (
                            serve_error_code(&e),
                            "application/json",
                            format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
                        ),
                        Ok((pages, failed)) => {
                            let items = build_sources(&q, pages, budget);
                            let ct = if p.format == "text" {
                                "text/plain; charset=utf-8"
                            } else if p.format == "md" {
                                "text/markdown; charset=utf-8"
                            } else {
                                "application/json"
                            };
                            (200, ct, render_source(&p, &q, &items, failed))
                        }
                    }
                }
            }
        }
    } else if path == "/crawl" {
        match params_from_query(&base_params, &query) {
            Err(e) => (
                400,
                "application/json",
                format!("{{\"schema\":{},\"error\":{}}}", SCHEMA, json_str(&e)),
            ),
            Ok(mut p) => {
                let url = query.get("url").cloned().unwrap_or_default();
                if url.is_empty() {
                    (
                        400,
                        "application/json",
                        "{\"schema\":1,\"error\":\"missing url\"}".to_string(),
                    )
                } else {
                    if let Some(f) = query.get("filter") {
                        p.filters = f
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    }
                    // Serve mode buffers the NDJSON before answering:
                    // cap both the bytes held (4 MiB) and the wall-clock
                    // (120 s) so one client cannot grow memory or pin a
                    // worker with an endless crawl. (The CLI crawl streams
                    // to stdout and needs no cap.)
                    const CRAWL_SERVE_MAX_BYTES: usize = 4 * 1024 * 1024;
                    let crawl_deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(120);
                    let mut lines: Vec<String> = Vec::new();
                    let mut buffered: usize = 0;
                    let mut truncated = false;
                    crawl_core(&p, &url, Some(crawl_deadline), &mut |line: &str| {
                        if buffered + line.len() + 1 > CRAWL_SERVE_MAX_BYTES {
                            truncated = true;
                            return false;
                        }
                        buffered += line.len() + 1;
                        lines.push(line.to_string());
                        true
                    });
                    if truncated {
                        lines.push(format!(
                            "{{\"error\":\"crawl output truncated at {} bytes\"}}",
                            CRAWL_SERVE_MAX_BYTES
                        ));
                    } else if std::time::Instant::now() >= crawl_deadline {
                        lines.push("{\"error\":\"crawl timed out after 120s\"}".to_string());
                    }
                    (200, "application/x-ndjson", ndjson_body(&lines))
                }
            }
        }
    } else {
        (404, "application/json", "{\"error\":\"not found; routes: / /health /fetch?url=... /search?q=... /source?q=... /crawl?url=...\"}".to_string())
    };
    let _ = stream.write_all(http_response(code, ctype, &resp_body).as_bytes());
    let _ = stream.flush();
}

/// RAII decrement for the serve active-connection counter: dropping the
/// guard (normal return OR panic unwind) releases the slot, so a worker
/// that dies mid-request can never leak capacity.
struct ConnGuard(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Generate a random 256-bit serve token as 64 lowercase hex chars from
/// the OS CSPRNG (`/dev/urandom`). Returns None when no OS randomness is
/// available: the caller must then REFUSE to serve rather than fall back
/// to a predictable time/pid-derived token.
pub(crate) fn generate_serve_token() -> Option<String> {
    let mut buf = [0u8; 32];
    #[cfg(unix)]
    {
        use std::io::Read as _;
        let mut f = std::fs::File::open("/dev/urandom").ok()?;
        f.read_exact(&mut buf).ok()?;
    }
    #[cfg(not(unix))]
    {
        return None;
    }
    Some(buf.iter().fold(String::new(), |mut acc, b| {
        use std::fmt::Write as _;
        write!(acc, "{:02x}", b).unwrap();
        acc
    }))
}

pub(crate) fn run_serve(cli: &Cli) -> i32 {
    // Stage 1.2: a token is always required in serve mode. Resolve it
    // BEFORE binding or announcing anything: if the operator did not
    // supply one and the OS CSPRNG is unavailable, refuse to start —
    // a predictable token would be worse than no server. The token is
    // compared case-sensitively (it is NOT lowercased anywhere).
    let (serve_token, token_generated) = match cli.serve_token.as_deref() {
        Some(t) if !t.trim().is_empty() => (t.to_string(), false),
        _ => match generate_serve_token() {
            Some(t) => (t, true),
            None => {
                eprintln!("error: no --serve-token given and OS randomness (/dev/urandom) is unavailable; refusing to start serve with a predictable token. Pass --serve-token explicitly.");
                return 1;
            }
        },
    };
    let addr = format!("{}:{}", cli.host, cli.port);
    let listener = match std::net::TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error binding {}: {}", addr, e);
            return 1;
        }
    };
    // Actual bound port (matters when --port 0 lets the OS choose):
    // Host-header validation must use the port clients really reach.
    let bound = match listener.local_addr() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error reading bound address: {}", e);
            return 1;
        }
    };
    let bound_port = bound.port();
    eprintln!(
        "termagent serve listening on http://{} (bound to {}; agents: GET /health, GET /fetch?url=...&format=json; threaded, one connection per thread)",
        bound, cli.host
    );
    if token_generated {
        eprintln!(
            "serve token: no --serve-token given; generated a random one: {} (pass it as Authorization: Bearer <token> or X-Termagent-Token: <token>)",
            serve_token
        );
    }
    let is_local = matches!(cli.host.as_str(), "127.0.0.1" | "localhost" | "::1");
    if !is_local {
        eprintln!(
            "warning: binding {} exposes the fetch proxy to the network; ensure the serve token is secret and consider a firewall/reverse proxy.",
            cli.host
        );
    }
    let mut base_params = cli.params.clone();
    base_params.serve_token = Some(serve_token);
    // Stage 1.3: block loopback/private/link-local/ULA/unspecified by
    // default in serve mode; --serve-allow-private opts back in.
    if !cli.serve_allow_private {
        base_params.block_non_public = true;
    }
    let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(s) => s,
            Err(_) => continue,
        };
        // Atomic reservation (CAS): increment only below the cap; on
        // contention retry with the fresh value — no load-then-add race.
        let reserved = loop {
            let n = active.load(std::sync::atomic::Ordering::SeqCst);
            if n >= 64 {
                break false;
            }
            match active.compare_exchange(
                n,
                n + 1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                Ok(_) => break true,
                Err(_) => continue,
            }
        };
        if !reserved {
            let _ = stream.write_all(
                http_response(503, "application/json", "{\"error\":\"too busy\"}").as_bytes(),
            );
            continue;
        }
        let bp = base_params.clone();
        let counter = active.clone();
        let bh = cli.host.clone();
        std::thread::spawn(move || {
            // RAII: the slot is released when the guard drops — including
            // on panic unwind — never by a manual decrement that a dead
            // thread could skip.
            let _guard = ConnGuard(counter);
            handle_client(stream, bp, bh.as_str(), bound_port);
        });
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_status_uses_internal_server_error_reason() {
        let response = http_response(599, "text/plain", "x");
        assert!(
            response.starts_with("HTTP/1.1 599 Internal Server Error\r\n"),
            "response: {}",
            response
        );
    }

    #[test]
    fn ndjson_nonempty_output_ends_with_newline() {
        assert_eq!(ndjson_body(&[]), "");
        assert_eq!(
            ndjson_body(&["{\"a\":1}".to_string(), "{\"b\":2}".to_string()]),
            "{\"a\":1}\n{\"b\":2}\n"
        );
    }
}
