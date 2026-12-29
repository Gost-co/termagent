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
fn object_index(bytes: &[u8]) -> HashMap<(u32, u32), (usize, usize)> {
    let mut map: HashMap<(u32, u32), (usize, usize)> = HashMap::new();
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
        map.entry((num, gen)).or_insert((start, end));
        pos = end + 6;
    }
    map
}

/// Decoded stream bytes of one indirect object (Length-aware slicing,
/// FlateDecode inflated with a trimmed retry).
fn obj_stream(bytes: &[u8], range: (usize, usize)) -> Option<Vec<u8>> {
    let (s, e) = range;
    if s > e || e > bytes.len() {
        return None;
    }
    let seg = &bytes[s..e];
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
    let data_end = match dict_stream_length(&dict, bytes) {
        Some(n) if ds + n <= end => ds + n,
        _ => end,
    };
    let raw = &seg[ds..data_end];
    if dict.contains("/FlateDecode") {
        inflate(raw).or_else(|| inflate_trimmed(raw))
    } else {
        Some(raw.to_vec())
    }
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
fn font_cmaps(bytes: &[u8], objs: &HashMap<(u32, u32), (usize, usize)>) -> HashMap<String, CMap> {
    let mut cmap_by_obj: HashMap<(u32, u32), CMap> = HashMap::new();
    let mut font_to_cmap: HashMap<(u32, u32), CMap> = HashMap::new();
    for (&key, &range) in objs.iter() {
        let (s, e) = range;
        if s > e || e > bytes.len() {
            continue;
        }
        let seg = latin1(&bytes[s..e]);
        if let Some(tk) = ref_after(&seg, "/ToUnicode") {
            if let Some(crange) = objs.get(&tk).copied() {
                if let Some(cbytes) = obj_stream(bytes, crange) {
                    if let Some(cm) = parse_cmap(&latin1(&cbytes)) {
                        cmap_by_obj.insert(tk, cm.clone());
                        font_to_cmap.insert(key, cm);
                    }
                }
            }
        }
    }
    let mut out: HashMap<String, CMap> = HashMap::new();
    if cmap_by_obj.is_empty() {
        return out;
    }
    for &(s, e) in objs.values() {
        if s > e || e > bytes.len() {
            continue;
        }
        let seg = latin1(&bytes[s..e]);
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
        let content: Vec<u8> = if mydict.contains("/FlateDecode") {
            inflate(&data).or_else(|| inflate_trimmed(&data)).unwrap_or_default()
        } else {
            data
        };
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
