//! Minimal PDF text extraction, written from scratch.
//!
//! Handles the common cases an agent actually meets: uncompressed and
//! FlateDecode content streams, literal strings with escapes, hex strings,
//! TJ arrays with word-gap spacing, and the /Title metadata entry. Encrypted
//! PDFs and scanned-image PDFs yield no text (callers surface that honestly).
//! The only library used is flate2 for zlib inflation — the same inflater
//! ureq's gzip support already links.

use std::io::Read;

pub fn looks_like_pdf(bytes: &[u8], content_type: &str) -> bool {
    content_type.to_ascii_lowercase().contains("application/pdf") || bytes.starts_with(b"%PDF-")
}

use std::collections::HashMap;

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

/// Decode PDF string bytes: UTF-16BE when BOM-prefixed, else latin1
/// (close enough to PDFDocEncoding/WinAnsi for text extraction).
fn decode_pdf_bytes(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let mut out = String::new();
        let mut i = 2;
        while i + 1 < bytes.len() {
            let cp = ((bytes[i] as u32) << 8) | bytes[i + 1] as u32;
            if let Some(c) = char::from_u32(cp) {
                out.push(c);
            }
            i += 2;
        }
        return out;
    }
    latin1(bytes)
}

/// Parse a literal string starting at bytes[start] == '('.
/// Returns (decoded bytes, index just past the closing paren).
fn parse_literal(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out: Vec<u8> = Vec::new();
    let mut depth = 1usize;
    let mut i = start + 1;
    while i < bytes.len() && depth > 0 {
        let b = bytes[i];
        match b {
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                match bytes[i] {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'(' => out.push(b'('),
                    b')' => out.push(b')'),
                    b'\\' => out.push(b'\\'),
                    b'\n' => {} // line continuation
                    b'\r' => {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                            i += 1;
                        }
                    }
                    b'0'..=b'7' => {
                        let mut val: u32 = (bytes[i] - b'0') as u32;
                        let mut digits = 1;
                        while digits < 3 && i + 1 < bytes.len() && (b'0'..=b'7').contains(&bytes[i + 1]) {
                            i += 1;
                            val = val * 8 + (bytes[i] - b'0') as u32;
                            digits += 1;
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    other => out.push(other),
                }
                i += 1;
            }
            b'(' => {
                depth += 1;
                out.push(b);
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth > 0 {
                    out.push(b);
                }
                i += 1;
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    (out, i)
}

/// Parse a hex string starting at bytes[start] == '<' (single '<', not '<<').
fn parse_hex(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out: Vec<u8> = Vec::new();
    let mut nibble: Option<u8> = None;
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'>' {
            i += 1;
            break;
        }
        let v = match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        };
        if let Some(v) = v {
            match nibble {
                None => nibble = Some(v),
                Some(hi) => {
                    out.push((hi << 4) | v);
                    nibble = None;
                }
            }
        }
        i += 1;
    }
    if let Some(hi) = nibble {
        out.push(hi << 4);
    }
    (out, i)
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// All (dict-context, stream-data) pairs in the file.
fn streams(bytes: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let kw = match find_subslice(bytes, b"stream", pos) {
            Some(k) => k,
            None => break,
        };
        // Must be the stream keyword, not "endstream", and followed by EOL.
        let after = kw + 6;
        if kw >= 3 && &bytes[kw - 3..kw] == b"end" {
            pos = after;
            continue;
        }
        let (data_start, ok) = if bytes[after..].starts_with(b"\r\n") {
            (after + 2, true)
        } else if after < bytes.len() && (bytes[after] == b'\n' || bytes[after] == b'\r') {
            (after + 1, true)
        } else {
            (after, false)
        };
        if !ok {
            pos = after;
            continue;
        }
        let end = match find_subslice(bytes, b"endstream", data_start) {
            Some(e) => e,
            None => break,
        };
        // Slice by /Length when the dict declares it: trimming trailing
        // EOL bytes corrupts any stream whose compressed data happens to
        // end in \r or \n (dummy.pdf's content stream does exactly that).
        let dict_from = kw.saturating_sub(4096);
        let dict_ctx = &bytes[dict_from..kw];
        let data_end = match dict_stream_length(&latin1(dict_ctx), bytes) {
            Some(n) if data_start + n <= end => data_start + n,
            _ => end, // unstripped; inflate() retries a trimmed variant
        };
        out.push((dict_ctx.to_vec(), bytes[data_start..data_end].to_vec()));
        pos = end + 9;
    }
    out
}

/// /Length value declared in a stream dict (direct integer or indirect
/// reference resolved against the whole file). When a dict carries
/// several /Length-ish tokens the LAST one nearest the stream wins;
/// /Length1 (font programs) is not a stream length and is skipped.
/// PDF tokenizer: whitespace AND delimiters (<< >> [ ] ( ) / etc.)
/// separate tokens, so glued forms like "<</Length 3 0 R/Filter>>"
/// tokenize correctly. Names keep their leading '/'.
fn pdf_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            '<' | '>' | '[' | ']' | '(' | ')' | '{' | '}' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                out.push(c.to_string());
            }
            '/' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                cur.push('/');
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn dict_stream_length(dict: &str, full: &[u8]) -> Option<usize> {
    let toks = pdf_tokens(dict);
    // Indirect form first: "/Length 3 0 R" must not be misread as a
    // direct length of 3 (dummy.pdf obj 2 is exactly this case).
    for w in toks.windows(4) {
        if w[0] == "/Length" && w[3] == "R" {
            if let (Ok(n), Ok(g)) = (w[1].parse::<u32>(), w[2].parse::<u32>()) {
                return resolve_indirect_length(full, n, g);
            }
        }
    }
    let mut found: Option<usize> = None;
    for w in toks.windows(2) {
        if w[0] == "/Length" {
            if let Ok(n) = w[1].parse::<usize>() {
                found = Some(n);
            }
        }
    }
    found
}

fn resolve_indirect_length(full: &[u8], n: u32, g: u32) -> Option<usize> {
    let pat = format!("\n{} {} obj", n, g);
    let pos = find_subslice(full, pat.as_bytes(), 0)? + pat.len();
    let seg = &full[pos..];
    let mut i = 0usize;
    while i < seg.len() && matches!(seg[i], b' ' | b'\n' | b'\r' | b'\t') {
        i += 1;
    }
    let start = i;
    while i < seg.len() && seg[i].is_ascii_digit() {
        i += 1;
    }
    if start == i {
        return None;
    }
    std::str::from_utf8(&seg[start..i]).ok()?.parse().ok()
}

fn inflate_trimmed(data: &[u8]) -> Option<Vec<u8>> {
    let mut end = data.len();
    while end > 0 && (data[end - 1] == b'\n' || data[end - 1] == b'\r') {
        end -= 1;
    }
    inflate(&data[..end])
}

/// Index of indirect objects: (num, gen) -> byte range of the object
/// body (just after "obj", just before "endobj").
fn objstm_header(dict: &str) -> Option<(usize, usize)> {
    let toks = pdf_tokens(dict);
    let (mut n, mut first) = (None, None);
    for w in toks.windows(2) {
        if w[0] == "/N" {
            n = w[1].parse().ok();
        }
        if w[0] == "/First" {
            first = w[1].parse().ok();
        }
    }
    match (n, first) {
        (Some(n), Some(f)) => Some((n, f)),
        _ => None,
    }
}

/// Object index: (num, gen) -> object body bytes (everything between
/// `obj` and `endobj`). Raw scan first, then /ObjStm expansion: modern
/// producers compress non-stream objects (font dicts, page dicts) into
/// object streams, where the raw `N G obj` scan cannot see them.
fn object_index(bytes: &[u8]) -> HashMap<(u32, u32), Vec<u8>> {
    let mut map: HashMap<(u32, u32), Vec<u8>> = HashMap::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let kw = match find_subslice(bytes, b" obj", pos) {
            Some(k) => k,
            None => break,
        };
        let parsed = {
            let mut i = kw;
            let grab = |i: &mut usize| -> Option<u32> {
                while *i > 0 && matches!(bytes[*i - 1], b' ' | b'\n' | b'\r' | b'\t') {
                    *i -= 1;
                }
                let end = *i;
                while *i > 0 && bytes[*i - 1].is_ascii_digit() {
                    *i -= 1;
                }
                if end == *i {
                    return None;
                }
                std::str::from_utf8(&bytes[*i..end]).ok()?.parse().ok()
            };
            match (grab(&mut i), grab(&mut i)) {
                (Some(g), Some(n)) => Some((n, g)),
                _ => None,
            }
        };
        let (num, gen) = match parsed {
            Some(v) => v,
            None => {
                pos = kw + 4;
                continue;
            }
        };
        let start = kw + 4;
        let end = find_subslice(bytes, b"endobj", start).unwrap_or(bytes.len());
        map.entry((num, gen)).or_insert_with(|| bytes[start..end].to_vec());
        pos = end + 6;
    }
    let raw_bodies: Vec<Vec<u8>> = map.values().cloned().collect();
    for body in &raw_bodies {
        let head = latin1(&body[..body.len().min(1024)]);
        if !head.contains("/ObjStm") {
            continue;
        }
        let Some(decoded) = obj_stream_body(body, bytes) else { continue };
        let Some((n, first)) = objstm_header(&latin1(&body[..body.len().min(2048)])) else { continue };
        if first > decoded.len() {
            continue;
        }
        let header = latin1(&decoded[..first]);
        let nums: Vec<u32> = header.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        for i in 0..n {
            let (Some(&num), Some(&off)) = (nums.get(2 * i), nums.get(2 * i + 1)) else { break };
            let begin = first + off as usize;
            if begin > decoded.len() {
                continue;
            }
            let end = match nums.get(2 * (i + 1) + 1) {
                Some(&no) => (first + no as usize).min(decoded.len()),
                None => decoded.len(),
            };
            if begin < end {
                map.entry((num, 0)).or_insert_with(|| decoded[begin..end].to_vec());
            }
        }
    }
    map
}

/// Decoded stream bytes of one indirect object (Length-aware slicing,
/// FlateDecode inflated with a trimmed retry).

/// Filter names declared in a stream dict, in application order
/// (`/Filter/Name` or `/Filter[/A/B]`, abbreviations included).
fn stream_filters(dict: &str) -> Vec<String> {
    let toks = pdf_tokens(dict);
    let mut out = Vec::new();
    for (i, tok) in toks.iter().enumerate() {
        if tok == "/Filter" || tok == "/F" {
            let mut j = i + 1;
            let in_array = toks.get(j).map(|s| s == "[").unwrap_or(false);
            if in_array {
                j += 1;
            }
            while let Some(name) = toks.get(j) {
                if in_array && name == "]" {
                    break;
                }
                if let Some(short) = name.strip_prefix('/') {
                    out.push(short.to_string());
                }
                j += 1;
                if !in_array {
                    break;
                }
            }
            break;
        }
    }
    out
}

fn a85_decode(data: &[u8]) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(data.len() * 4 / 5 + 8);
    let mut group: Vec<u8> = Vec::with_capacity(5);
    let mut i = 0usize;
    while i < data.len() {
        let c = data[i];
        i += 1;
        if c == b'z' && group.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if c == b'~' {
            // EOD marker ~> (tolerate a lone trailing ~ too)
            break;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        if !(b'!'..=b'u').contains(&c) {
            return None;
        }
        group.push(c);
        if group.len() == 5 {
            let mut v: u64 = 0;
            for &g in &group {
                v = v * 85 + (g - b'!') as u64;
            }
            if v > u32::MAX as u64 {
                return None;
            }
            out.extend_from_slice(&(v as u32).to_be_bytes());
            group.clear();
        }
    }
    if group.len() == 1 {
        return None; // lone char cannot form a group
    }
    if !group.is_empty() {
        let k = group.len();
        while group.len() < 5 {
            group.push(b'u');
        }
        let mut v: u64 = 0;
        for &g in &group {
            v = v * 85 + (g - b'!') as u64;
        }
        if v > u32::MAX as u64 {
            return None;
        }
        out.extend_from_slice(&(v as u32).to_be_bytes()[..k - 1]);
    }
    Some(out)
}

fn rl_decode(data: &[u8]) -> Option<Vec<u8>> {
    const MAX_OUT: usize = 32 * 1024 * 1024;
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < data.len() {
        let len = data[i];
        i += 1;
        if len == 128 {
            break;
        } else if len <= 127 {
            let n = len as usize + 1;
            if i + n > data.len() {
                out.extend_from_slice(&data[i..]);
                break;
            }
            out.extend_from_slice(&data[i..i + n]);
            i += n;
        } else {
            if i >= data.len() {
                break;
            }
            let b = data[i];
            i += 1;
            let n = 257 - len as usize;
            if out.len() + n > MAX_OUT {
                return None;
            }
            out.resize(out.len() + n, b);
        }
        if out.len() > MAX_OUT {
            return None;
        }
    }
    Some(out)
}


/// `/EarlyChange` DecodeParms value (default 1).
fn early_change(dict: &str) -> bool {
    let toks = pdf_tokens(dict);
    for w in toks.windows(2) {
        if w[0] == "/EarlyChange" {
            if let Ok(v) = w[1].parse::<i32>() {
                return v != 0;
            }
        }
    }
    true
}

/// PDF/TIFF LZWDecode: MSB-first codes, ClearCode 256, EOD 257, first
/// free entry 258, code width 9..16. The decoder trails the encoder by
/// one dictionary entry, which is why EarlyChange=1 (the default)
/// bumps the width when the next assignable code reaches
/// (1<<width)-1 rather than (1<<width).
fn lzw_decode(data: &[u8], early: bool) -> Option<Vec<u8>> {
    const MAX_OUT: usize = 64 * 1024 * 1024;
    let mut table: Vec<Vec<u8>> = (0..256).map(|b| vec![b as u8]).collect();
    table.push(Vec::new()); // 256 = ClearCode
    table.push(Vec::new()); // 257 = EOD
    let mut width: u32 = 9;
    let mut prev: Option<Vec<u8>> = None;
    let mut out: Vec<u8> = Vec::new();
    let mut acc: u64 = 0;
    let mut acc_bits: u32 = 0;
    let mut idx = 0usize;
    'outer: loop {
        while acc_bits < width {
            if idx >= data.len() {
                break 'outer;
            }
            acc = (acc << 8) | u64::from(data[idx]);
            idx += 1;
            acc_bits += 8;
        }
        let shift = acc_bits - width;
        let code = ((acc >> shift) & ((1u64 << width) - 1)) as usize;
        acc_bits -= width;
        acc &= if acc_bits == 0 { 0 } else { (1u64 << acc_bits) - 1 };
        if code == 256 {
            table.truncate(258);
            width = 9;
            prev = None;
            continue;
        }
        if code == 257 {
            break;
        }
        let entry: Vec<u8> = if code < table.len() {
            table[code].clone()
        } else if code == table.len() {
            // KwKwK: code not yet in the table
            let p = prev.as_ref()?;
            let mut e = p.clone();
            e.push(p[0]);
            e
        } else {
            return None;
        };
        if entry.is_empty() || out.len() + entry.len() > MAX_OUT {
            return None;
        }
        out.extend_from_slice(&entry);
        if let Some(pr) = &prev {
            if table.len() < 65536 {
                let mut ne = pr.clone();
                ne.push(entry[0]);
                table.push(ne);
                let bump_at = (1usize << width) - usize::from(early);
                if table.len() >= bump_at && width < 16 {
                    width += 1;
                }
            }
        }
        prev = Some(entry);
    }
    Some(out)
}

/// Decode a stream's data through its declared filter chain.
/// Unknown filters (DCT, JBIG2, …) fail honestly with None.
fn decode_stream_data(raw: &[u8], dict: &str) -> Option<Vec<u8>> {
    let mut cur: Vec<u8> = raw.to_vec();
    for f in stream_filters(dict) {
        cur = match f.as_str() {
            "FlateDecode" | "Fl" => inflate(&cur).or_else(|| inflate_trimmed(&cur))?,
            "ASCII85Decode" | "A85" => a85_decode(&cur)?,
            "RunLengthDecode" | "RL" => rl_decode(&cur)?,
            "LZWDecode" | "LZW" => lzw_decode(&cur, early_change(dict))?,
            _ => return None,
        };
    }
    Some(cur)
}

fn obj_stream_body(seg: &[u8], full: &[u8]) -> Option<Vec<u8>> {
    let kw = find_subslice(seg, b"stream", 0)?;
    if kw >= 3 && &seg[kw - 3..kw] == b"end" {
        return None;
    }
    let after = kw + 6;
    let ds = if seg[after..].starts_with(b"\r\n") {
        after + 2
    } else if matches!(seg.get(after), Some(b'\n') | Some(b'\r')) {
        after + 1
    } else {
        return None;
    };
    let end = find_subslice(seg, b"endstream", ds)?;
    let dict = latin1(&seg[..kw]);
    let data_end = match dict_stream_length(&dict, full) {
        Some(n) if ds + n <= end => ds + n,
        _ => end,
    };
    let raw = &seg[ds..data_end];
    decode_stream_data(raw, &dict)
}

#[derive(Debug, Clone)]
struct CMap {
    code_len: usize,
    map: HashMap<Vec<u8>, String>,
}

fn hex_bytes(h: &str) -> Vec<u8> {
    let digs: Vec<u8> = h.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < digs.len() {
        out.push(u16::from_str_radix(std::str::from_utf8(&digs[i..i + 2]).unwrap_or("0"), 16).unwrap_or(0) as u8);
        i += 2;
    }
    if i < digs.len() {
        out.push((digs[i] as char).to_digit(16).unwrap_or(0) as u8 * 16);
    }
    out
}

fn utf16be_of(h: &str) -> String {
    let bs = hex_bytes(h);
    let units: Vec<u16> = bs
        .chunks(2)
        .map(|c| if c.len() == 2 { ((c[0] as u16) << 8) | c[1] as u16 } else { (c[0] as u16) << 8 })
        .collect();
    String::from_utf16_lossy(&units)
}

fn hex_tokens(s: &str) -> Vec<String> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'<' && i + 1 < b.len() && b[i + 1] != b'<' {
            let mut j = i + 1;
            let mut hex = String::new();
            while j < b.len() && b[j] != b'>' {
                if (b[j] as char).is_ascii_hexdigit() {
                    hex.push(b[j] as char);
                }
                j += 1;
            }
            if j < b.len() && !hex.is_empty() {
                out.push(hex);
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    out
}

fn cmap_sections<'a>(text: &'a str, begin: &str, end: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = text[pos..].find(begin) {
        let s = pos + rel + begin.len();
        match text[s..].find(end) {
            Some(e) => {
                out.push(&text[s..s + e]);
                pos = s + e + end.len();
            }
            None => break,
        }
    }
    out
}

fn be_int(bs: &[u8]) -> u64 {
    bs.iter().fold(0u64, |a, &x| (a << 8) | x as u64)
}

fn inc_code(code: &[u8], k: usize) -> Option<Vec<u8>> {
    let mut out = code.to_vec();
    let mut carry = k;
    for i in (0..out.len()).rev() {
        let v = out[i] as usize + carry;
        out[i] = (v & 0xFF) as u8;
        carry = v >> 8;
        if carry == 0 {
            break;
        }
    }
    if carry > 0 {
        None
    } else {
        Some(out)
    }
}

const MAX_CMAP_ENTRIES: usize = 262_144;

fn parse_cmap(text: &str) -> Option<CMap> {
    let mut map: HashMap<Vec<u8>, String> = HashMap::new();
    let mut code_len = 1usize;
    if let Some(sec) = cmap_sections(text, "begincodespacerange", "endcodespacerange").first() {
        if let Some(first) = hex_tokens(sec).first() {
            code_len = (first.len() / 2).max(1);
        }
    }
    for sec in cmap_sections(text, "beginbfchar", "endbfchar") {
        let toks = hex_tokens(sec);
        let mut it = toks.iter();
        while let (Some(code), Some(dst)) = (it.next(), it.next()) {
            if map.len() >= MAX_CMAP_ENTRIES {
                break;
            }
            map.insert(hex_bytes(code), utf16be_of(dst));
        }
    }
    for sec in cmap_sections(text, "beginbfrange", "endbfrange") {
        for line in sec.lines() {
            let toks = hex_tokens(line);
            if toks.len() < 3 {
                continue;
            }
            let lo = hex_bytes(&toks[0]);
            let hi = hex_bytes(&toks[1]);
            if line.contains('[') {
                for (k, dst) in toks[2..].iter().enumerate() {
                    if map.len() >= MAX_CMAP_ENTRIES {
                        break;
                    }
                    if let Some(code) = inc_code(&lo, k) {
                        map.insert(code, utf16be_of(dst));
                    }
                }
            } else {
                let lo_n = be_int(&lo);
                let hi_n = be_int(&hi).min(lo_n.saturating_add(65535));
                let base_units: Vec<u16> = utf16be_of(&toks[2]).encode_utf16().collect();
                if let Some(&last0) = base_units.last() {
                    let mut n = lo_n;
                    while n <= hi_n && map.len() < MAX_CMAP_ENTRIES {
                        let off = (n - lo_n) as u16;
                        let mut u = base_units.clone();
                        if let Some(l) = u.last_mut() {
                            *l = last0.wrapping_add(off);
                        }
                        if let Some(code) = inc_code(&lo, off as usize) {
                            map.insert(code, String::from_utf16_lossy(&u));
                        }
                        n += 1;
                    }
                }
            }
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(CMap { code_len, map })
    }
}

fn ref_after(seg: &str, key: &str) -> Option<(u32, u32)> {
    let pos = seg.find(key)? + key.len();
    let toks = pdf_tokens(&seg[pos..]);
    if toks.len() >= 3 && toks[2] == "R" {
        Some((toks[0].parse().ok()?, toks[1].parse().ok()?))
    } else {
        None
    }
}

/// Resource name -> ToUnicode CMap, for every font that declares one.
/// Covers both referenced font objects (/F1 9 0 R) and inline font
/// dicts (/F1 << ... /ToUnicode 8 0 R >>).
fn font_cmaps(bytes: &[u8], objs: &HashMap<(u32, u32), Vec<u8>>) -> HashMap<String, CMap> {
    let mut cmap_by_obj: HashMap<(u32, u32), CMap> = HashMap::new();
    let mut font_to_cmap: HashMap<(u32, u32), CMap> = HashMap::new();
    for (&key, body) in objs.iter() {
        let seg = latin1(body);
        if let Some(tk) = ref_after(&seg, "/ToUnicode") {
            if let Some(cbytes) = objs.get(&tk).and_then(|b| obj_stream_body(b, bytes)) {
                if let Some(cm) = parse_cmap(&latin1(&cbytes)) {
                    cmap_by_obj.insert(tk, cm.clone());
                    font_to_cmap.insert(key, cm);
                }
            }
        }
    }
    let mut out: HashMap<String, CMap> = HashMap::new();
    if cmap_by_obj.is_empty() {
        return out;
    }
    for body in objs.values() {
        let seg = latin1(body);
        let b = seg.as_bytes();
        let mut i = 0usize;
        while i < b.len() {
            if b[i] == b'/' {
                let ns = i + 1;
                let mut j = ns;
                while j < b.len() && !matches!(b[j], b' ' | b'\t' | b'\n' | b'\r' | 0x0C | 0x00 | b'/' | b'<' | b'>' | b'[' | b']' | b'(' | b')' | b'{' | b'}' | b'%') {
                    j += 1;
                }
                if j > ns {
                    let name = &seg[ns..j];
                    let toks = pdf_tokens(&seg[j..]);
                    if toks.len() >= 3 && toks[2] == "R" {
                        if let (Ok(n), Ok(g)) = (toks[0].parse::<u32>(), toks[1].parse::<u32>()) {
                            if let Some(cm) = font_to_cmap.get(&(n, g)) {
                                out.entry(name.to_string()).or_insert_with(|| cm.clone());
                            }
                        }
                    }
                }
                i = if j > i { j } else { i + 1 };
            } else {
                i += 1;
            }
        }
        // inline font dicts: /Name << ... /ToUnicode N G R ... >>
        let mut pos = 0usize;
        while let Some(rel) = seg[pos..].find("<<") {
            let dstart = pos + rel;
            let before = seg[..dstart].trim_end();
            if let Some(slash) = before.rfind('/') {
                let name = &before[slash + 1..];
                if !name.is_empty() && !name.contains(|c: char| c.is_whitespace()) {
                    let wend = (dstart + 4096).min(seg.len());
                    if let Some(tk) = ref_after(&seg[dstart..wend], "/ToUnicode") {
                        if let Some(cm) = cmap_by_obj.get(&tk) {
                            out.entry(name.to_string()).or_insert_with(|| cm.clone());
                        }
                    }
                }
            }
            pos = dstart + 2;
        }
    }
    out
}

/// Decode shown bytes through a ToUnicode CMap when the current font
/// has one (CID-keyed fonts: Word-style PDFs); otherwise latin1.
fn decode_mapped(data: &[u8], cmap: Option<&CMap>) -> String {
    match cmap {
        None => decode_pdf_bytes(data),
        Some(cm) => {
            let mut out = String::new();
            let mut i = 0usize;
            while i < data.len() {
                let end = (i + cm.code_len).min(data.len());
                let code = &data[i..end];
                if let Some(s) = cm.map.get(code) {
                    out.push_str(s);
                } else {
                    out.push_str(&decode_pdf_bytes(code));
                }
                i = end;
            }
            out
        }
    }
}

const MAX_INFLATED: usize = 16 * 1024 * 1024;

fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    let mut dec = flate2::read::ZlibDecoder::new(data);
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match dec.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() > MAX_INFLATED {
                    return Some(out);
                }
            }
            Err(_) => return None,
        }
    }
    Some(out)
}

enum Tok {
    Str(Vec<u8>),
    Num(f64),
}

/// Extract showing text from one content stream (latin1 view of its bytes).
fn text_from_content(content: &[u8], out: &mut String, fonts: &HashMap<String, CMap>) {
    let bytes = content;
    let mut i = 0usize;
    let mut pending_str: Option<Vec<u8>> = None;
    let mut pending_arr: Option<Vec<Tok>> = None;
    let mut pending_name: Option<String> = None;
    let mut cur_cmap: Option<&CMap> = None;
    let mut nums: Vec<f64> = Vec::new();
    let newline = |out: &mut String| {
        if !out.ends_with('\n') {
            out.push('\n');
        }
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'(' {
            let (data, next) = parse_literal(bytes, i);
            pending_str = Some(data);
            i = next;
        } else if b == b'<' && i + 1 < bytes.len() && bytes[i + 1] != b'<' {
            let (data, next) = parse_hex(bytes, i);
            pending_str = Some(data);
            i = next;
        } else if b == b'[' {
            // TJ array: strings and numbers until ']'
            let mut items: Vec<Tok> = Vec::new();
            i += 1;
            while i < bytes.len() && bytes[i] != b']' {
                match bytes[i] {
                    b'(' => {
                        let (data, next) = parse_literal(bytes, i);
                        items.push(Tok::Str(data));
                        i = next;
                    }
                    b'<' if i + 1 < bytes.len() && bytes[i + 1] != b'<' => {
                        let (data, next) = parse_hex(bytes, i);
                        items.push(Tok::Str(data));
                        i = next;
                    }
                    b'-' | b'0'..=b'9' | b'+' | b'.' => {
                        let start = i;
                        while i < bytes.len() && matches!(bytes[i], b'-' | b'+' | b'.' | b'0'..=b'9') {
                            i += 1;
                        }
                        if let Ok(v) = latin1(&bytes[start..i]).trim().parse::<f64>() {
                            items.push(Tok::Num(v));
                        }
                    }
                    _ => i += 1,
                }
            }
            i += 1; // ']'
            pending_arr = Some(items);
        } else if b == b'/' {
            let mut j = i + 1;
            while j < bytes.len() && !matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r' | 0x0C | 0x00 | b'/' | b'<' | b'>' | b'[' | b']' | b'(' | b')' | b'{' | b'}' | b'%') {
                j += 1;
            }
            pending_name = Some(latin1(&bytes[i + 1..j]));
            i = j;
        } else if b == b'\'' || b == b'"' {
            // ' and " operators: move to next line and show pending string
            newline(out);
            if let Some(data) = pending_str.take() {
                out.push_str(&decode_mapped(&data, cur_cmap));
            }
            i += 1;
        } else if b.is_ascii_alphabetic() || b == b'*' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'*') {
                i += 1;
            }
            let op = latin1(&bytes[start..i]);
            match op.as_str() {
                "Tj" => {
                    if let Some(data) = pending_str.take() {
                        out.push_str(&decode_mapped(&data, cur_cmap));
                    }
                }
                "TJ" => {
                    if let Some(items) = pending_arr.take() {
                        for it in items {
                            match it {
                                Tok::Str(data) => out.push_str(&decode_mapped(&data, cur_cmap)),
                                Tok::Num(v) if v <= -200.0 => out.push(' '),
                                _ => {}
                            }
                        }
                    }
                }
                "Td" | "TD" => {
                    if nums.last().map(|ty| ty.abs() > 0.01).unwrap_or(false) {
                        newline(out);
                    }
                }
                "Tf" => {
                    cur_cmap = pending_name.as_ref().and_then(|n| fonts.get(n));
                }
                "T*" | "ET" | "Tm" => newline(out),
                _ => {}
            }
            pending_str = None;
            pending_arr = None;
            pending_name = None;
            nums.clear();
        } else if b == b'-' || b == b'+' || b == b'.' || b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && matches!(bytes[i], b'-' | b'+' | b'.' | b'0'..=b'9') {
                i += 1;
            }
            if let Ok(v) = latin1(&bytes[start..i]).trim().parse::<f64>() {
                nums.push(v);
            }
        } else {
            i += 1;
        }
    }
}

pub fn pdf_title(bytes: &[u8]) -> String {
    // Byte-wise search: latin1-string indices do not map to byte offsets
    // (chars >= 0x80 are 2 bytes in UTF-8), which previously panicked.
    if let Some(i) = find_subslice(bytes, b"/Title", 0) {
        let rest = &bytes[i + 6..];
        let trimmed: Vec<u8> = rest.iter().copied().skip_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')).collect();
        if trimmed.first() == Some(&b'(') {
            let (data, _) = parse_literal(&trimmed, 0);
            let t = decode_pdf_bytes(&data).trim().to_string();
            if !t.is_empty() {
                return t;
            }
        } else if trimmed.first() == Some(&b'<') && trimmed.get(1) != Some(&b'<') {
            let (data, _) = parse_hex(&trimmed, 0);
            let t = decode_pdf_bytes(&data).trim().to_string();
            if !t.is_empty() {
                return t;
            }
        }
    }
    String::new()
}

/// Extract (title, text) from a whole PDF byte slice.
pub fn extract_pdf(bytes: &[u8]) -> (String, String) {
    let title = pdf_title(bytes);
    let objs = object_index(bytes);
    let fonts = font_cmaps(bytes, &objs);
    let mut out = String::new();
    let mut candidates = 0usize;
    for (dict, data) in streams(bytes) {
        // Only real stream dicts: the dict belonging to this stream
        // (after the previous endobj) must declare <<.../Length...>>.
        // This keeps binary garbage that merely contains the word
        // "stream" out of the candidate budget.
        let dict_l1 = latin1(&dict);
        let obj_start = dict_l1.rfind("endobj").map(|p| p + 6).unwrap_or(0);
        let mydict = &dict_l1[obj_start..];
        if !mydict.contains("<<") || !mydict.contains("Length") {
            continue;
        }
        let content: Vec<u8> = decode_stream_data(&data, mydict).unwrap_or_default();
        if content.is_empty() || !latin1(&content).contains("BT") {
            continue;
        }
        candidates += 1;
        if candidates > 400 || out.chars().count() > 2_000_000 {
            break;
        }
        text_from_content(&content, &mut out, &fonts);
        out.push('\n');
    }
    // Collapse 3+ blank lines to 2 (token hygiene) and drop C0 control
    // chars: custom font encodings park ligatures etc. there, and the
    // raw bytes are pure token noise to a reader.
    let mut cleaned = String::with_capacity(out.len());
    let mut run = 0usize;
    for line in out.lines() {
        let f: String = line.chars().filter(|&c| c == '\t' || !c.is_control()).collect();
        if f.trim().is_empty() {
            run += 1;
            if run <= 2 {
                cleaned.push('\n');
            }
        } else {
            run = 0;
            cleaned.push_str(&f);
            cleaned.push('\n');
        }
    }
    (title, cleaned.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn sample_pdf(stream: &[u8], flate: bool) -> Vec<u8> {
        let data: Vec<u8> = if flate {
            let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(stream).unwrap();
            enc.finish().unwrap()
        } else {
            stream.to_vec()
        };
        let filter = if flate { "/Filter /FlateDecode " } else { "" };
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        pdf.extend_from_slice(format!("3 0 obj <<{} /Length {}>> stream\n", filter, data.len()).as_bytes());
        pdf.extend_from_slice(&data);
        pdf.extend_from_slice(b"\nendstream endobj\n");
        pdf.extend_from_slice(b"trailer << /Title (My Doc Title) >>\n%%EOF");
        pdf
    }

    #[test]
    fn extracts_plain_stream_text() {
        let pdf = sample_pdf(b"BT /F1 24 Tf 100 700 Td (Hello PDF World) Tj ET", false);
        let (title, text) = extract_pdf(&pdf);
        assert_eq!(title, "My Doc Title");
        assert!(text.contains("Hello PDF World"), "text={}", text);
    }

    #[test]
    fn extracts_flate_stream_text() {
        let pdf = sample_pdf(b"BT (Compressed Text Here) Tj ET", true);
        let (_, text) = extract_pdf(&pdf);
        assert!(text.contains("Compressed Text Here"), "text={}", text);
    }

    #[test]
    fn tj_array_word_gaps_and_escapes() {
        let pdf = sample_pdf(br"BT [(Hel) -300 (lo) 40 (Wor) -260 (ld)] TJ (a \(b\) c) Tj ET", false);
        let (_, text) = extract_pdf(&pdf);
        assert!(text.contains("Hel loWor ld"), "text={}", text);
        assert!(text.contains("a (b) c"), "text={}", text);
    }
}

#[cfg(test)]
mod tests2 {
    use super::*;
    use std::io::Write;

    fn zlib_of(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn cid_tounicode_text_extracted() {
        let cmap = "/CIDInit/ProcSet findresource begin 12 dict begin begincmap 1 begincodespacerange <00> <FF> endcodespacerange 2 beginbfchar <01> <0048> <02> <0069> endbfchar endcmap CMapName currentdict /CMap defineresource pop end end";
        let cmap_z = zlib_of(cmap.as_bytes());
        let content = b"BT /F1 24 Tf <01> Tj <02> Tj ( World) Tj ET";
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        pdf.extend_from_slice(format!("2 0 obj\n<</Length {}>>\nstream\n", content.len()).as_bytes());
        pdf.extend_from_slice(content);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        pdf.extend_from_slice(b"3 0 obj\n<</Type/Font/Subtype/TrueType/ToUnicode 4 0 R/Resources << /Font << /F1 3 0 R >> >> >>\nendobj\n");
        pdf.extend_from_slice(format!("4 0 obj\n<</Length {}/Filter/FlateDecode>>\nstream\n", cmap_z.len()).as_bytes());
        pdf.extend_from_slice(&cmap_z);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let (_, text) = extract_pdf(&pdf);
        assert!(text.contains("Hi"), "text={:?}", text);
        assert!(text.contains("World"), "text={:?}", text);
    }

    #[test]
    fn flate_stream_ending_in_newline_byte() {
        // Regression: trimming a trailing \\n corruption the compressed
        // data itself was real (dummy.pdf obj 2 ends in 0x0A). /Length
        // slicing must win.
        let mut comp: Vec<u8> = Vec::new();
        for n in 0..4000 {
            let content = format!("BT (HelloPadded{}) Tj ET", n);
            let c = zlib_of(content.as_bytes());
            if *c.last().unwrap() == b'\n' {
                comp = c;
                break;
            }
        }
        assert!(!comp.is_empty(), "no compressed variant ends in \\n");
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n2 0 obj\n");
        pdf.extend_from_slice(format!("<</Length {}/Filter/FlateDecode>>\nstream\n", comp.len()).as_bytes());
        pdf.extend_from_slice(&comp);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let (_, text) = extract_pdf(&pdf);
        assert!(text.contains("HelloPadded"), "text={:?}", text);
    }
}


#[cfg(test)]
mod tests3 {
    use super::*;
    #[test]
    fn cmap_total_entries_capped() {
        let mut text = String::from("begincmap\n1 begincodespacerange\n<000000> <FFFFFF>\nendcodespacerange\n400 beginbfrange\n");
        for i in 0..400u32 {
            let lo = i * 2000;
            text.push_str(&format!("<{:06X}> <{:06X}> <0000>\n", lo, lo + 1999));
        }
        text.push_str("endbfrange\nendcmap\n");
        let cm = parse_cmap(&text).expect("cmap");
        assert_eq!(cm.map.len(), MAX_CMAP_ENTRIES);
    }
}

#[cfg(test)]
mod tests4 {
    use super::*;
    fn wrap_pdf(filter_decl: &str, stream_data: &[u8]) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        pdf.extend_from_slice(b"1 0 obj\n<</Type/Page/Resources<</Font<</F1 2 0 R>>>>>>\nendobj\n");
        pdf.extend_from_slice(b"2 0 obj\n<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>\nendobj\n");
        pdf.extend_from_slice(format!("3 0 obj\n<<{} /Length {}>>\nstream\n", filter_decl, stream_data.len()).as_bytes());
        pdf.extend_from_slice(stream_data);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF");
        pdf
    }
    #[test]
    fn ascii85_content_extracted() {
        let content = b"BT /F1 24 Tf (AsciiWorks) Tj ET";
        // ascii85-encode with python-equivalent manual encoding via base85 of the day:
        let mut enc: Vec<u8> = Vec::new();
        for chunk in content.chunks(4) {
            if chunk.len() == 4 {
                if chunk == [0, 0, 0, 0] {
                    enc.push(b'z');
                    continue;
                }
                let mut v = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as u64;
                let mut digits = [0u8; 5];
                for i in (0..5).rev() {
                    digits[i] = b'!' + (v % 85) as u8;
                    v /= 85;
                }
                enc.extend_from_slice(&digits);
            } else {
                let mut padded = [0u8; 4];
                padded[..chunk.len()].copy_from_slice(chunk);
                let mut v = u32::from_be_bytes(padded) as u64;
                let mut digits = [0u8; 5];
                for i in (0..5).rev() {
                    digits[i] = b'!' + (v % 85) as u8;
                    v /= 85;
                }
                enc.extend_from_slice(&digits[..chunk.len() + 1]);
            }
        }
        enc.extend_from_slice(b"~>");
        let pdf = wrap_pdf("/Filter/ASCII85Decode", &enc);
        let (_t, text) = extract_pdf(&pdf);
        assert!(text.contains("AsciiWorks"), "text={:?}", text);
    }
    #[test]
    fn runlength_content_extracted() {
        let content = b"BT /F1 24 Tf (RunLenWorks) Tj ET";
        let mut enc: Vec<u8> = Vec::new();
        enc.push((content.len() - 1) as u8);
        enc.extend_from_slice(content);
        enc.push(128);
        let pdf = wrap_pdf("/Filter/RunLengthDecode", &enc);
        let (_t, text) = extract_pdf(&pdf);
        assert!(text.contains("RunLenWorks"), "text={:?}", text);
    }
    #[test]
    fn font_dict_inside_objstm() {
        use std::io::Write as _;
        // Font object (obj 5) lives ONLY inside an ObjStm (obj 4);
        // the raw scan cannot see it — ObjStm expansion must find it.
        let font_body = b"<</Type/Font/Subtype/TrueType/BaseFont/X/FirstChar 0/LastChar 3/ToUnicode 2 0 R>>";
        let mut plain: Vec<u8> = format!("5 {} ", 0).into_bytes();
        let first = plain.len();
        plain.extend_from_slice(font_body);
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(&plain).unwrap();
        let comp = e.finish().unwrap();
        // CMap stream (obj 2, raw)
        let mut ce = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        ce.write_all(b"begincmap 2 beginbfchar <01> <0048> <02> <0069> endbfchar endcmap").unwrap();
        let cmap_z = ce.finish().unwrap();
        // Content stream (obj 3, raw)
        let mut ke = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        ke.write_all(b"BT /F1 24 Tf <01> Tj <02> Tj ET").unwrap();
        let content_z = ke.finish().unwrap();
        let mut pdf: Vec<u8> = b"%PDF-1.5\n".to_vec();
        pdf.extend_from_slice(format!("4 0 obj\n<</Type/ObjStm/N 1/First {}/Length {}/Filter/FlateDecode>>\nstream\n", first, comp.len()).as_bytes());
        pdf.extend_from_slice(&comp);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        pdf.extend_from_slice(format!("2 0 obj\n<</Length {}/Filter/FlateDecode>>\nstream\n", cmap_z.len()).as_bytes());
        pdf.extend_from_slice(&cmap_z);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        pdf.extend_from_slice(format!("3 0 obj\n<</Length {}/Filter/FlateDecode/Resources<</Font<</F1 5 0 R>>>>>>\nstream\n", content_z.len()).as_bytes());
        pdf.extend_from_slice(&content_z);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF");
        let (_t, text) = extract_pdf(&pdf);
        assert!(text.contains("Hi"), "ObjStm font text missing: {:?}", text);
    }
    #[test]
    fn flate_then_ascii85_chain() {
        use std::io::Write as _;
        let content = b"BT /F1 24 Tf (ChainWorks) Tj ET";
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(content).unwrap();
        let zipped = e.finish().unwrap();
        let mut enc: Vec<u8> = Vec::new();
        for chunk in zipped.chunks(4) {
            let mut padded = [0u8; 4];
            padded[..chunk.len()].copy_from_slice(chunk);
            let mut v = u32::from_be_bytes(padded) as u64;
            let mut digits = [0u8; 5];
            for i in (0..5).rev() {
                digits[i] = b'!' + (v % 85) as u8;
                v /= 85;
            }
            if chunk.len() == 4 { enc.extend_from_slice(&digits); } else { enc.extend_from_slice(&digits[..chunk.len() + 1]); }
        }
        enc.extend_from_slice(b"~>");
        let pdf = wrap_pdf("/Filter[/ASCII85Decode/FlateDecode]", &enc);
        let (_t, text) = extract_pdf(&pdf);
        assert!(text.contains("ChainWorks"), "text={:?}", text);
    }

    #[test]
    fn lzw_content_extracted() {
        // Ground truth: strip bytes produced by libtiff (via PIL) LZW
        // encoder over a content-stream payload — independent of this
        // decoder. 854 encoded bytes -> 3635 payload bytes, exercising
        // the 9->10->11 bit-width bumps.
        const STRIP: &[u8] = &[128,16,138,130,1,121,24,98,32,25,13,4,5,67,48,128,80,76,61,29,202,230,243,145,172,230,77,48,197,76,167,33,76,44,212,32,34,192,200,38,195,129,160,194,32,33,25,78,146,114,57,132,218,109,147,145,12,166,201,88,128,217,17,16,68,226,167,49,1,196,234,105,49,154,196,6,35,145,188,238,110,16,25,141,231,129,0,192,98,50,25,141,6,163,97,184,224,114,32,61,25,104,146,115,193,228,216,101,54,136,36,114,89,60,166,107,45,151,204,102,115,89,185,222,115,20,139,79,103,244,26,29,22,143,73,165,211,105,245,26,157,86,175,89,173,136,43,181,251,13,142,77,40,149,75,37,211,1,4,202,105,39,182,219,231,119,42,5,10,137,70,164,82,169,148,234,133,74,169,86,172,86,142,85,202,245,130,197,36,195,217,177,86,156,109,175,33,56,157,92,103,217,91,174,98,241,155,189,231,175,218,28,14,15,77,134,178,226,68,22,140,102,58,217,176,184,79,54,119,76,189,223,53,122,206,223,116,24,13,30,11,75,133,212,112,108,248,187,86,62,109,200,201,242,242,215,108,205,231,57,124,207,223,244,90,76,38,158,201,136,237,235,56,218,251,118,199,149,115,241,237,185,254,125,215,79,214,235,61,174,3,224,213,184,173,115,190,250,185,44,163,152,242,54,238,131,208,221,186,143,99,126,236,192,110,27,184,214,187,204,139,237,5,63,46,115,204,220,186,79,83,122,235,189,205,75,132,226,59,174,60,16,240,191,13,172,60,220,58,47,75,120,234,183,206,195,222,213,66,207,148,13,13,65,47,20,92,242,198,16,123,253,17,192,48,164,113,20,67,17,83,36,217,69,174,108,129,7,63,177,20,105,18,64,82,60,46,249,192,242,91,238,218,73,208,107,249,16,198,112,148,109,19,62,48,44,50,240,73,146,228,24,253,196,17,148,35,0,66,113,188,79,43,199,115,68,183,5,191,80,252,99,8,63,241,172,74,237,64,145,75,233,45,67,145,252,189,54,207,146,36,227,50,80,50,77,7,13,199,210,236,217,61,200,114,156,139,57,76,180,20,179,72,73,179,92,245,33,74,83,20,255,10,201,18,196,121,22,77,83,204,131,40,204,51,132,199,64,71,51,52,149,78,85,49,124,161,48,77,243,244,171,57,199,83,60,87,52,207,21,180,191,55,79,178,164,141,94,86,84,124,123,78,213,85,189,137,69,85,245,36,233,95,80,148,141,61,85,215,22,45,47,70,86,52,213,79,96,67,178,125,135,68,210,212,93,97,82,206,181,252,239,112,208,244,165,67,87,84,114,181,123,89,217,117,173,197,68,82,181,21,119,76,209,212,221,235,96,222,247,117,91,93,88,247,229,77,59,80,180,149,63,86,87,54,53,49,70,224,247,86,19,107,217,215,37,245,130,226,23,77,171,102,88,87,197,223,130,97,246,237,251,111,221,116,53,39,80,96,120,117,185,116,90,149,166,1,118,229,24,109,183,115,218,119,165,81,151,228,248,101,181,115,90,87,157,149,155,221,153,205,179,104,94,54,69,189,132,90,214,109,199,124,222,23,222,51,150,223,250,14,23,161,220,182,141,229,100,223,218,6,77,169,217,250,174,139,131,99,89,118,165,108,107,184,190,67,150,102,215,6,183,178,98,218,110,49,145,98,56,221,237,152,103,90,38,157,184,108,58,142,215,138,233,153,6,87,154,231,251,86,21,182,111,185,86,105,159,107,60,22,41,165,227,252,54,123,172,100,152,158,149,143,101,57,159,31,163,226,90,78,59,129,102,89,230,175,204,110,89,198,185,182,239,220,63,33,164,99,152,14,99,157,234,218,54,71,212,110,122,22,203,183,108,252,7,19,146,240,123,231,27,203,115,253,127,51,212,238,154,164,196,128,128];
        let pdf = wrap_pdf("/Filter/LZWDecode", STRIP);
        let (_t, text) = extract_pdf(&pdf);
        assert!(text.contains("LzwWorksMarker"), "text={:?}", text);
    }

    #[test]
    fn lzw_earlychange0_content() {
        const STRIP0: &[u8] = &[128,16,138,130,1,121,24,98,32,25,13,4,5,67,48,128,80,69,48,156,141,135,146,209,148,228,111,43,155,206,70,179,152,166,22,106,16,17,96,101,67,65,148,64,113,58,154,76,102,177,1,138,46,119,55,8,12,198,243,192,128,212,117,54,156,14,98,3,121,218,44,32,58,73,68,6,195,9,232,242,32,50,27,204,226,232,93,10,81,42,150,75,141,243,9,148,210,109,56,157,79,39,199,42,5,10,137,70,164,82,169,146,73,53,62,87,45,151,204,102,115,89,188,230,119,61,159,208,100,213,250,61,38,151,77,178,202,108,245,42,165,174,175,110,173,92,107,212,91,173,138,241,39,189,84,109,53,91,101,98,223,91,174,220,240,150,27,189,147,17,80,180,84,237,85,107,109,102,225,92,185,80,242,119,107,29,59,19,153,190,231,49,216,29,6,14,193,164,195,217,177,89,172,101,255,61,144,208,221,50,154,91,206,98,249,155,198,224,51,249,29,22,191,13,150,217,106,56,27,108,126,11,37,198,202,233,183,216,187,246,119,155,173,231,225,122,59,219,223,83,85,194,220,107,187,91,204,191,119,105,213,213,240,247,58,62,63,75,205,169,224,237,249,220,95,30,199,79,191,218,245,181,156,77,214,195,145,247,119,159,23,93,252,123,29,183,149,179,124,28,199,237,235,116,30,71,37,248,122,30,7,205,253,123,93,200,33,203,126,158,167,137,187,125,157,55,157,223,124,157,135,210,28,127,225,232,38,25,120,93,152,145,238,133,223,151,166,41,136,223,232,177,202,139,161,40,138,20,129,160,248,6,10,134,162,168,202,22,141,33,24,134,4,131,97,215,190,24,139,225,56,22,14,128,33,248,10,11,134,227,248,30,65,136,32,56,49,245,137,100,120,214,67,149,226,185,2,16,149,101,8,249,134,64,64];
        let pdf = wrap_pdf("/Filter/LZWDecode/DecodeParms<</EarlyChange 0>>", STRIP0);
        let (_t, text) = extract_pdf(&pdf);
        assert!(text.contains("EarlyZeroWorks"), "text={:?}", text);
    }
}
