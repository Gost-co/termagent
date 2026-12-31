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

/// True when a colour value is fully transparent: `transparent`, any
/// `rgba(...)`/`hsla(...)` whose alpha is 0 (`.0`, `0%`, `0e0`), or a
/// `#rgba`/`#rrggbbaa` hex colour ending in an explicit zero alpha digit.
fn color_transparent(val: &str) -> bool {
    if val == "transparent" {
        return true;
    }
    let compact: String = val.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some(inner) = compact
        .strip_prefix("rgba(")
        .or_else(|| compact.strip_prefix("hsla("))
    {
        if let Some(alpha) = inner.strip_suffix(')').and_then(|s| s.rsplit(',').next()) {
            let alpha = alpha.trim_end_matches('%');
            if alpha.parse::<f64>() == Ok(0.0) {
                return true;
            }
        }
    }
    if let Some(hex) = compact.strip_prefix('#') {
        let all_hex = !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
        // #rgb / #rrggbb have no alpha channel; #rgba / #rrggbbaa do.
        if all_hex && (hex.len() == 4 || hex.len() == 8) && hex.ends_with('0') {
            return true;
        }
    }
    false
}

/// True when a `clip: rect(...)` collapses the box to nothing: all four
/// arguments are zero, units optional (`rect(0px, 0, 0.0em, 0)` counts).
/// `auto` arguments mean "unchanged", so they are not zero.
fn is_zero_rect(val: &str) -> bool {
    let compact: String = val.chars().filter(|c| !c.is_whitespace()).collect();
    let inner = match compact
        .strip_prefix("rect(")
        .and_then(|s| s.strip_suffix(')'))
    {
        Some(i) => i,
        None => return false,
    };
    let args: Vec<&str> = inner.split(',').collect();
    args.len() == 4 && args.iter().all(|a| is_zero_length(a))
}

/// True when a CSS `width`/`height`/`max-height`/`max-width` value
/// collapses the box to zero (`0`, `0px`, `0.0em`, ...). `auto`, `none`
/// and percentages are left alone — percentages depend on the parent box.
fn is_zero_length(val: &str) -> bool {
    let v = val.trim();
    let numeric = v.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%');
    !numeric.is_empty() && !v.ends_with('%') && numeric.parse::<f64>() == Ok(0.0)
}

/// True when a CSS declaration block hides content: display:none,
/// visibility:hidden/collapse, opacity:0 (any zero spelling), font-size:0,
/// fully transparent text colour (rgba/hsla/hex alpha 0), zero-size
/// clipped boxes (width/height/max-height:0 + overflow:hidden), transforms
/// that collapse or shift the box off-screen (scale(0), translate(...)),
/// the standalone `translate:` property, or off-screen positioning
/// (left/top/margin at a large negative or huge positive offset).
/// Partial opacity (opacity:0.5) and non-zero font sizes are NOT hidden.
pub(crate) fn declarations_hide(decls: &str) -> bool {
    // Pass 1: order-independent hiding properties. `!important` is stripped
    // so `display:none !important` cannot evade detection.
    let parts: Vec<&str> = decls.split(';').collect();
    let mut overflow_hidden = false;
    let mut zero_box = false;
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
            "visibility" if val == "hidden" || val == "collapse" => return true,
            "opacity" if parse_css_number(val) == Some(0.0) => return true,
            "font-size" if parse_css_number(val) == Some(0.0) => return true,
            // clip rect(0,0,0,0) / clip-path collapsing the box to nothing.
            "clip" if is_zero_rect(val) => return true,
            "clip-path"
                if val.replace([' ', '\t', '\n', '\r'], "") == "inset(100%)"
                    || val.replace([' ', '\t', '\n', '\r'], "") == "inset(50%)"
                    || val.replace([' ', '\t', '\n', '\r'], "") == "circle(0)"
                    || val.replace([' ', '\t', '\n', '\r'], "") == "circle(0%)" =>
            {
                return true
            }
            // Text pushed far off the left edge (image-replacement trick).
            "text-indent" if parse_css_number(val).is_some_and(|n| n <= -1000.0) => return true,
            // Invisible text colour: `transparent`, rgba/hsla alpha 0,
            // or an alpha-0 hex (#rgba / #rrggbbaa).
            "color" if color_transparent(val) => return true,
            "filter" | "backdrop-filter" if val.replace(' ', "") == "opacity(0)" => return true,
            "overflow" | "overflow-x" | "overflow-y" if val == "hidden" || val == "clip" => {
                overflow_hidden = true
            }
            // `width:0` / `height:0` / `max-height:0` only hides when the
            // overflow is clipped; record it and decide after the pass.
            "height" | "max-height" | "width" if is_zero_length(val) => zero_box = true,
            _ => {}
        }
    }
    if overflow_hidden && zero_box {
        return true;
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
                // Any zero factor in scale()/scale3d() collapses the box.
                let compact = val_trim.replace(' ', "");
                if let Some(rest) = compact.split("scale(").nth(1) {
                    if let Some(args) = rest.split(')').next() {
                        if args.split(',').any(|a| parse_css_number(a) == Some(0.0)) {
                            return true;
                        }
                    }
                }
                if let Some(rest) = compact.split("scale3d(").nth(1) {
                    if let Some(args) = rest.split(')').next() {
                        if args.split(',').any(|a| parse_css_number(a) == Some(0.0)) {
                            return true;
                        }
                    }
                }
            }
            // Standalone `translate: -2000px 0` (no transform: prefix).
            "translate" => {
                if let Some(n) = parse_css_number(val_trim) {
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

/// Split a selector list only at top-level commas. Commas in attribute
/// values, functional pseudo-classes, strings, and escaped identifiers do
/// not separate alternatives.
fn split_selector_list(sel: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut bracket = 0usize;
    let mut paren = 0usize;
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in sel.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            ',' if bracket == 0 && paren == 0 => {
                parts.push(&sel[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&sel[start..]);
    parts
}

/// Parse the small, statically matchable selector subset used for hiding.
/// Each part stores the combinator between it and the preceding part. An
/// unsupported construct returns `None` for this alternative only: pseudo
/// classes/elements (including `:not`) and sibling combinators are skipped
/// rather than being broadened into a different selector.
fn parse_selector_parts(sel: &str) -> Option<Vec<(String, Option<char>)>> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut pending = None;
    let mut bracket = 0usize;
    let mut paren = 0usize;
    let mut quote = None;
    let mut escaped = false;

    for c in sel.trim().chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        if c == '\\' {
            cur.push(c);
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                cur.push(c);
            }
            '[' => {
                bracket += 1;
                cur.push(c);
            }
            ']' => {
                if bracket == 0 {
                    return None;
                }
                bracket -= 1;
                cur.push(c);
            }
            '(' => {
                paren += 1;
                cur.push(c);
            }
            ')' => {
                if paren == 0 {
                    return None;
                }
                paren -= 1;
                cur.push(c);
            }
            ':' if bracket == 0 => return None,
            '+' | '~' if bracket == 0 && paren == 0 => return None,
            '>' if bracket == 0 && paren == 0 => {
                if !cur.is_empty() {
                    parts.push((std::mem::take(&mut cur), pending));
                } else if parts.is_empty() || pending == Some('>') {
                    return None;
                }
                pending = Some('>');
            }
            ',' if bracket == 0 && paren == 0 => return None,
            c if c.is_whitespace() && bracket == 0 && paren == 0 => {
                if !cur.is_empty() {
                    parts.push((std::mem::take(&mut cur), pending));
                    pending = Some(' ');
                }
            }
            _ => cur.push(c),
        }
    }
    if escaped || quote.is_some() || bracket != 0 || paren != 0 {
        return None;
    }
    if !cur.is_empty() {
        parts.push((cur, pending));
    } else if pending.is_some() {
        return None;
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

/// Match the left-hand side of a selector right-to-left. `ancestors` is
/// nearest-parent first; child combinators consume exactly one ancestor,
/// while descendant combinators may consume any following ancestor.
fn match_selector_ancestors(
    doc: &Document,
    parts: &[(String, Option<char>)],
    index: usize,
    ancestors: &[usize],
    ai: usize,
) -> bool {
    if index == 0 {
        return true;
    }
    let combinator = match parts[index].1 {
        Some(c) => c,
        None => return false,
    };
    let previous = &parts[index - 1].0;
    match combinator {
        '>' => {
            if ai >= ancestors.len() || !compound_matches(doc, ancestors[ai], previous) {
                return false;
            }
            match_selector_ancestors(doc, parts, index - 1, ancestors, ai + 1)
        }
        ' ' => {
            for k in ai..ancestors.len() {
                if compound_matches(doc, ancestors[k], previous)
                    && match_selector_ancestors(doc, parts, index - 1, ancestors, k + 1)
                {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// True when a statically matchable CSS selector matches a node. Each
/// comma-list alternative is validated independently, so an unsupported
/// alternative cannot suppress a valid alternative in the same rule.
fn selector_matches(doc: &Document, id: usize, selector: &str, ancestors: &[usize]) -> bool {
    split_selector_list(selector).into_iter().any(|sel| {
        let parts = match parse_selector_parts(sel) {
            Some(parts) => parts,
            None => return false,
        };
        let last = match parts.last() {
            Some((compound, _)) => compound,
            None => return false,
        };
        if !compound_matches(doc, id, last) {
            return false;
        }
        match_selector_ancestors(doc, &parts, parts.len() - 1, ancestors, 0)
    })
}

/// Decode the simple backslash escapes used in CSS identifiers. In
/// particular, `\\:` is part of a class name, not the start of a pseudo.
fn css_unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Find the end of a tag/class/id identifier, without treating an escaped
/// delimiter as a selector delimiter.
fn identifier_end(compound: &str, mut i: usize) -> usize {
    let bytes = compound.as_bytes();
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                if i < bytes.len() {
                    i += 1;
                }
            }
            b'.' | b'#' | b'[' | b':' => break,
            _ => i += 1,
        }
    }
    i
}

/// Find a closing attribute bracket while respecting quoted values and
/// backslash escapes.
fn attribute_close(compound: &str, start: usize) -> Option<usize> {
    let bytes = compound.as_bytes();
    let mut i = start + 1;
    let mut quote = None;
    let mut escaped = false;
    while i < bytes.len() {
        let c = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' => quote = Some(c),
            b']' => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// True when one compound selector (no combinators) matches the node.
/// Supports tag, `*`, `.class`, `#id`, attribute presence/equality and the
/// standard attribute list/prefix/suffix/substring operators. Tag matching
/// is case-insensitive; class/id and attribute values remain case-sensitive.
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
                i = identifier_end(compound, i);
                let cls = css_unescape(&compound[start..i]);
                if cls.is_empty() {
                    return false;
                }
                match doc.attr(id, "class") {
                    Some(c) if c.split_whitespace().any(|x| x == cls.as_str()) => {}
                    _ => return false,
                }
                tag_done = true;
            }
            b'#' => {
                i += 1;
                let start = i;
                i = identifier_end(compound, i);
                let idv = css_unescape(&compound[start..i]);
                if idv.is_empty() {
                    return false;
                }
                match doc.attr(id, "id") {
                    Some(v) if v == idv.as_str() => {}
                    _ => return false,
                }
                tag_done = true;
            }
            b'[' => {
                let close = match attribute_close(compound, i) {
                    Some(close) => close,
                    None => return false,
                };
                let inner = compound[i + 1..close].trim();
                let (name, operator, value) = match inner.find('=') {
                    Some(eq) => {
                        let mut name = inner[..eq].trim();
                        let mut operator = "=";
                        for (suffix, op) in [
                            ("~", "~="),
                            ("|", "|="),
                            ("^", "^="),
                            ("$", "$="),
                            ("*", "*="),
                        ] {
                            if let Some(prefix) = name.strip_suffix(suffix) {
                                name = prefix;
                                operator = op;
                                break;
                            }
                        }
                        (name, operator, inner[eq + 1..].trim())
                    }
                    None => (inner, "", ""),
                };
                let name = css_unescape(name).to_ascii_lowercase();
                let mut value = value.trim();
                if value.len() >= 2
                    && ((value.starts_with('"') && value.ends_with('"'))
                        || (value.starts_with('\'') && value.ends_with('\'')))
                {
                    value = &value[1..value.len() - 1];
                }
                let value = css_unescape(value);
                let actual = doc.attr(id, &name);
                let matched = match (actual, operator) {
                    (None, _) => false,
                    (Some(_), "") => true,
                    (Some(actual), "=") => actual == value.as_str(),
                    (Some(actual), "~=") => actual.split_whitespace().any(|x| x == value.as_str()),
                    (Some(actual), "|=") => {
                        actual == value.as_str()
                            || actual
                                .strip_prefix(value.as_str())
                                .is_some_and(|rest| rest.starts_with('-'))
                    }
                    (Some(actual), "^=") => !value.is_empty() && actual.starts_with(value.as_str()),
                    (Some(actual), "$=") => !value.is_empty() && actual.ends_with(value.as_str()),
                    (Some(actual), "*=") => !value.is_empty() && actual.contains(value.as_str()),
                    _ => false,
                };
                if !matched {
                    return false;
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
                i = identifier_end(compound, i);
                let tg = css_unescape(&compound[start..i]).to_ascii_lowercase();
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

#[cfg(test)]
mod tests {
    use super::declarations_hide;

    #[test]
    fn zero_size_clipped_boxes_are_hidden() {
        assert!(declarations_hide("height:0;overflow:hidden"));
        assert!(declarations_hide("max-height:0;overflow:hidden"));
        assert!(declarations_hide("height:0px;overflow-y:hidden"));
        assert!(declarations_hide("width:0;overflow:clip"));
        // Without overflow clipping a zero box does not hide text.
        assert!(!declarations_hide("height:0"));
        assert!(!declarations_hide("max-height:0"));
        assert!(!declarations_hide("width:0"));
        assert!(!declarations_hide("height:50%;overflow:hidden"));
        assert!(!declarations_hide("max-height:100vh;overflow:hidden"));
    }

    #[test]
    fn transparent_colors_are_hidden() {
        assert!(declarations_hide("color:transparent"));
        assert!(declarations_hide("color:rgba(0,0,0,0)"));
        assert!(declarations_hide("color:rgba(0, 0, 0, 0.0)"));
        assert!(declarations_hide("color:hsla(0,0%,0%,0)"));
        assert!(declarations_hide("color:#00000000"));
        assert!(declarations_hide("color:#fff0"));
        // Visible colours stay visible.
        assert!(!declarations_hide("color:rgba(0,0,0,0.5)"));
        assert!(!declarations_hide("color:#000000"));
        assert!(!declarations_hide("color:#000000ff"));
    }

    #[test]
    fn transform_collapse_and_translate_property() {
        assert!(declarations_hide("transform:scale(0)"));
        assert!(declarations_hide("transform:scale(0.0)"));
        assert!(declarations_hide("transform:scale(0,0)"));
        assert!(declarations_hide("transform:scale3d(1,0,1)"));
        assert!(declarations_hide("transform:translate(-9999px, 0)"));
        assert!(declarations_hide("translate:-2000px 0"));
        assert!(declarations_hide("transform:translateY(-9999px)"));
        // A partial scale is visible text at reduced size — must NOT be hidden.
        assert!(!declarations_hide("transform:scale(0.5)"));
        assert!(!declarations_hide("transform:scale(1.5)"));
        assert!(!declarations_hide("translate:0 0"));
    }

    #[test]
    fn filter_opacity_zero_and_visibility_collapse() {
        assert!(declarations_hide("filter:opacity(0)"));
        assert!(declarations_hide("backdrop-filter:opacity(0)"));
        assert!(!declarations_hide("filter:blur(4px)"));
        assert!(declarations_hide("visibility:collapse"));
    }

    #[test]
    fn clip_variants_with_units() {
        assert!(declarations_hide("clip:rect(0px,0px,0px,0px)"));
        assert!(declarations_hide("clip:rect(0, 0px, 0, 0)"));
        assert!(declarations_hide("clip-path:inset(100%)"));
        assert!(declarations_hide("clip-path:circle(0)"));
        assert!(declarations_hide("clip-path:circle(0%)"));
        assert!(!declarations_hide("clip-path:circle(40%)"));
        assert!(!declarations_hide("clip:rect(0,0,10px,0)"));
    }
}
