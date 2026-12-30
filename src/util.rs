//! Small from-scratch utilities: hashing, JSON writing, URL resolution,
//! entity decoding, charset decoding, percent-encoding.
//! Nothing here is copied from any browser project.

/// FNV-1a 64-bit. Used only for cache file names (not security).
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// FNV-1 (multiply-then-xor) with a different offset basis: an
/// independent second hash so the pair behaves like a 128-bit key.
fn fnv1(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in bytes {
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        h ^= b as u64;
    }
    h
}

/// Cache-key hash: FNV-1a ‖ FNV-1 (128 bits total). The old 64-bit key
/// invited accidental collisions (birthday bound ~2^32 URLs) that made
/// unrelated cache entries thrash each other; 128 bits removes the
/// practical risk while staying dependency-free. Cache filenames change
/// (one-time miss for existing caches — they are disposable by design).
pub fn fnv_hex(s: &str) -> String {
    format!("{:016x}{:016x}", fnv1a(s.as_bytes()), fnv1(s.as_bytes()))
}

/// Rough token estimate used for budgeting: ~4 chars/token.
/// Deliberately simple and deterministic so agents can plan with it.
/// Calibrated token estimator (single pass). Real BPE tokenizers cost more
/// than chars/4 on punctuation/URL/CJK-heavy text and less on plain prose;
/// this weighting (validated against cl100k_base: wiki markdown ~-5%,
/// JSON/API ~-13%, CJK ~-4%, prose/code ~+13%) tracks them far closer than
/// the old flat chars/4. Still an estimate — budget with headroom.
pub fn est_tokens(s: &str) -> usize {
    let mut chars = 0usize;
    let mut punct = 0usize;
    let mut cjk = 0usize;
    for c in s.chars() {
        chars += 1;
        let cp = c as u32;
        if (0x1100..=0x11FF).contains(&cp)
            || (0x2E80..=0x9FFF).contains(&cp)
            || (0xAC00..=0xD7AF).contains(&cp)
            || (0xF900..=0xFAFF).contains(&cp)
            || (0xFF00..=0xFFEF).contains(&cp)
        {
            cjk += 1;
        } else if matches!(
            c,
            '{' | '}'
                | '['
                | ']'
                | '('
                | ')'
                | '<'
                | '>'
                | '|'
                | '\\'
                | '/'
                | '@'
                | '#'
                | '%'
                | '^'
                | '&'
                | '*'
                | '+'
                | '='
                | '~'
                | '`'
                | '$'
                | ';'
                | ':'
        ) {
            punct += 1;
        }
    }
    (chars as f64 * 1.03 / 4.0 + punct as f64 / 10.0 + cjk as f64 * 0.9).ceil() as usize
}

/// Per-character token cost under the `est_tokens` weights (before the
/// final ceil). Used by token-accurate truncation so a budget cut lands
/// by estimated tokens, not by character count — a flat chars/4 cut
/// overshoots on CJK text by ~4x (CJK chars cost ~1.16 tokens here).
fn char_token_cost(c: char) -> f64 {
    let cp = c as u32;
    let mut cost = 1.03 / 4.0;
    if (0x1100..=0x11FF).contains(&cp)
        || (0x2E80..=0x9FFF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFF00..=0xFFEF).contains(&cp)
    {
        cost += 0.9;
    } else if matches!(
        c,
        '{' | '}'
            | '['
            | ']'
            | '('
            | ')'
            | '<'
            | '>'
            | '|'
            | '\\'
            | '/'
            | '@'
            | '#'
            | '%'
            | '^'
            | '&'
            | '*'
            | '+'
            | '='
            | '~'
            | '`'
            | '$'
            | ';'
            | ':'
    ) {
        cost += 0.1;
    }
    cost
}

/// Byte index at which a `max_tokens`-budget window ending at
/// `end_byte` should start: walks backwards over chars accumulating
/// token cost. `end_byte` must be a char boundary (or s.len()).
pub fn window_start_for_tokens(s: &str, end_byte: usize, max_tokens: usize) -> usize {
    if max_tokens == 0 {
        return end_byte.min(s.len());
    }
    let mut cost = 0.0f64;
    let mut start = end_byte.min(s.len());
    for (idx, c) in s[..start].char_indices().rev() {
        let cc = char_token_cost(c);
        if cost + cc > max_tokens as f64 {
            break;
        }
        cost += cc;
        start = idx;
    }
    start
}

/// Truncate `s` to at most `max_tokens` estimated tokens (the same
/// estimator `est_tokens` uses, so the result satisfies
/// `est_tokens(result) <= max_tokens` whenever the whole string would
/// exceed it slightly — the walk stops before the char that would push
/// the running cost over budget). Returns the longest fitting prefix.
/// Note `est_tokens` ceils its total; a prefix whose raw cost is <= the
/// budget can still ceil to budget+1 when budget is reached exactly at
/// a fractional boundary — callers enforcing a hard cap should pass
/// `max_tokens - 1` (render_output does).
pub fn truncate_to_tokens(s: &str, max_tokens: usize) -> String {
    if max_tokens == 0 {
        return String::new();
    }
    if est_tokens(s) <= max_tokens {
        return s.to_string();
    }
    let mut cost = 0.0f64;
    let mut end = s.len();
    for (idx, c) in s.char_indices() {
        let cc = char_token_cost(c);
        if cost + cc > max_tokens as f64 {
            end = idx;
            break;
        }
        cost += cc;
    }
    s[..end].to_string()
}

/// Strip insignificant whitespace from a JSON document (string-aware).
/// Pure token saving for API responses; invalid JSON degrades to the same
/// whitespace-stripped text, never a panic.
pub fn minify_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_str = false;
    let mut esc = false;
    for c in s.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// Sniff raster image format + dimensions from header bytes.
/// Returns (format, "WxH" or "") — enough to describe an image honestly
/// without pretending to render it.
pub fn image_info(b: &[u8]) -> Option<(String, String)> {
    let be16 = |i: usize| -> u16 { ((b[i] as u16) << 8) | b[i + 1] as u16 };
    let be32 = |i: usize| -> u32 {
        ((b[i] as u32) << 24)
            | ((b[i + 1] as u32) << 16)
            | ((b[i + 2] as u32) << 8)
            | b[i + 3] as u32
    };
    let le16 = |i: usize| -> u16 { (b[i] as u16) | ((b[i + 1] as u16) << 8) };
    if b.len() >= 24 && b.starts_with(b"\x89PNG\r\n\x1a\n") && &b[12..16] == b"IHDR" {
        return Some(("PNG".into(), format!("{}x{}", be32(16), be32(20))));
    }
    if b.len() >= 10 && (b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")) {
        return Some(("GIF".into(), format!("{}x{}", le16(6), le16(8))));
    }
    if b.len() >= 26 && b.starts_with(b"BM") {
        let w = i32::from_le_bytes([b[18], b[19], b[20], b[21]]);
        let h = i32::from_le_bytes([b[22], b[23], b[24], b[25]]).abs();
        return Some(("BMP".into(), format!("{}x{}", w, h)));
    }
    if b.len() >= 30 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        if &b[12..16] == b"VP8X" && b.len() >= 30 {
            let w = (1 + (b[24] as u32)) | ((b[25] as u32) << 8) | ((b[26] as u32) << 16);
            let h = (1 + (b[27] as u32)) | ((b[28] as u32) << 8) | ((b[29] as u32) << 16);
            return Some(("WebP".into(), format!("{}x{}", w, h)));
        }
        return Some(("WebP".into(), String::new()));
    }
    if b.len() >= 4 && b[0] == 0xFF && b[1] == 0xD8 {
        // JPEG: walk segments looking for SOF0/1/2 (0xC0-0xC2)
        let mut i = 2usize;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = b[i + 1];
            if (0xC0..=0xC2).contains(&marker) {
                let h = be16(i + 5);
                let w = be16(i + 7);
                return Some(("JPEG".into(), format!("{}x{}", w, h)));
            }
            if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
                i += 2;
                continue;
            }
            let len = be16(i + 2) as usize;
            if len < 2 {
                break;
            }
            i += 2 + len;
        }
        return Some(("JPEG".into(), String::new()));
    }
    None
}

/// Escape a string for inclusion inside JSON double quotes (quotes added by caller helpers).
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Case-insensitive (ASCII) substring search without allocating.
/// The needle is expected to already be lower-case (only ASCII case is folded,
/// matching `to_ascii_lowercase` semantics for the needle).
pub fn contains_ci_ascii(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Case-insensitive (ASCII) prefix test without allocating. Needle must be lower-case.
pub fn starts_with_ci_ascii(s: &str, prefix_lower: &str) -> bool {
    let s = s.as_bytes();
    let p = prefix_lower.as_bytes();
    s.len() >= p.len() && s[..p.len()].eq_ignore_ascii_case(p)
}

pub fn json_str(s: &str) -> String {
    format!("\"{}\"", json_escape(s))
}

pub fn pct_encode(s: &str, form: bool) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else if form && b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Percent-decode a form/query component: '+' means space
/// (application/x-www-form-urlencoded semantics).
pub fn pct_decode(s: &str) -> String {
    pct_decode_inner(s, true)
}

/// Percent-decode without the form '+'→space rule: for path segments and
/// embedded URLs, where a literal '+' is data, not a space.
pub fn pct_decode_strict(s: &str) -> String {
    pct_decode_inner(s, false)
}

fn pct_decode_inner(s: &str, plus_as_space: bool) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if plus_as_space && bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = (bytes[i + 1] as char).to_digit(16);
            let l = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push((h * 16 + l) as u8);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Collapse all whitespace runs to single spaces and trim.
pub fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_ws = true; // trims leading space
    for c in s.chars() {
        if c.is_whitespace() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(c);
            last_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------- URL handling

#[derive(Debug, Clone)]
pub struct UrlParts {
    pub scheme: String,
    pub userinfo: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub path: String,
    pub query: Option<String>,
}

impl UrlParts {
    pub fn origin(&self) -> String {
        match self.port {
            Some(p)
                if !((self.scheme == "https" && p == 443)
                    || (self.scheme == "http" && p == 80)) =>
            {
                format!("{}://{}:{}", self.scheme, self.host, p)
            }
            _ => format!("{}://{}", self.scheme, self.host),
        }
    }
    pub fn to_url(&self) -> String {
        let mut s = String::new();
        s.push_str(&self.scheme);
        s.push_str("://");
        if let Some(u) = &self.userinfo {
            if !u.is_empty() {
                s.push_str(u);
                s.push('@');
            }
        }
        // host[:port] with default-port elision, matching origin()
        match self.port {
            Some(p)
                if !((self.scheme == "https" && p == 443)
                    || (self.scheme == "http" && p == 80)) =>
            {
                s.push_str(&format!("{}:{}", self.host, p));
            }
            _ => s.push_str(&self.host),
        }
        s.push_str(if self.path.is_empty() {
            "/"
        } else {
            &self.path
        });
        if let Some(q) = &self.query {
            if !q.is_empty() {
                s.push('?');
                s.push_str(q);
            }
        }
        s
    }
}

pub fn parse_url(url: &str) -> Option<UrlParts> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let scheme_ok = !scheme.is_empty()
        && scheme
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic())
            .unwrap_or(false)
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !scheme_ok {
        return None;
    }
    // authority up to / ? #
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let after = &rest[auth_end..];
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u.to_string()), h),
        None => (None, authority),
    };
    let (host, port) = if let Some(stripped) = hostport.strip_prefix('[') {
        // IPv6 literal
        let (h, tail) = stripped.split_once(']')?;
        let p = tail.strip_prefix(':').and_then(|x| x.parse::<u16>().ok());
        (format!("[{}]", h), p)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() {
            (h.to_string(), p.parse::<u16>().ok())
        } else {
            (hostport.to_string(), None)
        }
    } else {
        (hostport.to_string(), None)
    };
    if host.is_empty() {
        return None;
    }
    let (path_q, _frag) = match after.split_once('#') {
        Some((a, _)) => (a, ()),
        None => (after, ()),
    };
    let (path, query) = match path_q.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (path_q.to_string(), None),
    };
    Some(UrlParts {
        scheme,
        userinfo,
        host: host.to_ascii_lowercase(),
        port,
        path: if path.is_empty() { "/".into() } else { path },
        query,
    })
}

pub fn strip_fragment(url: &str) -> String {
    match url.split_once('#') {
        Some((a, _)) => a.to_string(),
        None => url.to_string(),
    }
}

pub fn origin_of(url: &str) -> String {
    parse_url(url).map(|p| p.origin()).unwrap_or_default()
}

fn normalize_path(path: &str) -> String {
    let trailing_slash = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// Resolve a possibly-relative reference against a base URL (RFC 3986-style, simplified).
pub fn resolve_url(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.is_empty() {
        return strip_fragment(base);
    }
    // Absolute URL with scheme (but not scheme-relative)
    if let Some(colon) = href.find(':') {
        let scheme = &href[..colon];
        if !scheme.is_empty()
            && scheme
                .chars()
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false)
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            && !scheme.contains('/')
        {
            return href.to_string();
        }
    }
    let b = match parse_url(base) {
        Some(b) => b,
        None => return href.to_string(),
    };
    if let Some(rest) = href.strip_prefix("//") {
        return format!("{}://{}", b.scheme, rest);
    }
    if let Some(rest) = href.strip_prefix('/') {
        // split query/fragment off the path part
        let end = rest.find(['?', '#']).unwrap_or(rest.len());
        let (p, tail) = rest.split_at(end);
        return format!(
            "{}{}{}",
            b.origin(),
            normalize_path(&format!("/{}", p)),
            tail
        );
    }
    if href.starts_with('#') {
        return format!("{}{}", strip_fragment(&b.to_url()), href);
    }
    if let Some(stripped) = href.strip_prefix('?') {
        let mut p = b.clone();
        let (q, frag) = match stripped.split_once('#') {
            Some((q, f)) => (q.to_string(), format!("#{}", f)),
            None => (stripped.to_string(), String::new()),
        };
        p.query = Some(q);
        return format!("{}{}", p.to_url(), frag);
    }
    // Relative path: merge with base directory.
    let end = href.find(['?', '#']).unwrap_or(href.len());
    let (rel, tail) = href.split_at(end);
    let dir = match b.path.rfind('/') {
        Some(idx) => &b.path[..=idx],
        None => "/",
    };
    format!(
        "{}{}{}",
        b.origin(),
        normalize_path(&format!("{}{}", dir, rel)),
        tail
    )
}

// ---------------------------------------------------------------- entities

fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00a0}',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "laquo" => '«',
        "raquo" => '»',
        "times" => '×',
        "divide" => '÷',
        "plusmn" => '±',
        "deg" => '°',
        "micro" => 'µ',
        "para" => '¶',
        "sect" => '§',
        "middot" => '·',
        "bull" => '•',
        "dagger" => '†',
        "permil" => '‰',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "curren" => '¤',
        "brvbar" => '¦',
        "uml" => '¨',
        "ordf" => 'ª',
        "ordm" => 'º',
        "iexcl" => '¡',
        "iquest" => '¿',
        "szlig" => 'ß',
        "agrave" => 'à',
        "aacute" => 'á',
        "acirc" => 'â',
        "atilde" => 'ã',
        "auml" => 'ä',
        "aring" => 'å',
        "aelig" => 'æ',
        "ccedil" => 'ç',
        "egrave" => 'è',
        "eacute" => 'é',
        "ecirc" => 'ê',
        "euml" => 'ë',
        "igrave" => 'ì',
        "iacute" => 'í',
        "icirc" => 'î',
        "iuml" => 'ï',
        "ntilde" => 'ñ',
        "ograve" => 'ò',
        "oacute" => 'ó',
        "ocirc" => 'ô',
        "otilde" => 'õ',
        "ouml" => 'ö',
        "oslash" => 'ø',
        "ugrave" => 'ù',
        "uacute" => 'ú',
        "ucirc" => 'û',
        "uuml" => 'ü',
        "yacute" => 'ý',
        "yuml" => 'ÿ',
        "Agrave" => 'À',
        "Aacute" => 'Á',
        "Acirc" => 'Â',
        "Atilde" => 'Ã',
        "Auml" => 'Ä',
        "Aring" => 'Å',
        "AElig" => 'Æ',
        "Ccedil" => 'Ç',
        "Egrave" => 'È',
        "Eacute" => 'É',
        "Ecirc" => 'Ê',
        "Euml" => 'Ë',
        "Igrave" => 'Ì',
        "Iacute" => 'Í',
        "Icirc" => 'Î',
        "Iuml" => 'Ï',
        "Ntilde" => 'Ñ',
        "Ograve" => 'Ò',
        "Oacute" => 'Ó',
        "Ocirc" => 'Ô',
        "Otilde" => 'Õ',
        "Ouml" => 'Ö',
        "Oslash" => 'Ø',
        "Ugrave" => 'Ù',
        "Uacute" => 'Ú',
        "Ucirc" => 'Û',
        "Uuml" => 'Ü',
        "Yacute" => 'Ý',
        "alpha" => 'α',
        "beta" => 'β',
        "gamma" => 'γ',
        "delta" => 'δ',
        "epsilon" => 'ε',
        "lambda" => 'λ',
        "mu" => 'μ',
        "pi" => 'π',
        "sigma" => 'σ',
        "omega" => 'ω',
        "Alpha" => 'Α',
        "Beta" => 'Β',
        "Gamma" => 'Γ',
        "Delta" => 'Δ',
        "Pi" => 'Π',
        "Sigma" => 'Σ',
        "Omega" => 'Ω',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        "harr" => '↔',
        "le" => '≤',
        "ge" => '≥',
        "ne" => '≠',
        "asymp" => '≈',
        "infin" => '∞',
        "minus" => '−',
        "lowast" => '∗',
        "radic" => '√',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "sbquo" => '‚',
        "bdquo" => '„',
        "lsaquo" => '‹',
        "rsaquo" => '›',
        "spades" => '♠',
        "clubs" => '♣',
        "hearts" => '♥',
        "diams" => '♦',
        "check" => '✓',
        "cross" => '✗',
        "Tab" => '\t',
        "NewLine" => '\n',
        "excl" => '!',
        "num" => '#',
        "dollar" => '$',
        "percnt" => '%',
        "lpar" => '(',
        "rpar" => ')',
        "ast" => '*',
        "plus" => '+',
        "comma" => ',',
        "period" => '.',
        "sol" => '/',
        "colon" => ':',
        "semi" => ';',
        "equals" => '=',
        "quest" => '?',
        "commat" => '@',
        "lsqb" => '[',
        "rsqb" => ']',
        "Hat" => '^',
        "lowbar" => '_',
        "grave" => '`',
        "lcub" => '{',
        "verbar" => '|',
        "rcub" => '}',
        "tilde" => '~',
        _ => return None,
    })
}

/// Decode HTML entities (&name;, &#123;, &#x1F600;) in a text fragment.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            // Find terminating ';' within a short window (longer for
            // numeric references, whose digit runs can be long).
            let window = if bytes.get(i + 1) == Some(&b'#') {
                34
            } else {
                12
            };
            let mut j = i + 1;
            while j < bytes.len()
                && j - i <= window
                && bytes[j] != b';'
                && bytes[j] != b'&'
                && bytes[j] != b'<'
                && bytes[j] != b' '
            {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b';' && j > i + 1 {
                let ent = &s[i + 1..j];
                let decoded: Option<String> = if let Some(num) = ent.strip_prefix('#') {
                    let v = if let Some(hex) =
                        num.strip_prefix('x').or_else(|| num.strip_prefix('X'))
                    {
                        u64::from_str_radix(hex, 16).ok()
                    } else {
                        num.parse::<u64>().ok()
                    };
                    v.map(|v| {
                        // HTML numeric-reference rules: NUL, >U+10FFFF and
                        // surrogates become U+FFFD; C1 controls redirect
                        // through the windows-1252 table (&#128; = €).
                        if v == 0 || v > 0x10FFFF || (0xD800..=0xDFFF).contains(&v) {
                            '\u{fffd}'.to_string()
                        } else if (0x80..=0x9F).contains(&v) {
                            WIN1252_HIGH[(v - 0x80) as usize].to_string()
                        } else {
                            char::from_u32(v as u32)
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| '\u{fffd}'.to_string())
                        }
                    })
                } else {
                    named_entity(ent).map(|c| c.to_string())
                };
                if let Some(d) = decoded {
                    out.push_str(&d);
                    i = j + 1;
                    continue;
                }
            }
            // HTML's legacy named references also work without a
            // semicolon. Require a clean boundary so `&ampx` is not
            // partially consumed as `&amp` + `x` (and attribute values
            // do not lose a literal `=`).
            let name_start = i + 1;
            let mut name_end = name_start;
            while name_end < bytes.len() && bytes[name_end].is_ascii_alphanumeric() {
                name_end += 1;
            }
            if name_end > name_start && bytes.get(name_end) != Some(&b';') {
                let boundary = bytes
                    .get(name_end)
                    .map(|b| !b.is_ascii_alphanumeric() && *b != b'=')
                    .unwrap_or(true);
                if boundary {
                    if let Some(d) = named_entity(&s[name_start..name_end]) {
                        out.push(d);
                        i = name_end;
                        continue;
                    }
                }
            }
            out.push('&');
            i += 1;
        } else {
            // copy one UTF-8 char
            let ch_len = utf8_len(bytes[i]);
            let end = (i + ch_len).min(bytes.len());
            out.push_str(&s[i..end]);
            i = end;
        }
    }
    out
}

pub fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else if b >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

// ---------------------------------------------------------------- charset decoding

const WIN1252_HIGH: [char; 32] = [
    '\u{20ac}', '\u{fffd}', '\u{201a}', '\u{0192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02c6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{fffd}', '\u{017d}', '\u{fffd}',
    '\u{fffd}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02dc}', '\u{2122}', '\u{0161}', '\u{203a}', '\u{0153}', '\u{fffd}', '\u{017e}', '\u{0178}',
];

fn decode_western(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if (0x80..=0x9f).contains(&b) {
            out.push(WIN1252_HIGH[(b - 0x80) as usize]);
        } else {
            out.push(b as char); // latin1 identity for the rest
        }
    }
    out
}

const REPLACEMENT: char = '\u{FFFD}';

fn decode_sb(bytes: &[u8], hi: &[char; 128]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        out.push(if b >= 0x80 {
            hi[(b - 0x80) as usize]
        } else {
            b as char
        });
    }
    out
}

/// Shift_JIS byte pair -> JIS X 0208 (ku, ten) packed key. Verified
/// against cp932 for all assigned pairs (leads 0x81-0x9F carry rows
/// 1-62, 0xE0-0xEA rows 63-84; the trail byte interleaves the two
/// rows a lead covers: 0x40-0x7E -> ten 1-63 of the odd row,
/// 0x80-0x9E -> ten 64-94 odd, 0x9F-0xFC -> ten 1-94 even).
fn sjis_kuten(l: u8, t: u8) -> Option<u16> {
    let ku = if (0x81..=0x9F).contains(&l) {
        (l - 0x81) as u16 * 2 + 1
    } else if (0xE0..=0xEA).contains(&l) {
        (l - 0xE0) as u16 * 2 + 63
    } else {
        return None;
    };
    let (ku, ten) = if (0x40..=0x7E).contains(&t) {
        (ku, (t - 0x3F) as u16)
    } else if (0x80..=0x9E).contains(&t) {
        (ku, (t - 0x40) as u16)
    } else if (0x9F..=0xFC).contains(&t) {
        (ku + 1, (t - 0x9E) as u16)
    } else {
        return None;
    };
    Some((ku << 8) | ten)
}

fn decode_sjis(bytes: &[u8]) -> String {
    use crate::codecs::{lookup, JIS0208_KEYS, JIS0208_VALS};
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            // WHATWG SJIS (Windows-31J) maps 0x5C/0x7E to ASCII '\'/'~',
            // not the JIS X 0201 romaji ¥/‾ — browsers behave this way,
            // and Windows paths in SJIS text stay intact.
            0x00..=0x7F => {
                out.push(b as char);
                i += 1;
            }
            0xA1..=0xDF => {
                out.push(char::from_u32(0xFF61 + (b - 0xA1) as u32).unwrap_or(REPLACEMENT));
                i += 1;
            }
            _ => {
                if i + 1 < bytes.len() {
                    let t = bytes[i + 1];
                    let c = sjis_kuten(b, t).and_then(|k| lookup(JIS0208_KEYS, JIS0208_VALS, k));
                    match c {
                        Some(c) => {
                            out.push(c);
                            i += 2;
                        }
                        None => {
                            out.push(REPLACEMENT);
                            i += if (0x40..=0x7E).contains(&t) || (0x80..=0xFC).contains(&t) {
                                2
                            } else {
                                1
                            };
                        }
                    }
                } else {
                    out.push(REPLACEMENT);
                    i += 1;
                }
            }
        }
    }
    out
}

fn decode_euc_jp(bytes: &[u8]) -> String {
    use crate::codecs::{lookup, JIS0208_KEYS, JIS0208_VALS, JIS0212_KEYS, JIS0212_VALS};
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            // WHATWG EUC-JP: single bytes < 0x80 are ASCII (0x5C = '\').
            0x00..=0x7F => {
                out.push(b as char);
                i += 1;
            }
            0x8E if i + 1 < bytes.len() && (0xA1..=0xDF).contains(&bytes[i + 1]) => {
                out.push(
                    char::from_u32(0xFF61 + (bytes[i + 1] - 0xA1) as u32).unwrap_or(REPLACEMENT),
                );
                i += 2;
            }
            0x8F => {
                // JIS X 0212 three-byte character.
                if i + 2 < bytes.len() && bytes[i + 1] >= 0xA1 && bytes[i + 2] >= 0xA1 {
                    let ku = (bytes[i + 1] - 0xA0) as u16;
                    let ten = (bytes[i + 2] - 0xA0) as u16;
                    out.push(
                        lookup(JIS0212_KEYS, JIS0212_VALS, (ku << 8) | ten).unwrap_or(REPLACEMENT),
                    );
                    i += 3;
                } else {
                    out.push(REPLACEMENT);
                    i += 1;
                }
            }
            0xA1..=0xFE if i + 1 < bytes.len() && bytes[i + 1] >= 0xA1 => {
                let ku = (b - 0xA0) as u16;
                let ten = (bytes[i + 1] - 0xA0) as u16;
                out.push(
                    lookup(JIS0208_KEYS, JIS0208_VALS, (ku << 8) | ten).unwrap_or(REPLACEMENT),
                );
                i += 2;
            }
            _ => {
                out.push(REPLACEMENT);
                i += 1;
            }
        }
    }
    out
}

fn decode_iso2022_jp(bytes: &[u8]) -> String {
    use crate::codecs::{lookup, JIS0208_KEYS, JIS0208_VALS, JIS0212_KEYS, JIS0212_VALS};
    #[derive(Clone, Copy, PartialEq)]
    enum M {
        Ascii,
        Romaji,
        Kana,
        Kanji,
        Kanji212,
    }
    let mut mode = M::Ascii;
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1B {
            let n1 = bytes.get(i + 1).copied();
            let n2 = bytes.get(i + 2).copied();
            let n3 = bytes.get(i + 3).copied();
            match (n1, n2, n3) {
                (Some(b'$'), Some(b'('), Some(b'D')) => {
                    mode = M::Kanji212;
                    i += 4;
                }
                (Some(b'$'), Some(b'@'), _) | (Some(b'$'), Some(b'B'), _) => {
                    mode = M::Kanji;
                    i += 3;
                }
                (Some(b'('), Some(b'B'), _) => {
                    mode = M::Ascii;
                    i += 3;
                }
                (Some(b'('), Some(b'J'), _) => {
                    mode = M::Romaji;
                    i += 3;
                }
                (Some(b'('), Some(b'I'), _) => {
                    mode = M::Kana;
                    i += 3;
                }
                _ => {
                    i += 2;
                }
            }
            continue;
        }
        match mode {
            M::Ascii => {
                out.push(if b < 0x80 { b as char } else { REPLACEMENT });
                i += 1;
            }
            M::Romaji => {
                out.push(match b {
                    0x5C => '\u{00A5}',
                    0x7E => '\u{203E}',
                    0x00..=0x7F => b as char,
                    _ => REPLACEMENT,
                });
                i += 1;
            }
            M::Kana => {
                if (0x21..=0x5F).contains(&b) {
                    out.push(char::from_u32(0xFF61 + (b - 0x21) as u32).unwrap_or(REPLACEMENT));
                } else if b < 0x80 {
                    out.push(b as char);
                } else {
                    out.push(REPLACEMENT);
                }
                i += 1;
            }
            M::Kanji => {
                if (0x21..=0x7E).contains(&b)
                    && i + 1 < bytes.len()
                    && (0x21..=0x7E).contains(&bytes[i + 1])
                {
                    let ku = (b - 0x20) as u16;
                    let ten = (bytes[i + 1] - 0x20) as u16;
                    out.push(
                        lookup(JIS0208_KEYS, JIS0208_VALS, (ku << 8) | ten).unwrap_or(REPLACEMENT),
                    );
                    i += 2;
                } else {
                    out.push(REPLACEMENT);
                    i += 1;
                }
            }
            M::Kanji212 => {
                if (0x21..=0x7E).contains(&b)
                    && i + 1 < bytes.len()
                    && (0x21..=0x7E).contains(&bytes[i + 1])
                {
                    let ku = (b - 0x20) as u16;
                    let ten = (bytes[i + 1] - 0x20) as u16;
                    out.push(
                        lookup(JIS0212_KEYS, JIS0212_VALS, (ku << 8) | ten).unwrap_or(REPLACEMENT),
                    );
                    i += 2;
                } else {
                    out.push(REPLACEMENT);
                    i += 1;
                }
            }
        }
    }
    out
}

fn decode_euc_kr(bytes: &[u8]) -> String {
    use crate::codecs::{lookup, CP949EXT_KEYS, CP949EXT_VALS, KS1001_KEYS, KS1001_VALS};
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            out.push(b as char);
            i += 1;
        } else if i + 1 < bytes.len() {
            let t = bytes[i + 1];
            let key = ((b as u16) << 8) | t as u16;
            // cp949 (Unified Hangul Code) extension pairs first: they
            // never conflict with KS X 1001 values (verified at table
            // generation), and EUC-KR labels decode as windows-949 in
            // browsers anyway.
            if let Some(c) = lookup(CP949EXT_KEYS, CP949EXT_VALS, key) {
                out.push(c);
                i += 2;
            } else if b >= 0xA1 && t >= 0xA1 {
                let ku = (b - 0xA0) as u16;
                let ten = (t - 0xA0) as u16;
                out.push(lookup(KS1001_KEYS, KS1001_VALS, (ku << 8) | ten).unwrap_or(REPLACEMENT));
                i += 2;
            } else {
                out.push(REPLACEMENT);
                i += if (0x41..=0xFE).contains(&t) && t != 0x7F {
                    2
                } else {
                    1
                };
            }
        } else {
            out.push(REPLACEMENT);
            i += 1;
        }
    }
    out
}

/// ISO-2022-KR: ESC $ ) C designates KS X 1001 as G1; SO shifts it into
/// GL (7-bit pairs 0x21-0x7E), SI returns to ASCII. The 8-bit GR form
/// (pairs >= 0xA1) is also accepted — it is common in the wild.
fn decode_iso2022_kr(bytes: &[u8]) -> String {
    use crate::codecs::{lookup, KS1001_KEYS, KS1001_VALS};
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    let mut g1 = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1B {
            // Escape sequence: ESC + intermediates (0x20-0x2F) + final (0x30-0x7E).
            let mut j = i + 1;
            while j < bytes.len() && (0x20..=0x2F).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x30..=0x7E).contains(&bytes[j]) {
                j += 1;
            }
            i = if j > i + 1 { j } else { i + 2 };
            continue;
        }
        match b {
            0x0E => {
                g1 = true;
                i += 1;
            }
            0x0F => {
                g1 = false;
                i += 1;
            }
            0x20 => {
                out.push(' ');
                i += 1;
            }
            _ => {
                if g1
                    && (0x21..=0x7E).contains(&b)
                    && i + 1 < bytes.len()
                    && (0x21..=0x7E).contains(&bytes[i + 1])
                {
                    let ku = (b - 0x20) as u16;
                    let ten = (bytes[i + 1] - 0x20) as u16;
                    out.push(
                        lookup(KS1001_KEYS, KS1001_VALS, (ku << 8) | ten).unwrap_or(REPLACEMENT),
                    );
                    i += 2;
                } else if b < 0x80 && !g1 {
                    out.push(b as char);
                    i += 1;
                } else if b >= 0xA1 && i + 1 < bytes.len() && bytes[i + 1] >= 0xA1 {
                    let ku = (b - 0xA0) as u16;
                    let ten = (bytes[i + 1] - 0xA0) as u16;
                    out.push(
                        lookup(KS1001_KEYS, KS1001_VALS, (ku << 8) | ten).unwrap_or(REPLACEMENT),
                    );
                    i += 2;
                } else {
                    out.push(REPLACEMENT);
                    i += 1;
                }
            }
        }
    }
    out
}

/// GBK byte pairs (also serves GB2312/EUC-CN labels: GBK keeps the
/// GB2312 EUC-CN byte positions, and GB18030's two-byte range is GBK;
/// GB18030 four-byte sequences degrade to replacement chars).
fn decode_gbk(bytes: &[u8]) -> String {
    use crate::codecs::{lookup, GBK_KEYS, GBK_VALS};
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            out.push(b as char);
            i += 1;
        } else if b == 0x80 {
            out.push('\u{20AC}');
            i += 1;
        } else if i + 1 < bytes.len()
            && ((0x40..=0x7E).contains(&bytes[i + 1]) || (0x80..=0xFE).contains(&bytes[i + 1]))
        {
            let key = ((b as u16) << 8) | bytes[i + 1] as u16;
            out.push(lookup(GBK_KEYS, GBK_VALS, key).unwrap_or(REPLACEMENT));
            i += 2;
        } else {
            out.push(REPLACEMENT);
            i += 1;
        }
    }
    out
}

fn decode_big5(bytes: &[u8]) -> String {
    use crate::codecs::{lookup, BIG5_KEYS, BIG5_VALS};
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            out.push(b as char);
            i += 1;
        } else if i + 1 < bytes.len()
            && ((0x40..=0x7E).contains(&bytes[i + 1]) || (0xA1..=0xFE).contains(&bytes[i + 1]))
        {
            let key = ((b as u16) << 8) | bytes[i + 1] as u16;
            out.push(lookup(BIG5_KEYS, BIG5_VALS, key).unwrap_or(REPLACEMENT));
            i += 2;
        } else {
            out.push(REPLACEMENT);
            i += 1;
        }
    }
    out
}

/// Decode by *named* legacy charset (single-byte family + CJK
/// multibyte). Returns None for utf-8/unknown so the caller keeps its
/// existing fallback chain. A body that is valid UTF-8 with multibyte
/// sequences wins over a legacy declaration (mislabel rescue) —
/// except ISO-2022, whose bytes are 7-bit by construction.
fn decode_named_legacy(bytes: &[u8], cs: &str) -> Option<String> {
    let n: String = cs.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    enum D {
        Sb(&'static [char; 128]),
        Sjis,
        EucJp,
        Iso2022Jp,
        Iso2022Kr,
        EucKr,
        Gbk,
        Big5,
    }
    let d = if n.contains("shiftjis")
        || n.contains("sjis")
        || n.contains("ms932")
        || n.contains("cp932")
        || n.contains("windows31j")
    {
        D::Sjis
    } else if n.contains("iso2022jp") {
        D::Iso2022Jp
    } else if n.contains("iso2022kr") {
        D::Iso2022Kr
    } else if n.contains("eucjp") {
        D::EucJp
    } else if n.contains("euckr")
        || n.contains("cp949")
        || n.contains("windows949")
        || n.contains("ksx1001")
        || n.contains("ksc5601")
        || n.contains("korean")
    {
        D::EucKr
    } else if n.contains("gbk")
        || n.contains("gb2312")
        || n.contains("gb18030")
        || n.contains("cp936")
        || n.contains("windows936")
        || n.contains("euccn")
        || n == "chinese"
        || n.contains("csgb")
    {
        D::Gbk
    } else if n.contains("big5") || n.contains("cp950") || n.contains("windows950") {
        D::Big5
    } else if n.contains("1250") || n == "iso88592" || n == "latin2" {
        D::Sb(&crate::codecs::CP1250_HI)
    } else if n.contains("1251") || n == "iso88595" {
        D::Sb(&crate::codecs::CP1251_HI)
    } else if n.contains("1253") || n == "iso88597" {
        D::Sb(&crate::codecs::CP1253_HI)
    } else if n.contains("1254") || n == "iso88599" || n == "latin5" {
        D::Sb(&crate::codecs::CP1254_HI)
    } else if n.contains("1255") || n == "iso88598" {
        D::Sb(&crate::codecs::CP1255_HI)
    } else if n.contains("1256") || n == "iso88596" {
        D::Sb(&crate::codecs::CP1256_HI)
    } else if n.contains("1257") || n == "iso885913" {
        D::Sb(&crate::codecs::CP1257_HI)
    } else if n.contains("1258") {
        D::Sb(&crate::codecs::CP1258_HI)
    } else if n.contains("874") || n == "iso885911" || n == "tis620" {
        D::Sb(&crate::codecs::CP874_HI)
    } else if n.contains("koi8") {
        D::Sb(&crate::codecs::KOI8R_HI)
    } else if n.contains("1252")
        || n == "iso88591"
        || n == "iso8859"
        || n == "latin1"
        || n == "ascii"
        || n == "usascii"
    {
        D::Sb(&crate::codecs::CP1252_HI)
    } else {
        return None;
    };
    if !matches!(d, D::Iso2022Jp | D::Iso2022Kr)
        && std::str::from_utf8(bytes).is_ok()
        && bytes.iter().any(|&b| b >= 0xC0)
    {
        return std::str::from_utf8(bytes).ok().map(str::to_string);
    }
    Some(match d {
        D::Sb(tab) => decode_sb(bytes, tab),
        D::Sjis => decode_sjis(bytes),
        D::EucJp => decode_euc_jp(bytes),
        D::Iso2022Jp => decode_iso2022_jp(bytes),
        D::Iso2022Kr => decode_iso2022_kr(bytes),
        D::EucKr => decode_euc_kr(bytes),
        D::Gbk => decode_gbk(bytes),
        D::Big5 => decode_big5(bytes),
    })
}

fn decode_utf16(bytes: &[u8], little: bool) -> String {
    let mut units: Vec<u16> = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let u = if little {
            u16::from_le_bytes([bytes[i], bytes[i + 1]])
        } else {
            u16::from_be_bytes([bytes[i], bytes[i + 1]])
        };
        units.push(u);
        i += 2;
    }
    String::from_utf16_lossy(&units)
}

/// Decode bytes to text using a charset hint (from Content-Type), else BOM / UTF-8 fallback.
pub fn charset_param(ct: &str) -> Option<String> {
    ct.split(';').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        if k.trim().eq_ignore_ascii_case("charset") {
            Some(v.trim().trim_matches('"').trim().to_string())
        } else {
            None
        }
    })
}

pub fn bytes_contain(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && hay.len() >= needle.len()
        && hay.windows(needle.len()).any(|w| w == needle)
}

pub fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], true);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], false);
    }
    let cs = charset.unwrap_or("").to_ascii_lowercase();
    if cs.contains("utf-16") {
        return decode_utf16(bytes, cs.contains("le") || !cs.contains("be"));
    }
    if let Some(s) = decode_named_legacy(bytes, &cs) {
        return s;
    }
    // utf-8 (default) and anything unknown: try UTF-8, fall back to western if invalid.
    // Exception: invalidity only in the last few bytes means a truncated UTF-8
    // sequence at the cut point (e.g. --max-bytes) — use lossy UTF-8 instead of
    // re-decoding the whole page as latin-1 (which would mojibake everything).
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(e) => {
            if e.valid_up_to() + 4 >= bytes.len() {
                String::from_utf8_lossy(bytes).into_owned()
            } else {
                decode_western(bytes)
            }
        }
    }
}

/// Extract a charset hint from a <meta> tag in the first chunk of a document.
pub fn sniff_charset(head: &str) -> Option<String> {
    let lower = head.to_ascii_lowercase();
    for needle in ["charset=", "charset ="] {
        if let Some(pos) = lower.find(needle) {
            let rest = &lower[pos + needle.len()..];
            let mut val = String::new();
            for c in rest.chars() {
                if val.is_empty() && (c == '"' || c == '\'') {
                    continue; // opening quote of charset="..."
                }
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    val.push(c);
                } else {
                    break;
                }
            }
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolve_rel() {
        assert_eq!(
            resolve_url("https://a.b/dir/page.html", "../x?q=1#f"),
            "https://a.b/x?q=1#f"
        );
        assert_eq!(
            resolve_url("https://a.b/dir/page.html", "/top"),
            "https://a.b/top"
        );
        assert_eq!(
            resolve_url("https://a.b/dir/page.html", "//c.d/e"),
            "https://c.d/e"
        );
    }
    #[test]
    fn query_only_resolution_keeps_port_and_userinfo() {
        assert_eq!(
            resolve_url("https://user@a.b:8443/dir/p?q=1", "?q=2#f"),
            "https://user@a.b:8443/dir/p?q=2#f"
        );
        assert_eq!(
            resolve_url("https://[::1]:8080/a/b", "?x=1"),
            "https://[::1]:8080/a/b?x=1"
        );
    }
    #[test]
    fn sniff_quoted_charset() {
        assert_eq!(
            sniff_charset("<meta charset=\"utf-8\">").as_deref(),
            Some("utf-8")
        );
        assert_eq!(
            sniff_charset("<meta charset='windows-1252'>").as_deref(),
            Some("windows-1252")
        );
    }
    #[test]
    fn truncated_utf8_not_mojibaked() {
        // "héllo" cut inside the 2-byte é sequence
        let mut b = "héllo".as_bytes().to_vec();
        b.truncate(2); // 'h' + first byte of é
        let s = decode_charset(&b, None);
        assert!(s.starts_with('h'), "got: {:?}", s);
    }
    #[test]
    fn entities() {
        assert_eq!(
            decode_entities("a &amp; b &#65; &#x42; &copy;"),
            "a & b A B ©"
        );
        assert_eq!(decode_entities("&amp &copy &nbsp &lt"), "& © \u{a0} <");
        assert_eq!(decode_entities("&ampx"), "&ampx");
    }

    #[test]
    fn legacy_codec_samples() {
        assert_eq!(
            decode_charset(
                &[130, 177, 130, 241, 130, 201, 130, 191, 130, 205, 144, 162, 138, 69],
                Some("shift_jis")
            ),
            "こんにちは世界"
        );
        assert_eq!(decode_charset(&[182, 216, 182], Some("shift_jis")), "ｶﾘｶ");
        assert_eq!(
            decode_charset(
                &[198, 252, 203, 220, 184, 236, 165, 198, 165, 185, 165, 200],
                Some("euc-jp")
            ),
            "日本語テスト"
        );
        assert_eq!(
            decode_charset(
                &[27, 36, 66, 36, 51, 36, 115, 36, 75, 36, 65, 36, 79, 27, 40, 66, 65, 66, 67],
                Some("iso-2022-jp")
            ),
            "こんにちはABC"
        );
        assert_eq!(
            decode_charset(
                &[199, 209, 177, 185, 190, 238, 32, 197, 215, 189, 186, 198, 174],
                Some("euc-kr")
            ),
            "한국어 테스트"
        );
        assert_eq!(
            decode_charset(
                &[214, 208, 206, 196, 178, 226, 202, 212, 214, 208, 206, 196],
                Some("gbk")
            ),
            "中文测试中文"
        );
        assert_eq!(
            decode_charset(&[214, 208, 206, 196, 178, 226, 202, 212], Some("gb2312")),
            "中文测试"
        );
        assert_eq!(
            decode_charset(&[193, 99, 197, 233, 164, 164, 164, 229], Some("big5")),
            "繁體中文"
        );
        assert_eq!(
            decode_charset(
                &[207, 240, 232, 226, 229, 242, 32, 236, 232, 240],
                Some("windows-1251")
            ),
            "Привет мир"
        );
        assert_eq!(
            decode_charset(
                &[185, 230, 234, 156, 230, 191, 159, 241],
                Some("windows-1250")
            ),
            "ąćęśćżźń"
        );
        assert_eq!(
            decode_charset(&[227, 209, 205, 200, 199], Some("windows-1256")),
            "مرحبا"
        );
    }

    #[test]
    fn legacy_codec_corners() {
        assert_eq!(decode_charset(&[135, 69], Some("big5")), "𧉧");
        assert_eq!(decode_charset(&[143, 162, 175], Some("euc-jp")), "˘");
        assert_eq!(decode_charset(&[129, 65], Some("cp949")), "갂");
        assert_eq!(
            decode_charset(
                &[27, 36, 41, 67, 14, 71, 81, 49, 57, 62, 110, 15, 65, 66, 67],
                Some("iso-2022-kr")
            ),
            "한국어ABC"
        );
        assert_eq!(
            decode_charset(&[27, 36, 40, 68, 34, 47], Some("iso-2022-jp")),
            "˘"
        );
    }
    #[test]
    fn truncate_to_tokens_respects_budget() {
        // CJK-heavy text: a chars/4 cut would overshoot ~4x; the
        // token-cost walk must land inside the budget.
        let s = "日本語のテキストですこれはテストです".repeat(40);
        let t = truncate_to_tokens(&s, 50);
        assert!(est_tokens(&t) <= 50, "est={} t={:?}", est_tokens(&t), t);
        assert!(t.chars().count() < s.chars().count());
        // ASCII prose: budget respected, prefix preserved.
        let a = "hello world this is plain ascii prose for budgeting ".repeat(20);
        let ta = truncate_to_tokens(&a, 30);
        assert!(est_tokens(&ta) <= 30);
        assert!(a.starts_with(&ta));
        // Under budget: unchanged. Zero budget: empty.
        assert_eq!(truncate_to_tokens("short", 100), "short");
        assert_eq!(truncate_to_tokens("anything", 0), "");
    }

    #[test]
    fn pct_decode_strict_keeps_plus() {
        assert_eq!(pct_decode_strict("a+b%20c"), "a+b c");
        assert_eq!(pct_decode("a+b%20c"), "a b c"); // form semantics kept
        assert_eq!(pct_decode_strict("%2B"), "+");
    }

    #[test]
    fn entities_numeric_edges() {
        // Surrogates and NUL become U+FFFD; C1 redirects via cp1252.
        assert_eq!(decode_entities("&#xD800;"), "\u{fffd}");
        assert_eq!(decode_entities("&#0;"), "\u{fffd}");
        assert_eq!(decode_entities("&#128;"), "€");
        assert_eq!(decode_entities("&#x110000;"), "\u{fffd}");
        assert_eq!(decode_entities("&#999999999999;"), "\u{fffd}");
    }

    #[test]
    fn sjis_backslash_is_ascii() {
        // WHATWG SJIS: 0x5C is backslash, 0x7E is tilde (Windows-31J).
        assert_eq!(
            decode_charset(b"C:\\path\\file~x", Some("shift_jis")),
            "C:\\path\\file~x"
        );
        assert_eq!(decode_charset(b"a\\b~c", Some("euc-jp")), "a\\b~c");
    }

    #[test]
    fn utf8_mislabel_rescue() {
        // Body is really UTF-8 despite a legacy declaration.
        assert_eq!(
            decode_charset("日本語テスト".as_bytes(), Some("shift_jis")),
            "日本語テスト"
        );
        assert_eq!(
            decode_charset("Привет мир".as_bytes(), Some("windows-1251")),
            "Привет мир"
        );
        // Genuine legacy bytes (invalid UTF-8) are NOT rescued.
        assert_eq!(decode_charset(&[0x82, 0xB1], Some("shift_jis")), "こ");
    }
}
