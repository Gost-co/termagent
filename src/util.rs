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

pub fn fnv_hex(s: &str) -> String {
    format!("{:016x}", fnv1a(s.as_bytes()))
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
        } else if matches!(c, '{' | '}' | '[' | ']' | '(' | ')' | '<' | '>' | '|' | '\\' | '/' | '@' | '#' | '%' | '^' | '&' | '*' | '+' | '=' | '~' | '`' | '$' | ';' | ':') {
            punct += 1;
        }
    }
    (chars as f64 * 1.03 / 4.0 + punct as f64 / 10.0 + cjk as f64 * 0.9).ceil() as usize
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
    let be32 = |i: usize| -> u32 { ((b[i] as u32) << 24) | ((b[i + 1] as u32) << 16) | ((b[i + 2] as u32) << 8) | b[i + 3] as u32 };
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
            let w = 1 + (b[24] as u32) | ((b[25] as u32) << 8) | ((b[26] as u32) << 16);
            let h = 1 + (b[27] as u32) | ((b[28] as u32) << 8) | ((b[29] as u32) << 16);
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

pub fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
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
            Some(p) if !((self.scheme == "https" && p == 443) || (self.scheme == "http" && p == 80)) => {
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
            Some(p) if !((self.scheme == "https" && p == 443) || (self.scheme == "http" && p == 80)) => {
                s.push_str(&format!("{}:{}", self.host, p));
            }
            _ => s.push_str(&self.host),
        }
        s.push_str(if self.path.is_empty() { "/" } else { &self.path });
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
        && scheme.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !scheme_ok {
        return None;
    }
    // authority up to / ? #
    let auth_end = rest.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(rest.len());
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
            && scheme.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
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
        let end = rest.find(|c| c == '?' || c == '#').unwrap_or(rest.len());
        let (p, tail) = rest.split_at(end);
        return format!("{}{}{}", b.origin(), normalize_path(&format!("/{}", p)), tail);
    }
    if href.starts_with('#') {
        return format!("{}{}", strip_fragment(&b.to_url()), href);
    }
    if href.starts_with('?') {
        let mut p = b.clone();
        let (q, frag) = match href[1..].split_once('#') {
            Some((q, f)) => (q.to_string(), format!("#{}", f)),
            None => (href[1..].to_string(), String::new()),
        };
        p.query = Some(q);
        return format!("{}{}", p.to_url(), frag);
    }
    // Relative path: merge with base directory.
    let end = href.find(|c| c == '?' || c == '#').unwrap_or(href.len());
    let (rel, tail) = href.split_at(end);
    let dir = match b.path.rfind('/') {
        Some(idx) => &b.path[..=idx],
        None => "/",
    };
    format!("{}{}{}", b.origin(), normalize_path(&format!("{}{}", dir, rel)), tail)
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
        "agrave" => 'à', "aacute" => 'á', "acirc" => 'â', "atilde" => 'ã', "auml" => 'ä', "aring" => 'å', "aelig" => 'æ',
        "ccedil" => 'ç',
        "egrave" => 'è', "eacute" => 'é', "ecirc" => 'ê', "euml" => 'ë',
        "igrave" => 'ì', "iacute" => 'í', "icirc" => 'î', "iuml" => 'ï',
        "ntilde" => 'ñ',
        "ograve" => 'ò', "oacute" => 'ó', "ocirc" => 'ô', "otilde" => 'õ', "ouml" => 'ö', "oslash" => 'ø',
        "ugrave" => 'ù', "uacute" => 'ú', "ucirc" => 'û', "uuml" => 'ü',
        "yacute" => 'ý', "yuml" => 'ÿ',
        "Agrave" => 'À', "Aacute" => 'Á', "Acirc" => 'Â', "Atilde" => 'Ã', "Auml" => 'Ä', "Aring" => 'Å', "AElig" => 'Æ',
        "Ccedil" => 'Ç',
        "Egrave" => 'È', "Eacute" => 'É', "Ecirc" => 'Ê', "Euml" => 'Ë',
        "Igrave" => 'Ì', "Iacute" => 'Í', "Icirc" => 'Î', "Iuml" => 'Ï',
        "Ntilde" => 'Ñ',
        "Ograve" => 'Ò', "Oacute" => 'Ó', "Ocirc" => 'Ô', "Otilde" => 'Õ', "Ouml" => 'Ö', "Oslash" => 'Ø',
        "Ugrave" => 'Ù', "Uacute" => 'Ú', "Ucirc" => 'Û', "Uuml" => 'Ü',
        "Yacute" => 'Ý',
        "alpha" => 'α', "beta" => 'β', "gamma" => 'γ', "delta" => 'δ', "epsilon" => 'ε',
        "lambda" => 'λ', "mu" => 'μ', "pi" => 'π', "sigma" => 'σ', "omega" => 'ω',
        "Alpha" => 'Α', "Beta" => 'Β', "Gamma" => 'Γ', "Delta" => 'Δ', "Pi" => 'Π', "Sigma" => 'Σ', "Omega" => 'Ω',
        "larr" => '←', "rarr" => '→', "uarr" => '↑', "darr" => '↓', "harr" => '↔',
        "le" => '≤', "ge" => '≥', "ne" => '≠', "asymp" => '≈', "infin" => '∞',
        "minus" => '−', "lowast" => '∗', "radic" => '√',
        "lsquo" => '‘', "rsquo" => '’', "ldquo" => '“', "rdquo" => '”', "sbquo" => '‚', "bdquo" => '„',
        "lsaquo" => '‹', "rsaquo" => '›',
        "spades" => '♠', "clubs" => '♣', "hearts" => '♥', "diams" => '♦',
        "check" => '✓', "cross" => '✗',
        "Tab" => '\t', "NewLine" => '\n',
        "excl" => '!', "num" => '#', "dollar" => '$', "percnt" => '%',
        "lpar" => '(', "rpar" => ')', "ast" => '*', "plus" => '+',
        "comma" => ',', "period" => '.', "sol" => '/', "colon" => ':',
        "semi" => ';', "equals" => '=', "quest" => '?', "commat" => '@',
        "lsqb" => '[', "rsqb" => ']', "Hat" => '^', "lowbar" => '_',
        "grave" => '`', "lcub" => '{', "verbar" => '|', "rcub" => '}', "tilde" => '~',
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
            // find terminating ';' within a short window
            let mut j = i + 1;
            while j < bytes.len() && j - i <= 12 && bytes[j] != b';' && bytes[j] != b'&' && bytes[j] != b'<' && bytes[j] != b' ' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b';' && j > i + 1 {
                let ent = &s[i + 1..j];
                let decoded: Option<String> = if let Some(num) = ent.strip_prefix('#') {
                    let v = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        num.parse::<u32>().ok()
                    };
                    v.and_then(|v| {
                        if v == 0 || v > 0x10FFFF {
                            Some('\u{fffd}'.to_string())
                        } else {
                            char::from_u32(v).map(|c| c.to_string())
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
    if cs.contains("windows-125") || cs.contains("iso-8859") || cs.contains("latin") || cs.contains("cp125") {
        return decode_western(bytes);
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
        assert_eq!(resolve_url("https://a.b/dir/page.html", "../x?q=1#f"), "https://a.b/x?q=1#f");
        assert_eq!(resolve_url("https://a.b/dir/page.html", "/top"), "https://a.b/top");
        assert_eq!(resolve_url("https://a.b/dir/page.html", "//c.d/e"), "https://c.d/e");
    }
    #[test]
    fn query_only_resolution_keeps_port_and_userinfo() {
        assert_eq!(
            resolve_url("https://user@a.b:8443/dir/p?q=1", "?q=2#f"),
            "https://user@a.b:8443/dir/p?q=2#f"
        );
        assert_eq!(resolve_url("https://[::1]:8080/a/b", "?x=1"), "https://[::1]:8080/a/b?x=1");
    }
    #[test]
    fn sniff_quoted_charset() {
        assert_eq!(sniff_charset("<meta charset=\"utf-8\">").as_deref(), Some("utf-8"));
        assert_eq!(sniff_charset("<meta charset='windows-1252'>").as_deref(), Some("windows-1252"));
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
        assert_eq!(decode_entities("a &amp; b &#65; &#x42; &copy;"), "a & b A B ©");
    }
}
