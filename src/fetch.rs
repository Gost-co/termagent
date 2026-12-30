//! HTTP(S) fetching written for this project: manual redirect following,
//! conditional requests (ETag / Last-Modified), a tiny on-disk cache, a
//! per-host cookie jar, robots.txt compliance, and charset decoding.
//! The only external code is `ureq` used as the TLS/HTTP transport.

use crate::util::{
    charset_param, decode_charset, fnv_hex, origin_of, parse_url, resolve_url, sniff_charset,
    strip_fragment,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct FetchOpts {
    pub timeout_secs: u64,
    pub user_agent: String,
    pub cache_dir: Option<PathBuf>,
    pub no_cache: bool,
    pub ignore_robots: bool,
    pub max_bytes: usize,
    /// When true, fetch refuses any host that is (or resolves to) a
    /// non-public address: loopback, private, link-local, unique-local
    /// (ULA) or unspecified, including IPv4-mapped IPv6. Used by `serve`
    /// as the SSRF guard. CLI fetches leave this off so local test
    /// servers keep working.
    pub block_non_public: bool,
    /// Named session jar (None = default per-host jar). Cookies persist
    /// across processes for multi-step authenticated flows.
    pub jar: Option<String>,
}

impl Default for FetchOpts {
    fn default() -> Self {
        FetchOpts {
            timeout_secs: 20,
            user_agent: "termagent/1.11.0 (AI-agent terminal browser; +https://github.com/Gost-co/termagent)".to_string(),
            cache_dir: None,
            no_cache: false,
            ignore_robots: false,
            max_bytes: 8 * 1024 * 1024,
            block_non_public: false,
            jar: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String, // GET or POST
    pub body: Option<Vec<u8>>,
    pub content_type: Option<String>,
}

impl Request {
    pub fn get() -> Self {
        Request {
            method: "GET".into(),
            body: None,
            content_type: None,
        }
    }
    pub fn post_form(body: String) -> Self {
        Request {
            method: "POST".into(),
            body: Some(body.into_bytes()),
            content_type: Some("application/x-www-form-urlencoded".into()),
        }
    }
    pub fn post_raw(body: Vec<u8>, content_type: String) -> Self {
        Request {
            method: "POST".into(),
            body: Some(body),
            content_type: Some(content_type),
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct FetchResult {
    pub requested_url: String,
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub body: String,
    pub body_bytes: Vec<u8>,
    pub from_cache: bool,
    pub elapsed_ms: u128,
    pub redirects: usize,
}

pub fn make_agent(timeout_secs: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(timeout_secs.max(1)))
        .timeout_read(Duration::from_secs(timeout_secs.max(1)))
        .timeout_write(Duration::from_secs(timeout_secs.max(10)))
        .redirects(0) // we follow redirects ourselves so final_url is exact
        .max_idle_connections(8)
        .max_idle_connections_per_host(4)
        .user_agent("termagent/1.11.0 (AI-agent terminal browser; no-js)")
        .build()
}

pub fn default_cache_dir() -> PathBuf {
    if let Ok(x) = std::env::var("XDG_CACHE_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("termagent");
        }
    }
    if let Ok(h) = std::env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h).join(".cache").join("termagent");
        }
    }
    PathBuf::from(".termagent-cache")
}

struct CacheMeta {
    url: String,
    final_url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    content_type: String,
    status: u16,
}

fn meta_path(dir: &Path, url: &str) -> PathBuf {
    dir.join(format!("{}.meta", fnv_hex(url)))
}
fn body_path(dir: &Path, url: &str) -> PathBuf {
    dir.join(format!("{}.body", fnv_hex(url)))
}

fn read_meta(dir: &Path, url: &str) -> Option<CacheMeta> {
    let txt = std::fs::read_to_string(meta_path(dir, url)).ok()?;
    let mut m = CacheMeta {
        url: String::new(),
        final_url: String::new(),
        etag: None,
        last_modified: None,
        content_type: String::new(),
        status: 200,
    };
    for line in txt.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k {
                "url" => m.url = v.to_string(),
                "final_url" => m.final_url = v.to_string(),
                "etag" => m.etag = Some(v.to_string()),
                "last_modified" => m.last_modified = Some(v.to_string()),
                "content_type" => m.content_type = v.to_string(),
                "status" => m.status = v.parse().unwrap_or(200),
                _ => {}
            }
        }
    }
    if m.url == url {
        Some(m)
    } else {
        None
    }
}

fn write_meta(dir: &Path, url: &str, m: &CacheMeta) {
    let _ = std::fs::create_dir_all(dir);
    let mut s = String::new();
    s.push_str(&format!("url={}\n", url));
    s.push_str(&format!("final_url={}\n", m.final_url));
    if let Some(e) = &m.etag {
        s.push_str(&format!("etag={}\n", e));
    }
    if let Some(l) = &m.last_modified {
        s.push_str(&format!("last_modified={}\n", l));
    }
    s.push_str(&format!("content_type={}\n", m.content_type));
    s.push_str(&format!("status={}\n", m.status));
    let _ = std::fs::write(meta_path(dir, url), s);
}

// ------------------------------------------------------------ cookies

fn jar_name_valid(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn cookie_file(dir: &Path, jar: Option<&str>) -> PathBuf {
    match jar {
        Some(n) if jar_name_valid(n) => dir.join("jars").join(format!("{}.tsv", n)),
        _ => dir.join("cookies.tsv"),
    }
}

/// Delete a jar's cookies (logout). Returns true if a file was removed.
pub fn clear_jar(dir: &Path, jar: Option<&str>) -> bool {
    std::fs::remove_file(cookie_file(dir, jar)).is_ok()
}

/// A single stored cookie with its RFC 6265 attributes that affect sending.
#[derive(Debug, Clone)]
struct StoredCookie {
    host: String,
    name: String,
    value: String,
    /// `Secure` attribute: only send over HTTPS.
    secure: bool,
    /// `Path` attribute: only send to matching request paths.
    path: String,
}

/// Parse a `Set-Cookie` header into name/value plus the attributes we track.
/// Only the attributes that change whether/where a cookie is sent are
/// captured; HttpOnly, SameSite, Max-Age, Expires affect other layers.
fn parse_set_cookie(header: &str) -> Option<(String, String, bool, String)> {
    let parts: Vec<&str> = header.split(';').collect();
    let first = parts[0].trim();
    if first.is_empty() || !first.contains('=') {
        return None;
    }
    let (name, value) = match first.split_once('=') {
        Some((n, v)) => (n.trim().to_string(), v.trim().to_string()),
        None => return None,
    };
    if name.is_empty() {
        return None;
    }
    let mut secure = false;
    let mut cookie_path = "/".to_string();
    for attr in &parts[1..] {
        let attr = attr.trim();
        let (k, v) = match attr.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim()),
            None => (attr.to_ascii_lowercase(), ""),
        };
        match k.as_str() {
            "secure" => secure = true,
            "path" if !v.is_empty() => cookie_path = v.to_string(),
            _ => {}
        }
    }
    Some((name, value, secure, cookie_path))
}

/// Path-match per RFC 6265 §5.1.4: a request path matches a cookie path when
/// the cookie path is a prefix of the request path, and either the cookie
/// path ends in `/` or the next character in the request path is also `/`.
fn path_matches(cookie_path: &str, request_path: &str) -> bool {
    if cookie_path.is_empty() || cookie_path == "/" {
        return true;
    }
    if let Some(rest) = request_path.strip_prefix(cookie_path) {
        // Identical paths match (rest is empty); otherwise the cookie-path
        // must end in '/' or the next request character must be '/'.
        return rest.is_empty() || cookie_path.ends_with('/') || rest.starts_with('/');
    }
    false
}

/// Load cookies for a host that match the given scheme and request path.
/// `scheme` is `"https"` or `"http"`; `Secure` cookies are only returned for
/// HTTPS. Returns the Cookie header value (`name=value; ...`).
fn load_cookies(
    dir: &Path,
    host: &str,
    scheme: &str,
    request_path: &str,
    jar: Option<&str>,
) -> String {
    let txt = match std::fs::read_to_string(cookie_file(dir, jar)) {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    let is_https = scheme.eq_ignore_ascii_case("https");
    let mut pairs: Vec<String> = Vec::new();
    for line in txt.lines() {
        if line.is_empty() {
            continue;
        }
        // New format: host\tname\tvalue\tsecure\tpath
        // Old format (pre-stage2): host\tname=value  — treated as non-secure, path "/".
        let fields: Vec<&str> = line.split('\t').collect();
        let (chost, cname, cvalue, csecure, cpath) = if fields.len() >= 5 {
            (
                fields[0],
                fields[1],
                fields[2],
                fields[3] == "1",
                fields[4].to_string(),
            )
        } else if fields.len() == 2 {
            // Legacy: host\tname=value
            let (n, v) = match fields[1].split_once('=') {
                Some((n, v)) => (n, v),
                None => continue,
            };
            (fields[0], n, v, false, "/".to_string())
        } else {
            continue;
        };
        if chost == host || host.ends_with(&format!(".{}", chost)) {
            // Secure cookies must not cross to plain HTTP.
            if csecure && !is_https {
                continue;
            }
            if path_matches(&cpath, request_path) {
                pairs.push(format!("{}={}", cname, cvalue));
            }
        }
    }
    pairs.join("; ")
}

fn store_cookie(dir: &Path, host: &str, header: &str, jar: Option<&str>) {
    let (name, value, secure, path) = match parse_set_cookie(header) {
        Some(v) => v,
        None => return,
    };
    let path_file = cookie_file(dir, jar);
    let mut cookies: Vec<StoredCookie> = std::fs::read_to_string(&path_file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() >= 5 {
                Some(StoredCookie {
                    host: f[0].to_string(),
                    name: f[1].to_string(),
                    value: f[2].to_string(),
                    secure: f[3] == "1",
                    path: f[4].to_string(),
                })
            } else if f.len() == 2 {
                // Legacy line — drop it (will be replaced by the new entry).
                None
            } else {
                None
            }
        })
        .collect();
    // Replace any existing cookie with the same host+name.
    cookies.retain(|c| !(c.host == host && c.name == name));
    cookies.push(StoredCookie {
        host: host.to_string(),
        name,
        value,
        secure,
        path,
    });
    let out: String = cookies
        .iter()
        .map(|c| {
            format!(
                "{}\t{}\t{}\t{}\t{}",
                c.host, c.name, c.value, c.secure as u8, c.path
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let _ = std::fs::create_dir_all(dir);
    if let Some(parent) = path_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path_file, out);
    restrict_perms(&path_file);
}

/// Cookie files hold session credentials: owner-only (0600) on Unix, so
/// other users on a shared machine cannot read them.
#[cfg(unix)]
fn restrict_perms(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_perms(_path: &Path) {}

// ------------------------------------------------------------ robots.txt

fn robots_allows(
    agent: &ureq::Agent,
    url: &str,
    opts: &FetchOpts,
    cache_dir: Option<&Path>,
) -> bool {
    if opts.ignore_robots {
        return true;
    }
    let origin = origin_of(url);
    if origin.is_empty() {
        return true;
    }
    // cached robots file (re-fetched when missing; robots rarely changes)
    let robots_txt: String = if let Some(dir) = cache_dir {
        let p = dir.join(format!("robots-{}.txt", fnv_hex(&origin)));
        if let Ok(t) = std::fs::read_to_string(&p) {
            t
        } else {
            let fetched = fetch_robots(agent, &origin, opts);
            let _ = std::fs::create_dir_all(dir);
            // Write-then-rename so concurrent crawl workers never observe
            // (or interleave) a half-written robots.txt.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let tmp = dir.join(format!(
                "robots-{}.tmp{}-{}",
                fnv_hex(&origin),
                std::process::id(),
                nanos
            ));
            if std::fs::write(&tmp, &fetched).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
            fetched
        }
    } else {
        fetch_robots(agent, &origin, opts)
    };
    let parts = match parse_url(url) {
        Some(p) => p,
        None => return true,
    };
    let mut path_q = parts.path.clone();
    if let Some(q) = &parts.query {
        if !q.is_empty() {
            path_q.push('?');
            path_q.push_str(q);
        }
    }
    parse_robots(&robots_txt, &path_q)
}

/// Read up to `limit` bytes against an overall *deadline*. Ureq's
/// per-read timeout alone lets a drip-feeding server (a few bytes just
/// inside each read timeout) hold a fetch — and a serve/crawl worker —
/// indefinitely; `--timeout` is therefore enforced as a total budget
/// from fetch start. Returns (bytes, completed_cleanly). On abort the
/// reader thread stays blocked at most one ureq read-timeout, then
/// exits when its send fails.
fn read_until<R>(reader: R, limit: u64, deadline: std::time::Instant) -> (Vec<u8>, bool)
where
    R: std::io::Read + Send + 'static,
{
    use std::io::Read as _;
    let (tx, rx) = std::sync::mpsc::channel::<Option<Vec<u8>>>();
    std::thread::spawn(move || {
        let mut r = reader.take(limit);
        let mut chunk = [0u8; 8192];
        loop {
            match r.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(Some(chunk[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(None);
                    break;
                }
            }
        }
    });
    let mut buf: Vec<u8> = Vec::new();
    let mut ok = true;
    loop {
        let remain = deadline.saturating_duration_since(std::time::Instant::now());
        if remain.is_zero() {
            ok = false;
            break;
        }
        match rx.recv_timeout(remain) {
            Ok(Some(bytes)) => buf.extend_from_slice(&bytes),
            Ok(None) => {
                ok = false;
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                ok = false;
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    (buf, ok)
}

/// Compressed/unknown-encoded bodies that reach us raw decode to text
/// that is mostly C0/C1 control characters. Feeding that to the
/// extractor burns tokens on junk; report it honestly instead.
/// (Legitimate decoded text — any charset — has ~0 C0 controls.)
fn binary_junk_note(text: &str, nbytes: usize) -> Option<String> {
    let mut total = 0usize;
    let mut bad = 0usize;
    for c in text.chars() {
        total += 1;
        if c.is_control() && !matches!(c, '\t' | '\n' | '\r') {
            bad += 1;
        }
    }
    if total >= 64 && bad * 10 > total * 3 {
        Some(format!(
            "(binary or unsupported-encoded body — {} bytes; not decoded as text)",
            nbytes
        ))
    } else {
        None
    }
}

fn fetch_robots(agent: &ureq::Agent, origin: &str, opts: &FetchOpts) -> String {
    let url = format!("{}/robots.txt", origin);
    let req = agent.get(&url).set("User-Agent", &opts.user_agent);
    match req.call() {
        Ok(r) => {
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs(opts.timeout_secs.max(1));
            let (buf, _ok) = read_until(r.into_reader(), 64 * 1024, deadline);
            decode_charset(&buf, None)
        }
        Err(ureq::Error::Status(_, _)) => String::new(), // no robots file => allow
        Err(_) => String::new(),
    }
}

/// Small robots.txt evaluator: consecutive User-agent lines form one group;
/// the group naming this agent (termagent) wins over `*` regardless of order;
/// among equally specific groups rules merge. Prefix rules only, longest
/// match wins, Allow beats Disallow on a tie (RFC 9309 style).
fn parse_robots(txt: &str, path_q: &str) -> bool {
    struct Group {
        agents: Vec<String>,
        rules: Vec<(bool, String)>, // (allow?, prefix)
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut current: Option<Group> = None;
    for raw in txt.lines() {
        let line = match raw.split('#').next() {
            Some(l) => l.trim(),
            None => continue,
        };
        if line.is_empty() {
            continue;
        }
        let (k, v) = match line.split_once(':') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim()),
            None => continue,
        };
        match k.as_str() {
            "user-agent" => {
                let ua = v.to_ascii_lowercase();
                match &mut current {
                    Some(g) if g.rules.is_empty() => g.agents.push(ua),
                    _ => {
                        if let Some(g) = current.take() {
                            groups.push(g);
                        }
                        current = Some(Group {
                            agents: vec![ua],
                            rules: Vec::new(),
                        });
                    }
                }
            }
            "allow" | "disallow" => {
                if let Some(g) = &mut current {
                    if k == "allow" {
                        g.rules.push((true, v.to_string()));
                    } else if !v.is_empty() {
                        g.rules.push((false, v.to_string()));
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(g) = current.take() {
        groups.push(g);
    }
    let is_exact = |g: &Group| {
        g.agents
            .iter()
            .any(|a| a == "termagent" || a.starts_with("termagent"))
    };
    let mut rules: Vec<&(bool, String)> = Vec::new();
    let exact: Vec<&Group> = groups.iter().filter(|g| is_exact(g)).collect();
    if !exact.is_empty() {
        for g in exact {
            rules.extend(g.rules.iter());
        }
    } else {
        for g in groups.iter().filter(|g| g.agents.iter().any(|a| a == "*")) {
            rules.extend(g.rules.iter());
        }
    }
    let mut best_len: i64 = -1;
    let mut allowed = true;
    for (allow, prefix) in &rules {
        if path_q.starts_with(prefix.as_str()) {
            let l = prefix.len() as i64;
            if l > best_len || (l == best_len && *allow) {
                best_len = l;
                allowed = *allow;
            }
        }
    }
    allowed
}

/// True when an IP is not routable on the public internet and must be
/// blocked by the serve-mode SSRF guard. Covers:
///   * IPv4 loopback        127.0.0.0/8
///   * IPv4 private         10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
///   * IPv4 link-local      169.254.0.0/16  (cloud metadata lives here)
///   * IPv4 unspecified     0.0.0.0
///   * IPv6 loopback        ::1
///   * IPv6 unique-local    fc00::/7
///   * IPv6 link-local      fe80::/10
///   * IPv6 unspecified     ::
///   * IPv4-mapped IPv6     any ::ffff:a.b.c.d whose v4 is blocked above
///     IPv4 multicast/broadcast and the IPv6 multicast/other special ranges
///     are left alone: they are not SSRF targets a fetch can meaningfully
///     reach, and blocking them would risk false positives.
fn ip_is_non_public(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
            {
                return true;
            }
            // IPv4-mapped IPv6 (::ffff:a.b.c.d): re-check the embedded v4.
            if let Some(m) = v6.to_ipv4_mapped() {
                return ip_is_non_public(&std::net::IpAddr::V4(m));
            }
            false
        }
    }
}

/// True when a host is (or resolves to) a non-public address. Cloud
/// metadata endpoints (169.254.169.254 & friends) and loopback/private
/// hosts all live here, so `serve` uses this as its SSRF guard.
///
/// DNS-rebinding note: a hostname that resolves to a public IP at check
/// time can still rebound to a private IP by the time the connection is
/// made. This function is re-checked on every redirect hop in `fetch`
/// (and the connection itself resolves fresh), which closes the common
/// rebinding window; a fully airtight guard would pin the resolved IP
/// for the whole request, which ureq's transport does not expose here.
/// DNS failure does not block (the fetch itself will fail honestly).
fn host_is_non_public(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip_is_non_public(&ip);
    }
    use std::net::ToSocketAddrs;
    match (host, 0u16).to_socket_addrs() {
        Ok(mut addrs) => addrs.any(|a| ip_is_non_public(&a.ip())),
        Err(_) => false,
    }
}

// ------------------------------------------------------------ main fetch

pub fn fetch(
    agent: &ureq::Agent,
    url: &str,
    opts: &FetchOpts,
    req: &Request,
) -> Result<FetchResult, String> {
    let t0 = std::time::Instant::now();
    let clean_url = strip_fragment(url);
    let parts = parse_url(&clean_url).ok_or_else(|| format!("invalid URL: {}", url))?;
    if !matches!(parts.scheme.as_str(), "http" | "https") {
        return Err(format!(
            "unsupported scheme '{}' (only http/https)",
            parts.scheme
        ));
    }
    // Response-cache dir (off with --no-cache) vs cookie dir: sessions
    // must survive --no-cache fetches (logged-in flows re-fetch pages).
    let cookie_dir: Option<PathBuf> = opts.cache_dir.clone();
    let cache_dir: Option<PathBuf> = if opts.no_cache {
        None
    } else {
        Some(opts.cache_dir.clone().unwrap_or_else(default_cache_dir))
    };
    let is_get = req.method.eq_ignore_ascii_case("GET");

    if opts.block_non_public && host_is_non_public(&parts.host) {
        return Err(format!("blocked: {} resolves to a non-public address (serve SSRF guard; use --serve-allow-private to allow)", clean_url));
    }

    if !robots_allows(agent, &clean_url, opts, cache_dir.as_deref()) {
        return Err(format!(
            "blocked by {}robots.txt (use --ignore-robots to override)",
            parts.origin()
        ));
    }

    let cached: Option<CacheMeta> = if is_get {
        cache_dir.as_deref().and_then(|d| read_meta(d, &clean_url))
    } else {
        None
    };

    let mut current_url = clean_url.clone();
    let mut method = if is_get {
        "GET".to_string()
    } else {
        "POST".to_string()
    };
    let mut body: Option<Vec<u8>> = req.body.clone();
    let req_content_type = req.content_type.clone();
    let mut redirects = 0usize;

    for hop in 0..=10 {
        let host = parse_url(&current_url).map(|p| p.host).unwrap_or_default();
        // Re-check on every redirect hop: a hostname that resolves public
        // now could rebound to a private/metadata address on a later hop.
        if opts.block_non_public && host_is_non_public(&host) {
            return Err(format!("blocked: {} resolves to a non-public address (serve SSRF guard; use --serve-allow-private to allow)", current_url));
        }
        let mut r = match method.as_str() {
            "POST" => agent.post(&current_url),
            _ => agent.get(&current_url),
        };
        r = r.set("User-Agent", &opts.user_agent);
        // Ask for identity encoding unless gzip: keeps decoding simple/fast.
        r = r.set(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        );
        r = r.set("Accept-Encoding", "gzip, deflate");
        if is_get {
            // Send validators only to the URL they belong to: the cached
            // final_url, reached directly or after redirects. (Previously
            // they were sent only on hop 0 — the redirector — so redirected
            // pages were re-downloaded in full every time.)
            let validators = cached.as_ref().filter(|c| c.final_url == current_url);
            if let Some(etag) = validators.and_then(|c| c.etag.clone()) {
                r = r.set("If-None-Match", &etag);
            }
            if let Some(lm) = validators.and_then(|c| c.last_modified.clone()) {
                r = r.set("If-Modified-Since", &lm);
            }
        }
        if let Some(dir) = cookie_dir.as_deref() {
            // Parse scheme + path from the current (possibly redirected) URL
            // so Secure cookies are not sent over HTTP and Path matching works.
            let (scheme, req_path) = match parse_url(&current_url) {
                Some(p) => (p.scheme.clone(), p.path.clone()),
                None => ("https".to_string(), "/".to_string()),
            };
            let cookies = load_cookies(dir, &host, &scheme, &req_path, opts.jar.as_deref());
            if !cookies.is_empty() {
                r = r.set("Cookie", &cookies);
            }
        }
        let resp_result = match (&method, &body) {
            (m, Some(b)) if m == "POST" => r
                .set(
                    "Content-Type",
                    req_content_type
                        .as_deref()
                        .unwrap_or("application/x-www-form-urlencoded"),
                )
                .send_bytes(b),
            _ => r.call(),
        };

        let (status, resp) = match resp_result {
            Ok(resp) => (resp.status(), resp),
            Err(ureq::Error::Status(code, resp)) => (code, resp),
            Err(e) => {
                return Err(format!(
                    "network error fetching {}: {}",
                    current_url,
                    describe_ureq_error(&e)
                ));
            }
        };

        // cookies (every Set-Cookie header of the response, not just one)
        if let Some(dir) = cookie_dir.as_deref() {
            for sc in resp.all("Set-Cookie") {
                store_cookie(dir, &host, sc, opts.jar.as_deref());
            }
        }

        // 304: serve from cache (any hop — validators are only sent to the
        // cached final_url, so a 304 there is unambiguous)
        if status == 304 {
            if let (Some(dir), Some(meta)) = (cache_dir.as_deref(), cached.as_ref()) {
                if let Ok(mut body_bytes) = std::fs::read(body_path(dir, &clean_url)) {
                    // A smaller --max-bytes than the storing fetch must
                    // still cap what we use (network path caps at read).
                    if body_bytes.len() > opts.max_bytes {
                        body_bytes.truncate(opts.max_bytes);
                    }
                    let cs304 = charset_param(&meta.content_type);
                    let mut body304 = decode_charset(&body_bytes, cs304.as_deref());
                    if cs304.is_none() {
                        let head: String = body304.chars().take(3000).collect();
                        if let Some(cs) = sniff_charset(&head) {
                            body304 = decode_charset(&body_bytes, Some(&cs));
                        }
                    }
                    if let Some(note) = binary_junk_note(&body304, body_bytes.len()) {
                        body304 = note;
                    }
                    return Ok(FetchResult {
                        requested_url: clean_url.clone(),
                        final_url: meta.final_url.clone(),
                        status: meta.status,
                        content_type: meta.content_type.clone(),
                        body: body304,
                        body_bytes,
                        from_cache: true,
                        elapsed_ms: t0.elapsed().as_millis(),
                        redirects,
                    });
                }
            }
            return Err("server returned 304 but no usable cache entry exists".to_string());
        }

        // redirects (manual)
        if (300..400).contains(&status) && status != 304 {
            if let Some(loc) = resp.header("Location").map(|s| s.to_string()) {
                if hop == 10 {
                    return Err("too many redirects (>10)".to_string());
                }
                redirects += 1;
                let next = resolve_url(&current_url, &loc);
                // Validate the redirect target's scheme: a malicious Location
                // header could point to a non-http(s) scheme (file://, ftp://,
                // gopher://, etc.). The initial URL is checked before the loop,
                // but every redirect hop must be re-checked too — otherwise a
                // compromised or misconfigured server could bounce a request to
                // a local file or other unsupported protocol.
                let next_parts = match parse_url(&next) {
                    Some(p) => p,
                    None => {
                        return Err(format!(
                            "blocked: redirect target is not a valid URL: {}",
                            next
                        ))
                    }
                };
                if !matches!(next_parts.scheme.as_str(), "http" | "https") {
                    return Err(format!(
                        "blocked: redirect to unsupported scheme '{}' (only http/https allowed)",
                        next_parts.scheme
                    ));
                }
                // 303 always switches to GET; 301/302 switch POST->GET (form flows)
                if status == 303 || ((status == 301 || status == 302) && method == "POST") {
                    method = "GET".to_string();
                    body = None;
                }
                current_url = strip_fragment(&next);
                continue;
            }
        }

        let content_type = resp.header("Content-Type").unwrap_or("").to_string();
        let content_encoding = resp
            .header("Content-Encoding")
            .unwrap_or("")
            .to_ascii_lowercase();
        let etag = resp.header("ETag").map(|s| s.to_string());
        let last_modified = resp.header("Last-Modified").map(|s| s.to_string());
        let limit = (opts.max_bytes as u64).saturating_add(1);
        let deadline = t0 + std::time::Duration::from_secs(opts.timeout_secs.max(1));
        let (mut buf, read_ok) = read_until(resp.into_reader(), limit, deadline);
        if !read_ok {
            return Err(format!("failed reading body from {}", current_url));
        }
        // Content-Encoding: deflate bypasses ureq's gzip decoder, so
        // inflate it here (output capped at the read limit: zip-bomb safe).
        if content_encoding.contains("deflate") {
            use std::io::Read as _;
            let mut dec: Vec<u8> = Vec::new();
            let ok = flate2::read::ZlibDecoder::new(&buf[..])
                .take(limit)
                .read_to_end(&mut dec)
                .is_ok()
                || {
                    dec.clear();
                    flate2::read::DeflateDecoder::new(&buf[..])
                        .take(limit)
                        .read_to_end(&mut dec)
                        .is_ok()
                };
            if ok {
                buf = dec;
            }
        }
        let truncated = buf.len() > opts.max_bytes;
        if truncated {
            buf.truncate(opts.max_bytes);
        }
        let charset = charset_param(&content_type);
        let mut body_text = decode_charset(&buf, charset.as_deref());
        if charset.is_none() {
            let head: String = body_text.chars().take(3000).collect();
            if let Some(cs) = sniff_charset(&head) {
                body_text = decode_charset(&buf, Some(&cs));
            }
        }
        if let Some(note) = binary_junk_note(&body_text, buf.len()) {
            body_text = note;
        } else if truncated {
            body_text.push_str("\n<!-- truncated by termagent --max-bytes -->\n");
        }

        // Cache successful GETs — but never a truncated body: its ETag
        // would make later conditional requests return the truncated copy.
        let enc_known = content_encoding.is_empty()
            || content_encoding.contains("gzip")
            || content_encoding.contains("deflate")
            || content_encoding.contains("identity");
        if is_get && status == 200 && !truncated && enc_known {
            if let Some(dir) = cache_dir.as_deref() {
                let _ = std::fs::create_dir_all(dir);
                let _ = std::fs::write(body_path(dir, &clean_url), &buf);
                write_meta(
                    dir,
                    &clean_url,
                    &CacheMeta {
                        url: clean_url.clone(),
                        final_url: current_url.clone(),
                        etag,
                        last_modified,
                        content_type: content_type.clone(),
                        status,
                    },
                );
            }
        }

        return Ok(FetchResult {
            requested_url: clean_url.clone(),
            final_url: current_url,
            status,
            content_type,
            body: body_text,
            body_bytes: buf.clone(),
            from_cache: false,
            elapsed_ms: t0.elapsed().as_millis(),
            redirects,
        });
    }
    Err("too many redirects (>10)".to_string())
}

fn describe_ureq_error(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Transport(t) => t
            .message()
            .map(|m| m.to_string())
            .unwrap_or_else(|| t.to_string()),
        other => other.to_string(),
    }
}

pub fn clear_cache(dir: &Path) -> usize {
    fn clear_recursive(dir: &Path, count: &mut usize) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let path = e.path();
                if path.is_dir() {
                    clear_recursive(&path, count);
                    let _ = std::fs::remove_dir(&path);
                } else if std::fs::remove_file(&path).is_ok() {
                    *count += 1;
                }
            }
        }
    }
    let mut n = 0;
    clear_recursive(dir, &mut n);
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary_junk_note_detects_compressed_bytes() {
        // Raw compressed bytes decoded as western text: mostly controls.
        let junk: String = (0x01u8..=0x5A)
            .map(|b| b as char)
            .collect::<String>()
            .repeat(4);
        assert!(binary_junk_note(&junk, junk.len()).is_some());
        // Ordinary markup and CJK text: almost no C0 controls.
        assert!(
            binary_junk_note("<html><body><main>hello world</main></body></html>", 54).is_none()
        );
        let jp = "こんにちは世界これはテストです".repeat(4);
        assert!(binary_junk_note(&jp, jp.len() * 2).is_none());
        // Short bodies are left alone.
        assert!(binary_junk_note("\u{1}\u{2}hi", 4).is_none());
    }
    #[test]
    fn robots_basic() {
        let txt = "User-agent: *\nDisallow: /private/\nAllow: /private/public\n";
        assert!(!parse_robots(txt, "/private/x"));
        assert!(parse_robots(txt, "/private/public"));
        assert!(parse_robots(txt, "/index.html"));
    }
    #[test]
    fn robots_specific_group_beats_star_regardless_of_order() {
        // '*' group first, termagent group second: the specific group must win
        let txt = "User-agent: *\nDisallow: /\n\nUser-agent: termagent\nDisallow: /private/\n";
        assert!(parse_robots(txt, "/public/page"));
        assert!(!parse_robots(txt, "/private/x"));
    }
    #[test]
    fn robots_groups_do_not_bleed() {
        let txt = "User-agent: otherbot\nDisallow: /\n\nUser-agent: *\nDisallow: /tmp/\n";
        assert!(parse_robots(txt, "/index"));
        assert!(!parse_robots(txt, "/tmp/x"));
    }
}

#[cfg(test)]
mod patchd_tests {
    use super::*;

    #[test]
    fn non_public_hosts_detected() {
        // Cloud metadata / link-local.
        assert!(host_is_non_public("169.254.169.254"), "cloud metadata");
        assert!(host_is_non_public("169.254.1.1"));
        assert!(host_is_non_public("[fe80::1]"));
        // Loopback.
        assert!(host_is_non_public("127.0.0.1"));
        assert!(host_is_non_public("127.0.0.2"));
        assert!(host_is_non_public("[::1]"));
        // Private IPv4.
        assert!(host_is_non_public("10.0.0.5"));
        assert!(host_is_non_public("172.16.0.1"));
        assert!(host_is_non_public("172.31.255.254"));
        assert!(host_is_non_public("192.168.1.1"));
        // Unique-local IPv6.
        assert!(host_is_non_public("[fd00::1]"));
        assert!(host_is_non_public("[fc00::1]"));
        // Unspecified.
        assert!(host_is_non_public("0.0.0.0"));
        assert!(host_is_non_public("[::]"));
        // IPv4-mapped IPv6 re-checks the embedded v4.
        assert!(host_is_non_public("::ffff:127.0.0.1"), "v4-mapped loopback");
        assert!(
            host_is_non_public("::ffff:169.254.169.254"),
            "v4-mapped metadata"
        );
        assert!(host_is_non_public("::ffff:10.0.0.5"), "v4-mapped private");
        assert!(
            host_is_non_public("::ffff:192.168.1.1"),
            "v4-mapped private"
        );

        // Public addresses are allowed.
        assert!(!host_is_non_public("8.8.8.8"));
        assert!(!host_is_non_public("1.1.1.1"));
        assert!(!host_is_non_public("93.184.216.34"));
        assert!(!host_is_non_public("[2606:2800:220:1:248:1893:25c8:1946]"));
        // IPv4-mapped public IPv6 is allowed.
        assert!(!host_is_non_public("::ffff:8.8.8.8"));
        assert!(!host_is_non_public("::ffff:93.184.216.34"));
    }

    #[test]
    fn ip_non_public_classification() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        let v4 = |s: &str| IpAddr::V4(s.parse::<Ipv4Addr>().unwrap());
        let v6 = |s: &str| IpAddr::V6(s.parse::<Ipv6Addr>().unwrap());
        assert!(ip_is_non_public(&v4("127.0.0.1")));
        assert!(ip_is_non_public(&v4("10.1.2.3")));
        assert!(ip_is_non_public(&v4("172.16.0.1")));
        assert!(ip_is_non_public(&v4("192.168.0.1")));
        assert!(ip_is_non_public(&v4("169.254.1.1")));
        assert!(ip_is_non_public(&v4("0.0.0.0")));
        assert!(!ip_is_non_public(&v4("8.8.8.8")));
        assert!(!ip_is_non_public(&v4("93.184.216.34")));

        assert!(ip_is_non_public(&v6("::1")));
        assert!(ip_is_non_public(&v6("fc00::1")));
        assert!(ip_is_non_public(&v6("fd12:3456::1")));
        assert!(ip_is_non_public(&v6("fe80::1")));
        assert!(ip_is_non_public(&v6("::")));
        assert!(ip_is_non_public(&v6("::ffff:127.0.0.1")));
        assert!(ip_is_non_public(&v6("::ffff:10.0.0.5")));
        assert!(!ip_is_non_public(&v6("2606:2800:220:1:248:1893:25c8:1946")));
        assert!(!ip_is_non_public(&v6("::ffff:8.8.8.8")));
    }

    #[test]
    fn named_jar_isolated_and_sanitized() {
        let dir = std::env::temp_dir().join(format!("ta-jar-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        store_cookie(&dir, "ex.com", "sess=work", Some("work"));
        assert_eq!(
            load_cookies(&dir, "ex.com", "https", "/", Some("work")),
            "sess=work"
        );
        assert_eq!(load_cookies(&dir, "ex.com", "https", "/", None), "");
        // traversal / path separators fall back to the default jar
        assert_eq!(cookie_file(&dir, Some("../evil")), cookie_file(&dir, None));
        assert_eq!(cookie_file(&dir, Some("a/b")), cookie_file(&dir, None));
        assert_eq!(cookie_file(&dir, Some("..")), cookie_file(&dir, None));
        assert!(clear_jar(&dir, Some("work")));
        assert_eq!(load_cookies(&dir, "ex.com", "https", "/", Some("work")), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multiple_cookies_stored_per_host() {
        let dir = std::env::temp_dir().join(format!("ta-cookie-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        store_cookie(&dir, "ex.com", "a=1; Path=/; HttpOnly", None);
        store_cookie(&dir, "ex.com", "b=2; Path=/", None);
        store_cookie(&dir, "other.com", "c=3", None);
        let got = load_cookies(&dir, "ex.com", "https", "/", None);
        assert!(got.contains("a=1") && got.contains("b=2"), "got: {}", got);
        assert!(!got.contains("c=3"), "host isolation: {}", got);
        // same name replaces instead of duplicating
        store_cookie(&dir, "ex.com", "a=9; Path=/", None);
        let got2 = load_cookies(&dir, "ex.com", "https", "/", None);
        assert_eq!(got2.matches("a=").count(), 1, "got: {}", got2);
        assert!(got2.contains("a=9"), "got: {}", got2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(cookie_file(&dir, None))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "cookie file must be owner-only");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secure_cookie_not_sent_over_http() {
        let dir = std::env::temp_dir().join(format!("ta-secure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        store_cookie(&dir, "ex.com", "sess=secret; Secure", None);
        // Over HTTPS the Secure cookie IS sent.
        assert_eq!(
            load_cookies(&dir, "ex.com", "https", "/", None),
            "sess=secret"
        );
        // Over plain HTTP it must NOT be sent (cookie leakage prevention).
        assert_eq!(load_cookies(&dir, "ex.com", "http", "/", None), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_matching_enforced() {
        let dir = std::env::temp_dir().join(format!("ta-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Cookie scoped to /admin/
        store_cookie(&dir, "ex.com", "admin=1; Path=/admin/", None);
        // Matching request path: sent.
        assert_eq!(
            load_cookies(&dir, "ex.com", "https", "/admin/users", None),
            "admin=1"
        );
        // "/admin" is shorter than the cookie path "/admin/" — not a prefix,
        // so the cookie is NOT sent (RFC 6265 strict path matching).
        assert_eq!(load_cookies(&dir, "ex.com", "https", "/admin", None), "");
        // Non-matching path: NOT sent.
        assert_eq!(load_cookies(&dir, "ex.com", "https", "/public", None), "");
        assert_eq!(load_cookies(&dir, "ex.com", "https", "/", None), "");
        // Default path "/" matches everything.
        store_cookie(&dir, "ex.com", "all=1; Path=/", None);
        assert!(load_cookies(&dir, "ex.com", "https", "/anything", None).contains("all=1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_match_prefix_boundary() {
        // RFC 6265 §5.1.4: cookie-path must be a prefix of request-path, and
        // either the cookie-path ends in '/' or the next request char is '/'.
        // Identical paths match.
        assert!(path_matches("/foo", "/foo"));
        // "/foo" is a prefix of "/foo/" and the next char is '/' -> match.
        assert!(path_matches("/foo", "/foo/"));
        // "/foo" is a prefix of "/foobar" but next char is 'b' and cookie
        // doesn't end in '/' -> NO match (path-boundary rule).
        assert!(!path_matches("/foo", "/foobar"));
        // Cookie path ending in '/' matches any deeper path.
        assert!(path_matches("/foo/", "/foo/bar"));
        // "/foo/" is NOT a prefix of "/foobar" -> no match.
        assert!(!path_matches("/foo/", "/foobar"));
        // "/" matches everything.
        assert!(path_matches("/", "/anything"));
        // Unrelated paths don't match.
        assert!(!path_matches("/admin", "/public"));
    }

    #[test]
    fn parse_set_cookie_attributes() {
        // Secure + Path extracted correctly.
        let (name, value, secure, path) =
            parse_set_cookie("sid=abc; Secure; Path=/app; HttpOnly").unwrap();
        assert_eq!(name, "sid");
        assert_eq!(value, "abc");
        assert!(secure);
        assert_eq!(path, "/app");
        // No Secure attribute -> not secure.
        let (_, _, secure2, path2) = parse_set_cookie("x=1; Path=/").unwrap();
        assert!(!secure2);
        assert_eq!(path2, "/");
        // Default path when absent.
        let (_, _, secure3, path3) = parse_set_cookie("y=2").unwrap();
        assert!(!secure3);
        assert_eq!(path3, "/");
    }
}
