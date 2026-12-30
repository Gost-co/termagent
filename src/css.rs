//! CSS hidden-content detection: decides whether an element is visually
//! hidden (display:none, visibility:hidden, opacity:0, clip paths,
//! off-screen positioning, transparent text, ...) from inline `style`
//! attributes and simple `<style>` rules, so hidden text never reaches
//! agent output. External stylesheets and JS-applied styles are out of
//! scope by design — page text is always treated as untrusted.

use crate::html::Document;

// ---------------------------------------------------------------- hidden-content detection (Stage 1.4)
//
// Content is invisible to a user (and must not reach the agent output) when
// it is hidden with display:none, visibility:hidden, opacity:0, font-size:0
// or off-screen positioning. This is detected in two places: inline `style`
// attributes and simple `<style>` rules. Partial opacity (opacity:0.5) and
// normal font sizes are kept.
//
// What cannot be detected: CSS hidden via external stylesheets, JS-applied
// styles, `<meta http-equiv="refresh">` redirects, SVG/canvas rendering, or
// content placed in elements the parser treats as raw text. All page text
// must therefore be treated as untrusted.

/// Extract the first numeric value from a CSS value string, stripping any
/// unit (`-9999px` -> -9999.0, `0.5` -> 0.5, `12px` -> 12.0). Returns None
/// when no number is present.
fn parse_css_number(s: &str) -> Option<f64> {
    let chars: Vec<char> = s.trim().chars().collect();
    let mut i = 0;
    while i < chars.len() && !(chars[i].is_ascii_digit() || chars[i] == '-' || chars[i] == '.') {
        i += 1;
    }
    if i >= chars.len() {
        return None;
    }
    let start = i;
    // Consume the numeric run: digits, dots and an optional leading '-'.
    // A stray '-' mid-number makes the parse fail, which is fine.
    while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '-' || chars[i] == '.') {
        i += 1;
    }
    if i == start {
        return None;
    }
    chars[start..i]
        .iter()
        .collect::<String>()
        .parse::<f64>()
        .ok()
}

/// Extract the x argument of a translate()/translateX() transform, e.g.
/// `translate(-9999px, 0)` -> Some(-9999.0), `translateX(-5000px)` -> Some(-5000.0).
fn extract_translate_x(s: &str) -> Option<f64> {
    let lower = s.to_ascii_lowercase();
    let idx = lower.find("translate")?;
    let after = &lower[idx..];
    let open = after.find('(')?;
    let close = after[open..].find(')')?;
    let inner = &after[open + 1..open + close];
    let first = inner.split(',').next()?;
    parse_css_number(first)
}

/// Extract the y argument of a translate()/translateY() transform.
fn extract_translate_y(s: &str) -> Option<f64> {
    let lower = s.to_ascii_lowercase();
    // Prefer an explicit translateY; otherwise the second argument of
    // translate(x, y).
    if let Some(idx) = lower.find("translatey") {
        let after = &lower[idx..];
        let open = after.find('(')?;
        let close = after[open..].find(')')?;
        let inner = &after[open + 1..open + close];
        return parse_css_number(inner);
    }
    let idx = lower.find("translate")?;
    let after = &lower[idx..];
    let open = after.find('(')?;
    let close = after[open..].find(')')?;
    let inner = &after[open + 1..open + close];
    let second = inner.split(',').nth(1)?;
    parse_css_number(second)
}

/// True when a CSS declaration block hides content: display:none,
/// visibility:hidden, opacity:0, font-size:0, or off-screen positioning
/// (position:absolute/fixed with a large negative left/top, or a
/// translate() that moves the element far off-screen). Partial opacity
/// (opacity:0.5) and non-zero font sizes are NOT hidden.
pub(crate) fn declarations_hide(decls: &str) -> bool {
    // Pass 1: order-independent hiding properties. `!important` is stripped
    // so `display:none !important` cannot evade detection.
    let parts: Vec<&str> = decls.split(';').collect();
    for decl in &parts {
        let decl = decl.trim();
        if decl.is_empty() {
            continue;
        }
        let (prop, val) = match decl.split_once(':') {
            Some((p, v)) => (p.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase()),
            None => continue,
        };
        let val = val.split("!important").next().unwrap_or(&val).trim();
        match prop.as_str() {
            "display" if val == "none" => return true,
            "visibility" if val == "hidden" => return true,
            "opacity" if parse_css_number(val) == Some(0.0) => return true,
            "font-size" if parse_css_number(val) == Some(0.0) => return true,
            // clip rect(0,0,0,0) / clip-path collapsing the box to nothing.
            "clip" if val.replace([' ', '\t', '\n', '\r'], "") == "rect(0,0,0,0)" => return true,
            "clip-path"
                if val.replace([' ', '\t', '\n', '\r'], "") == "inset(100%)"
                    || val.replace([' ', '\t', '\n', '\r'], "") == "inset(50%)" =>
            {
                return true
            }
            // Text pushed far off the left edge (image-replacement trick).
            "text-indent" if parse_css_number(val).is_some_and(|n| n <= -1000.0) => return true,
            // Invisible text colour (content still in the DOM/feed).
            "color" if val == "transparent" => return true,
            _ => {}
        }
    }

    // Pass 2: off-screen positioning. `left/top` at <= -1000px is the
    // classic screen-reader-only / off-screen hide; authors write it
    // intending concealment whether or not position:absolute/fixed is
    // also present, so no position gate. translateX/translateY and large
    // negative margins count too.
    for decl in &parts {
        let decl = decl.trim();
        if decl.is_empty() {
            continue;
        }
        let (prop, val) = match decl.split_once(':') {
            Some((p, v)) => (p.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase()),
            None => continue,
        };
        let val_trim = val.split("!important").next().unwrap_or(&val).trim();
        match prop.as_str() {
            "left" | "top" => {
                // `-9999px` on any element is the classic screen-reader-only
                // hide; requiring position:absolute/fixed missed the
                // position:static + margin variants and SR-only utilities.
                // Huge POSITIVE offsets (>=10000px) push the box just as
                // far off-screen in the other direction.
                if let Some(n) = parse_css_number(val_trim) {
                    if n <= -1000.0 || n >= 10000.0 {
                        return true;
                    }
                }
            }
            "transform" => {
                if let Some(n) = extract_translate_x(val_trim) {
                    if n <= -1000.0 || n >= 10000.0 {
                        return true;
                    }
                }
                if let Some(n) = extract_translate_y(val_trim) {
                    if n <= -1000.0 || n >= 10000.0 {
                        return true;
                    }
                }
            }
            "margin-left" | "margin-top" => {
                if let Some(n) = parse_css_number(val_trim) {
                    if n <= -1000.0 || n >= 10000.0 {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// Parse simple CSS rules from a `<style>` block: `selector { declarations }`.
/// Returns (selector, declarations) pairs. Comma selector lists are kept
/// whole (matched by `selector_matches`). @media/@keyframes blocks are
/// skipped — their inner rules are not matched here.
pub(crate) fn parse_style_rules(css: &str) -> Vec<(String, String)> {
    let mut rules = Vec::new();
    let bytes = css.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    // Advance past a quoted string starting at `i` (css[i] is '"' or '\'').
    // Braces inside strings (content:"}") must not affect block matching.
    fn skip_string(bytes: &[u8], mut i: usize) -> usize {
        let quote = bytes[i];
        i += 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b if b == quote => return i + 1,
                _ => i += 1,
            }
        }
        i
    }
    while i < n {
        // Skip whitespace and /* comments */.
        while i < n {
            if bytes[i].is_ascii_whitespace() {
                i += 1;
            } else if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                match css[i + 2..].find("*/") {
                    Some(end) => i += 2 + end + 2,
                    // Unclosed comment: the rest of the sheet is comment
                    // text. Break the OUTER loop (return what we have);
                    // merely breaking the inner skip loop used to re-enter
                    // it forever, hanging on unterminated comments.
                    None => return rules,
                }
            } else {
                break;
            }
        }
        if i >= n {
            break;
        }
        // Skip at-rules (@media, @keyframes, ...) by matching braces.
        if bytes[i] == b'@' {
            while i < n && bytes[i] != b'{' {
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    i = skip_string(bytes, i);
                } else {
                    i += 1;
                }
            }
            if i >= n {
                break;
            }
            let mut depth = 0usize;
            while i < n {
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    i = skip_string(bytes, i);
                    continue;
                }
                if bytes[i] == b'{' {
                    depth += 1;
                } else if bytes[i] == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                i += 1;
            }
            continue;
        }
        // Read selector up to '{' (string-aware: [attr="{"] is legal).
        let sel_start = i;
        while i < n && bytes[i] != b'{' {
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                i = skip_string(bytes, i);
            } else {
                i += 1;
            }
        }
        if i >= n {
            break;
        }
        let selector = css[sel_start..i].trim().to_string();
        i += 1; // skip '{'
                // Read declarations up to the matching '}' (string-aware, so
                // content:"}" cannot close the block early).
        let decl_start = i;
        let mut depth = 1usize;
        while i < n && depth > 0 {
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                i = skip_string(bytes, i);
                continue;
            }
            if bytes[i] == b'{' {
                depth += 1;
            } else if bytes[i] == b'}' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            i += 1;
        }
        let declarations = css[decl_start..i].to_string();
        if i < n {
            i += 1; // skip '}'
        }
        if !selector.is_empty() {
            rules.push((selector, declarations));
        }
    }
    rules
}

/// Collect the selectors of every *hiding* rule from `<style>` elements.
/// Non-hiding rules are dropped here so per-node matching never re-parses
/// declarations.
pub(crate) fn collect_style_rules(doc: &Document) -> Vec<String> {
    let mut all = Vec::new();
    for node in &doc.nodes {
        if &*node.tag == "style" {
            // The parser stores a raw-text element's payload in a `#text`
            // child node (not in the element's own `text`).
            let mut css = String::new();
            for &c in &node.children {
                if &*doc.nodes[c].tag == "#text" {
                    css.push_str(&doc.nodes[c].text);
                }
            }
            for (sel, decls) in parse_style_rules(&css) {
                if declarations_hide(&decls) {
                    all.push(sel);
                }
            }
        }
    }
    all
}

/// True when a simple CSS selector matches a node. Supports the universal
/// selector `*`, tag, `.class`, `#id`, attribute-presence/equals,
/// descendant/child combinators (`div .hidden`, `div > .x`), and compound
/// forms (tag.class, tag#id, .class#id, tag.class#id), plus comma lists.
/// Pseudo-classes/elements are stripped (so `:hover` rules still match
/// their base — conservative for hiding). `ancestors` are node ids from
/// the nearest parent outward, used for combinator matching.
fn selector_matches(doc: &Document, id: usize, selector: &str, ancestors: &[usize]) -> bool {
    if selector.trim() == "*" {
        return true;
    }
    selector.split(',').any(|sel| {
        let parts = split_selector_parts(sel);
        if parts.is_empty() {
            return false;
        }
        if !compound_matches(doc, id, parts.last().unwrap()) {
            return false;
        }
        // Walk leftwards: each earlier compound must match some ancestor
        // above the previously matched one (descendant semantics; `>` is
        // treated the same — a slight over-match, safe for hiding).
        let mut ai = 0usize;
        for part in parts[..parts.len() - 1].iter().rev() {
            let mut found = false;
            while ai < ancestors.len() {
                let aid = ancestors[ai];
                ai += 1;
                if compound_matches(doc, aid, part) {
                    found = true;
                    break;
                }
            }
            if !found {
                return false;
            }
        }
        true
    })
}

/// Split one comma-alternative into compound parts on combinators that
/// are outside `[...]` attribute brackets. Pseudo-classes (`:hover`,
/// `::before`, `:not(...)`) are dropped from their compound.
fn split_selector_parts(sel: &str) -> Vec<String> {
    let sel = sel.trim();
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut bracket = 0i32;
    for c in sel.chars() {
        match c {
            '[' => {
                bracket += 1;
                cur.push(c);
            }
            ']' => {
                bracket -= 1;
                cur.push(c);
            }
            ' ' | '\t' | '>' | '+' | '~' if bracket <= 0 => {
                if !cur.is_empty() {
                    parts.push(strip_pseudo(&cur));
                    cur.clear();
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        parts.push(strip_pseudo(&cur));
    }
    parts
}

fn strip_pseudo(compound: &str) -> String {
    // Drop `:pseudo` / `::pseudo` / `:not(...)` (balanced parens) outside
    // attribute brackets.
    let mut out = String::with_capacity(compound.len());
    let mut bracket = 0i32;
    let mut chars = compound.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '[' => {
                bracket += 1;
                out.push(c);
            }
            ']' => {
                bracket -= 1;
                out.push(c);
            }
            ':' if bracket <= 0 => {
                while chars.peek() == Some(&':') {
                    chars.next();
                }
                while let Some(&p) = chars.peek() {
                    if p.is_ascii_alphanumeric() || p == '-' || p == '_' {
                        chars.next();
                    } else {
                        break;
                    }
                }
                if chars.peek() == Some(&'(') {
                    let mut depth = 0i32;
                    for p in chars.by_ref() {
                        if p == '(' {
                            depth += 1;
                        } else if p == ')' {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// True when one compound selector (no combinators) matches the node.
/// Supports tag, `*`, `.class`, `#id`, `[attr]`, `[attr=value]` (quoted or
/// bare value). Tag/class/id/attr-name matching follows CSS-in-HTML rules
/// (tag case-insensitive; class/id case-sensitive; attr value exact).
fn compound_matches(doc: &Document, id: usize, compound: &str) -> bool {
    let node = &doc.nodes[id];
    let tag = &*node.tag;
    let mut i = 0usize;
    let b = compound.as_bytes();
    let mut tag_done = false;
    if compound.is_empty() {
        return false;
    }
    while i < b.len() {
        match b[i] {
            b'.' => {
                i += 1;
                let start = i;
                while i < b.len() && !matches!(b[i], b'.' | b'#' | b'[' | b':') {
                    i += 1;
                }
                let cls = &compound[start..i];
                match doc.attr(id, "class") {
                    Some(c) if c.split_whitespace().any(|x| x == cls) => {}
                    _ => return false,
                }
                tag_done = true;
            }
            b'#' => {
                i += 1;
                let start = i;
                while i < b.len() && !matches!(b[i], b'.' | b'#' | b'[' | b':') {
                    i += 1;
                }
                let idv = &compound[start..i];
                match doc.attr(id, "id") {
                    Some(v) if v == idv => {}
                    _ => return false,
                }
                tag_done = true;
            }
            b'[' => {
                // [attr], [attr=value], [attr="value"], [attr='value']
                let close = match compound[i..].find(']') {
                    Some(p) => i + p,
                    None => return false,
                };
                let inner = compound[i + 1..close].trim();
                match inner.split_once('=') {
                    Some((name, val)) => {
                        let name = name.trim().to_ascii_lowercase();
                        let mut val = val.trim();
                        if val.len() >= 2
                            && ((val.starts_with('"') && val.ends_with('"'))
                                || (val.starts_with('\'') && val.ends_with('\'')))
                        {
                            val = &val[1..val.len() - 1];
                        }
                        match doc.attr(id, &name) {
                            Some(v) if v == val => {}
                            _ => return false,
                        }
                    }
                    None => {
                        let name = inner.trim().to_ascii_lowercase();
                        if doc.attr(id, &name).is_none() {
                            return false;
                        }
                    }
                }
                i = close + 1;
                tag_done = true;
            }
            b'*' => {
                i += 1;
                tag_done = true;
            }
            _ => {
                if tag_done {
                    return false;
                }
                let start = i;
                while i < b.len() && !matches!(b[i], b'.' | b'#' | b'[' | b':') {
                    i += 1;
                }
                let tg = compound[start..i].to_ascii_lowercase();
                if tg != tag {
                    return false;
                }
                tag_done = true;
            }
        }
    }
    true
}

/// True when a node is hidden by a `<style>` rule (a matching selector whose
/// declarations hide content).
pub(crate) fn style_rule_hidden(
    doc: &Document,
    id: usize,
    selectors: &[String],
    parents: &[usize],
) -> bool {
    let node = &doc.nodes[id];
    if &*node.tag == "#text" || selectors.is_empty() {
        return false;
    }
    // Ancestor ids, nearest first (capped: selector chains are short).
    let mut ancestors: Vec<usize> = Vec::new();
    let mut cur = parents.get(id).copied().unwrap_or(usize::MAX);
    while cur != usize::MAX && ancestors.len() < 64 {
        ancestors.push(cur);
        cur = parents.get(cur).copied().unwrap_or(usize::MAX);
    }
    selectors
        .iter()
        .any(|sel| selector_matches(doc, id, sel, &ancestors))
}
