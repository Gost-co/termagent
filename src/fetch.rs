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
            user_agent:
                "termagent/2.1.0 (AI-agent terminal browser; +https://github.com/Gost-co/termagent)"
                    .to_string(),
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
        .user_agent("termagent/2.1.0 (AI-agent terminal browser; no-js)")
        .build()
}

/// Match the conventional NO_PROXY host[:port] syntax. Domain entries
/// match their subdomains too; `*` disables proxying for every host.
fn no_proxy_matches(no_proxy: &str, host: &str, port: u16) -> bool {
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    for raw in no_proxy.split(',') {
        let mut entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        if let Some((_, rest)) = entry.split_once("://") {
            entry = rest;
        }
        entry = entry.split('/').next().unwrap_or("");
        let (entry_host, entry_port) = if let Some(rest) = entry.strip_prefix('[') {
            match rest.split_once(']') {
                Some((h, tail)) => {
                    let p = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
                    (h, p)
                }
                None => (rest, None),
            }
        } else if entry.matches(':').count() == 1 {
            match entry.rsplit_once(':') {
                Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                    (h, p.parse::<u16>().ok())
                }
                _ => (entry, None),
            }
        } else {
            // An unbracketed IPv6 literal has several colons and is not a
            // host:port pair.
            (entry, None)
        };
        if entry_port.map(|p| p != port).unwrap_or(false) {
            continue;
        }
        let entry_host = entry_host
            .trim_start_matches("*.")
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if entry_host.is_empty() {
            continue;
        }
        if host == entry_host || host.ends_with(&format!(".{}", entry_host)) {
            return true;
        }
    }
    false
}

fn proxy_from_values(
    scheme: &str,
    host: &str,
    port: u16,
    https_proxy: Option<&str>,
    http_proxy: Option<&str>,
    no_proxy: &str,
) -> Option<ureq::Proxy> {
    if no_proxy_matches(no_proxy, host, port) {
        return None;
    }
    let value = if scheme == "https" {
        https_proxy
    } else {
        http_proxy
    };
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| ureq::Proxy::new(v).ok())
}

fn env_value(upper: &str, lower: &str) -> Option<String> {
    for name in [upper, lower] {
        if let Ok(value) = std::env::var(name) {
            if !value.trim().is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn proxy_for_url(scheme: &str, host: &str, port: u16) -> Option<ureq::Proxy> {
    let https_proxy = env_value("HTTPS_PROXY", "https_proxy");
    let http_proxy = env_value("HTTP_PROXY", "http_proxy");
    let no_proxy = env_value("NO_PROXY", "no_proxy").unwrap_or_default();
    proxy_from_values(
        scheme,
        host,
        port,
        https_proxy.as_deref(),
        http_proxy.as_deref(),
        &no_proxy,
    )
}

/// Select a proxy-aware agent for one URL. Guarded serve fetches always
/// use the supplied validating agent directly: a proxy's resolver would
/// otherwise validate the proxy address instead of the destination.
fn agent_for_url(base: &ureq::Agent, opts: &FetchOpts, url: &str) -> ureq::Agent {
    if opts.block_non_public {
        return base.clone();
    }
    let Some(parts) = parse_url(url) else {
        return base.clone();
    };
    let port = parts
        .port
        .unwrap_or(if parts.scheme == "https" { 443 } else { 80 });
    let Some(proxy) = proxy_for_url(&parts.scheme, &parts.host, port) else {
        return base.clone();
    };
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(opts.timeout_secs.max(1)))
        .timeout_read(Duration::from_secs(opts.timeout_secs.max(1)))
        .timeout_write(Duration::from_secs(opts.timeout_secs.max(10)))
        .redirects(0)
        .max_idle_connections(8)
        .max_idle_connections_per_host(4)
        .proxy(proxy)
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

/// Strip CR/LF from a cache-meta value before writing: a hostile server
/// can put newlines in ETag/Last-Modified/Content-Type (or the URL itself),
/// forging extra meta lines that `read_meta` would parse as authentic
/// fields (cache poisoning). One value per line is the format invariant.
fn meta_send_safe(v: &str) -> String {
    v.chars().filter(|c| *c != '\r' && *c != '\n').collect()
}

fn write_meta(dir: &Path, url: &str, m: &CacheMeta) {
    let _ = std::fs::create_dir_all(dir);
    let mut s = String::new();
    s.push_str(&format!("url={}\n", meta_send_safe(url)));
    s.push_str(&format!("final_url={}\n", meta_send_safe(&m.final_url)));
    if let Some(e) = &m.etag {
        s.push_str(&format!("etag={}\n", meta_send_safe(e)));
    }
    if let Some(l) = &m.last_modified {
        s.push_str(&format!("last_modified={}\n", meta_send_safe(l)));
    }
    s.push_str(&format!(
        "content_type={}\n",
        meta_send_safe(&m.content_type)
    ));
    s.push_str(&format!("status={}\n", m.status));
    // Atomic replace: a concurrent reader must never see a torn meta file
    // (and a crash must not leave a half-written record behind).
    let target = meta_path(dir, url);
    let tmp = tmp_sibling(&target);
    if std::fs::write(&tmp, &s).is_ok() {
        let _ = std::fs::rename(&tmp, &target);
    }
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

pub(crate) fn validate_jar_name(name: &str) -> Result<(), String> {
    if jar_name_valid(name) {
        Ok(())
    } else {
        Err(format!(
            "invalid cookie jar name {:?}: use ASCII letters, digits, '.', '_' or '-'",
            name
        ))
    }
}

fn cookie_file(dir: &Path, jar: Option<&str>) -> Result<PathBuf, String> {
    match jar {
        None => Ok(dir.join("cookies.tsv")),
        Some(n) => {
            validate_jar_name(n)?;
            Ok(dir.join("jars").join(format!("{}.tsv", n)))
        }
    }
}

/// Delete a jar's cookies (logout). Invalid jar names are errors, never a
/// request to clear the default jar.
pub fn clear_jar(dir: &Path, jar: Option<&str>) -> Result<bool, String> {
    let path = cookie_file(dir, jar)?;
    Ok(std::fs::remove_file(path).is_ok())
}

/// A single stored cookie with its RFC 6265 attributes that affect sending.
#[derive(Debug, Clone)]
struct StoredCookie {
    /// Stored domain: the setting host, or the (validated) Domain attribute.
    host: String,
    name: String,
    value: String,
    /// `Secure` attribute: only send over HTTPS.
    secure: bool,
    /// `Path` attribute: only send to matching request paths.
    path: String,
    /// True when no Domain attribute was present (RFC 6265 host-only
    /// cookie): send only to the exact host, never to subdomains.
    host_only: bool,
    /// Expiry (unix seconds) from Max-Age; 0 = never expires (jar cookies
    /// are long-lived by design so login flows survive process restarts).
    expires: u64,
}

struct ParsedCookie {
    name: String,
    value: String,
    secure: bool,
    path: String,
    domain: Option<String>,
    max_age: Option<i64>,
}

/// Parse a `Set-Cookie` header into name/value plus the attributes we track.
/// Only the attributes that change whether/where a cookie is sent (or
/// whether it lives) are captured; HttpOnly/SameSite/Expires do not affect
/// a non-scripted client. A Path not starting with '/' is ignored per
/// RFC 6265 §5.2.4.
fn parse_set_cookie(header: &str) -> Option<ParsedCookie> {
    let parts: Vec<&str> = header.split(';').collect();
    let first = parts[0].trim();
    if first.is_empty() || !first.contains('=') {
        return None;
    }
    let (name, value) = match first.split_once('=') {
        Some((n, v)) => (n.trim().to_string(), v.trim().to_string()),
        None => return None,
    };
    if name.is_empty() || name.chars().any(|c| c.is_control() || c == '\t') {
        return None;
    }
    // TSV guard: name/value/path/domain are all written tab-separated, so
    // any control character (tab, CR, LF, NUL, ...) in them would corrupt
    // or forge jar rows. The value check alone used to miss Path= (and
    // other controls), letting a server inject rows via a crafted path.
    if value.chars().any(|c| c.is_control() || c == '\t') {
        return None;
    }
    let mut secure = false;
    let mut cookie_path = "/".to_string();
    let mut domain: Option<String> = None;
    let mut max_age: Option<i64> = None;
    for attr in &parts[1..] {
        let attr = attr.trim();
        let (k, v) = match attr.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim()),
            None => (attr.to_ascii_lowercase(), ""),
        };
        match k.as_str() {
            "secure" => secure = true,
            "path"
                if v.starts_with('/')
                    && !v.chars().any(|c| c.is_control() || c == '\t' || c == ';') =>
            {
                cookie_path = v.to_string()
            }
            "domain" if !v.is_empty() && !v.chars().any(|c| c.is_control() || c == '\t') => {
                let d = v.trim_start_matches('.').to_ascii_lowercase();
                if !d.is_empty() {
                    domain = Some(d);
                }
            }
            "max-age" => {
                if let Ok(n) = v.parse::<i64>() {
                    max_age = Some(n);
                }
            }
            _ => {}
        }
    }
    Some(ParsedCookie {
        name,
        value,
        secure,
        path: cookie_path,
        domain,
        max_age,
    })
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
    let path = match cookie_file(dir, jar) {
        Ok(path) => path,
        Err(_) => return String::new(),
    };
    let txt = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    let is_https = scheme.eq_ignore_ascii_case("https");
    let now = unix_now();
    let mut pairs: Vec<String> = Vec::new();
    for line in txt.lines() {
        if line.is_empty() {
            continue;
        }
        // New format: host\tname\tvalue\tsecure\tpath\thost_only\texpires
        // (trailing fields optional, padded for older jars: 5-field lines
        // are domain cookies that may go to subdomains, as before).
        // Oldest format: host\tname=value — non-secure, path "/".
        let fields: Vec<&str> = line.split('\t').collect();
        let (chost, cname, cvalue, csecure, cpath, chost_only, cexpires) = if fields.len() >= 5 {
            (
                fields[0],
                fields[1],
                fields[2],
                fields[3] == "1",
                fields[4].to_string(),
                fields.get(5).map(|v| *v == "1").unwrap_or(false),
                fields
                    .get(6)
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0),
            )
        } else if fields.len() == 2 {
            let (n, v) = match fields[1].split_once('=') {
                Some((n, v)) => (n, v),
                None => continue,
            };
            (fields[0], n, v, false, "/".to_string(), true, 0)
        } else {
            continue;
        };
        if cexpires != 0 && cexpires <= now {
            continue; // expired (Max-Age elapsed while jar persisted)
        }
        let host_matches = if chost_only {
            chost.eq_ignore_ascii_case(host)
        } else {
            chost.eq_ignore_ascii_case(host)
                || host
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", chost.to_ascii_lowercase()))
        };
        if host_matches {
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

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Maximum cookies kept per jar: a hostile server must not be able to grow
/// the jar (and every rewrite) without bound. Oldest entries are evicted.
const MAX_JAR_COOKIES: usize = 512;

fn store_cookie(dir: &Path, host: &str, header: &str, jar: Option<&str>) {
    let ParsedCookie {
        name,
        value,
        secure,
        path,
        domain: domain_attr,
        max_age,
    } = match parse_set_cookie(header) {
        Some(v) => v,
        None => return,
    };
    // Tab/newline in a value would corrupt the TSV jar format; refuse such
    // cookies rather than store a mangled copy (real session tokens never
    // contain raw control characters).
    if value.chars().any(|c| c == '\t' || c == '\n' || c == '\r') {
        return;
    }
    let now = unix_now();
    // Domain attribute (RFC 6265 §5.3): must domain-match the setting host;
    // a server may not plant cookies for unrelated domains. Without a
    // Domain attribute the cookie is host-only.
    let (stored_host, host_only) = match &domain_attr {
        Some(d) => {
            let h = host.to_ascii_lowercase();
            if !(h == *d || h.ends_with(&format!(".{}", d))) {
                return;
            }
            (d.clone(), false)
        }
        None => (host.to_ascii_lowercase(), true),
    };
    let expires: u64 = match max_age {
        Some(n) if n <= 0 => 0, // deletion marker, handled below
        Some(n) => now.saturating_add(n as u64).min(u64::MAX / 2),
        None => 0,
    };
    let deleting = max_age.is_some_and(|n| n <= 0);
    let path_file = match cookie_file(dir, jar) {
        Ok(path) => path,
        Err(_) => return,
    };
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
                    host_only: f.get(5).map(|v| *v == "1").unwrap_or(false),
                    expires: f.get(6).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0),
                })
            } else {
                // Legacy lines are dropped on rewrite (replaced by new entries).
                None
            }
        })
        .filter(|c| c.expires == 0 || c.expires > now)
        .collect();
    // Replace any existing cookie with the same host+name (and path).
    cookies.retain(|c| !(c.host == stored_host && c.name == name && c.path == path));
    if !deleting {
        if cookies.len() >= MAX_JAR_COOKIES {
            let drop_n = cookies.len() + 1 - MAX_JAR_COOKIES;
            cookies.drain(..drop_n.min(cookies.len()));
        }
        cookies.push(StoredCookie {
            host: stored_host,
            name,
            value,
            secure,
            path,
            host_only,
            expires,
        });
    }
    let out: String = cookies
        .iter()
        .map(|c| {
            format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                c.host, c.name, c.value, c.secure as u8, c.path, c.host_only as u8, c.expires
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let _ = std::fs::create_dir_all(dir);
    if let Some(parent) = path_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Atomic replace (tmp + rename): concurrent workers never observe a
    // torn jar, and the temp file is created owner-only where supported.
    let tmp = tmp_sibling(&path_file);
    write_owner_only(&tmp, out.as_bytes());
    let _ = std::fs::rename(&tmp, &path_file);
    restrict_perms(&path_file);
}

/// `path` with a unique `.tmp<pid>-<nanos>` suffix in the same directory.
fn tmp_sibling(path: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".tmp{}-{}", std::process::id(), nanos));
    PathBuf::from(s)
}

#[cfg(unix)]
fn write_owner_only(path: &Path, bytes: &[u8]) -> bool {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path);
    match f {
        Ok(mut f) => f.write_all(bytes).is_ok(),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn write_owner_only(path: &Path, bytes: &[u8]) -> bool {
    std::fs::write(path, bytes).is_ok()
}

/// Cookie files hold session credentials: owner-only (0600) on Unix, so
/// other users on a shared machine cannot read them. Enforced at creation
/// time in `write_owner_only`; this post-write chmod covers a pre-existing
/// jar file that was created with looser permissions by an older build.
#[cfg(unix)]
fn restrict_perms(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_perms(_path: &Path) {}

// ------------------------------------------------------------ robots.txt

/// How long a cached robots.txt is honoured before re-fetching.
const ROBOTS_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
/// Cap on robots.txt bytes read from cache or network (fetch_robots
/// already caps the network read at the same bound).
const ROBOTS_MAX_BYTES: u64 = 64 * 1024;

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
    // Cached robots file, reused for ROBOTS_CACHE_TTL_SECS (robots rarely
    // changes; an unbounded cache would honour a stale or planted file
    // forever, and an unbounded read could blow memory on a huge file).
    let robots_txt: String = if let Some(dir) = cache_dir {
        let p = dir.join(format!("robots-{}.txt", fnv_hex(&origin)));
        let fresh = std::fs::metadata(&p)
            .and_then(|m| m.modified())
            .map(|t| {
                t.elapsed()
                    .map(|d| d.as_secs() < ROBOTS_CACHE_TTL_SECS)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        let cached = if fresh {
            use std::io::Read as _;
            std::fs::File::open(&p)
                .and_then(|mut f| {
                    let mut buf = Vec::new();
                    f.by_ref().take(ROBOTS_MAX_BYTES).read_to_end(&mut buf)?;
                    Ok(buf)
                })
                .map(|buf| decode_charset(&buf, None))
                .ok()
        } else {
            None
        };
        if let Some(t) = cached {
            t
        } else {
            let fetched = match fetch_robots(agent, &origin, opts) {
                Some(text) => text,
                None => return false,
            };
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
        match fetch_robots(agent, &origin, opts) {
            Some(text) => text,
            None => return false,
        }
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
/// Read up to `limit` bytes from `reader`, returning `(bytes, complete)`.
/// `complete` is false on read error or deadline expiry; callers must not
/// cache partial bodies.
///
/// Boundedness: the underlying ureq stream already carries the agent's
/// read/write timeouts (typically `timeout_secs`), so a blocking read
/// returns with an error well before any deadline here. NO extra reader
/// thread is spawned: the previous channel design stranded one OS thread
/// per timed-out body until its socket timeout fired, letting slow-loris
/// peers pile up threads under serve/crawl. The deadline is therefore a
/// backstop checked between reads — with the socket timeout underneath,
/// deadline expiry can only lag by one in-flight read (bounded by the
/// agent timeout).
fn try_read<R>(reader: R, limit: u64, deadline: std::time::Instant) -> (Vec<u8>, bool)
where
    R: std::io::Read,
{
    use std::io::Read as _;
    let mut r = reader.take(limit);
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut ok = true;
    loop {
        if std::time::Instant::now() >= deadline {
            ok = false;
            break;
        }
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => {
                ok = false;
                break;
            }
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

/// Fetch robots.txt. `None` means a server error (5xx), which fails closed;
/// `Some("")` means no usable rules (including 4xx and transport errors).
fn fetch_robots(agent: &ureq::Agent, origin: &str, opts: &FetchOpts) -> Option<String> {
    let url = format!("{}/robots.txt", origin);
    let selected_agent = agent_for_url(agent, opts, &url);
    let req = selected_agent.get(&url).set("User-Agent", &opts.user_agent);
    match req.call() {
        Ok(r) => {
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs(opts.timeout_secs.max(1));
            let (buf, _ok) = try_read(r.into_reader(), ROBOTS_MAX_BYTES, deadline);
            Some(decode_charset(&buf, None))
        }
        Err(ureq::Error::Status(code, _)) if (500..600).contains(&code) => None,
        Err(ureq::Error::Status(_, _)) => Some(String::new()),
        Err(_) => Some(String::new()),
    }
}

/// Match an RFC 9309 robots rule against a path (including its query).
/// `*` matches any sequence, including empty; a trailing `$` requires the
/// whole path to match. Without `$`, an implicit trailing `*` gives the
/// usual prefix-rule behaviour.
fn robots_rule_matches(rule: &str, path: &str) -> bool {
    let (pattern, anchored) = match rule.strip_suffix('$') {
        Some(pattern) => (pattern, true),
        None => (rule, false),
    };
    let mut expanded = pattern.to_string();
    if !anchored {
        expanded.push('*');
    }
    let pattern: Vec<char> = expanded.chars().collect();
    let text: Vec<char> = path.chars().collect();
    let (mut p, mut s) = (0usize, 0usize);
    let mut star = None;
    let mut star_text = 0usize;
    while s < text.len() {
        if p < pattern.len() && pattern[p] == text[s] {
            p += 1;
            s += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            star_text = s;
        } else if let Some(star_index) = star {
            p = star_index + 1;
            star_text += 1;
            s = star_text;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Small robots.txt evaluator: consecutive User-agent lines form one group;
/// the group naming this agent (termagent) wins over `*` regardless of order;
/// among equally specific groups rules merge. RFC 9309 `*`/`$` matching,
/// longest match wins, Allow beats Disallow on a tie.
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
        if robots_rule_matches(prefix, path_q) {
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
/// blocked by the serve-mode SSRF guard. Covers, beyond loopback/private/
/// link-local/unspecified (RFC 6598 CGNAT 100.64/10, documentation and
/// benchmarking ranges, 0.0.0.0/8, 192.0.0.0/24, 198.18.0.0/15, 240.0.0.0/4
/// reserved, multicast/broadcast):
///   * IPv6 loopback        ::1
///   * IPv6 unique-local    fc00::/7
///   * IPv6 link-local      fe80::/10
///   * IPv6 unspecified/multicast
///   * IPv6 documentation 2001:db8::/32, discard 100::/64, benchmarking
///     2001:2::/48, Teredo 2001::/32, deprecated site-local fec0::/10
///   * IPv4-embedding IPv6 forms whose embedded v4 is blocked:
///     v4-mapped ::ffff:a.b.c.d, 6to4 2002:<v4>::/16, NAT64
///     64:ff9b::/96 (+ local-use 64:ff9b:1::/48), and deprecated
///     v4-compatible ::a.b.c.d. Cloud metadata endpoints are reachable
///     through several of these embeddings, so they are re-checked.
fn ip_is_non_public(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                // 0.0.0.0/8 "this host on this network" (some resolvers route
                // 0.x to loopback-side services).
                || o[0] == 0
                // 100.64.0.0/10 carrier-grade NAT shared space: ISP/cloud
                // internal addressing, not publicly routable destinations.
                || (o[0] == 100 && (o[1] & 0xc0) == 0x40)
                // 192.0.0.0/24 IETF special-purpose (incl. NAT64/DNS64
                // well-known addresses inside it).
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                // 198.18.0.0/15 benchmarking.
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
                // 240.0.0.0/4 reserved (255.255.255.255 broadcast covered too).
                || o[0] >= 240
        }
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast()
            {
                return true;
            }
            let seg = v6.segments();
            // Documentation 2001:db8::/32, discard-only 100::/64,
            // benchmarking 2001:2::/48, Teredo 2001::/32 (embeds a v4
            // server/client), deprecated site-local fec0::/10.
            if (seg[0] == 0x2001 && seg[1] == 0x0db8)
                || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
                || (seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0)
                || (seg[0] == 0x2001 && seg[1] == 0)
                || (seg[0] & 0xffc0) == 0xfec0
            {
                return true;
            }
            let embedded_v4 = |hi: u16, lo: u16| {
                std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                    (hi >> 8) as u8,
                    (hi & 0xff) as u8,
                    (lo >> 8) as u8,
                    (lo & 0xff) as u8,
                ))
            };
            // IPv4-mapped IPv6 (::ffff:a.b.c.d): re-check the embedded v4.
            if let Some(m) = v6.to_ipv4_mapped() {
                return ip_is_non_public(&std::net::IpAddr::V4(m));
            }
            // 6to4 2002:<v4>::/16 — the next 32 bits are a v4 address.
            if seg[0] == 0x2002 {
                return ip_is_non_public(&embedded_v4(seg[1], seg[2]));
            }
            // NAT64 well-known 64:ff9b::/96 and local-use 64:ff9b:1::/48 —
            // the low 32 bits are a v4 address routed via the translator.
            if (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0 && seg[3] == 0)
                || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001 && seg[3] == 0)
            {
                return ip_is_non_public(&embedded_v4(seg[6], seg[7]));
            }
            // Deprecated IPv4-compatible ::a.b.c.d (/96; ::1 and :: were
            // handled above): re-check the embedded v4.
            if seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0
            {
                return ip_is_non_public(&embedded_v4(seg[6], seg[7]));
            }
            false
        }
    }
}

/// Parse an IPv4 address written in inet_aton / WHATWG-URL numeric forms:
/// decimal, octal (leading 0), hex (0x) parts, 1–4 parts (`127.1`,
/// `2130706433`, `0x7f000001`). Browsers and `url`-crate based transports
/// accept these and connect to the resulting IPv4 address, so the SSRF
/// guard must recognise them too — `IpAddr::from_str` alone does not.
/// Returns None for anything that is not purely numeric in this grammar.
fn parse_aton_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    let h = host.trim_end_matches('.');
    if h.is_empty() {
        return None;
    }
    let parts: Vec<&str> = h.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    let mut vals = [0u64; 4];
    for (i, &p) in parts.iter().enumerate() {
        if p.is_empty() {
            return None;
        }
        let (radix, digits) = if let Some(x) = p.strip_prefix("0x").or_else(|| p.strip_prefix("0X"))
        {
            (16, x)
        } else if p.len() > 1 && p.starts_with('0') {
            (8, p)
        } else {
            (10, p)
        };
        if digits.is_empty() {
            return None;
        }
        vals[i] = u64::from_str_radix(digits, radix).ok()?;
    }
    let v = &vals[..parts.len()];
    let bytes: [u8; 4] = match v.len() {
        1 => {
            if v[0] > 0xffff_ffff {
                return None;
            }
            [
                (v[0] >> 24) as u8,
                (v[0] >> 16) as u8,
                (v[0] >> 8) as u8,
                v[0] as u8,
            ]
        }
        2 => {
            if v[0] > 255 || v[1] > 0x00ff_ffff {
                return None;
            }
            [
                v[0] as u8,
                (v[1] >> 16) as u8,
                (v[1] >> 8) as u8,
                v[1] as u8,
            ]
        }
        3 => {
            if v[0] > 255 || v[1] > 255 || v[2] > 0xffff {
                return None;
            }
            [v[0] as u8, v[1] as u8, (v[2] >> 8) as u8, v[2] as u8]
        }
        _ => {
            if v.iter().any(|x| *x > 255) {
                return None;
            }
            [v[0] as u8, v[1] as u8, v[2] as u8, v[3] as u8]
        }
    };
    Some(std::net::Ipv4Addr::from(bytes))
}

/// True when a host is (or resolves to) a non-public address. Cloud
/// metadata endpoints (169.254.169.254 & friends) and loopback/private
/// hosts all live here, so `serve` uses this as its SSRF guard.
///
/// DNS-rebinding note: this pre-flight check alone is a TOCTOU window (a
/// TTL-0 hostname can answer public here and private to the transport).
/// `fetch` therefore also routes through a validating ureq Resolver when
/// blocking is on, which pins the exact addresses ureq connects to; this
/// function remains as the fast, well-labelled first line and is
/// re-checked on every redirect hop. DNS failure does not block here
/// (the guarded resolver fails closed at connect time instead).
fn host_is_non_public(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return true;
    }
    // IPv6 zone id ([fe80::1%25eth0] / [fe80::1%eth0]): classify the
    // address part — a zone suffix must not smuggle a link-local literal
    // past the guard. `IpAddr` rejects zones, and resolvers accept them.
    let host = match host.split_once('%') {
        Some((addr, _zone)) if addr.contains(':') => addr,
        _ => host,
    };
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip_is_non_public(&ip);
    }
    // inet_aton / WHATWG numeric IPv4 forms (127.1, 0x7f000001,
    // 2130706433, 0177.0.0.1): URL parsers and some resolvers accept
    // these, so the guard must classify them too.
    if let Some(v4) = parse_aton_ipv4(host) {
        return ip_is_non_public(&std::net::IpAddr::V4(v4));
    }
    use std::net::ToSocketAddrs;
    match (host, 0u16).to_socket_addrs() {
        Ok(mut addrs) => addrs.any(|a| ip_is_non_public(&a.ip())),
        Err(_) => false,
    }
}

// ------------------------------------------------------------ content-encoding

/// Parse a Content-Encoding header into lowercase tokens, in the order
/// they were *applied* (RFC 9110: codings are listed in the order applied,
/// so decoding proceeds in reverse).
fn content_encoding_tokens(header: &str) -> Vec<String> {
    header
        .split(',')
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// One inflate step. `limit` caps decompressed output (zip-bomb safe);
/// hitting the cap yields exactly `limit` bytes and counts as success —
/// the caller flags truncation by length.
fn inflate_step(kind: &str, buf: &[u8], limit: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut dec = Vec::new();
    let ok = match kind {
        "gzip" | "x-gzip" => flate2::read::GzDecoder::new(buf)
            .take(limit)
            .read_to_end(&mut dec)
            .is_ok(),
        "deflate" => {
            flate2::read::ZlibDecoder::new(buf)
                .take(limit)
                .read_to_end(&mut dec)
                .is_ok()
                || {
                    dec.clear();
                    flate2::read::DeflateDecoder::new(buf)
                        .take(limit)
                        .read_to_end(&mut dec)
                        .is_ok()
                }
        }
        _ => return None,
    };
    if ok {
        Some(dec)
    } else {
        None
    }
}

/// Decode stacked Content-Encodings (e.g. `gzip, deflate` means the body
/// is deflate(gzip(plain))) in reverse application order. Returns
/// (bytes, fully_decoded): `fully_decoded` is false when any coding is
/// unknown or fails to inflate — the caller must not cache such a body
/// (it may still be compressed) and should let the junk heuristic judge
/// it. ureq transparently strips a lone `gzip` layer before we see the
/// body; a gzip step whose input lacks the gzip magic is therefore
/// treated as already-decoded rather than an error.
fn decode_content_encoding(tokens: &[String], buf: &[u8], limit: u64) -> (Vec<u8>, bool) {
    let mut cur: Vec<u8> = buf.to_vec();
    for tok in tokens.iter().rev() {
        match tok.as_str() {
            "identity" => {}
            "gzip" | "x-gzip" => {
                if cur.starts_with(&[0x1f, 0x8b]) {
                    match inflate_step(tok, &cur, limit) {
                        Some(out) => cur = out,
                        None => return (buf.to_vec(), false),
                    }
                }
                // else: ureq already stripped this layer.
            }
            "deflate" => match inflate_step(tok, &cur, limit) {
                Some(out) => cur = out,
                None => return (buf.to_vec(), false),
            },
            _ => return (buf.to_vec(), false),
        }
    }
    (cur, true)
}

// ------------------------------------------------------------ main fetch

pub fn fetch(
    agent: &ureq::Agent,
    url: &str,
    opts: &FetchOpts,
    req: &Request,
) -> Result<FetchResult, String> {
    if let Some(name) = opts.jar.as_deref() {
        validate_jar_name(name)?;
    }
    let t0 = std::time::Instant::now();
    // SSRF guard (serve mode): pin DNS answers. A pre-flight
    // `host_is_non_public` check alone is a TOCTOU hole — an attacker
    // hostname with TTL 0 can answer "public" to the check and the
    // metadata address to the transport's own resolution moments later.
    // When blocking is on, fetch through an agent whose resolver
    // validates the exact address set ureq connects to and refuses the
    // connection if any member is non-public. The agent is built per
    // fetch (the resolver is stateless; pooling is sacrificed for a
    // guarantee that survives rebinding). robots.txt uses it too.
    let guarded_agent: Option<ureq::Agent> = if opts.block_non_public {
        use std::net::ToSocketAddrs as _;
        let resolver = |netloc: &str| -> std::io::Result<Vec<std::net::SocketAddr>> {
            let addrs: Vec<std::net::SocketAddr> = netloc.to_socket_addrs()?.collect();
            if addrs.is_empty() || addrs.iter().any(|a| ip_is_non_public(&a.ip())) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "blocked: host resolves to a non-public address (serve SSRF guard)",
                ));
            }
            Ok(addrs)
        };
        Some(
            ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(opts.timeout_secs.max(1)))
                .timeout_read(Duration::from_secs(opts.timeout_secs.max(1)))
                .timeout_write(Duration::from_secs(opts.timeout_secs.max(10)))
                .redirects(0)
                .max_idle_connections(8)
                .max_idle_connections_per_host(4)
                .resolver(resolver)
                .build(),
        )
    } else {
        None
    };
    let base_agent: &ureq::Agent = guarded_agent.as_ref().unwrap_or(agent);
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

    if !robots_allows(base_agent, &clean_url, opts, cache_dir.as_deref()) {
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
        let hop_agent = agent_for_url(base_agent, opts, &current_url);
        let mut r = match method.as_str() {
            "POST" => hop_agent.post(&current_url),
            _ => hop_agent.get(&current_url),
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
                // Robots rules apply to every redirect hop, including a
                // same-origin redirect to a different path.
                if !opts.ignore_robots
                    && !robots_allows(base_agent, &next, opts, cache_dir.as_deref())
                {
                    return Err(format!(
                        "blocked by {}robots.txt (redirect; use --ignore-robots to override)",
                        next_parts.origin()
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
        let (mut buf, read_ok) = try_read(resp.into_reader(), limit, deadline);
        if !read_ok {
            return Err(format!("failed reading body from {}", current_url));
        }
        // Content-Encoding: deflate (and stacked codings) bypass ureq's
        // gzip decoder, so decode the chain here (each step capped at the
        // read limit: zip-bomb safe). enc_fully_decoded gates caching: a
        // body that could not be fully decoded may still be compressed.
        let enc_tokens = content_encoding_tokens(&content_encoding);
        let mut enc_fully_decoded = true;
        if !enc_tokens.is_empty() {
            let (decoded, complete) = decode_content_encoding(&enc_tokens, &buf, limit);
            buf = decoded;
            enc_fully_decoded = complete;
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
        // Unknown/stacked codings that failed to fully decode also skip
        // the cache (the stored bytes might still be compressed).
        if is_get && status == 200 && !truncated && enc_fully_decoded {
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
            body_bytes: buf,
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
    use std::io::Write as _;

    fn fetch_local(url: &str) -> Result<FetchResult, String> {
        let opts = FetchOpts {
            no_cache: true,
            timeout_secs: 2,
            ..Default::default()
        };
        fetch(&make_agent(2), url, &opts, &Request::get())
    }

    fn gz(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn zl(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn raw_deflate(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn content_encoding_tokens_parse() {
        assert_eq!(content_encoding_tokens(""), Vec::<String>::new());
        assert_eq!(content_encoding_tokens("gzip"), ["gzip"]);
        assert_eq!(
            content_encoding_tokens("GZip, deflate"),
            ["gzip", "deflate"]
        );
        assert_eq!(
            content_encoding_tokens("  br , identity "),
            ["br", "identity"]
        );
    }

    #[test]
    fn content_encoding_single_and_stacked_decode() {
        let plain = b"hello hello hello, compressible world".repeat(4);
        // lone gzip (ureq usually strips this; the chain must too)
        let g = gz(&plain);
        let (out, ok) = decode_content_encoding(&["gzip".into()], &g, 1 << 20);
        assert!(ok && out == plain);
        // already-stripped gzip: plain bytes + gzip token = decoded
        let (out, ok) = decode_content_encoding(&["gzip".into()], &plain, 1 << 20);
        assert!(ok && out == plain);
        // deflate as zlib and as raw (servers send both)
        let (out, ok) = decode_content_encoding(&["deflate".into()], &zl(&plain), 1 << 20);
        assert!(ok && out == plain);
        let (out, ok) = decode_content_encoding(&["deflate".into()], &raw_deflate(&plain), 1 << 20);
        assert!(ok && out == plain);
        // stacked: header "gzip, deflate" => wire = deflate(gzip(plain))
        let stacked = zl(&gz(&plain));
        let (out, ok) =
            decode_content_encoding(&content_encoding_tokens("gzip, deflate"), &stacked, 1 << 20);
        assert!(ok && out == plain);
        // identity + empty are pass-through
        let (out, ok) = decode_content_encoding(&["identity".into()], &plain, 1 << 20);
        assert!(ok && out == plain);
        let (out, ok) = decode_content_encoding(&[], &plain, 1 << 20);
        assert!(ok && out == plain);
    }

    #[test]
    fn content_encoding_truncated_and_unknown_fail_closed() {
        let plain = b"hello hello hello, compressible world".repeat(8);
        // truncated gzip stream: must report not-fully-decoded, bytes intact
        let mut g = gz(&plain);
        g.truncate(g.len() / 2);
        let (out, ok) = decode_content_encoding(&["gzip".into()], &g, 1 << 20);
        assert!(!ok && out == g);
        // truncated zlib stream likewise
        let mut z = zl(&plain);
        z.truncate(z.len() - 3);
        let (out, ok) = decode_content_encoding(&["deflate".into()], &z, 1 << 20);
        assert!(!ok && out == z);
        // unknown coding (br): untouched bytes, not decoded
        let (out, ok) = decode_content_encoding(&["br".into()], &plain, 1 << 20);
        assert!(!ok && out == plain);
        // stacked with an unknown outer coding fails closed even if inner parses
        let stacked = zl(&gz(&plain));
        let (out, ok) = decode_content_encoding(
            &content_encoding_tokens("gzip, deflate, br"),
            &stacked,
            1 << 20,
        );
        assert!(!ok && out == stacked);
        // output cap: zip-bomb-ish input decodes to exactly the cap
        let bomb = gz(&vec![b'a'; 1 << 20]);
        let (out, ok) = decode_content_encoding(&["gzip".into()], &bomb, 1000);
        assert!(ok && out.len() == 1000);
    }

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
    fn proxy_no_proxy_rules_and_scheme_selection() {
        assert!(no_proxy_matches("localhost,127.0.0.1", "localhost", 80));
        assert!(no_proxy_matches(".example.com", "www.example.com", 443));
        assert!(no_proxy_matches("example.com:8080", "example.com", 8080));
        assert!(!no_proxy_matches("example.com:8080", "example.com", 80));
        assert!(!no_proxy_matches("example.com", "badexample.com", 80));
        assert!(no_proxy_matches("*", "anything.example", 443));
        assert!(proxy_from_values(
            "https",
            "example.com",
            443,
            Some("http://proxy.example:8080"),
            None,
            "",
        )
        .is_some());
        assert!(proxy_from_values(
            "https",
            "example.com",
            443,
            Some("http://proxy.example:8080"),
            None,
            "example.com",
        )
        .is_none());
        assert!(proxy_from_values(
            "http",
            "example.com",
            80,
            None,
            Some("http://proxy.example:8080"),
            "",
        )
        .is_some());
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

    #[test]
    fn robots_wildcards_and_end_anchor() {
        let txt = "User-agent: *\nDisallow: /*.secret$\nDisallow: /tmp*/x\n";
        assert!(!parse_robots(txt, "/foo.secret"));
        assert!(parse_robots(txt, "/foo.secret/more"));
        assert!(!parse_robots(txt, "/tmp/x"));
        assert!(!parse_robots(txt, "/tmp/abc/x"));
        assert!(parse_robots(txt, "/tmp/abc/y"));
    }

    #[test]
    fn robots_same_origin_redirect_is_rechecked() {
        use std::io::Read as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 2048];
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.split_whitespace().nth(1).unwrap_or("");
                let response = match path {
                    "/robots.txt" => {
                        let body = "User-agent: *\nDisallow: /private\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(), body
                        )
                    }
                    "/start" => "HTTP/1.1 302 Found\r\nLocation: /private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/private" => "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nprivate".to_string(),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let result = fetch_local(&format!("http://127.0.0.1:{}/start", port));
        server.join().unwrap();
        assert!(
            result.is_err() && result.as_ref().unwrap_err().contains("robots.txt"),
            "same-origin redirect must be robots-checked: {:?}",
            result
        );
    }

    #[test]
    fn robots_server_error_does_not_allow_fetch() {
        use std::io::Read as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            stream
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let result = fetch_local(&format!("http://127.0.0.1:{}/private", port));
        server.join().unwrap();
        assert!(
            result.is_err() && result.as_ref().unwrap_err().contains("robots.txt"),
            "robots 5xx must fail closed: {:?}",
            result
        );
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
        // Invalid names are errors and never select the default jar.
        for name in ["../evil", "a/b", "..", "my work", "a@b.com", "../x"] {
            assert!(cookie_file(&dir, Some(name)).is_err(), "name: {}", name);
            assert!(validate_jar_name(name).is_err(), "name: {}", name);
        }
        assert!(clear_jar(&dir, Some("work")).unwrap());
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
            let mode = std::fs::metadata(cookie_file(&dir, None).unwrap())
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
        let c = parse_set_cookie("sid=abc; Secure; Path=/app; HttpOnly").unwrap();
        assert_eq!(c.name, "sid");
        assert_eq!(c.value, "abc");
        assert!(c.secure);
        assert_eq!(c.path, "/app");
        assert_eq!(c.domain, None);
        assert_eq!(c.max_age, None);
        // No Secure attribute -> not secure.
        let c2 = parse_set_cookie("x=1; Path=/").unwrap();
        assert!(!c2.secure);
        assert_eq!(c2.path, "/");
        // Default path when absent.
        let c3 = parse_set_cookie("y=2").unwrap();
        assert!(!c3.secure);
        assert_eq!(c3.path, "/");
        // Path not starting with '/' is ignored (RFC 6265), Domain is
        // dot-stripped + lowercased, Max-Age parsed.
        let c4 = parse_set_cookie("z=3; Path=app; Domain=.Example.COM; Max-Age=60").unwrap();
        assert_eq!(c4.path, "/");
        assert_eq!(c4.domain.as_deref(), Some("example.com"));
        assert_eq!(c4.max_age, Some(60));
    }

    #[test]
    fn ssrf_ranges_and_aton_forms() {
        // CGNAT shared space, documentation, benchmarking, reserved,
        // "this network", multicast: all non-public for SSRF purposes.
        for h in [
            "100.64.0.1",
            "100.127.255.254",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
            "198.19.255.1",
            "240.0.0.1",
            "0.1.2.3",
            "224.0.0.1",
        ] {
            assert!(host_is_non_public(h), "{}", h);
        }
        // Just outside CGNAT /10 is public again.
        assert!(!host_is_non_public("100.128.0.1"));
        assert!(!host_is_non_public("100.63.0.1"));
        // IPv6 embeddings of the metadata address must be blocked.
        assert!(host_is_non_public("[64:ff9b::a9fe:a9fe]"), "NAT64 metadata");
        assert!(host_is_non_public("[2002:a9fe:a9fe::1]"), "6to4 metadata");
        assert!(
            host_is_non_public("[::a9fe:a9fe]"),
            "v4-compatible metadata"
        );
        assert!(host_is_non_public("[2001:db8::1]"), "v6 documentation");
        assert!(host_is_non_public("[ff02::1]"), "v6 multicast");
        // Embeddings of a public v4 stay allowed.
        assert!(!host_is_non_public("[64:ff9b::808:808]"));
        assert!(!host_is_non_public("[2002:0808:0808::1]"));
        // inet_aton / WHATWG numeric IPv4 forms.
        for h in [
            "127.1",
            "127.0.1",
            "2130706433",
            "0x7f000001",
            "0x7f.1",
            "0177.0.0.1",
            "2852039166", // 169.254.169.254 as one number
        ] {
            assert!(host_is_non_public(h), "aton {}", h);
        }
        assert_eq!(
            parse_aton_ipv4("127.1"),
            Some(std::net::Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_aton_ipv4("0x7f.1"),
            Some(std::net::Ipv4Addr::new(127, 0, 0, 1))
        );
        // IPv6 zone ids must not smuggle a link-local literal through.
        assert!(host_is_non_public("[fe80::1%25eth0]"), "zone-id link-local");
        assert!(host_is_non_public("[fe80::1%eth0]"), "zone-id link-local");
        assert!(!host_is_non_public(
            "[2606:2800:220:1:248:1893:25c8:1946%25eth0]"
        ));
        assert_eq!(parse_aton_ipv4("example.com"), None);
        assert_eq!(parse_aton_ipv4("256.0.0.1"), None);
        assert_eq!(parse_aton_ipv4("1.2.3.4.5"), None);
    }

    #[test]
    fn cookie_domain_and_host_only_rules() {
        let dir = std::env::temp_dir().join(format!("ta-domcookie-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // No Domain attribute: host-only — NOT sent to subdomains.
        store_cookie(&dir, "example.com", "hostonly=1", None);
        assert_eq!(
            load_cookies(&dir, "sub.example.com", "https", "/", None),
            ""
        );
        assert_eq!(
            load_cookies(&dir, "example.com", "https", "/", None),
            "hostonly=1"
        );
        // Domain attribute matching the setting host: sent to subdomains.
        store_cookie(&dir, "www.example.com", "dom=2; Domain=.example.com", None);
        assert_eq!(
            load_cookies(&dir, "api.example.com", "https", "/", None),
            "dom=2"
        );
        // Domain attribute for an unrelated domain: rejected outright.
        store_cookie(&dir, "example.com", "evil=3; Domain=other.com", None);
        assert_eq!(load_cookies(&dir, "other.com", "https", "/", None), "");
        // Max-Age=0 deletes the cookie (logout flows rely on this); the
        // unrelated domain cookie for example.com remains.
        store_cookie(&dir, "example.com", "hostonly=gone; Max-Age=0", None);
        assert_eq!(
            load_cookies(&dir, "example.com", "https", "/", None),
            "dom=2"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cookie_tsv_injection_rejected_and_host_case_insensitive() {
        let dir = std::env::temp_dir().join(format!("ta-cookie-inj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Values with CR/LF/tab would forge extra TSV rows in the jar:
        // such a cookie is refused whole.
        store_cookie(&dir, "example.com", "a=1\r\nevil.com\tinjected=2", None);
        // A Path attribute carrying a tab/newline is ignored (cookie kept
        // with the default path) — the tainted value never reaches the jar.
        store_cookie(&dir, "example.com", "b=2; Path=/\tforged", None);
        store_cookie(&dir, "example.com", "c=3; Path=/x\nforged", None);
        // A well-formed cookie still stores fine, under mixed-case host.
        store_cookie(&dir, "ExAmPle.Com", "ok=1", None);
        assert_eq!(
            load_cookies(&dir, "example.com", "https", "/", None),
            "b=2; c=3; ok=1",
            "value-injection refused; tainted Path ignored; host match is case-insensitive"
        );
        // Domain cookie from a mixed-case setter still matches subdomains.
        store_cookie(&dir, "WWW.Example.COM", "dom=9; Domain=.example.com", None);
        assert_eq!(
            load_cookies(&dir, "api.example.com", "https", "/", None),
            "dom=9"
        );
        // Host-only cookie must NOT leak to a subdomain even with case games.
        assert!(!load_cookies(&dir, "sub.EXAMPLE.com", "https", "/", None).contains("ok=1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_meta_values_cannot_forge_lines() {
        // CR/LF are stripped so a hostile ETag cannot inject meta fields.
        assert_eq!(meta_send_safe("a\rb\nc\r\nd"), "abcd");
        assert_eq!(meta_send_safe("clean/value"), "clean/value");
    }

    #[test]
    fn ssrf_blocked_ranges_table() {
        // Every range the audit requires must be blocked (spot-checked at
        // representative addresses); public controls must stay allowed.
        for h in [
            "100.64.0.1",           // CGNAT 100.64/10
            "100.127.255.254",      // CGNAT top
            "192.0.0.1",            // 192.0.0/24 (IETF special)
            "192.0.2.1",            // TEST-NET-1 documentation
            "198.18.0.1",           // benchmarking 198.18/15
            "198.51.100.1",         // TEST-NET-2
            "203.0.113.1",          // TEST-NET-3
            "224.0.0.251",          // multicast 224/4
            "240.0.0.1",            // reserved 240/4
            "255.255.255.255",      // broadcast
            "0.0.0.0",              // unspecified
            "169.254.169.254",      // link-local cloud metadata
            "10.0.0.1",             // RFC1918
            "172.31.255.255",       // RFC1918 top
            "192.168.1.1",          // RFC1918
            "100::1",               // discard-only 100::/64
            "2001:db8::1",          // documentation 2001:db8::/32
            "2001:2::1",            // benchmarking 2001:2::/48
            "2001::1",              // Teredo 2001::/32
            "fec0::1",              // site-local fec0::/10
            "fe80::1",              // link-local
            "fd00::1",              // ULA
            "::1",                  // loopback
            "::",                   // unspecified
            "ff02::1",              // multicast
            "[64:ff9b::a9fe:a9fe]", // NAT64 -> 169.254.169.254
            "[2002:0a00:0001::1]",  // 6to4 -> 10.0.0.1
        ] {
            assert!(host_is_non_public(h), "{} must be blocked", h);
        }
        for h in [
            "100.63.255.255", // just below CGNAT
            "100.128.0.0",    // just above CGNAT
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34", // example.com
            "[2606:4700:4700::1111]",
            "[2001:4860:4860::8888]",
        ] {
            assert!(!host_is_non_public(h), "{} must stay allowed", h);
        }
    }
}
