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
        let mut data_end = end;
        while data_end > data_start && (bytes[data_end - 1] == b'\n' || bytes[data_end - 1] == b'\r') {
            data_end -= 1;
        }
        let dict_from = kw.saturating_sub(4096);
        out.push((bytes[dict_from..kw].to_vec(), bytes[data_start..data_end].to_vec()));
        pos = end + 9;
    }
    out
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
    Arr(Vec<Tok>),
    Op(String),
}

/// Extract showing text from one content stream (latin1 view of its bytes).
fn text_from_content(content: &[u8], out: &mut String) {
    let bytes = content;
    let mut i = 0usize;
    let mut pending_str: Option<Vec<u8>> = None;
    let mut pending_arr: Option<Vec<Tok>> = None;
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
        } else if b == b'\'' || b == b'"' {
            // ' and " operators: move to next line and show pending string
            newline(out);
            if let Some(data) = pending_str.take() {
                out.push_str(&decode_pdf_bytes(&data));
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
                        out.push_str(&decode_pdf_bytes(&data));
                    }
                }
                "TJ" => {
                    if let Some(items) = pending_arr.take() {
                        for it in items {
                            match it {
                                Tok::Str(data) => out.push_str(&decode_pdf_bytes(&data)),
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
                "T*" | "ET" | "Tm" => newline(out),
                _ => {}
            }
            pending_str = None;
            pending_arr = None;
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
    let mut out = String::new();
    let mut count = 0usize;
    for (dict, data) in streams(bytes) {
        count += 1;
        if count > 300 || out.chars().count() > 2_000_000 {
            break;
        }
        let dict_head = latin1(&dict[dict.len().saturating_sub(512)..]);
        let content: Vec<u8> = if dict_head.contains("/FlateDecode") {
            inflate(&data).unwrap_or_default()
        } else {
            data
        };
        if content.is_empty() || !latin1(&content).contains("BT") {
            continue;
        }
        text_from_content(&content, &mut out);
        out.push('\n');
    }
    // Collapse 3+ blank lines to 2 (token hygiene).
    let mut cleaned = String::with_capacity(out.len());
    let mut run = 0usize;
    for line in out.lines() {
        if line.trim().is_empty() {
            run += 1;
            if run <= 2 {
                cleaned.push('\n');
            }
        } else {
            run = 0;
            cleaned.push_str(line);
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
        pdf.extend_from_slice(format!("3 0 obj <<{}Length {}>> stream\n", filter, data.len()).as_bytes());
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
